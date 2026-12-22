//! NTFS MFT 直读扫描（需管理员权限）。
//!
//! 原理：枚举 $MFT 中的文件记录，直接获得文件名、父目录引用与大小，
//! 无需逐目录遍历。200 万文件级磁盘可在数秒内完成（WizTree/Everything 同原理）。
//!
//! 结构：`parse_boot_sector` / `apply_fixup` / `parse_runlist` / `parse_record`
//! 均为纯函数（操作字节切片），可单元测试；`scan` 负责 IO 与树的组装。
//!
//! 已知限制（v1）：
//! - 不处理属性列表（$ATTRIBUTE_LIST 扩展记录），极端碎片化文件的大小可能低估；
//! - 硬链接只计一次（取首个非 DOS 命名空间的文件名）。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use crate::scanner::{RawNode, ScanCounter, ScanMsg};

/// 卷的根目录在 MFT 中的记录号。
const ROOT_RECORD: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NtfsInfo {
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u64,
    pub mft_lcn: i64,
    pub record_size: usize,
}

/// 解析 NTFS 启动扇区（512 字节）。
pub fn parse_boot_sector(boot: &[u8]) -> Option<NtfsInfo> {
    if boot.len() < 0x48 || &boot[3..11] != b"NTFS    " {
        return None;
    }
    let bps = u16::from_le_bytes([boot[0x0B], boot[0x0C]]) as u32;
    let spc = boot[0x0D] as u64;
    let cluster = bps as u64 * spc;
    let mft_lcn = i64::from_le_bytes(boot[0x30..0x38].try_into().ok()?);
    let cpr = boot[0x40] as i8;
    let record_size = if cpr > 0 {
        cpr as u64 * cluster
    } else {
        1u64 << (-(cpr as i64)) as u32
    };
    Some(NtfsInfo {
        bytes_per_sector: bps,
        bytes_per_cluster: cluster,
        mft_lcn,
        record_size: record_size as usize,
    })
}

/// 应用 Update Sequence Array 修复（就地还原记录末尾两字节）。
/// 返回 false 表示记录损坏，应跳过。
pub fn apply_fixup(record: &mut [u8], bytes_per_sector: usize) -> bool {
    if record.len() < 0x08 || &record[0..4] != b"FILE" {
        return false;
    }
    let usa_off = u16::from_le_bytes([record[0x04], record[0x05]]) as usize;
    let usa_count = u16::from_le_bytes([record[0x06], record[0x07]]) as usize;
    if usa_off + usa_count * 2 > record.len() {
        return false;
    }
    let seq = [record[usa_off], record[usa_off + 1]];
    for i in 1..usa_count {
        let tail = i * bytes_per_sector - 2;
        if tail + 2 > record.len() {
            return false;
        }
        if record[tail] != seq[0] || record[tail + 1] != seq[1] {
            return false;
        }
        record[tail] = record[usa_off + i * 2];
        record[tail + 1] = record[usa_off + i * 2 + 1];
    }
    true
}

/// 解析运行表（runlist）为 `(起始 LCN, 簇数)` 列表。
pub fn parse_runlist(data: &[u8]) -> Vec<(i64, u64)> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut lcn: i64 = 0;
    while pos < data.len() && data[pos] != 0 {
        let hdr = data[pos];
        pos += 1;
        let len_bytes = (hdr & 0x0F) as usize;
        let off_bytes = (hdr >> 4) as usize;
        if pos + len_bytes + off_bytes > data.len() {
            break;
        }
        let mut length: u64 = 0;
        for i in 0..len_bytes {
            length |= (data[pos + i] as u64) << (8 * i);
        }
        pos += len_bytes;
        // 偏移是带符号数
        let mut delta: i64 = 0;
        for i in 0..off_bytes {
            delta |= (data[pos + i] as i64) << (8 * i);
        }
        if off_bytes > 0 && data[pos + off_bytes - 1] & 0x80 != 0 {
            delta |= -1i64 << (8 * off_bytes);
        }
        pos += off_bytes;
        lcn += delta;
        runs.push((lcn, length));
    }
    runs
}

/// 一条 FILE 记录的解析结果。
#[derive(Debug, Default)]
pub struct FileRecord {
    pub parent: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_reparse: bool,
    /// 逻辑大小（未命名 $DATA 流的内容长度）。
    pub size: u64,
    /// 磁盘分配大小（非驻留 $DATA 的已分配簇字节数；驻留数据内嵌于记录，计 0）。
    pub alloc: u64,
}

