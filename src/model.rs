//! 目录树数据模型：使用 arena（Vec + 索引）存储，避免深递归的 Box 树。

use std::path::PathBuf;

/// 大小口径：逻辑大小（文件长度之和）/ 实际占用（磁盘分配大小）。
/// 实际占用仅 MFT 模式有区分；walker 模式下 alloc 等于逻辑大小。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SizeMetric {
    Logical,
    Allocated,
}

#[derive(Debug, Default)]
pub struct DirNode {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    /// 实际占用（磁盘分配大小）子树和；walker 模式下等于 size。
    pub alloc: u64,
    pub files: u64,
    pub parent: usize,
    pub children: Vec<usize>,
    /// 直属文件的扩展名分布：(扩展名 id, 文件数, 字节)，id 由 ScanCounter 分配。
    pub ext_own: Vec<(u32, u64, u64)>,
}

impl DirNode {
    /// 按口径取大小。
    pub fn metric_size(&self, m: SizeMetric) -> u64 {
        match m {
            SizeMetric::Logical => self.size,
            SizeMetric::Allocated => self.alloc,
        }
    }
}

/// 路径归一化键：小写 + 去尾部反斜杠（用于监听事件路径与树节点匹配）。
pub fn path_key(p: &std::path::Path) -> String {
    let s = p.to_string_lossy().to_lowercase();
    s.trim_end_matches('\\').to_owned()
}

#[derive(Debug, Default)]
pub struct Tree {
    pub nodes: Vec<DirNode>,
    pub root: usize,
}

impl Tree {
    pub fn node(&self, id: usize) -> &DirNode {
        &self.nodes[id]
    }

    /// 向上找到该节点所属的一级子目录 id（用于树图着色）。
    pub fn top_level(&self, mut id: usize) -> usize {
        if id == self.root {
            return id;
        }
        while self.nodes[id].parent != self.root {
            let parent = self.nodes[id].parent;
            if parent == id {
                break;
            }
            id = parent;
        }
        id
    }

    /// 收集 id 到根的路径（含根本身），用于面包屑导航。
    pub fn ancestors(&self, id: usize) -> Vec<usize> {
        let mut chain = vec![id];
        let mut cur = id;
        while cur != self.root {
            let parent = self.nodes[cur].parent;
            if parent == cur {
                break;
            }
            chain.push(parent);
            cur = parent;
        }
        chain.reverse();
        chain
    }
}

/// 人类可读的大小格式化（二进制单位）。
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, UNITS[i])
}
