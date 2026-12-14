# 阶段计划：已发现的缓存变为可清理，并清得彻底

2026-12-15 规划，供下一位执行者直接实施。开始前先读 [AGENTS.md](../AGENTS.md)、[HANDOFF.md](../HANDOFF.md)、[清理边界](boundaries.md)。完成每一步都提交并推送。

## 为什么做

深查三盘约 12 秒，已发现约 8.5 GiB 黄色应用缓存。但 `rules.rs` 的 `Action::can_delete` 只有 `OldTemp`（Temp 顶层旧 `.tmp`，实测 0.94 MiB）和 `ChromeHttpCache`（仅 Chrome 157）。缩略图 1.2 GiB、崩溃转储 359 MiB、npm/pip 1.09 GiB、Edge 和所有 Chromium/Electron 应用缓存、Code Cache、Firefox cache2 都只能看。空目录只计数（`scan.rs` 的 `Totals::empty_directories`），从不处理。

**验收主指标：** 同一台电脑复跑 `Scan`，「预览可清体积 / 黄色发现体积」从约 0% 提升到大部分；执行后各卷可用空间净增接近预览体积；缓存根目录内不残留空子目录。

## 当前代码要点（实施前须理解）

- `scan::Candidate { rule_id, location, stamp }` 进入扫描快照；`cleanup::eligible` 要求候选是已批准根目录的**直接子项**（`components().count() == 1`），根目录来自 `Rule::locations` 的固定锚点。
- 发现项 `discovery::Finding.preview: Option<PreviewSource>` 绑定规则后，审核页才允许把该组送进预览（`scripts/report.ps1` 第 198 行，`preview.files > 0`）。`cleanup::save_scan` 把带 `preview` 的发现存成 `ReviewTarget { rule_id, root }`，`ReviewTarget::contains` 同样只认直接子项。
- 布局识别在 `discovery::cache_layout`（Chromium `Cache`/`Cache_Data`、`Code Cache`、`cache2`、`_cacache`）。固定位置的发现在 `scan::discover_known`（CrashDumps、thumbcache、npm、pip、Edge `component_crx_cache`、Chrome/Edge Code Cache）。应用目录布局在 `scan/applications.rs::find_layouts`，深查遍历中的布局在 `scan::walk` 的 `known_caches`。
- 删除在 `checked_file.rs`：固定父目录句柄、校验最终路径、拒绝重解析点/多硬链接/保护属性，用 `FILE_DISPOSITION_INFO` 提交。`cleanup::perform` 返回 `deleted / submitted / skipped / failed`。

## 设计

### 1. 规则：按缓存格式定义的通用动作

在 `rules/windows.toml` 新增 `anchor = "discovered"` 的规则，根目录不来自固定路径，而来自本轮发现并在计划和执行时**按格式重新核验**。`Rule` 增加 `layout: Option<Layout>` 字段，`Action` 增加 `CacheFiles`。`rules::load` 校验：`discovered` 必须有 `layout` 且动作为 `CacheFiles`，反之亦然。

| 规则 id | `Kind` | `Layout` | 根目录核验 | 可删文件 | 运行中阻止 |
| --- | --- | --- | --- | --- | --- |
| `cache.chromium_disk` | BrowserCache | `chromium_disk_cache` | 复用 `cache_layout`，名为 `Cache_Data`（父为 `Cache`）或 `Cache`，有 `index` 且有 `data_0` 或 `index-dir` | 根下递归所有普通文件 | 祖先 1–4 级存在 `lockfile`；或 `index`、`data_0..3` 以 DELETE 打开出现共享冲突 |
| `cache.chromium_code` | BrowserCodeCache | `chromium_code_cache` | 名为 `Code Cache`，`js` 或 `wasm` 下有 Chromium 索引 | 递归所有普通文件 | 祖先 1–3 级存在 `lockfile` |
| `cache.chromium_components` | BrowserComponentCache | `crx_cache` | 名为 `component_crx_cache`，父目录有 `Local State` 文件 | 顶层 64 位十六进制文件名及 `metadata.json` | 父目录存在 `lockfile` |
| `cache.firefox` | FirefoxCache | `firefox_cache2` | 复用 `cache_layout` | 递归所有普通文件 | `windows::process_running("firefox.exe")` 为真或不可得 |
| `cache.npm` | NpmCache | `npm_cacache` | 复用 `cache_layout` | 递归所有普通文件 | 无（共享冲突的文件自然跳过） |
| `cache.pip` | PipCache | `pip_cache` | 名为 `http-v2`/`http`/`wheels`，父为 `Cache`，祖父为 `pip` | 递归所有普通文件 | 无 |
| `windows.crash_dumps` | CrashDumps | `crash_dumps` | 等于当前用户 `LocalAppData\CrashDumps` | 顶层 `.dmp` | 无 |
| `windows.thumbnails` | Thumbnails | `thumbcache` | 等于当前用户 `LocalAppData\Microsoft\Windows\Explorer` | 顶层 `thumbcache_*.db`（不含 iconcache） | `thumbcache_idx.db` 以 DELETE 打开出现共享冲突（资源管理器占用），原因记 `in_use_by_explorer` |

