# ReseedHound-rs

PT 站辅种引擎的 Rust 全量重写（原 Python 版见 `D:/workspace/SeedHound`，
源码索引在 `docs/PYTHON-INDEX.md`）。原生 exe：CLI + GPUI 图形界面 + Windows 托盘，
不依赖 Python 运行时。

## 怎么跑

```bash
cargo build --release          # 产物 Z:/rust_target/release/（Windows 本机）
cargo test --workspace         # 216 个测试
cargo clippy --workspace --all-targets   # 项目代码应保持 0 警告
Z:/rust_target/release/reseedhound-gui.exe    # GUI（无配置时进首启向导）
Z:/rust_target/release/reseedhound.exe        # CLI（无参数=启动 GUI）
```

配置：`config.yaml` / `sites.yaml` 放 exe 同目录（模板见 `crates/sh-app/assets/*.example.yaml`）。
GUI 常驻行为：同一时间只允许一个实例，重复启动会唤醒已有窗口；点窗口关闭按钮收进托盘，
首次关闭弹一次系统托盘提示并写 `data/.tray-hint-shown`，之后不再重复；
托盘或仪表盘的“退出”才结束进程。托盘菜单：打开仪表盘 / 立即辅种 / 暂停调度 / 恢复调度 / 退出（右键弹出）；悬停显示空闲或本轮进度，单击或双击图标也能打开仪表盘。

CLI 命令面：`reseed`（scheduler.enabled=true 时自动切定时）/ `schedule` / `sync-cookies` /
`check-dead` / `weekly-report`（周报+日志清理）/ `gui`。无子命令时读 `SEEDHOUND_MODE`
环境变量（Docker 场景）。文件日志 `logs/reseed.log`（脱敏+按轮次裁剪，对齐 Python logger.py）。

## 技术栈

- Cargo workspace 4 crate：`sh-core`（纯逻辑）→ `sh-engine`（网络/流水线）→ `sh-cli` / `sh-app`
- tokio 异步 + reqwest(rustls) + rusqlite + rayon（种子扫描并行）
- GUI：gpui 0.2（DirectX 渲染）；托盘：tray-icon 0.26 独立线程消息泵；exe 图标与版本资源：embed-resource
- GUI 覆盖 CLI 常用动作（立即辅种/同步 Cookie/死站检测/周报/演练模式），设置页四个 Tab；视觉保持 `theme.rs` 石墨系：无 emoji、单一雾蓝强调色、下划线 Tab、哑光滑块开关
- 严禁引入 Python 依赖；与 Python 版行为对齐是硬约束（规格基线见 docs/PYTHON-INDEX.md，历史对照见 docs/AUDIT-2026-11-16.md）

## 目录与约定

- `crates/sh-core`：bencode/hash/config/cache/redact/log_setup（文件日志+脱敏+裁剪）
- `crates/sh-engine`：site_client/downloader/hdarea/jackett/cookiecloud/savept/feishu/seeder/scheduler/weekly_report
- `crates/sh-app`：main（编排）/setup_wizard/settings/dashboard/log_panel/text_input/theme/tray/tray_hint/single_instance/window_focus
- `crates/sh-app/assets` + `build.rs`：应用图标源图、ICO、资源模板；`build.rs` 用 `Cargo.toml` 版本生成 `VERSIONINFO` 后嵌入
- 命名与结构遵循：描述性命名、集中参数管理、精确类型、拒绝冗余（对齐用户 RTL 代码规范）
- 文档入口：`docs/README.md`（当前权威与历史快照的边界）；根 `README.md` 面向用户
- 构建目录：Windows 本机 Cargo 的 `target` 固定到 `Z:\rust_target`，由用户级 `%CARGO_HOME%\config.toml` 的 `build.target-dir` 设置；仓库 `.cargo/config.toml` 不写死机器路径，CI/Linux 继续用默认 `target`。发布构建从 `Z:\rust_target\release` 取 exe。

## 运维红线

- `deploy/data/cache.db` 是长期资产（`reseed_history` 是辅种主防线），禁止用空库或测试库覆盖；任何合并/清理前先核对 `reseed_history` 条目数，千级以上才是真实历史。
- 只用 `config.yaml` 里 `downloader.torrent_dir` 指向的 qB 5.3.0 运行实例；`qBittorrent_4.6.7_portable` 是历史备份，不碰。
- 真实站点验证克制：PT 站解封前不做真实站点验证；麒麟只做单站点、小批量；本地基准用 `--dry-run --site __none__`，不发站点请求。
- 提交门禁：commit 前必须 `cargo test --workspace` + `cargo clippy --workspace --all-targets` 全绿；push 钩子在本机 WSL 下把 `CARGO_TARGET_DIR` 指到 `/mnt/z/rust_target/wsl`，避免写 D 盘；只有本地等效门禁已通过时才可 `git push --no-verify`，并在汇报里写明理由。pre-commit 的密钥扫描会把「从 config 里取 passkey 的 let 语句」误判成密钥，遇到时同样 `--no-verify` 并写明理由，不要为此改代码绕过。
- CI 门禁：`.github/workflows/ci.yml` 在 push / PR 跑 fmt、Linux 核心测试 + clippy、Windows 全量 test + clippy + release 构建，工具链固定 Rust 1.100.0。push 后核实 `gh run list -L 3`。
- `deploy/BUILD-INFO.txt` 是判断部署 exe 对应哪次提交的唯一依据；发布/覆盖后同步 exe 大小与 sha256。

