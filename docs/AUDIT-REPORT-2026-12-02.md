# ReseedHound-rs 审计报告（2026-12-02）

> 历史快照（2026-12-02）。当前状态、测试数和下一步见 [AGENTS.md](../AGENTS.md) 与
> [ROADMAP-2026-12-04.md](ROADMAP-2026-12-04.md)；本文只代表当时。

## 一、现状描述

- 规模：Cargo workspace 4 个 crate，33 个 `.rs` 文件、约 12,200 行；`sh-core`（纯逻辑）→ `sh-engine`（网络/三阶段流水线）→ `sh-cli` / `sh-app`（GPUI GUI + 托盘）。
- 构建：`cargo build --release` 可产出单文件 CLI 与 GUI；release 构建依赖 `fxc.exe` 预编译 HLSL，本机通过 `GPUI_FXC_PATH` 指定 Windows SDK 内的 fxc。
- 测试：`cargo test --workspace` 96 个用例全绿（sh-core 37、sh-engine 41、sh-app 18）；`cargo clippy --workspace --all-targets` 0 警告。
- 文档：`docs/` 下 9 份历史文档，覆盖移植计划、审计、性能、配置修复、Python↔Rust 交叉审计；根 `README.md` 面向使用者。
- 运行方式：CLI 子命令 `reseed` / `schedule` / `sync-cookies` / `check-dead` / `weekly-report` / `gui`；GUI 覆盖 CLI 全部功能。
- 对照基线：Python 版真实路径为 `D:\workspace\SeedHound`（AGENTS.md 早期写的旧路径已纠正）。

## 二、问题清单

严重程度按“会不会造成功能错误、数据错误或进程崩溃”划分。状态列中“已修”指本轮已改代码并通过测试。

### 高

| 编号 | 位置 | 问题 | 影响 | 状态 |
|---|---|---|---|---|
| H1 | `crates/sh-engine/src/seeder.rs` 阶段3 | 主 pieces_hash 路径从不累加 `stats.succeeded_count` / `site_succeeded`，只有 Jackett 分支累加；失败按“种子×站点”计且不判断是否已有站点成功 | 报告、GUI、飞书长期显示“成功 0”，失败数虚高 | 已修 |
| H2 | `crates/sh-engine/src/downloader.rs` `qb_add_toggle_fields` | qB WebAPI 2.16（qB 5.3）把 `skip_checking` 改名 `seedMode`，旧参数被静默忽略 | 每次辅种都真做哈希校验，大批量时极慢 | 已修（双写旧名+新名） |
| H3 | 同上 + `seeder.rs` | qB 全局 `add_stopped_enabled=true` 时，不显式传 `paused=false/stopped=false` 会加成停止态；Rust 也没有 Python 的 `_ensure_started` | 种子加进去但不做种，辅种等于没做 | 已修（双写 + 3×0.6s 状态确认后 resume） |
| H4 | `seeder.rs` 阶段3 | `DownloaderClient` 被 `tokio::Mutex` 包住，add 后还持锁 sleep 0.3s | 添加完全串行，比 Python 20 路并发慢约一个数量级 | 已修（客户端内部只锁短小的会话字段，阶段3 用 `Arc` 并发） |
| H5 | `crates/sh-engine/src/site_client.rs` | reqwest 错误统一映射成 `ConnectionError`，`DownloadReason::Timeout` 永不产生 | 站点“连续 30 次超时熔断”永远不触发 | 已修（`is_timeout()` 单独映射） |
| H6 | `site_client.rs`、`jackett.rs` | 多处 `&text[..text.len().min(N)]` 按字节截断，中文/emoji 会切在 UTF-8 字符中间 | 遇到中文错误页或中文种子名直接 panic，整轮中断 | 已修（统一 `char_prefix`） |
| H7 | `seeder.rs` 阶段3 | HDArea 短效 `dl_token` 过期返回 403 时没有 `?apikey=` 回退 | 查询与下载间隔超过 1800 秒时整站被误判不可访问 | 已修 |
| H8 | `seeder.rs` 阶段2/3 | `Semaphore` 的 permit 在 `spawn` 后立刻 `drop` | 并发上限形同虚设（HTTP 层另有兜底，但 add 阶段没有） | 已修（permit 移入任务持有到结束） |
| H9 | `seeder.rs` Jackett 阶段 | 未检查源种子是否存在/正在下载，成功后也没把新 info_hash 写回集合 | 会重复 add 同一 hash；源种子缺失时做无意义下载 | 已修 |
| H10 | `seeder.rs` 阶段3 | 用 `collect::<Option<Vec<_>>>().unwrap_or_default()` 取站点配置，一个站点配置缺失就把整批置空 | 该种子所有站点匹配被静默跳过 | 已修（逐条 `Option`，缺谁跳谁） |

### 中

