fn main() {
    slint_build::compile("ui/main.slint").unwrap();
    embed_resource::compile("assets/app-icon.rc", embed_resource::NONE);
}
