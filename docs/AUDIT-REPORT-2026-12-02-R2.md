# ReseedHound RS 审计报告（2026-12-02 第二轮）

> 历史快照（2026-12-02）。当前状态、测试数和下一步见 [AGENTS.md](../AGENTS.md) 与
> [ROADMAP-2026-12-04.md](ROADMAP-2026-12-04.md)；本文只代表当时。

审计对象：`D:\workspace\reseedhound-rs`（commit `9c297aa`，工作区干净）
审计方式：全量读代码 + `cargo test --workspace` + `cargo clippy --workspace --all-targets` + `cargo fmt --check`
本报告只登记问题与改法；实际修复在后续提交中完成。

---

## 一、现状描述

**规模**：33 个 `.rs` 文件，12 510 行；96 个测试全部通过；clippy 零告警。

| crate | 文件 | 行数 | 职责 |
|---|---|---|---|
| sh-core | 12 | 2 513 | bencode / info_hash / 配置 / SQLite 缓存 / 站点表 / 脱敏日志 |
| sh-engine | 12 | 5 507 | 三阶段流水线 / 站点客户端 / 下载器 / Jackett / CookieCloud / 调度 |
| sh-cli | 1 | 381 | clap 命令面 |
| sh-app | 8 | 4 109 | GPUI 仪表盘 / 向导 / 设置 / 托盘 |

**结构**：依赖方向 `app/cli → engine → core`，core 无网络依赖，边界清晰；`crates/sh-engine/src/seeder.rs` 承担流水线编排，`site_client.rs` 承担限流与重试，职责切分合理。

**质量水平**：文档密度高（11 篇 docs），测试以纯函数单测为主，端到端链路（阶段 2/3）无自动化覆盖；工程侧无 CI、无 LICENSE、无工具链固定。

---

## 二、问题清单（按七个维度）

### 维度 1：文档一致性

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D1-1 | `README.md`「sh-core 纯逻辑…/ 报告」；`crates/sh-core/src/lib.rs:21` | `sh_core::report` 模块（151 行）全仓库零调用，是死代码，但 README 仍把它列为架构组成 | 中 | 读者误判模块职责；后续维护者不敢删 |
| D1-2 | `crates/sh-engine/src/lib.rs:1` | 模块文档写「M2 实现，当前占位」，实际 11 个模块全部实现并上线 | 低 | 新人误判工程成熟度 |
| D1-3 | `README.md`「文档」清单 | 漏列 `AUDIT-2026-11-16.md`、`AUDIT-REPORT-2026-11-17.md`、`GUI-FIX-2026-11-16.md` | 低 | 历史结论难检索 |
| D1-4 | `docs/AUDIT-REPORT-2026-12-02.md` | 称「deploy 产物已生成」，但 `deploy/*.exe` 时间戳 02:59/03:00 早于后续代码提交 `cd20e47`(03:01)，产物已过期 | 中 | 用户拿到的是缺「取消信号贯穿阶段 3」修复的旧二进制 |

### 维度 2：文档缺漏

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D2-1 | 仓库根目录 | 无 `.github/workflows/`，也没有任何「提交前跑什么」的说明；`AGENTS.md` 的验证命令只有 `cargo test` | 高 | 任何一次提交都没有自动化门禁，缺陷只能靠人工发现 |
| D2-2 | 仓库根目录 | `Cargo.toml` 声明 `license = "MIT"`，但没有 `LICENSE` 文件 | 中 | 分发二进制时的授权依据缺失 |
| D2-3 | `crates/sh-engine/src/seeder.rs` 阶段 3 | 「一颗种子任一站点成功即不计失败」等统计口径只存在于代码注释，无独立说明 | 低 | 修改阶段 3 时容易破坏统计口径 |

