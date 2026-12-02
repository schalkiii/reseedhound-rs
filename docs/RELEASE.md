# 出 Release 包

面向本机（Windows）的发布流程。CI 也会跑同样的三步，但产物只留在 runner 上，不自动发布。

## 前置

- Rust 1.100.0（与 `.github/workflows/ci.yml` 的 `RUSTUP_TOOLCHAIN` 一致）
- 本机默认工具链是 `stable-x86_64-pc-windows-gnu`：`C:\Program Files\coreutils\bin\link.exe`
  会抢占 MSVC 的链接器，走 MSVC 会报 `link: extra operand`，所以本地只能 GNU
- `fxc.exe`（Windows SDK 自带）。本机没有 SDK，用 `GPUI_FXC_PATH` 指向现成的一份：
  `D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe`

## 步骤

```powershell
cd D:\workspace\reseedhound-rs
$env:CARGO_TARGET_DIR = 'C:\cargo-target\reseedhound-rs'   # D 盘空间不足，产物放 C 盘
$env:GPUI_FXC_PATH = 'D:\workspace\sdk-fxc\cpp\c\bin\10.0.26100.0\x64\fxc.exe'

cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace --locked
```

## 产物与标记

- `C:\cargo-target\reseedhound-rs\release\reseedhound.exe`、`reseedhound-gui.exe`
- 复制到 `deploy\`（与 `config.yaml` / `sites.yaml` 同目录），覆盖旧 exe
- 写 `deploy\BUILD-INFO.txt`：commit、构建时间、rustc 版本、fxc 路径、测试数、两个 exe 的
  大小与 sha256。`deploy/` 不入库，这份文件是判断「部署的 exe 对应哪次提交」的唯一依据
- 快速自检：`deploy\reseedhound.exe reseed --dry-run --site __none__ --no-feishu` 会只跑阶段 1，
  应打印扫描总数并正常退出

## 发布

```powershell
git tag v0.2.x
git push origin v0.2.x
gh release create v0.2.x --title "v0.2.x" --notes "..." `
  deploy/reseedhound.exe deploy/reseedhound-gui.exe
```

exe 不进仓库，只作为 release 附件上传。
