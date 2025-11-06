//! Slint Gamepad Tool 构建配置
//! 
//! 这个文件配置Slint编译设置和资源打包

fn main() {
    slint_build::compile("ui/main.slint").expect("Slint UI编译失败");
    
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=src/ui/");
}