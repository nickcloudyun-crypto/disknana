//! 重复文件查找：按大小分组，同组文件计算 blake3 哈希确认。
//!
//! 流程：并行枚举 ≥ MIN_SIZE 的文件 → 按大小分组（单文件组直接丢弃）
//! → rayon 并行哈希候选文件 → 按哈希聚合出重复组。
//! 只报告，不做任何删除。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use rayon::prelude::*;

/// 参与查重的最小文件大小（小文件查重收益低、数量大）。
pub const MIN_SIZE: u64 = 4 * 1024 * 1024;

pub struct DupGroup {
    pub size: u64,
    pub hash: String,
    pub paths: Vec<PathBuf>,
}

impl DupGroup {
    /// 浪费的空间 = 大小 × (份数 - 1)。
    pub fn wasted(&self) -> u64 {
        self.size * (self.paths.len() as u64 - 1)
    }
}

/// 查重进度（UI 每帧读取）。
#[derive(Default)]
pub struct DupProgress {
    /// 0=枚举文件 1=抽样预筛 2=全量哈希 3=完成/取消
    pub stage: AtomicU64,
    /// 候选文件数（≥ MIN_SIZE 且大小有重复）。
    pub candidates: AtomicU64,
    /// 哈希阶段：已完成字节 / 总字节。
    pub hashed_bytes: AtomicU64,
    pub total_bytes: AtomicU64,
}

pub enum DupMsg {
    Done(Vec<DupGroup>),
}

/// 后台执行查重，结果经 channel 返回。
pub fn find(
    root: PathBuf,
    excludes: Arc<HashSet<String>>,
    cancel: Arc<AtomicBool>,
    prog: Arc<DupProgress>,
    tx: mpsc::Sender<DupMsg>,
) {
    // 1. 枚举文件
    let files = collect_dir(&root, &cancel, &excludes, &prog);
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    for (path, size) in files {
        by_size.entry(size).or_default().push(path);
    }

    // 2. 只保留同大小有多个成员的组
    let mut candidates: Vec<(PathBuf, u64)> = Vec::new();
    for (size, paths) in by_size {
        if paths.len() > 1 {
            for p in paths {
                candidates.push((p, size));
            }
        }
    }
    let total: u64 = candidates.iter().map(|(_, s)| *s).sum();
    prog.stage.store(1, Ordering::Relaxed);
    prog.candidates.store(candidates.len() as u64, Ordering::Relaxed);
    prog.total_bytes.store(total, Ordering::Relaxed);

    // 3. 抽样预筛：只哈希文件头尾各 64KB。抽样不同的文件不可能完全相同，
    //    直接排除，避免对几十 GB 候选做全量读取（IO 是瓶颈）。
    let sampled: Vec<(PathBuf, u64, Option<[u8; 32]>)> = crate::scanner::work_pool().install(|| {
        candidates
            .par_iter()
            .map(|(path, size)| {
                if cancel.load(Ordering::Relaxed) {
                    return (path.clone(), *size, None);
                }
                let h = sample_hash(path, *size);
                (path.clone(), *size, h)
            })
            .collect()
    });
    let mut by_sample: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();
    for (path, size, h) in sampled {
        if let Some(h) = h {
            by_sample.entry((size, h)).or_default().push(path);
        }
    }
    // 抽样相同的才需要全量哈希
    let full_candidates: Vec<(PathBuf, u64)> = by_sample
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .flat_map(|((size, _), paths)| paths.into_iter().map(move |p| (p, size)))
        .collect();
    let full_total: u64 = full_candidates.iter().map(|(_, s)| *s).sum();
    prog.stage.store(2, Ordering::Relaxed);
    prog.candidates
        .store(full_candidates.len() as u64, Ordering::Relaxed);
    prog.hashed_bytes.store(0, Ordering::Relaxed);
    prog.total_bytes.store(full_total, Ordering::Relaxed);

    // 4. 并行全量哈希（仅抽样碰撞的少数文件）
    let hashed: Vec<(PathBuf, u64, Option<[u8; 32]>)> = crate::scanner::work_pool().install(|| {
        full_candidates
            .par_iter()
            .map(|(path, size)| {
                if cancel.load(Ordering::Relaxed) {
                    return (path.clone(), *size, None);
                }
                let h = hash_file(path);
                prog.hashed_bytes.fetch_add(*size, Ordering::Relaxed);
                (path.clone(), *size, h)
            })
            .collect()
    });

    // 5. 按 (大小, 哈希) 聚合
    let mut by_hash: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();
    for (path, size, hash) in hashed {
        if let Some(h) = hash {
            by_hash.entry((size, h)).or_default().push(path);
        }
    }
    let mut groups: Vec<DupGroup> = by_hash
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|((size, h), mut paths)| {
            paths.sort();
            DupGroup {
                size,
                hash: blake3::Hash::from_bytes(h).to_hex().to_string(),
                paths,
            }
        })
        .collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.wasted()));

    prog.stage.store(3, Ordering::Relaxed);
    let _ = tx.send(DupMsg::Done(groups));
}

