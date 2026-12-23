fn main() {
    println!("cargo:rerun-if-changed=assets/photolite-app-icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").map_or(false, |target| target == "windows") {
        let mut resources = winres::WindowsResource::new();
        resources.set_icon("assets/photolite-app-icon.ico");
        resources.set("FileDescription", "PhotoLite Viewer");
        resources.set("ProductName", "PhotoLite Viewer");
        resources
            .compile()
            .expect("failed to embed the PhotoLite application icon");
    }
}
