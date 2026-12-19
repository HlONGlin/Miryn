#[cfg(target_os = "android")]
mod android;
mod app_meta;
mod approval;
mod bridge;
mod client_lock;
mod commands;
mod mesh_wizard;
mod remote;
#[cfg(not(target_os = "android"))]
mod single_instance;
#[cfg(windows)]
pub mod service_status;
mod state;
#[cfg(not(target_os = "android"))]
mod tray;
mod tunnel;

#[cfg(not(target_os = "android"))]
use anyhow::Context;
use std::sync::Mutex;
use tauri::Manager;
#[cfg(not(target_os = "android"))]
use tauri::{
    image::Image, Emitter, PhysicalPosition, PhysicalSize, WebviewWindow, WebviewWindowBuilder,
};
#[cfg(not(target_os = "android"))]
use tauri_plugin_deep_link::DeepLinkExt;

#[derive(Default)]
pub struct PendingLink(Mutex<Option<String>>);

#[tauri::command]
fn take_instant_link(state: tauri::State<'_, PendingLink>) -> Option<String> {
    state.0.lock().ok()?.take()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn fit_initial_window(window: &WebviewWindow) {
    let (Ok(Some(monitor)), Ok(size)) = (window.current_monitor(), window.outer_size()) else {
        return;
    };
    let work = monitor.work_area();
    if size.width <= work.size.width && size.height <= work.size.height {
        return;
    }
    if let Some(config) = window
        .app_handle()
        .config()
        .app
        .windows
        .iter()
        .find(|config| config.label == window.label())
    {
        let scale = monitor.scale_factor();
        let min_width = (config.min_width.unwrap_or_default() * scale).round() as u32;
        let min_height = (config.min_height.unwrap_or_default() * scale).round() as u32;
        if min_width > work.size.width || min_height > work.size.height {
            let _ = window.set_min_size(Some(PhysicalSize::new(
                min_width.min(work.size.width),
                min_height.min(work.size.height),
            )));
        }
    }
    let width = size.width.min(work.size.width);
    let height = size.height.min(work.size.height);
    if window.set_size(PhysicalSize::new(width, height)).is_ok() {
        let _ = window.set_position(PhysicalPosition::new(
            work.position.x + ((work.size.width - width) / 2) as i32,
            work.position.y + ((work.size.height - height) / 2) as i32,
        ));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    miryn_media::input::enable_dpi_awareness();
    let _ = tracing_subscriber::fmt::try_init();
    let builder = tauri::Builder::default().manage(commands::TransferRegistry::default());
    #[cfg(not(target_os = "android"))]
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let link = std::env::args()
                .skip(1)
                .find(|arg| single_instance::is_instant_link(arg));
            let Some(mut instance) = single_instance::Instance::claim(&data_dir, link.as_deref())?
            else {
                app.handle().exit(0);
                return Ok(());
            };
            app.manage(PendingLink(Mutex::new(link)));
            #[cfg(any(windows, target_os = "linux"))]
            if let Err(error) = app.deep_link().register_all() {
                tracing::debug!(%error, "could not register the Miryn link handler");
            }
            let config = app.config().app.windows.first().context("缺少主窗口配置")?;
            let window = WebviewWindowBuilder::from_config(app, config)?
                .visible(false)
                .build()?;
            fit_initial_window(&window);
            if let Ok(icon) = Image::from_bytes(include_bytes!("../icons/128x128.png")) {
                let _ = window.set_icon(icon);
            }
            let handle = app.handle().clone();
            instance.start(move |link| {
                if miryn_media::desktop_state::is_desktop_locked() {
                    return true;
                }
                if let Some(link) = link {
                    if let Ok(mut pending) = handle.state::<PendingLink>().0.lock() {
                        *pending = Some(link);
                    }
                    let _ = handle.emit("instant-link", ());
                }
                let window_handle = handle.clone();
                handle
                    .run_on_main_thread(move || tray::restore(&window_handle))
                    .is_ok()
            });
            app.manage(state::AppState::new(
                &data_dir,
                app.handle().clone(),
                instance,
            )?);
            #[cfg(windows)]
            tauri::async_runtime::spawn(commands::watch_desktop_lock(app.handle().clone()));
            tray::install(app)?;
            let started_by_autostart = std::env::args()
                .skip(1)
                .any(|arg| arg == "--autostart");
            if !started_by_autostart && !miryn_media::desktop_state::is_desktop_locked() {
                window.show()?;
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let app_state = handle.state::<state::AppState>();
                app_state.watch_external_channels().await;
            });
            #[cfg(windows)]
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let app_state = handle.state::<state::AppState>();
                    app_state.watch_service_approvals().await;
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "pip" && matches!(event, tauri::WindowEvent::Destroyed) {
                let app = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    if app.get_webview_window("pip").is_none() {
                        commands::remove_frame_subscription(
                            &app.state::<state::AppState>(),
                            "pip",
                            None,
                        )
                        .await;
                    }
                });
            }
            if window.label() == "desktop" && matches!(event, tauri::WindowEvent::Destroyed) {
                let app = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    if app.get_webview_window("desktop").is_none() {
                        commands::handle_desktop_window_destroyed(
                            &app,
                            &app.state::<state::AppState>(),
                        )
                        .await;
                    }
                });
            }
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if window.hide().is_ok() {
                        api.prevent_close();
                    }
                }
            }
        });
    #[cfg(target_os = "android")]
    let builder = builder.setup(|app| {
        let data_dir = app.path().app_data_dir()?;
        app.manage(PendingLink::default());
        app.manage(state::AppState::new(&data_dir, app.handle().clone())?);
        android::setup(app.handle().clone());
        let handle = app.handle().clone();
        tauri::async_runtime::spawn(async move {
            handle
                .state::<state::AppState>()
                .watch_external_channels()
                .await;
        });
        Ok(())
    });
    builder
        .invoke_handler(tauri::generate_handler![
            commands::get_bootstrap_state,
            app_meta::get_app_version_info,
            app_meta::get_autostart_status,
            app_meta::set_autostart_enabled,
            app_meta::check_app_update,
            app_meta::open_external_url,
            #[cfg(target_os = "android")]
            android::android_control_status,
            #[cfg(target_os = "android")]
            android::android_launch_mesh_app,
            #[cfg(target_os = "android")]
            android::android_capture_permission,
            #[cfg(target_os = "android")]
            android::android_accessibility_settings,
            #[cfg(target_os = "android")]
            android::android_orientation,
            #[cfg(target_os = "android")]
            android::android_system_bars,
            #[cfg(target_os = "android")]
            android::android_fullscreen,
            commands::list_devices,
            take_instant_link,
            commands::set_connection_config,
            commands::set_fixed_password,
            commands::remove_saved_device,
            commands::set_host_enabled,
            commands::set_lock_on_connect,
            commands::get_host_input_diagnostics,
            commands::reset_host_input_diagnostics,
            #[cfg(windows)]
            commands::restart_as_administrator,
            commands::get_remote_session_lock_status,
            commands::unlock_remote_session,
            commands::reject_remote_session,
            commands::refresh_temp_password,
            commands::pending_incoming_connections,
            commands::respond_incoming_connection,
            commands::bridge_preflight,
            commands::start_public_room,
            commands::stop_public_room,
            commands::rotate_public_room,
            commands::save_easytier_pool,
            commands::test_easytier_pool,
            commands::discover_easytier_nodes,
            commands::import_wireguard_conf,
            commands::probe_mesh_ecosystem,
            commands::pick_wireguard_conf,
            commands::validate_wireguard_conf,
            commands::set_mesh_provider_enabled,
            commands::set_preferences,
            commands::send_wol,
            commands::send_wol_manual,
            commands::set_saved_device_mac,
            commands::start_desktop_session,
            commands::get_lock_state,
            commands::lock_app,
            commands::unlock_app,
            commands::set_lock_pin,
            commands::clear_lock_pin,
            commands::set_auto_lock_minutes,
            commands::list_tunnel_rules,
            commands::add_tunnel_rule,
            commands::remove_tunnel_rule,
            commands::start_socks5_proxy,
            commands::stop_socks5_proxy,
            commands::get_socks5_status,
            #[cfg(not(target_os = "android"))]
            commands::open_pip_window,
            #[cfg(not(target_os = "android"))]
            commands::close_pip_window,
            #[cfg(not(target_os = "android"))]
            commands::open_desktop_window,
            #[cfg(not(target_os = "android"))]
            commands::close_desktop_window,
            #[cfg(not(target_os = "android"))]
            commands::focus_desktop_window,
            #[cfg(not(target_os = "android"))]
            commands::focus_main_window,
            #[cfg(not(target_os = "android"))]
            commands::get_desktop_window_session,
            commands::update_desktop_options,
            commands::get_desktop_telemetry,
            commands::get_desktop_input_diagnostics,
            commands::get_desktop_frame,
            commands::subscribe_desktop_frames,
            commands::unsubscribe_desktop_frames,
            commands::set_desktop_codec,
            commands::request_desktop_keyframe,
            commands::send_desktop_input,
            commands::set_audio_enabled,
            commands::set_mic_enabled,
            commands::send_file_transfer,
            commands::send_file_from_disk,
            commands::pick_upload_file,
            commands::cancel_file_transfer,
            #[cfg(not(target_os = "android"))]
            commands::pick_upload_files,
            #[cfg(target_os = "android")]
            commands::discard_upload_file,
            commands::get_file_transfer_dir,
            commands::set_file_transfer_dir,
            commands::pick_file_transfer_dir,
            commands::open_file_transfer_dir,
            commands::list_remote_files,
            commands::download_remote_file,
            commands::send_remote_clipboard,
            commands::get_remote_displays,
            commands::select_remote_display,
            commands::set_virtual_resolution,
            commands::clear_virtual_resolution,
            commands::enable_wireless_display,
            commands::disable_wireless_display,
            commands::read_local_clipboard,
            commands::write_local_clipboard,
            commands::stop_desktop_session,
            commands::ssh_open,
            commands::ssh_write,
            commands::ssh_resize,
            commands::ssh_close,
            #[cfg(not(target_os = "android"))]
            commands::window_minimize,
            #[cfg(not(target_os = "android"))]
            commands::window_toggle_maximize,
            #[cfg(not(target_os = "android"))]
            commands::window_close,
            #[cfg(not(target_os = "android"))]
            commands::window_fullscreen,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Miryn")
        .run(|_app, _event| {
            #[cfg(target_os = "android")]
            if matches!(_event, tauri::RunEvent::Exit) {
                let _ = android::set_capture(false);
                if let Some(state) = _app.try_state::<state::AppState>() {
                    tauri::async_runtime::block_on(async {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            state.shutdown(),
                        )
                        .await;
                    });
                }
            }
        });
}
