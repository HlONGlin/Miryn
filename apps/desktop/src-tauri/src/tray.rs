use std::time::Duration;

use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    App, AppHandle, Manager,
};

use crate::state::AppState;

const SHOW: &str = "show-main";
const HIDE: &str = "hide-main";
const EXIT: &str = "quit";

pub fn install(app: &App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, SHOW, "显示主窗口", true, None::<&str>)?;
    let hide = MenuItem::with_id(app, HIDE, "隐藏到托盘", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, EXIT, "退出 Miryn", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &hide, &exit])?;
    TrayIconBuilder::with_id("miryn")
        .icon(Image::from_bytes(include_bytes!("../icons/32x32.png"))?)
        .tooltip("Miryn")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            SHOW => restore(app),
            HIDE => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            EXIT => {
                if !app.state::<AppState>().begin_shutdown() {
                    return;
                }
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app.state::<AppState>();
                    if tokio::time::timeout(Duration::from_secs(2), state.shutdown())
                        .await
                        .is_err()
                    {
                        tracing::warn!("Miryn shutdown timed out");
                        state.release_instance();
                    }
                    app.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                restore(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

pub(crate) fn restore(app: &AppHandle) {
    if miryn_media::desktop_state::is_desktop_locked() {
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}