/// 解析单条 MFT 记录（调用前需先 apply_fixup）。
/// 返回 None 表示记录未使用/损坏/为扩展记录（属性列表暂不支持）。
pub fn parse_record(record: &[u8]) -> Option<FileRecord> {
    if record.len() < 0x30 || &record[0..4] != b"FILE" {
        return None;
    }
    let flags = u16::from_le_bytes([record[0x16], record[0x17]]);
    if flags & 0x01 == 0 {
        return None; // 未使用
    }
    let base_ref = u64::from_le_bytes(record[0x20..0x28].try_into().ok()?);
    if base_ref != 0 {
        return None; // 扩展记录
    }
    let mut out = FileRecord {
        is_dir: flags & 0x02 != 0,
        ..Default::default()
    };

    let mut pos = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
    // $FILE_NAME 可能有多个（硬链接/DOS 命名空间），优先非 DOS 名
    let mut dos_name: Option<(u64, String, bool)> = None;
    let mut found_name = false;

    while pos + 0x18 <= record.len() {
        let attr_type = u32::from_le_bytes(record[pos..pos + 4].try_into().ok()?);
        if attr_type == 0xFFFF_FFFF {
            break;
        }
        let attr_len = u32::from_le_bytes(record[pos + 4..pos + 8].try_into().ok()?) as usize;
        if attr_len == 0 || pos + attr_len > record.len() {
            break;
        }
        let non_resident = record[pos + 8] != 0;

        if attr_type == 0x30 && !non_resident {
            // $FILE_NAME
            let content_len =
                u32::from_le_bytes(record[pos + 0x10..pos + 0x14].try_into().ok()?) as usize;
            let content_off =
                u16::from_le_bytes([record[pos + 0x14], record[pos + 0x15]]) as usize;
            let c = pos + content_off;
            if c + 0x42 <= record.len() && content_len >= 0x42 {
                let parent =
                    u64::from_le_bytes(record[c..c + 8].try_into().ok()?) & 0x0000_FFFF_FFFF_FFFF;
                let attr_flags = u32::from_le_bytes(record[c + 0x38..c + 0x3C].try_into().ok()?);
                let name_len = record[c + 0x40] as usize;
                let namespace = record[c + 0x41];
                let ns = c + 0x42;
                if ns + name_len * 2 <= record.len() {
                    let name_u16: Vec<u16> = record[ns..ns + name_len * 2]
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .collect();
                    let name = String::from_utf16_lossy(&name_u16);
                    let is_reparse = attr_flags & 0x400 != 0;
                    if namespace != 2 && !found_name {
                        out.parent = parent;
                        out.name = name;
                        out.is_reparse = is_reparse;
                        found_name = true;
                    } else if !found_name && dos_name.is_none() {
                        dos_name = Some((parent, name, is_reparse));
                    }
                }
            }
        } else if attr_type == 0x80 {
            // $DATA：只统计未命名流
            let name_len = record[pos + 9] as usize;
            if name_len == 0 {
                if non_resident {
                    let real =
                        u64::from_le_bytes(record[pos + 0x30..pos + 0x38].try_into().ok()?);
                    out.size += real;
                    // 0x28 = 已分配簇字节数（稀疏/压缩文件 < 逻辑大小）
                    let alloc =
                        u64::from_le_bytes(record[pos + 0x28..pos + 0x30].try_into().ok()?);
                    out.alloc += alloc;
                } else {
                    let content_len =
                        u32::from_le_bytes(record[pos + 0x10..pos + 0x14].try_into().ok()?);
                    out.size += content_len as u64;
                    // 驻留数据内嵌在 MFT 记录中，不额外占簇
                }
            }
        }
        pos += attr_len;
    }

    if !found_name {
        if let Some((parent, name, is_reparse)) = dos_name {
            out.parent = parent;
            out.name = name;
            out.is_reparse = is_reparse;
        } else {
            return None;
        }
    }
    Some(out)
}

/// 目录登记表项。
struct DirEntry {
    name: String,
    parent: u64,
    own_size: u64,
    own_alloc: u64,
    own_files: u64,
}

/// 探测是否能以管理员权限打开卷（用于 UI 决定是否显示"管理员模式"按钮）。
pub fn can_open_volume(letter: char) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let vol = format!("\\\\.\\{}:", letter);
    let wide: Vec<u16> = vol.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    let ok = handle != INVALID_HANDLE_VALUE && !handle.is_null();
    if ok {
        unsafe { CloseHandle(handle) };
    }
    ok
}

