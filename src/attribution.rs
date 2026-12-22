//! 应用归因：把目录树中的空间占用归属到具体应用。
//!
//! 数据来源（按可信度从高到低）：
//! 1. 注册表卸载项（HKLM/HKCU 的 Uninstall 键）的 DisplayName + InstallLocation + DisplayIcon；
//! 2. MSIX/商店应用：AppModel 仓库键的 PackageRootFolder + 数据目录合并；
//! 3. Program Files / Program Files (x86) 下未被覆盖的一级目录 → 便携应用；
//! 4. `AppData\Local|Roaming` 下的目录：名归一化后与已知应用模糊匹配则合并，
//!    否则较大的单列（来源 "AppData"），零头归入“其他 AppData”。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::model::Tree;

pub struct AppInfo {
    pub name: String,
    pub size: u64,
    pub files: u64,
    pub source: &'static str,
    /// 置信度：高=注册表/商店精确匹配；中=便携目录推断；低=AppData 启发式/未识别。
    pub confidence: &'static str,
    /// 对应目录树节点（用于点击定位），仅注册表/商店/便携应用有。
    pub node: Option<usize>,
    /// 图标来源（注册表 DisplayIcon，已展开环境变量），供 UI 提取 exe 图标。
    pub icon_path: Option<PathBuf>,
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

/// 展开路径中的常见环境变量（%SystemRoot% 等）。
fn expand_env_vars(s: &str) -> String {
    let mut out = s.to_owned();
    for var in [
        "SystemRoot",
        "windir",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "LOCALAPPDATA",
        "ProgramData",
        "USERPROFILE",
    ] {
        if let Ok(val) = std::env::var(var) {
            out = out.replace(&format!("%{var}%"), &val);
        }
    }
    out
}

/// 解析注册表 DisplayIcon 值：去引号、去掉尾部 ",0" 图标索引、展开环境变量。
fn parse_icon_path(raw: &str) -> Option<PathBuf> {
    let s = raw.trim().trim_matches('"');
    if s.is_empty() {
        return None;
    }
    // 去掉 ",<index>" 后缀
    let s = match s.rfind(',') {
        Some(i) if s[i + 1..].trim().chars().all(|c| c.is_ascii_digit() || c == '-') => {
            s[..i].trim().trim_matches('"')
        }
        _ => s,
    };
    let expanded = expand_env_vars(s);
    let p = PathBuf::from(expanded);
    if p.is_absolute() {
        Some(p)
    } else {
        None
    }
}

struct UninstallEntry {
    name: String,
    location: String,
    icon: Option<PathBuf>,
}

/// 读取注册表卸载项（显示名 / 安装位置 / 图标路径）。
#[cfg(windows)]
fn read_uninstall_entries() -> Vec<UninstallEntry> {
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
            let icon_raw: String = entry.get_value("DisplayIcon").unwrap_or_default();
            out.push(UninstallEntry {
                name: display,
                location,
                icon: parse_icon_path(&icon_raw),
            });
        }
    }
    out
}

#[cfg(not(windows))]
fn read_uninstall_entries() -> Vec<UninstallEntry> {
    Vec::new()
}

/// MSIX/商店应用：(显示名, 安装目录, PackageFamilyName)。
/// 数据源：HKCU 的 AppModel 仓库键（无需管理员）。
#[cfg(windows)]
fn read_appx_packages() -> Vec<(String, String, String)> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let key = match RegKey::predef(HKEY_CURRENT_USER).open_subkey(
        "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\Repository\\Packages",
    ) {
        Ok(k) => k,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for full_name in key.enum_keys().flatten() {
        let Ok(entry) = key.open_subkey(&full_name) else {
            continue;
        };
        let root: String = entry.get_value("PackageRootFolder").unwrap_or_default();
        if root.is_empty() {
            continue;
        }
        // PackageFullName = Name_Version_Arch_ResourceId_PublisherHash
        let parts: Vec<&str> = full_name.split('_').collect();
        let name = parts.first().unwrap_or(&"").to_string();
        let pfn = if parts.len() >= 5 {
            format!("{}_{}", parts[0], parts[4])
        } else {
            full_name.clone()
        };
        if name.is_empty() {
            continue;
        }
        out.push((name, root, pfn));
    }
    out
}

#[cfg(not(windows))]
fn read_appx_packages() -> Vec<(String, String, String)> {
    Vec::new()
}

/// 在应用安装目录里找主程序 exe（供提取图标）：
/// 顶层 + 第一层子目录内，名称与应用名匹配的优先，否则取体积最大的 exe。
pub fn find_app_icon_exe(dir: &std::path::Path, app_name: &str) -> Option<PathBuf> {
    let norm_app = normalize(app_name);
    let mut best: Option<(i32, u64, PathBuf)> = None; // (匹配分, 体积, 路径)
    // BFS 两层子目录（如 Adobe\Adobe Photoshop 2025\），目录总量封顶 256
    let mut dirs: Vec<PathBuf> = vec![dir.to_path_buf()];
    let mut frontier: Vec<PathBuf> = vec![dir.to_path_buf()];
    for _ in 0..2 {
        let mut next = Vec::new();
        for d in &frontier {
            if let Ok(rd) = std::fs::read_dir(d) {
                for e in rd.flatten().take(48) {
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        next.push(e.path());
                    }
                }
            }
            if dirs.len() + next.len() >= 256 {
                break;
            }
        }
        if next.is_empty() {
            break;
        }
        dirs.extend(next.iter().take(256usize.saturating_sub(dirs.len())).cloned());
        frontier = next;
    }
    for d in &dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let is_exe = p
                .extension()
                .map(|x| x.eq_ignore_ascii_case("exe"))
                .unwrap_or(false);
            if !is_exe {
                continue;
            }
            let stem = p
                .file_stem()
                .map(|s| normalize(&s.to_string_lossy()))
                .unwrap_or_default();
            let name_hit = !stem.is_empty()
                && norm_app.len() >= 3
                && (norm_app.contains(&stem) || stem.contains(&norm_app));
            let score = if name_hit { 2 } else { 0 };
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            let better = match &best {
                None => true,
                Some((s, sz, _)) => score > *s || (score == *s && size > *sz),
            };
            if better {
                best = Some((score, size, p));
            }
        }
    }
    best.map(|(_, _, p)| p)
}

