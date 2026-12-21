//! Disknana — Windows 磁盘占用分析（树图可视化界面）。
//!
//! 布局（对应 ui-mockups/4-treemap.html）：
//!   顶部工具栏：卷选择 / 着色方式 / 筛选 / 重新扫描
//!   左侧：目录树（可展开、选中、聚焦）
//!   右侧：squarified treemap（悬浮查看、单击选中、双击下钻）
//!   底部：状态栏（选中项明细 / 扫描进度）

mod model;
mod scanner;
mod treemap;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use eframe::egui;
use model::{fmt_size, Tree};
use scanner::{list_drives, ScanCounter};

/// 树图配色板（按一级目录着色）。
const PALETTE: [egui::Color32; 12] = [
    egui::Color32::from_rgb(0x56, 0x9c, 0xd6), // 蓝
    egui::Color32::from_rgb(0x4e, 0xc9, 0xb0), // 青
    egui::Color32::from_rgb(0xc5, 0x86, 0xc0), // 紫
    egui::Color32::from_rgb(0xce, 0x91, 0x78), // 橙
    egui::Color32::from_rgb(0x9c, 0xdc, 0xfe), // 浅蓝
    egui::Color32::from_rgb(0xdc, 0xdc, 0xaa), // 黄
    egui::Color32::from_rgb(0x6a, 0x99, 0x55), // 绿
    egui::Color32::from_rgb(0xd1, 0x69, 0x69), // 红
    egui::Color32::from_rgb(0xb5, 0xce, 0xa8), // 灰绿
    egui::Color32::from_rgb(0xff, 0xd7, 0x00), // 金
    egui::Color32::from_rgb(0x4f, 0xc1, 0xff), // 天蓝
    egui::Color32::from_rgb(0xa0, 0x79, 0xdb), // 深紫
];

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Disknana",
        options,
        Box::new(|cc| {
            load_cjk_font(&cc.egui_ctx);
            Ok(Box::new(DisknanaApp::new()))
        }),
    )
}

/// 加载系统中文字体（微软雅黑），否则 CJK 字符显示为方块。
fn load_cjk_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(
                    "cjk".to_owned(),
                    std::sync::Arc::new(egui::FontData::from_owned(bytes)),
                );
            for family in [
                egui::FontFamily::Proportional,
                egui::FontFamily::Monospace,
            ] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("cjk".to_owned());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

struct DisknanaApp {
    drives: Vec<scanner::DriveInfo>,
    drive_idx: usize,
    tree: Option<Tree>,
    view_root: usize,
    selected: Option<usize>,
    expanded: HashSet<usize>,
    filter: String,
    scanning: bool,
    cancel: Arc<AtomicBool>,
    counter: Arc<ScanCounter>,
    scan_rx: Option<mpsc::Receiver<scanner::ScanMsg>>,
    scan_started: Option<Instant>,
    scan_secs: f64,
    status_msg: String,
}

impl DisknanaApp {
    fn new() -> Self {
        let drives = list_drives();
        let mut app = Self {
            drive_idx: 0,
            drives,
            tree: None,
            view_root: 0,
            selected: None,
            expanded: HashSet::new(),
            filter: String::new(),
            scanning: false,
            cancel: Arc::new(AtomicBool::new(false)),
            counter: Arc::new(ScanCounter::default()),
            scan_rx: None,
            scan_started: None,
            scan_secs: 0.0,
            status_msg: "就绪".to_owned(),
        };
        // 默认选中系统盘（通常为 C）。
        if let Some(pos) = app.drives.iter().position(|d| d.letter == 'C') {
            app.drive_idx = pos;
        }
        app.start_scan();
        app
    }