- 所有规则仍要求 NTFS（沿用 `block_reason`）。`lockfile` 是 Chromium ProcessSingleton 在运行期间持有、退出即删的文件，覆盖 Chrome、Edge 和多数 Electron 应用。
- 「是否被占用」统一用一个辅助函数：以 `DELETE | FILE_READ_ATTRIBUTES`、共享 `FILE_SHARE_READ` 打开后立即关闭，错误码 32/33 视为占用。**不设置删除标记。**
- 把现有 `chrome.http_cache`、`edge.http_cache` 改为 `action = "usage"`（仍用于定位 Code Cache 和报告），删除 `Action::ChromeHttpCache`、`chrome_blockfile_name` 及其测试，由 `cache.chromium_disk` 覆盖。`OldTemp` 规则保持原样。
- 删除资格从「Chrome 157 版本核验」变为「缓存格式核验 + 运行状态 + 逐文件句柄复核」。在 [规则与应用覆盖](application-rules.md) 写明这一依据（Chromium 磁盘缓存、Firefox cache2、cacache 格式多年稳定，目录内只放缓存数据），同时更新 [清理边界](boundaries.md) 的「旧临时文件、可重建缓存」一行。

### 2. 候选携带根目录，支持递归

- `Candidate` 增加 `root: Location`。固定锚点规则填规则根目录；`discovered` 规则填发现的缓存根目录。
- `cleanup::ReadyRule` 改为按 `(rule_id, root)` 惰性核验并缓存结果：固定锚点规则要求 `root` 属于 `Rule::locations`；`discovered` 规则做上表的根目录核验和运行检查。
- `eligible` 改为：根目录核验通过 + 候选在根目录下（递归规则任意深度，非递归规则仅直接子项）+ `Layout`/规则文件匹配。
- `ReviewTarget::contains` 同步改为按规则是否递归判断深度。

### 3. 扫描时生成候选

在 `scan::run` 末尾、`review::annotate` 之前新增一步 `attach_cleanup(discovery, volumes, control, now, &mut result.candidates)`：

1. 遍历 `discovery.findings`，按 `Kind` 找到对应 `discovered` 规则。
2. `windows::locate(&finding.path)` 得到根目录，执行根目录核验和 `block_reason`。
3. 被阻止时只写 `finding.preview = Some(PreviewSource { rule_id, files: 0, blocked_by })`。
4. 通过时用 `scan::walk` 按规则的递归性遍历根目录，匹配的文件推入 `candidates`（带 `root`），并写入 `preview.files`。

这样不改动三处发现逻辑，缓存目录刚被扫描过，复走开销小。`main.rs` 已在候选非空时保存快照。在 `docs/benchmark.md` 记录这一步的耗时。

### 4. 预览只收现在能删的文件

`cleanup::prepare_item` 改为 `CheckedFile::open(location, true)`（只拿句柄、不提交删除），占用文件在预览阶段就记为 `in_use` 并排除，预览体积即为可执行体积。`Preview` 增加 `blocked_roots: BTreeMap<String, u64>`（按原因统计被阻止的根目录）和 `prune_empty_directories: true`，供 agent 在确认前说明「应用正在运行，请退出后重扫」，以及「缓存目录内清空后的空子目录会一并删除」。

### 5. 删除更彻底

- **POSIX 删除语义**：`CheckedFile::request_deletion` 先用 `FileDispositionInfoEx`（`FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS`）提交，系统不支持时回退到现有 `FileDispositionInfo`。这样能减少 `submitted`（等待释放）的条目。
- **空子目录收尾**：`run_plan` 处理完文件后，对每个本计划涉及且重新核验通过的根目录，自底向上遍历子目录（跳过重解析点），逐个用句柄删除：
  1. 固定父目录；
  2. 用 `DELETE | FILE_READ_ATTRIBUTES` 和 `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` 打开；
  3. 校验目录属性与最终路径；
  4. 设置删除标记。

  非空目录会被文件系统拒绝（`ERROR_DIR_NOT_EMPTY`），正好用作安全兜底。**根目录本身保留。** 新增 `CheckedDirectory` 或在 `checked_file.rs` 加 `remove_empty_directory(location)`。
