//! 扫描引擎：并行目录遍历 + 流式结果。
//!
//! - 大小口径：默认使用 `DirEntry` 缓存元数据中的逻辑大小（零额外系统调用）；
//!   「实际占用」口径（压缩/稀疏/OneDrive）仅对大文件榜逐文件查询；
//! - 多线程：rayon 并行处理子目录；
//! - 流式：一级子目录扫完一个发送一个，UI 增量渲染，无需等待全量完成；
//! - 跳过规则：回收站、系统卷信息、页面文件、休眠文件、符号链接与 reparse point；
//! - 无法访问的目录计入 `inaccessible`，不中断整体扫描；
//! - 每个目录节点附带直属文件的扩展名分布（`ext_own`），用于类型分布查询。

use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};

use crate::model::{DirNode, Tree};

/// 大文件榜保留的条目数。
pub const TOP_FILES_N: usize = 100;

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
    /// 扫描进度千分数（0–1000）；仅 MFT 模式可知总量并更新，walker 模式恒为 0。
    pub progress: AtomicU64,
    /// 大文件榜：最小堆（堆顶为榜内最小文件），容量 TOP_FILES_N。
    pub top_files: Mutex<BinaryHeap<Reverse<(u64, PathBuf)>>>,
    /// 榜内最小文件大小：低于它的文件无锁直接拒绝，避免每文件分配 PathBuf。
    pub top_min: AtomicU64,
    /// 扩展名统计：扩展名（小写、无点）→（文件数, 字节数）。
    pub ext_stats: Mutex<HashMap<String, (u64, u64)>>,
    /// 扩展名 interner：扩展名 → 紧凑 id（供目录节点的 ext_own 引用）。
    pub ext_ids: Mutex<HashMap<String, u32>>,
}

impl ScanCounter {
    pub fn add_file(&self, size: u64) {
        self.files.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(size, Ordering::Relaxed);
    }

    /// 文件入大文件榜（仅当超过当前榜内最小值时才加锁）。
    pub fn observe_file(&self, path: &Path, size: u64) {
        if size < self.top_min.load(Ordering::Relaxed) {
            return;
        }
        let mut heap = self.top_files.lock().unwrap();
        heap.push(Reverse((size, path.to_path_buf())));
        if heap.len() > TOP_FILES_N {
            heap.pop();
        }
        let min = heap.peek().map(|r| (r.0).0).unwrap_or(0);
        self.top_min.store(min, Ordering::Relaxed);
    }

    /// 合并一个目录的本地扩展名统计（每目录一次锁，避免每文件加锁）。
    pub fn merge_ext(&self, local: HashMap<String, (u64, u64)>) {
        if local.is_empty() {
            return;
        }
        let mut stats = self.ext_stats.lock().unwrap();
        for (ext, (count, bytes)) in local {
            let e = stats.entry(ext).or_default();
            e.0 += count;
            e.1 += bytes;
        }
    }

    /// 批量并入大文件候选（MFT 扫描结束时一次性合并）。
    pub fn merge_top_files(&self, items: Vec<(u64, PathBuf)>) {
        if items.is_empty() {
            return;
        }
        let mut heap = self.top_files.lock().unwrap();
        for (size, path) in items {
            heap.push(Reverse((size, path)));
            if heap.len() > TOP_FILES_N {
                heap.pop();
            }
        }
        let min = heap.peek().map(|r| (r.0).0).unwrap_or(0);
        self.top_min.store(min, Ordering::Relaxed);
    }

    /// 把一个目录的本地扩展名统计转成 (id, 文件数, 字节) 列表（一次锁完成 intern）。
    pub fn intern_exts(&self, local: &HashMap<String, (u64, u64)>) -> Vec<(u32, u64, u64)> {
        if local.is_empty() {
            return Vec::new();
        }
        let mut ids = self.ext_ids.lock().unwrap();
        local
            .iter()
            .map(|(ext, (c, b))| {
                let next = ids.len() as u32;
                let id = *ids.entry(ext.clone()).or_insert(next);
                (id, *c, *b)
            })
            .collect()
    }

    /// 批量 intern（MFT 结束合并用），返回与 names 同序的全局 id 列表。
    pub fn intern_names(&self, names: &[String]) -> Vec<u32> {
        let mut ids = self.ext_ids.lock().unwrap();
        names
            .iter()
            .map(|name| {
                let next = ids.len() as u32;
                *ids.entry(name.clone()).or_insert(next)
            })
            .collect()
    }

    /// 查扩展名 id（类型分布查询用）。
    pub fn ext_id_of(&self, ext: &str) -> Option<u32> {
        self.ext_ids.lock().unwrap().get(ext).copied()
    }
}

/// 从文件名提取统计用扩展名（小写）；无扩展名归为 "(无扩展名)"。
pub fn ext_key(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "(无扩展名)".to_owned())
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
/// 不存完整路径：扫描时路径按级传递，展平进 Tree 后由父链重建。
#[derive(Debug)]
pub struct RawNode {
    pub name: String,
    pub size: u64,
    /// 实际占用（磁盘分配大小）；walker 模式下等于逻辑大小。
    pub alloc: u64,
    pub files: u64,
    pub children: Vec<RawNode>,
    /// 直属文件的扩展名分布：(扩展名 id, 文件数, 字节)。
    pub ext_own: Vec<(u32, u64, u64)>,
}