    fn start_scan(&mut self) {
        if self.drives.is_empty() {
            self.status_msg = "未发现可用磁盘".to_owned();
            return;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.counter = Arc::new(ScanCounter::default());
        let root = PathBuf::from(format!("{}:\\", self.drives[self.drive_idx].letter));
        let cancel = self.cancel.clone();
        let counter = self.counter.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            scanner::scan(root, &cancel, &counter, &tx);
        });
        self.scan_rx = Some(rx);
        self.scanning = true;
        self.scan_started = Some(Instant::now());
        self.tree = None;
        self.selected = None;
        self.expanded.clear();
        self.status_msg = format!("正在扫描 {}: …", self.drives[self.drive_idx].letter);
    }

    fn poll_scan(&mut self) {
        if !self.scanning {
            return;
        }
        // 扫描中保持刷新进度（边扫边渲染）。
        let Some(rx) = self.scan_rx.take() else {
            return;
        };
        let mut finished = false;
        loop {
            match rx.try_recv() {
                Ok(scanner::ScanMsg::Root(raw)) => {
                    let mut tree = Tree::default();
                    let root = scanner::append_tree(&mut tree, raw, 0);
                    tree.root = root;
                    self.view_root = root;
                    self.expanded.insert(root);
                    self.tree = Some(tree);
                }
                Ok(scanner::ScanMsg::Dir(raw)) => {
                    if let Some(tree) = &mut self.tree {
                        let root = tree.root;
                        let id = scanner::append_tree(tree, raw, root);
                        let (size, files) = {
                            let n = &tree.nodes[id];
                            (n.size, n.files)
                        };
                        tree.nodes[root].children.push(id);
                        tree.nodes[root].size += size;
                        tree.nodes[root].files += files;
                    }
                }
                Ok(scanner::ScanMsg::Done) => {
                    finished = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.scanning = false;
            self.scan_secs = self
                .scan_started
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let files = self.counter.files.load(Ordering::Relaxed);
            let inacc = self.counter.inaccessible.load(Ordering::Relaxed);
            self.status_msg = format!(
                "扫描完成：{} 个文件，{} 个目录不可访问，用时 {:.1}s",
                files, inacc, self.scan_secs
            );
        } else {
            self.scan_rx = Some(rx);
            self.status_msg = format!(
                "正在扫描 {}: … {} 个文件，{}",
                self.drives[self.drive_idx].letter,
                self.counter.files.load(Ordering::Relaxed),
                fmt_size(self.counter.bytes.load(Ordering::Relaxed)),
            );
        }
    }

    /// 确保某节点在目录树中可见（展开其所有祖先）。
    fn expand_to(&mut self, id: usize) {
        if let Some(tree) = &self.tree {
            for anc in tree.ancestors(id) {
                self.expanded.insert(anc);
            }
        }
    }
}

impl eframe::App for DisknanaApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_scan();
        if self.scanning {
            ctx.request_repaint();
        }

        // 树图双击下钻请求（由 paint_node 写入上下文）。
        let drill: Option<usize> = ctx.data_mut(|d| d.remove_temp(egui::Id::new("drill_down")));
        if let Some(id) = drill {
            self.view_root = id;
            self.selected = Some(id);
            self.expand_to(id);
        }

        // ── 顶部工具栏 ──────────────────────────────────────────
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("◫ Disknana").strong().size(16.0));
                ui.separator();

                let drive_list = &self.drives;
                let drive_idx = self.drive_idx;
                let mut picked_drive: Option<usize> = None;
                let drive_text = if drive_list.is_empty() {
                    "无磁盘".to_owned()
                } else {
                    let d = &self.drives[self.drive_idx];
                    if d.total > 0 {
                        format!(
                            "{} · {} / {}",
                            d.label,
                            fmt_size(d.total - d.free),
                            fmt_size(d.total)
                        )
                    } else {
                        d.label.clone()
                    }
                };
                egui::ComboBox::from_id_salt("drive")
                    .selected_text(drive_text)
                    .show_ui(ui, |ui| {
                        for (i, d) in drive_list.iter().enumerate() {
                            let text = if d.total > 0 {
                                format!(
                                    "{} · {} 可用 / {}",
                                    d.label,
                                    fmt_size(d.free),
                                    fmt_size(d.total)
                                )
                            } else {
                                d.label.clone()
                            };
                            if ui.selectable_label(drive_idx == i, text).clicked() {
                                picked_drive = Some(i);
                            }
                        }
                    });
                if let Some(i) = picked_drive {
                    self.drive_idx = i;
                    self.start_scan();
                }

                ui.separator();
                ui.label("着色:");
                egui::ComboBox::from_id_salt("colormode")
                    .selected_text("按一级目录")
                    .show_ui(ui, |ui| {
                        let _ = ui.selectable_label(true, "按一级目录");
                        let _ = ui.selectable_label(false, "按文件类型（规划中）");
                    });

                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(180.0)
                        .hint_text("🔍 筛选目录 / 文件名…"),
                );

                if self.scanning {
                    if ui.button("■ 停止").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                } else if ui.button("⟳ 重新扫描").clicked() {
                    self.start_scan();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new("拖拽悬浮查看 · 双击下钻 · 单击选中")
                            .color(egui::Color32::GRAY)
                            .size(11.0),
                    );
                });
            });
            ui.add_space(4.0);
        });

        // ── 底部状态栏 ──────────────────────────────────────────
        egui::TopBottomPanel::bottom("statusbar").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if let (Some(tree), Some(sel)) = (&self.tree, self.selected) {
                    let n = tree.node(sel);
                    ui.label(format!("已选: {} — {}（{} 个文件）", n.name, fmt_size(n.size), n.files));
                    ui.separator();
                    ui.label(
                        egui::RichText::new(n.path.to_string_lossy())
                            .color(egui::Color32::GRAY)
                            .size(11.0),
                    );
                } else if self.scanning {
                    ui.spinner();
                    ui.label(&self.status_msg);
                } else {
                    ui.label(&self.status_msg);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(tree) = &self.tree {
                        let r = tree.node(tree.root);
                        ui.label(
                            egui::RichText::new(format!(
                                "总计 {} · {} 个文件 · 用时 {:.1}s",
                                fmt_size(r.size),
                                r.files,
                                self.scan_secs
                            ))
                            .size(11.0),
                        );
                    }
                });
            });
            ui.add_space(2.0);
        });

        // ── 左侧目录树 ──────────────────────────────────────────
        egui::SidePanel::left("tree_panel")
            .resizable(true)
            .default_width(320.0)
            .width_range(200.0..=480.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                let filter = self.filter.clone();
                if let Some(tree) = &self.tree {
                    let root = tree.root;
                    let DisknanaApp {
                        selected,
                        view_root,
                        expanded,
                        ..
                    } = self;
                    show_tree_node(ui, tree, root, 0, &filter, selected, view_root, expanded);
                } else {
                    ui.centered_and_justified(|ui| {
                        if self.scanning {
                            ui.spinner();
                        } else {
                            ui.label("暂无数据，点击“重新扫描”");
                        }
                    });
                }
            });

        // ── 中央：面包屑 + 树图 ─────────────────────────────────
        egui::TopBottomPanel::top("breadcrumb").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(tree) = &self.tree {
                    let chain = tree.ancestors(self.view_root);
                    let last = *chain.last().unwrap_or(&self.view_root);
                    for id in &chain {
                        let n = tree.node(*id);
                        let label = if *id == tree.root {
                            n.path.to_string_lossy().into_owned()
                        } else {
                            n.name.clone()
                        };
                        let btn = ui.selectable_label(*id == last, label);
                        if btn.clicked() {
                            self.view_root = *id;
                        }
                        if *id != last {
                            ui.label("›");
                        }
                    }
                }
            });
            ui.add_space(2.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(tree) = &self.tree {
                let view = self.view_root;
                paint_treemap(ui, tree, view, &mut self.selected);
            } else {
                ui.centered_and_justified(|ui| {
                    if self.scanning {
                        ui.spinner();
                    }
                });
            }
        });
    }
}

