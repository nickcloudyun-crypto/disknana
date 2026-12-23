//! Disknana — Windows 磁盘占用分析（树图可视化界面）。
//!
//! 布局（对应 ui-mockups/4-treemap.html）：
//!   顶部工具栏：卷选择 / 着色方式 / 筛选 / 重新扫描；第二行：视图切换 / 导出 CSV
//!   左侧：目录树（可展开、选中、聚焦）
//!   右侧：squarified treemap / 大文件榜 / 文件类型 / 应用归因 / 清理建议 / 趋势
//!   底部：状态栏（选中项明细 / 扫描进度）

// GUI 子系统：双击/管理员方式启动时不再附带黑色控制台窗口；
// CLI 模式下再通过 AttachConsole 挂回父终端输出。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod attribution;
mod clean;
mod cli;
mod config;
mod dupes;
mod history;
mod icon;
mod mft;
mod model;
mod scanner;
mod treemap;
mod watch;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use model::{fmt_size, SizeMetric, Tree};
use scanner::{list_drives, ScanCounter};

/// 树图配色板（按一级目录着色）：明亮的暖色调。
const PALETTE: [egui::Color32; 12] = [
    egui::Color32::from_rgb(0xff, 0x6f, 0x59), // 珊瑚红
    egui::Color32::from_rgb(0xff, 0x8c, 0x42), // 鲜橙
    egui::Color32::from_rgb(0xff, 0xb1, 0x4e), // 蜜橙
    egui::Color32::from_rgb(0xff, 0xce, 0x54), // 金黄
    egui::Color32::from_rgb(0xf5, 0xd7, 0x6e), // 浅金
    egui::Color32::from_rgb(0xe7, 0x6f, 0x51), // 赤陶
    egui::Color32::from_rgb(0xe8, 0x5d, 0x75), // 玫红
    egui::Color32::from_rgb(0xf4, 0xa2, 0x61), // 沙橙
    egui::Color32::from_rgb(0xe9, 0xc4, 0x6a), // 姜黄
    egui::Color32::from_rgb(0xd6, 0x45, 0x50), // 朱红
    egui::Color32::from_rgb(0xff, 0x97, 0x70), // 蜜桃
    egui::Color32::from_rgb(0xed, 0xb8, 0x8b), // 杏色
];

/// 中央面板视图。
#[derive(PartialEq, Clone, Copy)]
enum View {
    Treemap,
    BigFiles,
    FileTypes,
    Apps,
    Duplicates,
    Clean,
    Trend,
}

const VIEWS: [(View, &str); 7] = [
    (View::Treemap, "🗺 树图"),
    (View::BigFiles, "📄 大文件"),
    (View::FileTypes, "🧩 文件类型"),
    (View::Apps, "📦 应用"),
    (View::Duplicates, "🔁 重复"),
    (View::Clean, "🧹 清理"),
    (View::Trend, "📈 趋势"),
];

/// 树图着色/数据模式。
#[derive(PartialEq, Clone, Copy)]
enum ColorMode {
    /// 按一级目录着色（目录树）。
    TopDir,
    /// 按文件类型着色（类别 → 扩展名的合成树）。
    FileType,
}

/// paint_treemap 的交互模式：目录树可下钻/右键，类型树双击回筛。
#[derive(PartialEq, Clone, Copy)]
enum TreeKind {
    Dirs,
    Types,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 带参数时走 CLI 子命令（scan/report），否则启动图形界面
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        // windows 子系统下没有控制台：挂回父终端，scan/report 才能看到输出
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
        std::process::exit(cli::run(&args));
    }
    // 单实例守卫：已有 GUI 实例则激活其窗口并退出，避免双开互相干扰
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        let name: Vec<u16> = "Local\\disknana-gui"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let h = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if !h.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            let title: Vec<u16> = "Disknana".encode_utf16().chain(Some(0)).collect();
            let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
            if !hwnd.is_null() {
                unsafe {
                    ShowWindow(hwnd, SW_RESTORE);
                    SetForegroundWindow(hwnd);
                }
            }
            std::process::exit(0);
        }
        // 句柄是原始指针、无析构，不关闭即随进程生命周期存活，退出时系统回收
        let _guard = h;
    }
    let settings = egui_software_backend::SoftwareBackendAppConfiguration::new()
        .title(Some("Disknana".to_owned()))
        .inner_size(Some(egui::vec2(1280.0, 800.0)));
    egui_software_backend::run_app_with_software_backend(settings, |ctx| {
        load_cjk_font(&ctx);
        DisknanaApp::new()
    })?;
    Ok(())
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
    /// 树图点击后需要在目录树中滚动定位的节点。
    reveal: Option<usize>,
    expanded: HashSet<usize>,
    filter: String,
    scanning: bool,
    cancel: Arc<AtomicBool>,
    counter: Arc<ScanCounter>,
    scan_rx: Option<mpsc::Receiver<scanner::ScanMsg>>,
    scan_started: Option<Instant>,
    scan_secs: f64,
    scan_mode: &'static str,
    can_mft: bool,
    status_msg: String,
    /// 当前中央面板视图。
    view: View,
    /// 大文件榜（扫描完成时快照，按大小降序）：(路径, 逻辑大小, 磁盘分配大小)。
    top_files: Vec<(PathBuf, u64, Option<u64>)>,
    /// 扩展名统计快照（按字节降序）：(扩展名, 文件数, 字节数)。
    ext_stats: Vec<(String, u64, u64)>,
    /// 应用归因结果（按占用降序）。
    apps: Vec<attribution::AppInfo>,
    /// 清理建议。
    clean_items: Vec<clean::CleanItem>,
    /// 趋势对比（历史不足两次扫描时为 None）。
    trend: Option<history::Trend>,
    /// 根目录总大小的时间序列（趋势折线图数据）：(unix 秒, 字节)。
    trend_series: Vec<(u64, u64)>,
    /// 树图着色模式。
    color_mode: ColorMode,
    /// 按文件类型合成的二级树（类别 → 扩展名），数据来自 ext_stats。
    type_tree: Option<Tree>,
    /// 类型树图中的选中项（与目录树的 selected 分开，避免 id 串树）。
    type_selected: Option<usize>,
    /// 类型分布缓存：(类型树节点 id, [(目录树节点 id, 字节, 文件数)])。
    type_dist: Option<(usize, Vec<(usize, u64, u64)>)>,
    /// 应用视图的搜索框。
    app_filter: String,
    /// 排除规则编辑框内容（每行一个目录/文件名）。
    excludes_text: String,
    /// 是否显示排除规则设置窗口。
    show_excludes_win: bool,
    /// 大小口径：逻辑大小 / 实际占用（后者仅 MFT 模式有区分）。
    metric: SizeMetric,
    /// 重复文件查找状态。
    dup_running: bool,
    dup_cancel: Arc<AtomicBool>,
    dup_progress: Arc<dupes::DupProgress>,
    dup_rx: Option<mpsc::Receiver<dupes::DupMsg>>,
    dup_groups: Vec<dupes::DupGroup>,
    /// 待确认删除的重复文件列表（弹确认窗）。
    dup_confirm: Option<Vec<PathBuf>>,
    /// 查重列表只显示可清理组（隐藏系统/程序目录的重复组）。
    dup_safe_only: bool,
    /// 应用图标纹理缓存：图标路径 → 加载结果（None = 提取失败，不再重试）。
    icon_textures: HashMap<PathBuf, Option<egui::TextureHandle>>,
    /// 应用主程序 exe 探测缓存：树节点 id → exe 路径（供无 DisplayIcon 的应用提取图标）。
    app_exe_cache: HashMap<usize, Option<PathBuf>>,
    /// 深色模式（启动时读 theme.txt，切换时写回）。
    dark_mode: bool,
    /// 文件系统监听器（删除即时移除，其余变动防抖重扫）。
    watcher: Option<watch::Watcher>,
    /// 路径键 → 节点 id（供监听事件增量移除定位），扫描完成时重建。
    by_path: HashMap<String, usize>,
    /// 检测到文件变动（新增/改名等）：状态栏提示手动刷新，不自动重扫。
    fs_changed: bool,
    /// 应用自己写出的文件（历史/导出），其监听事件要忽略，避免自我触发。
    self_writes: Vec<PathBuf>,
    /// 树图布局缓存；扫描中限频重建，窗口尺寸变化防抖重建。
    paint_cache: Option<LayoutCache>,
}

/// 树图布局缓存。
struct LayoutCache {
    /// 数据指纹（视角 / 节点数 / 根大小）。
    data_key: u64,
    /// 画布尺寸（f32 位模式）。
    w_bits: u32,
    h_bits: u32,
    built: Instant,
    list: Vec<PaintItem>,
    /// 色块光栅化纹理：每帧只画一张图，避免上万矩形逐帧三角化（拖拽卡顿的根因）。
    texture: Option<egui::TextureHandle>,
}

