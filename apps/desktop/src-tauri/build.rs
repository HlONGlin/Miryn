fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        // CPAL's Oboe archive contains C++ code. Link its runtime into the APK
        // library and catch missing symbols at link time rather than at launch.
        println!("cargo:rustc-link-arg-cdylib=-Wl,--start-group,-lc++_static,-lc++abi,--end-group");
        println!("cargo:rustc-link-arg-cdylib=-Wl,--no-undefined");
    }
    tauri_build::build()
}