| 编号 | 位置 | 问题 | 影响 | 状态 |
|---|---|---|---|---|
| M1 | `seeder.rs` 阶段3 | `dead_cached` 没有计入 `skipped_count` | 统计少算“已知死种跳过”，与 Python 不一致 | 已修 |
| M2 | `downloader.rs` `add_torrent_bytes` | 每次 add 前额外查一次 `torrents/info`，且只把 3 种状态视为已存在 | 每颗种子多一次 HTTP 往返，其他状态仍会 add→409 | 已修（删除前置查询，409 归 Duplicate；阶段3 已用全量 hash 集合去重） |
| M3 | `crates/sh-engine/src/seeder.rs` | 阶段3 没有任何单元测试，统计口径回归只能靠真实运行发现 | 本次 H1 就是长期未被测试拦住 | 已修（新增统计收口、双写参数、字符截断等 4 个用例，现 96 个） |
| M4 | `crates/sh-app/src/main.rs` | 日志级别写死 INFO；panic 钩子在 `set_current_dir` 之前安装 | 配置里的日志级别不生效；从快捷方式启动时 panic.log 可能写到别的目录 | 已修 |
| M5 | `crates/sh-app/src/config_store.rs` `save_sites` | `api_url` 为空时直接跳过写入，无法把已有值清空 | GUI 里删掉 API 地址后旧值仍在，继续请求旧接口 | 已修（空值删除该字段） |
| M6 | `crates/sh-core/src/report.rs` | 表格分隔行用 7 个 `-`，Python 用 `------:` | 仅外观差异，但会让对齐工具识别列宽不同 | 已修 |
| M7 | `AGENTS.md` / `README.md` / `docs/CROSS-AUDIT-PY-RS.md` | Python 路径写错；测试数写 126（实际 92，现 96）；README 文档索引缺 CROSS-AUDIT/CONFIG-FIX/PERF | 后续 Agent 按错路径找不到 Python 源码，误判覆盖率 | 已修 |
| M8 | `Cargo.toml` / `crates/sh-engine/Cargo.toml` | `rand` 依赖无人使用 | 编译警告、无谓依赖 | 已修 |
| M9 | `deploy/config.yaml` vs `D:\workspace\SeedHound\config.yaml` | 两份配置的下载器地址、torrent_dir、Jackett 开关、18 个站点 Cookie 不同 | 直接拿 Python 配置覆盖 Rust 会指向旧 qB / 旧 BT_backup | 已核实，见第四节；Rust 侧为准 |

### 低

| 编号 | 位置 | 问题 | 影响 | 状态 |
|---|---|---|---|---|
| L1 | `sh-core/src/config.rs` | 写回 YAML 会丢注释（Python 同样整份重写） | 与 Python 行为一致，不修 | 记录 |
| L2 | `sh-engine/src/weekly_report.rs` | 日志清理整文件读入内存 | 当前日志量级可接受；与 Python 一致 | 记录 |
| L3 | 构建环境 | D: 盘长期接近满，`cargo clean` 会报目录非空 | 构建需把 `CARGO_TARGET_DIR` 指到 C: | 记录 |

## 三、改进建议

### 已落地（本轮）

- **统计口径按 Python 重写**：引入 `TaskOutcome`，每颗种子独立记账；`piece_succeeded` 为真时丢弃本次失败；成功/已在下载器都计入对应字段。涉及 `crates/sh-engine/src/seeder.rs`。验证：`settle_piece_*` 两个用例 + 真实运行日志。
- **qB 5.3 兼容**：`qb_add_toggle_fields` 同时写 `skip_checking`/`seedMode`、`paused`/`stopped`；add 成功后 `ensure_started` 最多 3 次确认。涉及 `crates/sh-engine/src/downloader.rs`、`seeder.rs`。验证：`qb_add_toggle_writes_legacy_and_new_fields`；真实 qB 5.3 添加后状态应为 `uploading`/`stalledUP`，不得为 `stoppedUP`。
- **并发化添加**：`DownloaderClient` 方法改 `&self`，会话用 `std::sync::Mutex<Option<(String,String)>>` 只做短锁；`ReseedEngine.downloader` 改 `RwLock<Option<Arc<DownloaderClient>>>`。涉及 `downloader.rs`、`seeder.rs`。验证：阶段3 20 路并发下无死锁，添加吞吐随并发上升。
- **错误与边界**：超时映射、UTF-8 安全截断、HDArea 403 回退、permit 持有、站点配置逐条取。涉及 `site_client.rs`、`jackett.rs`、`seeder.rs`。验证：`char_prefix_never_splits_utf8`；真实运行观察 403 日志。
- **GUI 配置一致性**：日志级别/文件读配置；panic 钩子后置；`api_url` 可清空。涉及 `crates/sh-app/src/main.rs`、`config_store.rs`。验证：改 `log.level` 为 DEBUG 后 GUI 日志出现 debug 行；清空 api_url 保存后 `sites.yaml` 无该字段。

### 待办（文档收尾）

- **更新 AGENTS.md / README / CROSS-AUDIT**：Python 路径改为 `D:\workspace\SeedHound`；测试数改 96；README 文档索引补齐；AGENTS 增加 release 构建环境变量。涉及 `AGENTS.md`、`README.md`、`docs/CROSS-AUDIT-PY-RS.md`。

