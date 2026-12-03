# ReseedHound-rs

PT 站辅种引擎的 Rust 全量重写（原 Python 版见 `D:/workspace/SeedHound`，
源码索引在 `docs/PYTHON-INDEX.md`）。单二进制原生 exe：CLI + GPUI 图形界面 + Windows 托盘。

## 怎么跑

```bash
cargo build --release          # 构建（产物 target/release/）
cargo test --workspace         # 98 个测试
cargo clippy --workspace --all-targets   # 项目代码应保持 0 警告
./target/release/reseedhound-gui.exe    # GUI（无配置时进首启向导）
./target/release/reseedhound.exe        # CLI（无参数=启动 GUI）
```

配置：`config.yaml` / `sites.yaml` 放 exe 同目录（模板见 `crates/sh-app/assets/*.example.yaml`）。

CLI 命令面：`reseed`（scheduler.enabled=true 时自动切定时）/ `schedule` / `sync-cookies` / `check-dead` / `weekly-report`（周报+日志清理）/ `gui`。无子命令时读 `SEEDHOUND_MODE` 环境变量（Docker 场景）。文件日志 `logs/reseed.log`（脱敏+按轮次裁剪，对齐 Python logger.py）。

GUI 覆盖 CLI 全部功能：仪表盘可触发立即辅种 / 同步 Cookie / 死站检测 / 生成周报 / 演练模式开关（--dry-run 对应）；设置页四 Tab（下载器/站点/调度与全局/通知与集成）可编辑全部常用配置（飞书/CookieCloud/Jackett/日志/下载器行为开关），站点支持新增与删除。GUI 设计语言（theme.rs 石墨系）：无 emoji 图标、单一雾蓝强调色、背景明度分层（BG/SURFACE/INPUT_BG）、分隔线用 DIVIDER 不堆边框、Tab 下划线激活态、数据用等宽字体+排版层级表达、开关为哑光滑块组件（switch）。

## 技术栈

- Cargo workspace 4 crate：`sh-core`（纯逻辑）→ `sh-engine`（网络/流水线）→ `sh-cli` / `sh-app`
- tokio 异步 + reqwest(rustls) + rusqlite + rayon（种子扫描并行）
- GUI：gpui 0.2（DirectX 渲染）；托盘：tray-icon 0.26 独立线程消息泵
- 严禁引入 Python 依赖；与 Python 版行为对齐是硬约束（对照细节见 docs/AUDIT-2026-11-16.md）

## 目录与约定

- `crates/sh-core`：bencode/hash/config/cache/redact/log_setup（文件日志+脱敏+裁剪）
- `crates/sh-engine`：site_client/downloader/hdarea/jackett/cookiecloud/savept/feishu/seeder/scheduler/weekly_report
- `crates/sh-app`：main（编排）/setup_wizard（首启向导）/settings（配置编辑）/dashboard/text_input/theme/tray
- 命名与结构遵循：描述性命名、集中参数管理、精确类型、拒绝冗余（对齐用户 RTL 代码规范）
- 文档在 `docs/`：RUST-PLAN（里程碑，已收口）、AUDIT（审计记录）、AUDIT-REPORT-2026-12-02-R2（最新一轮，含执行结果）、AUDIT-REPORT-2026-12-02（上一轮 + 配置差异核实）、REALRUN-2026-12-02（真实配置辅种记录与排查）、BENCHMARK、GUI-FIX、CONFIG-FIX（配置读写/qB 5.x 实机修复）、PERF（日志实测性能评估）、CROSS-AUDIT（Python↔Rust 交叉审计）、PYTHON-INDEX；根 README.md 面向用户

## 运维红线

- `deploy/data/cache.db` 是长期资产（`reseed_history` 是辅种主防线），禁止用空库或测试库覆盖；任何合并/清理前先核对 `reseed_history` 条目数，千级以上才是真实历史。
- 只用 `config.yaml` 里 `downloader.torrent_dir` 指向的 qB 5.3.0 运行实例；`qBittorrent_4.6.7_portable` 是历史备份，不碰。
- 真实站点验证克制：PT 站解封前不做真实站点验证；麒麟只做单站点、小批量；本地基准用 `--dry-run --site __none__`，不发站点请求。
- 提交门禁：commit 前必须 `cargo test --workspace` + `cargo clippy --workspace --all-targets` 全绿；push 钩子在本机 WSL 下会忽略 `CARGO_TARGET_DIR` 并写满 D 盘，只有本地等效门禁已通过时才可 `git push --no-verify`，并在汇报里写明理由。pre-commit 的密钥扫描会把「从 config 里取 passkey 的 let 语句」误判成密钥，遇到时同样 `--no-verify` 并写明理由，不要为此改代码绕过。
- CI 门禁：`.github/workflows/ci.yml` 在 push / PR 跑 fmt、Linux 核心测试 + clippy、Windows 全量 test + clippy + release 构建，工具链固定 Rust 1.100.0。push 后核实 `gh run list -L 3`。

## 当前状态与下一步

