# Disknana — 技术架构文档

> 配套文件：`docs/requirements.md`。本文描述 v1 目标架构（Rust workspace + egui GUI + CLI）。

## 1. 总体结构

```
┌────────────────────────────────────────────────────────┐
│  GUI (egui/eframe)         CLI (clap)                   │
│  ┌─────────────┐          disknana scan / report        │
│  │ 视图层 Views │                                       │
│  └──────┬──────┘                                       │
│         │ 事件 (Command) / 订阅 (ScanEvent)             │
│  ┌──────▼──────────────────────────────────────┐       │
│  │              Core (核心逻辑库)                │       │
│  │  AppService / ScanService / ReportService  │       │
│  └──────┬───────────────────────┬──────────────┘       │
│         │                       │                      │
│  ┌──────▼───────┐        ┌──────▼───────┐              │
│  │ Attribution  │        │   Scanner    │              │
│  │ (归因引擎)    │        │ (扫描引擎)    │              │
│  └──────┬───────┘        └──────┬───────┘              │
└─────────┼───────────────────────┼──────────────────────┘
          │                       │
  Registry/Appx/FS        Win32 FS APIs
          │                       │
  ┌───────▼───────────────────────▼───────┐
  │            Storage (SQLite)           │
  └───────────────────────────────────────┘
```

## 2. Workspace 划分（crates）

```
disknana/                      # Cargo workspace
├── Cargo.toml                # workspace 根
├── crates/
│   ├── core/                 # 纯逻辑，无 GUI 依赖，可被 CLI/GUI 复用
│   │   ├── scanner/          # 目录扫描
│   │   ├── attribution/      # 应用归因
│   │   ├── model/            # 数据结构与事件
│   │   ├── store/            # SQLite 持久化
│   │   └── report/           # JSON/CSV 导出
│   ├── cli/                  # bin：disknana.exe scan|report|apps
│   └── gui/                  # bin：egui 桌面程序
```

### crates/core

| 模块 | 职责 | 关键类型 |
|---|---|---|
| `model` | 领域模型、事件 | `Volume, App, AppPath, DirNode, ScanRun, ScanEvent` |
| `scanner` | 并发目录遍历、大小口径、去重 | `Scanner, ScanConfig, SizeKind` |
| `attribution` | 建立“应用→路径”映射 | `AttributionEngine, AppSource, Confidence` |
| `store` | 扫描历史与规则落库 | `Store`, migrations |
| `report` | 报告序列化 | `Report, JsonExporter, CsvExporter` |

## 3. 关键设计

### 3.1 扫描引擎（scanner）

- **入口**：`Scanner::scan(&ScanConfig) -> mpsc::Receiver<ScanEvent>`，流式产出事件（`DirVisited / Progress / Done`），GUI 边扫边渲染。
- **并行策略**：固定大小线程池（默认 = min(8, CPU))，把顶层目录（`C:\Program Files\*` 等）作为任务分片丢入 `tokio`/`rayon` 线程池；子目录内串行递归，避免任务爆炸。
- **大小口径**：默认用 `GetCompressedFileSizeW` 取**实际占用**（处理稀疏文件/压缩/OneDrive 按需文件），逻辑大小用 `GetFileAttributesExW` 的 `nFileSize`。
- **去重**：记录 `(volume_serial, file_index)` 到会话内 `HashSet`，硬链接只计一次。
- **跳过规则**：默认排除 `$RECYCLE.BIN`、`System Volume Information`、`pagefile.sys`、`hiberfil.sys`；junction/symlink 默认不跟随（可配）。用户可配置排除 glob（`.git`、`node_modules`）。
- **错误处理**：拒绝访问→计入 `inaccessible_bytes` 并继续，绝不中断整体扫描；可选“以管理员身份重启”。

### 3.2 应用归因引擎（attribution）— 核心难点

按优先级合并多个“提供者 (Provider)”：

```
Provider::Registry  → HKLM/HKCU Uninstall 项 (winreg)
                      InstallLocation 精确指向 → Confidence::High
                      EstimatedSize 仅作兜底展示（通常不准，标注）
Provider::Appx      → Get-AppxPackage / AppxManifest.xml 枚举
                      关联 C:\Program Files\WindowsApps 与
                      %LOCALAPPDATA%\Packages\<PFN>
Provider::Portable  → Program Files 顶层目录中无注册表匹配的
                      目录 → 以目录名建“便携应用” → Confidence::Medium
Provider::Heuristic → AppData\Local / Roaming / ProgramData 顶层目录
                      与已知应用名做相似度匹配 (normalized case,
                      去掉空格/版本号/公司后缀) → 命中关联为
                      Data/Cache 路径 → Confidence::Low~Medium
```

