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
    /// 0=枚举文件 1=哈希 2=完成/取消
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

    // 3. 并行哈希
    let hashed: Vec<(PathBuf, u64, Option<[u8; 32]>)> = candidates
        .par_iter()
        .map(|(path, size)| {
            if cancel.load(Ordering::Relaxed) {
                return (path.clone(), *size, None);
            }
            let h = hash_file(path);
            prog.hashed_bytes.fetch_add(*size, Ordering::Relaxed);
            (path.clone(), *size, h)
        })
        .collect();

    // 4. 按 (大小, 哈希) 聚合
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

    prog.stage.store(2, Ordering::Relaxed);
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
    let mut nested: Vec<(PathBuf, u64)> = subdirs
        .par_iter()
        .map(|d| collect_dir(d, cancel, excludes, prog))
        .flatten()
        .collect();
    files.append(&mut nested);
    files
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