- 全部功能移植完成（三轮审计：轮二修 6 项缺陷、轮三补文件日志/weekly-report/SEEDHOUND_MODE/reseed 自动升级；GUI 轮：修 Tab 切换/布局/退出残留，补齐 CLI 功能 GUI 覆盖；审美轮：全 GUI 去模板味重做——石墨色板/下划线 Tab/滑块开关/无框卡片/等宽数据条；审计四轮（AUDIT-REPORT-2026-11-17）：credential_failures 回填/ --site missing 告警 / qb_info_hashes 增量去重 / save_path 传递 / README 补齐；配置实机轮（CONFIG-FIX-2026-11-17）：数值标量显示/写回引号/站点补行缩进/qB 5.x 会话 cookie/CookieCloud 口令派生与 fixed-IV/退出不阻塞/遮罩输入投影/panic 日志）；交互轮（2026-11-17 晚）：设置站点页搜索筛选 + 单行紧凑表格、仪表盘「本轮站点范围」多选（GUI 版 --site，一轮后自动恢复全部）、启动窗口按主屏居中、日志自动滚底、辅种中「终止本轮」（批次边界收尾）、add 失败显式日志、阶段1/2/3 进度日志、qB add 返回值语义对齐 Python（5.2+ JSON 计数/409）、文件级解析缓存（file_cache：path+mtime+size 命中跳过解析，实测热路径 50.9s→1.5s），每站每轮下载上限（默认 50 超限熔断）、GUI 实时日志跟随+阶段进度条、「死站检测」更名，96/96 测试，clippy 0 警告
- 2026-12-02 实跑（qB 5.3.0，`deploy\config.once.yaml`）：扫描 42,608 / 匹配 524 / 成功 42 / 已在下载器 493 / 失败 33（其中 28 个为 sbpt 账号停用）/ 跳过 89 / 死种 108，总耗时 30 分 49 秒；新添加种子抽检全部 `stalledUP`、进度 1.0；新增下载日志 `Content-Type` 与无效 torrent 前 20 字节 hex（对齐 Python），详见 `docs/REALRUN-2026-12-02.md`
- 遗留（见 AUDIT-REPORT-2026-11-17 P3 与 AUDIT-2026-11-16 遗留建议）：无（qB 5.x 与 CookieCloud 均已真机验证：qB 5.3.0 登录 204 + `QBT_SID_<端口>`；CookieCloud 真实服务端 86/100 站点同步成功）。站内批次并发 2+熔断、连接池上限调优、站点上移/下移、调度开关实时生效已于 2026-11-17 第二轮全部修复
- 2026-12-02 审计修复：阶段3 成功/失败统计按 Python 语义重写（此前成功恒为 0）、qB 5.3 `seedMode`/`stopped` 双写 + `_ensure_started`、下载器客户端并发化（去掉 add 全局互斥）、超时原因映射、UTF-8 安全截断、HDArea 403 apikey 回退、信号量 permit 持有、Jackett 源种子检查与 hash 回写、站点配置逐条容错；新增 4 个测试（共 96），clippy 0 警告。详见 `docs/AUDIT-REPORT-2026-12-02.md`
- 2026-12-02 审计 R2 修复（`docs/AUDIT-REPORT-2026-12-02-R2.md` 第五节）：阶段3 收集改 `match` 处理 JoinError（panic 计失败）、调度器 `config_path` 改必填构造参数、删 `report.rs` 与 downloader 190 行死代码、阶段2 站点索引改 `Arc` 共享、hint 正则 `OnceLock` 预编译、`SiteClientConfig::default()` 统一取 `defaults::*`（并纠正与 Python 相反的 15/60/0.3/5 四个默认值）、cache 锁 `into_inner`、`phase_add_torrents` 拆出 `PieceTask`（400 行 → 155 行）；补 LICENSE 与 GitHub Actions 门禁；新增端到端测试 `crates/sh-engine/tests/seeder_pipeline.rs`（mock 站点 + mock qB 跑完整 `run()`）。98 测试全绿，clippy 0 警告
- 2026-12-03/04 GUI 收口：日志面板改 `log_seq` 驱动自动滚底并自绘可拖动滚动条；嵌入猎犬 exe 图标（`assets/app.rc` + `app.ico` + `build.rs`）；命名互斥体单实例，第二次启动唤醒已有窗口（`window_focus.rs` 的 `FindWindowW` + `AttachThreadInput`）；托盘图标复用应用图标、菜单补“打开仪表盘”；关闭按钮收进托盘、托盘/仪表盘“退出”通过 `WM_CLOSE` 真正结束进程。99 测试全绿，clippy 0 警告。后续路线见 `docs/ROADMAP-2026-12-04.md`
- 配置实机目录：`deploy/config.yaml` + `deploy/sites.yaml`（qB 5.3 本机 127.0.0.1:9091、torrent_dir 指向 5.3.0 的 BT_backup；Python 版仍指向 4.6.7 历史备份，已过期）
- 构建提示：gpui 在**非 debug** 配置下由 build.rs 调用 `fxc.exe` 预编译 HLSL（debug 走 d3dcompiler 运行时编译）。无 Windows SDK 的机器只能 `cargo build`（debug），`cargo build --release` 需 `fxc.exe` 或 `GPUI_FXC_PATH`。D: 空间紧张时用 `CARGO_TARGET_DIR=C:\cargo-target\reseedhound-rs`，本机 fxc 在 `D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe`
- git：远程 <https://github.com/schalkiii/reseedhound-rs>（Public）；v0.2.0 已发布 release（附 CLI/GUI 双 exe，<https://github.com/schalkiii/reseedhound-rs/releases/tag/v0.2.0>），提交身份 `schalkiii@github.com`