/// 树图绘制项（布局缓存的元素）。
struct PaintItem {
    id: usize,
    rect: egui::Rect,
    depth: usize,
    /// true = 叶子/空目录覆盖层（纯填充，无交互）；false = 常规块
    leaf_overlay: bool,
    /// 预排版标签（构建时排版，逐帧直接绘制，避免每帧 shaping）。
    /// 可多行：第一行名称，第二行大小。
    labels: Vec<(egui::Pos2, Arc<egui::Galley>)>,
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
            reveal: None,
            expanded: HashSet::new(),
            filter: String::new(),
            scanning: false,
            cancel: Arc::new(AtomicBool::new(false)),
            counter: Arc::new(ScanCounter::default()),
            scan_rx: None,
            scan_started: None,
            scan_secs: 0.0,
            scan_mode: "目录遍历",
            can_mft: false,
            status_msg: "就绪".to_owned(),
            view: View::Treemap,
            top_files: Vec::new(),
            ext_stats: Vec::new(),
            apps: Vec::new(),
            clean_items: Vec::new(),
            trend: None,
            trend_series: Vec::new(),
            color_mode: ColorMode::TopDir,
            type_tree: None,
            type_selected: None,
            type_dist: None,
            app_filter: String::new(),
            excludes_text: config::load_excludes(),
            show_excludes_win: false,
            metric: SizeMetric::Logical,
            dup_running: false,
            dup_cancel: Arc::new(AtomicBool::new(false)),
            dup_progress: Arc::new(dupes::DupProgress::default()),
            dup_rx: None,
            dup_groups: Vec::new(),
            dup_confirm: None,
            dup_safe_only: true,
            icon_textures: HashMap::new(),
            app_exe_cache: HashMap::new(),
            dark_mode: config::load_theme().unwrap_or(false),
            watcher: None,
            by_path: HashMap::new(),
            fs_changed: false,
            self_writes: config::data_dir().into_iter().collect(),
            paint_cache: None,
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
        // 先取消旧扫描线程，再换新的 cancel 标志（否则旧线程会用到新标志继续跑）
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.counter = Arc::new(ScanCounter::default());
        let root = PathBuf::from(format!("{}:\\", self.drives[self.drive_idx].letter));
        // 监听目标跟随当前扫描盘
        match &self.watcher {
            Some(w) => w.set_root(root.clone()),
            None => self.watcher = Some(watch::Watcher::new(root.clone())),
        }
        self.by_path.clear();
        self.fs_changed = false;
        self.app_exe_cache.clear(); // 节点 id 重扫后失效
        let letter = self.drives[self.drive_idx].letter;
        self.can_mft = mft::can_open_volume(letter);
        self.scan_mode = if self.can_mft { "MFT 直读" } else { "目录遍历" };
        let cancel = self.cancel.clone();
        let counter = self.counter.clone();
        let excludes = Arc::new(config::parse_excludes(&self.excludes_text));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // 管理员权限下直读 MFT（秒级），否则回退到目录遍历
            if !mft::scan(letter, &cancel, &counter, &tx, &excludes) {
                scanner::scan(root, &cancel, &counter, &tx, &excludes);
            }
        });
        self.scan_rx = Some(rx);
        self.scanning = true;
        self.scan_started = Some(Instant::now());
        self.tree = None;
        self.selected = None;
        self.expanded.clear();
        self.top_files.clear();
        self.ext_stats.clear();
        self.apps.clear();
        self.clean_items.clear();
        self.trend = None;
        self.type_tree = None;
        self.type_selected = None;
        self.type_dist = None;
        self.paint_cache = None;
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
            self.snapshot_stats();
        } else {
            self.scan_rx = Some(rx);
            let pct = self.counter.progress.load(Ordering::Relaxed);
            let pct_txt = if pct > 0 {
                format!("，{}%", pct / 10)
            } else {
                String::new()
            };
            self.status_msg = format!(
                "正在扫描 {}: … {} 个文件，{}{}",
                self.drives[self.drive_idx].letter,
                self.counter.files.load(Ordering::Relaxed),
                fmt_size(self.counter.bytes.load(Ordering::Relaxed)),
                pct_txt,
            );
        }
    }

    /// 处理文件系统监听事件：目录删除即时从树上摘除；新增/改名只置"有变动"标记，
    /// 由用户在状态栏点击刷新（自动重扫会清空展开状态，打断查看）。
    fn poll_watch(&mut self) {
        let mut removed: Vec<PathBuf> = Vec::new();
        let mut changed = false;
        if let Some(w) = &self.watcher {
            while let Some(ev) = w.try_recv() {
                // 忽略应用自己写出的文件（历史记录 / 导出 CSV），避免自我触发
                if self.self_writes.iter().any(|p| ev.path.starts_with(p)) {
                    continue;
                }
                match ev.action {
                    watch::WatchAction::Removed => removed.push(ev.path),
                    watch::WatchAction::Changed => changed = true,
                }
            }
        }
        if !removed.is_empty() {
            if self.scanning {
                changed = true; // 扫描中无法安全增量移除，转为提示刷新
            } else {
                self.prune_removed(&removed);
            }
        }
        if changed && !self.scanning {
            self.fs_changed = true;
        }
    }

    /// 监听事件：目录已被删除 → 即时从树上摘除（大小沿祖先回减），不等重扫。
    fn prune_removed(&mut self, paths: &[PathBuf]) {
        let Some(tree) = self.tree.as_mut() else {
            return;
        };
        let mut pruned = 0usize;
        for p in paths {
            let key = model::path_key(p);
            let Some(&id) = self.by_path.get(&key) else {
                continue;
            };
            if id == tree.root {
                continue;
            }
            let parent = tree.nodes[id].parent;
            if parent >= tree.nodes.len() || !tree.nodes[parent].children.contains(&id) {
                // 已随上层目录一起摘除
                self.by_path.remove(&key);
                continue;
            }
            // 收集子树 id（用于索引/选中状态清理）
            let mut ids: HashSet<usize> = HashSet::new();
            let mut stack = vec![id];
            while let Some(cur) = stack.pop() {
                if ids.insert(cur) {
                    stack.extend_from_slice(&tree.nodes[cur].children);
                }
            }
            for &n in &ids {
                self.by_path.remove(&model::path_key(&tree.path_of(n)));
            }
            let (size, alloc, files) = {
                let n = &tree.nodes[id];
                (n.size, n.alloc, n.files)
            };
            tree.nodes[parent].children.retain(|c| !ids.contains(c));
            // 沿祖先回减大小
            let mut cur = parent;
            loop {
                let n = &mut tree.nodes[cur];
                n.size = n.size.saturating_sub(size);
                n.alloc = n.alloc.saturating_sub(alloc);
                n.files = n.files.saturating_sub(files);
                if cur == tree.root {
                    break;
                }
                let p = n.parent;
                if p == cur || p >= tree.nodes.len() {
                    break;
                }
                cur = p;
            }
            if self.selected.is_some_and(|s| ids.contains(&s)) {
                self.selected = None;
            }
            if ids.contains(&self.view_root) {
                self.view_root = tree.root;
            }
            self.expanded.retain(|e| !ids.contains(e));
            pruned += 1;
        }
        if pruned > 0 {
            self.paint_cache = None;
            self.status_msg = format!("检测到 {pruned} 个目录已删除，已从视图移除");
        }
    }

    /// 扫描完成后：快照大文件榜/扩展名统计，计算应用归因、清理建议并记录历史。
    fn snapshot_stats(&mut self) {
        let mut top: Vec<(PathBuf, u64, Option<u64>)> = {
            let heap = self.counter.top_files.lock().unwrap();
            heap.iter()
                .map(|r| ((r.0).1.clone(), (r.0).0, None))
                .collect()
        };
        top.sort_by(|a, b| b.1.cmp(&a.1));
        // 仅对榜内文件查询磁盘分配大小（每文件一次系统调用），
        // 稀疏/压缩文件（如 Steam 预分配的下载文件）此处会远小于逻辑大小。
        for item in &mut top {
            item.2 = scanner::allocated_size(&item.0);
        }
        self.top_files = top;

        let mut exts: Vec<(String, u64, u64)> = {
            let stats = self.counter.ext_stats.lock().unwrap();
            stats
                .iter()
                .map(|(k, (c, b))| (k.clone(), *c, *b))
                .collect()
        };
        exts.sort_by(|a, b| b.2.cmp(&a.2));
        self.ext_stats = exts;

        // 按文件类型的合成树（类别 → 扩展名）
        if !self.drives.is_empty() {
            let root_name = format!("{}:\\", self.drives[self.drive_idx].letter);
            self.type_tree = Some(build_type_tree(&self.ext_stats, root_name));
            self.type_selected = None;
            self.type_dist = None;
        }

        if let Some(tree) = &self.tree {
            // 监听事件增量移除用的路径索引（DFS 前缀累积，避免逐节点重建路径）
            let mut by_path = HashMap::with_capacity(tree.nodes.len());
            let mut stack = vec![(tree.root, tree.path_of(tree.root))];
            while let Some((id, p)) = stack.pop() {
                by_path.insert(model::path_key(&p), id);
                for &c in &tree.node(id).children {
                    stack.push((c, p.join(tree.node(c).name.as_str())));
                }
            }
            self.by_path = by_path;
            self.apps = attribution::analyze(tree);
            let letter = self.drives[self.drive_idx].letter;
            self.clean_items = clean::suggestions(tree, letter);

            // 记录历史：根 + 一级目录
            let root = tree.root;
            let mut entries: Vec<(String, u64)> = vec![(
                tree.path_of(root).to_string_lossy().into_owned(),
                tree.node(root).size,
            )];
            for &c in &tree.node(root).children {
                entries.push((
                    tree.path_of(c).to_string_lossy().into_owned(),
                    tree.node(c).size,
                ));
            }
            history::append(letter, &entries);
            self.trend = history::load_trend(letter);
            self.trend_series = history::load_series(letter);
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

    /// 在资源管理器中定位文件（/select）或打开目录。
    /// 在资源管理器中显示路径；无权限/已不存在的目录回退为 /select（打开父目录并选中），
    /// 避免 explorer 直接弹"位置不可用"错误框。
    fn reveal_in_explorer(path: &Path, is_file: bool) {
        let p = path.to_path_buf();
        std::thread::spawn(move || {
            let accessible = is_file || std::fs::read_dir(&p).is_ok();
            if accessible {
                if is_file {
                    let _ = std::process::Command::new("explorer.exe")
                        .arg(format!("/select,{}", p.to_string_lossy()))
                        .spawn();
                } else {
                    let _ = std::process::Command::new("explorer.exe").arg(&p).spawn();
                }
            } else {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(format!("/select,{}", p.to_string_lossy()))
                    .spawn();
            }
        });
    }

    fn empty_hint(ui: &mut egui::Ui, scanning: bool) {
        ui.centered_and_justified(|ui| {
            if scanning {
                ui.label("扫描完成后展示…");
            } else {
                ui.label("暂无数据");
            }
        });
    }

    /// 大文件榜视图。
    fn show_big_files(&mut self, ui: &mut egui::Ui) {
        if self.top_files.is_empty() {
            Self::empty_hint(ui, self.scanning);
            return;
        }
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                egui::Grid::new("bigfiles")
                    .num_columns(5)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("#");
                        ui.strong("大小");
                        ui.strong("占用空间");
                        ui.strong("文件");
                        ui.strong("路径");
                        ui.end_row();
                        for (i, (path, size, alloc)) in self.top_files.iter().enumerate() {
                            ui.label(format!("{}", i + 1));
                            ui.label(fmt_size(*size));
                            // 分配大小显著小于逻辑大小（稀疏/压缩）时标橙提示
                            match alloc {
                                Some(a) if *a + (1 << 20) < *size => {
                                    ui.label(
                                        egui::RichText::new(fmt_size(*a))
                                            .color(egui::Color32::from_rgb(0xd0, 0x7c, 0x2e)),
                                    )
                                    .on_hover_text("稀疏/压缩文件：实际占用小于逻辑大小");
                                }
                                Some(a) => {
                                    ui.label(fmt_size(*a));
                                }
                                None => {
                                    ui.label("-");
                                }
                            }
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let full = path.to_string_lossy().into_owned();
                            let resp = ui
                                .selectable_label(false, ellipsize(&name, 36))
                                .on_hover_text(&full);
                            resp.clone()
                                .context_menu(|ui| node_context_menu(ui, path));
                            if resp.clicked() {
                                Self::reveal_in_explorer(path, true);
                            }
                            let dir = path
                                .parent()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            ui.label(
                                egui::RichText::new(ellipsize(&dir, 52))
                                    .color(egui::Color32::GRAY)
                                    .size(11.0),
                            )
                            .on_hover_text(&full);
                            ui.end_row();
                        }
                    });
            });
    }

    /// 文件类型统计视图。点击扩展名 → 回到树图并按该扩展名筛选。
    fn show_file_types(&mut self, ui: &mut egui::Ui) {
        if self.ext_stats.is_empty() {
            Self::empty_hint(ui, self.scanning);
            return;
        }
        let total: u64 = self.ext_stats.iter().map(|e| e.2).sum();
        let mut set_filter: Option<String> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                egui::Grid::new("filetypes")
                    .num_columns(4)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("扩展名");
                        ui.strong("文件数");
                        ui.strong("总大小");
                        ui.strong("占比");
                        ui.end_row();
                        for (ext, count, bytes) in &self.ext_stats {
                            let label = if ext == "(无扩展名)" {
                                ext.clone()
                            } else {
                                format!(".{ext}")
                            };
                            let resp = ui.selectable_label(false, label);
                            if ext != "(无扩展名)" && resp.clicked() {
                                set_filter = Some(ext.clone());
                            }
                            ui.label(format!("{count}"));
                            ui.label(fmt_size(*bytes));
                            let frac = if total > 0 {
                                *bytes as f32 / total as f32
                            } else {
                                0.0
                            };
                            ui.add_sized(
                                [140.0, 14.0],
                                egui::ProgressBar::new(frac)
                                    .text(format!("{:.1}%", frac * 100.0)),
                            );
                            ui.end_row();
                        }
                    });
            });
        if let Some(ext) = set_filter {
            self.filter = format!(".{ext}");
            self.view = View::Treemap;
        }
    }

    /// 应用主程序 exe 探测（带缓存）：注册表没有 DisplayIcon 时，从安装目录找 exe 提取图标。
    fn app_exe_path(&mut self, node: usize, name: &str) -> Option<PathBuf> {
        if let Some(p) = self.app_exe_cache.get(&node) {
            return p.clone();
        }
        let p = self
            .tree
            .as_ref()
            .and_then(|t| attribution::find_app_icon_exe(&t.path_of(node), name));
        self.app_exe_cache.insert(node, p.clone());
        p
    }

    /// 应用归因视图：可搜索；点击名称 → 树图定位；已安装应用可跳转卸载面板。
    fn show_apps(&mut self, ui: &mut egui::Ui) {
        if self.apps.is_empty() {
            Self::empty_hint(ui, self.scanning);
            return;
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("搜索:");
            ui.add(
                egui::TextEdit::singleline(&mut self.app_filter)
                    .desired_width(200.0)
                    .hint_text("应用名…"),
            );
        });
        let filter = self.app_filter.to_lowercase();
        // 解析每个应用的图标来源：注册表 DisplayIcon 优先；
        // 便携/商店应用从安装目录探测主程序 exe（按节点缓存，只探测一次）。
        let jobs: Vec<(Option<PathBuf>, Option<usize>, String, String)> = self
            .apps
            .iter()
            .map(|a| (a.icon_path.clone(), a.node, a.name.clone(), a.source.to_owned()))
            .collect();
        let mut resolved: Vec<Option<PathBuf>> = Vec::with_capacity(jobs.len());
        for (icon, node, name, source) in jobs {
            let p = match icon {
                Some(p) => Some(p),
                // AppData 数据目录里没有 exe，探测白费
                None if source == "AppData" => None,
                None => node.and_then(|id| self.app_exe_path(id, &name)),
            };
            // 惰性提取图标纹理（每路径只做一次，失败记 None 不再重试）
            if let Some(p) = &p {
                if !self.icon_textures.contains_key(p) {
                    let tex = icon::extract_icon_rgba(p).map(|img| {
                        ui.ctx()
                            .load_texture("app-icon", img, egui::TextureOptions::LINEAR)
                    });
                    self.icon_textures.insert(p.clone(), tex);
                }
            }
            resolved.push(p);
        }
        let mut goto: Option<usize> = None;
        let mut open_loc: Option<usize> = None;
        let mut uninstall = false;
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                egui::Grid::new("apps").num_columns(6).striped(true).show(ui, |ui| {
                    ui.strong("应用");
                    ui.strong("来源");
                    ui.strong("置信度");
                    ui.strong("占用");
                    ui.strong("文件数");
                    ui.strong("操作");
                    ui.end_row();
                    for (idx, app) in self
                        .apps
                        .iter()
                        .enumerate()
                        .filter(|(_, a)| {
                            filter.is_empty() || a.name.to_lowercase().contains(&filter)
                        })
                    {
                        let resp = ui
                            .horizontal(|ui| {
                                match resolved[idx]
                                    .as_ref()
                                    .and_then(|p| self.icon_textures.get(p))
                                    .and_then(|t| t.as_ref())
                                {
                                    Some(tex) => {
                                        ui.image((tex.id(), egui::vec2(16.0, 16.0)));
                                    }
                                    None => {
                                        ui.add_space(20.0);
                                    }
                                }
                                ui.selectable_label(false, ellipsize(&app.name, 40))
                                    .on_hover_text(&app.name)
                            })
                            .inner;
                        if resp.clicked() {
                            goto = app.node;
                        }
                        ui.label(
                            egui::RichText::new(app.source)
                                .color(egui::Color32::GRAY)
                                .size(11.5),
                        );
                        let conf_color = match app.confidence {
                            "高" => egui::Color32::from_rgb(0x2e, 0x7d, 0x32),
                            "中" => egui::Color32::from_rgb(0xd0, 0x7c, 0x2e),
                            _ => egui::Color32::GRAY,
                        };
                        ui.label(egui::RichText::new(app.confidence).color(conf_color));
                        ui.label(fmt_size(app.size));
                        ui.label(format!("{}", app.files));
                        ui.horizontal(|ui| {
                            if app.node.is_some() && ui.small_button("定位").clicked() {
                                open_loc = app.node;
                            }
                            if app.source == "已安装"
                                && ui
                                    .small_button("卸载…")
                                    .on_hover_text("打开系统「设置 → 应用 → 安装的应用」")
                                    .clicked()
                            {
                                uninstall = true;
                            }
                        });
                        ui.end_row();
                    }
                });
            });
        if uninstall {
            std::thread::spawn(|| {
                let _ = std::process::Command::new("cmd")
                    .args(["/c", "start", "", "ms-settings:appsfeatures"])
                    .spawn();
            });
        }
        if let Some(id) = open_loc.or(goto) {
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
            self.view = View::Treemap;
        }
    }

    /// 清理建议视图。只建议、不代删；回收站清空由 Windows 弹确认。
    fn show_clean(&mut self, ui: &mut egui::Ui) {
        let mut goto: Option<usize> = None;
        let mut open: Option<PathBuf> = None;
        let mut empty_bin = false;
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("仅提供建议与快捷入口，不会自动删除任何文件。")
                        .color(egui::Color32::GRAY)
                        .size(11.5),
                );
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label("🗑 回收站");
                    ui.label(
                        egui::RichText::new("（扫描不统计其大小）")
                            .color(egui::Color32::GRAY)
                            .size(11.0),
                    );
                    if ui.button("清空回收站…").clicked() {
                        empty_bin = true;
                    }
                });
                ui.separator();

                egui::Grid::new("clean").num_columns(4).striped(true).show(ui, |ui| {
                    ui.strong("项目");
                    ui.strong("可释放");
                    ui.strong("路径");
                    ui.strong("操作");
                    ui.end_row();
                    for item in &self.clean_items {
                        ui.label(&item.title);
                        ui.label(fmt_size(item.size));
                        let full = item.path.to_string_lossy().into_owned();
                        ui.label(
                            egui::RichText::new(ellipsize(&full, 44))
                                .color(egui::Color32::GRAY)
                                .size(11.0),
                        )
                        .on_hover_text(&full);
                        ui.horizontal(|ui| {
                            if ui.small_button("打开位置").clicked() {
                                open = Some(item.path.clone());
                            }
                            if item.node.is_some() && ui.small_button("树图查看").clicked() {
                                goto = item.node;
                            }
                        });
                        ui.end_row();
                    }
                });
            });
        if empty_bin {
            let letter = self.drives[self.drive_idx].letter;
            std::thread::spawn(move || {
                clean::empty_recycle_bin(letter);
            });
            self.status_msg = "已请求清空回收站（请在系统确认框中确认）".to_owned();
        }
        if let Some(p) = open {
            Self::reveal_in_explorer(&p, false);
        }
        if let Some(id) = goto {
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
            self.view = View::Treemap;
        }
    }

    /// 趋势视图：总大小折线图 + 最近两次扫描的一级目录变化表。
    fn show_trend(&mut self, ui: &mut egui::Ui) {
        if self.trend_series.len() >= 2 {
            ui.add_space(4.0);
            draw_trend_chart(ui, &self.trend_series);
            ui.add_space(6.0);
        }
        let Some(trend) = &self.trend else {
            if self.trend_series.len() < 2 {
                ui.centered_and_justified(|ui| {
                    ui.label("需要至少两次扫描记录才能对比趋势，请再扫描一次。");
                });
            }
            return;
        };
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "上次扫描：{} · 本次扫描：{}",
                        history::age_text(trend.prev_age_secs),
                        history::age_text(trend.cur_age_secs)
                    ))
                    .color(egui::Color32::GRAY)
                    .size(11.5),
                );
                ui.add_space(4.0);
                egui::Grid::new("trend").num_columns(4).striped(true).show(ui, |ui| {
                    ui.strong("目录");
                    ui.strong("上次");
                    ui.strong("本次");
                    ui.strong("变化");
                    ui.end_row();
                    for row in &trend.rows {
                        ui.label(ellipsize(&row.path, 48));
                        ui.label(fmt_size(row.prev));
                        ui.label(fmt_size(row.cur));
                        let (text, color) = match row.cur.cmp(&row.prev) {
                            std::cmp::Ordering::Greater => (
                                format!("+{}", fmt_size(row.cur - row.prev)),
                                egui::Color32::LIGHT_RED,
                            ),
                            std::cmp::Ordering::Less => (
                                format!("-{}", fmt_size(row.prev - row.cur)),
                                egui::Color32::LIGHT_GREEN,
                            ),
                            std::cmp::Ordering::Equal => {
                                ("0 B".to_owned(), egui::Color32::GRAY)
                            }
                        };
                        ui.label(egui::RichText::new(text).color(color));
                        ui.end_row();
                    }
                });
            });
    }

    /// 类型分布面板：右侧类型树图选中类别/扩展名后，左侧显示它分布在哪些目录。
    fn show_type_distribution(&mut self, ui: &mut egui::Ui) {
        let (Some(sel), Some(tt), Some(tree)) =
            (self.type_selected, &self.type_tree, &self.tree)
        else {
            ui.centered_and_justified(|ui| {
                ui.label(if self.scanning {
                    "扫描完成后展示…"
                } else {
                    "在右侧树图中点击类别或扩展名"
                });
            });
            return;
        };

        // 选中变化时重算分布
        if self.type_dist.as_ref().map(|(id, _)| *id) != Some(sel) {
            let rows = self.compute_type_dist(tree, tt, sel);
            self.type_dist = Some((sel, rows));
        }

        let title = tt.node(sel).name.clone();
        let (_, rows) = self.type_dist.as_ref().unwrap();
        let total: u64 = rows.iter().map(|r| r.1).sum();
        ui.label(egui::RichText::new(format!("「{}」分布", title)).strong());
        ui.label(
            egui::RichText::new(format!(
                "共 {} · 分布在 {} 个目录（单击选中 · 右键跳转/打开）",
                fmt_size(total),
                rows.len()
            ))
            .color(egui::Color32::GRAY)
            .size(11.0),
        );
        ui.separator();

        let mut sel_row: Option<usize> = None;
        egui::ScrollArea::both()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for &(dir_id, bytes, count) in rows {
                    let path_buf = tree.path_of(dir_id);
                    let path_str = path_buf.to_string_lossy();
                    ui.horizontal(|ui| {
                        let resp = ui
                            .selectable_label(
                                self.selected == Some(dir_id),
                                ellipsize(&path_str, 34),
                            )
                            .on_hover_text(path_str.as_ref());
                        if resp.clicked() {
                            sel_row = Some(dir_id);
                        }
                        // 右键：跳转目录树 / 打开位置 / 复制路径
                        resp.context_menu(|ui| {
                            if ui.button("🌲 跳转到目录树").clicked() {
                                goto_request(ui, dir_id);
                                ui.close();
                            }
                            if ui.button("📂 打开所在位置").clicked() {
                                Self::reveal_in_explorer(&path_buf, false);
                                ui.close();
                            }
                            if ui.button("📋 复制路径").clicked() {
                                copy_to_clipboard(&path_str);
                                ui.close();
                            }
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(fmt_size(bytes))
                                    .color(egui::Color32::GRAY)
                                    .size(11.5),
                            );
                            ui.label(
                                egui::RichText::new(format!("{} 个", count))
                                    .color(egui::Color32::DARK_GRAY)
                                    .size(10.5),
                            );
                        });
                    });
                }
            });

        // 单击：仅选中（状态栏显示路径，切回目录树时已展开定位），不离开分布面板
        if let Some(id) = sel_row {
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
        }
    }

    /// 计算选中类型节点（类别或扩展名）在目录树上的分布。
    fn compute_type_dist(&self, tree: &Tree, tt: &Tree, sel: usize) -> Vec<(usize, u64, u64)> {
        // 选中节点覆盖的扩展名 id 集合
        let ids: HashSet<u32> = if tt.node(sel).children.is_empty() {
            let ext = tt.node(sel).name.trim_start_matches('.');
            self.counter.ext_id_of(ext).into_iter().collect()
        } else {
            tt.node(sel)
                .children
                .iter()
                .filter_map(|&c| {
                    self.counter
                        .ext_id_of(tt.node(c).name.trim_start_matches('.'))
                })
                .collect()
        };
        if ids.is_empty() {
            return Vec::new();
        }
        // 遍历目录树，聚合各目录直属文件中命中扩展名的大小/数量
        let mut rows: Vec<(usize, u64, u64)> = Vec::new();
        for (id, n) in tree.nodes.iter().enumerate() {
            if n.ext_own.is_empty() {
                continue;
            }
            let mut bytes = 0u64;
            let mut count = 0u64;
            for (eid, c, b) in &n.ext_own {
                if ids.contains(eid) {
                    bytes += b;
                    count += c;
                }
            }
            if bytes > 0 {
                rows.push((id, bytes, count));
            }
        }
        rows.sort_by(|a, b| b.1.cmp(&a.1));
        rows
    }

    /// 启动重复文件查找（后台线程：枚举 → 大小分组 → blake3 哈希）。
    fn start_dupes(&mut self) {
        if self.dup_running || self.drives.is_empty() {
            return;
        }
        self.dup_cancel = Arc::new(AtomicBool::new(false));
        self.dup_progress = Arc::new(dupes::DupProgress::default());
        let root = PathBuf::from(format!("{}:\\", self.drives[self.drive_idx].letter));
        let excludes = Arc::new(config::parse_excludes(&self.excludes_text));
        let cancel = self.dup_cancel.clone();
        let prog = self.dup_progress.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            dupes::find(root, excludes, cancel, prog, tx);
        });
        self.dup_rx = Some(rx);
        self.dup_running = true;
        self.dup_groups.clear();
    }

    /// 收取查重结果。
    fn poll_dupes(&mut self) {
        if !self.dup_running {
            return;
        }
        let mut done = false;
        if let Some(rx) = &self.dup_rx {
            while let Ok(dupes::DupMsg::Done(groups)) = rx.try_recv() {
                let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
                self.status_msg = format!(
                    "查重完成：{} 组重复，可释放 {}",
                    groups.len(),
                    fmt_size(wasted)
                );
                self.dup_groups = groups;
                done = true;
            }
        }
        if done {
            self.dup_running = false;
            self.dup_rx = None;
        }
    }

    /// 重复文件视图。
    fn show_dupes(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        let mut start = false;
        ui.horizontal(|ui| {
            if self.dup_running {
                if ui.button("■ 停止").clicked() {
                    self.dup_cancel.store(true, Ordering::Relaxed);
                }
                let stage = self.dup_progress.stage.load(Ordering::Relaxed);
                if stage == 0 {
                    ui.label("正在枚举文件…");
                } else if stage == 1 {
                    ui.label(format!(
                        "抽样预筛中（{} 个候选文件）…",
                        self.dup_progress.candidates.load(Ordering::Relaxed)
                    ));
                } else {
                    let hashed = self.dup_progress.hashed_bytes.load(Ordering::Relaxed);
                    let total = self.dup_progress.total_bytes.load(Ordering::Relaxed);
                    let frac = if total > 0 {
                        hashed as f32 / total as f32
                    } else {
                        0.0
                    };
                    let candidates = self.dup_progress.candidates.load(Ordering::Relaxed);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(240.0)
                            .text(format!("全量哈希 {} / {}", fmt_size(hashed), fmt_size(total))),
                    );
                    ui.label(
                        egui::RichText::new(format!("{} 个抽样相同，需全量确认", candidates))
                            .color(egui::Color32::GRAY)
                            .size(11.0),
                    );
                }
            } else {
                if ui.button("🔁 开始查找重复文件").clicked() {
                    start = true;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "仅统计 ≥ {} 的文件；先按大小分组，再对同组计算 blake3 哈希",
                        fmt_size(dupes::MIN_SIZE)
                    ))
                    .color(egui::Color32::GRAY)
                    .size(11.0),
                );
            }
        });
        if start {
            self.start_dupes();
        }
        ui.separator();

        if self.dup_groups.is_empty() {
            if !self.dup_running {
                ui.centered_and_justified(|ui| {
                    ui.label("点击「开始查找重复文件」");
                });
            }
            return;
        }
        // 按风险分级：组风险 = 成员最高风险（任何一份在系统/程序目录，整组不建议动）
        let risks: Vec<dupes::Risk> = self.dup_groups.iter().map(dupes::group_risk).collect();
        let safe_idx: Vec<usize> = risks
            .iter()
            .enumerate()
            .filter(|(_, r)| **r != dupes::Risk::High)
            .map(|(i, _)| i)
            .collect();
        let safe_wasted: u64 = safe_idx
            .iter()
            .map(|&i| self.dup_groups[i].wasted())
            .sum();
        let hidden = self.dup_groups.len() - safe_idx.len();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "可清理 {} 组 · 可释放 {}",
                    safe_idx.len(),
                    fmt_size(safe_wasted)
                ))
                .strong(),
            );
            if hidden > 0 {
                ui.label(
                    egui::RichText::new(format!("（另 {hidden} 组位于系统/程序目录，不建议删除）"))
                        .color(egui::Color32::GRAY)
                        .size(11.0),
                );
            }
            ui.checkbox(&mut self.dup_safe_only, "仅显示可清理组");
        });
        ui.add_space(4.0);
        let mut confirm: Option<Vec<PathBuf>> = None;
        let safe_only = self.dup_safe_only;
        egui::ScrollArea::both()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                for (group, &risk) in self.dup_groups.iter().zip(risks.iter()) {
                    if safe_only && risk == dupes::Risk::High {
                        continue;
                    }
                    let (tag, tag_color) = match risk {
                        dupes::Risk::Low => ("可清理", egui::Color32::from_rgb(0x2e, 0x7d, 0x32)),
                        dupes::Risk::Medium => {
                            ("谨慎：应用数据/缓存", egui::Color32::from_rgb(0xd0, 0x7c, 0x2e))
                        }
                        dupes::Risk::High => {
                            ("不建议删除：系统/程序目录", egui::Color32::from_rgb(0xc0, 0x39, 0x2b))
                        }
                    };
                    egui::CollapsingHeader::new(
                        egui::RichText::new(format!(
                            "{} × {} 份 — 浪费 {} ｜ {}",
                            fmt_size(group.size),
                            group.paths.len(),
                            fmt_size(group.wasted()),
                            tag
                        ))
                        .color(tag_color),
                    )
                    .id_salt(&group.hash)
                    .show(ui, |ui| {
                        let enabled = risk != dupes::Risk::High;
                        if group.paths.len() >= 2
                            && ui
                                .add_enabled(
                                    enabled,
                                    egui::Button::new("🗑 仅保留第一份（其余移入回收站）").small(),
                                )
                                .on_disabled_hover_text(
                                    "组内含系统/程序目录的文件，删除会破坏对应应用",
                                )
                                .clicked()
                        {
                            confirm = Some(group.paths[1..].to_vec());
                        }
                        for path in &group.paths {
                            let full = path.to_string_lossy().into_owned();
                            let resp = ui
                                .selectable_label(false, ellipsize(&full, 90))
                                .on_hover_text(&full);
                            resp.clone().context_menu(|ui| {
                                node_context_menu(ui, path);
                                ui.separator();
                                let file_ok = dupes::risk_of(path) != dupes::Risk::High;
                                if ui
                                    .add_enabled(file_ok, egui::Button::new("🗑 移入回收站"))
                                    .on_disabled_hover_text("系统/程序目录的文件，不建议删除")
                                    .clicked()
                                {
                                    confirm = Some(vec![path.clone()]);
                                    ui.close();
                                }
                            });
                            if resp.clicked() {
                                Self::reveal_in_explorer(path, true);
                            }
                        }
                    });
                }
            });
        if let Some(files) = confirm {
            self.dup_confirm = Some(files);
        }
    }

    /// 把文件移入回收站（可恢复），并从查重结果中移除。
    fn delete_dup_files(&mut self, files: &[PathBuf]) {
        let mut ok: Vec<PathBuf> = Vec::new();
        let mut fail = 0usize;
        for f in files {
            match trash::delete(f) {
                Ok(()) => ok.push(f.clone()),
                Err(_) => fail += 1,
            }
        }
        for g in &mut self.dup_groups {
            g.paths.retain(|p| !ok.contains(p));
        }
        self.dup_groups.retain(|g| g.paths.len() >= 2);
        self.status_msg = if fail > 0 {
            format!("已将 {} 个文件移入回收站，{} 个失败", ok.len(), fail)
        } else {
            format!("已将 {} 个文件移入回收站", ok.len())
        };
    }

    /// 把当前视图的数据导出为 CSV（UTF-8 带 BOM，Excel 可直接打开）。
    fn export_csv(&self) -> std::io::Result<PathBuf> {
        let docs = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|p| p.join("Documents"))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "无法定位 Documents 目录")
            })?;
        std::fs::create_dir_all(&docs)?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut out = String::new();
        let tag = match self.view {
            View::Treemap => {
                out.push_str("路径,大小(字节),大小,占用(字节),占用,文件数\n");
                if let Some(tree) = &self.tree {
                    let mut children = tree.node(tree.root).children.clone();
                    children.sort_by_key(|&c| std::cmp::Reverse(tree.node(c).size));
                    for c in children {
                        let n = tree.node(c);
                        out.push_str(&format!(
                            "{},{},{},{},{},{}\n",
                            csv_field(&tree.path_of(c).to_string_lossy()),
                            n.size,
                            fmt_size(n.size),
                            n.alloc,
                            fmt_size(n.alloc),
                            n.files
                        ));
                    }
                }
                "treemap"
            }
            View::BigFiles => {
                out.push_str("路径,大小(字节),大小,占用空间(字节),占用空间\n");
                for (path, size, alloc) in &self.top_files {
                    let (a_bytes, a_text) = match alloc {
                        Some(a) => (a.to_string(), fmt_size(*a)),
                        None => (String::new(), String::new()),
                    };
                    out.push_str(&format!(
                        "{},{},{},{},{}\n",
                        csv_field(&path.to_string_lossy()),
                        size,
                        fmt_size(*size),
                        a_bytes,
                        a_text
                    ));
                }
                "bigfiles"
            }
            View::FileTypes => {
                out.push_str("扩展名,文件数,总大小(字节),总大小\n");
                for (ext, count, bytes) in &self.ext_stats {
                    out.push_str(&format!(
                        "{},{},{},{}\n",
                        csv_field(ext),
                        count,
                        bytes,
                        fmt_size(*bytes)
                    ));
                }
                "filetypes"
            }
            View::Apps => {
                out.push_str("应用,来源,置信度,占用(字节),占用,文件数\n");
                for app in &self.apps {
                    out.push_str(&format!(
                        "{},{},{},{},{},{}\n",
                        csv_field(&app.name),
                        app.source,
                        app.confidence,
                        app.size,
                        fmt_size(app.size),
                        app.files
                    ));
                }
                "apps"
            }
            View::Duplicates => {
                out.push_str("组哈希,大小(字节),大小,路径\n");
                for group in &self.dup_groups {
                    for path in &group.paths {
                        out.push_str(&format!(
                            "{},{},{},{}\n",
                            group.hash,
                            group.size,
                            fmt_size(group.size),
                            csv_field(&path.to_string_lossy())
                        ));
                    }
                }
                "dupes"
            }
            View::Clean => {
                out.push_str("项目,路径,可释放(字节),可释放\n");
                for item in &self.clean_items {
                    out.push_str(&format!(
                        "{},{},{},{}\n",
                        csv_field(&item.title),
                        csv_field(&item.path.to_string_lossy()),
                        item.size,
                        fmt_size(item.size)
                    ));
                }
                "clean"
            }
            View::Trend => {
                out.push_str("目录,上次(字节),本次(字节),变化(字节)\n");
                if let Some(trend) = &self.trend {
                    for row in &trend.rows {
                        let delta = row.cur as i64 - row.prev as i64;
                        out.push_str(&format!(
                            "{},{},{},{}\n",
                            csv_field(&row.path),
                            row.prev,
                            row.cur,
                            delta
                        ));
                    }
                }
                "trend"
            }
        };

        let path = docs.join(format!("disknana-{tag}-{ts}.csv"));
        // BOM 让 Excel 正确识别 UTF-8 中文
        std::fs::write(&path, format!("\u{FEFF}{out}"))?;
        Ok(path)
    }
}

