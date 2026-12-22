//! 扫描历史与趋势：每次扫描完成把一级目录大小追加到 CSV，
//! 趋势视图对比同一盘最近两次扫描，按增量绝对值排序。
//!
//! 存储：`%LOCALAPPDATA%\Disknana\history.csv`
//! 格式：`时间戳(unix 秒),盘符,"路径",大小`（不依赖 chrono，时间以“x 前”展示）。

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

fn history_file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("Disknana").join("history.csv"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 追加一次扫描结果：entries 为 (路径, 大小)，含根目录本身。
pub fn append(drive: char, entries: &[(String, u64)]) {
    let Some(file) = history_file() else { return };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
    else {
        return;
    };
    let ts = now_unix();
    let drive = drive.to_ascii_uppercase();
    for (path, size) in entries {
        let _ = writeln!(f, "{},{},\"{}\",{}", ts, drive, path.replace('"', "\"\""), size);
    }
}

pub struct TrendRow {
    pub path: String,
    pub prev: u64,
    pub cur: u64,
}

pub struct Trend {
    /// 上一次扫描距现在的秒数。
    pub prev_age_secs: u64,
    /// 本次扫描距现在的秒数（通常≈0）。
    pub cur_age_secs: u64,
    pub rows: Vec<TrendRow>,
}

/// 读取历史，取该盘最近两次不同时间戳的记录做对比。
/// 历史不足两次时返回 None。
pub fn load_trend(drive: char) -> Option<Trend> {
    let file = history_file()?;
    let text = std::fs::read_to_string(file).ok()?;
    let drive = drive.to_ascii_uppercase();

    // ts -> { path -> size }
    let mut runs: Vec<(u64, HashMap<String, u64>)> = Vec::new();
    for line in text.lines() {
        let (ts, d, path, size) = parse_line(line)?;
        if d != drive {
            continue;
        }
        match runs.iter_mut().find(|(t, _)| *t == ts) {
            Some((_, map)) => {
                map.insert(path, size);
            }
            None => {
                let mut map = HashMap::new();
                map.insert(path, size);
                runs.push((ts, map));
            }
        }
    }
    if runs.len() < 2 {
        return None;
    }
    runs.sort_by_key(|(t, _)| *t);
    let (prev_ts, prev) = &runs[runs.len() - 2];
    let (cur_ts, cur) = &runs[runs.len() - 1];

    let mut rows: Vec<TrendRow> = Vec::new();
    for (path, &cur_size) in cur {
        let prev_size = prev.get(path).copied().unwrap_or(0);
        rows.push(TrendRow {
            path: path.clone(),
            prev: prev_size,
            cur: cur_size,
        });
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.cur.abs_diff(r.prev)));

    let now = now_unix();
    Some(Trend {
        prev_age_secs: now.saturating_sub(*prev_ts),
        cur_age_secs: now.saturating_sub(*cur_ts),
        rows,
    })
}

/// 解析一行 CSV：`ts,drive,"path",size`（路径内含双写引号转义）。
fn parse_line(line: &str) -> Option<(u64, char, String, u64)> {
    let (ts, rest) = line.split_once(',')?;
    let ts: u64 = ts.trim().parse().ok()?;
    let (d, rest) = rest.split_once(',')?;
    let drive = d.trim().chars().next()?;
    let rest = rest.trim();
    let (path, size) = if let Some(inner) = rest.strip_prefix('"') {
        // 找未转义的收尾引号：",size
        let end = inner.rfind("\",")?;
        let path = inner[..end].replace("\"\"", "\"");
        let size: u64 = inner[end + 2..].trim().parse().ok()?;
        (path, size)
    } else {
        let (p, s) = rest.rsplit_once(',')?;
        (p.to_owned(), s.trim().parse().ok()?)
    };
    Some((ts, drive, path, size))
}

/// 读取某盘每次扫描的根目录总大小序列（按时间升序），用于趋势折线图。
pub fn load_series(drive: char) -> Vec<(u64, u64)> {
    let Some(file) = history_file() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let drive = drive.to_ascii_uppercase();
    let root_key = format!("{}:", drive);
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for line in text.lines() {
        let Some((ts, d, path, size)) = parse_line(line) else {
            continue;
        };
        if d == drive && path.trim_end_matches('\\') == root_key {
            runs.push((ts, size));
        }
    }
    runs.sort_by_key(|(ts, _)| *ts);
    runs
}

/// “x 前”的人类可读时长。
pub fn age_text(secs: u64) -> String {
    if secs < 3600 {
        format!("{} 分钟前", (secs / 60).max(1))
    } else if secs < 86400 {
        format!("{} 小时前", secs / 3600)
    } else {
        format!("{} 天前", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_line() {
        let (ts, d, p, s) = parse_line("1700000000,C,\"C:\\Users\",12345").unwrap();
        assert_eq!(ts, 1700000000);
        assert_eq!(d, 'C');
        assert_eq!(p, "C:\\Users");
        assert_eq!(s, 12345);
    }

    #[test]
    fn parse_escaped_quote() {
        let (_, _, p, _) = parse_line("1,C,\"C:\\a\"\"b\",7").unwrap();
        assert_eq!(p, "C:\\a\"b");
    }
}