### 维度 3：架构优化点

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D3-1 | `seeder.rs:812-1157` `phase_add_torrents` | 单函数约 400 行、7 个参数，同时负责下载、解析、去重、熔断、统计、自动开始，无法单独测试任一分支 | 中 | 该函数是 P0/P1 修复的高发区，改动风险高 |
| D3-2 | `sh-core/src/report.rs` | 整模块死代码（见 D1-1） | 中 | 12 510 行里有 151 行是无效维护面 |
| D3-3 | `downloader.rs:364-560` | 存在两套添加路径：`add_torrent_bytes`（在用）与 `qb_add_torrent_file` / `tr_add_torrent_file` / `add_torrent_file`（零调用），共约 190 行 | 中 | 两套逻辑漂移风险（409 处理只在 bytes 版本里） |
| D3-4 | `seeder.rs:560-590` | 阶段 2 每个站点都 `let info_hash_index = info_hash_index.clone();` 并重建 `pieces_to_info_owned`，复杂度 O(站点数 × 种子数) | 中 | 65 站 × 4 254 种 ≈ 每次运行多分配 27 万个 String；站点/种子增长后线性放大 |

### 维度 4：代码写法

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D4-1 | `seeder.rs:1162` | `if let Ok(outcome) = h.await` 丢弃 `JoinError`：任务 panic 时既不计失败也不记日志（Python 版 `gather(return_exceptions=True)` 会计 failed 并 log） | 高 | 「种子消失了但统计没算」——真实故障被静默吞掉 |
| D4-2 | `sh-cli/src/main.rs:205` | `ReseedScheduler::new(...)` 未调用 `.with_config_path(&cli.config)`，`config_path` 恒为 `"config.yaml"`；`schedule --config x.yaml` 时每轮 `reload_config()` 读的是另一个文件（不存在则告警沿用旧配置，存在则**静默换成别的配置**） | 高 | 定时模式 `--config` 完全失效，且可能换掉 db/log/站点集 |
| D4-3 | `sh-core/src/cache.rs` | 30 处 `self.conn.lock().unwrap()`；任一持锁 panic 会让后续所有缓存操作连锁 panic | 中 | 单点异常升级为进程级崩溃 |
| D4-4 | `sh-engine/src/site_client.rs:289` | `impl Default for SiteClientConfig` 复制了一份默认值（20 / 15.0 / 60.0 / 2 / 5.0 / 0.3），与 `sh_core::config::defaults` 双份维护 | 中 | 改默认值时只改一处 → 线上行为与配置文档不一致 |
| D4-5 | `sh-engine/src/site_client.rs:136,151` | `extract_hint_delay` 在循环内 `regex::Regex::new(pat)`，每次下载失败都重新编译 5 个正则 | 中 | 站点大面积限流时 CPU 浪费在正则编译上（该函数在重试热路径） |
| D4-6 | `sh-core/src/cache.rs:17` | `_db_dir` 字段只写不读 | 低 | 死字段 |
| D4-7 | `sh-core/src/parser.rs:161` | `scan_directory` 与 `scan_directory_with_cache` 逻辑重复，前者只有 benchmark 和自身测试在用 | 低 | 两份解析遍历逻辑需同步维护 |
| D4-8 | 全仓库 | `cargo fmt --check` 不通过（`config_store.rs:70` 等多处）；`sh-app/src/main.rs:448`、`sh-cli/src/main.rs:279` 存在 `{            //` 这类贴行格式 | 低 | 无法把 fmt 作为门禁 |

### 维度 5：测试覆盖率

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D5-1 | `sh-engine/src/seeder.rs` | 仅 2 个单测（`ParseOutcome` / `settle_piece`），阶段 2 查询、阶段 3 添加、409 去重、HDArea 回退、熔断全部无自动化覆盖 | 高 | 上一轮修的 P0/P1 都在这条链路上，回归只能靠真实跑站 |
| D5-2 | `sh-engine/src/downloader.rs` | 4 个测试只覆盖 `is_qb_add_success` / `is_qb_already_exists` / `parse_qb_session` / `qb_add_toggle_fields`，HTTP 交互零覆盖 | 中 | 登录、表单字段、409 状态码处理无回归保护 |
| D5-3 | `sh-app/src/{dashboard,settings,setup_wizard,tray}.rs` | 0 测试 | 中 | GUI 是用户唯一入口，却完全无自动化 |
| D5-4 | `sh-engine/src/scheduler.rs` | 仅 1 个「收到停止信号即退出」测试；`run_on_start` / `interval` / 手动触发 / 配置热重载未覆盖 | 中 | D4-2 这类缺陷无法被发现 |

