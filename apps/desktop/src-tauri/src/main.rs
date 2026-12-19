#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(target_os = "android"))]
fn main() {
    #[cfg(windows)]
    if miryn_desktop_lib::service_status::supervise_autostart() {
        return;
    }
    miryn_desktop_lib::run()
}
