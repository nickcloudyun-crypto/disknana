//! 扫描引擎：并行目录遍历，统计实际磁盘占用（allocated size）。
//!
//! - 多线程：rayon 并行处理子目录；
//! - 大小口径：`GetCompressedFileSizeW` 取实际占用（兼容稀疏文件/压缩/OneDrive 按需文件），
//!   失败时回退到文件逻辑长度；
//! - 跳过规则：回收站、系统卷信息、页面文件、休眠文件、符号链接与 reparse point；
//! - 无法访问的目录计入 `inaccessible`，不中断整体扫描。

use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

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
struct RawNode {
    name: String,
    path: PathBuf,
    size: u64,
    files: u64,
    children: Vec<RawNode>,
}

/// 扫描给定根目录（通常是某个盘的根），返回 arena 树。
pub fn scan(root: PathBuf, cancel: &AtomicBool, counter: &ScanCounter) -> Tree {
    let raw = scan_dir(&root, cancel, counter);
    let mut tree = Tree::default();
    let root_id = flatten(&mut tree, raw, 0);
    tree.root = root_id;
    tree
}

fn flatten(tree: &mut Tree, raw: RawNode, parent: usize) -> usize {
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
        let child_id = flatten(tree, child, id);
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
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if SKIP_NAMES.contains(&name.as_ref()) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        let p = entry.path();
        if file_type.is_dir() {
            // 跳过 junction / mount point 等 reparse point，防止环和重复计数。
            if is_reparse_point(&p) {
                continue;
            }
            subdirs.push(p);
        } else {
            let size = allocated_size(&p)
                .or_else(|| entry.metadata().ok().map(|m| m.len()))
                .unwrap_or(0);
            node.size += size;
            node.files += 1;
            counter.add_file(size);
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
    use std::os::windows::ffi::OsStrExt;
    let s = path.as_os_str();
    let s = if s.to_string_lossy().starts_with("\\\\?\\") {
        s.to_string_lossy().into_owned()
    } else {
        format!("\\\\?\\{}", s.to_string_lossy())
    };
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 文件在磁盘上的实际占用字节数（考虑压缩/稀疏文件/OneDrive 占位）。
#[cfg(windows)]
fn allocated_size(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
    let wide = to_wide(path);
    unsafe {
        let mut high: u32 = 0;
        let low = GetCompressedFileSizeW(wide.as_ptr(), &mut high);
        if low == 0xFFFF_FFFF && GetLastError() != 0 {
            None
        } else {
            Some(((high as u64) << 32) | low as u64)
        }
    }
}

#[cfg(not(windows))]
fn allocated_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// 判断路径是否为 reparse point（junction / symlink / mount point）。
#[cfg(windows)]
fn is_reparse_point(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const INVALID: u32 = 0xFFFF_FFFF;
    let wide = to_wide(path);
    unsafe { GetFileAttributesW(wide.as_ptr()) != INVALID }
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
        .encode_utf16()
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
