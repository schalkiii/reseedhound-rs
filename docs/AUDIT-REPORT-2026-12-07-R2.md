# ReseedHound RS 审计报告（2026-12-07，R2 复审）

## 现状描述

- 本轮只改 `sh-app` 测试与测试构建配置；生产行为不变。
- 门禁：`cargo fmt --all -- --check` 通过；Windows `cargo test --workspace` 207 个测试全绿（app 75 / core 44 / engine 77 / 集成 11）；`cargo clippy --workspace --all-targets -- -D warnings` 0 警告；release 构建在最终回复前单独核对。
- 覆盖率（WSL，`cargo llvm-cov --workspace --text` + `scripts/parse_coverage.py`）：`sh-core` 93.81%，`sh-engine` 75.15%，`sh-core + sh-engine` 80.34%，`sh-app` 62.57%，`sh-cli` 0%，全 workspace 70.46%。
- `sh-app` 真实基线 16.08%（旧文档 4.76% 是解析器提前截断造成的），本轮提升 46.49 个百分点。

## 上一轮问题去哪了

| 编号 | 状态 | 证据 |
|---|---|---|
| D1 旧覆盖率数字错误 | 已关闭 | `docs/COVERAGE-2026-12-07.md` 重写口径和全部数字；AGENTS / README / ROADMAP 同步到 207 个测试与 62.57% |
| T1 设置页渲染只做 smoke | 已关闭 | 保存按钮增加 `debug_selector("settings-save")`；测试在四个 Tab 绘制后断言 `debug_bounds("settings-save").is_some()`；`cargo test -p sh-app settings_page_renders` 通过 |
| T2 测试临时目录构造重复 | 仍开放（低） | 留作下一轮，涉及四个文件的测试模块，避免本轮扩大范围 |
| T3 入口/平台模块覆盖缺口 | 仍开放（低，部分 out-of-scope） | `main.rs` 4.79%、`tray.rs` 18.18%，以真机验收为主；下一轮按价值补 |
| T4 CI 不跑覆盖率 | pending（低） | 本轮不改 CI；覆盖率本机快照已可复现 |

## 七维结论

1. **文档一致性**：当前权威文档之间数字一致；旧审计报告与旧覆盖率快照保留为历史，不再代表现状。未发现新的矛盾。
2. **文档缺漏**：覆盖率复现命令和解析脚本已入库；无关键模块缺说明。
3. **架构优化点**：`gpui` 仅新增测试特性开发依赖；无生产模块边界变化。无新增架构问题。
4. **代码写法**：新增测试断言具体；`debug_selector` 是 GPUI 提供的测试定位钩子，release 下 no-op，不改变界面。无新增代码问题。
5. **测试覆盖率**：`sh-app` 62.57%，核心两层 80.34%。剩余缺口集中在 `main.rs`、`tray.rs`、`text_input.rs`、`single_instance.rs`、`window_focus.rs`；已量化并列入 T3。
6. **测试严谨性**：设置页渲染已有布局存在性断言；仪表盘和向导仍以“渲染不 panic + 状态/落盘断言”为主，这是视图 smoke 测试的合理边界，未发现虚假通过。
7. **工程规范**：fmt、test、clippy 全绿；`scripts/parse_coverage.py` 为开发工具，不进入运行时；`Cargo.lock` 已随 `gpui` 测试特性更新。

## 结论

- 高、中优先级可修项为 0；剩余 T2/T3/T4 都是低优先级或 pending，已写入 backlog。
- 本轮没有为了覆盖率修改生产逻辑，也没有降低门禁。
- 收工前仍需确认 release 构建结果，并按最终交付清场删除编译缓存；`deploy/data/cache.db` 和 `deploy` 运行必需文件不动。
