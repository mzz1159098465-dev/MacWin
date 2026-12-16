use std::path::Path;

fn main() {
    let icon = "assets/MacWin.res";
    println!("cargo:rerun-if-changed={icon}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory");
        let resource = Path::new(&manifest).join(icon);
        println!("cargo:rustc-link-arg-bin=macwin={}", resource.display());
    }
}