impl egui_software_backend::App for DisknanaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _backend: &mut egui_software_backend::SoftwareBackend) {
        let ctx = ui.ctx().clone();
        // 主题：亮色 / 深色
        ctx.set_theme(if self.dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        });
        self.poll_scan();
        self.poll_dupes();
        self.poll_watch();
        if self.scanning {
            // 节流到约 4fps：软件渲染每帧都是 CPU 开销，扫描期间让核
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if self.dup_running {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }

        // 树图双击下钻请求（由 paint_node 写入上下文）。
        let drill: Option<usize> = ctx.data_mut(|d| d.remove_temp(egui::Id::new("drill_down")));
        if let Some(id) = drill {
            self.view_root = id;
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
        }
        // 树图单击选中 → 目录树展开祖先并滚动定位。
        let reveal: Option<usize> = ctx.data_mut(|d| d.remove_temp(egui::Id::new("reveal_node")));
        if let Some(id) = reveal {
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
        }
        // 类型树图双击扩展名 → 切回目录模式并按该扩展名筛选。
        let ext_filter: Option<String> =
            ctx.data_mut(|d| d.remove_temp(egui::Id::new("type_ext_filter")));
        if let Some(f) = ext_filter {
            self.filter = f;
            self.color_mode = ColorMode::TopDir;
        }
        // 分布面板右键"跳转到目录树"（类型选中状态保留，切回来面板仍在）。
        let goto_dir: Option<usize> =
            ctx.data_mut(|d| d.remove_temp(egui::Id::new("goto_dir_tree")));
        if let Some(id) = goto_dir {
            self.color_mode = ColorMode::TopDir;
            self.selected = Some(id);
            self.expand_to(id);
            self.reveal = Some(id);
        }

        // ── 顶部工具栏 ──────────────────────────────────────────
        egui::Panel::top("toolbar").show_inside(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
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
                            let resp = ui.selectable_label(drive_idx == i, text);
                            if resp.clicked() {
                                picked_drive = Some(i);
                            }
                            // 用量进度条：绿 <70%，橙 <90%，红 ≥90%
                            if d.total > 0 {
                                let used = (d.total - d.free) as f32 / d.total as f32;
                                let w = resp.rect.width().max(140.0);
                                let (bar, _) = ui.allocate_exact_size(
                                    egui::vec2(w, 3.0),
                                    egui::Sense::hover(),
                                );
                                let p = ui.painter();
                                p.rect_filled(bar, 1.5, egui::Color32::from_black_alpha(40));
                                let color = if used < 0.70 {
                                    egui::Color32::from_rgb(0x43, 0xa0, 0x47)
                                } else if used < 0.90 {
                                    egui::Color32::from_rgb(0xfb, 0x8c, 0x00)
                                } else {
                                    egui::Color32::from_rgb(0xe5, 0x39, 0x35)
                                };
                                let mut fill = bar;
                                fill.set_right(bar.left() + bar.width() * used);
                                p.rect_filled(fill, 1.5, color);
                            }
                        }
                    });
                if let Some(i) = picked_drive {
                    self.drive_idx = i;
                    self.start_scan();
                }

                ui.separator();
                ui.label("着色:");
                let mode_text = match self.color_mode {
                    ColorMode::TopDir => "按一级目录",
                    ColorMode::FileType => "按文件类型",
                };
                let mut picked_mode: Option<ColorMode> = None;
                egui::ComboBox::from_id_salt("colormode")
                    .selected_text(mode_text)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.color_mode == ColorMode::TopDir, "按一级目录")
                            .clicked()
                        {
                            picked_mode = Some(ColorMode::TopDir);
                        }
                        if ui
                            .selectable_label(self.color_mode == ColorMode::FileType, "按文件类型")
                            .clicked()
                        {
                            picked_mode = Some(ColorMode::FileType);
                        }
                    });
                if let Some(m) = picked_mode {
                    self.color_mode = m;
                }

                // 大小口径：逻辑大小 / 实际占用（实际占用仅 MFT 模式有区分）
                let metric_text = match self.metric {
                    SizeMetric::Logical => "逻辑大小",
                    SizeMetric::Allocated => "实际占用",
                };
                let mut picked_metric: Option<SizeMetric> = None;
                egui::ComboBox::from_id_salt("sizemetric")
                    .selected_text(metric_text)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.metric == SizeMetric::Logical, "逻辑大小")
                            .clicked()
                        {
                            picked_metric = Some(SizeMetric::Logical);
                        }
                        if ui
                            .selectable_label(
                                self.metric == SizeMetric::Allocated,
                                "实际占用",
                            )
                            .on_hover_text("磁盘分配大小（簇对齐，稀疏/压缩文件更小）；需 MFT 模式，目录遍历下等于逻辑大小")
                            .clicked()
                        {
                            picked_metric = Some(SizeMetric::Allocated);
                        }
                    });
                if let Some(m) = picked_metric {
                    self.metric = m;
                }

                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(160.0)
                        .hint_text("🔍 筛选目录 / 文件名…"),
                );

                if self.scanning {
                    if ui.button("■ 停止").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    if ui.button("⟳ 重新扫描").clicked() {
                        self.start_scan();
                    }
                    if !self.can_mft
                        && ui
                            .button("⚡ 管理员模式")
                            .on_hover_text("以管理员身份重启，启用 MFT 直读扫描（秒级）")
                            .clicked()
                    {
                        relaunch_elevated();
                    }
                }
            });

            // 第二行：视图切换 + 导出
            ui.horizontal(|ui| {
                ui.label("视图:");
                for (v, label) in VIEWS {
                    if ui.selectable_label(self.view == v, label).clicked() {
                        self.view = v;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("⤓ 导出 CSV")
                        .on_hover_text("把当前视图的数据导出到 Documents 目录")
                        .clicked()
                    {
                        match self.export_csv() {
                            Ok(p) => {
                                // 导出文件会触发监听事件，登记为自身写入避免误报"有变动"
                                self.self_writes.push(p.clone());
                                self.self_writes.truncate(8);
                                self.status_msg = format!("已导出：{}", p.display());
                            }
                            Err(e) => {
                                self.status_msg = format!("导出失败：{e}");
                            }
                        }
                    }
                    if ui
                        .button(if self.dark_mode {
                            "☀ 浅色"
                        } else {
                            "☾ 深色"
                        })
                        .on_hover_text("切换亮色 / 深色模式")
                        .clicked()
                    {
                        self.dark_mode = !self.dark_mode;
                        config::save_theme(self.dark_mode);
                    }
                    if ui
                        .button("⚙ 排除项")
                        .on_hover_text("配置扫描时跳过的目录/文件名")
                        .clicked()
                    {
                        self.show_excludes_win = true;
                    }
                    ui.label(
                        egui::RichText::new("拖拽悬浮查看 · 双击下钻 · 单击选中")
                            .color(egui::Color32::GRAY)
                            .size(11.0),
                    );
                });
            });
            ui.add_space(4.0);
        });

        // ── 排除规则设置窗口 ─────────────────────────────────────
        if self.show_excludes_win {
            let mut open = true;
            egui::Window::new("⚙ 扫描排除项")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([460.0, 360.0])
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "每行一个目录/文件名（不区分大小写），扫描时跳过；# 开头为注释。",
                        )
                        .color(ui.visuals().weak_text_color())
                        .size(11.5),
                    );
                    ui.add_space(6.0);
                    let rule_count = config::parse_excludes(&self.excludes_text).len();
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.excludes_text)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(14)
                                        .code_editor(),
                                );
                            });
                        });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{rule_count} 条规则"))
                                .color(ui.visuals().weak_text_color())
                                .size(11.5),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(egui::RichText::new("保存并重新扫描").strong())
                                .clicked()
                                && config::save_excludes(&self.excludes_text).is_ok()
                            {
                                self.show_excludes_win = false;
                                self.start_scan();
                            }
                            if ui.button("保存").clicked() {
                                self.status_msg = match config::save_excludes(&self.excludes_text)
                                {
                                    Ok(()) => "排除项已保存，下次扫描生效".to_owned(),
                                    Err(e) => format!("保存失败：{e}"),
                                };
                            }
                        });
                    });
                });
            if !open {
                self.show_excludes_win = false;
            }
        }

        // ── 重复文件删除确认窗 ───────────────────────────────────
        if let Some(files) = self.dup_confirm.clone() {
            let freed: u64 = files
                .iter()
                .map(|f| {
                    self.dup_groups
                        .iter()
                        .find(|g| g.paths.contains(f))
                        .map(|g| g.size)
                        .unwrap_or(0)
                })
                .sum();
            let mut close = false;
            let mut do_delete = false;
            egui::Window::new("🗑 确认删除")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label(format!(
                        "将把以下 {} 个重复文件移入回收站（可恢复），释放 {}：",
                        files.len(),
                        fmt_size(freed)
                    ));
                    ui.add_space(4.0);
                    for f in files.iter().take(8) {
                        ui.label(
                            egui::RichText::new(ellipsize(&f.to_string_lossy(), 70)).size(11.5),
                        );
                    }
                    if files.len() > 8 {
                        ui.label(
                            egui::RichText::new(format!("… 共 {} 个", files.len()))
                                .color(egui::Color32::GRAY)
                                .size(11.0),
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(egui::RichText::new("移入回收站").strong())
                            .clicked()
                        {
                            do_delete = true;
                            close = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });
            if do_delete {
                self.delete_dup_files(&files);
            }
            if close {
                self.dup_confirm = None;
            }
        }

        // ── 底部状态栏 ──────────────────────────────────────────
        egui::Panel::bottom("statusbar").show_inside(ui, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if let (Some(tree), Some(sel)) = (&self.tree, self.selected) {
                    let n = tree.node(sel);
                    ui.label(format!(
                        "已选: {} — {}（{} 个文件）",
                        n.name,
                        fmt_size(n.metric_size(self.metric)),
                        n.files
                    ));
                    ui.separator();
                    ui.label(
                        egui::RichText::new(tree.path_of(sel).to_string_lossy())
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
                    if self.fs_changed && !self.scanning {
                        if ui
                            .button(egui::RichText::new("⟳ 有变动 · 点击刷新").strong())
                            .on_hover_text("检测到文件新增/改名，点击重新扫描")
                            .clicked()
                        {
                            self.start_scan();
                        }
                        ui.separator();
                    }
                    if let Some(tree) = &self.tree {
                        let r = tree.node(tree.root);
                        ui.label(
                            egui::RichText::new(format!(
                                "总计 {} · {} 个文件 · 用时 {:.1}s · {}",
                                fmt_size(r.metric_size(self.metric)),
                                r.files,
                                self.scan_secs,
                                self.scan_mode
                            ))
                            .size(11.0),
                        );
                    }
                });
            });
            ui.add_space(2.0);
        });

        // ── 左侧：目录树 / 类型分布（按文件类型模式下切换）────────
        egui::Panel::left("tree_panel")
            .resizable(true)
            .default_size(320.0)
            .size_range(200.0..=480.0)
            .show_inside(ui, |ui| {
                ui.add_space(4.0);
                if self.view == View::Treemap && self.color_mode == ColorMode::FileType {
                    self.show_type_distribution(ui);
                    return;
                }
                let filter = self.filter.clone();
                if let Some(tree) = &self.tree {
                    let root = tree.root;
                    let DisknanaApp {
                        selected,
                        view_root,
                        expanded,
                        reveal,
                        metric,
                        ..
                    } = self;
                    let metric = *metric;
                    egui::ScrollArea::both()
                        .auto_shrink([false; 2])
                        .show(ui, |ui| {
                            show_tree_node(
                                ui, tree, root, 0, &filter, selected, view_root, expanded, reveal,
                                metric,
                            );
                        });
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

        // ── 中央：面包屑（仅目录树图）+ 当前视图 ─────────────────
        if self.view == View::Treemap && self.color_mode == ColorMode::TopDir {
            egui::Panel::top("breadcrumb").show_inside(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if let Some(tree) = &self.tree {
                        let chain = tree.ancestors(self.view_root);
                        let last = *chain.last().unwrap_or(&self.view_root);
                        for id in &chain {
                            let label = if *id == tree.root {
                                tree.path_of(*id).to_string_lossy().into_owned()
                            } else {
                                tree.node(*id).name.clone()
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
        }

        egui::CentralPanel::default().show_inside(ui, |ui| {
            match self.view {
                View::Treemap => match self.color_mode {
                    ColorMode::TopDir => {
                        if let Some(tree) = &self.tree {
                            let view = self.view_root;
                            paint_treemap(
                                ui,
                                tree,
                                view,
                                &mut self.selected,
                                &mut self.paint_cache,
                                TreeKind::Dirs,
                                self.scanning,
                                self.metric,
                            );
                        } else {
                            ui.centered_and_justified(|ui| {
                                if self.scanning {
                                    ui.spinner();
                                }
                            });
                        }
                    }
                    ColorMode::FileType => {
                        if let Some(tt) = &self.type_tree {
                            let r = tt.root;
                            paint_treemap(
                                ui,
                                tt,
                                r,
                                &mut self.type_selected,
                                &mut self.paint_cache,
                                TreeKind::Types,
                                self.scanning,
                                self.metric,
                            );
                        } else {
                            ui.centered_and_justified(|ui| {
                                if self.scanning {
                                    ui.spinner();
                                }
                            });
                        }
                    }
                },
                View::BigFiles => self.show_big_files(ui),
                View::FileTypes => self.show_file_types(ui),
                View::Apps => self.show_apps(ui),
                View::Duplicates => self.show_dupes(ui),
                View::Clean => self.show_clean(ui),
                View::Trend => self.show_trend(ui),
            }
        });
    }
}

/// 以管理员身份重启自身（UAC 弹窗），用于启用 MFT 直读。
#[cfg(windows)]
fn relaunch_elevated() {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let exe_w: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            exe_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
    std::process::exit(0);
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
    reveal: &mut Option<usize>,
    metric: SizeMetric,
) {
    let node = tree.node(id);
    let f = filter.to_lowercase();
    let matches = f.is_empty()
        || node.name.to_lowercase().contains(&f)
        || tree
            .path_of(id)
            .to_string_lossy()
            .to_lowercase()
            .contains(&f);

    // 筛选时：不匹配且子树也无匹配 → 整棵子树隐藏
    if !f.is_empty() && !matches && !subtree_matches(tree, id, &f) {
        return;
    }

    // 可用字符数随缩进递减，超长名称截断为省略号，防止行宽溢出面板
    let max_chars =
        ((ui.available_width() - depth as f32 * 14.0 - 150.0) / 13.0).clamp(8.0, 80.0) as usize;

    let row = ui.horizontal(|ui| {
        ui.add_space(depth as f32 * 14.0);
        let has_children = !node.children.is_empty();
        let is_expanded = expanded.contains(&id) || !f.is_empty();
        if has_children {
            let arrow = paint_arrow(ui, is_expanded);
            if arrow.clicked() && f.is_empty() {
                if is_expanded {
                    expanded.remove(&id);
                } else {
                    expanded.insert(id);
                }
            }
        } else {
            ui.add_space(16.0);
        }
        paint_folder_icon(ui);

        let label = if id == tree.root {
            tree.path_of(id).to_string_lossy().into_owned()
        } else {
            ellipsize(&node.name, max_chars)
        };
        let is_sel = *selected == Some(id);
        let is_view = *view_root == id;
        let text = egui::RichText::new(label).size(12.5);
        let text = if is_view {
            text.color(egui::Color32::LIGHT_BLUE).strong()
        } else {
            text
        };
        let resp = ui.selectable_label(is_sel, text);
        let node_path = tree.path_of(id);
        resp.clone().on_hover_text(node_path.to_string_lossy());
        resp.clone()
            .context_menu(|ui| node_context_menu(ui, &node_path));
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
                egui::RichText::new(fmt_size(node.metric_size(metric)))
                    .color(egui::Color32::GRAY)
                    .size(11.5),
            );
        });
    });

    // 树图点击定位：滚动到对应行（仅一次）
    if *reveal == Some(id) {
        ui.scroll_to_rect(row.response.rect, Some(egui::Align::Center));
        *reveal = None;
    }

    let show_children = expanded.contains(&id) || !f.is_empty();
    if show_children {
        // 按大小降序
        let mut children = node.children.clone();
        children.sort_by_key(|&c| std::cmp::Reverse(tree.node(c).metric_size(metric)));
        for child in children {
            show_tree_node(
                ui,
                tree,
                child,
                depth + 1,
                filter,
                selected,
                view_root,
                expanded,
                reveal,
                metric,
            );
        }
    }
}

fn subtree_matches(tree: &Tree, id: usize, f: &str) -> bool {
    tree.node(id).children.iter().any(|&c| {
        let n = tree.node(c);
        n.name.to_lowercase().contains(f) || subtree_matches(tree, c, f)
    })
}

/// 画展开/收起小三角（不依赖字体字形，避免缺字符显示为方框）。
fn paint_arrow(ui: &mut egui::Ui, expanded: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(16.0, 14.0), egui::Sense::click());
    let c = rect.center();
    let pts = if expanded {
        vec![
            c + egui::vec2(-4.5, -2.0),
            c + egui::vec2(4.5, -2.0),
            c + egui::vec2(0.0, 3.5),
        ]
    } else {
        vec![
            c + egui::vec2(-2.0, -4.5),
            c + egui::vec2(-2.0, 4.5),
            c + egui::vec2(3.5, 0.0),
        ]
    };
    let color = if resp.hovered() {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
    resp
}

/// 画一个小文件夹图标（微软雅黑没有 emoji 字形，📁 会渲染成怪符号）。
fn paint_folder_icon(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 14.0), egui::Sense::hover());
    let p = ui.painter();
    let dark = ui.visuals().dark_mode;
    let (tab_c, body_c) = if dark {
        (
            egui::Color32::from_rgb(0xb8, 0x8a, 0x3d),
            egui::Color32::from_rgb(0xd4, 0xa7, 0x4e),
        )
    } else {
        (
            egui::Color32::from_rgb(0xd9, 0xa4, 0x41),
            egui::Color32::from_rgb(0xec, 0xc2, 0x6b),
        )
    };
    let tab = egui::Rect::from_min_size(rect.min + egui::vec2(1.0, 2.0), egui::vec2(6.5, 4.0));
    let body = egui::Rect::from_min_size(rect.min + egui::vec2(1.0, 5.0), egui::vec2(14.0, 8.0));
    p.rect_filled(tab, 1.5, tab_c);
    p.rect_filled(body, 1.5, body_c);
    ui.add_space(2.0);
}