- 冲突解决：一个目录被多个应用声明时，按 Provider 优先级（Registry > Appx > Portable）归属，UI 中可显示“ contested ”标记。
- 未识别路径聚合到伪应用“其他 (Unattributed)”，用户可手动创建归属规则（持久化到 SQLite 的 `manual_rules` 表）。
- 设计为 trait，便于后续加 Provider（如 Steam/Epic 库检测、Winget 清单）。

```rust
trait Provider {
    fn discover(&self) -> Vec<DiscoveredApp>;   // 声明“我是谁，我拥有哪些路径”
    fn priority(&self) -> Priority;
}
```

### 3.3 存储层（store）

- SQLite（bundled），位于 `%LOCALAPPDATA%\Disknana\disknana.db`。
- 表：`scan_runs`、`app_sizes(run_id, app_id, size, file_count)`、`manual_rules`、`settings`。
- 迁移：启动时执行 `PRAGMA user_version` + 增量迁移脚本。
- 容量控制：只保留最近 N（默认 30）次扫描用于趋势。

### 3.4 GUI（egui）

- 单窗口多视图（侧边栏切换）：总览 / 应用 / 目录 / 大文件 / 趋势 / 设置。
- 状态：`Arc<AppState>` + `mpsc` 接收扫描事件，`egui::Context::request_repaint` 驱动增量刷新。
- 可视化：
  - 树图（treemap）：目录占比，自绘 `egui::Painter` 矩形布局（squarified treemap 算法，约 150 行）。
  - 旭日图（sunburst）与趋势折线图：`egui_plot` / `plotters`。
- 长列表：`egui::ScrollArea` + 简单虚拟化（只绘制可见行，10 万行无压力）。
- 图标：优先取注册表 `DisplayIcon`；exe 图标用 `windows-sys` 的 `ExtractIconExW` 提取缓存为 PNG。

### 3.5 CLI

```
disknana scan  [-d C:\] [--depth 3] [--exclude-glob .git]
disknana apps  [--top 50] [--format table|json|csv]
disknana report --run last --format csv --out report.csv
```

CLI 与 GUI 共用 `core`，CI 中对扫描/归因逻辑做单元测试（用临时目录构造假目录树）。

## 4. 数据流（一次完整分析）

1. `AppService::analyze(volume)`：
   a. 加载/更新 Attribution（缓存 TTL 1 天，注册表未变则复用）。
   b. 启动 Scanner 遍历归因涉及的路径集合（不必全盘扫两遍）。
   c. 汇总 `AppPath` 大小 → 聚合到 `App`。
   d. 对未覆盖的顶层目录补扫，归入“其他”。
2. 结果 → GUI 渲染 + 异步写入 SQLite（`scan_run`）。
3. 用户交互（展开目录、搜索、导出）只读内存模型，不触发重扫。

## 5. 性能预算与验证

| 指标 | 目标 | 手段 |
|---|---|---|
| 全卷扫描 1TB/200 万文件 | ≤ 60s SSD | 线程池 IO 并行、事件流式、无单点锁（分片聚合后合并） |
| 归因计算 | ≤ 1s | 注册表/Appx 结果缓存，相似度用预建 HashMap 索引 |
| GUI 首屏 | ≤ 300ms | 启动只加载上次扫描快照，后台增量刷新 |
| 内存峰值 | ≤ 300MB @ 200 万文件 | DirNode 用 arena 分配（`Vec<Node>` + 索引），避免深递归 Box 树 |

## 6. 安全与健壮性

- 纯本地：无任何网络代码（CI 加 `cargo audit` + 依赖白名单审查）。
- 崩溃恢复：扫描在事务中写库，崩溃不产生半成品 run。
- 符号链接环：深度限制（默认 32）+ 访问过的目录 ID 集合。
- 与杀毒/索引服务冲突：扫描线程设 `THREAD_PRIORITY_BELOW_NORMAL`，设置中提供“限速模式”。

## 7. 测试策略

- `core` 单元测试：构造临时目录树验证扫描汇总、去重、排除规则、归因优先级合并。
- 集成测试：对真实 `Program Files` 跑归因，断言已知应用（如系统内置）命中。
- GUI 手工清单：高 DPI、深色/浅色、长路径（>260 字符，启用 `\\?\` 前缀）、非管理员运行。
- 基准：`criterion` 基准化 treemap 布局与扫描汇总。