/// 尝试 MFT 扫描；失败（非管理员/非 NTFS）返回 false，调用方回退目录遍历。
pub fn scan(
    letter: char,
    cancel: &AtomicBool,
    counter: &ScanCounter,
    tx: &mpsc::Sender<ScanMsg>,
    excludes: &std::collections::HashSet<String>,
) -> bool {
    scan_inner(letter, cancel, counter, tx, excludes).is_ok()
}

fn scan_inner(
    letter: char,
    cancel: &AtomicBool,
    counter: &ScanCounter,
    tx: &mpsc::Sender<ScanMsg>,
    excludes: &std::collections::HashSet<String>,
) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, SetFilePointerEx, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let vol = format!("\\\\.\\{}:", letter);
    let wide: Vec<u16> = vol.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let _guard = HandleGuard(handle);

    let read_at = |buf: &mut [u8], offset: i64| -> std::io::Result<()> {
        unsafe {
            if SetFilePointerEx(handle, offset, std::ptr::null_mut(), 0) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut read = 0u32;
            if ReadFile(handle, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut())
                == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    };

    // 1. 启动扇区
    let mut boot = [0u8; 512];
    read_at(&mut boot, 0)?;
    let info = parse_boot_sector(&boot)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "非 NTFS 卷"))?;

    // 2. 读 $MFT 记录 0，得到 MFT 运行表
    let mut rec0 = vec![0u8; info.record_size];
    read_at(&mut rec0, info.mft_lcn * info.bytes_per_cluster as i64)?;
    if !apply_fixup(&mut rec0, info.bytes_per_sector as usize) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "$MFT 记录损坏",
        ));
    }
    let runs = mft_data_runs(&rec0).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "无法解析 $MFT 运行表")
    })?;
    let mft_bytes: u64 = runs.iter().map(|(_, len)| len * info.bytes_per_cluster).sum();

    // 3. 流式读取 MFT 记录：目录入表，文件大小/数量直接累加到父目录
    //    （文件可能先于其父目录出现，暂存到 pending，最后补记）。
    let mut dirs: HashMap<u64, DirEntry> = HashMap::new();
    // 父目录记录号 → (直属文件逻辑大小, 分配大小, 文件数)，用于文件先于父目录出现的情况
    let mut pending: HashMap<u64, (u64, u64, u64)> = HashMap::new();
    // 扩展名统计与大文件候选（单线程本地收集，结束后一次性合并到 counter）
    let mut local_ext: HashMap<String, (u64, u64)> = HashMap::new();
    let mut local_top: BinaryHeap<Reverse<(u64, u64, String)>> = BinaryHeap::new();
    let mut top_min: u64 = 0;
    // 每个目录直属文件的扩展名分布（本地 interner，结束时映射为全局 id）
    let mut ext_ids_local: HashMap<String, u32> = HashMap::new();
    let mut dir_ext: HashMap<(u64, u32), (u64, u64)> = HashMap::new();
    let record_size = info.record_size;
    const CHUNK: usize = 16 * 1024 * 1024;
    let mut buf = vec![0u8; CHUNK + record_size];

    let mut rec_index: u64 = 0;
    let mut file_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    // 已扫描的 MFT 字节数（跨 run 累计），用于进度百分比
    let mut scanned_bytes: u64 = 0;
    for &(lcn, len) in &runs {
        let run_bytes = len * info.bytes_per_cluster;
        let run_start = lcn * info.bytes_per_cluster as i64;
        let mut done: u64 = 0;
        while done < run_bytes {
            if cancel.load(Ordering::Relaxed) {
                return Ok(()); // 调用方会以 Done 结尾吗？不 —— 取消时也要收尾
            }
            let want = ((run_bytes - done).min(CHUNK as u64) as usize) / record_size * record_size;
            if want == 0 {
                break;
            }
            read_at(&mut buf[..want], run_start + done as i64)?;
            for chunk in buf[..want].chunks_exact_mut(record_size) {
                if apply_fixup(chunk, info.bytes_per_sector as usize) {
                    if let Some(rec) = parse_record(chunk) {
                        file_count += 1;
                        total_bytes += rec.size;
                        if rec.is_dir && !rec.is_reparse {
                            dirs.insert(
                                rec_index,
                                DirEntry {
                                    name: rec.name,
                                    parent: rec.parent,
                                    own_size: 0,
                                    own_alloc: 0,
                                    own_files: 0,
                                },
                            );
                            // 补记先到的文件
                            if let Some((s, a, n)) = pending.remove(&rec_index) {
                                let d = dirs.get_mut(&rec_index).unwrap();
                                d.own_size += s;
                                d.own_alloc += a;
                                d.own_files += n;
                            }
                        } else if !rec.is_dir {
                            match dirs.get_mut(&rec.parent) {
                                Some(d) => {
                                    d.own_size += rec.size;
                                    d.own_alloc += rec.alloc;
                                    d.own_files += 1;
                                }
                                None => {
                                    let e = pending.entry(rec.parent).or_default();
                                    e.0 += rec.size;
                                    e.1 += rec.alloc;
                                    e.2 += 1;
                                }
                            }
                            // 扩展名统计 + 大文件候选（含回收站等被树跳过的位置）
                            let ekey = crate::scanner::ext_key(&rec.name);
                            let e = local_ext.entry(ekey.clone()).or_default();
                            e.0 += 1;
                            e.1 += rec.size;
                            // 按目录的扩展名分布
                            let next = ext_ids_local.len() as u32;
                            let lid = *ext_ids_local.entry(ekey).or_insert(next);
                            let de = dir_ext.entry((rec.parent, lid)).or_default();
                            de.0 += 1;
                            de.1 += rec.size;
                            if rec.size >= top_min {
                                local_top.push(Reverse((rec.size, rec.parent, rec.name.clone())));
                                if local_top.len() > crate::scanner::TOP_FILES_N {
                                    local_top.pop();
                                }
                                top_min = local_top.peek().map(|r| (r.0).0).unwrap_or(0);
                            }
                        }
                    }
                }
                rec_index += 1;
            }
            done += want as u64;
            scanned_bytes += want as u64;
            // 增量刷新进度计数器（UI 每 100ms 读取）
            counter.files.store(file_count, Ordering::Relaxed);
            counter.bytes.store(total_bytes, Ordering::Relaxed);
            counter.dirs.store(dirs.len() as u64, Ordering::Relaxed);
            counter.progress.store(
                (scanned_bytes.saturating_mul(1000) / mft_bytes.max(1)).min(1000),
                Ordering::Relaxed,
            );
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }
    counter.files.store(file_count, Ordering::Relaxed);
    counter.bytes.store(total_bytes, Ordering::Relaxed);
    counter.dirs.store(dirs.len() as u64, Ordering::Relaxed);
    counter.progress.store(1000, Ordering::Relaxed);

    // 大文件候选解析出完整路径后并入全局榜；扩展名统计一并合并
    let resolved: Vec<(u64, PathBuf)> = local_top
        .iter()
        .map(|r| {
            let (size, parent, name) = &r.0;
            (*size, resolve_path(&dirs, *parent, letter).join(name))
        })
        .collect();
    counter.merge_top_files(resolved);
    counter.merge_ext(local_ext);

    // 本地扩展名 id → 全局 id，组装每个目录的 ext_own
    let mut local_names: Vec<String> = vec![String::new(); ext_ids_local.len()];
    for (name, lid) in &ext_ids_local {
        local_names[*lid as usize] = name.clone();
    }
    let global_of = counter.intern_names(&local_names);
    let mut ext_by_dir: HashMap<u64, Vec<(u32, u64, u64)>> = HashMap::new();
    for ((dir, lid), (c, b)) in dir_ext {
        ext_by_dir
            .entry(dir)
            .or_default()
            .push((global_of[lid as usize], c, b));
    }

    // 4. 建 children 索引，避免 O(N²) 查找
    let mut children_of: HashMap<u64, Vec<u64>> = HashMap::with_capacity(dirs.len());
    for (&num, d) in &dirs {
        if num != ROOT_RECORD {
            children_of.entry(d.parent).or_default().push(num);
        }
    }

    // 5. 从根记录递归构建 RawNode 树（跳过系统目录），流式发送一级子树
    let root_path = PathBuf::from(format!("{}:\\", letter));
    let root_raw = build_tree(ROOT_RECORD, &dirs, &children_of, &ext_by_dir, excludes, &root_path);
    let _ = tx.send(ScanMsg::Root(RawNode {
        name: root_raw.name,
        path: root_raw.path,
        size: root_raw.size,
        alloc: root_raw.alloc,
        files: root_raw.files,
        children: Vec::new(),
        ext_own: root_raw.ext_own,
    }));
    for child in root_raw.children {
        let _ = tx.send(ScanMsg::Dir(child));
    }
    let _ = tx.send(ScanMsg::Done);
    Ok(())
}