/// 超长名称截断为省略号（按字符数，CJK 与 ASCII 均按 1 计）。
fn ellipsize(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        name.to_owned()
    } else {
        let head: String = name.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// 趋势折线图：根目录总大小随时间变化（纯 painter 绘制，无图表依赖）。
fn draw_trend_chart(ui: &mut egui::Ui, series: &[(u64, u64)]) {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 140.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, egui::Color32::from_gray(200)),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(egui::vec2(10.0, 18.0));

    let t0 = series.first().unwrap().0;
    let t1 = series.last().unwrap().0;
    let (mut smin, mut smax) = (u64::MAX, 0u64);
    for &(_, s) in series {
        smin = smin.min(s);
        smax = smax.max(s);
    }
    let t_range = (t1 - t0).max(1) as f32;
    let s_range = (smax - smin).max(1) as f32;

    let blue = egui::Color32::from_rgb(0x56, 0x9c, 0xd6);
    let pts: Vec<egui::Pos2> = series
        .iter()
        .map(|&(t, s)| {
            egui::pos2(
                inner.left() + (t - t0) as f32 / t_range * inner.width(),
                inner.bottom() - (s - smin) as f32 / s_range * inner.height(),
            )
        })
        .collect();
    painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(2.0_f32, blue)));
    for p in &pts {
        painter.circle_filled(*p, 3.0, blue);
    }

    // 轴标签：上限/下限/时间范围
    let gray = egui::Color32::GRAY;
    let font = egui::FontId::proportional(10.5);
    painter.text(
        rect.left_top() + egui::vec2(6.0, 3.0),
        egui::Align2::LEFT_TOP,
        fmt_size(smax),
        font.clone(),
        gray,
    );
    painter.text(
        rect.left_bottom() + egui::vec2(6.0, -3.0),
        egui::Align2::LEFT_BOTTOM,
        fmt_size(smin),
        font.clone(),
        gray,
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    painter.text(
        rect.right_top() + egui::vec2(-6.0, 3.0),
        egui::Align2::RIGHT_TOP,
        format!(
            "{} → {}",
            history::age_text(now.saturating_sub(t0)),
            history::age_text(now.saturating_sub(t1))
        ),
        font.clone(),
        gray,
    );

    // 悬浮：高亮最近的数据点并标注数值
    if let Some(pos) = resp.hover_pos() {
        if let Some((i, p)) = pts
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (a.x - pos.x)
                    .abs()
                    .partial_cmp(&(b.x - pos.x).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        {
            painter.circle_filled(*p, 5.0, egui::Color32::from_rgb(0xd1, 0x69, 0x69));
            let label = format!(
                "{} · {}",
                fmt_size(series[i].1),
                history::age_text(now.saturating_sub(series[i].0))
            );
            let label_pos = egui::pos2(
                (p.x + 8.0).min(rect.right() - 110.0),
                (p.y - 20.0).max(rect.top() + 4.0),
            );
            painter.text(
                label_pos,
                egui::Align2::LEFT_TOP,
                label,
                egui::FontId::proportional(11.0),
                ui.visuals().strong_text_color(),
            );
        }
    }
}

/// CSV 字段转义：含逗号/引号/换行时加引号并双写内部引号。
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// 复制文本到系统剪贴板（软件渲染后端未集成 clipboard，直接走 Win32）。
#[cfg(windows)]
fn copy_to_clipboard(text: &str) {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        if !h.is_null() {
            let p = GlobalLock(h);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p as *mut u16, wide.len());
                GlobalUnlock(h);
                SetClipboardData(CF_UNICODETEXT, h); // 成功后句柄所有权移交系统
            }
        }
        CloseClipboard();
    }
}

