//! 把程序图标（resources/app.ico）嵌进可执行文件。
//!
//! Windows 给一个程序找图标时看的是 exe 的资源段：资源管理器里的文件图标、快捷方式，以及
//! 窗口没有自己设大图标时任务栏的退路，用的都是它。这里只往资源里加一项图标，不生成清单。
//! 图标编号用 1：资源里编号最小的那个就是程序图标。

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=resources/app.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // 图标写成绝对路径，资源编译器就不依赖它当时的工作目录。分隔符用正斜杠：
    // 资源脚本里引号内的反斜杠是转义字符。
    let icon = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("app.ico")
        .to_string_lossy()
        .replace('\\', "/");
    let rc = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("app.rc");
    std::fs::write(&rc, format!("1 ICON \"{icon}\"\n")).unwrap();
    // 嵌入失败就让构建失败：别悄悄发出一个顶着通用图标的程序。
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
