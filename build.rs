fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=packaging/win/telsiz.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("packaging/win/telsiz.ico");
        r.set("ProductName", "Telsiz");
        r.set("FileDescription", "Telsiz");
        if let Err(e) = r.compile() {
            println!("cargo:warning=simge eklenemedi: {e}");
        }
    }
}
