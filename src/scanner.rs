//! 扫描引擎：并行目录遍历 + 流式结果。
//!
//! - 大小口径：默认使用 `DirEntry` 缓存元数据中的逻辑大小（零额外系统调用）；
//!   「实际占用」口径（压缩/稀疏/OneDrive）为后续可选模式；
//! - 多线程：rayon 并行处理子目录；
//! - 流式：一级子目录扫完一个发送一个，UI 增量渲染，无需等待全量完成；
//! - 跳过规则：回收站、系统卷信息、页面文件、休眠文件、符号链接与 reparse point；
//! - 无法访问的目录计入 `inaccessible`，不中断整体扫描。

use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use crate::model::{DirNode, Tree};

/// 默认跳过的系统目录/文件。
const SKIP_NAMES: [&str; 6] = [
    "$RECYCLE.BIN",
    "System Volume Information",
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "DumpStack.log.tmp",
];

/// 扫描过程中的全局计数器，UI 每帧读取以刷新进度。
#[derive(Default)]
pub struct ScanCounter {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub dirs: AtomicU64,
    pub inaccessible: AtomicU64,
}

impl ScanCounter {
    pub fn add_file(&self, size: u64) {
        self.files.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(size, Ordering::Relaxed);
    }
}

pub struct DriveInfo {
    pub letter: char,
    pub label: String,
    pub total: u64,
    pub free: u64,
}

/// 枚举本机所有可用卷。
pub fn list_drives() -> Vec<DriveInfo> {
    ('A'..='Z')
        .filter_map(|c| {
            let root = format!("{c}:\\");
            if Path::new(&root).exists() {
                let (total, free) = drive_space(Path::new(&root)).unwrap_or((0, 0));
                let label = if total > 0 {
                    format!("本地磁盘 ({c}:)")
                } else {
                    format!("设备 ({c}:)")
                };
                Some(DriveInfo {
                    letter: c,
                    label,
                    total,
                    free,
                })
            } else {
                None
            }
        })
        .collect()
}

/// 递归扫描之前的中间结构（子树完成后统一展平成 arena，避免多线程写 Vec）。
#[derive(Debug)]
pub struct RawNode {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub files: u64,
    pub children: Vec<RawNode>,
}

/// 流式扫描消息。
pub enum ScanMsg {
    /// 根节点就绪（仅含根目录直属文件的大小）。
    Root(RawNode),
    /// 一个一级子目录的子树扫描完成。
    Dir(RawNode),
    /// 全部完成（或已取消）。
    Done,
}

/// 扫描给定根目录（通常是某个盘的根），结果通过 channel 流式发送。
pub fn scan(root: PathBuf, cancel: &AtomicBool, counter: &ScanCounter, tx: &mpsc::Sender<ScanMsg>) {
    let mut root_raw = RawNode {
        name: root.to_string_lossy().into_owned(),
        path: root.clone(),
        size: 0,
        files: 0,
        children: Vec::new(),
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    match fs::read_dir(&root) {
        Ok(entries) => {
            for entry in entries.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Some((p, size)) = classify(&entry) {
                    match size {
                        Some(size) => {
                            root_raw.size += size;
                            root_raw.files += 1;
                            counter.add_file(size);
                        }
                        None => subdirs.push(p),
                    }
                }
            }
        }
        Err(_) => {
            counter.inaccessible.fetch_add(1, Ordering::Relaxed);
        }
    }
    let _ = tx.send(ScanMsg::Root(root_raw));

    // 并行扫描子目录，完成一个发送一个
    subdirs.par_iter().for_each(|p| {
        let raw = scan_dir(p, cancel, counter);
        let _ = tx.send(ScanMsg::Dir(raw));
    });
    let _ = tx.send(ScanMsg::Done);
}

/// 判定条目类型：跳过/文件(返回大小)/目录(待递归)。
/// 返回 `Some((path, None))` = 子目录，`Some((path, Some(size)))` = 文件。
fn classify(entry: &fs::DirEntry) -> Option<(PathBuf, Option<u64>)> {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if SKIP_NAMES.contains(&name.as_ref()) {
        return None;
    }
    let file_type = entry.file_type().ok()?;
    if file_type.is_symlink() {
        return None;
    }
    let p = entry.path();
    if file_type.is_dir() {
        // 跳过 junction / mount point 等 reparse point，防止环和重复计数。
        if is_reparse_point(&p) {
            return None;
        }
        Some((p, None))
    } else {
        // 逻辑大小：Windows 下 DirEntry 元数据来自 FindFirstFileExW 的缓存，
        // 不产生额外系统调用。
        let size = entry.metadata().ok().map(|m| m.len()).unwrap_or(0);
        Some((p, Some(size)))
    }
}

/// 把一棵 RawNode 子树展平后挂到 `parent` 下，返回新根节点 id。
pub fn append_tree(tree: &mut Tree, raw: RawNode, parent: usize) -> usize {
    let id = tree.nodes.len();
    tree.nodes.push(DirNode {
        name: raw.name,
        path: raw.path,
        size: raw.size,
        files: raw.files,
        parent,
        children: Vec::with_capacity(raw.children.len()),
    });
    for child in raw.children {
        let child_id = append_tree(tree, child, id);
        tree.nodes[id].children.push(child_id);
    }
    id
}

fn scan_dir(path: &Path, cancel: &AtomicBool, counter: &ScanCounter) -> RawNode {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let mut node = RawNode {
        name,
        path: path.to_path_buf(),
        size: 0,
        files: 0,
        children: Vec::new(),
    };

    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => {
            counter.inaccessible.fetch_add(1, Ordering::Relaxed);
            return node;
        }
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some((p, size)) = classify(&entry) {
            match size {
                Some(size) => {
                    node.size += size;
                    node.files += 1;
                    counter.add_file(size);
                }
                None => subdirs.push(p),
            }
        }
    }

    counter.dirs.fetch_add(1, Ordering::Relaxed);

    let children: Vec<RawNode> = subdirs
        .par_iter()
        .map(|p| scan_dir(p, cancel, counter))
        .collect();
    for child in &children {
        node.size += child.size;
        node.files += child.files;
    }
    node.children = children;
    node
}

/// 将路径转为 `\\?\` 长路径形式，供 Win32 API 使用（突破 260 字符限制）。
#[cfg(windows)]
fn to_wide(path: &Path) -> Vec<u16> {
    let s = path.as_os_str();
    let s = if s.to_string_lossy().starts_with("\\\\?\\") {
        s.to_string_lossy().into_owned()
    } else {
        format!("\\\\?\\{}", s.to_string_lossy())
    };
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 判断路径是否为 reparse point（junction / symlink / mount point）。
#[cfg(windows)]
fn is_reparse_point(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const INVALID: u32 = 0xFFFF_FFFF;
    let wide = to_wide(path);
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_path: &Path) -> bool {
    false
}

/// 读取卷的总容量与剩余空间。
#[cfg(windows)]
fn drive_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free)
    };
    if ok == 0 {
        None
    } else {
        Some((total, free))
    }
}

#[cfg(not(windows))]
fn drive_space(_path: &Path) -> Option<(u64, u64)> {
    None
}
