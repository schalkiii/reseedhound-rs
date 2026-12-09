# 出 Release 包

面向本机（Windows）的发布流程。CI 也会跑同样的三步，但产物只留在 runner 上，不自动发布。

## 前置

- Rust 1.100.0（与 `.github/workflows/ci.yml` 的 `RUSTUP_TOOLCHAIN` 一致）
- 本机默认工具链是 `stable-x86_64-pc-windows-gnu`：`C:\Program Files\coreutils\bin\link.exe`
  会抢占 MSVC 的链接器，走 MSVC 会报 `link: extra operand`，所以本地只能 GNU
- `fxc.exe`（Windows SDK 自带）。本机没有 SDK，用 `GPUI_FXC_PATH` 指向现成的一份：
  `D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe`
- GNU 工具链嵌入 exe 图标需要 `windres.exe`（本机在
  `C:\CommonTools\scoop\apps\mingw\current\bin\windres.exe`）；MSVC 工具链则需要 `rc.exe`

## 步骤

```powershell
cd D:\workspace\reseedhound-rs
# Windows 本机 target 已由用户级 Cargo 配置指向 Z:\rust_target，无需再设 CARGO_TARGET_DIR
# 其他机器/CI 使用默认 target；临时覆盖时才设置 CARGO_TARGET_DIR
$env:GPUI_FXC_PATH = 'D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe'

cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace --locked
```

## 产物与标记

- Windows 本机：`Z:\rust_target\release\reseedhound.exe`、`reseedhound-gui.exe`；其他平台默认在 `target\release\`；临时设置过 `CARGO_TARGET_DIR` 时，产物在对应目录的 `release\` 下
- 复制到 `deploy\`（与 `config.yaml` / `sites.yaml` 同目录），覆盖旧 exe
- 写 `deploy\BUILD-INFO.txt`：commit、构建时间、rustc 版本、fxc 路径、测试数、两个 exe 的
  大小与 sha256。`deploy/` 不入库，这份文件是判断「部署的 exe 对应哪次提交」的唯一依据
- 快速自检：`deploy\reseedhound.exe reseed --dry-run --site __none__ --no-feishu` 会只跑阶段 1，
  应打印扫描总数并正常退出
- GUI 快速自检（不要直接启动 deploy 里的生产配置）：把 `deploy\reseedhound-gui.exe` 复制到
  一个有安全 `config.yaml`（`scheduler.enabled: false`）的临时目录，启动后确认窗口、托盘图标、
  日志跟随；点 X 应收进托盘且进程仍在；再双击 exe 应恢复窗口；托盘/仪表盘“退出”应结束进程

## 发布

```powershell
git tag v0.2.x
git push origin v0.2.x
gh release create v0.2.x --title "v0.2.x" --notes "..." `
  deploy/reseedhound.exe deploy/reseedhound-gui.exe
```

exe 不进仓库，只作为 release 附件上传。