### 维度 6：测试严谨性

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D6-1 | 全仓库 | 96 个测试中 93 个是纯函数断言，没有一条端到端用例把「配置 → 扫描 → 查询 → 下载 → 添加 → 统计」串起来 | 高 | 「跑通即通过」风险集中在最关键的流水线 |
| D6-2 | `sh-core/src/parser.rs` 测试 | 临时目录用 `std::env::temp_dir()` + 固定文件名，并发跑同一测试二进制时可能互相覆盖 | 低 | CI 并行执行时偶发 flaky |

### 维度 7：工程规范

| 编号 | 位置 | 问题 | 严重度 | 影响范围 |
|---|---|---|---|---|
| D7-1 | 仓库根目录 | 无 CI（无 `.github/`） | 高 | 与 D2-1 同源：提交不可验证 |
| D7-2 | 仓库根目录 | 无 `rust-toolchain.toml`；本机为 stable 1.100.0，CI 不固定版本 | 中 | 工具链漂移导致「本机能过、CI 挂」 |
| D7-3 | 仓库根目录 | 无 `LICENSE`（见 D2-2） | 中 | 授权依据缺失 |
| D7-4 | `deploy/` | 4 个约 15 MB 的 exe 未入库、无版本说明（`git ls-files deploy` 为空）；用户「找不到最新 exe」的问题会复发 | 中 | 交付物与代码版本脱钩 |

---

## 三、改进建议

### P0（必须做，安全/正确性）

**S1 修复阶段 3 JoinError 静默（对应 D4-1）**

- 做法：`Err(e)` 分支 `stats.failed_count += 1` 并 `tracing::error!("种子任务异常: {e}")`，与 Python `gather(return_exceptions=True)` 口径一致。
- 文件：`crates/sh-engine/src/seeder.rs`
- 验证：新增端到端用例里故意让 mock 返回畸形响应触发失败，断言 `failed_count` 增长。

**S2 修复 CLI 定时配置路径（对应 D4-2）**

- 做法：`ReseedScheduler::new(...).with_config_path(&cli.config)`；同时把 `config_path` 参数改为必填构造参数，避免再出现「默认 config.yaml」。
- 文件：`crates/sh-cli/src/main.rs`、`crates/sh-app/src/main.rs`、`crates/sh-engine/src/scheduler.rs`
- 验证：新增单测，`schedule --config alt.yaml` 时 `reload_config` 读到 alt 的内容。

**S3 补 CI 门禁（对应 D2-1 / D7-1）**

- 做法：`.github/workflows/ci.yml` 三个 job——`fmt`（ubuntu）、`test`（ubuntu，core+engine+cli）、`windows`（windows-latest，全 workspace test + clippy -D warnings + release 构建）。Windows job 用 PowerShell 定位 `fxc.exe` 并导出 `GPUI_FXC_PATH`（gpui 非 debug 构建必需）。
- 文件：`.github/workflows/ci.yml`（工具链版本在 workflow 里用 `RUSTUP_TOOLCHAIN` 固定；未引入 `rust-toolchain.toml`，原因见「五、执行结果」）
- 验证：push 后 `gh run watch` 全绿。

### P1（质量与性能）

**S4 删除死代码（对应 D1-1 / D3-2 / D3-3 / D4-6）**

- 做法：删 `sh-core/src/report.rs` 及 `lib.rs` 的 `pub mod report;`；删 `downloader.rs` 的 `qb_add_torrent_file` / `tr_add_torrent_file` / `add_torrent_file` / `AddResult` / `qb_torrent_status`；删 `TorrentCache::_db_dir`。
- 文件：`crates/sh-core/src/{lib.rs,report.rs,cache.rs}`、`crates/sh-engine/src/downloader.rs`、`README.md`
- 验证：`cargo test --workspace` + `cargo clippy -D warnings` 通过；`git grep` 确认无残留引用。

