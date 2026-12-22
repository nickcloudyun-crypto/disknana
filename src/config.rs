//! 用户配置：排除规则（excludes.txt），存放在 %LOCALAPPDATA%\Disknana。
//!
//! 格式：每行一个目录/文件名（不区分大小写），`#` 开头为注释。
//! 命中规则的条目在扫描时跳过（不递归、不计大小）。

use std::collections::HashSet;
use std::path::PathBuf;

pub fn excludes_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("excludes.txt"))
}

/// 应用数据目录（%LOCALAPPDATA%\Disknana）。
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Disknana"))
}

/// 读取排除规则原文（文件不存在时返回带注释的模板）。
pub fn load_excludes() -> String {
    excludes_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| {
            "# 每行一个要跳过的目录/文件名（不区分大小写），# 开头为注释\n\
             # 例如：\n\
             # node_modules\n\
             # .git\n"
            .to_owned()
        })
}

pub fn save_excludes(text: &str) -> std::io::Result<()> {
    let Some(path) = excludes_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "无法定位 %LOCALAPPDATA%",
        ));
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
}

fn theme_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("Disknana").join("theme.txt"))
}

/// 读取主题设置：true = 深色，None = 未设置。
pub fn load_theme() -> Option<bool> {
    match std::fs::read_to_string(theme_path()?).ok()?.trim() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// 保存主题设置（失败静默，不阻塞界面）。
pub fn save_theme(dark: bool) {
    if let Some(path) = theme_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, if dark { "dark" } else { "light" });
    }
}

/// 解析为匹配用的小写名称集合。
pub fn parse_excludes(text: &str) -> HashSet<String> {
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_skips_comments_and_lowercases() {
        let set = parse_excludes("# comment\nNode_Modules\n\n  .git  \n");
        assert!(set.contains("node_modules"));
        assert!(set.contains(".git"));
        assert_eq!(set.len(), 2);
    }
}