- **删后核对**：`ApplyReport` 增加：
  - `removed_directories`；
  - `verified_absent_files`：结束后重新确认计划条目路径已不存在，包括原先 `submitted` 的；
  - `remaining_in_roots`：每个根目录剩余的文件数和字节数，以及剩余原因汇总，例如运行中重建、新写入。

  收据逐行记录目录删除结果。

### 6. 审核与报告

- `review::describe` 已覆盖这些 `Kind`。确认 `Thumbnails`、`CrashDumps` 的 impact 文案适合在预览里显示。
- `scripts/report.ps1` 在 `preview.blocked_by` 时显示原因标签。为 `app_running`、`in_use_by_explorer`、`firefox_running` 在 `Get-ReasonLabel` 中补充中文标签。
- `.agents/skills/spacesweep/SKILL.md`「预览、确认和清理」一节补充：
  - 预览按根目录说明运行中被阻止的应用，请用户退出后重新扫描；
  - 执行后汇报 `removed_directories`、`verified_absent_files`、`remaining_in_roots`。

## 测试（加在对应模块的 `#[cfg(test)]`）

1. `rules::load` 拒绝缺少 `layout` 的 `discovered` 规则，以及带 `layout` 的固定锚点规则。
2. 临时目录造 Chromium `Cache/Cache_Data`，内含 `index`、`data_0..3`、`f_000001`，旁边放 `Cookies`、`Preferences`：
   - 扫描（`--path`、`--discover`）得到带 `preview.files` 的发现；
   - 预览只含缓存文件；
   - 执行后 `Cookies`、`Preferences` 保留，`Cache_Data` 根目录保留且为空。
3. 同上，在祖先目录放 `lockfile`：发现的 `blocked_by == "app_running"`，预览为空。
4. `Code Cache/js/index-dir/the-real-index` 执行后：`index-dir`、`js` 被删除，`Code Cache` 保留，`removed_directories == 2`。
5. 计划后在缓存子目录新增文件：该目录保留，新文件不被删除（不在计划内）。
6. 计划后把缓存根目录替换为联接（参照现有 `directory_replaced_by_a_junction_is_skipped`）：全部跳过，联接目标内容不变。
7. 占用文件在预览阶段排除并记为 `in_use`；硬链接文件仍为 `protected_path_or_file`。
8. 保留并调整现有测试：`review_selection_*`、`previews_preserve_*`、`directory_replaced_by_a_junction_is_skipped`，以及 `review_server` 的选择测试。

## 实机验收

```powershell
.\scripts\build.ps1
cargo test --release
.\scripts\spacesweep.ps1 Scan -Arguments @('--progress')
# 用返回的 scan_id 生成全量预览，记录可清体积和 blocked_roots
.\scripts\spacesweep.ps1 Plan -SessionDir $session -Arguments @('--scan',$scanId)
```

在 [benchmark.md](benchmark.md) 新增一节，记录：

- 改动前后的黄色发现体积、预览可清体积、各规则条目数，被阻止的根目录及原因；
- 扫描总用时、附加候选步骤用时。

**未经用户在对话中确认预览，不执行 `Apply`。** 若用户同意执行，记录各卷净增空间、`removed_directories`、`remaining_in_roots`。

## 完成后

- 更新 [HANDOFF.md](../HANDOFF.md)：基线数字、通过的测试数、下一轮事项。
- 更新 [application-rules.md](application-rules.md) 的「当前可执行规则」段落和 [usage.md](usage.md) 的执行结果字段。
- 删除本文件，或把其中的长期设计并入 [design.md](design.md)。

## 之后的阶段（本轮不做）

1. **agent 起草本地规则**：用于绿色线索（Winapp2 路径、来源未核实的缓存）。agent 调查归属和用途，写入 `local-rules/` 的 TOML 草案并附证据。Rust 校验可信位置、格式特征以及是否碰到用户资料特征，用户确认后才进入预览。需要先请用户决定：本地规则能否直接让项目变为可删。
2. **范围扩展**：
   - Temp 递归旧文件（黄色）；
   - WER `ReportArchive`/`ReportQueue`、INetCache、D3DSCache、GPUCache、Electron 应用的 `CachedData`、cargo/gradle/nuget/go-build/pnpm/yarn/conda 缓存；
   - 应用自带的清理命令白名单（如 `npm cache clean --force`、`pip cache purge`）；
   - 对照已安装软件列表找卸载残留；
   - 久未修改的项目中的 `node_modules`、`target`。
3. **提速**：先出快查结果，深查在后台继续；按物理盘并行遍历；用一次取回属性的目录枚举接口。MFT/USN 需要管理员权限，不作为默认方案。