**S5 阶段 2 去掉全量克隆（对应 D3-4）**

- 做法：`info_hash_index`、`pieces_to_info` 改为 `Arc<HashMap<...>>`，按站点只克隆 Arc；`site_hashes` 仍按站点过滤生成。
- 文件：`crates/sh-engine/src/seeder.rs`
- 验证：端到端用例通过；本地 4 254 种 × 65 站的实测耗时与内存对比（记入 `docs/PERF-2026-12-02.md`）。

**S6 正则预编译（对应 D4-5）**

- 做法：`extract_hint_delay` 的 5 个模式改用 `OnceLock<Vec<(Regex, &'static str)>>` 编译一次；`None` 结果同样缓存。
- 文件：`crates/sh-engine/src/site_client.rs`
- 验证：`extract_hint_delay` 现有 2 个单测通过。

**S7 默认值单一来源（对应 D4-4）**

- 做法：`SiteClientConfig::default()` 直接用 `sh_core::config::defaults::*`。
- 文件：`crates/sh-engine/src/site_client.rs`
- 验证：单测断言 `SiteClientConfig::default()` 各字段等于 `defaults::*`。

**S8 互斥锁去 unwrap（对应 D4-3）**

- 做法：`TorrentCache` 增加 `fn conn(&self) -> MutexGuard<'_, Connection>`，内部 `unwrap_or_else(|e| e.into_inner())`，12 处调用点替换。
- 文件：`crates/sh-core/src/cache.rs`
- 验证：现有 cache 单测通过；新增「持锁线程 panic 后仍可查询」用例。

**S9 拆解 `phase_add_torrents`（对应 D3-1）**

- 做法：抽出模块级 `PieceTask`（19 个字段 + `run()`），主函数只保留并发编排与汇总；不改任何判定顺序。
- 文件：`crates/sh-engine/src/seeder.rs`
- 验证：端到端用例统计值与拆分前一致（succeeded/already/failed/skipped 四项）。

### P2（工程与文档）

**S10 端到端测试（对应 D5-1 / D5-2 / D6-1）**

- 做法：`crates/sh-engine/tests/seeder_pipeline.rs`，用手写 `tokio::net::TcpListener` mock qB（login / torrents/info / torrents/add / resume）与 mock 站点（pieces-hash API + download.php），跑完整 `ReseedEngine::run()`，断言统计与表单字段（`skip_checking`/`seedMode`/`paused`/`stopped` 双写）。第二个用例 mock add 返回 409，断言 `already_in_downloader`。
- 文件：`crates/sh-engine/tests/seeder_pipeline.rs`、`crates/sh-engine/Cargo.toml`（dev-dependencies 补 `tokio`）
- 验证：`cargo test -p sh-engine` 通过；故意改坏 `add_torrent_bytes` 的字段应导致用例失败。

**S11 工程文件（对应 D7-2 / D7-3）**

- 做法：补 `LICENSE`（MIT 全文）。`rust-toolchain.toml` 未采纳：本机 PATH 上有 `C:\Program Files\coreutils\bin\link.exe`，固定 MSVC 工具链会被它抢占导致 `link: extra operand`，当前只能走 GNU 工具链；CI 侧改用 workflow 的 `RUSTUP_TOOLCHAIN` 固定版本。
- 文件：根目录新增 `LICENSE`
- 验证：`cargo fmt --check` / `cargo clippy` 在 1.100.0 下通过；CI 用同一版本。

**S12 文档对齐（对应 D1-2 / D1-3 / D2-3 / D4-8）**

- 做法：修 `sh-engine/src/lib.rs` 头部注释；README 补文档索引与「测试/门禁」章节；新增 `docs/PHASE3-STATS.md` 说明阶段 3 统计口径；`cargo fmt --all`。
- 文件：`crates/sh-engine/src/lib.rs`、`README.md`、`docs/PHASE3-STATS.md`、全仓库格式化
- 验证：`cargo fmt --check` 通过；README 相对链接全部存在。

**S13 交付物可追溯（对应 D7-4）**

