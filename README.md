# disknana

<p align="center">
  <img src="assets/logo_256.png" width="128" alt="disknana logo">
</p>

Windows 磁盘占用分析工具：树图可视化 + 应用归因 + 重复文件查找，单个 5MB 绿色 exe，纯 Rust 实现。

## 特性

- **树图（Treemap）可视化**：squarified 布局，按一级目录/文件类型着色，滚轮缩放、双击下钻、面包屑返回
- **应用占用归因**：注册表卸载项 + 便携应用目录 + 商店应用 + AppData 归并，显示各应用实际占用与图标
- **重复文件查找**：两阶段哈希（头尾抽样预筛 → 全量确认），系统目录风险分级，删除到回收站可恢复
- **MFT 直读**（管理员模式）：整盘扫描秒级完成，区分逻辑大小 / 实际占用（稀疏、压缩文件）
- **大文件榜 / 文件类型分布 / 清理建议 / 占用趋势**
- **实时监听**：文件变动后手动一键刷新，不再自动重扫
- **CLI 模式**：`disknana scan C:` / `disknana report C: --format json`

## 下载

见 Release 页，或直接用 `dist/disknana.exe`——单文件、零依赖（仅系统 DLL）、无需安装。

- GitHub Releases：https://github.com/nickcloudyun-crypto/disknana/releases
- Gitea Releases（国内镜像）：https://gitea.onedooneget.cn/meta/disknana/releases

> 需要 MFT 直读模式时，右键 → 以管理员身份运行；普通模式也能用，只是扫描慢一些。

## 功能截图

**树图总览**：面积即占用，按一级目录着色；双击下钻、滚轮缩放、面包屑返回，悬浮查看详情。

![树图](docs/screenshots/treemap.png)

**大文件榜**：全盘文件按大小排序，逻辑大小 / 实际占用分列，路径一目了然。

![大文件](docs/screenshots/big-files.png)

**文件类型分布**：按扩展名聚合文件数与总大小，快速定位「什么类型的文件最占空间」。

![文件类型](docs/screenshots/file-types.png)

**应用占用归因**：注册表卸载项 + 便携应用目录 + 商店应用 + AppData 归并，标注来源与置信度，支持定位目录、卸载已安装应用。

![应用](docs/screenshots/apps.png)

**重复文件查找**：先按大小分组，同组计算 blake3 哈希；按系统目录风险分级，删除进回收站可恢复。

![重复文件](docs/screenshots/dupes.png)

**清理建议**：临时文件、回收站等安全清理项，仅提供建议与快捷入口，不会自动删除任何文件。

![清理](docs/screenshots/clean.png)

**占用趋势**：每次扫描记录快照，曲线 + 目录级增量对比，看磁盘空间去了哪。

![趋势](docs/screenshots/trend.png)

## 自行构建

```sh
cargo build --release
# 产出：target/release/disknana.exe（单文件）
```

构建脚本会尝试把 `assets/logo.ico` 嵌入 exe 图标：

- MSVC 工具链：需要 Windows SDK 的 `rc.exe`；
- GNU 工具链：需要 `windres`（MSYS2 的 `mingw-w64-x86_64-binutils` 提供）和 `gcc` 在 PATH 中。我们的 `.rc` 不含预处理指令，`tools/windres/gcc-shim.rs` 是一个可用的最小 `gcc` 替身（`rustc -O gcc-shim.rs -o gcc.exe`）。
- 找不到资源编译器时只会跳过图标，不影响构建成功。

CLI 用法：

```sh
disknana scan C:            # 扫描并打印一级目录占用
disknana report C:          # CSV 报告
disknana report C: --format json --top 50
```

## 技术栈

- [egui](https://github.com/emilk/egui) + [egui_software_backend](https://github.com/DGriffin91/egui_software_backend)：纯 CPU 软件渲染，不加载显卡驱动，内存占用低
- [rayon](https://github.com/rayon-rs/rayon)：并行扫描（专用线程池，给 UI 留核）
- [blake3](https://github.com/BLAKE3-team/BLAKE3)：重复文件哈希
- MFT 直读 / 回收站删除 / 图标提取等走 `windows-sys`

设计文档见 [docs/requirements.md](docs/requirements.md) 与 [docs/architecture.md](docs/architecture.md)。

## License

双协议授权：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)，任选其一。
