//! 应用归因：把目录树中的空间占用归属到具体应用。
//!
//! 数据来源（按可信度从高到低）：
//! 1. 注册表卸载项（HKLM/HKCU 的 Uninstall 键）的 DisplayName + InstallLocation；
//! 2. Program Files / Program Files (x86) 下未被注册表覆盖的一级目录 → 便携应用；
//! 3. `AppData\Local|Roaming` 下的目录：名归一化后与已注册应用模糊匹配则合并，
//!    否则较大的单列（来源 "AppData"），零头归入“其他 AppData”。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::model::Tree;

pub struct AppInfo {
    pub name: String,
    pub size: u64,
    pub files: u64,
    pub source: &'static str,
    /// 置信度：高=注册表精确匹配；中=便携目录推断；低=AppData 启发式/未识别。
    pub confidence: &'static str,
    /// 对应目录树节点（用于点击定位），仅注册表/便携应用有。
    pub node: Option<usize>,
}

/// 归一化名称：仅保留字母数字（含 CJK），全小写，用于模糊匹配。
fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 路径归一化键：小写 + 去尾部反斜杠。
fn path_key(p: &std::path::Path) -> String {
    let s = p.to_string_lossy().to_lowercase();
    s.trim_end_matches('\\').to_owned()
}

/// 读取注册表卸载项，返回 (显示名, 安装位置) 列表（安装位置可能为空字符串）。
#[cfg(windows)]
fn read_uninstall_entries() -> Vec<(String, String)> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    let roots = [
        (
            HKEY_LOCAL_MACHINE,
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
        (
            HKEY_LOCAL_MACHINE,
            "SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
        (
            HKEY_CURRENT_USER,
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        ),
    ];
    let mut out = Vec::new();
    for (hkey, sub) in roots {
        let Ok(key) = RegKey::predef(hkey).open_subkey(sub) else {
            continue;
        };
        for name in key.enum_keys().flatten() {
            let Ok(entry) = key.open_subkey(&name) else {
                continue;
            };
            let display: String = entry.get_value("DisplayName").unwrap_or_default();
            if display.is_empty() {
                continue;
            }
            let location: String = entry.get_value("InstallLocation").unwrap_or_default();
            out.push((display, location));
        }
    }
    out
}

#[cfg(not(windows))]
fn read_uninstall_entries() -> Vec<(String, String)> {
    Vec::new()
}

/// 分析目录树，输出按占用降序的应用列表。
pub fn analyze(tree: &Tree) -> Vec<AppInfo> {
    let root_path = path_key(&tree.node(tree.root).path);

    // 路径 → 节点 id 索引
    let mut by_path: HashMap<String, usize> = HashMap::with_capacity(tree.nodes.len());
    for (id, n) in tree.nodes.iter().enumerate() {
        by_path.insert(path_key(&n.path), id);
    }

    let entries = read_uninstall_entries();
    let mut apps: Vec<AppInfo> = Vec::new();
    let mut claimed: HashSet<usize> = HashSet::new();

    // 1. 注册表卸载项：安装位置精确匹配树中节点
    for (display, location) in &entries {
        if location.is_empty() {
            continue;
        }
        let loc = PathBuf::from(location);
        let key = path_key(&loc);
        // 只归因当前扫描的盘
        if !key.starts_with(&root_path) {
            continue;
        }
        if let Some(&id) = by_path.get(&key) {
            if claimed.contains(&id) {
                continue;
            }
            claimed.insert(id);
            let n = tree.node(id);
            apps.push(AppInfo {
                name: display.clone(),
                size: n.size,
                files: n.files,
                source: "已安装",
                confidence: "高",
                node: Some(id),
            });
        }
    }

    // 2. Program Files 下未被认领的一级目录 → 便携应用
    for pf in ["Program Files", "Program Files (x86)"] {
        let pf_path = format!("{}\\{}", root_path, pf.to_lowercase());
        if let Some(&pf_id) = by_path.get(&pf_path) {
            for &child in &tree.node(pf_id).children {
                if claimed.contains(&child) {
                    continue;
                }
                claimed.insert(child);
                let n = tree.node(child);
                apps.push(AppInfo {
                    name: n.name.clone(),
                    size: n.size,
                    files: n.files,
                    source: "便携应用",
                    confidence: "中",
                    node: Some(child),
                });
            }
        }
    }

    // 3. AppData\Local|Roaming 下一级目录：模糊匹配已注册应用，否则单列/汇总
    let mut norm_names: Vec<(String, usize)> = apps
        .iter()
        .enumerate()
        .map(|(i, a)| (normalize(&a.name), i))
        .filter(|(n, _)| n.len() >= 3)
        .collect();
    norm_names.sort_by(|a, b| b.0.len().cmp(&a.0.len())); // 长名优先，避免短名误吞

    let mut other_size: u64 = 0;
    let mut other_files: u64 = 0;
    const MIN_APPDATA_ENTRY: u64 = 512 * 1024 * 1024; // 低于 512MB 的未匹配项归入“其他”

    for (id, n) in tree.nodes.iter().enumerate() {
        let parent = tree.node(n.parent);
        let pk = path_key(&parent.path);
        if !(pk.ends_with("\\appdata\\local") || pk.ends_with("\\appdata\\roaming")) {
            continue;
        }
        let norm = normalize(&n.name);
        let matched = if norm.len() >= 3 {
            norm_names
                .iter()
                .find(|(app, _)| norm.contains(app.as_str()) || app.contains(norm.as_str()))
                .map(|(_, i)| *i)
        } else {
            None
        };
        match matched {
            Some(i) => {
                apps[i].size += n.size;
                apps[i].files += n.files;
            }
            None if n.size >= MIN_APPDATA_ENTRY => {
                apps.push(AppInfo {
                    name: n.name.clone(),
                    size: n.size,
                    files: n.files,
                    source: "AppData",
                    confidence: "低",
                    node: Some(id),
                });
            }
            None => {
                other_size += n.size;
                other_files += n.files;
            }
        }
    }
    if other_size > 0 {
        apps.push(AppInfo {
            name: "（其他 AppData 数据）".to_owned(),
            size: other_size,
            files: other_files,
            source: "AppData",
            confidence: "低",
            node: None,
        });
    }

    apps.sort_by(|a, b| b.size.cmp(&a.size));
    apps
}
