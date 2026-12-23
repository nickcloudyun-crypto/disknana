// 构建期嵌入 Windows 资源：exe 图标（资源管理器/任务栏显示）。
// 用 embed-resource；gnu 工具链需要 windres（见 README「构建」一节）。
// 找不到资源编译器时只警告、不失败——产出无图标的 exe 也能正常工作。
fn main() {
    #[cfg(windows)]
    if let Err(e) = embed_resource::compile("assets/logo.rc", embed_resource::NONE)
        .manifest_required()
    {
        println!("cargo:warning=skip exe icon resource: {e}");
    }
}
