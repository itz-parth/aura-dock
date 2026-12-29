fn main() {
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/pill.slint");
    println!("cargo:rerun-if-changed=ui/now_playing.slint");
    println!("cargo:rerun-if-changed=ui/search.slint");
    println!("cargo:rerun-if-changed=ui/queue.slint");
    println!("cargo:rerun-if-changed=ui/settings.slint");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");

    slint_build::compile("ui/main.slint").expect("Failed to compile Slint UI");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set_manifest_file("assets/app.manifest");
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
        res.set("ProductName", "Aura-Dock");
        res.set(
            "FileDescription",
            "Lightweight Windows 11 YouTube Music taskbar flyout widget",
        );
        res.set("InternalName", "aura-dock");
        res.set("OriginalFilename", "aura-dock.exe");
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.set("LegalCopyright", "Copyright (c) Aura-Dock Contributors");
        res.compile().expect("Failed to compile Windows resources");
    }
}
