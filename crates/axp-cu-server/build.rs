fn main() {
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=axp-cu-server.rc");
        println!("cargo:rerun-if-changed=axp-cu-server.manifest");
        embed_resource::compile("axp-cu-server.rc", embed_resource::NONE);
    }
}