/// 目录树递归渲染。
#[allow(clippy::too_many_arguments)]
fn show_tree_node(
    ui: &mut egui::Ui,
    tree: &Tree,
    id: usize,
    depth: usize,
    filter: &str,
    selected: &mut Option<usize>,
    view_root: &mut usize,
    expanded: &mut HashSet<usize>,
) {
    let node = tree.node(id);
    let f = filter.to_lowercase();
    let matches = f.is_empty()
        || node.name.to_lowercase().contains(&f)
        || node
            .path
            .to_string_lossy()
            .to_lowercase()
            .contains(&f);

    // 筛选时：不匹配且子树也无匹配 → 整棵子树隐藏
    if !f.is_empty() && !matches && !subtree_matches(tree, id, &f) {
        return;
    }

    ui.horizontal(|ui| {
        ui.add_space(depth as f32 * 14.0);
        let has_children = !node.children.is_empty();
        let is_expanded = expanded.contains(&id) || !f.is_empty();
        if has_children {
            let arrow = if is_expanded { "▾" } else { "▸" };
            if ui
                .selectable_label(false, arrow)
                .interact(egui::Sense::click())
                .clicked()
                && f.is_empty()
            {
                if is_expanded {
                    expanded.remove(&id);
                } else {
                    expanded.insert(id);
                }
            }
        } else {
            ui.add_space(18.0);
        }

        let label = if id == tree.root {
            node.path.to_string_lossy().into_owned()
        } else {
            node.name.clone()
        };
        let is_sel = *selected == Some(id);
        let is_view = *view_root == id;
        let text = egui::RichText::new(format!("📁 {}", label)).size(12.5);
        let text = if is_view {
            text.color(egui::Color32::LIGHT_BLUE).strong()
        } else {
            text
        };
        let resp = ui.selectable_label(is_sel, text);
        resp.clone().on_hover_text(node.path.to_string_lossy());
        if resp.double_clicked() {
            *selected = Some(id);
            *view_root = id;
            for anc in tree.ancestors(id) {
                expanded.insert(anc);
            }
        } else if resp.clicked() {
            *selected = Some(id);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(fmt_size(node.size))
                    .color(egui::Color32::GRAY)
                    .size(11.5),
            );
        });
    });

    let show_children = expanded.contains(&id) || !f.is_empty();
    if show_children {
        // 按大小降序
        let mut children = node.children.clone();
        children.sort_by_key(|&c| std::cmp::Reverse(tree.node(c).size));
        for child in children {
            show_tree_node(ui, tree, child, depth + 1, filter, selected, view_root, expanded);
        }
    }
}