/// 扫描/查重专用线程池：留 2 核给 UI（软件渲染全靠 CPU），避免扫描期间界面卡顿。
pub fn work_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(cores.saturating_sub(2).max(1))
            .build()
            .expect("build work thread pool")
    })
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
pub fn scan(
    root: PathBuf,
    cancel: &AtomicBool,
    counter: &ScanCounter,
    tx: &mpsc::Sender<ScanMsg>,
    excludes: &HashSet<String>,
) {
    let mut root_raw = RawNode {
        name: root.to_string_lossy().into_owned(),
        size: 0,
        alloc: 0,
        files: 0,
        children: Vec::new(),
        ext_own: Vec::new(),
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut local_ext: HashMap<String, (u64, u64)> = HashMap::new();
    match fs::read_dir(&root) {
        Ok(entries) => {
            for entry in entries.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Some((p, size)) = classify(&entry, excludes) {
                    match size {
                        Some(size) => {
                            root_raw.size += size;
                            root_raw.alloc += size;
                            root_raw.files += 1;
                            counter.add_file(size);
                            counter.observe_file(&p, size);
                            let e = local_ext
                                .entry(ext_key(&entry.file_name().to_string_lossy()))
                                .or_default();
                            e.0 += 1;
                            e.1 += size;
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
    root_raw.ext_own = counter.intern_exts(&local_ext);
    counter.merge_ext(local_ext);
    let _ = tx.send(ScanMsg::Root(root_raw));

    // 并行扫描子目录，完成一个发送一个（专用线程池，留核给 UI 渲染）
    work_pool().install(|| {
        subdirs.par_iter().for_each(|p| {
            let raw = scan_dir(p, cancel, counter, excludes);
            let _ = tx.send(ScanMsg::Dir(raw));
        });
    });
    let _ = tx.send(ScanMsg::Done);
}

/// 目录/文件是否应跳过（供 MFT 扫描复用）。大小写不敏感（$Recycle.Bin 等实际名字大小写不一）。
pub(crate) fn should_skip(name: &str) -> bool {
    SKIP_NAMES.iter().any(|s| s.eq_ignore_ascii_case(name))
}

/// 判定条目类型：跳过/文件(返回大小)/目录(待递归)。
/// 返回 `Some((path, None))` = 子目录，`Some((path, Some(size)))` = 文件。
fn classify(entry: &fs::DirEntry, excludes: &HashSet<String>) -> Option<(PathBuf, Option<u64>)> {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if should_skip(&name) {
        return None;
    }
    // 用户配置的排除项（集合为空时不分配小写字符串）
    if !excludes.is_empty() && excludes.contains(name.to_lowercase().as_str()) {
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
        size: raw.size,
        alloc: raw.alloc,
        files: raw.files,
        parent,
        children: Vec::with_capacity(raw.children.len()),
        ext_own: raw.ext_own,
    });
    for child in raw.children {
        let child_id = append_tree(tree, child, id);
        tree.nodes[id].children.push(child_id);
    }
    id
}

fn scan_dir(
    path: &Path,
    cancel: &AtomicBool,
    counter: &ScanCounter,
    excludes: &HashSet<String>,
) -> RawNode {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let mut node = RawNode {
        name,
        size: 0,
        alloc: 0,
        files: 0,
        children: Vec::new(),
        ext_own: Vec::new(),
    };

    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => {
            counter.inaccessible.fetch_add(1, Ordering::Relaxed);
            return node;
        }
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut local_ext: HashMap<String, (u64, u64)> = HashMap::new();
    for entry in entries.flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some((p, size)) = classify(&entry, excludes) {
            match size {
                Some(size) => {
                    node.size += size;
                    node.alloc += size;
                    node.files += 1;
                    counter.add_file(size);
                    counter.observe_file(&p, size);
                    let e = local_ext
                        .entry(ext_key(&entry.file_name().to_string_lossy()))
                        .or_default();
                    e.0 += 1;
                    e.1 += size;
                }
                None => subdirs.push(p),
            }
        }
    }
    node.ext_own = counter.intern_exts(&local_ext);
    counter.merge_ext(local_ext);

    counter.dirs.fetch_add(1, Ordering::Relaxed);

    let children: Vec<RawNode> = work_pool().install(|| {
        subdirs
            .par_iter()
            .map(|p| scan_dir(p, cancel, counter, excludes))
            .collect()
    });
    for child in &children {
        node.size += child.size;
        node.alloc += child.alloc;
        node.files += child.files;
    }
    node.children = children;
    node
}

/// 文件在磁盘上的实际分配大小（簇对齐，稀疏/压缩文件远小于逻辑大小）。
/// 每个文件一次系统调用，只用于大文件榜这类小集合，不做全量统计。
#[cfg(windows)]
pub fn allocated_size(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
    let wide = to_wide(path);
    let mut high: u32 = 0;
    unsafe { SetLastError(0) };
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX && unsafe { GetLastError() } != 0 {
        return None;
    }
    Some(((high as u64) << 32) | low as u64)
}

#[cfg(not(windows))]
pub fn allocated_size(_path: &Path) -> Option<u64> {
    None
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
pub(crate) fn is_reparse_point(path: &Path) -> bool {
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
