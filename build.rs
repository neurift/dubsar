//! Icon and version of the Windows program.
fn main() {
    println!("cargo:rerun-if-changed=assets/dubsar.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/dubsar.ico");
        r.set("FileDescription", "Dubsar");
        r.set("ProductName", "Dubsar");
        if let Err(e) = r.compile() {
            println!("cargo:warning=no icon: {e}");
        }
    }
}