/// 目录节点右键菜单：打开位置 / 复制路径。
fn node_context_menu(ui: &mut egui::Ui, path: &std::path::Path) {
    if ui.button("📂 在资源管理器中打开").clicked() {
        DisknanaApp::reveal_in_explorer(path, path.is_file());
        ui.close();
    }
    if ui.button("📋 复制路径").clicked() {
        copy_to_clipboard(&path.to_string_lossy());
        ui.close();
    }
}

/// 数据指纹：视角 / 节点数 / 根大小（两种口径）/ 口径（不含画布尺寸，尺寸变化走防抖）。
fn data_key(tree: &Tree, root: usize, metric: SizeMetric) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut h);
    tree.nodes.len().hash(&mut h);
    let r = tree.node(tree.root);
    r.size.hash(&mut h);
    r.alloc.hash(&mut h);
    (metric as u8).hash(&mut h);
    h.finish()
}

/// 树图渲染：布局结果按指纹缓存，命中时只做绘制 + 交互。
/// 重建策略：数据/视角变化立即重建（扫描中限频 500ms）；
/// 仅画布尺寸变化（最大化/拖边框）防抖 120ms，过渡帧沿用旧布局。
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn paint_treemap(
    ui: &mut egui::Ui,
    tree: &Tree,
    root: usize,
    selected: &mut Option<usize>,
    cache: &mut Option<LayoutCache>,
    kind: TreeKind,
    scanning: bool,
    metric: SizeMetric,
) {
    let avail = ui.available_size();
    // 整幅区域一次交互，命中测试用缓存矩形做（不再为每个色块建 Response）
    let (rect, resp) = ui.allocate_exact_size(avail, egui::Sense::click());
    let painter = ui.painter_at(rect);
    let base = treemap::Rect::new(rect.left(), rect.top(), rect.width(), rect.height());

    let dkey = data_key(tree, root, metric);
    let (w_bits, h_bits) = (base.w.to_bits(), base.h.to_bits());
    let rebuild = match cache.as_ref() {
        None => true,
        Some(c) if c.data_key != dkey => {
            // 数据/视角变化：扫描中限频，避免拖慢下拉菜单等交互
            !(scanning && c.built.elapsed() < std::time::Duration::from_millis(500))
        }
        Some(c) if c.w_bits != w_bits || c.h_bits != h_bits => {
            // 仅尺寸变化：防抖，resize 结束后补一帧重算
            if c.built.elapsed() < std::time::Duration::from_millis(120) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(120));
                false
            } else {
                true
            }
        }
        Some(_) => false,
    };
    if rebuild {
        let mut list = Vec::new();
        build_paint_list(tree, root, base, 0, &mut list, metric, &painter);
        let texture = rasterize_treemap(tree, &list, rect).map(|img| {
            ui.ctx()
                .load_texture("treemap", img, egui::TextureOptions::LINEAR)
        });
        *cache = Some(LayoutCache {
            data_key: dkey,
            w_bits,
            h_bits,
            built: Instant::now(),
            list,
            texture,
        });
    }
    let c = cache.as_ref().unwrap();

    // 每帧实际绘制：1 张纹理 + 少量预排版标签 + 选中描边
    if let Some(tex) = &c.texture {
        painter.image(
            tex.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
    for item in &c.list {
        for (pos, galley) in &item.labels {
            painter.galley(*pos, galley.clone(), egui::Color32::from_black_alpha(190));
        }
    }
    if let Some(sel) = *selected {
        if let Some(item) = c.list.iter().find(|i| i.id == sel && !i.leaf_overlay) {
            painter.rect_stroke(
                item.rect,
                0.0,
                egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }
    }

    // 命中测试：列表后画的在上层，倒序取第一个包含光标的块
    let hit = |pos: egui::Pos2| -> Option<usize> {
        c.list
            .iter()
            .rev()
            .find(|i| i.id != usize::MAX && i.rect.contains(pos))
            .map(|i| i.id)
    };
    let hovered = resp.hover_pos().and_then(hit);

    // 右键菜单
    if kind == TreeKind::Dirs {
        resp.context_menu(|ui| {
            if let Some(id) = ui.ctx().pointer_interact_pos().and_then(hit) {
                let p = tree.path_of(id);
                node_context_menu(ui, &p);
            }
        });
    } else {
        // 类型树图块：查看分布 / 按扩展名筛选目录树 / 复制名称
        resp.context_menu(|ui| {
            if let Some(id) = ui.ctx().pointer_interact_pos().and_then(hit) {
                let n = tree.node(id);
                if ui.button("🔍 在左侧查看分布").clicked() {
                    *selected = Some(id);
                    ui.close();
                }
                if n.children.is_empty() && n.name.starts_with('.') {
                    if ui
                        .button("🌲 在目录树中筛选此扩展名")
                        .on_hover_text("切回目录模式并按该扩展名筛选")
                        .clicked()
                    {
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(egui::Id::new("type_ext_filter"), n.name.clone())
                        });
                        ui.close();
                    }
                }
                if ui.button("📋 复制名称").clicked() {
                    copy_to_clipboard(&n.name);
                    ui.close();
                }
            }
        });
    }

    match kind {
        TreeKind::Dirs => {
            // 滚轮缩放：上滚下钻到悬停块，下滚回到上一级（面包屑同样可返回）
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if resp.hovered() && scroll != 0.0 {
                if scroll > 0.0 {
                    if let Some(id) = hovered {
                        if !tree.node(id).children.is_empty() && id != root {
                            *selected = Some(id);
                            set_view_root(ui, id);
                        }
                    }
                } else if root != tree.root {
                    set_view_root(ui, tree.node(root).parent);
                }
            }
            if resp.double_clicked() {
                if let Some(id) = hovered {
                    if !tree.node(id).children.is_empty() {
                        // 下钻（通知外层改 view_root —— 通过上下文中转）
                        *selected = Some(id);
                        set_view_root(ui, id);
                    }
                }
            } else if resp.clicked() {
                if let Some(id) = hovered {
                    *selected = Some(id);
                    // 通知目录树展开祖先并滚动定位
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(egui::Id::new("reveal_node"), id));
                }
            }
        }
        TreeKind::Types => {
            // 单击选中（左侧显示分布）；双击不再跳转，避免打断查看
            if resp.clicked() {
                if let Some(id) = hovered {
                    *selected = Some(id);
                }
            }
        }
    }
    // 悬浮：双口径不一致时同时显示（稀疏/压缩文件）
    if let Some(id) = hovered {
        let n = tree.node(id);
        let size_txt = if n.alloc != n.size {
            format!("{} / 占用 {}", fmt_size(n.size), fmt_size(n.alloc))
        } else {
            fmt_size(n.size)
        };
        resp.on_hover_text(format!(
            "{} — {}（{} 个文件）\n滚轮：缩放 · 双击：下钻",
            n.name, size_txt, n.files
        ));
    }
}

