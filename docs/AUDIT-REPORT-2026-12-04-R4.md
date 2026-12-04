# 增量审计：首次收进托盘提示（2026-12-04 R4）

> 历史快照：本报告记录 2026-12-04 当轮的发现，代码与文档已在同一轮修复；后续以 AGENTS / ROADMAP 为准。
> 审计范围：`crates/sh-app/src/tray_hint.rs`、关闭到托盘的调用点、exe 版本资源，以及本轮相关文档。
> 项目基线：审计时 109 个测试（app 26 / core 36 / engine 45 / 集成 2），clippy 0 警告，fmt 通过。

## 现状描述

- `tray_hint.rs` 在首次点窗口关闭按钮后，用 `Shell_NotifyIconW` 显示一次隐藏托盘图标气泡；气泡超时后由后台线程删除临时图标。
- `data/.tray-hint-shown` 作为一次性标记；标记存在时后续关闭不再提示。标记写失败只写告警，不阻断托盘和调度。
- `build.rs` 从 `Cargo.toml` 版本生成 `VERSIONINFO`，GUI exe 的“文件说明”为 `ReseedHound RS`，气泡标题不再显示 `reseedhound-gui.exe`。
- 新增 3 个 app 单测：标记状态切换、标记位置、气泡文本长度上限。
- 真机验证：首次关闭出现气泡并写标记；再次启动后关闭不再出现，标记修改时间不变。

## 问题清单

| # | 位置 | 问题 | 严重度 | 影响范围 | affected_files |
|---|------|------|--------|----------|----------------|
| 1 | `README.md`、`AGENTS.md`、`docs/ROADMAP-2026-12-04.md` | 仍写 106 个测试，未记录首次托盘提示已落地，ROADMAP 仍把它列为下一项 | 中 | 下一次接手会按旧基线判断，文档与代码不一致 | `README.md`、`AGENTS.md`、`docs/ROADMAP-2026-12-04.md` |
| 2 | `docs/README.md` | GUI 视觉记录没有本轮气泡截图；`crates/sh-app` 目录清单也没有 `tray_hint` | 低 | 视觉证据入口缺失，模块清单不完整 | `docs/README.md`、`AGENTS.md` |
| 3 | `README.md` 构建段 | 只写“exe 图标”，没有说明 `build.rs` 会生成版本资源，也没有解释 `app.rc` 是占位模板 | 低 | 维护者直接改 `app.rc` 时可能不知道版本号来自 `Cargo.toml` | `README.md`、`crates/sh-app/build.rs` 注释 |
| 4 | 全仓库 | 只有测试个数，没有可信的行覆盖率数字；`cargo-llvm-cov 0.9.2` 已可用但尚未执行 | 中 | “覆盖率达标”无法量化，交付说明只能写测试数 | 无代码改动；验证产物为覆盖率摘要 |
| 5 | `deploy/BUILD-INFO.txt` | 仍对应 `3b3d24c` 和 106 个测试，本轮代码与版本资源尚未构建进 deploy | 中 | 部署 exe 与本轮源码不对应 | `deploy/reseedhound-gui.exe`、`deploy/reseedhound.exe`、`deploy/BUILD-INFO.txt`（均被 `.gitignore` 忽略） |
| 6 | `docs/GUI-首次收进托盘提示-二次不重复.png` | 截图里混入其他应用的通知，容易让读者误以为 ReseedHound 仍在提示 | 低 | 视觉证据反而产生歧义 | `docs/GUI-首次收进托盘提示-二次不重复.png` |

## 改进建议

### A1. 同步文档基线与功能状态

- 做法：测试数从 106 改为 109（app 26 / core 36 / engine 45 / 集成 2）；README 的 GUI 常驻行为补“首次关闭提示一次”；AGENTS 当前状态补 `tray_hint` 和本轮提交；ROADMAP 把 P1 标记为已落地，下一项改为日志面板操作。
- 文件：`README.md`、`AGENTS.md`、`docs/ROADMAP-2026-12-04.md`。
- 验证：全仓库搜索 `106 个测试` / `106 测试` 无残留；ROADMAP 的 P1 不再列为待做。

### A2. 补文档索引和视觉记录

- 做法：`docs/README.md` 的 GUI 视觉记录加入 `GUI-首次收进托盘提示.png`；AGENTS 的目录清单加入 `tray_hint`。
- 文件：`docs/README.md`、`AGENTS.md`。
- 验证：索引链接能打开对应 PNG；目录清单与 `crates/sh-app/src` 实际文件一致。

### A3. 说明版本资源生成方式

- 做法：README 构建段写清楚 `assets/app.rc` 是模板，`build.rs` 用 `CARGO_PKG_VERSION` 替换版本占位符后再交给 `windres` / `rc.exe`；改版本只改 `Cargo.toml`。
- 文件：`README.md`、`crates/sh-app/build.rs` 注释。
- 验证：`(Get-Item target\debug\reseedhound-gui.exe).VersionInfo` 的 FileDescription 为 `ReseedHound RS`，FileVersion 与 Cargo 版本一致。

### A4. 量化覆盖率

