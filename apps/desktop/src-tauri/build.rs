fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        // CPAL's Oboe archive contains C++ code. Link its runtime into the APK
        // library and catch missing symbols at link time rather than at launch.
        println!("cargo:rustc-link-arg-cdylib=-Wl,--start-group,-lc++_static,-lc++abi,--end-group");
        println!("cargo:rustc-link-arg-cdylib=-Wl,--no-undefined");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Give the Windows WebView2/Tauri main thread 4 MiB stack reserve (default 1 MiB).
        println!("cargo:rustc-link-arg-bin=miryn-desktop=/STACK:4194304");
    }
    tauri_build::build()
}
