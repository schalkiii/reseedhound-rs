use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");

    // 资源脚本带版本号占位符；在 OUT_DIR 生成后再编译，版本只从 Cargo.toml 取，
    // 避免发版时 app.rc 与 Cargo.toml 各写一份版本号。
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("缺少 CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("缺少 OUT_DIR"));
    let version = env::var("CARGO_PKG_VERSION").expect("缺少 CARGO_PKG_VERSION");
    let version_comma = version
        .split('.')
        .map(|part| part.parse::<u16>().unwrap_or(0))
        .chain(std::iter::repeat(0))
        .take(4)
        .map(|part| part.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let icon_path = manifest_dir
        .join("assets/app.ico")
        .display()
        .to_string()
        .replace('\\', "/");

    let template = fs::read_to_string(manifest_dir.join("assets/app.rc"))
        .expect("读取资源脚本 assets/app.rc 失败");
    let resource = template
        .replace("@VERSION_COMMA@", &version_comma)
        .replace("@VERSION@", &version)
        .replace("@ICON@", &icon_path);
    let generated = out_dir.join("app.rc");
    fs::write(&generated, resource).expect("写入生成的资源脚本失败");

    // Windows 可执行文件图标和版本信息：由 windres（GNU 目标）或 rc.exe（MSVC 目标）
    // 编译后链接进 exe。
    embed_resource::compile(&generated, embed_resource::NONE)
        .manifest_optional()
        .expect("嵌入应用图标与版本信息失败");
}
