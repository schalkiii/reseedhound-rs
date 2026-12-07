# ReseedHound RS 审计报告（2026-12-07，R1）

## 现状描述

- 本轮是测试分支增量：只改 `sh-app` 的测试与测试构建配置，不改 GUI 运行行为。
- 改动规模：15 个已跟踪文件，约 925 行新增；另有 `scripts/parse_coverage.py` 新增。
- `sh-app` 测试从 44 个增加到 74 个；全 workspace 预计 206 个测试（app 74 / core 44 / engine 77 / 集成 11）。
- 覆盖率（WSL，`cargo llvm-cov --workspace --text` + 生产口径解析）：`sh-core` 93.81%，`sh-engine` 75.15%，`sh-core + sh-engine` 80.34%，`sh-app` 62.60%，`sh-cli` 0%，全 workspace 70.47%。
- 旧覆盖率文档的 `sh-app` 4.76% 是解析器在 `config_store.rs` 第 107 行测试辅助函数处提前截断造成的；真实基线 16.08%。该文档已重写并新增可复现解析脚本。
- GPUI 视图测试使用 `gpui` 的 `test-support` 开发依赖，在无头测试窗口执行 `render`；该依赖不进入运行时。

## 七维排查

1. **文档一致性**：已关闭一项高影响问题。旧 `docs/COVERAGE-2026-12-07.md` 的 `sh-app` 4.76%、`config_store` 86.79% 与真实代码不符；本轮重写覆盖率口径、总数、分文件数字，并同步 `AGENTS.md`、`README.md`、`docs/ROADMAP-2026-12-04.md` 的测试数与覆盖率。复查未发现其他当前文档仍把 176 / 4.76% 当作现状。
2. **文档缺漏**：覆盖率复现方式已从“临时脚本”改为仓库内 `scripts/parse_coverage.py`，并在文档写明命令。未发现关键模块缺少必要说明。
3. **架构优化点**：测试只增加 `gpui` 的开发依赖，不改变生产模块边界。`sh-app` 仍是单 bin crate，测试模块直接放在各源文件末尾；这对当前规模可接受，不构成本轮阻断。
4. **代码写法**：新增测试命名描述行为，断言以精确值为主；临时目录使用进程号 + 纳秒避免碰撞。存在一处低优先级重复：`config_store`、`settings`、`dashboard`、`setup_wizard` 的测试各自实现临时目录/配置文件构造，约 60 行重复。
5. **测试覆盖率**：量化缺口如下。`main.rs` 22 / 459 = 4.79%；`tray.rs` 18 / 99 = 18.18%；`text_input.rs` 175 / 450 = 38.89%；`single_instance.rs` 0 / 3；`window_focus.rs` 0 / 13。`main.rs` 和 `window_focus.rs` 主要是进程入口与 Win32 调用，`tray.rs` 的托盘消息泵也依赖真实桌面；这些缺口以真机验收为主，不应为数字硬造单测。
6. **测试严谨性**：`settings`、`setup_wizard`、`dashboard` 的 GPUI 测试目前主要断言“渲染不 panic + 关键状态/落盘结果正确”，没有布局断言；`settings` 渲染测试可以补一个 `debug_bounds("settings-save")` 存在性检查，避免纯 smoke。其余纯逻辑测试有明确输入/输出比对。
7. **工程规范**：`cargo fmt --check` 通过；Windows 全量测试与 clippy 已启动复核；`Cargo.lock` 因 `gpui` 测试特性更新。覆盖率仍只在本机 WSL 跑，CI 没有覆盖率 job，这是既有工程选择，本轮不改 CI。

## 问题清单

