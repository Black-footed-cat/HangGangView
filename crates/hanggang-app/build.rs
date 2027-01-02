#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let version = env!("CARGO_PKG_VERSION");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "HangGangView")
        .set("FileDescription", "HangGangView")
        .set("OriginalFilename", "HangGangView.exe")
        .set("InternalName", "HangGangView")
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .compile()
        .expect("failed to embed HangGangView Windows resources");
}

#[cfg(not(windows))]
fn main() {}