/// 沿目录登记表父链解析某目录记录号的完整路径。
fn resolve_path(dirs: &HashMap<u64, DirEntry>, mut cur: u64, letter: char) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    while let Some(d) = dirs.get(&cur) {
        // MFT 根目录记录名为 "."，跳过
        if d.name != "." {
            parts.push(d.name.as_str());
        }
        if cur == ROOT_RECORD || d.parent == cur {
            break;
        }
        cur = d.parent;
    }
    parts.reverse();
    let mut p = PathBuf::from(format!("{}:\\", letter));
    for part in parts {
        p.push(part);
    }
    p
}

/// 解析 $MFT 记录 0 的 $DATA 运行表。
fn mft_data_runs(record: &[u8]) -> Option<Vec<(i64, u64)>> {
    let mut pos = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
    while pos + 0x18 <= record.len() {
        let attr_type = u32::from_le_bytes(record[pos..pos + 4].try_into().ok()?);
        if attr_type == 0xFFFF_FFFF {
            return None;
        }
        let attr_len = u32::from_le_bytes(record[pos + 4..pos + 8].try_into().ok()?) as usize;
        if attr_len == 0 || pos + attr_len > record.len() {
            return None;
        }
        if attr_type == 0x80 {
            if record[pos + 8] == 0 {
                return None; // $MFT 的 $DATA 必为非驻留
            }
            let runs_off = u16::from_le_bytes([record[pos + 0x20], record[pos + 0x21]]) as usize;
            return Some(parse_runlist(&record[pos + runs_off..pos + attr_len]));
        }
        pos += attr_len;
    }
    None
}

