//! CLI 子命令：`scan` / `report`，便于脚本化（运维场景）。
//!
//! 用法：
//!   disknana scan [盘符]                 扫描并打印目录大小与 Top 大文件
//!   disknana report [盘符] [--format csv|json] [--top N]
//!                                        输出一级目录报告到 stdout（默认 csv）
//!
//! 输出编码为 UTF-8；Windows 控制台建议先 `chcp 65001`。

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::model::{fmt_size, Tree};
use crate::scanner::{ScanCounter, ScanMsg};
use crate::{mft, scanner};

/// 入口：返回进程退出码。
pub fn run(args: &[String]) -> i32 {
    let Some(cmd) = args.first() else {
        usage();
        return 2;
    };
    match cmd.as_str() {
        "scan" => {
            let letter = parse_drive(args.get(1));
            let top = parse_usize(args, "--top", 20);
            cmd_scan(letter, top)
        }
        "report" => {
            let letter = parse_drive(args.get(1));
            let format = parse_string(args, "--format", "csv");
            cmd_report(letter, &format)
        }
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        _ => {
            usage();
            2
        }
    }
}

fn usage() {
    eprintln!("Disknana — Windows 磁盘占用分析");
    eprintln!();
    eprintln!("用法:");
    eprintln!("  disknana                         启动图形界面");
    eprintln!("  disknana scan [盘符] [--top N]   扫描并打印摘要与 Top N 大文件（默认 C, 20）");
    eprintln!("  disknana report [盘符] [--format csv|json]");
    eprintln!("                                   输出一级目录报告到 stdout（默认 csv）");
}

/// 从 "C:" / "C" / "C:\\" 形式解析盘符，默认 C。
fn parse_drive(arg: Option<&String>) -> char {
    arg.and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C')
}

fn parse_usize(args: &[String], flag: &str, default: usize) -> usize {
    args.windows(2)
        .find(|w| w[0] == flag)
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(default)
}

fn parse_string<'a>(args: &'a [String], flag: &str, default: &'a str) -> &'a str {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
        .unwrap_or(default)
}

/// 同步执行一次完整扫描，返回目录树与计数器。
fn run_scan(letter: char) -> (Tree, Arc<ScanCounter>, f64) {
    let counter = Arc::new(ScanCounter::default());
    let cancel = AtomicBool::new(false);
    let excludes = crate::config::parse_excludes(&crate::config::load_excludes());
    let root = PathBuf::from(format!("{}:\\", letter));
    let (tx, rx) = mpsc::channel();

    let c2 = counter.clone();
    let started = std::time::Instant::now();
    let worker = std::thread::spawn(move || {
        if !mft::scan(letter, &cancel, &c2, &tx, &excludes) {
            scanner::scan(root, &cancel, &c2, &tx, &excludes);
        }
    });

    let mut tree = Tree::default();
    for msg in rx {
        match msg {
            ScanMsg::Root(raw) => {
                let root = scanner::append_tree(&mut tree, raw, 0);
                tree.root = root;
            }
            ScanMsg::Dir(raw) => {
                let root = tree.root;
                let id = scanner::append_tree(&mut tree, raw, root);
                let (size, files) = (tree.nodes[id].size, tree.nodes[id].files);
                tree.nodes[root].children.push(id);
                tree.nodes[root].size += size;
                tree.nodes[root].files += files;
            }
            ScanMsg::Done => break,
        }
    }
    let _ = worker.join();
    (tree, counter, started.elapsed().as_secs_f64())
}

fn cmd_scan(letter: char, top: usize) -> i32 {
    eprintln!("正在扫描 {}: …", letter);
    let (tree, counter, secs) = run_scan(letter);
    if tree.nodes.is_empty() {
        eprintln!("扫描失败：盘符不存在或不可访问");
        return 1;
    }
    let root = tree.node(tree.root);
    println!("卷 {}: 总计 {}，{} 个文件，用时 {:.1}s", letter, fmt_size(root.size), root.files, secs);
    println!();
    println!("{:<12} {:>10}  目录", "大小", "文件数");
    let mut children = root.children.clone();
    children.sort_by_key(|&c| std::cmp::Reverse(tree.node(c).size));
    for c in children {
        let n = tree.node(c);
        println!("{:<12} {:>10}  {}", fmt_size(n.size), n.files, tree.path_of(c).display());
    }

    // Top N 大文件
    let mut top_files: Vec<(u64, PathBuf)> = {
        let heap = counter.top_files.lock().unwrap();
        heap.iter().map(|r| ((r.0).0, (r.0).1.clone())).collect()
    };
    top_files.sort_by(|a, b| b.0.cmp(&a.0));
    top_files.truncate(top);
    if !top_files.is_empty() {
        println!();
        println!("Top {} 大文件:", top_files.len());
        for (size, path) in top_files {
            println!("{:<12} {}", fmt_size(size), path.display());
        }
    }
    0
}

fn cmd_report(letter: char, format: &str) -> i32 {
    let (tree, _counter, _secs) = run_scan(letter);
    if tree.nodes.is_empty() {
        eprintln!("扫描失败：盘符不存在或不可访问");
        return 1;
    }
    let root = tree.node(tree.root);
    let mut children = root.children.clone();
    children.sort_by_key(|&c| std::cmp::Reverse(tree.node(c).size));

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match format {
        "json" => {
            let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(out, "[");
            let last = children.len().saturating_sub(1);
            for (i, c) in children.iter().enumerate() {
                let n = tree.node(*c);
                let comma = if i == last { "" } else { "," };
                let _ = writeln!(
                    out,
                    "  {{\"path\": \"{}\", \"size_bytes\": {}, \"file_count\": {}}}{}",
                    esc(&tree.path_of(*c).to_string_lossy()),
                    n.size,
                    n.files,
                    comma
                );
            }
            let _ = writeln!(out, "]");
        }
        _ => {
            let _ = writeln!(out, "路径,大小(字节),大小,文件数");
            for c in children {
                let n = tree.node(c);
                let path = tree.path_of(c).to_string_lossy().into_owned();
                let field = if path.contains([',', '"']) {
                    format!("\"{}\"", path.replace('"', "\"\""))
                } else {
                    path
                };
                let _ = writeln!(out, "{},{},{},{}", field, n.size, fmt_size(n.size), n.files);
            }
        }
    }
    0
}
