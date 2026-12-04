# 增量复审 R7（2026-12-04）

## 范围

复审对象是 R6 问题修复后的工作区：日志面板四项操作、导出防覆盖、`DashParts::dashboard` 统一构造、CLI `--version`，以及为提升核心覆盖率新增的 `sh-core` / `sh-engine` 测试和文档同步。

本报告只记录现状和剩余风险，不改代码。所有数字来自当前工作区的实际执行，不用历史文档里的 109 / 116 测试或 70.97% 代替。

## 现状

- 门禁：`cargo fmt --all -- --check` 通过；`cargo test --workspace` 170 个测试全绿（app 38 / core 44 / engine 77 / 集成 11）；`cargo clippy --workspace --all-targets -- -D warnings` 0 警告。
- 覆盖率：按生产口径（排除 `#[cfg(test)]` 与 `tests/`），`sh-core + sh-engine` 行 80.31%（3,639 / 4,531）；`sh-core` 93.81%，`sh-engine` 75.11%；全 workspace 48.18%（3,789 / 7,864）。
- 功能：日志面板支持关键字过滤、暂停/恢复自动跟随、清空当前显示、导出当前视图；导出文件名带毫秒，并用 `create_new` 加 `-2`、`-3` 避让同名文件。
- 版本：源码仍是 `0.2.3`；`reseedhound --version` 已能输出 `reseedhound 0.2.3`。release、`deploy`、`BUILD-INFO.txt` 尚未更新到本轮功能。

## 七维度结论

1. **文档一致性**：通过。`README.md`、`AGENTS.md` 已写 170 个测试和日志面板说明；`ROADMAP` 已把日志面板标为完成，下一批改为 0.2.4 发布；`COVERAGE` 已按生产口径重写；`docs/README.md` 已补 R6 与 3 张截图。当前权威文档里不再有 109 / 70.97% 的旧数字。
2. **文档缺漏**：通过。日志面板的过滤、暂停、清空、导出位置和“不删 reseed.log”都已写进 README；导出截图下方注明文件名格式是加毫秒前的旧图，避免读者误判当前产物名。
3. **架构优化点**：通过。`main.rs` 两处 Dashboard 构造已收敛到 `DashParts::dashboard`，新增字段只改一处；`log_panel` 继续把显示逻辑与 GPUI 视图分离，没有把状态塞回 `Dashboard`。
4. **代码写法**：通过。导出路径带毫秒，写入使用 `create_new`，同名依次尝试 `-2` 到 `-1000`，失败返回 `io::Error` 并由仪表盘提示；没有静默覆盖。`visible_lines` 对空缓冲、清空点早于环形缓冲、过滤与清空组合都有明确行为。
5. **测试覆盖率**：达到本轮约定目标。核心两层 80.31%，超过 80%；`sh-core` 93.81%；引擎的网络失败、重试、限流、登录失效、添加冲突等分支已用本机 mock HTTP 服务覆盖。`sh-app` 4.79% 的数字主要是 GPUI 视图和 Windows API，不能按同一标准要求；纯逻辑 `log_panel` 85.33%、`config_store` 86.79%。
6. **测试严谨性**：通过。新增测试都有实际断言：导出后读回文件内容、断言旧文件不变、断言实际路径为 `-2`、断言空视图生成空文件、断言清空后新日志可见；引擎测试校验请求方法、表单字段、重试次数和统计结果，不是只跑通不断言。
7. **工程规范**：代码与文档门禁通过；交付动作（升版本、构建 release、覆盖 deploy、创建 GitHub release、push 后核实 CI）尚未执行，属于发布流程，不是代码缺陷。

## R6 问题关闭情况

| R6 # | 问题 | 状态 | 证据 |
|---|---|---|---|
| 1 | 测试数、覆盖率、功能状态过期 | 已关闭 | README / AGENTS / ROADMAP / COVERAGE 已同步 |
| 2 | 日志面板说明、截图、覆盖率口径缺失 | 已关闭 | README 功能说明、docs/README 截图索引、COVERAGE 生产口径 |
| 3 | 两处 Dashboard 重复构造 | 已关闭 | `DashParts::dashboard`，`cargo check -p sh-app` 通过 |
| 4 | 导出同名覆盖 | 已关闭 | 毫秒文件名 + `create_new` + `-2` 后缀；单测验证旧文件不变 |
| 5 | 核心覆盖率未达 80% | 已关闭 | 3,639 / 4,531 = 80.31% |
| 6 | 日志面板边界测试缺口 | 已关闭 | `log_panel` 11 个测试，覆盖空缓冲、空导出、清空点、同名不覆盖 |
| 7 | 功能未提交、版本未升、release 未发 | 待发布流程 | 本轮最后统一提交、升 0.2.4、构建并发布 |
| 8 | CLI 没有 `--version` | 已关闭 | `cargo run -p sh-cli -- --version` 输出 `reseedhound 0.2.3` |

## 剩余风险与边界

- `sh-app` 的 `dashboard.rs`、`settings.rs`、`main.rs`、`setup_wizard.rs` 以 GPUI 渲染为主，单测只覆盖少量纯函数；行为靠真机截图和手工验收，不能把 4.79% 说成产品功能覆盖率。
- `tray.rs` 和 `tray_hint.rs` 的 Windows 气泡、消息泵代码在 Linux 覆盖率环境里不会执行，数字偏低是统计边界，不是没有测试；标记文件、文案长度、宽字符截断已有单测。
- 覆盖率任务目前是本机 WSL 手动执行，没有进 CI；CI 仍以 fmt / test / clippy / release 构建为门禁。把 llvm-cov 放进 CI 会增加构建时间和 GTK 依赖，暂不做。
- 导出截图是加毫秒前的旧图，已在索引里注明；不影响当前代码行为。

## 结论

R6 的代码和文档问题已关闭，没有发现新的阻断项。按“核心两层生产覆盖率 ≥80% + 全量测试/clippy/fmt 全绿 + GUI 真机验收”的口径，代码、测试、覆盖率已达到本轮 golden 标准。剩余动作是发布 0.2.4 并按 `deploy/BUILD-INFO.txt` 记录产物，不需要再改业务代码。