/// 从 MFT 目录表递归构建 RawNode 树（children_of 预建索引，避免 O(N²)）。
fn build_tree(
    rec_num: u64,
    dirs: &HashMap<u64, DirEntry>,
    children_of: &HashMap<u64, Vec<u64>>,
    ext_by_dir: &HashMap<u64, Vec<(u32, u64, u64)>>,
    excludes: &std::collections::HashSet<String>,
    path: &std::path::Path,
) -> RawNode {
    let entry = dirs.get(&rec_num);
    let mut node = RawNode {
        name: entry
            .map(|e| e.name.clone())
            .unwrap_or_else(|| path.to_string_lossy().into_owned()),
        path: path.to_path_buf(),
        size: entry.map(|e| e.own_size).unwrap_or(0),
        alloc: entry.map(|e| e.own_alloc).unwrap_or(0),
        files: entry.map(|e| e.own_files).unwrap_or(0),
        children: Vec::new(),
        ext_own: ext_by_dir.get(&rec_num).cloned().unwrap_or_default(),
    };
    if let Some(children) = children_of.get(&rec_num) {
        for &child_num in children {
            let child_name = &dirs[&child_num].name;
            if crate::scanner::should_skip(child_name) {
                continue;
            }
            // 用户配置的排除项
            if !excludes.is_empty() && excludes.contains(child_name.to_lowercase().as_str()) {
                continue;
            }
            let child = build_tree(
                child_num,
                dirs,
                children_of,
                ext_by_dir,
                excludes,
                &path.join(child_name),
            );
            node.size += child.size;
            node.alloc += child.alloc;
            node.files += child.files;
            node.children.push(child);
        }
    }
    node
}