- 做法：执行 `cargo llvm-cov --workspace --summary-only`（GUI 构建需带 `GPUI_FXC_PATH`）；把总行覆盖率和各 crate 数字写进交付说明，不把测试个数当覆盖率。
- 文件：无代码改动；结果写入最终回复，必要时补 `docs/` 快照。
- 验证：命令退出码 0，摘要包含 `TOTAL` 行；若工具在 Windows GUI 目标上失败，标记 `pending` 并写清失败点，不自造百分比。

### A5. 重新构建并同步 deploy

- 做法：用 `GPUI_FXC_PATH` 做 release 构建；覆盖 `deploy` 两个 exe；按实际文件大小与 SHA256 更新 `BUILD-INFO.txt`，写明基于本轮提交、109 测试、覆盖率结果。
- 文件：`deploy/reseedhound-gui.exe`、`deploy/reseedhound.exe`、`deploy/BUILD-INFO.txt`。
- 验证：`deploy/BUILD-INFO.txt` 的提交号与 `git rev-parse --short HEAD` 一致；两个 exe 的 SHA256 与文件实际值一致；GUI 启动冒烟通过。

### A6. 删除歧义截图

- 做法：删除 `docs/GUI-首次收进托盘提示-二次不重复.png`，只保留首次提示的截图；二次不重复的结论用标记文件时间不变和最终回复说明。
- 文件：`docs/GUI-首次收进托盘提示-二次不重复.png`。
- 验证：`docs/README.md` 不引用该文件；`rg` 无引用。

## 上一轮与审计中已关闭项

| 来源 | 问题 | 状态 | 证据 |
|------|------|------|------|
| R3-1 | `run_history` 无限增长 | 已关闭 | 保留 200 条，`cache::tests::run_history_keeps_latest_200` 通过 |
| R3-2 | `CycleReport` 映射重复 | 已关闭 | `CycleReport::to_run_record()` 单一入口，`cycle_report_maps_to_run_record` 通过 |
| R3-3 | 启动读取静默吞错 | 已关闭 | `tracing::warn!` 记录读取失败 |
| R3-4 | 文档旧测试数 | 已关闭于上一轮，但本轮又新增 3 个测试，A1 继续同步到 109 | `rg` 检查 |
| R3-5 | 运行历史缺边界测试 | 已关闭 | 写入、重开、200 条裁剪均有单测 |
| 本轮审计前 | `marker_lives_under_data_directory` 硬编码 Windows 分隔符 | 已关闭 | 改为 `PathBuf::join` 比较 |
| 本轮审计前 | 气泡文案“右键图标可以退出”不准确 | 已关闭 | 改为“右键图标可打开菜单退出” |

## 七维度结论

1. **文档一致性**：有问题，见 #1、#2、#3；代码行为已真机验证，文档未同步。
2. **文档缺漏**：有问题，见 #2、#3；首次提示的标记文件位置和只提示一次的条件没有写入用户文档。
3. **架构优化点**：本维度未发现新增问题。`tray_hint` 与托盘、窗口模块分离；关闭流程仍由 `window_focus` 负责，提示不反向依赖 GUI 状态。
4. **代码写法**：本维度未发现新增问题。Windows API 失败路径会删除临时图标并允许下次重试；标记写入失败只告警。
5. **测试覆盖率**：有问题，见 #4；新增 3 个单测覆盖标记和文本上限，但没有全仓库行覆盖率数字。
6. **测试严谨性**：本维度未发现新增问题。标记状态用文件真实读写验证；气泡文本长度按 Win32 上限断言；首次显示/二次不重复已用真实 GUI 和标记时间验证。系统气泡本身无法在无桌面 CI 中自动断言，这是环境限制，不是漏测。
7. **工程规范**：有问题，见 #5；deploy 产物尚未跟随本轮代码，BUILD-INFO 仍是旧提交。版本资源由 `Cargo.toml` 单一来源生成，符合发布规范。

## 优先级与并行性

1. A1（中，先做；只改三份文档）
2. A2（低，可与 A1 并行；`docs/README.md` 与 AGENTS 有重叠，按文件串行）
3. A3（低，可与 A1 并行；只改 README 和 build.rs 注释）
4. A6（低，零判断清场；删除无引用截图）
5. A4（中，代码稳定后执行；不改代码）
6. A5（中，最后执行；依赖 A1-A4 和提交号）

A1/A3 都改 `README.md`，需串行或合并为一次编辑；A2 与 A1 都改 `AGENTS.md`，同样串行。A4 与 A5 依赖代码和文档定稿，放在最后。

## 闭环记录（2026-12-04 下午）

- A1–A3、A6：已在同一轮文档修改中关闭，README / AGENTS / ROADMAP / docs 索引已同步。
- A4：已取得可信数字。WSL 下执行 `cargo llvm-cov -p sh-core -p sh-engine --summary-only`，行覆盖率 70.97%，区域覆盖率 68.68%；`sh-app` 因 Linux 缺 GTK/GLib 未纳入，窗口和托盘行为由 26 个 Windows 单测与真机验证兜底。明细见 [COVERAGE-2026-12-04.md](COVERAGE-2026-12-04.md)。全 workspace 行覆盖率仍不能直接声称，报告里已写明范围。
- A5：release 已重新构建，deploy 覆盖和 BUILD-INFO 待本轮提交号确定后写入；不以旧 `3b3d24c` 的产物冒充新构建。
