use crate::{
    approval::ApprovalRequest,
    bridge::{self, ConnectOptions, PreflightResult},
    client_lock::LockState,
    remote::{desktop_event, desktop_frame_packet, RemoteDesktop},
    state::{
        ActiveDesktop, AppState, DesktopSession, MeshStatus, NodeInfo, PoolPeerProbe, Prefs,
        PtyHandle, PublicRoomState, RoomMode, SavedDeviceRecord, SavedEcoSwitches, UiDevice,
    },
    tunnel::{Socks5Status, TunnelRuleInfo},
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use miryn_host::{
    connection::RemoteConnection,
    session::RemoteInputDiagnosticsSnapshot,
    file::{self, send_file, FileReceipt, MAX_FILE_BYTES},
    protocol::{
        ClientDesktopMsg, DesktopOptions, DisplayInfo, QuicIo, RemoteFileEntry, STREAM_TAG_FILE,
        STREAM_TAG_FILE_DOWNLOAD, STREAM_TAG_FILE_LIST, STREAM_TAG_SSH,
    },
    session::RemoteSessionLockStatus,
};
use miryn_media::{
    capture::{create_capturer, mock::MockCapturer},
    encoder::{EncoderProber, MockEncoder, SoftwareFallbackEncoder, VideoEncoder},
    vdd::VddController,
    wol::{parse_broadcast_address, send_wol_packet},
    MediaEngine, ScreenCapturer,
};
use miryn_proto::{
    format_device_id, read_frame, write_frame, InputEvent, LatencyBreakdown, MeshKind,
    PlatformKind, QualityMode, SshTunnelMessage, VddAction, VideoCodec,
};
use miryn_ssh::{PtySession, SshClientTunnel};
use serde::Serialize;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tauri::{
    ipc::{Channel, InvokeResponseBody, Response},
    AppHandle, Emitter, Manager, State, WebviewWindow,
};
#[cfg(not(target_os = "android"))]
use tauri::{WebviewUrl, WebviewWindowBuilder};
#[cfg(not(target_os = "android"))]
use tauri_plugin_dialog::DialogExt;
use tokio::{
    io::{self, AsyncWriteExt},
    sync::{mpsc, Mutex},
    time::timeout,
};
use uuid::Uuid;

type Ipc<T> = std::result::Result<T, String>;

fn display_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

async fn require_unlocked(state: &AppState) -> Ipc<()> {
    if state.is_locked().await {
        return Err("系统桌面或应用已锁定，请先解锁".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn get_lock_state(state: State<'_, AppState>) -> Ipc<LockState> {
    let _transition = state.lock_transition.lock().await;
    let mut status = state.client_lock.status().await;
    status.locked |= state.is_locked().await;
    Ok(status)
}

#[tauri::command]
pub async fn lock_app(_app: AppHandle, state: State<'_, AppState>) -> Ipc<LockState> {
    let _transition = state.lock_transition.lock().await;
    let locked = state.client_lock.lock().await.map_err(display_error)?;
    suspend_desktop(&_app, &state, &locked).await;
    Ok(locked)
}

async fn suspend_desktop(_app: &AppHandle, state: &AppState, locked: &LockState) {
    state.approvals.dismiss_all();
    _app.state::<TransferRegistry>().cancel_all();
    let _ = _app.emit("app-lock-changed", locked);
    #[cfg(not(target_os = "android"))]
    {
        if let Some(window) = _app.get_webview_window("pip") {
            let _ = window.hide();
            let _ = window.close();
        }
        *state.desktop_window_session.lock().await = None;
        if let Some(window) = _app.get_webview_window("desktop") {
            let _ = window.hide();
            let _ = window.close();
        }
    }
    match state.desktop.lock().await.as_mut() {
        Some(ActiveDesktop::Local(local)) => local.channels.clear(),
        Some(ActiveDesktop::Remote(remote)) => {
            remote.clear_frame_subscriptions();
            remote.pause_for_lock().await;
        }
        None => {}
    }
}

#[cfg(windows)]
pub(crate) async fn watch_desktop_lock(app: AppHandle) {
    let state = app.state::<AppState>();
    let _ = state.until_shutdown(monitor_lock(&app, &state)).await;
}

#[cfg(windows)]
async fn monitor_lock(app: &AppHandle, state: &AppState) -> Result<()> {
    use std::sync::atomic::Ordering;
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let locked = miryn_media::desktop_state::is_desktop_locked();
        if locked == state.system_locked.load(Ordering::Acquire) {
            continue;
        }
        let _transition = state.lock_transition.lock().await;
        if locked {
            state.system_locked.store(true, Ordering::Release);
            let mut status = state.client_lock.status().await;
            if status.has_pin {
                let _ = state.client_lock.lock().await;
            }
            status.locked = true;
            suspend_desktop(app, state, &status).await;
        } else {
            let status = state.client_lock.status().await;
            let mut desktop = state.desktop.lock().await;
            if miryn_media::desktop_state::is_desktop_locked() {
                continue;
            }
            state.system_locked.store(false, Ordering::Release);
            if !status.locked {
                if let Some(ActiveDesktop::Remote(remote)) = desktop.as_mut() {
                    remote.resume_after_unlock(app).await;
                }
            }
            let _ = app.emit("app-lock-changed", status);
        }
    }
}

#[tauri::command]
pub async fn unlock_app(app: AppHandle, state: State<'_, AppState>, pin: String) -> Ipc<bool> {
    let _transition = state.lock_transition.lock().await;
    let mut desktop = state.desktop.lock().await;
    if state.system_locked.load(std::sync::atomic::Ordering::Acquire)
        || miryn_media::desktop_state::is_desktop_locked() {
        return Ok(false);
    }
    let unlocked = state.client_lock.unlock(pin).await.map_err(display_error)?;
    if unlocked {
        if miryn_media::desktop_state::is_desktop_locked() {
            let _ = state.client_lock.lock().await;
            return Ok(false);
        }
        let _ = app.emit("app-lock-changed", state.client_lock.status().await);
        if let Some(ActiveDesktop::Remote(remote)) = desktop.as_mut() {
            remote.resume_after_unlock(&app).await;
        }
    }
    Ok(unlocked)
}

#[tauri::command]
pub async fn set_lock_pin(
    state: State<'_, AppState>,
    pin: String,
    current_pin: Option<String>,
    auto_lock_minutes: Option<u32>,
) -> Ipc<LockState> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .client_lock
        .set_pin(pin, current_pin, auto_lock_minutes)
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn clear_lock_pin(state: State<'_, AppState>, pin: String) -> Ipc<LockState> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .client_lock
        .clear_pin(pin)
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn set_auto_lock_minutes(state: State<'_, AppState>, minutes: u32) -> Ipc<LockState> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .client_lock
        .set_auto_lock_minutes(minutes)
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn list_tunnel_rules(state: State<'_, AppState>) -> Ipc<Vec<TunnelRuleInfo>> {
    require_unlocked(&state).await?;
    Ok(state.tunnels.lock().await.list_rules())
}

#[tauri::command]
pub async fn add_tunnel_rule(
    state: State<'_, AppState>,
    local_port: u16,
    target_host: String,
    target_port: u16,
) -> Ipc<TunnelRuleInfo> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(async {
            let connection = state.tunnel_connection().await?;
            state
                .tunnels
                .lock()
                .await
                .add_rule(connection, local_port, target_host, target_port)
                .await
        })
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn remove_tunnel_rule(
    state: State<'_, AppState>,
    id: String,
) -> Ipc<Vec<TunnelRuleInfo>> {
    require_unlocked(&state).await?;
    Ok(state.tunnels.lock().await.remove_rule(&id).await)
}

#[tauri::command]
pub async fn start_socks5_proxy(state: State<'_, AppState>, port: u16) -> Ipc<Socks5Status> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(async {
            let connection = state.tunnel_connection().await?;
            state
                .tunnels
                .lock()
                .await
                .start_socks(connection, port)
                .await
        })
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn stop_socks5_proxy(state: State<'_, AppState>) -> Ipc<Socks5Status> {
    require_unlocked(&state).await?;
    Ok(state.tunnels.lock().await.stop_socks().await)
}

#[tauri::command]
pub async fn get_socks5_status(state: State<'_, AppState>) -> Ipc<Socks5Status> {
    Ok(state.tunnels.lock().await.socks_status())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    local_device_code: String,
    platform: PlatformKind,
    devices: Vec<UiDevice>,
    saved_devices: Vec<SavedDeviceRecord>,
    last_room_engine: Option<String>,
    mesh_status: MeshStatus,
    eco_switches: SavedEcoSwitches,
    prefs: Prefs,
    node_info: Option<NodeInfo>,
    server_url: Option<String>,
    server_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_token: Option<String>,
    host_enabled: bool,
    lock_on_connect: bool,
    host_running: bool,
    host_quic_port: Option<u16>,
    host_certificate_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temp_password: Option<String>,
    has_fixed_password: bool,
    easytier_ready: bool,
    share_code: String,
    lan_peer_count: usize,
    public_room: Option<PublicRoomState>,
    default_public_room_peer: String,
    easytier_node_pool: Vec<String>,
    easytier_pool_url: Option<String>,
}

#[tauri::command]
pub async fn get_bootstrap_state(state: State<'_, AppState>) -> Ipc<Bootstrap> {
    Ok(Box::pin(bootstrap(&state)).await)
}

async fn bootstrap(state: &AppState) -> Bootstrap {
    let devices = state.refresh_devices().await;
    let mesh_status = state.mesh_status.lock().await.clone();
    let node_info = state.node_info.lock().await.clone();
    let config = state.config().await;
    let host_quic_port = state.host_port().await;
    let server_configured = !config.server_url.is_empty();
    let temp_password = state.host_temp_password().await;
    let mut result = Bootstrap {
        local_device_code: format_device_id(&state.local_device_id),
        platform: state.platform,
        devices,
        saved_devices: state.saved_devices().await,
        last_room_engine: config.last_room_engine.clone(),
        easytier_ready: mesh_status.easytier_binary_found,
        mesh_status,
        prefs: config.prefs,
        node_info,
        share_code: bridge::share_code(&state.local_device_id, &config.server_url),
        lan_peer_count: state.lan_peer_count().await,
        public_room: state.public_room().await,
        default_public_room_peer: state.default_public_room_peer(&config).await,
        easytier_node_pool: config.easytier_node_pool,
        easytier_pool_url: config.easytier_pool_url,
        server_url: server_configured.then_some(config.server_url),
        server_configured,
        has_fixed_password: !config.access_key.trim().is_empty(),
        temp_password: Some(temp_password),
        access_key: Some(config.access_key),
        api_token: Some(config.api_token),
        host_enabled: config.host_enabled,
        lock_on_connect: config.lock_on_connect,
        host_running: host_quic_port.is_some(),
        host_quic_port,
        host_certificate_sha256: state.host_certificate_sha256().await,
        eco_switches: config.eco_switches,
    };
    if state.is_locked().await {
        result.temp_password = None;
        result.access_key = None;
        result.api_token = None;
    }
    result
}

#[tauri::command]
pub async fn refresh_temp_password(state: State<'_, AppState>) -> Ipc<String> {
    require_unlocked(&state).await?;
    state.refresh_temp_password().await.map_err(display_error)
}

#[tauri::command]
pub async fn set_fixed_password(state: State<'_, AppState>, password: String) -> Ipc<Bootstrap> {
    let transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .set_fixed_password(&password)
        .await
        .map_err(display_error)?;
    drop(transition);
    Ok(bootstrap(&state).await)
}

#[tauri::command]
pub async fn remove_saved_device(
    state: State<'_, AppState>,
    id: String,
) -> Ipc<Vec<SavedDeviceRecord>> {
    require_unlocked(&state).await?;
    state.remove_saved_device(&id).await.map_err(display_error)
}

#[tauri::command]
pub async fn pending_incoming_connections(state: State<'_, AppState>) -> Ipc<Vec<ApprovalRequest>> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    let mut items = state.approvals.pending();
    #[cfg(windows)]
    if let Ok(service_items) = crate::service_status::get_pending_approvals().await {
        for req in service_items {
            if !items.iter().any(|existing| existing.request_id == req.request_id) {
                items.push(ApprovalRequest {
                    request_id: req.request_id,
                    caller_device_id: req.caller_device_id,
                    caller_name: req.caller_name,
                    route_label: req.route_label,
                });
            }
        }
    }
    Ok(items)
}

#[tauri::command]
pub async fn respond_incoming_connection(
    state: State<'_, AppState>,
    request_id: String,
    accept: bool,
) -> Ipc<()> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    if state.approvals.respond(&request_id, accept) {
        return Ok(());
    }
    #[cfg(windows)]
    if let Ok(true) = crate::service_status::respond_approval(request_id, accept).await {
        return Ok(());
    }
    Err("连接请求已失效".into())
}

#[tauri::command]
pub async fn bridge_preflight(
    state: State<'_, AppState>,
    target_input: String,
    api_token: Option<String>,
    bootstrap_peer: Option<String>,
    saved_device_id: Option<String>,
) -> Ipc<PreflightResult> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(Box::pin(bridge::preflight(
            &state,
            &target_input,
            api_token.as_deref(),
            bootstrap_peer.as_deref(),
            saved_device_id.as_deref(),
        )))
        .await
        .map_err(|error| {
            if error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(reqwest::StatusCode::UNAUTHORIZED)
            {
                return "目标节点要求有效的 API 令牌".into();
            }
            format!("{error:#}")
        })
}

#[tauri::command]
pub async fn start_public_room(
    state: State<'_, AppState>,
    bootstrap_peer: Option<String>,
    mode: Option<RoomMode>,
    override_pool: Option<Vec<String>>,
) -> Ipc<PublicRoomState> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(Box::pin(state.start_public_room(
            bootstrap_peer.as_deref(),
            mode.unwrap_or(RoomMode::Auto),
            false,
            override_pool.as_deref(),
        )))
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn rotate_public_room(state: State<'_, AppState>) -> Ipc<PublicRoomState> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(Box::pin(state.start_public_room(None, RoomMode::Auto, true, None)))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn discover_easytier_nodes(
    state: State<'_, AppState>,
) -> Ipc<miryn_host::easytier_bridge::DiscoveryReport> {
    state
        .until_shutdown(Box::pin(state.discover_easytier_nodes()))
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn save_easytier_pool(
    state: State<'_, AppState>,
    peers: Vec<String>,
    pool_url: Option<String>,
) -> Ipc<()> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .save_easytier_pool(&peers, pool_url.as_deref())
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn test_easytier_pool(
    state: State<'_, AppState>,
    peers: Vec<String>,
    pool_url: Option<String>,
) -> Ipc<Vec<PoolPeerProbe>> {
    state
        .test_easytier_pool(&peers, pool_url.as_deref())
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn stop_public_room(state: State<'_, AppState>) -> Ipc<()> {
    require_unlocked(&state).await?;
    state.stop_public_room().await.map_err(display_error)
}

#[tauri::command]
pub async fn list_devices(state: State<'_, AppState>) -> Ipc<Vec<UiDevice>> {
    Ok(state.refresh_devices().await)
}

#[tauri::command]
pub async fn set_connection_config(
    state: State<'_, AppState>,
    server_url: String,
    access_key: String,
    api_token: String,
) -> Ipc<Bootstrap> {
    let transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .set_connection_config(server_url, access_key, api_token)
        .await
        .map_err(|error| format!("{error:#}"))?;
    drop(transition);
    Ok(bootstrap(&state).await)
}

#[tauri::command]
pub async fn set_host_enabled(state: State<'_, AppState>, enabled: bool) -> Ipc<Bootstrap> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .set_host_enabled(enabled)
        .await
        .map_err(display_error)?;
    #[cfg(target_os = "android")]
    if !enabled {
        let _ = crate::android::set_capture(false);
    }
    Ok(bootstrap(&state).await)
}

#[tauri::command]
pub async fn set_lock_on_connect(state: State<'_, AppState>, enabled: bool) -> Ipc<Bootstrap> {
    require_unlocked(&state).await?;
    state
        .set_lock_on_connect(enabled)
        .await
        .map_err(display_error)?;
    Ok(bootstrap(&state).await)
}

#[tauri::command]
pub async fn get_host_input_diagnostics(
    state: State<'_, AppState>,
) -> Ipc<RemoteInputDiagnosticsSnapshot> {
    require_unlocked(&state).await?;
    Ok(state.input_diagnostics(false).await)
}

#[tauri::command]
pub async fn reset_host_input_diagnostics(
    state: State<'_, AppState>,
) -> Ipc<RemoteInputDiagnosticsSnapshot> {
    require_unlocked(&state).await?;
    Ok(state.input_diagnostics(true).await)
}

#[cfg(windows)]
#[tauri::command]
pub async fn restart_as_administrator(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Ipc<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    if window.label() != "main" || !window.is_focused().map_err(display_error)? {
        return Err("请在本机主窗口操作".into());
    }
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    if miryn_media::input::is_process_elevated() {
        return Err("当前已使用管理员权限".into());
    }
    if state.config().await.host_enabled || state.host_port().await.is_some()
        || state.remote_session_lock_status().await.active_session
        || state.desktop.lock().await.is_some() || !state.pty_sessions.lock().await.is_empty()
    {
        return Err("请先断开会话并关闭本机被控服务，再在本机确认重启".into());
    }

    let exe: Vec<u16> = std::env::current_exe().map_err(display_error)?
        .as_os_str().encode_wide().chain([0]).collect();
    let (reply, result) = tokio::sync::oneshot::channel();
    let owner = window.hwnd().map_err(display_error)?.0 as usize;
    // Use the GUI thread's COM apartment and only this executable with a fixed argument.
    app.run_on_main_thread(move || {
        let accepted = unsafe {
            ShellExecuteW(
                owner as _,
                windows_sys::w!("runas"),
                exe.as_ptr(),
                windows_sys::w!("--wait-for-miryn-exit"),
                std::ptr::null(),
                SW_SHOWNORMAL,
            ) as isize
        };
        let _ = reply.send(accepted);
    }).map_err(display_error)?;
    let code = result.await.map_err(display_error)?;
    if code <= 32 {
        return Err(format!("已取消或未能启动管理员进程（系统返回 {code}），当前进程继续运行"));
    }
    drop(_transition);
    if state.begin_shutdown() {
        if timeout(Duration::from_secs(3), state.shutdown()).await.is_err() {
            state.release_instance();
        }
        app.exit(0);
    }
    Ok(())
}

#[tauri::command]
pub async fn get_remote_session_lock_status(
    state: State<'_, AppState>,
) -> Ipc<RemoteSessionLockStatus> {
    Ok(state.remote_session_lock_status().await)
}

#[tauri::command]
pub async fn unlock_remote_session(
    state: State<'_, AppState>,
    pin: Option<String>,
) -> Ipc<()> {
    if miryn_media::desktop_state::is_desktop_locked() {
        return Err("系统桌面处于锁屏状态，请先在系统锁屏界面本地解锁".into());
    }
    let lock_status = state.client_lock.status().await;
    if lock_status.has_pin {
        let supplied = pin.unwrap_or_default();
        let valid = state
            .client_lock
            .verify(supplied)
            .await
            .map_err(display_error)?;
        if !valid {
            return Err("PIN 不正确，远程控制仍处于锁定状态".into());
        }
    }
    state.unlock_remote_session().await.map_err(display_error)
}

#[tauri::command]
pub async fn reject_remote_session(state: State<'_, AppState>) -> Ipc<()> {
    state.reject_remote_session().await.map_err(display_error)
}

#[tauri::command]
pub async fn import_wireguard_conf(state: State<'_, AppState>, conf_text: String) -> Ipc<usize> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state
        .import_wireguard(&conf_text)
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn set_mesh_provider_enabled(
    state: State<'_, AppState>,
    kind: String,
    enabled: bool,
) -> Ipc<Vec<UiDevice>> {
    let transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    let kind = match kind.to_ascii_lowercase().as_str() {
        "tailscale" => MeshKind::Tailscale,
        "zerotier" => MeshKind::ZeroTier,
        "netbird" => MeshKind::NetBird,
        "wireguard" => MeshKind::WireGuard,
        _ => return Err("未知组网提供方".into()),
    };
    state
        .set_mesh_provider_enabled(kind, enabled)
        .await
        .map_err(display_error)?;
    drop(transition);
    Ok(state.refresh_devices().await)
}

#[tauri::command]
pub async fn set_preferences(state: State<'_, AppState>, prefs: Prefs) -> Ipc<()> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    state.set_preferences(prefs).await.map_err(display_error)
}

#[derive(Serialize)]
pub struct WolStatus {
    sent: bool,
    message: String,
}

#[tauri::command]
pub async fn set_saved_device_mac(
    state: State<'_, AppState>,
    id: String,
    mac_address: Option<String>,
    wol_broadcast: Option<String>,
) -> Ipc<Vec<SavedDeviceRecord>> {
    require_unlocked(&state).await?;
    state
        .set_saved_device_mac(&id, mac_address.as_deref(), wol_broadcast.as_deref())
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn send_wol(state: State<'_, AppState>, device_id: String) -> Ipc<WolStatus> {
    require_unlocked(&state).await?;
    let (name, mac, target) = state.wake_target(&device_id).await.map_err(display_error)?;
    Ok(wake(&mac, target, &name).await)
}

#[tauri::command]
pub async fn send_wol_manual(
    state: State<'_, AppState>,
    mac_address: String,
    broadcast_addr: Option<String>,
    label: Option<String>,
) -> Ipc<WolStatus> {
    require_unlocked(&state).await?;
    let target = broadcast_addr
        .as_deref()
        .map(str::trim)
        .filter(|addr| !addr.is_empty())
        .map(parse_broadcast_address)
        .transpose()
        .map_err(display_error)?
        .map(std::net::SocketAddr::V4);
    let label = label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| mac_address.trim());
    Ok(wake(&mac_address, target, label).await)
}

async fn wake(mac: &str, target: Option<std::net::SocketAddr>, label: &str) -> WolStatus {
    match send_wol_packet(mac, target).await {
        Ok(()) => WolStatus {
            sent: true,
            message: format!("已向 {label} 发送唤醒魔术包"),
        },
        Err(error) => WolStatus {
            sent: false,
            message: format!("唤醒魔术包发送失败 · {error}"),
        },
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopTelemetry {
    pub(crate) latency: LatencyBreakdown,
    pub(crate) fps: f32,
    pub(crate) chroma: &'static str,
    pub(crate) vdd_active: bool,
    pub(crate) vdd_simulated: bool,
    pub(crate) codec: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frame_bytes: usize,
    pub(crate) mock: bool,
    pub(crate) route: Option<&'static str>,
}

#[tauri::command]
#[expect(clippy::too_many_arguments, reason = "Keep the existing flat Tauri IPC arguments")]
pub async fn start_desktop_session(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    session_id: String,
    sharp_444: bool,
    vdd: bool,
    access_key: Option<String>,
    bridge_options: Option<ConnectOptions>,
    view_only: Option<bool>,
) -> Ipc<DesktopTelemetry> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(Box::pin(start_desktop(
            app,
            &state,
            &device_id,
            DesktopStartOptions {
                session_id,
                sharp: sharp_444,
                vdd,
                access_key: access_key.as_deref(),
                bridge: bridge_options,
                view_only: view_only.unwrap_or(false),
            },
        )))
        .await
        .map_err(|error| format!("{error:#}"))
}

struct DesktopStartOptions<'a> {
    session_id: String,
    sharp: bool,
    vdd: bool,
    access_key: Option<&'a str>,
    bridge: Option<ConnectOptions>,
    view_only: bool,
}

async fn start_desktop(
    app: AppHandle,
    state: &AppState,
    device_id: &str,
    DesktopStartOptions {
        session_id,
        sharp,
        vdd,
        access_key,
        bridge: bridge_options,
        view_only,
    }: DesktopStartOptions<'_>,
) -> Result<DesktopTelemetry> {
    let mut session = state.desktop.lock().await;
    if matches!(session.as_ref(), Some(ActiveDesktop::Remote(remote)) if remote.is_finished()) {
        session.take();
    }
    ensure!(session.is_none(), "请先断开当前桌面会话");
    if let Some(options) = bridge_options {
        let standby = options.relay_plan();
        let (connection, record) = Box::pin(bridge::connect(state, device_id, options)).await?;
        let mut remote = Box::pin(RemoteDesktop::start(
            app.clone(),
            connection,
            session_id,
            device_id.to_owned(),
            sharp,
            vdd,
            view_only,
        ))
        .await?;
        let telemetry = remote.telemetry()?;
        state
            .remember_device(record, &remote.connection, true)
            .await;
        ensure!(!state.is_locked().await, "桌面已锁定");
        ensure!(!remote.is_finished(), "桌面连接已结束");
        remote.prepare_standby(app, standby);
        *session = Some(ActiveDesktop::Remote(remote));
        return Ok(telemetry);
    }
    let device = state.device(device_id).await?;
    ensure!(
        device.status == "online" && device.has_desktop,
        "该设备没有可用桌面"
    );
    if device.source == "server" {
        let connection = Box::pin(state.connect_to(device_id, access_key)).await?;
        let record = SavedDeviceRecord::new(device_id, Some(&device), device_id.into(), "auto");
        let mut remote = Box::pin(RemoteDesktop::start(
            app.clone(), connection, session_id, device.id, sharp, vdd, view_only,
        ))
        .await?;
        let telemetry = remote.telemetry()?;
        state
            .remember_device(record, &remote.connection, true)
            .await;
        ensure!(!state.is_locked().await, "桌面已锁定");
        ensure!(!remote.is_finished(), "桌面连接已结束");
        remote.prepare_standby(app, Some(bridge::RelayPlan::local(state, access_key).await));
        *session = Some(ActiveDesktop::Remote(remote));
        return Ok(telemetry);
    }
    ensure!(
        matches!(device.source, "sample" | "local"),
        "该设备尚未建立远端桌面通道"
    );
    let local = device.source == "local";
    let hwcodec = state.config().await.prefs.hwcodec;
    let encoder = if local && hwcodec {
        Some(EncoderProber::probe(state.platform).await)
    } else {
        None
    };
    let (engine, next, telemetry) = tokio::task::spawn_blocking(move || {
        let mock = !local;
        let capturer: Box<dyn ScreenCapturer> = if local {
            create_capturer(false).map_err(|error| {
                tracing::debug!(%error, "native capture unavailable for local preview");
                anyhow::anyhow!("无法初始化本机桌面采集，请确认桌面未锁定且图形权限可用")
            })?
        } else {
            Box::new(MockCapturer::new(320, 180))
        };
        let (width, height) = capturer.dimensions();
        let encoder: Box<dyn VideoEncoder> = if mock {
            Box::new(MockEncoder::new())
        } else {
            encoder.unwrap_or_else(|| Box::new(SoftwareFallbackEncoder::new()))
        };
        // Desktop Duplication is polled without waiting and can be pending briefly on startup.
        let mut engine = MediaEngine::with_vdd(
            capturer,
            encoder,
            if mock {
                VddController::with_driver_status(false)
            } else {
                VddController::new()
            },
        );
        let mut next = DesktopSession {
            mock,
            width,
            height,
            frame: Vec::new(),
            last_frame: None,
            channels: Default::default(),
        };
        apply_options(&mut engine, &next, sharp, vdd, false)?;
        let telemetry = {
            let attempt = frame(&mut engine, &mut next);
            #[cfg(target_os = "windows")]
            let mut attempt = attempt;
            #[cfg(target_os = "windows")]
            for _ in 0..12 {
                if !attempt.as_ref().err().is_some_and(|error| {
                    error.is::<miryn_media::capture::windows_dxgi::DxgiFramePending>()
                }) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
                attempt = frame(&mut engine, &mut next);
            }
            attempt?
        };
        Ok::<_, anyhow::Error>((engine, next, telemetry))
    })
    .await??;
    *state.media_engine.lock().await = engine;
    ensure!(!state.is_locked().await, "桌面已锁定");
    *session = Some(ActiveDesktop::Local(next));
    let device_id = device_id.to_owned();
    let task = tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let mut tick = tokio::time::interval(Duration::from_secs_f64(1.0 / 24.0));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if state.is_locked().await {
                continue;
            }
            match desktop_frame(&state, None).await {
                Ok(telemetry) => desktop_event(&app, &session_id, &device_id, "desktop-frame-ready", telemetry),
                Err(error) => {
                    desktop_event(&app, &session_id, &device_id, "desktop-session-ended", error.to_string());
                    break;
                }
            }
        }
    });
    *state.local_capture.lock().await = Some(task);
    Ok(telemetry)
}

fn apply_options(
    engine: &mut MediaEngine,
    session: &DesktopSession,
    sharp: bool,
    vdd: bool,
    privacy: bool,
) -> Result<()> {
    let active = engine.vdd().status().active;
    if vdd != active {
        engine.vdd().apply(if vdd {
            VddAction::CreateVirtualDisplay {
                width: session.width,
                height: session.height,
                refresh_hz: 60,
            }
        } else {
            VddAction::RemoveVirtualDisplay
        })?;
    }
    engine.set_quality_mode(if sharp {
        QualityMode::SharpText444
    } else {
        QualityMode::SmoothMotion420
    });
    engine.vdd().set_privacy_curtain(privacy);
    Ok(())
}

fn frame(engine: &mut MediaEngine, session: &mut DesktopSession) -> Result<DesktopTelemetry> {
    let (packet, latency) = engine.capture_and_encode(false)?;
    let (decoded, latency) = MediaEngine::decode(&packet, latency, Duration::ZERO)?;
    let size = (decoded.width, decoded.height);
    let now = Instant::now();
    let fps = session.last_frame.map_or(0.0, |last| {
        1.0 / now.duration_since(last).as_secs_f32().max(0.001)
    });
    session.last_frame = Some(now);
    session.width = size.0;
    session.height = size.1;
    session.frame = if engine.vdd().privacy_curtain() {
        desktop_frame_packet(size.0, size.1, 0, &[])
    } else {
        desktop_frame_packet(size.0, size.1, 2, &decoded.rgba)
    };
    let vdd = engine.vdd().status();
    Ok(DesktopTelemetry {
        latency,
        fps,
        chroma: if packet.codec == VideoCodec::RawRgbaMock {
            "RGBA"
        } else if packet.quality_mode == QualityMode::SharpText444 {
            "YUV 4:4:4"
        } else {
            "YUV 4:2:0"
        },
        vdd_active: vdd.active,
        vdd_simulated: vdd.active && !vdd.driver_installed,
        codec: match packet.codec {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
            VideoCodec::RawRgbaMock => "RGBA",
        },
        width: size.0,
        height: size.1,
        frame_bytes: packet.payload.len(),
        mock: session.mock,
        route: None,
    })
}

#[tauri::command]
pub async fn update_desktop_options(
    state: State<'_, AppState>,
    sharp_444: bool,
    vdd: bool,
    privacy_curtain: bool,
) -> Ipc<DesktopTelemetry> {
    require_unlocked(&state).await?;
    desktop_frame(&state, Some((sharp_444, vdd, privacy_curtain)))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn get_desktop_telemetry(state: State<'_, AppState>) -> Ipc<DesktopTelemetry> {
    require_unlocked(&state).await?;
    desktop_frame(&state, None).await.map_err(display_error)
}

async fn desktop_frame(
    state: &AppState,
    options: Option<(bool, bool, bool)>,
) -> Result<DesktopTelemetry> {
    let mut active = state.desktop.lock().await;
    if let Some(ActiveDesktop::Remote(remote)) = active.as_mut() {
        return match options {
            Some((sharp_444, vdd, privacy_curtain)) => {
                remote
                    .options(DesktopOptions {
                        sharp_444,
                        vdd,
                        privacy_curtain,
                    })
                    .await
            }
            None => remote.telemetry(),
        };
    }
    let Some(ActiveDesktop::Local(session)) = active.as_mut() else {
        anyhow::bail!("桌面会话未启动");
    };
    let engine = Arc::clone(&state.media_engine);
    let mut next = DesktopSession {
        mock: session.mock,
        width: session.width,
        height: session.height,
        frame: Vec::new(),
        last_frame: session.last_frame,
        channels: Default::default(),
    };
    let (mut next, result) = tokio::task::spawn_blocking(move || {
        let mut engine = engine.blocking_lock();
        let result = (|| {
            if let Some((sharp, vdd, privacy)) = options {
                apply_options(&mut engine, &next, sharp, vdd, privacy)?;
            }
            frame(&mut engine, &mut next)
        })();
        (next, result)
    })
    .await?;
    if result.is_ok() {
        next.channels = std::mem::take(&mut session.channels);
        if !state.is_locked().await {
            next.channels.publish(&next.frame);
        }
        *session = next;
    }
    result
}

#[tauri::command]
pub async fn get_desktop_frame(
    state: State<'_, AppState>,
    device_id: String,
    session_id: Option<String>,
) -> Ipc<Response> {
    let guard = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let session = guard.as_ref().ok_or("桌面会话未启动")?;
    Ok(Response::new(match session {
        ActiveDesktop::Local(session) if state.local_device_id == device_id && session_id.is_none() => {
            session.frame.clone()
        }
        ActiveDesktop::Remote(session) if session.device_id == device_id
            && session_id.as_ref() == Some(&session.session_id) && session.is_active() =>
        {
            session.recovery_frame()
        }
        ActiveDesktop::Remote(session) if session.device_id == device_id && session_id.is_none() => session.frame(),
        _ => return Err("桌面目标已变更".into()),
    }))
}

#[tauri::command]
pub async fn subscribe_desktop_frames(
    state: State<'_, AppState>,
    window: WebviewWindow,
    device_id: String,
    on_frame: Channel<InvokeResponseBody>,
    fresh_only: Option<bool>,
) -> Ipc<()> {
    let mut active = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let label = window.label().to_owned();
    if let Some(ActiveDesktop::Local(local)) = active.as_mut() {
        if state.local_device_id != device_id {
            return Err("桌面目标已变更".into());
        }
        return local
            .channels
            .subscribe(label, on_frame, local.frame.clone())
            .map_err(display_error);
    }
    remote_desktop_session(active.as_ref(), &device_id)?
        .subscribe_frames(label, on_frame, fresh_only.unwrap_or(false))
        .await
        .map_err(display_error)
}

pub(crate) async fn remove_frame_subscription(
    state: &AppState,
    label: &str,
    channel_id: Option<u32>,
) {
    match state.desktop.lock().await.as_mut() {
        Some(ActiveDesktop::Local(local)) => local.channels.unsubscribe(label, channel_id),
        Some(ActiveDesktop::Remote(remote)) => remote.unsubscribe_frames(label, channel_id),
        None => {}
    }
}

#[tauri::command]
pub async fn unsubscribe_desktop_frames(
    state: State<'_, AppState>,
    window: WebviewWindow,
    channel_id: u32,
) -> Ipc<()> {
    remove_frame_subscription(&state, window.label(), Some(channel_id)).await;
    Ok(())
}

#[tauri::command]
pub async fn set_desktop_codec(
    state: State<'_, AppState>,
    device_id: String,
    prefer_h264: bool,
    target_fps: u32,
    viewport: Option<[u32; 2]>,
) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    let remote = remote_desktop_session(active.as_ref(), &device_id)?;
    if let Some([width, height]) = viewport {
        remote.send(ClientDesktopMsg::Ping {
            seq: miryn_host::protocol::VIEWPORT_V1,
            sent_ms: (u64::from(width) << 32) | u64::from(height),
        }).await.map_err(display_error)?;
    }
    remote.send(ClientDesktopMsg::SetCodecPreference {
            prefer_h264,
            target_fps: target_fps.clamp(1, 120),
        })
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn request_desktop_keyframe(state: State<'_, AppState>, device_id: String) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    remote_desktop_session(active.as_ref(), &device_id)?
        .send(ClientDesktopMsg::RequestKeyframe)
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn get_desktop_input_diagnostics(
    state: State<'_, AppState>,
    device_id: String,
    session_id: String,
) -> Ipc<crate::remote::DesktopInputDiagnostics> {
    let active = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let remote = remote_desktop_session(active.as_ref(), &device_id)?;
    if remote.session_id != session_id {
        return Err("桌面会话已变更".into());
    }
    Ok(remote.input_diagnostics())
}

#[tauri::command]
pub async fn send_desktop_input(
    state: State<'_, AppState>,
    event: InputEvent,
    device_id: Option<String>,
) -> Ipc<()> {
    require_unlocked(&state).await?;
    let sender = {
        let active = state.desktop.lock().await;
        let Some(ActiveDesktop::Remote(remote)) = active.as_ref() else {
            return Err("远端桌面会话未启动".into());
        };
        if device_id.as_ref().is_some_and(|id| id != &remote.device_id) {
            return Err("桌面目标已变更".into());
        }
        remote.input_sender()
    };
    sender.send_input(event).await.map_err(display_error)
}

#[tauri::command]
pub async fn set_audio_enabled(
    state: State<'_, AppState>,
    device_id: String,
    enabled: bool,
) -> Ipc<bool> {
    let active = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let remote = remote_desktop_session(active.as_ref(), &device_id)?;
    Ok(remote.set_audio_enabled(enabled))
}

#[tauri::command]
pub async fn set_mic_enabled(
    state: State<'_, AppState>,
    device_id: String,
    enabled: bool,
) -> Ipc<bool> {
    let active = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let remote = remote_desktop_session(active.as_ref(), &device_id)?;
    remote.set_mic_enabled(enabled).await.map_err(display_error)
}

fn remote_desktop_session<'a>(
    active: Option<&'a ActiveDesktop>,
    device_id: &str,
) -> Ipc<&'a RemoteDesktop> {
    match active {
        Some(ActiveDesktop::Remote(remote)) if remote.device_id != device_id => {
            Err("桌面目标已变更".into())
        }
        Some(ActiveDesktop::Remote(remote)) if remote.is_active() => Ok(remote),
        _ => Err("远端桌面会话未启动".into()),
    }
}

#[tauri::command]
pub async fn set_virtual_resolution(
    state: State<'_, AppState>,
    device_id: String,
    width: u32,
    height: u32,
    refresh_hz: Option<u32>,
) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    remote_desktop_session(active.as_ref(), &device_id)?
        .set_virtual_resolution(width, height, refresh_hz.unwrap_or(60))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn clear_virtual_resolution(state: State<'_, AppState>, device_id: String) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    remote_desktop_session(active.as_ref(), &device_id)?
        .clear_virtual_resolution()
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn enable_wireless_display(
    state: State<'_, AppState>,
    device_id: String,
    width: u32,
    height: u32,
    refresh_hz: Option<u32>,
) -> Ipc<DisplayInfo> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    remote_desktop_session(active.as_ref(), &device_id)?
        .enable_wireless_display(width, height, refresh_hz.unwrap_or(60))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn disable_wireless_display(state: State<'_, AppState>, device_id: String) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    remote_desktop_session(active.as_ref(), &device_id)?
        .disable_wireless_display()
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn get_remote_displays(
    state: State<'_, AppState>,
    device_id: String,
) -> Ipc<Vec<DisplayInfo>> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    Ok(match active.as_ref() {
        Some(ActiveDesktop::Remote(remote)) if remote.device_id == device_id => remote.displays(),
        _ => Vec::new(),
    })
}

#[tauri::command]
pub async fn select_remote_display(
    state: State<'_, AppState>,
    device_id: String,
    index: u32,
) -> Ipc<()> {
    require_unlocked(&state).await?;
    let active = state.desktop.lock().await;
    let Some(ActiveDesktop::Remote(remote)) = active.as_ref() else {
        return Err("远端桌面会话未启动".into());
    };
    if remote.device_id != device_id {
        return Err("桌面目标已变更".into());
    }
    if !remote
        .displays()
        .iter()
        .any(|display| display.index == index)
    {
        return Err("显示器不可用".into());
    }
    remote
        .send(ClientDesktopMsg::SelectDisplay(index))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn send_remote_clipboard(
    state: State<'_, AppState>,
    device_id: String,
    text: String,
) -> Ipc<()> {
    if text.len() > 1024 * 1024 {
        return Err("剪贴板内容超过 1 MiB".into());
    }
    let active = state.desktop.lock().await;
    require_unlocked(&state).await?;
    let Some(ActiveDesktop::Remote(remote)) = active.as_ref() else {
        return Err("远端桌面会话未启动".into());
    };
    if remote.device_id != device_id {
        return Err("桌面目标已变更".into());
    }
    remote
        .send(ClientDesktopMsg::Clipboard(text))
        .await
        .map_err(display_error)
}

#[tauri::command]
pub async fn read_local_clipboard(state: State<'_, AppState>) -> Ipc<Option<String>> {
    require_unlocked(&state).await?;
    #[cfg(target_os = "android")]
    let text = crate::android::read_clipboard()
        .await
        .map_err(display_error)?;
    #[cfg(not(target_os = "android"))]
    let text = miryn_host::clipboard::read_clipboard().await;
    require_unlocked(&state).await?;
    Ok(text)
}

#[tauri::command]
pub async fn write_local_clipboard(state: State<'_, AppState>, text: String) -> Ipc<()> {
    require_unlocked(&state).await?;
    #[cfg(target_os = "android")]
    let result = crate::android::write_clipboard(text).await;
    #[cfg(not(target_os = "android"))]
    let result = miryn_host::clipboard::write_clipboard(&text).await;
    result.map_err(display_error)
}

#[tauri::command]
pub async fn get_file_transfer_dir(
    state: State<'_, AppState>,
) -> Ipc<crate::state::FileTransferDirInfo> {
    Ok(state.file_transfer_dir_info().await)
}

#[tauri::command]
pub async fn set_file_transfer_dir(
    state: State<'_, AppState>,
    dir: Option<String>,
) -> Ipc<crate::state::FileTransferDirInfo> {
    require_unlocked(&state).await?;
    state
        .set_file_transfer_dir(dir)
        .await
        .map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn pick_file_transfer_dir(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Ipc<Option<crate::state::FileTransferDirInfo>> {
    require_unlocked(&state).await?;
    let current = state.file_transfer_dir().await;
    let (selected, result) = tokio::sync::oneshot::channel();
    let mut picker = app.dialog().file();
    if current.is_dir() {
        picker = picker.set_directory(current);
    }
    picker.pick_folder(move |path| {
        let _ = selected.send(path);
    });
    let Some(path) = result.await.map_err(display_error)? else {
        return Ok(None);
    };
    let path = path
        .into_path()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(display_error)?;
    let info = state
        .set_file_transfer_dir(Some(path))
        .await
        .map_err(display_error)?;
    Ok(Some(info))
}

#[tauri::command]
pub async fn open_file_transfer_dir(state: State<'_, AppState>) -> Ipc<String> {
    require_unlocked(&state).await?;
    let dir = state.file_transfer_dir().await;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(display_error)?;
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(&dir)
            .spawn()
            .map_err(display_error)?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&dir)
            .spawn()
            .map_err(display_error)?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&dir)
            .spawn()
            .map_err(display_error)?;
    }
    let path = dir.to_string_lossy().into_owned();
    #[cfg(target_os = "android")]
    crate::android::write_clipboard(path.clone())
        .await
        .map_err(display_error)?;
    Ok(path)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn pick_upload_files(app: AppHandle, state: State<'_, AppState>) -> Ipc<Vec<String>> {
    require_unlocked(&state).await?;
    let (selected, result) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_files(move |paths| {
        let _ = selected.send(paths);
    });
    let paths = result.await.map_err(display_error)?;
    require_unlocked(&state).await?;
    paths
        .unwrap_or_default()
        .into_iter()
        .map(|path| {
            path.into_path()
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(display_error)
        })
        .collect()
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn pick_upload_file(app: AppHandle, state: State<'_, AppState>) -> Ipc<Option<String>> {
    require_unlocked(&state).await?;
    let (selected, result) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_file(move |path| {
        let _ = selected.send(path);
    });
    let path = result.await.map_err(display_error)?;
    require_unlocked(&state).await?;
    path.map(|path| {
        path.into_path()
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(display_error)
    })
    .transpose()
}

#[tauri::command]
pub async fn probe_mesh_ecosystem(
    state: State<'_, AppState>,
    kind: Option<String>,
) -> Ipc<Vec<crate::mesh_wizard::MeshEcosystemDiag>> {
    crate::mesh_wizard::probe(&state, kind.as_deref())
        .await
        .map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn pick_wireguard_conf(app: AppHandle, state: State<'_, AppState>) -> Ipc<Option<String>> {
    require_unlocked(&state).await?;
    let (selected, result) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("WireGuard", &["conf"])
        .pick_file(move |path| {
            let _ = selected.send(path);
        });
    let Some(path) = result.await.map_err(display_error)? else {
        return Ok(None);
    };
    require_unlocked(&state).await?;
    let path = path.into_path().map_err(display_error)?;
    let metadata = tokio::fs::metadata(&path).await.map_err(display_error)?;
    if metadata.len() > 262144 {
        return Err("WireGuard 配置文件过大".into());
    }
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(display_error)?;
    validate_wireguard_conf(text.clone())?;
    Ok(Some(text))
}

#[tauri::command]
pub fn validate_wireguard_conf(conf_text: String) -> Ipc<usize> {
    if conf_text.len() > 262144 {
        return Err("WireGuard 配置文件过大".into());
    }
    miryn_mesh::wireguard::parse_wg_conf(&conf_text)
        .map(|config| config.peers.len())
        .map_err(display_error)
}

async fn file_connection(state: &AppState, device_id: &str) -> Result<RemoteConnection> {
    {
        let active = state.desktop.lock().await;
        if let Some(ActiveDesktop::Remote(session)) = active.as_ref() {
            if session.device_id == device_id {
                return Ok(session.connection.clone());
            }
        }
    }
    let device = state.device(device_id).await?;
    ensure!(
        device.source == "server" && device.status == "online",
        "当前设备没有远端文件传输通道"
    );
    state.connect_to(device_id, None).await
}

#[derive(Default)]
pub(crate) struct TransferRegistry(
    std::sync::Mutex<std::collections::HashMap<String, Option<tokio::sync::oneshot::Sender<()>>>>,
);

impl TransferRegistry {
    fn cancel_all(&self) {
        for stop in self.0.lock().unwrap().values_mut().filter_map(Option::take) {
            let _ = stop.send(());
        }
    }

    fn cancel(&self, id: &str) -> bool {
        let stop = self.0.lock().unwrap().get_mut(id).and_then(Option::take);
        stop.is_some_and(|sender| sender.send(()).is_ok())
    }

    async fn run<T>(&self, id: &str, work: impl std::future::Future<Output = Result<T>>) -> Ipc<T> {
        // Older clients may not provide an ID. Still cancel their work on lock.
        let generated;
        let id = if id.is_empty() {
            generated = Uuid::new_v4().to_string();
            generated.as_str()
        } else {
            id
        };
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        {
            let mut jobs = self.0.lock().unwrap();
            if jobs.contains_key(id) {
                return Err("传输任务已存在".into());
            }
            jobs.insert(id.into(), Some(stop));
        }
        struct Registration<'a>(&'a TransferRegistry, &'a str);
        impl Drop for Registration<'_> {
            fn drop(&mut self) {
                let TransferRegistry(jobs) = self.0;
                jobs.lock().unwrap().remove(self.1);
            }
        }
        let _registration = Registration(self, id);
        tokio::select! {
            biased;
            _ = cancelled => Err("传输已取消".into()),
            result = work => result.map_err(display_error),
        }
    }
}

#[tauri::command]
pub fn cancel_file_transfer(app: AppHandle, transfer_id: String) -> bool {
    app.state::<TransferRegistry>().cancel(&transfer_id)
}

#[tauri::command]
pub async fn send_file_from_disk(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    local_path: String,
    transfer_id: String,
) -> Ipc<FileReceipt> {
    #[cfg(target_os = "android")]
    let document =
        crate::android::take_upload(&local_path).ok_or("Android 暂存文件已过期，请重新选择")?;
    #[cfg(target_os = "android")]
    let path = document.path();
    #[cfg(not(target_os = "android"))]
    let path = Path::new(&local_path);
    let jobs = app.state::<TransferRegistry>();
    jobs.run(&transfer_id, async {
        ensure!(!state.is_locked().await, "桌面已锁定");
        let connection = file_connection(&state, &device_id).await?;
        let (send, recv) = connection.open_stream(STREAM_TAG_FILE, -10).await?;
        file::send_file_from_path(
            send,
            recv,
            path,
            file_progress(&app, "file-transfer-progress", &transfer_id),
        )
        .await
    })
    .await
}

#[tauri::command]
pub async fn list_remote_files(
    state: State<'_, AppState>,
    device_id: String,
    dir: Option<String>,
) -> Ipc<Vec<RemoteFileEntry>> {
    require_unlocked(&state).await?;
    async {
        let connection = file_connection(&state, &device_id).await?;
        let (send, recv) = connection.open_stream(STREAM_TAG_FILE_LIST, -5).await?;
        Ok::<_, anyhow::Error>(
            file::list_remote_files(send, recv, dir.as_deref())
                .await?
                .entries,
        )
    }
    .await
    .map_err(display_error)
}

#[tauri::command]
pub async fn download_remote_file(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    remote_path: String,
    file_name: String,
    transfer_id: Option<String>,
) -> Ipc<FileReceipt> {
    let jobs = app.state::<TransferRegistry>();
    jobs.run(transfer_id.as_deref().unwrap_or_default(), async {
        ensure!(!state.is_locked().await, "桌面已锁定");
        let mut parts = Path::new(&file_name).components();
        ensure!(
            matches!(parts.next(), Some(Component::Normal(name)) if name == file_name.as_str())
                && parts.next().is_none()
                && !file_name.contains(['/', '\\', ':']),
            "无效的文件名"
        );
        let folder = state.file_transfer_dir().await;
        tokio::fs::create_dir_all(&folder).await?;
        let local = available_download_path(&folder, &file_name).await?;
        let connection = file_connection(&state, &device_id).await?;
        let (send, recv) = connection
            .open_stream(STREAM_TAG_FILE_DOWNLOAD, -10)
            .await?;
        file::download_remote_file(
            send,
            recv,
            &remote_path,
            &local,
            file_progress(
                &app,
                "file-transfer-progress",
                transfer_id.as_deref().unwrap_or_default(),
            ),
        )
        .await
    })
    .await
}

async fn available_download_path(folder: &Path, name: &str) -> Result<PathBuf> {
    let mut path = folder.join(name);
    let source = Path::new(name);
    for index in 1..=1000 {
        match tokio::fs::symlink_metadata(&path).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                let stem = source
                    .file_stem()
                    .and_then(|part| part.to_str())
                    .unwrap_or(name);
                let extension = source.extension().and_then(|part| part.to_str());
                path = folder.join(match extension {
                    Some(extension) => format!("{stem} ({index}).{extension}"),
                    None => format!("{stem} ({index})"),
                });
            }
        }
    }
    anyhow::bail!("下载目录中同名文件过多")
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileProgress<'a> {
    transfer_id: &'a str,
    sent: u64,
    total: u64,
}

#[tauri::command]
pub async fn send_file_transfer(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    file_name: String,
    bytes_base64: String,
    transfer_id: Option<String>,
) -> Ipc<FileReceipt> {
    let jobs = app.state::<TransferRegistry>();
    jobs.run(transfer_id.as_deref().unwrap_or_default(), async {
        ensure!(!state.is_locked().await, "桌面已锁定");
        ensure!(
            bytes_base64.len() <= MAX_FILE_BYTES.div_ceil(3) * 4,
            "文件超过 64 MiB 上限"
        );
        let data = STANDARD.decode(bytes_base64).context("文件数据无效")?;
        let connection = file_connection(&state, &device_id).await?;
        let (send, recv) = connection.open_stream(STREAM_TAG_FILE, -10).await?;
        send_file(
            send,
            recv,
            &file_name,
            &data,
            file_progress(
                &app,
                "file-progress",
                transfer_id.as_deref().unwrap_or_default(),
            ),
        )
        .await
    })
    .await
}

fn file_progress<'a>(
    app: &'a AppHandle,
    event: &'static str,
    transfer_id: &'a str,
) -> impl FnMut(u64, u64) + 'a {
    let mut last = None::<Instant>;
    move |sent, total| {
        if sent == total || last.is_none_or(|last| last.elapsed() >= Duration::from_millis(80)) {
            last = Some(Instant::now());
            let _ = app.emit_to(
                "main",
                event,
                FileProgress {
                    transfer_id,
                    sent,
                    total,
                },
            );
        }
    }
}

#[tauri::command]
pub async fn stop_desktop_session(_app: AppHandle, state: State<'_, AppState>) -> Ipc<()> {
    #[cfg(not(target_os = "android"))]
    {
        if let Some(window) = _app.get_webview_window("pip") {
            let _ = window.hide();
            let _ = window.close();
        }
        let closed_id = take_desktop_window_session_id(&state).await;
        if let Some(window) = _app.get_webview_window("desktop") {
            let _ = window.hide();
            let _ = window.close();
        }
        if let Some(session_id) = closed_id {
            let _ = _app.emit_to("main", "desktop-window-closed", session_id);
        }
    }
    teardown_active_desktop(&state).await
}

async fn teardown_active_desktop(state: &AppState) -> Ipc<()> {
    if let Some(task) = state.local_capture.lock().await.take() {
        task.abort();
    }
    let mut active = state.desktop.lock().await;
    if let Some(ActiveDesktop::Remote(remote)) = active.as_mut() {
        remote.stop().await;
        let connection = remote.connection.clone();
        *active = None;
        connection.wait_for_bridge_shutdown().await;
        return Ok(());
    }
    if active.is_some() {
        let engine = Arc::clone(&state.media_engine);
        tokio::task::spawn_blocking(move || {
            let mut engine = engine.blocking_lock();
            engine.vdd().apply(VddAction::RemoveVirtualDisplay)?;
            engine.vdd().set_privacy_curtain(false);
            *engine = MediaEngine::new(
                Box::new(MockCapturer::new(320, 180)),
                Box::new(MockEncoder::new()),
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(display_error)?
        .map_err(display_error)?;
        *active = None;
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
async fn take_desktop_window_session_id(state: &AppState) -> Option<String> {
    state
        .desktop_window_session
        .lock()
        .await
        .take()
        .and_then(|value| {
            value
                .get("sessionId")
                .and_then(|id| id.as_str())
                .map(str::to_owned)
        })
}

#[cfg(not(target_os = "android"))]
pub(crate) async fn handle_desktop_window_destroyed(app: &AppHandle, state: &AppState) {
    remove_frame_subscription(state, "desktop", None).await;
    let Some(session_id) = take_desktop_window_session_id(state).await else {
        return;
    };
    if let Some(window) = app.get_webview_window("pip") {
        let _ = window.hide();
        let _ = window.close();
    }
    let _ = teardown_active_desktop(state).await;
    let _ = app.emit_to("main", "desktop-window-closed", session_id);
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SshOutput<'a> {
    session_id: &'a str,
    data: Vec<u8>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SshExit<'a> {
    session_id: &'a str,
    exit_code: Option<i32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshOpened {
    session_id: String,
    route: &'static str,
}

#[tauri::command]
pub async fn ssh_open(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    cols: u16,
    rows: u16,
    access_key: Option<String>,
    bridge_options: Option<ConnectOptions>,
) -> Ipc<SshOpened> {
    require_unlocked(&state).await?;
    state
        .until_shutdown(Box::pin(async {
            open_ssh(
                app,
                &state,
                device_id,
                cols,
                rows,
                access_key,
                bridge_options,
            )
            .await
            .map_err(anyhow::Error::msg)
        }))
        .await
        .map_err(display_error)
}

async fn open_ssh(
    app: AppHandle,
    state: &AppState,
    device_id: String,
    cols: u16,
    rows: u16,
    access_key: Option<String>,
    bridge_options: Option<ConnectOptions>,
) -> Ipc<SshOpened> {
    if let Some(options) = bridge_options {
        let (connection, record) = Box::pin(bridge::connect(state, &device_id, options))
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Box::pin(open_remote_ssh(app, state, connection, record, cols, rows))
            .await
            .map_err(display_error);
    }
    let device = state.device(&device_id).await.map_err(display_error)?;
    if device.status != "online" || !device.has_ssh {
        return Err("该设备没有可用终端".into());
    }
    if device.source == "server" {
        let connection = Box::pin(state.connect_to(&device_id, access_key.as_deref()))
            .await
            .map_err(display_error)?;
        let record = SavedDeviceRecord::new(&device_id, Some(&device), device_id.clone(), "auto");
        return open_remote_ssh(app, state, connection, record, cols, rows)
            .await
            .map_err(display_error);
    }
    if !matches!(device.source, "local" | "sample") {
        return Err("该设备尚未建立远端终端通道".into());
    }
    let mut pty = PtySession::spawn(cols, rows, "xterm-256color")
        .await
        .map_err(display_error)?;
    let mut output = pty.take_output().ok_or("终端输出不可用")?;
    let session = Arc::new(Mutex::new(pty));
    let id = Uuid::new_v4().to_string();
    let sessions = Arc::clone(&state.pty_sessions);
    sessions
        .lock()
        .await
        .insert(id.clone(), PtyHandle::Local(Arc::clone(&session)));
    let session_id = id.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(data) = output.recv().await {
            if app
                .emit_to(
                    "main",
                    "ssh-output",
                    SshOutput {
                        session_id: &session_id,
                        data,
                    },
                )
                .is_err()
            {
                session.lock().await.terminate();
                break;
            }
        }
        drop(output);
        sessions.lock().await.remove(&session_id);
        let exit_code = session.lock().await.wait().await.ok();
        let _ = app.emit_to(
            "main",
            "ssh-exit",
            SshExit {
                session_id: &session_id,
                exit_code,
            },
        );
    });
    Ok(SshOpened {
        session_id: id,
        route: "本机 PTY",
    })
}

async fn open_remote_ssh(
    app: AppHandle,
    state: &AppState,
    connection: RemoteConnection,
    record: SavedDeviceRecord,
    cols: u16,
    rows: u16,
) -> Result<SshOpened> {
    let route = connection.route.desktop_label();
    let (send, recv) = connection.open_stream(STREAM_TAG_SSH, 0).await?;
    let tunnel = SshClientTunnel::open(QuicIo(send, recv), cols, rows, "xterm-256color").await?;
    let (mut read, mut write) = io::split(tunnel.into_stream());
    state.remember_device(record, &connection, false).await;
    let session_id = Uuid::new_v4().to_string();
    let id = session_id.clone();
    let (input, mut queued) = mpsc::channel(32);
    let sessions = Arc::clone(&state.pty_sessions);
    sessions.lock().await.insert(
        id.clone(),
        PtyHandle::Remote {
            queue: input,
            connection: connection.clone(),
            opened: Instant::now(),
        },
    );
    tauri::async_runtime::spawn(async move {
        let output = async {
            loop {
                match read_frame(&mut read).await? {
                    SshTunnelMessage::Data(data) => app.emit_to(
                        "main",
                        "ssh-output",
                        SshOutput {
                            session_id: &id,
                            data,
                        },
                    )?,
                    SshTunnelMessage::Close { exit_code } => {
                        return Ok::<_, anyhow::Error>(exit_code)
                    }
                    _ => anyhow::bail!("unexpected remote PTY message"),
                }
            }
        };
        tokio::pin!(output);
        let result = tokio::select! {
            result = &mut output => result,
            result = async {
                while let Some(message) = queued.recv().await {
                    let closing = matches!(message, SshTunnelMessage::Close { .. });
                    write_frame(&mut write, &message).await?;
                    if closing { break; }
                }
                write.shutdown().await?;
                Ok::<_, anyhow::Error>(())
            } => match result {
                Ok(()) => timeout(Duration::from_secs(3), &mut output).await.unwrap_or_else(|error| Err(error.into())),
                Err(error) => Err(error),
            },
        };
        let exit_code = match result {
            Ok(exit_code) => exit_code,
            Err(error) => {
                tracing::debug!(%error, "remote PTY disconnected");
                None
            }
        };
        connection.close();
        connection.wait_for_bridge_shutdown().await;
        sessions.lock().await.remove(&id);
        let _ = app.emit_to(
            "main",
            "ssh-exit",
            SshExit {
                session_id: &id,
                exit_code,
            },
        );
    });
    Ok(SshOpened { session_id, route })
}

async fn remote_ssh_send(
    queue: mpsc::Sender<SshTunnelMessage>,
    message: SshTunnelMessage,
) -> Ipc<()> {
    timeout(Duration::from_secs(3), queue.send(message))
        .await
        .map_err(display_error)?
        .map_err(display_error)
}

#[tauri::command]
pub async fn ssh_write(state: State<'_, AppState>, session_id: String, data: String) -> Ipc<()> {
    require_unlocked(&state).await?;
    let pty = state
        .pty_sessions
        .lock()
        .await
        .get(&session_id)
        .cloned()
        .ok_or("终端已退出")?;
    match pty {
        PtyHandle::Local(pty) => pty
            .lock()
            .await
            .write_input(data.as_bytes())
            .await
            .map_err(display_error),
        PtyHandle::Remote { queue, .. } => {
            remote_ssh_send(queue, SshTunnelMessage::Data(data.into_bytes())).await
        }
    }
}

#[tauri::command]
pub async fn ssh_resize(
    state: State<'_, AppState>,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Ipc<()> {
    require_unlocked(&state).await?;
    let pty = state
        .pty_sessions
        .lock()
        .await
        .get(&session_id)
        .cloned()
        .ok_or("终端已退出")?;
    match pty {
        PtyHandle::Local(pty) => pty
            .lock()
            .await
            .resize(cols, rows)
            .await
            .map_err(display_error),
        PtyHandle::Remote { queue, .. } => {
            remote_ssh_send(queue, SshTunnelMessage::Resize { cols, rows }).await
        }
    }
}

#[tauri::command]
pub async fn ssh_close(state: State<'_, AppState>, session_id: String) -> Ipc<()> {
    let pty = state.pty_sessions.lock().await.get(&session_id).cloned();
    match pty {
        Some(PtyHandle::Local(pty)) => pty.lock().await.terminate(),
        Some(PtyHandle::Remote { queue, .. }) => {
            let _ = remote_ssh_send(queue, SshTunnelMessage::Close { exit_code: None }).await;
        }
        None => {}
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn open_pip_window(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
) -> Ipc<()> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    let existing = app.get_webview_window("pip");
    let mut url = match &existing {
        Some(window) => window.url().map_err(display_error)?,
        None => reqwest::Url::parse("tauri://localhost/index.html").map_err(display_error)?,
    };
    let same_target = url
        .query_pairs()
        .any(|(key, value)| key == "deviceId" && value == device_id);
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair("pip", "1")
        .append_pair("deviceId", &device_id);
    if let Some(window) = existing {
        if !same_target {
            remove_frame_subscription(&state, "pip", None).await;
            window.navigate(url).map_err(display_error)?;
        }
        require_unlocked(&state).await?;
        window.show().map_err(display_error)?;
        window.unminimize().map_err(display_error)?;
        return window.set_focus().map_err(display_error);
    }
    let path = format!("index.html?{}", url.query().unwrap_or_default());
    let window = WebviewWindowBuilder::new(&app, "pip", WebviewUrl::App(path.into()))
        .visible(false)
        .title("Miryn 小窗")
        .inner_size(360.0, 225.0)
        .min_inner_size(240.0, 150.0)
        .decorations(false)
        .always_on_top(true)
        .resizable(true)
        .build()
        .map_err(display_error)?;
    if let Err(error) = require_unlocked(&state).await {
        let _ = window.close();
        return Err(error);
    }
    if let Some(desktop_window) = app.get_webview_window("desktop") {
        let _ = desktop_window.hide();
    }
    window.show().map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn close_pip_window(app: AppHandle, state: State<'_, AppState>) -> Ipc<()> {
    remove_frame_subscription(&state, "pip", None).await;
    if let Some(window) = app.get_webview_window("pip") {
        window.close().map_err(display_error)?;
    }
    if !state.is_locked().await {
        if let Some(desktop_window) = app.get_webview_window("desktop") {
            let _ = desktop_window.show();
            let _ = desktop_window.unminimize();
            let _ = desktop_window.set_focus();
        } else {
            crate::tray::restore(&app);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn open_desktop_window(
    app: AppHandle,
    state: State<'_, AppState>,
    session: serde_json::Value,
) -> Ipc<()> {
    let _transition = state.lock_transition.lock().await;
    require_unlocked(&state).await?;
    let device_name = session
        .get("device")
        .and_then(|d| d.get("name"))
        .and_then(|n| n.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("远端桌面");
    let title = format!("Miryn · {device_name}");
    *state.desktop_window_session.lock().await = Some(session.clone());
    if let Some(window) = app.get_webview_window("desktop") {
        let _ = window.set_title(&title);
        let _ = app.emit_to("desktop", "desktop-window-session-changed", &session);
        window.show().map_err(display_error)?;
        window.unminimize().map_err(display_error)?;
        return window.set_focus().map_err(display_error);
    }
    let window = WebviewWindowBuilder::new(
        &app,
        "desktop",
        WebviewUrl::App("index.html?desktopWindow=1".into()),
    )
    .visible(false)
    .title(&title)
    .inner_size(1280.0, 800.0)
    .min_inner_size(800.0, 520.0)
    .decorations(false)
    .resizable(true)
    .center()
    .build()
    .map_err(display_error)?;
    crate::fit_initial_window(&window);
    if let Ok(icon) = tauri::image::Image::from_bytes(include_bytes!("../icons/128x128.png")) {
        let _ = window.set_icon(icon);
    }
    if let Err(error) = require_unlocked(&state).await {
        *state.desktop_window_session.lock().await = None;
        let _ = window.close();
        return Err(error);
    }
    window.show().map_err(display_error)?;
    window.set_focus().map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn close_desktop_window(app: AppHandle, state: State<'_, AppState>) -> Ipc<()> {
    remove_frame_subscription(&state, "desktop", None).await;
    let closed_id = take_desktop_window_session_id(&state).await;
    if let Some(window) = app.get_webview_window("desktop") {
        let _ = window.hide();
        window.close().map_err(display_error)?;
    }
    if let Some(session_id) = closed_id {
        let _ = app.emit_to("main", "desktop-window-closed", session_id);
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn focus_desktop_window(app: AppHandle, state: State<'_, AppState>) -> Ipc<()> {
    require_unlocked(&state).await?;
    let Some(window) = app.get_webview_window("desktop") else {
        return Err("远控独立窗口未打开".into());
    };
    window.show().map_err(display_error)?;
    window.unminimize().map_err(display_error)?;
    window.set_focus().map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn focus_main_window(app: AppHandle, state: State<'_, AppState>) -> Ipc<()> {
    if !state.is_locked().await {
        crate::tray::restore(&app);
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub async fn get_desktop_window_session(
    state: State<'_, AppState>,
) -> Ipc<Option<serde_json::Value>> {
    if state.is_locked().await {
        return Ok(None);
    }
    if state.desktop.lock().await.is_none() {
        return Ok(None);
    }
    Ok(state.desktop_window_session.lock().await.clone())
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn window_minimize(window: WebviewWindow) -> Ipc<()> {
    window.minimize().map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn window_toggle_maximize(window: WebviewWindow) -> Ipc<()> {
    if window.is_maximized().map_err(display_error)? {
        window.unmaximize().map_err(display_error)
    } else {
        window.maximize().map_err(display_error)
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn window_close(window: WebviewWindow) -> Ipc<()> {
    window.close().map_err(display_error)
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn window_fullscreen(window: WebviewWindow, enabled: bool) -> Ipc<()> {
    window.set_fullscreen(enabled).map_err(display_error)
}

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn pick_upload_file(state: State<'_, AppState>) -> Ipc<Option<String>> {
    require_unlocked(&state).await?;
    let selected = crate::android::pick_upload().await.map_err(display_error)?;
    if let Err(error) = require_unlocked(&state).await {
        if let Some(path) = selected {
            crate::android::discard_upload(&path);
        }
        return Err(error);
    }
    Ok(selected)
}

#[cfg(target_os = "android")]
#[tauri::command]
pub fn discard_upload_file(path: String) {
    crate::android::discard_upload(&path);
}

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn pick_wireguard_conf(state: State<'_, AppState>) -> Ipc<Option<String>> {
    require_unlocked(&state).await?;
    let Some(document) = crate::android::pick_file(262144).await.map_err(display_error)? else {
        return Ok(None);
    };
    let text = tokio::fs::read_to_string(document.path()).await.map_err(display_error)?;
    require_unlocked(&state).await?;
    validate_wireguard_conf(text.clone())?;
    Ok(Some(text))
}

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn pick_file_transfer_dir(
    state: State<'_, AppState>,
) -> Ipc<Option<crate::state::FileTransferDirInfo>> {
    require_unlocked(&state).await?;
    Ok(Some(state.file_transfer_dir_choices().await))
}

#[cfg(test)]
mod transfer_tests {
    use super::TransferRegistry;

    #[tokio::test]
    async fn cancellation_targets_one_transfer_and_lock_stops_the_rest() {
        let jobs = TransferRegistry::default();
        let never = || std::future::pending::<anyhow::Result<()>>();
        let (first, second, ()) = tokio::join!(
            biased;
            jobs.run("first", never()),
            jobs.run("second", never()),
            async {
                assert!(jobs.cancel("first"));
                assert!(!jobs.cancel("first"));
                assert!(jobs.run("second", async { Ok(()) }).await.is_err());
                jobs.cancel_all();
            }
        );
        assert!(first.is_err() && second.is_err());
        assert!(jobs.0.lock().unwrap().is_empty());
        assert!(jobs.run("first", async { Ok(()) }).await.is_ok());
    }
}