struct HandleGuard(windows_sys::Win32::Foundation::HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_boot() -> [u8; 512] {
        let mut b = [0u8; 512];
        b[3..11].copy_from_slice(b"NTFS    ");
        b[0x0B] = 0x00;
        b[0x0C] = 0x02; // 512 B/sector
        b[0x0D] = 8; // 8 sectors/cluster → 4096
        b[0x30..0x38].copy_from_slice(&0x40000i64.to_le_bytes()); // MFT LCN
        b[0x40] = (-10i8) as u8; // 记录大小 2^10 = 1024
        b
    }

    /// 构造一条合法的 1024 字节 FILE 记录（含 fixup 与 $FILE_NAME 属性）。
    fn fake_record(name: &str, parent: u64, is_dir: bool, data_size: u64) -> Vec<u8> {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        // USA：offset 0x30，count 3（2 个扇区 + 序列号）
        rec[0x04] = 0x30;
        rec[0x06] = 3;
        rec[0x30] = 0xAA;
        rec[0x31] = 0xAA;
        rec[0x32] = 0x11; // 扇区 1 尾
        rec[0x33] = 0x22;
        rec[0x34] = 0x33; // 扇区 2 尾
        rec[0x35] = 0x44;
        rec[510] = 0xAA;
        rec[511] = 0xAA;
        rec[1022] = 0xAA;
        rec[1023] = 0xAA;
        // flags
        let flags: u16 = 0x01 | if is_dir { 0x02 } else { 0 };
        rec[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        // 第一个属性 offset 0x38
        rec[0x14] = 0x38;
        let mut pos = 0x38usize;

        // $DATA 属性（非驻留，真实大小 data_size）
        let data_attr_len = 0x48u16;
        rec[pos..pos + 4].copy_from_slice(&0x80u32.to_le_bytes());
        rec[pos + 4..pos + 8].copy_from_slice(&(data_attr_len as u32).to_le_bytes());
        rec[pos + 8] = 1; // non-resident
        rec[pos + 0x30..pos + 0x38].copy_from_slice(&data_size.to_le_bytes());
        pos += data_attr_len as usize;

        // $FILE_NAME 属性（驻留）
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let content_len = 0x42 + name_u16.len() * 2;
        let attr_len = 0x18 + content_len;
        rec[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
        rec[pos + 4..pos + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        rec[pos + 0x10..pos + 0x14].copy_from_slice(&(content_len as u32).to_le_bytes());
        rec[pos + 0x14] = 0x18;
        let c = pos + 0x18;
        rec[c..c + 8].copy_from_slice(&parent.to_le_bytes());
        let fn_flags: u32 = if is_dir { 0x1000_0000 } else { 0 };
        rec[c + 0x38..c + 0x3C].copy_from_slice(&fn_flags.to_le_bytes());
        rec[c + 0x40] = name_u16.len() as u8;
        rec[c + 0x41] = 1; // Win32 命名空间
        for (i, u) in name_u16.iter().enumerate() {
            rec[c + 0x42 + i * 2] = (u & 0xFF) as u8;
            rec[c + 0x42 + i * 2 + 1] = (u >> 8) as u8;
        }
        pos += attr_len;
        rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        rec
    }

    #[test]
    fn boot_sector_parses() {
        let info = parse_boot_sector(&fake_boot()).unwrap();
        assert_eq!(info.bytes_per_sector, 512);
        assert_eq!(info.bytes_per_cluster, 4096);
        assert_eq!(info.mft_lcn, 0x40000);
        assert_eq!(info.record_size, 1024);
    }

    #[test]
    fn fixup_restores_sector_tails() {
        let mut rec = fake_record("x", 5, true, 0);
        assert!(apply_fixup(&mut rec, 512));
        assert_eq!(rec[510], 0x11);
        assert_eq!(rec[511], 0x22);
        assert_eq!(rec[1022], 0x33);
        assert_eq!(rec[1023], 0x44);
        // 校验失败（序列号不匹配）→ 返回 false
        let mut bad = rec.clone();
        bad[510] = 0x00;
        assert!(!apply_fixup(&mut bad, 512));
    }

    #[test]
    fn runlist_parses_with_negative_delta() {
        // run1: lcn=0x1000, len=0x10（hdr=0x21：长度 1 字节、偏移 2 字节）
        // run2: delta=-0x800, len=0x20
        let data = [0x21u8, 0x10, 0x00, 0x10, 0x22, 0x20, 0x00, 0x00, 0xF8, 0x00];
        let runs = parse_runlist(&data);
        assert_eq!(runs, vec![(0x1000, 0x10), (0x800, 0x20)]);
    }

    #[test]
    fn record_parses_name_parent_size() {
        let mut rec = fake_record("Users", 5, true, 0);
        apply_fixup(&mut rec, 512);
        let r = parse_record(&rec).unwrap();
        assert!(r.is_dir);
        assert_eq!(r.name, "Users");
        assert_eq!(r.parent, 5);

        let mut frec = fake_record("big.iso", 42, false, 123456789);
        apply_fixup(&mut frec, 512);
        let f = parse_record(&frec).unwrap();
        assert!(!f.is_dir);
        assert_eq!(f.size, 123456789);
        assert_eq!(f.parent, 42);
    }
}