fn subtree_matches(tree: &Tree, id: usize, f: &str) -> bool {
    tree.node(id).children.iter().any(|&c| {
        let n = tree.node(c);
        n.name.to_lowercase().contains(f) || subtree_matches(tree, c, f)
    })
}

/// 树图渲染：递归布局 + 绘制 + 交互。
fn paint_treemap(ui: &mut egui::Ui, tree: &Tree, root: usize, selected: &mut Option<usize>) {
    let avail = ui.available_size();
    let (rect, _resp) = ui.allocate_exact_size(avail, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let base = treemap::Rect::new(rect.left(), rect.top(), rect.width(), rect.height());

    paint_node(&painter, ui, tree, root, base, 0, selected);
}

fn paint_node(
    painter: &egui::Painter,
    ui: &egui::Ui,
    tree: &Tree,
    id: usize,
    rect: treemap::Rect,
    depth: usize,
    selected: &mut Option<usize>,
) {
    let node = tree.node(id);
    let egui_rect = egui::Rect::from_min_size(
        egui::pos2(rect.x, rect.y),
        egui::vec2(rect.w, rect.h),
    );
    if egui_rect.width() < 2.0 || egui_rect.height() < 2.0 {
        return;
    }

    if node.children.is_empty() {
        // 叶子目录：按所属一级目录着色并压暗
        let color = color_for(tree, id).gamma_multiply(1.0 - (depth.min(6) as f32) * 0.09);
        painter.rect_filled(egui_rect, 0.0, color);
        return;
    }

    let mut items: Vec<(usize, u64)> = node
        .children
        .iter()
        .map(|&c| (c, tree.node(c).size))
        .filter(|(_, s)| *s > 0)
        .collect();
    if items.is_empty() {
        painter.rect_filled(egui_rect, 0.0, egui::Color32::DARK_GRAY);
        return;
    }
    items.sort_by_key(|&(_, s)| std::cmp::Reverse(s));

    let layout = treemap::squarify(&items, rect);
    for (child_id, child_rect) in layout {
        let child = tree.node(child_id);
        let c_egui = egui::Rect::from_min_size(
            egui::pos2(child_rect.x, child_rect.y),
            egui::vec2(child_rect.w, child_rect.h),
        );

        let is_sel = *selected == Some(child_id);
        let color = color_for(tree, child_id)
            .gamma_multiply(1.0 - (depth.min(5) as f32) * 0.10);
        painter.rect_filled(c_egui, 0.0, color);
        let stroke_color = if is_sel {
            egui::Color32::WHITE
        } else {
            egui::Color32::from_black_alpha(120)
        };
        let stroke_width = if is_sel { 2.0 } else { 1.0_f32 };
        painter.rect_stroke(
            c_egui,
            0.0,
            egui::Stroke::new(stroke_width, stroke_color),
            egui::StrokeKind::Inside,
        );

        // 大格子显示标签
        if c_egui.width() > 56.0 && c_egui.height() > 18.0 {
            let name: String = child.name.chars().take(24).collect();
            let galley = painter.layout_no_wrap(
                name,
                egui::FontId::proportional((11.5 - depth as f32).max(9.0)),
                egui::Color32::from_black_alpha(190),
            );
            if galley.size().x < c_egui.width() - 8.0 && galley.size().y < c_egui.height() - 4.0 {
                painter.galley(
                    c_egui.left_top() + egui::vec2(4.0, 2.0),
                    galley,
                    egui::Color32::from_black_alpha(190),
                );
            }
        }

        // 悬浮明细 + 点击交互
        let resp = ui.interact(c_egui, egui::Id::new(("tm", child_id)), egui::Sense::click());
        let resp = resp.on_hover_text(format!(
            "{} — {}（{} 个文件）\n{}",
            child.name,
            fmt_size(child.size),
            child.files,
            child.path.to_string_lossy(),
        ));
        if resp.double_clicked() && !child.children.is_empty() {
            // 下钻（通知外层改 view_root —— 通过 selected 中转）
            *selected = Some(child_id);
            set_view_root(ui, child_id);
        } else if resp.clicked() {
            *selected = Some(child_id);
        }

        // 递归（留出描边间隙）
        let inset = treemap::Rect::new(
            child_rect.x + 1.0,
            child_rect.y + 1.0,
            (child_rect.w - 2.0).max(0.0),
            (child_rect.h - 2.0).max(0.0),
        );
        paint_node(painter, ui, tree, child_id, inset, depth + 1, selected);
    }
}

/// 树图双击下钻：把目标节点暂存到上下文，下一帧由 App 读取。
fn set_view_root(ui: &egui::Ui, id: usize) {
    ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("drill_down"), id));
}

/// 按一级目录取色。
fn color_for(tree: &Tree, id: usize) -> egui::Color32 {
    let top = tree.top_level(id);
    PALETTE[top % PALETTE.len()]
}
