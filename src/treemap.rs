//! Squarified Treemap 布局算法（Bruls et al., 2000）。
//! 纯几何计算，不依赖 egui，便于单元测试。

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn shortest_side(self) -> f32 {
        self.w.min(self.h)
    }
    pub fn area(self) -> f32 {
        self.w * self.h
    }
}

/// 输入：`(条目 id, 大小)` 列表 + 外接矩形。
/// 输出：`(条目 id, 矩形)` 列表。条目按大小降序排列，面积与大小成正比。
pub fn squarify(items: &[(usize, u64)], rect: Rect) -> Vec<(usize, Rect)> {
    let total: f64 = items.iter().map(|(_, s)| *s as f64).sum();
    if total <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return Vec::new();
    }
    let mut items: Vec<(usize, f64)> = items.iter().map(|(i, s)| (*i, *s as f64)).collect();
    items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = Vec::new();
    let mut rect = rect;
    let mut remaining_sum: f64 = total;
    let mut row: Vec<(usize, f64)> = Vec::new();

    while !items.is_empty() {
        let item = items[0];
        let side = rect.shortest_side();
        if !row.is_empty() {
            let worst_with = worst_ratio(&row, item, side);
            let worst_without = worst_ratio_current(&row, side);
            if worst_with > worst_without {
                // 加入新条目使长宽比变差 → 先输出当前行
                let scale = rect.area() as f64 / remaining_sum.max(1e-9);
                flush_row(&mut out, &mut rect, &row, scale);
                remaining_sum -= row.iter().map(|(_, s)| s).sum::<f64>();
                row.clear();
                continue;
            }
        }
        row.push(item);
        items.remove(0);
    }
    if !row.is_empty() {
        let scale = rect.area() as f64 / remaining_sum.max(1e-9);
        flush_row(&mut out, &mut rect, &row, scale);
    }
    out
}

/// 当前行的最大长宽比（含待加入条目）。
fn worst_ratio(row: &[(usize, f64)], extra: (usize, f64), side: f32) -> f64 {
    let mut sum: f64 = row.iter().map(|(_, s)| s).sum();
    sum += extra.1;
    let w = side as f64;
    let mut worst = 0.0f64;
    for (_, s) in row.iter().chain(std::iter::once(&extra)) {
        let r = w * w * s / (sum * sum);
        worst = worst.max(r.max(1.0 / r.max(1e-12)));
    }
    worst
}

fn worst_ratio_current(row: &[(usize, f64)], side: f32) -> f64 {
    let sum: f64 = row.iter().map(|(_, s)| s).sum();
    let w = side as f64;
    let mut worst = 0.0f64;
    for (_, s) in row {
        let r = w * w * s / (sum * sum);
        worst = worst.max(r.max(1.0 / r.max(1e-12)));
    }
    worst
}

/// 把一行条目沿当前矩形的最短边铺出，并收缩剩余矩形。
fn flush_row(out: &mut Vec<(usize, Rect)>, rect: &mut Rect, row: &[(usize, f64)], scale: f64) {
    let sum: f64 = row.iter().map(|(_, s)| s).sum();
    let row_area = sum * scale;
    if rect.w <= rect.h {
        let w = (row_area / rect.h as f64) as f32;
        let w = w.min(rect.w);
        let mut y = rect.y;
        for (id, s) in row {
            let h = (s * scale / w as f64) as f32;
            out.push((*id, Rect::new(rect.x, y, w, h)));
            y += h;
        }
        rect.x += w;
        rect.w -= w;
    } else {
        let h = (row_area / rect.w as f64) as f32;
        let h = h.min(rect.h);
        let mut x = rect.x;
        for (id, s) in row {
            let w = (s * scale / h as f64) as f32;
            out.push((*id, Rect::new(x, rect.y, w, h)));
            x += w;
        }
        rect.y += h;
        rect.h -= h;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total_area(rects: &[(usize, Rect)]) -> f32 {
        rects.iter().map(|(_, r)| r.area()).sum()
    }

    #[test]
    fn areas_sum_to_input() {
        let items = vec![(0usize, 6u64), (1, 6), (2, 4), (3, 3), (4, 2), (5, 2), (6, 1)];
        let rect = Rect::new(0.0, 0.0, 600.0, 400.0);
        let out = squarify(&items, rect);
        assert_eq!(out.len(), items.len());
        // 面积总和误差 < 1%
        let expect = rect.area();
        assert!((total_area(&out) - expect).abs() / expect < 0.01);
        // 所有矩形都在外接矩形内
        for (_, r) in &out {
            assert!(r.x >= -0.01 && r.y >= -0.01);
            assert!(r.x + r.w <= rect.x + rect.w + 0.5);
            assert!(r.y + r.h <= rect.y + rect.h + 0.5);
        }
    }

    #[test]
    fn zero_size_returns_empty() {
        assert!(squarify(&[(0usize, 0u64)], Rect::new(0.0, 0.0, 100.0, 100.0)).is_empty());
        assert!(squarify(&[], Rect::new(0.0, 0.0, 100.0, 100.0)).is_empty());
    }

    #[test]
    fn proportional_to_sizes() {
        let items = vec![(0usize, 9u64), (1, 1)];
        let out = squarify(&items, Rect::new(0.0, 0.0, 100.0, 100.0));
        let a0 = out[0].1.area();
        let a1 = out[1].1.area();
        assert!((a0 / a1 - 9.0).abs() < 0.2);
    }
}
