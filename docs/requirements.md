# Disknana — Windows 磁盘占用分析工具 · 需求文档

> 版本：v0.1（草案） · 平台：Windows 10/11 (x64) · 语言：Rust

## 1. 项目背景与目标

Windows 自带的“存储设置”只能给出粗粒度分类（应用、临时文件等），用户无法回答“到底是哪个应用/目录在吃我的磁盘”。Disknana 的目标：

- **核心问题**：哪些应用、哪些目录占用了磁盘空间，各占多少。
- **度量指标**：每个应用的总占用（含安装目录 + 数据目录）、文件数量、最近变化量。
- **辅助能力**：可视化占比（树图/旭日图）、大文件定位、占用增长趋势、清理建议。

非目标（明确排除）：

- 不做文件内容分析、不联网上传任何数据（纯本地）。
- 不做实时文件系统监控（v1 只做按需扫描 + 增量缓存）。
- 不自动删除文件（只提供“在资源管理器中打开/跳转到卸载面板”）。

## 2. 用户场景

| 角色 | 场景 |
|---|---|
| 普通用户 | C 盘红了，想知道哪个软件最大，找到后去卸载 |
| 进阶用户 | 找出 AppData 里偷偷膨胀的应用缓存并清理 |
| 运维/装机 | 多台机器上批量出磁盘占用报告（CLI 导出 JSON/CSV） |

## 3. 功能需求

### 3.1 磁盘总览（FR-1）

- FR-1.1 显示每个卷（C:\、D:\ …）的总容量、已用、可用、已用百分比。
- FR-1.2 支持刷新；卷列表由 `GetVolumeInformationW` / `GetLogicalDrives` 枚举。

### 3.2 应用占用归因（核心，FR-2）