/// 把树图色块光栅化为一张纹理（布局重建时调用一次）。
fn rasterize_treemap(tree: &Tree, list: &[PaintItem], base: egui::Rect) -> Option<egui::ColorImage> {
    let w = base.width().round() as i32;
    let h = base.height().round() as i32;
    if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let mut buf = vec![0u8; w * h * 4];
    // 闭包借用 base/w/h，buf 作为参数传入
    let fill = |buf: &mut [u8], r: egui::Rect, c: egui::Color32| {
        let x0 = ((r.left() - base.left()).floor() as i32).clamp(0, w as i32);
        let y0 = ((r.top() - base.top()).floor() as i32).clamp(0, h as i32);
        let x1 = ((r.right() - base.left()).ceil() as i32).clamp(0, w as i32);
        let y1 = ((r.bottom() - base.top()).ceil() as i32).clamp(0, h as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let row_len = (x1 - x0) as usize * 4;
        let px = c.to_array();
        let mut row = Vec::with_capacity(row_len);
        for _ in 0..(x1 - x0) {
            row.extend_from_slice(&px);
        }
        for y in y0 as usize..y1 as usize {
            let start = (y * w + x0 as usize) * 4;
            buf[start..start + row_len].copy_from_slice(&row);
        }
    };
    for item in list {
        let color = if item.leaf_overlay {
            if item.id == usize::MAX {
                egui::Color32::DARK_GRAY
            } else {
                color_for(tree, item.id).gamma_multiply(1.0 - (item.depth.min(6) as f32) * 0.09)
            }
        } else {
            color_for(tree, item.id).gamma_multiply(1.0 - (item.depth.min(5) as f32) * 0.10)
        };
        fill(&mut buf, item.rect, color);
        if !item.leaf_overlay {
            // 1px 内侧描边（与原先矢量描边视觉一致）
            let sc = egui::Color32::from_black_alpha(120);
            let r = item.rect;
            fill(
                &mut buf,
                egui::Rect::from_min_max(r.min, egui::pos2(r.max.x, r.min.y + 1.0)),
                sc,
            );
            fill(
                &mut buf,
                egui::Rect::from_min_max(egui::pos2(r.min.x, r.max.y - 1.0), r.max),
                sc,
            );
            fill(
                &mut buf,
                egui::Rect::from_min_max(r.min, egui::pos2(r.min.x + 1.0, r.max.y)),
                sc,
            );
            fill(
                &mut buf,
                egui::Rect::from_min_max(egui::pos2(r.max.x - 1.0, r.min.y), r.max),
                sc,
            );
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([w, h], &buf))
}

/// 递归计算树图布局，产出扁平绘制列表（供缓存）；标签在构建时预排版。
fn build_paint_list(
    tree: &Tree,
    id: usize,
    rect: treemap::Rect,
    depth: usize,
    out: &mut Vec<PaintItem>,
    metric: SizeMetric,
    painter: &egui::Painter,
) {
    let node = tree.node(id);
    let to_egui = |r: &treemap::Rect| {
        egui::Rect::from_min_size(egui::pos2(r.x, r.y), egui::vec2(r.w, r.h))
    };
    let egui_rect = to_egui(&rect);
    if egui_rect.width() < 2.0 || egui_rect.height() < 2.0 {
        return;
    }

    if node.children.is_empty() {
        // 叶子目录：覆盖一层压暗填充
        out.push(PaintItem {
            id,
            rect: egui_rect,
            depth,
            leaf_overlay: true,
            labels: Vec::new(),
        });
        return;
    }

    let mut items: Vec<(usize, u64)> = node
        .children
        .iter()
        .map(|&c| (c, tree.node(c).metric_size(metric)))
        .filter(|(_, s)| *s > 0)
        .collect();
    if items.is_empty() {
        // 全部为零大小：灰色填充（id = usize::MAX 作为哨兵）
        out.push(PaintItem {
            id: usize::MAX,
            rect: egui_rect,
            depth,
            leaf_overlay: true,
            labels: Vec::new(),
        });
        return;
    }
    items.sort_by_key(|&(_, s)| std::cmp::Reverse(s));

    let layout = treemap::squarify(&items, rect);
    for (child_id, child_rect) in layout {
        let c_egui = to_egui(&child_rect);
        // 预排版标签：名称（超宽省略号截断）+ 高度允许时第二行大小
        let mut labels: Vec<(egui::Pos2, Arc<egui::Galley>)> = Vec::new();
        if c_egui.width() > 36.0 && c_egui.height() > 16.0 {
            let child = tree.node(child_id);
            let font = egui::FontId::proportional((11.5 - depth as f32).max(9.0));
            // 文字色按底色明暗自适应（暗底白字、亮底黑字）
            let bg = color_for(tree, child_id)
                .gamma_multiply(1.0 - (depth.min(5) as f32) * 0.10);
            let lum = 0.2126 * bg.r() as f32 + 0.7152 * bg.g() as f32 + 0.0722 * bg.b() as f32;
            let fg = if lum > 140.0 {
                egui::Color32::from_black_alpha(210)
            } else {
                egui::Color32::from_white_alpha(235)
            };
            let max_w = c_egui.width() - 8.0;
            let name = &child.name;
            let full = painter.layout_no_wrap(name.clone(), font.clone(), fg);
            let galley = if full.size().x <= max_w {
                full
            } else {
                // 按比例估算可放下的字符数，追加省略号
                let n_chars = name.chars().count();
                let keep =
                    ((max_w / full.size().x) * n_chars as f32) as usize;
                let keep = keep.saturating_sub(1).clamp(1, n_chars.saturating_sub(1));
                let t: String = name.chars().take(keep).collect();
                painter.layout_no_wrap(format!("{t}…"), font.clone(), fg)
            };
            if galley.size().x <= max_w && galley.size().y < c_egui.height() - 4.0 {
                labels.push((c_egui.left_top() + egui::vec2(4.0, 2.0), galley));
                // 高度足够时第二行显示大小
                let size_font = egui::FontId::proportional((10.0 - depth as f32).max(8.5));
                let size_g = painter.layout_no_wrap(
                    fmt_size(child.metric_size(metric)),
                    size_font,
                    fg.gamma_multiply(0.75),
                );
                let need = labels[0].1.size().y + 1.0 + size_g.size().y;
                if need < c_egui.height() - 6.0 && size_g.size().x <= max_w {
                    let y = c_egui.top() + 2.0 + labels[0].1.size().y + 1.0;
                    labels.push((egui::pos2(c_egui.left() + 4.0, y), size_g));
                }
            }
        }
        // 标签占据的高度带：子块内嵌布局从标签带下方开始，父子标签不再重叠
        let label_band: f32 = if labels.is_empty() {
            0.0
        } else {
            labels.iter().map(|(_, g)| g.size().y).sum::<f32>() + 4.0
        };
        out.push(PaintItem {
            id: child_id,
            rect: c_egui,
            depth,
            leaf_overlay: false,
            labels,
        });
        // 递归（留出描边间隙 + 标签带）
        let inset = treemap::Rect::new(
            child_rect.x + 1.0,
            child_rect.y + 1.0 + label_band,
            (child_rect.w - 2.0).max(0.0),
            (child_rect.h - 2.0 - label_band).max(0.0),
        );
        build_paint_list(tree, child_id, inset, depth + 1, out, metric, painter);
    }
}

/// 树图双击下钻：把目标节点暂存到上下文，下一帧由 App 读取。
fn set_view_root(ui: &egui::Ui, id: usize) {
    ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("drill_down"), id));
}

