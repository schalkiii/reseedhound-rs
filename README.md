# ReseedHound RS

PT 辅种引擎——ReseedHound（Python，源码在 `D:\workspace\SeedHound`）的全量 Rust 重写。扫描本地种子目录，
跨 PT 站点匹配同内容种子（pieces_hash / HDArea info_hash / Jackett 三通道），自动添加到
qBittorrent / Transmission 做种。原生 exe、GPUI 图形界面、Windows 托盘常驻，不依赖 Python 运行时。

## 下载与运行

Release 附两个 exe，放同一目录。当前版本：[v0.2.11](https://github.com/schalkiii/reseedhound-rs/releases/tag/v0.2.11)。0.2.11 增加阶段2 站点 API 自适应限速；0.2.8 / 0.2.9 未单独发 release，包含在 0.2.10 中。

```
reseedhound-gui.exe    # GUI（无配置时进首启向导）
reseedhound.exe        # CLI（无参数 = 启动 GUI）
```

`config.yaml` / `sites.yaml` 放 exe 同目录（模板见 `crates/sh-app/assets/*.example.yaml`，
或首启向导自动生成）。文件日志 `logs/reseed.log`（凭据脱敏 + 按轮次裁剪）。

站点凭据：普通站填 `Passkey`；HDArea 这类 API 站 `Passkey` 可以留空，凭据填 `API Key`。
设置页会同时显示两列，首启向导也能填 API Key。

## GUI 常驻行为

- 同一时间只允许一个 GUI 实例；重复双击 exe 会唤醒已有窗口，不会再起一套调度器。
- 点窗口右上角关闭只收进系统托盘，后台调度继续；首次关闭会弹一次系统托盘提示，
  之后不再重复（标记文件 `data/.tray-hint-shown`）。右键托盘图标可“打开仪表盘 / 立即辅种 / 退出”。
- 托盘“退出”和仪表盘底部“退出”才会真正结束进程。
- 每轮辅种摘要写入 `data/cache.db` 的 `run_history`（最近 200 轮）；仪表盘顶部显示最近 3 条，
  “历史”页可看最近 20 条的开始时间、触发方式、模式、数量与错误摘要。
- 日志面板支持关键字过滤、暂停/恢复自动跟随、清空当前显示、导出当前视图到
  `logs/gui-log-时间戳.txt`。清空和导出都只影响面板，不删也不改 `logs/reseed.log`；
  导出遇到同名文件自动加 `-2`、`-3` 后缀，不会覆盖旧文件。

## CLI 命令面

```
reseedhound --version       # 打印版本号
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

产物：Windows 本机在 `Z:\rust_target\release\reseedhound.exe` + `Z:\rust_target\release\reseedhound-gui.exe`（用户级 Cargo 配置）；其他平台在 `target/release/` 下。
GUI 基于 gpui 0.2（DirectX 渲染），仅支持 Windows。release 构建需要 `fxc.exe`（Windows SDK
自带），没有 SDK 时设置 `GPUI_FXC_PATH` 指向已有的 fxc。`assets/app.rc` 是资源模板，
`build.rs` 会用 `Cargo.toml` 的版本号替换 `VERSIONINFO` 占位符，再把图标和版本信息嵌入 exe；
改版本只改 `Cargo.toml`。GNU 工具链需要 `windres.exe`，MSVC 工具链需要 `rc.exe`。

## 测试与门禁

```
cargo fmt --all -- --check                    # 格式
cargo test --workspace                        # 216 个测试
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

- [docs/README.md](docs/README.md) — 文档索引、当前权威与历史快照的边界（先看这份）
- [docs/ROADMAP-2026-12-04.md](docs/ROADMAP-2026-12-04.md) — 当前后续开发路线
- [docs/PERF-2026-12-09-stage2-negative-cache.md](docs/PERF-2026-12-09-stage2-negative-cache.md) — 阶段2 负缓存、0.2.10 配置调整与生产轮
- [docs/FIX-2026-12-12-429-throttle.md](docs/FIX-2026-12-12-429-throttle.md) — 阶段2 429 日志规律与自适应限速
- [docs/FIX-2026-12-09-qb-visibility.md](docs/FIX-2026-12-09-qb-visibility.md) — qB 批量添加后的可见性对账
- [docs/RELEASE.md](docs/RELEASE.md) — 本机出 release 包的步骤与产物标记
- [docs/PYTHON-INDEX.md](docs/PYTHON-INDEX.md) — Python 版行为规格基线

历史审计、性能、配置修复和 GUI 适配记录统一收在 [docs/README.md](docs/README.md) 的“历史快照”一节。