- 做法：`deploy/` 下新增 `BUILD-INFO.txt`（commit、构建时间、测试数、fxc 路径），release 构建后写入；exe 仍不入库。
- 文件：`deploy/BUILD-INFO.txt`（本地产物）、`docs/RELEASE.md`
- 验证：构建脚本输出与 `git rev-parse --short HEAD` 一致。

---

## 四、优先级与并行性

| 顺序 | 建议 | 优先级 | 并行性 | 主要写集 |
|---|---|---|---|---|
| 1 | S3 CI + S11 工程文件 | P0 | 可并行 | `.github/workflows/ci.yml`、`LICENSE` |
| 2 | S1 + S2 正确性修复 | P0 | 需串行（都改 seeder/scheduler 调用方） | `seeder.rs`、`scheduler.rs`、`sh-cli/main.rs`、`sh-app/main.rs` |
| 3 | S4 死代码清理 | P1 | 可并行（与 S5/S6/S7 写集不重叠） | `report.rs`、`lib.rs`、`cache.rs`、`downloader.rs` |
| 4 | S5 + S9 seeder 重构 | P1 | 串行 | `seeder.rs` |
| 5 | S6 + S7 site_client | P1 | 可并行（与 S4 不同文件） | `site_client.rs` |
| 6 | S8 cache 锁 | P1 | 串行（同文件与 S4 的 cache.rs 重叠） | `cache.rs` |
| 7 | S10 端到端测试 | P2 | 串行（依赖 S1/S5/S9 定型） | `tests/seeder_pipeline.rs`、`Cargo.toml` |
| 8 | S12 + S13 文档与产物 | P2 | 串行（最后做） | `README.md`、`docs/*`、`deploy/*` |

写集互斥结论：S4 与 S8 都写 `cache.rs`，必须串行；S5 与 S9 同写 `seeder.rs`，合并为一次改动；S3/S11 与其余项无交集，可先行。

---

## 五、执行结果（2026-12-02）

| 建议 | 状态 | 落点 / 偏差说明 |
|---|---|---|
| S1 阶段3 JoinError | 已修 | `seeder.rs` 收集改 `match`，`Err` 计失败并 `tracing::error!` |
| S2 调度器 config_path | 已修 | 构造参数必填，删 `with_config_path`；三处调用点已改，新增 `reload_reads_the_given_config_path` |
| S3 CI 门禁 | 已补 | `.github/workflows/ci.yml`：fmt / Linux 核心测试+clippy / Windows 全量 test+clippy+release |
| S4 死代码 | 已删 | `report.rs` 151 行、`downloader.rs` 约 190 行、`TorrentCache::_db_dir` |
| S5 阶段2 共享索引 | 已修 | `Arc<HashMap>`，去掉按站点重建 |
| S6 正则预编译 | 已修 | `OnceLock` + 统一 lower-case 后匹配 |
| S7 默认值单一来源 | 已修 | 顺带纠正与 Python 矛盾的 15/60/0.3/5 四个默认值 |
| S8 缓存锁 | 已修 | `conn()` + `into_inner`，12 处 |
| S9 拆 phase_add_torrents | 已改 | 模块级 `PieceTask`，主函数 400 行 → 155 行 |
| S10 端到端测试 | 已补 | `crates/sh-engine/tests/seeder_pipeline.rs`，2 个用例（成功 / 409） |
| S11 工程文件 | 部分采纳 | 补 `LICENSE`；`rust-toolchain.toml` 因本机 `link.exe` 冲突不采纳（见上文 S11） |
| S12 文档对齐 | 已做 | `lib.rs` 头注释、README 架构与文档索引、测试/门禁章节 |
| S13 构建可追溯 | 已做 | `deploy/BUILD-INFO.txt` 记录 commit / 构建时间 / 测试数 / fxc 路径 |

测试口径：改动前 96 个（core 37 + engine 41 + app 18）；删除 `report.rs` 带走 3 个 → 93；新增 5 个（调度器 1、site_client 2、端到端 2）→ **98 个全绿**，`clippy -D warnings` 0 告警。