## 当前状态与下一步

- 版本与门禁：部署版本为 `0.2.10`（已构建并覆盖 `deploy`；v0.2.10 release 见 <https://github.com/schalkiii/reseedhound-rs/releases/tag/v0.2.10>，0.2.8/0.2.9 未单独发版）。全量 216 个测试通过（app 75 / core 45 / engine 82 / 集成 14），clippy 0 警告；覆盖率沿用 2026-12-07 快照，本轮未重算：按“只在真正的 `#[cfg(test)] mod tests` 前截断”的生产口径，`sh-core + sh-engine` 行覆盖率 80.34%（3,640 / 4,531），`sh-app` 62.57%（2,411 / 3,853），全 workspace 70.46%（6,051 / 8,588），详见 `docs/COVERAGE-2026-12-07.md`。
- 部署产物：`deploy` 当前为 0.2.10 构建（提交 `5e68cf1`，CLI 9,375,744 字节 sha256 `8DC6E656...D49FC`，GUI 16,151,040 字节 sha256 `EE0968FA...4EF799`），旧 0.2.9/0.2.8 备份在 `deploy/backup-0.2.9-20261209`、`backup-0.2.8-20261209`；提交、构建时间、两个 exe 的大小与 sha256 以 `deploy/BUILD-INFO.txt` 为准。GitHub `v0.2.10` release 资产与 `deploy` 一致；`v0.2.7` 是上一份单独发布的旧版本。
- 已完成：三阶段引擎、CLI、首启向导、设置页、托盘、文件日志、周报、死站检测；2026-12-04 GUI 收口（日志自动跟随+可拖滚动条、猎犬 exe 图标、单实例、关闭到托盘、托盘菜单、悬停状态、单击/双击打开、暂停/恢复调度）；运行历史（`run_history` 最近 200 轮，仪表盘“最近”与“历史”页）；首次收进托盘提示（只提示一次，exe 版本资源同步）；日志面板（过滤、暂停/恢复跟随、清空显示、导出当前视图，导出防覆盖）；2026-12-07 站点配置修复（顶格 YAML 追加不再破坏缩进；设置页与首启向导增加 API Key，HDArea 凭据可见；`yinghuapt` 站点已写入 `deploy/sites.yaml`）。
- 2026-12-08 樱花修复：`404/410/html_not_found` 不再熔断整站，404 写 15 天死种缓存；qB 添加后短轮询回查，全量列表读取失败降级为单查。单站验证 qB 确认 16 个 yinghuapt 种子，详见 `docs/REALRUN-2026-12-08.md`。
- 2026-12-09 托盘修复：托盘线程每轮泵 Windows 消息（`PeekMessageW` / `TranslateMessage` / `DispatchMessageW`），修复双击不唤醒窗口、右键不出菜单；本机用托盘回调消息回放验证双击显示主窗口、右键菜单 owner 为 GUI 进程，提交 `91a40b9`。
- 2026-12-09 全站运行：扫描 43,090 / 匹配 329 / 成功 78 / 失败 80 / 已在下载器 28 / 跳过 103 / 死种 135，总耗时 23 分 7 秒；qB 时间窗核对新增 78 个 `SeedHound` 种子。`cc.mypt.cc` “没有该权限”错误页已在 0.2.6 修好；`sbpt` 实际返回 `account disabed or parked`（站点拼写错误），0.2.6 只匹配 `account disabled` 未命中，0.2.7 补上后受控单站验证 `auth_required`。详见 `docs/REALRUN-2026-12-09.md`，成功种子详情见 `docs/REALRUN-2026-12-09-seeds.md`。
- 2026-12-09 12:27 0.2.7 生产复核：扫描 43,234 / 匹配 259 / 成功 62 / 失败 27 / 已在下载器 16 / 跳过 91 / 死种 130，19 分 11 秒；`sbpt` 3 次 `auth_required` 后跳过后续下载。qB 按时间窗实际新增 65 颗，程序统计 62 成功，3 颗是 2 秒回查窗口太短造成的误判，三颗都在 qB；详情见 `docs/REALRUN-2026-12-09-1227-seeds.md`。
- 2026-12-09 后续修复（已部署到 0.2.8）：qB 添加后回查从 8×250ms 放宽到 16×250ms（`6a07093`）；阶段1 文件枚举改用 `DirEntry::metadata`，同一 43,299 文件目录阶段1 从约 182 秒降到 12 秒（`47c94ed`，详见 `docs/PERF-2026-12-09-stage1.md`）。`--no-feishu` 现在通过 `RunOptions` 传入调度器，`scheduler.enabled=true` 时也不发飞书；本地 webhook 回放：不加参数 1 次 POST，加参数 0 次。
- 2026-12-09 阶段2 负缓存（本轮，`dabf6e2`）：新增 `site_query_cache` 表，只缓存“站点请求成功且响应里没有该 hash”的结果，429/403/超时/5xx 一律不缓存；TTL 初版固定 24 小时，现改为 `global.site_query_ttl_hours` 配置项、默认 14 小时，只对标准 pieces-hash 站点生效，HDArea 暂不接入。集成测试用 mock 站点验证：同一引擎连跑两轮，第一轮 1 次 `/api/pieces-hash` POST，第二轮 0 次新增；500 响应下第二轮仍会重查。真实单站演练（0.2.8 release、生产库副本、只启 yinghuapt、`--dry-run`）：第一轮匹配 228、总耗时 190.9 秒（含 429 退避），第二轮负缓存跳过 3,824 个、只查 228 个、匹配仍是 228、总耗时 18.7 秒；`site_query_cache` 3,824 行。详见 `docs/PERF-2026-12-09-stage2-negative-cache.md`。
- 2026-12-09 0.2.8 生产两轮（`run_history.id=12/13`）：第一轮 17 分 5 秒（1,027 秒，匹配 376 / 成功 65 / 失败 23），阶段2约 641 秒，负缓存写入约 22.4 万行（58 站）；第二轮重启触发，7 分 0 秒（431 秒，匹配 323 / 成功 11 / 失败 39 / 跳过 269），阶段2约 133 秒，负缓存命中使阶段2少 508 秒，整轮约 2.4 倍。第二轮阶段3 暴露 qB 批量添加后 4 秒回查仍误判、下载配额导致大量“跳过”，列下一轮。
- 2026-12-09 0.2.9 qB 可见性对账（`1e5b2b0`）：add 成功但 4 秒不可见不再立即计失败，收集到阶段末按 pieces_hash 分组单查补对账；查到补记成功并写历史，两次查不到才失败。集成测试模拟前 16 次单查不可见、第 17 次可见，断言成功 1/失败 0。0.2.9 已部署并跑 `run_history.id=14`：16:01:10–16:09:29，499 秒，扫描 43,403 / 匹配 312 / 成功 56 / 失败 32 / 已在下载器 25 / 跳过 96 / 死种 135；本轮日志没有触发“阶段末对账”，不能据此证明生产收益。详见 `docs/FIX-2026-12-09-qb-visibility.md`。
- 2026-12-09 0.2.10 配置调整（`5e68cf1`）：阶段2 负缓存 TTL 从固定 24 小时改为 `global.site_query_ttl_hours`，默认 14 小时（对应 12 小时调度间隔留 2 小时余量）；每站每轮下载上限从 50 调到 100。部署后 `run_history.id=15`：16:46:13–16:55:28，555 秒，扫描 43,459 / 匹配 250 / 成功 67 / 失败 22 / 已在下载器 25 / 跳过 91 / 死种 130；本轮没有出现“下载已达上限”告警，说明 100 的上限没有在这轮再次熔断 yinghuapt。成功数比 run 14 多 11，但匹配集合不同，不能单独归因。详见 `docs/PERF-2026-12-09-stage2-negative-cache.md`。
- 上一轮：2026-12-08 全站扫描 43,073 / 匹配 440 / 成功 0 / 失败 110 / 已在下载器 111 / 跳过 93 / 死种 182，总耗时 29 分 34 秒；16 个樱花种子已在前两轮单站运行中入库，本轮没有新增。
- 更早一轮：2026-12-02 qB 5.3.0 真实配置扫描 42,608 / 匹配 524 / 成功 42 / 失败 33（其中 28 个 sbpt 账号停用），总耗时 30 分 49 秒；详见 `docs/REALRUN-2026-12-02.md`。
- 移植遗留：无（qB 5.x 与 CookieCloud 均已真机验证）。同一 info_hash 已在 qB 时只记“已在下载器”，不补新站 tracker，与 Python 版一致；qB 不允许同 hash 建第二颗。后续功能按 `docs/ROADMAP-2026-12-04.md` 推进：0.2.10 发布收尾与可选的开机自启。
- 构建提示：release 需要 `GPUI_FXC_PATH` 指向 `fxc.exe`（本机 `D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe`）；`assets/app.rc` 是模板，`build.rs` 用 `Cargo.toml` 版本生成版本资源；GNU 工具链需要 `windres.exe`，MSVC 下需要 `rc.exe`。Windows 本机默认产物在 `Z:\rust_target\`，由用户级 Cargo 配置指定；CI/Linux 用默认 `target/`。
- git：远程 <https://github.com/schalkiii/reseedhound-rs>（Public），提交身份 `schalkiii@github.com`；v0.2.10 release 已发布（<https://github.com/schalkiii/reseedhound-rs/releases/tag/v0.2.10>），v0.2.7 为上一份旧版（<https://github.com/schalkiii/reseedhound-rs/releases/tag/v0.2.7>），v0.2.6 页面标注 sbpt 已知问题。
