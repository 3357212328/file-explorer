fn main() {
    #[cfg(windows)]
    embed_resource::compile("assets/app.rc", embed_resource::NONE);
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
}