/// 分析目录树，输出按占用降序的应用列表。
pub fn analyze(tree: &Tree) -> Vec<AppInfo> {
    // 路径 → 节点 id 索引：DFS 一次、前缀逐级下传，避免逐节点重建完整路径。
    // 同时记录 AppData\Local|Roaming 目录的节点 id，供第 4 步 O(1) 判断父目录。
    let mut by_path: HashMap<String, usize> = HashMap::with_capacity(tree.nodes.len());
    let mut appdata_parents: HashSet<usize> = HashSet::new();
    let mut stack = vec![(tree.root, tree.path_of(tree.root))];
    while let Some((id, p)) = stack.pop() {
        let pk = path_key(&p);
        if pk.ends_with("\\appdata\\local") || pk.ends_with("\\appdata\\roaming") {
            appdata_parents.insert(id);
        }
        by_path.insert(pk, id);
        for &c in &tree.node(id).children {
            stack.push((c, p.join(tree.node(c).name.as_str())));
        }
    }
    let root_path = path_key(&tree.path_of(tree.root));

    let entries = read_uninstall_entries();
    let mut apps: Vec<AppInfo> = Vec::new();
    let mut claimed: HashSet<usize> = HashSet::new();

    // 1. 注册表卸载项：安装位置精确匹配树中节点
    for e in &entries {
        if e.location.is_empty() {
            continue;
        }
        let key = path_key(&PathBuf::from(&e.location));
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
                name: e.name.clone(),
                size: n.size,
                files: n.files,
                source: "已安装",
                confidence: "高",
                node: Some(id),
                icon_path: e.icon.clone(),
            });
        }
    }

    // 2. MSIX/商店应用：安装目录匹配 + 数据目录（Packages\<PFN>）合并
    let localappdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
    for (name, root, pfn) in read_appx_packages() {
        let key = path_key(&PathBuf::from(&root));
        if !key.starts_with(&root_path) {
            continue;
        }
        let Some(&id) = by_path.get(&key) else {
            continue;
        };
        if claimed.contains(&id) {
            continue;
        }
        claimed.insert(id);
        let n = tree.node(id);
        let mut size = n.size;
        let mut files = n.files;
        // 数据目录：%LOCALAPPDATA%\Packages\<PFN>（仅当前用户）
        if !localappdata.is_empty() {
            let data = PathBuf::from(&localappdata).join("Packages").join(&pfn);
            let data_key = path_key(&data);
            if data_key.starts_with(&root_path) {
                if let Some(&did) = by_path.get(&data_key) {
                    if claimed.insert(did) {
                        let dn = tree.node(did);
                        size += dn.size;
                        files += dn.files;
                    }
                }
            }
        }
        apps.push(AppInfo {
            name,
            size,
            files,
            source: "商店应用",
            confidence: "高",
            node: Some(id),
            icon_path: None,
        });
    }

    // 3. Program Files 下未被认领的一级目录 → 便携应用
    for pf in ["Program Files", "Program Files (x86)"] {
        let pf_path = format!("{}\\{}", root_path, pf.to_lowercase());
        if let Some(&pf_id) = by_path.get(&pf_path) {
            // 系统/共享组件容器目录不算应用（如 Common Files、Windows Kits）
            const PF_GENERIC: &[&str] = &[
                "common files",
                "microsoft",
                "windows",
                "windows kits",
                "internet explorer",
                "dotnet",
                "reference assemblies",
                "modifiablewindowsapps",
                "windows defender",
            ];
            for &child in &tree.node(pf_id).children {
                if claimed.contains(&child) {
                    continue;
                }
                let n = tree.node(child);
                if PF_GENERIC.contains(&n.name.to_lowercase().as_str()) {
                    continue; // 不 claimed、不入列表
                }
                claimed.insert(child);
                apps.push(AppInfo {
                    name: n.name.clone(),
                    size: n.size,
                    files: n.files,
                    source: "便携应用",
                    confidence: "中",
                    node: Some(child),
                    icon_path: None,
                });
            }
        }
    }

    // 4. AppData\Local|Roaming 下一级目录：模糊匹配已知应用，否则单列/汇总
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
        if claimed.contains(&id) {
            continue;
        }
        // 父目录是 AppData\Local|Roaming 才参与归因（DFS 时已收集这些父节点 id）
        if !appdata_parents.contains(&n.parent) {
            continue;
        }
        // 包管理器缓存/通用容器目录不算应用，直接归入“其他”
        const APPDATA_GENERIC: &[&str] = &[
            "npm", "npm-cache", "programs", "packages", "temp", "cache", "caches",
            "nuget", "pip", "yarn", "deno", "microsoft",
        ];
        if APPDATA_GENERIC.contains(&n.name.to_lowercase().as_str()) {
            other_size += n.size;
            other_files += n.files;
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
                    icon_path: None,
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
            icon_path: None,
        });
    }

    apps.sort_by(|a, b| b.size.cmp(&a.size));
    apps
}
