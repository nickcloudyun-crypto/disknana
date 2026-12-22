//! 清理建议：按静态规则在目录树中查找常见可清理位置。
//!
//! 设计原则：只“建议 + 打开位置”，不替用户删除任何文件；
//! 唯一的主动操作是清空回收站（走 SHEmptyRecycleBinW，由 Windows 弹确认框）。

use std::path::PathBuf;

use crate::model::Tree;

pub struct CleanItem {
    pub title: String,
    pub path: PathBuf,
    pub size: u64,
    /// 对应目录树节点（用于“在树图中查看”）。
    pub node: Option<usize>,
}

/// 生成清理建议（只列出实际存在且非空的位置）。
pub fn suggestions(tree: &Tree, drive: char) -> Vec<CleanItem> {
    // 固定规则：相对盘根的路径 → 说明
    let fixed: [(&str, &str); 2] = [
        ("Windows\\Temp", "Windows 临时文件"),
        (
            "Windows\\SoftwareDistribution\\Download",
            "Windows Update 下载缓存",
        ),
    ];
    let root = format!("{}:", drive.to_ascii_uppercase());

    let mut items: Vec<CleanItem> = Vec::new();
    for (rel, title) in fixed {
        let path = PathBuf::from(format!("{}\\{}", root, rel));
        if let Some(id) = find_by_path(tree, &path) {
            let n = tree.node(id);
            if n.size > 0 {
                items.push(CleanItem {
                    title: title.to_owned(),
                    path,
                    size: n.size,
                    node: Some(id),
                });
            }
        }
    }

    // 各用户的临时目录：…\AppData\Local\Temp（按名字预筛，命中才重建路径）
    for (id, n) in tree.nodes.iter().enumerate() {
        if !n.name.eq_ignore_ascii_case("temp") || n.size == 0 {
            continue;
        }
        let path = tree.path_of(id);
        let key = path.to_string_lossy().to_lowercase();
        if key.ends_with("\\appdata\\local\\temp") {
            let user = key
                .split('\\')
                .nth(2)
                .map(|s| s.to_owned())
                .unwrap_or_default();
            items.push(CleanItem {
                title: format!("用户临时文件（{}）", user),
                path,
                size: n.size,
                node: Some(id),
            });
        }
    }

    items.sort_by(|a, b| b.size.cmp(&a.size));
    items
}

/// 按完整路径找节点：从根向下逐级按目录名（不区分大小写）匹配，O(深度)。
fn find_by_path(tree: &Tree, path: &std::path::Path) -> Option<usize> {
    let root_key = tree
        .path_of(tree.root)
        .to_string_lossy()
        .to_lowercase()
        .trim_end_matches('\\')
        .to_owned();
    let key = path.to_string_lossy().to_lowercase();
    let key = key.trim_end_matches('\\');
    if key == root_key {
        return Some(tree.root);
    }
    let rel = key.strip_prefix(&root_key)?.trim_start_matches('\\');
    let mut cur = tree.root;
    for seg in rel.split('\\') {
        let next = tree
            .node(cur)
            .children
            .iter()
            .find(|&&c| tree.node(c).name.to_lowercase() == seg)?;
        cur = *next;
    }
    Some(cur)
}

/// 清空指定盘的回收站。不带 NOCONFIRMATION 标志，由 Windows 自己弹确认框；
/// 用户取消时返回非 0，此处视为“未清空”而非错误。
#[cfg(windows)]
pub fn empty_recycle_bin(drive: char) -> bool {
    use windows_sys::Win32::UI::Shell::SHEmptyRecycleBinW;
    let root: Vec<u16> = format!("{}:\\", drive)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), root.as_ptr(), 0) };
    hr == 0
}
