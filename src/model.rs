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
    /// 目录名；根节点例外，存完整根路径（如 "C:\"），供路径重建使用。
    pub name: String,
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

    /// 由父链 + 各节点目录名重建完整路径（根节点的 name 即完整根路径）。
    /// 只在需要路径的交互点调用（定位/打开/导出），避免每节点常驻一份完整路径。
    pub fn path_of(&self, id: usize) -> PathBuf {
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = id;
        while cur != self.root {
            let n = &self.nodes[cur];
            parts.push(n.name.as_str());
            let p = n.parent;
            if p == cur || p >= self.nodes.len() {
                break;
            }
            cur = p;
        }
        let root = &self.nodes[self.root].name;
        if parts.is_empty() {
            return PathBuf::from(root.as_str());
        }
        let mut s =
            String::with_capacity(root.len() + parts.iter().map(|p| p.len() + 1).sum::<usize>());
        s.push_str(root.trim_end_matches('\\'));
        for part in parts.iter().rev() {
            s.push('\\');
            s.push_str(part);
        }
        PathBuf::from(s)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tree() -> Tree {
        // C:\ ── Users ── Alice
        let mut tree = Tree::default();
        tree.root = 0;
        tree.nodes.push(DirNode {
            name: "C:\\".to_owned(),
            parent: 0,
            children: vec![1],
            ..Default::default()
        });
        tree.nodes.push(DirNode {
            name: "Users".to_owned(),
            parent: 0,
            children: vec![2],
            ..Default::default()
        });
        tree.nodes.push(DirNode {
            name: "Alice".to_owned(),
            parent: 1,
            ..Default::default()
        });
        tree
    }

    #[test]
    fn path_of_reconstructs_from_parent_chain() {
        let tree = mk_tree();
        assert_eq!(tree.path_of(0), PathBuf::from(r"C:\"));
        assert_eq!(tree.path_of(1), PathBuf::from(r"C:\Users"));
        assert_eq!(tree.path_of(2), PathBuf::from(r"C:\Users\Alice"));
    }

    #[test]
    fn path_of_folder_root_keeps_full_path() {
        let mut tree = Tree::default();
        tree.root = 0;
        tree.nodes.push(DirNode {
            name: r"D:\foo".to_owned(),
            parent: 0,
            children: vec![1],
            ..Default::default()
        });
        tree.nodes.push(DirNode {
            name: "bar".to_owned(),
            parent: 0,
            ..Default::default()
        });
        assert_eq!(tree.path_of(0), PathBuf::from(r"D:\foo"));
        assert_eq!(tree.path_of(1), PathBuf::from(r"D:\foo\bar"));
    }
}