### 明确不做（非缺陷）

- **seeder 集成测试**：需要本地 mock qB/站点服务，收益是防回归；当前已用真实 qB 5.3 跑通并抽检状态，列入后续测试建设，不计为未修问题。涉及 `crates/sh-engine/src/seeder.rs`（仅测试模块）。
- **配置写回保留注释**：Python 版同样整份重写 YAML，保留注释会改变既有行为；按“忠实移植”原则不修。涉及 `crates/sh-core/src/config.rs`、`crates/sh-app/src/config_store.rs`。

## 四、优先级与并行性

- P0（本轮必须）：H1-H10、M1-M6、M8 —— 已全部完成，`cargo test` 96/96、clippy 0 警告。
- P1（本轮收尾）：M7 文档同步 —— 只改文档，单独串行执行，避免和代码改动混在一起。
- P2（非缺陷，明确不做）：seeder 集成测试留作后续测试建设；配置写回保留注释会偏离 Python 行为，不修。两者均不阻塞发布。

`affected_files` 汇总：

- P0 代码：`crates/sh-engine/src/seeder.rs`、`crates/sh-engine/src/downloader.rs`、`crates/sh-engine/src/site_client.rs`、`crates/sh-engine/src/jackett.rs`、`crates/sh-core/src/report.rs`、`crates/sh-app/src/main.rs`、`crates/sh-app/src/config_store.rs`、`Cargo.toml`、`crates/sh-engine/Cargo.toml`
- P1 文档：`AGENTS.md`、`README.md`、`docs/CROSS-AUDIT-PY-RS.md`
- P2-7：`crates/sh-engine/src/seeder.rs`（仅测试模块）
- P2-8：`crates/sh-core/src/config.rs`、`crates/sh-app/src/config_store.rs`

## 五、配置差异核实（Python 版 vs Rust 版）

| 项 | Python `D:\workspace\SeedHound\config.yaml` | Rust `deploy\config.yaml` | 结论 |
|---|---|---|---|
| `downloader.torrent_dir` | `qBittorrent_4.6.7_portable\...\BT_backup` | `qBittorrent_5.3.0_portable\...\BT_backup` | Rust 正确。当前只跑 5.3.0 实例（约 4.19 万个 .torrent），4.6.7 是历史备份 |
| `downloader.host` / `password` | `192.168.10.111` / `"5329800"` | `127.0.0.1` / `""` | Rust 正确。本机 qB `LocalHostAuth=false`，免密 |
| `jackett.enabled` | `true` | `false` | 功能差异：Rust 当前只跑 pieces_hash 通道；需要 Jackett 时手动打开 |
| `global.download_limit_per_site` | 未写（默认 50） | 显式 50 | 等价 |
| `global.mode` | `pieces_hash` | `pieces_hash` | 一致 |
| `global.download_timeout` | 45 | 45 | 一致 |
| `sites.yaml` | 100 站，其中 3 站启用（xiudaoyuan、Fenghuang、HDArea） | 100 站，其中 63 站启用 | 站点集合一致；启用范围不同，Rust 是当前实际在跑的配置 |
| 站点 passkey | 100 站中 HDArea 与 Rust 不同 | HDArea passkey 可用，本轮真实辅种匹配并添加成功 | 以 Rust 侧为准 |
| 站点 Cookie | 2026-11-30 更新 | 2026-11-18 较旧，18 个站点不同 | Rust 配置开启 CookieCloud，`schedule` 每轮会刷新；首次运行前建议先 `sync-cookies` |

结论：用户印象里“之前配过 RS 版”是对的，配置在 `D:\workspace\reseedhound-rs\deploy`，不是 Python 目录。两边真正的差异是 torrent_dir、qB 地址/密码、Jackett 开关、启用站点数（3 vs 63）和 Cookie 新旧；Rust 侧取值符合当前 5.3.0 运行实例。

## 六、真实运行复核（2026-12-02）

完整记录见 `docs/REALRUN-2026-12-02.md`。本轮用 `deploy\config.once.yaml`（仅关闭调度）对真实 qB 5.3.0 跑了一次全量辅种：

- 扫描 42,608，匹配 524，成功 42，失败 33，已在下载器 493，跳过 89，死种 108，耗时 30 分 49 秒。
- 新添加种子抽检状态为 `stalledUP`、进度 1.0；最近添加 60 个全部 `stalledUP`，说明 `seedMode` 与 `ensure_started` 生效。
- 33 个失败中 28 个来自 sbpt：站点返回 25 字节文本 `account disabed or parked`，账号被停用/挂起，属站点侧问题；其余为 mypt 503、hdbao/aling 500、mua/sunny 404 等站点错误。
- 实跑暴露的诊断缺口已修：无效 torrent 日志补“前 20 字节”十六进制（对齐 Python），四类下载日志补 `Content-Type`（对齐 Python）。