/// 并行递归枚举 ≥ MIN_SIZE 的普通文件（遵守跳过与排除规则）。
fn collect_dir(
    dir: &Path,
    cancel: &Arc<AtomicBool>,
    excludes: &HashSet<String>,
    prog: &DupProgress,
) -> Vec<(PathBuf, u64)> {
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if crate::scanner::should_skip(&name) {
                continue;
            }
            if !excludes.is_empty() && excludes.contains(name.to_lowercase().as_str()) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                if crate::scanner::is_reparse_point(&p) {
                    continue;
                }
                subdirs.push(p);
            } else {
                let size = entry.metadata().ok().map(|m| m.len()).unwrap_or(0);
                if size >= MIN_SIZE {
                    files.push((p, size));
                }
            }
        }
    }
    let mut nested: Vec<(PathBuf, u64)> = crate::scanner::work_pool().install(|| {
        subdirs
            .par_iter()
            .map(|d| collect_dir(d, cancel, excludes, prog))
            .flatten()
            .collect()
    });
    files.append(&mut nested);
    files
}

/// 抽样哈希：文件头 64KB + 尾 64KB（小文件整体哈希）。
/// 抽样不同则内容必不相同，可作为全量哈希前的廉价预筛。
fn sample_hash(path: &Path, size: u64) -> Option<[u8; 32]> {
    use std::io::{Seek, SeekFrom};
    const SAMPLE: u64 = 64 * 1024;

    let mut f = std::fs::File::open(path).ok()?;
    let mut h = blake3::Hasher::new();
    let head = SAMPLE.min(size) as usize;
    let mut buf = vec![0u8; head];
    f.read_exact(&mut buf).ok()?; // 扫描间隙文件被改动 → 放弃该文件
    h.update(&buf);
    if size > SAMPLE {
        f.seek(SeekFrom::Start(size - SAMPLE)).ok()?;
        let mut tail = vec![0u8; SAMPLE as usize];
        f.read_exact(&mut tail).ok()?;
        h.update(&tail);
    }
    Some(h.finalize().into())
}

/// blake3 全量哈希（1MB 缓冲）。
fn hash_file(path: &Path) -> Option<[u8; 32]> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().into())
}

/// 删除风险分级（按路径推断）。
/// 内容相同的文件不等于可互换：程序按自身目录加载 DLL/资源，
/// 删除程序目录里的"重复"文件会破坏对应应用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// 用户数据（下载/文档/媒体等），删除相对安全
    Low,
    /// 应用数据与缓存（AppData、工具缓存）：删了可能被重建或重装
    Medium,
    /// 系统/程序目录：不建议删除
    High,
}

/// 判断单个路径的删除风险。
pub fn risk_of(path: &Path) -> Risk {
    let s = path.to_string_lossy().to_lowercase();
    // 系统目录 / 程序安装目录 / 包管理器内容目录
    const HIGH: &[&str] = &[
        ":\\windows\\",   // 含 WinSxS / Installer / SystemApps
        ":\\program files", // 同时覆盖 Program Files (x86)
        ":\\programdata\\",
        "\\windowsapps\\",
        "\\steamapps\\",
        "\\node_modules\\",
        "\\.git\\",
        "\\appdata\\local\\programs\\",
    ];
    // 应用数据 / 开发工具缓存：删除后一般会被重建或重装
    const MEDIUM: &[&str] = &[
        "\\appdata\\",
        "\\.codex\\",
        "\\.docker\\",
        "\\.cargo\\",
        "\\.rustup\\",
        "\\.npm\\",
        "\\.pnpm-store\\",
        "\\.cache\\",
        "\\cache\\",
    ];
    if HIGH.iter().any(|p| s.contains(p)) {
        Risk::High
    } else if MEDIUM.iter().any(|p| s.contains(p)) {
        Risk::Medium
    } else {
        Risk::Low
    }
}

/// 组风险 = 成员中的最高风险（组内任何一份动不得，整组就不建议动）。
pub fn group_risk(g: &DupGroup) -> Risk {
    g.paths.iter().map(|p| risk_of(p)).max().unwrap_or(Risk::Low)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_classification() {
        assert_eq!(
            risk_of(Path::new("C:\\Windows\\WinSxS\\abc.dll")),
            Risk::High
        );
        assert_eq!(
            risk_of(Path::new("C:\\Program Files (x86)\\Steam\\steamapps\\a.dll")),
            Risk::High
        );
        assert_eq!(
            risk_of(Path::new("C:\\Users\\x\\AppData\\Local\\npm\\b.exe")),
            Risk::Medium
        );
        assert_eq!(
            risk_of(Path::new("D:\\Downloads\\setup.exe")),
            Risk::Low
        );
    }
}
