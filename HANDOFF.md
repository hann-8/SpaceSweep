# SpaceSweep 续接

更新于 2026-12-15。**日常扫描默认逐盘深查。** 在整卷遍历中识别通用缓存布局，并用 912 条公开 Winapp2 路径补充发现。已发现的 8 类缓存按格式、运行状态与逐文件句柄复核后即可直接进入预览与清理，执行时优先采用 POSIX 删除语义、非递归清理缓存根内的空子目录（保留根目录），并在删后核对结果。缓存和路径线索可在扫描所在对话勾选，预览后只问一次「同意清理吗？」。开发优先级见 [AGENTS.md](AGENTS.md)。

Windows x64 试用包 `0.1.0` 已在本机生成。`.\scripts\dist.ps1` 重建 `dist/SpaceSweep-0.1.0-windows-x64.zip` 及 SHA-256 文件。ZIP 带可执行文件、项目 skill、报告脚本和依赖声明，可从可写目录解压使用。 [快速上手](README.md)

## 已验证基线

- **可清理缓存按格式核验阶段（2026-12-15）**：`rules/windows.toml` 新增 8 条 `anchor = "discovered"` 的 `cache_files` 规则（Chromium 磁盘/代码/组件更新缓存、Firefox `cache2`、npm `_cacache`、pip 缓存、`CrashDumps`、`thumbcache_*.db`），取代单一版本锁定的 `ChromeHttpCache`。三盘默认深查复跑用时 **9.99 秒**（已知来源 0.47 秒，附加候选 0.60 秒），发现黄色项目 436 组、13.69 GiB；全量只读预览可清体积从改动前的 **0 B（0%）** 提升至 **53,344 个文件、10.33 GiB 逻辑 / 10.40 GiB 分配（占黄色 75.4%）**，准确拦截 32 处 `app_running` 根目录和 1 处 `in_use_by_explorer` 缩略图根目录，预览阶段 `not_included` 仅 21 项 `access_denied`。尚未运行 `Apply`（等用户确认预览）。 [实测明细](docs/benchmark.md#可清理缓存按格式核验复测)
- **测试覆盖**：**20 项 Rust 发行版测试通过**（`cargo test --release`），包含规则配置校验、Chromium 缓存与邻近用户资料隔离、`lockfile` 阻塞、`Code Cache` 空子目录收尾、计划后新增文件保留、根目录被替换为联接点跳过、预览阶段排除占用文件与硬链接，以及审核选择和自定义布局样本。
- 试用包从带空格和中文的独立解压目录验证。Codex 发现项目 skill，Windows PowerShell 5.1 扫描本机 C、D、E 并生成 HTML、回传审核选择。缩短预览文件名后，在原路径长度回归场景复跑扫描、审核回传及预览 HTML。PowerShell 7 的 C 盘限时扫描和 HTML 也通过。
- 空计划执行验证了独立 `elapsed_ms` 和本机收据。扫描和预览提供 HTML，执行在对话汇报。 [使用说明](docs/usage.md#阅读结果)
- Rust 输出 `review_level`，skill 生成三色 HTML，网页审核支持整组勾选、取消子项、黄绿混选及提交回传，并在发现明细与预览区标注受阻原因和空子目录清理说明。 [网页勾选](docs/usage.md#在报告里勾选)
- BleachBit 6.0.6 同机对照和跨应用覆盖记录见 [对照范围与明细](docs/benchmark.md)。

## 下一轮

1. **实机执行验收（待用户确认预览）**：如用户确认当前全量或选定范围预览，运行 `Apply` 并记录各卷净增空间、`removed_directories`、`verified_absent_files` 与 `remaining_in_roots`。
2. **agent 起草本地规则**：面向绿色线索（Winapp2 路径、来源未核实的缓存），由 agent 调查归属与用途并写入 `local-rules/` TOML 草案附证据，Rust 校验可信位置、格式特征及用户资料边界。**待用户决定：本地规则能否直接让项目变为可删。**
3. **范围扩展**：Temp 递归旧文件（黄色）；WER `ReportArchive`/`ReportQueue`、INetCache、D3DSCache、GPUCache、Electron `CachedData`、cargo/gradle/nuget/go-build/pnpm/yarn/conda 缓存；应用自带清理命令白名单（如 `npm cache clean --force`、`pip cache purge`）；对照已安装软件列表找卸载残留；久未修改项目中的 `node_modules`、`target`。
4. **提速**：先出快查结果、深查后台继续；按物理盘并行遍历；用一次取回属性的目录枚举接口（不默认使用需管理员权限的 MFT/USN）。 [使用场景](docs/design.md#按真实场景交付)

## 本机复跑入口

```powershell
.\scripts\build.ps1
.\scripts\spacesweep.ps1 Scan -Arguments @('--progress')
```

由 [skill 入口](.agents/skills/spacesweep/SKILL.md) 调用，路径、格式核验与执行实现在 [rules.rs](src/rules.rs)、[scan.rs](src/scan.rs)、[cleanup.rs](src/cleanup.rs)、[checked_file.rs](src/checked_file.rs) 和 [discovery.rs](src/discovery.rs)。上轮对照原始记录留在本机 `.spacesweep-state/peer-bleachbit-606/`。便携版保存在本机 `.spacesweep-dev/bleachbit-6.0.6/verified-release/`。用户要求每完成一步都提交并推送。