- FR-2.1 通过以下数据源建立“应用 → 路径”映射：
  1. 注册表卸载项（`HKLM/HKCU\...\Uninstall\*` 的 `InstallLocation`、`DisplayName`、`EstimatedSize`）。
  2. MSIX/商店应用：枚举 `AppxManifest.xml`，关联 `PackageFamilyName` 与其安装/数据目录。
  3. 便携软件（无注册表项）：`Program Files` / `Program Files (x86)` / 用户自选目录下的**顶层目录**视为候选应用，目录名即应用名。
  4. 数据目录归因：对 `AppData\Local\`、`AppData\Roaming\`、`ProgramData` 下的顶层目录，用名称相似度（模糊匹配）关联到已知应用；无法关联的归入“其他/未识别”。
- FR-2.2 扫描每个应用关联路径的实际磁盘占用（逻辑大小 vs 实际占用 on-disk size 均提供）。
- FR-2.3 应用列表按占用排序，可搜索、可展开查看子目录明细。
- FR-2.4 每个应用显示：名称、图标（从 exe 提取或注册表 `DisplayIcon`）、占用、文件数、来源（注册表/商店/便携/数据目录）、安装位置。
- FR-2.5 单个应用的右键操作：打开所在文件夹、复制路径、跳转到“设置→应用→卸载”。

### 3.3 目录与大文件分析（FR-3）

- FR-3.1 目录树视图：任意目录逐级展开，显示每个子目录大小。
- FR-3.2 大文件排行：全盘或指定目录下 Top N 大文件列表。
- FR-3.3 文件类型统计：按扩展名聚合占用（.zip、.tmp、.log …）。

### 3.4 趋势与报告（FR-4）

- FR-4.1 每次扫描结果落本地数据库（SQLite），可查看“近 30 天应用占用变化”。
- FR-4.2 导出报告：JSON / CSV（GUI 另支持导出 PNG 图表）。
- FR-4.3 提供 CLI 子命令：`scan`、`report --format csv`，便于脚本化。

### 3.5 清理辅助（FR-5）

- FR-5.1 标记“可安全清理”类别：回收站、临时目录（%TEMP%、Windows\Temp）、Windows 更新缓存、日志文件（只统计和定位，不自动删）。
- FR-5.2 清理动作一律二次确认，且只调用系统能力（如 `EmptyRecycleBin`、打开存储感知设置）。

## 4. 非功能需求

- NFR-1 **性能**：1TB 已用磁盘、约 200 万文件的卷，全量扫描 ≤ 60s（SSD）；目录树并发扫描（IOCP/线程池），结果流式返回，UI 边扫边显示。
- NFR-2 **权限**：无需管理员即可运行；无法读取的目录（System Volume Information 等）计入“不可访问”并跳过，不报错中断。提供“以管理员身份重启”按钮以获得完整数据。
- NFR-3 **准确性**：显示两套口径——“逻辑大小（文件长度之和）”与“实际占用（簇/压缩后大小）”，用户可切换。
- NFR-4 **隐私**：所有数据仅存本机 `AppData\Local\Disknana`；不上传、不含文件内容。
- NFR-5 **资源占用**：空闲时内存 ≤ 100MB；扫描时 CPU 占用可限速（设置中可调）。
- NFR-6 **兼容性**：Windows 10 1809+ / Windows 11；同时提供 GUI（默认）与 CLI。
- NFR-7 **归因置信度**：自动归因结果标注置信度（高：注册表精确匹配；中：名称模糊匹配；低：未识别归入“其他”），UI 上可手动合并/拆分归属规则。

## 5. 技术栈选型

| 层 | 选型 | 理由 |
|---|---|---|
| 核心 | Rust（edition 2021，MSVC） | 性能、单文件分发 |
| GUI 方案 | **egui/eframe**（首选） | 纯 Rust、编译简单、树图/图表生态可用（egui_tiles、自绘 treemap） |
| GUI 备选 | Tauri 2 + Svelte/React | 若需要更精致 Web UI，代价是体积大、需 Node 工具链 |
| Windows API | `windows-sys` | 枚举卷、读取注册表、提权重启、回收站 |
| 注册表 | `winreg` crate | Uninstall 项解析 |
| 扫描 | 自研 walker（多线程 + `ReadDirectoryChangesW` 可选增量） | 控制 skip 规则与大小口径 |
| 存储 | `rusqlite`(bundled) | 扫描历史、归因规则缓存 |
| 并发 | `tokio`（线程池模式）/ `rayon` | 目录并行扫描 |
| 序列化 | `serde` + `serde_json` / `csv` | 报告导出 |
| 打包 | `cargo dist` / MSI（WiX） | 安装与更新 |

> 建议 v1 采用 **egui**：分析工具类桌面软件，egui 的开发效率和渲染性能足够，避免 Tauri 的双端维护成本。

## 6. 数据模型（要点）

```
Volume        { letter, total_bytes, used_bytes }
App           { id, name, icon, source: Registry|Appx|Portable|Heuristic, confidence }
AppPath       { app_id, path, kind: Install|Data|Cache, size_bytes, file_count }
ScanRun       { id, started_at, volume, duration_ms, totals }
FileTypeStat  { ext, size_bytes, count }
```

## 7. 里程碑

1. **M1（2 周）**：扫描引擎 + CLI（`scan`/`report`），能输出目录大小与 Top 大文件。
2. **M2（2 周）**：应用归因引擎（注册表 + Appx + 便携目录），应用级报表。
3. **M3（2 周）**：egui GUI：卷总览 + 应用排行 + 目录树 + 树图。
4. **M4（1 周）**：趋势、导出、清理辅助、打包 MSI。

## 8. 风险与对策

- **归因不准确**（同一厂商多产品、绿色软件无注册表）→ 置信度标注 + 用户手动规则 + 默认归入“其他”而非强行归属。
- **硬链接/重解析点重复计数** → 按文件 ID（`GetFileInformationByHandle` 的 FileIndex）去重；跳过 junction 的默认规则（可配置）。
- **OneDrive“按需文件”** → 只统计本地实际占用的字节（`GetCompressedFileSizeW`）。
- **杀毒软件干扰扫描速度** → 提供目录排除项（node_modules、.git 等默认排除，可编辑）。
