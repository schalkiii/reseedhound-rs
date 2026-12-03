# ReseedHound RS

PT 辅种引擎——ReseedHound（Python，源码在 `D:\workspace\SeedHound`）的全量 Rust 重写。扫描本地种子目录，
跨 PT 站点匹配同内容种子（pieces_hash / HDArea info_hash / Jackett 三通道），自动添加到
qBittorrent / Transmission 做种。单二进制、原生 GUI、Windows 托盘常驻。

## 下载与运行

Release 附两个 exe，放同一目录：

```
reseedhound-gui.exe    # GUI（无配置时进首启向导）
reseedhound.exe        # CLI（无参数 = 启动 GUI）
```

`config.yaml` / `sites.yaml` 放 exe 同目录（模板见 `crates/sh-app/assets/*.example.yaml`，
或首启向导自动生成）。文件日志 `logs/reseed.log`（凭据脱敏 + 按轮次裁剪）。

## GUI 常驻行为

- 同一时间只允许一个 GUI 实例；重复双击 exe 会唤醒已有窗口，不会再起一套调度器。
- 点窗口右上角关闭只收进系统托盘，后台调度继续；右键托盘图标可“打开仪表盘 / 立即辅种 / 退出”。
- 托盘“退出”和仪表盘底部“退出”才会真正结束进程。

## CLI 命令面

```
reseedhound reseed          # 单次辅种（scheduler.enabled=true 时自动切定时）
reseedhound schedule        # 定时调度
reseedhound sync-cookies    # 从 CookieCloud 同步站点 Cookie
reseedhound check-dead      # 对照 savept.icu 死亡名单（--apply 写入 sites.yaml）
reseedhound weekly-report   # 日志周报生成 + 远期日志清理（--clean --apply）
reseedhound gui             # 启动图形界面 + 托盘
```

常用参数（全局）：`--dry-run` 演练模式（只查询不添加）、`--site <名称>` 站点过滤、
`--no-feishu` 跳过飞书推送、`--mode <pieces_hash|jackett|both>`、`--config` / `--sites-path`。

无子命令时读 `SEEDHOUND_MODE` 环境变量（Docker 场景）。

## 构建

```
cargo build --release
```

产物：`target/release/reseedhound.exe` + `target/release/reseedhound-gui.exe`。
GUI 基于 gpui 0.2（DirectX 渲染），仅支持 Windows。release 构建需要 `fxc.exe`（Windows SDK
自带），没有 SDK 时设置 `GPUI_FXC_PATH` 指向已有的 fxc。exe 图标由 `build.rs` 嵌入
`assets/app.rc`：GNU 工具链需要 `windres.exe`，MSVC 工具链需要 `rc.exe`。

## 测试与门禁

```
cargo fmt --all -- --check                    # 格式
cargo test --workspace                        # 99 个测试
cargo clippy --workspace --all-targets -- -D warnings
```

GitHub Actions（`.github/workflows/ci.yml`）在每次 push / PR 跑这三项，外加 Windows 上的
release 构建。CI 固定 Rust 1.100.0；本机用同样版本可避免「本地能过、CI 挂」。

## 架构

```
crates/
├── sh-core/    # 纯逻辑：bencode 解析 / info_hash / 配置 / SQLite 缓存 / 脱敏日志
├── sh-engine/  # 网络与流水线：三阶段引擎 / site_client / hdarea / jackett / downloader
│               #   / cookiecloud / savept / feishu / scheduler / weekly_report
├── sh-cli/     # 原生 CLI 入口
└── sh-app/     # GPUI 仪表盘 + 首启向导 + 设置页 + Windows 托盘
```

依赖方向：app/cli → engine → core（core 无网络依赖）。

## 文档

- [docs/PYTHON-INDEX.md](docs/PYTHON-INDEX.md) — Python 版行为规格基线
- [docs/RUST-PLAN.md](docs/RUST-PLAN.md) — 重写计划与里程碑
- [docs/ROADMAP-2026-12-04.md](docs/ROADMAP-2026-12-04.md) — 当前后续开发路线（托盘常驻、运行记录、日志操作）
- [docs/AUDIT-REPORT-2026-12-02-R2.md](docs/AUDIT-REPORT-2026-12-02-R2.md) — 最新一轮审计（含执行结果）
- [docs/AUDIT-REPORT-2026-12-02.md](docs/AUDIT-REPORT-2026-12-02.md) — 前一轮审计与 Python/Rust 配置差异
- [docs/AUDIT-REPORT-2026-11-17.md](docs/AUDIT-REPORT-2026-11-17.md) — 审计四轮记录
- [docs/AUDIT-2026-11-16.md](docs/AUDIT-2026-11-16.md) — 首轮审计（Python ↔ Rust 行为对齐依据）
- [docs/REALRUN-2026-12-02.md](docs/REALRUN-2026-12-02.md) — qB 5.3 真实配置辅种记录与问题排查
- [docs/CROSS-AUDIT-PY-RS-2026-11-17.md](docs/CROSS-AUDIT-PY-RS-2026-11-17.md) — Python ↔ Rust 行为交叉核对
- [docs/CONFIG-FIX-2026-11-17.md](docs/CONFIG-FIX-2026-11-17.md) — 配置读写与 qB 5.x 实机修复
- [docs/GUI-FIX-2026-11-16.md](docs/GUI-FIX-2026-11-16.md) — GUI 交互与布局修复记录
- [docs/PERF-2026-11-17.md](docs/PERF-2026-11-17.md) — 文件日志与热路径性能实测
- [docs/BENCHMARK.md](docs/BENCHMARK.md) — 与 Python 版性能对比
- [docs/RELEASE.md](docs/RELEASE.md) — 本机出 release 包的步骤与产物标记
- GUI 视觉记录：[日志面板改前改后](docs/GUI-日志面板-改前改后.png)、[应用图标](docs/GUI-应用图标.png)、[托盘图标改前改后](docs/GUI-托盘图标-改前改后.png)