| 编号 | 位置 | 问题描述 | 严重程度 | 影响范围 |
|---|---|---|---|---|
| D1 | `docs/COVERAGE-2026-12-07.md`、`AGENTS.md`、`README.md`、`docs/ROADMAP-2026-12-04.md` | 旧覆盖率解析在测试辅助函数处截断，`sh-app` 真实覆盖率被低估为 4.76% | 高（已关闭） | 覆盖率判断、测试投入决策 |
| T1 | `crates/sh-app/src/settings.rs` 的 `settings_page_renders_downloader_sites_scheduler_and_notify_tabs` | 渲染测试只验证不 panic，没有检查关键控件是否真的进入布局 | 低 | 设置页渲染回归的发现能力 |
| T2 | `config_store.rs`、`settings.rs`、`dashboard.rs`、`setup_wizard.rs` 测试模块 | 临时目录/最小配置构造重复，后续改测试基建要改四处 | 低 | 测试可维护性 |
| T3 | `main.rs`、`tray.rs`、`text_input.rs`、`single_instance.rs`、`window_focus.rs` | 覆盖率仍有量化缺口，入口与平台调用占比高 | 低（部分 out-of-scope） | 下一轮测试增量 |
| T4 | `.github/workflows/ci.yml` | CI 不跑覆盖率，覆盖率数字只能本机复现 | 低（pending） | 覆盖率持续可见性 |

## 改进建议

### T1（本轮修）

- 具体做法：在 `settings` 的渲染循环里，每次 `cx.draw(...)` 后断言 `cx.debug_bounds("settings-save").is_some()`；该按钮在四个 Tab 共用底栏。
- `affected_files`：`crates/sh-app/src/settings.rs`（仅测试模块）。
- 验证方式：`cargo test -p sh-app settings_page_renders_downloader_sites_scheduler_and_notify_tabs`，并跑 `cargo fmt --check`。

### T2（下一轮）

- 具体做法：新增 `crates/sh-app/src/test_support.rs`（`#[cfg(test)]`），提供 `temp_dir(tag)` 与最小 `config.yaml`/`sites.yaml` 构造函数，四个测试模块改为复用。
- `affected_files`：`crates/sh-app/src/main.rs`（模块声明）、`crates/sh-app/src/test_support.rs`（新建）、`crates/sh-app/src/config_store.rs`、`crates/sh-app/src/settings.rs`、`crates/sh-app/src/dashboard.rs`、`crates/sh-app/src/setup_wizard.rs`（测试模块）。
- 验证方式：`cargo test -p sh-app`，确认 74 个测试仍全绿；`cargo fmt --check`。

### T3（下一轮，按价值排序）

- `tray.rs`：补 `status_text` 的更多分支（动作执行中、错误状态、站点选择数量），目标 50%+；涉及 `crates/sh-app/src/tray.rs`。
- `text_input.rs`：补按键/粘贴/遮罩切换的纯逻辑测试；涉及 `crates/sh-app/src/text_input.rs`。
- `single_instance.rs`、`window_focus.rs`：只在 Windows 下加可通过的 `#[cfg(windows)]` 小测试，Linux 跳过；涉及两个文件。
- 验证方式：`cargo test -p sh-app` + 覆盖率重跑，按文件记录提升。

### T4（pending，不阻塞本轮）

- 具体做法：评估在 CI 增加 `cargo llvm-cov` job 的成本；若 GPUI 依赖使 CI 过慢，保持本机快照并在 `AGENTS.md` 写明。
- `affected_files`：`.github/workflows/ci.yml`、`AGENTS.md`。
- 验证方式：CI 试跑一次，确认时长可接受。

## 优先级与并行性

| 编号 | 优先级 | 并行性 | 说明 |
|---|---|---|---|
| T1 | P1 | 可并行 | 只改 `settings.rs` 测试模块，与其它文件无重叠 |
| T2 | P2 | 串行 | 与 T1 都改 `settings.rs`，必须等 T1 合并后再做 |
| T3 | P2 | 可并行 | `tray.rs`、`text_input.rs`、`single_instance.rs`/`window_focus.rs` 文件互不重叠，可拆三个子任务 |
| T4 | P3 | 可并行 | 只改 CI 与 AGENTS，不碰源码 |

本轮先执行 T1；T2/T3/T4 留在下一轮 backlog，不为了“有活干”扩大本轮范围。
