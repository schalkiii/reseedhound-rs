fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    // Windows 可执行文件图标：资源由 windres（GNU 目标）或 rc.exe（MSVC 目标）编译后链接进 exe。
    embed_resource::compile("assets/app.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("嵌入应用图标失败");
}