/// 分布面板右键"跳转到目录树"：把目标节点暂存到上下文，下一帧由 App 读取。
fn goto_request(ui: &egui::Ui, id: usize) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new("goto_dir_tree"), id));
}

/// 按一级目录取色。
fn color_for(tree: &Tree, id: usize) -> egui::Color32 {
    let top = tree.top_level(id);
    PALETTE[top % PALETTE.len()]
}

/// 扩展名 → 类型类别。
fn category_of(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" | "tif" | "tiff"
        | "heic" | "raw" | "psd" => "图片",
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m2ts" | "rmvb" => "视频",
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "wma" | "m4a" | "ape" => "音频",
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "pdf" | "txt" | "md" | "epub"
        | "csv" => "文档",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "img" | "wim" => "压缩/镜像",
        "exe" | "dll" | "msi" | "sys" | "com" | "bat" | "ps1" => "程序",
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "java" | "c" | "cpp" | "h" | "hpp" | "go"
        | "cs" | "json" | "xml" | "yaml" | "yml" | "toml" | "html" | "css" | "sql" | "sh" => {
            "代码/配置"
        }
        "(无扩展名)" => "(无扩展名)",
        _ => "其他",
    }
}

/// 由扩展名统计合成一棵二级树：根 → 类型类别 → 扩展名，供"按文件类型"树图使用。
/// 合成节点没有真实路径，交互上不支持打开位置/下钻。
fn build_type_tree(ext_stats: &[(String, u64, u64)], root_name: String) -> Tree {
    let mut tree = Tree::default();
    tree.root = 0;
    tree.nodes.push(model::DirNode {
        name: root_name,
        size: 0,
        alloc: 0,
        files: 0,
        parent: 0,
        children: Vec::new(),
        ext_own: Vec::new(),
    });

    // 按类别聚合
    let mut groups: std::collections::HashMap<&'static str, Vec<(String, u64, u64)>> =
        std::collections::HashMap::new();
    for (ext, count, bytes) in ext_stats {
        groups
            .entry(category_of(ext))
            .or_default()
            .push((ext.clone(), *count, *bytes));
    }
    let mut cats: Vec<(&'static str, u64, u64, Vec<(String, u64, u64)>)> = groups
        .into_iter()
        .map(|(cat, items)| {
            let bytes = items.iter().map(|i| i.2).sum();
            let count = items.iter().map(|i| i.1).sum();
            (cat, bytes, count, items)
        })
        .collect();
    cats.sort_by_key(|c| std::cmp::Reverse(c.1));

    for (cat, bytes, count, mut items) in cats {
        items.sort_by_key(|i| std::cmp::Reverse(i.2));
        let cat_id = tree.nodes.len();
        tree.nodes.push(model::DirNode {
            name: cat.to_owned(),
            size: bytes,
            alloc: bytes,
            files: count,
            parent: 0,
            children: Vec::with_capacity(items.len()),
            ext_own: Vec::new(),
        });
        tree.nodes[0].children.push(cat_id);
        tree.nodes[0].size += bytes;
        tree.nodes[0].alloc += bytes;
        tree.nodes[0].files += count;
        for (ext, count, bytes) in items {
            let display = if ext == "(无扩展名)" {
                ext
            } else {
                format!(".{ext}")
            };
            let eid = tree.nodes.len();
            tree.nodes.push(model::DirNode {
                name: display,
                size: bytes,
                alloc: bytes,
                files: count,
                parent: cat_id,
                children: Vec::new(),
                ext_own: Vec::new(),
            });
            tree.nodes[cat_id].children.push(eid);
        }
    }
    tree
}
