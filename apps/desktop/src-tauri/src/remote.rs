use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use miryn_host::{
    audio::{read_audio_packet, AudioCapture, AudioPlayback},
    connection::{RemoteConnection, Route},
    protocol::{
        ClientDesktopMsg, CursorShape, DesktopFrame, DesktopOptions, DesktopStatus, DisplayInfo,
        FramePixels, HostDesktopMsg, CURSOR_V1, MAX_CURSOR_PNG_BYTES, RELAY_FEEDBACK_V1,
        STREAM_TAG_AUDIO, STREAM_TAG_DESKTOP, STREAM_TAG_MIC,
    },
};
use miryn_media::vdd::validate_resolution;
use miryn_proto::{read_frame, write_frame, InputEvent, LatencyBreakdown};
use serde::Serialize;
use tauri::{
    async_runtime::JoinHandle,
    ipc::{Channel, InvokeResponseBody},
    AppHandle, Emitter, Manager,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, timeout},
};

use crate::commands::DesktopTelemetry;

const FRAME_TIMEOUT: Duration = Duration::from_secs(8);

fn record_frame(arrivals: &mut VecDeque<Instant>, now: Instant) -> f32 {
    while arrivals
        .front()
        .is_some_and(|arrival| now.duration_since(*arrival) >= Duration::from_secs(1))
    {
        arrivals.pop_front();
    }
    arrivals.push_back(now);
    arrivals.len() as f32
}
const AUDIO_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
const FRAME_HEADER_LEN: usize = 9;

pub(crate) fn desktop_frame_packet(width: u32, height: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.push(kind);
    bytes.extend_from_slice(payload);
    bytes
}

#[derive(Default)]
pub(crate) struct FrameChannels {
    subscribers: HashMap<String, Channel<InvokeResponseBody>>,
}

impl FrameChannels {
    pub(crate) fn subscribe(
        &mut self,
        label: String,
        channel: Channel<InvokeResponseBody>,
        latest: Vec<u8>,
    ) -> Result<()> {
        channel.send(InvokeResponseBody::Raw(latest))?;
        self.subscribers.insert(label, channel);
        Ok(())
    }

    pub(crate) fn subscribe_without_initial(
        &mut self,
        label: String,
        channel: Channel<InvokeResponseBody>,
    ) {
        self.subscribers.insert(label, channel);
    }

    pub(crate) fn unsubscribe(&mut self, label: &str, channel_id: Option<u32>) {
        if self
            .subscribers
            .get(label)
            .is_some_and(|channel| channel_id.is_none_or(|id| id == channel.id()))
        {
            self.subscribers.remove(label);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.subscribers.clear();
    }

    pub(crate) fn publish(&mut self, bytes: &[u8]) -> bool {
        self.subscribers.retain(|_, channel| {
            channel
                .send(InvokeResponseBody::Raw(bytes.to_vec()))
                .is_ok()
        });
        !self.subscribers.is_empty()
    }
}

#[derive(Default)]
struct FrameDelivery {
    channels: FrameChannels,
    privacy: bool,
}

struct MicTask {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl MicTask {
    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = timeout(Duration::from_secs(2), &mut self.task).await;
    }
}

impl Drop for MicTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Snapshot {
    arrived: Instant,
    bytes: Vec<u8>,
    telemetry: DesktopTelemetry,
    options: DesktopOptions,
}

impl Snapshot {
    fn new(frame: DesktopFrame, route: &'static str, network_ms: f32, fps: f32) -> Self {
        let (codec, chroma, kind, payload) = match &frame.pixels {
            FramePixels::Jpeg(jpeg) => (
                "JPEG",
                if frame.options.sharp_444 {
                    "YUV 4:4:4"
                } else {
                    "YUV 4:2:0"
                },
                1,
                jpeg.as_slice(),
            ),
            FramePixels::Rgba(rgba) => ("RGBA", "RGBA", 2, rgba.as_slice()),
            FramePixels::H264 { data, keyframe } => (
                "H.264",
                "YUV 4:2:0",
                if *keyframe { 3 } else { 4 },
                data.as_slice(),
            ),
            FramePixels::Black => ("—", "—", 0, &[][..]),
        };
        let bytes = desktop_frame_packet(frame.width, frame.height, kind, payload);
        Self {
            arrived: Instant::now(),
            telemetry: DesktopTelemetry {
                latency: LatencyBreakdown::new(frame.capture_ms, frame.encode_ms, network_ms, 0.0),
                width: frame.width,
                height: frame.height,
                fps,
                chroma,
                codec,
                vdd_active: frame.vdd_active,
                vdd_simulated: frame.vdd_simulated,
                frame_bytes: payload.len(),
                mock: false,
                route: Some(route),
            },
            bytes,
            options: frame.options,
        }
    }

    fn recovery_bytes(&self, privacy: bool) -> Vec<u8> {
        if privacy || self.options.privacy_curtain || self.arrived.elapsed() > Duration::from_secs(3)
            || !matches!(self.bytes[8], 1 | 2)
        {
            return desktop_frame_packet(self.telemetry.width, self.telemetry.height, 0, &[]);
        }
        self.bytes.clone()
    }

    fn visible_bytes(&self, privacy: bool) -> std::borrow::Cow<'_, [u8]> {
        if privacy && !self.options.privacy_curtain {
            return desktop_frame_packet(self.telemetry.width, self.telemetry.height, 0, &[])
                .into();
        }
        self.bytes.as_slice().into()
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DesktopEvent<T> {
    pub session_id: String,
    pub device_id: String,
    pub value: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteCursorEvent {
    pub css: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_url: Option<String>,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub width: u16,
    pub height: u16,
}

impl RemoteCursorEvent {
    pub(crate) fn from_shape(shape: CursorShape) -> Self {
        let data_url = if !shape.png.is_empty() && shape.png.len() <= MAX_CURSOR_PNG_BYTES {
            Some(format!("data:image/png;base64,{}", STANDARD.encode(&shape.png)))
        } else {
            None
        };
        Self {
            css: shape.css,
            data_url,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            width: shape.width,
            height: shape.height,
        }
    }
}

/// Session-local counters. A completed stream write does not imply remote delivery.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopInputDiagnostics {
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<DesktopStatus>,
    sent_moves: u64,
    sent_buttons: u64,
    sent_keys: u64,
    sent_wheels: u64,
    send_errors: u64,
    last_send_error: Option<String>,
    view_only: bool,
}

impl DesktopInputDiagnostics {
    fn written(&mut self, message: &ClientDesktopMsg) {
        match message {
            ClientDesktopMsg::Input(InputEvent::MouseMove { .. }) => self.sent_moves += 1,
            ClientDesktopMsg::Input(InputEvent::MouseButton { .. }) => self.sent_buttons += 1,
            ClientDesktopMsg::Input(InputEvent::Key { .. }) => self.sent_keys += 1,
            ClientDesktopMsg::Input(InputEvent::MouseWheel { .. }) => self.sent_wheels += 1,
            ClientDesktopMsg::SetViewOnly(value) => self.view_only = *value,
            _ => {}
        }
    }

    fn failed(&mut self, reason: &str) {
        self.send_errors += 1;
        self.last_send_error = Some(reason.to_owned());
    }
}

#[derive(Clone)]
pub(crate) struct InputSender {
    commands: mpsc::Sender<ClientDesktopMsg>,
    view_only: bool,
    diagnostics: Arc<Mutex<DesktopInputDiagnostics>>,
}

impl InputSender {
    async fn reserve(&self) -> Result<mpsc::Permit<'_, ClientDesktopMsg>> {
        let reason = match timeout(Duration::from_secs(2), self.commands.reserve()).await {
            Ok(Ok(permit)) => return Ok(permit),
            Ok(Err(_)) => "远端桌面连接已结束",
            Err(_) => "远端桌面控制通道繁忙",
        };
        self.diagnostics.lock().unwrap().failed(reason);
        bail!("{reason}")
    }

    pub(crate) async fn send_input(&self, event: InputEvent) -> Result<()> {
        if self.view_only {
            return Ok(());
        }
        self.reserve().await?.send(ClientDesktopMsg::Input(event));
        Ok(())
    }

    async fn set_paused(&self, paused: bool) -> Result<()> {
        self.update_pause(paused, miryn_media::desktop_state::is_desktop_locked)
            .await
    }

    async fn update_pause(&self, paused: bool, locked: fn() -> bool) -> Result<()> {
        if self.view_only {
            return Ok(());
        }
        let permit = match self.reserve().await {
            Ok(permit) => permit,
            Err(error) if !paused => {
                tracing::warn!(%error, "retrying input resume after unlock");
                time::sleep(Duration::from_millis(100)).await;
                if locked() {
                    bail!("系统桌面已重新锁定");
                }
                self.reserve().await?
            }
            Err(error) => return Err(error),
        };
        // The desktop can lock again while the channel is congested.
        ensure!(paused || !locked(), "系统桌面已重新锁定");
        permit.send(ClientDesktopMsg::SetViewOnly(paused));
        Ok(())
    }
}

struct Standby(tokio::task::JoinHandle<Result<RemoteConnection>>);

impl Drop for Standby {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn backup_mode(route: Route) -> Option<miryn_host::connection::BridgeMode> {
    use miryn_host::connection::BridgeMode;
    match route {
        Route::Relay => Some(BridgeMode::TcpRelayOnly),
        Route::TcpRelay => Some(BridgeMode::UdpRelayOnly),
        _ => None,
    }
}

fn timed_out(error: &anyhow::Error) -> bool {
    error.is::<time::error::Elapsed>()
        || matches!(error.downcast_ref::<quinn::ConnectionError>(), Some(quinn::ConnectionError::TimedOut))
        || error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

fn can_switch(status: Option<DesktopStatus>, options: DesktopOptions) -> bool {
    !options.privacy_curtain && status.is_some_and(|s| !s.os_locked && !s.session_locked && !s.privacy)
}

pub struct RemoteDesktop {
    standby: Option<Standby>,
    pub session_id: String,
    input_stats: Arc<Mutex<DesktopInputDiagnostics>>,
    pub device_id: String,
    pub connection: RemoteConnection,
    commands: mpsc::Sender<ClientDesktopMsg>,
    view_only: bool,
    frames: watch::Receiver<Arc<Snapshot>>,
    delivery: Arc<Mutex<FrameDelivery>>,
    options: DesktopOptions,
    displays: Arc<Mutex<Vec<DisplayInfo>>>,
    wireless_ready: Arc<Mutex<Option<oneshot::Sender<DisplayInfo>>>>,
    task: JoinHandle<()>,
    lifetime: watch::Receiver<()>,
    audio_enabled: Arc<AtomicBool>,
    resume_audio: bool,
    audio_task: Mutex<Option<JoinHandle<()>>>,
    mic_task: tokio::sync::Mutex<Option<MicTask>>,
}

impl RemoteDesktop {
    pub(crate) fn prepare_standby(&mut self, app: AppHandle, plan: Option<crate::bridge::RelayPlan>) {
        let (Some(plan), Some(mode)) = (plan, backup_mode(self.connection.route)) else { return };
        let target = self.device_id.clone();
        let diagnostics = self.input_stats.clone();
        let options = self.options;
        self.standby = Some(Standby(tokio::spawn(async move {
            // Wait for the primary's first policy report before opening any spare.
            timeout(Duration::from_secs(3), async {
                while diagnostics.lock().unwrap().host.is_none() {
                    time::sleep(Duration::from_millis(50)).await;
                }
            }).await?;
            ensure!(can_switch(diagnostics.lock().unwrap().host, options), "当前桌面状态不允许切换");
            let state = app.state::<crate::state::AppState>();
            timeout(Duration::from_secs(17), plan.prepare(&state, &target, mode)).await?
        })));
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.task.inner().is_finished()
    }

    pub async fn start(
        app: AppHandle,
        connection: RemoteConnection,
        session_id: String,
        device_id: String,
        sharp_444: bool,
        vdd: bool,
        view_only: bool,
    ) -> Result<Self> {
        let route = connection.route.desktop_label();
        let udp_relay = connection.route == Route::Relay;
        let relay = matches!(connection.route, Route::Relay | Route::TcpRelay);
        let (mut send, mut recv) = timeout(FRAME_TIMEOUT, async {
            let (mut send, recv) = connection.open_stream(STREAM_TAG_DESKTOP, 10).await?;
            write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444, vdd }).await?;
            if view_only {
                write_frame(&mut send, &ClientDesktopMsg::SetViewOnly(true)).await?;
            }
            if relay {
                write_frame(&mut send, &ClientDesktopMsg::Ping {
                    seq: RELAY_FEEDBACK_V1, sent_ms: 0,
                }).await?;
            }
            write_frame(&mut send, &ClientDesktopMsg::Ping {
                seq: CURSOR_V1, sent_ms: 0,
            }).await?;
            Ok::<_, anyhow::Error>((send, recv))
        }).await.with_context(|| {
            if udp_relay {
                miryn_host::connection::note_udp_relay_timeout(&device_id);
                "UDP 中继打开桌面超时，重新连接将优先尝试 TCP 中继"
            } else { "打开远端桌面通道超时" }
        })??;
        let mut first_displays = Vec::new();
        let mut host = None;
        let frame = timeout(FRAME_TIMEOUT, async {
            loop {
                match read_frame::<_, HostDesktopMsg>(&mut recv).await? {
                    HostDesktopMsg::Frame(frame) => break Ok(frame),
                    HostDesktopMsg::Error(error) => bail!("{error}"),
                    HostDesktopMsg::Displays(items) => first_displays = items,
                    HostDesktopMsg::Status(status) if relay => host = Some(status),
                    HostDesktopMsg::Status(_) => {}
                    HostDesktopMsg::VirtualDisplayReady(info) => {
                        remember_display(&mut first_displays, info);
                    }
                    HostDesktopMsg::Clipboard(_)
                    | HostDesktopMsg::Pong { .. }
                    | HostDesktopMsg::Cursor(_) => {}
                }
            }
        })
        .await
        .with_context(|| {
            if udp_relay {
                miryn_host::connection::note_udp_relay_timeout(&device_id);
                "UDP 中继首帧超时，重新连接将优先尝试 TCP 中继"
            } else { "等待远端桌面画面超时" }
        })??;
        let first_frame_at = Instant::now();
        let mut received_id = frame.frame_id;
        let (receipt, mut receipts) = watch::channel(0u64);
        let mut feedback_enabled = host.is_some();
        if feedback_enabled {
            receipt.send_replace(received_id);
        }
        let options = frame.options;
        let mut latency = connection.connection.rtt().as_secs_f32() * 500.0;
        let (latest, frames) = watch::channel(Arc::new(Snapshot::new(frame, route, latency, 1.0)));
        let delivery = Arc::new(Mutex::new(FrameDelivery::default()));
        let publishing = Arc::clone(&delivery);
        let (commands, mut queued) = mpsc::channel(64);
        let began = Instant::now();
        let displays = Arc::new(Mutex::new(first_displays));
        let display_cache = Arc::clone(&displays);
        let wireless_ready = Arc::new(Mutex::new(None::<oneshot::Sender<DisplayInfo>>));
        let ready_reply = Arc::clone(&wireless_ready);
        let target = device_id.clone();
        let session = session_id.clone();
        let input_stats = Arc::new(Mutex::new(DesktopInputDiagnostics {
            host, view_only, ..Default::default()
        }));
        let written = input_stats.clone();
        let (alive, lifetime) = watch::channel(());
        let owner = commands.downgrade();
        let task = tauri::async_runtime::spawn(async move {
            let _alive = alive;
            let result: Result<()> = tokio::select! {
                result = async {
                    let mut pings = time::interval(Duration::from_secs(if relay { 1 } else { 2 }));
                    pings.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
                    let mut seq = 0;
                    loop {
                        let next = tokio::select! {
                            biased;
                            result = receipts.changed() => {
                                result?;
                                ClientDesktopMsg::FrameAck(*receipts.borrow_and_update())
                            }
                            _ = pings.tick() => {
                                seq += 1;
                                ClientDesktopMsg::Ping { seq, sent_ms: began.elapsed().as_millis() as u64 }
                            }
                            message = queued.recv() => {
                                let Some(message) = message else { break; };
                                message
                            }
                        };
                        let stopping = matches!(next, ClientDesktopMsg::Stop);
                        let result = timeout(Duration::from_secs(4), write_frame(&mut send, &next))
                            .await.with_context(|| {
                                if udp_relay {
                                    miryn_host::connection::note_udp_relay_timeout(&target);
                                    "UDP 中继写入超时，重新连接将优先尝试 TCP 中继"
                                } else { "桌面控制通道写入超时" }
                            })?;
                        if matches!(next, ClientDesktopMsg::Input(_) | ClientDesktopMsg::SetViewOnly(_)) {
                            let mut stats = written.lock().unwrap();
                            if result.is_ok() {
                                stats.written(&next);
                            } else {
                                stats.failed("桌面输入写流失败");
                                tracing::warn!("desktop input stream write failed");
                            }
                        }
                        result?;
                        if stopping { break; }
                    }
                    send.finish()?;
                    Ok(())
                } => result,
                result = async {
                    let mut arrivals = VecDeque::from([first_frame_at]);
                    let mut telemetry_at = None;
                    let mut heartbeat = time::Instant::now();
                    loop {
                        // Expiry ends the stream. Never restart a partially read message.
                        let message = time::timeout_at(heartbeat + Duration::from_secs(if relay { 6 } else { 12 }), read_frame(&mut recv))
                            .await.with_context(|| {
                                if udp_relay {
                                    miryn_host::connection::note_udp_relay_timeout(&target);
                                    "UDP 中继心跳超时，重新连接将优先尝试 TCP 中继"
                                } else { "远端桌面心跳超时，请重新连接" }
                            })??;
                        match message {
                            HostDesktopMsg::Frame(frame) => {
                                received_id = frame.frame_id;
                                if feedback_enabled {
                                    receipt.send_replace(received_id);
                                }
                                let now = Instant::now();
                                let fps = record_frame(&mut arrivals, now);
                                let snapshot = Arc::new(Snapshot::new(frame, route, latency, fps));
                                if let Some(state) = app.try_state::<crate::state::AppState>() {
                                    if state.system_locked.load(Ordering::Acquire) || state.client_lock.is_locked().await {
                                        // Keep option acknowledgements current without publishing frames to webviews.
                                        latest.send_replace(snapshot);
                                        continue;
                                    }
                                }
                                let channel_active = {
                                    let mut delivery = publishing.lock().unwrap();
                                    latest.send_replace(snapshot.clone());
                                    let bytes = snapshot.visible_bytes(delivery.privacy);
                                    delivery.channels.publish(&bytes)
                                };
                                if !channel_active || telemetry_at.is_none_or(|last| now.duration_since(last) >= TELEMETRY_INTERVAL) {
                                    telemetry_at = Some(now);
                                    desktop_event(&app, &session_id, &target, "desktop-frame-ready", snapshot.telemetry.clone());
                                }
                            }
                            HostDesktopMsg::Status(status) => {
                                if relay {
                                    if !feedback_enabled {
                                        feedback_enabled = true;
                                        receipt.send_replace(received_id);
                                    }
                                    written.lock().unwrap().host = Some(status);
                                }
                            }
                            HostDesktopMsg::Pong { seq, echo_ms } => {
                                if matches!(
                                    seq,
                                    RELAY_FEEDBACK_V1 | miryn_host::protocol::VIEWPORT_V1 | CURSOR_V1
                                ) {
                                    continue;
                                }
                                heartbeat = time::Instant::now();
                                latency = (began.elapsed().as_millis() as u64).saturating_sub(echo_ms) as f32 * 0.5;
                            }
                            HostDesktopMsg::Error(error) => bail!("{error}"),
                            HostDesktopMsg::Displays(items) => {
                                display_cache.lock().unwrap().clone_from(&items);
                                desktop_event(&app, &session_id, &target, "remote-displays", items);
                            }
                            HostDesktopMsg::VirtualDisplayReady(info) => {
                                remember_display(&mut display_cache.lock().unwrap(), info.clone());
                                if let Some(reply) = ready_reply.lock().unwrap().take() {
                                    let _ = reply.send(info);
                                }
                            }
                            HostDesktopMsg::Clipboard(text) => {
                                if let Some(state) = app.try_state::<crate::state::AppState>() {
                                    if !state.is_locked().await {
                                        desktop_event(&app, &session_id, &target, "remote-clipboard", text);
                                    }
                                }
                            }
                            HostDesktopMsg::Cursor(shape) => {
                                if let Some(state) = app.try_state::<crate::state::AppState>() {
                                    if !state.is_locked().await {
                                        desktop_event(
                                            &app,
                                            &session_id,
                                            &target,
                                            "remote-cursor",
                                            RemoteCursorEvent::from_shape(shape),
                                        );
                                    }
                                }
                            }
                        }
                    }
                } => result,
            };
            ready_reply.lock().unwrap().take();
            if let Err(error) = result {
                // Retire the entire old input queue. Never replay input across transports.
                drop(queued);
                if relay && timed_out(&error) {
                    if let Some(owner) = owner.upgrade() {
                        if switch_path(&app, &session_id, &target, &owner).await {
                            return;
                        }
                    }
                }
                tracing::debug!(%error, "remote desktop stream ended");
                desktop_event(&app, &session_id, &target, "desktop-session-ended", error.to_string());
            }
        });
        let audio_enabled = Arc::new(AtomicBool::new(!relay));
        let audio_task = (!relay).then(|| spawn_audio(connection.clone(), lifetime.clone(), audio_enabled.clone()));
        Ok(Self {
            standby: None,
            session_id: session,
            input_stats,
            device_id,
            connection,
            commands,
            view_only,
            frames,
            delivery,
            options,
            displays,
            wireless_ready,
            task,
            lifetime,
            audio_enabled,
            resume_audio: false,
            audio_task: Mutex::new(audio_task),
            mic_task: tokio::sync::Mutex::new(None),
        })
    }

    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.lock().unwrap().clone()
    }

    pub async fn set_virtual_resolution(
        &self,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<()> {
        self.require_display_control()?;
        validate_resolution(width, height, refresh_hz)?;
        self.send(ClientDesktopMsg::SetVirtualResolution {
            width,
            height,
            refresh_hz,
        })
        .await
    }

    pub async fn clear_virtual_resolution(&self) -> Result<()> {
        self.require_display_control()?;
        self.send(ClientDesktopMsg::ClearVirtualResolution).await
    }

    pub async fn enable_wireless_display(
        &self,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<DisplayInfo> {
        self.require_display_control()?;
        validate_resolution(width, height, refresh_hz)?;
        let (reply, ready) = oneshot::channel();
        {
            let mut pending = self.wireless_ready.lock().unwrap();
            ensure!(pending.is_none(), "正在等待远端确认上一次无线副屏请求");
            *pending = Some(reply);
        }
        if let Err(error) = self
            .send(ClientDesktopMsg::ExtendVirtualDisplay {
                width,
                height,
                refresh_hz,
            })
            .await
        {
            self.wireless_ready.lock().unwrap().take();
            return Err(error);
        }
        // Keep a timed-out reply slot until the stream drains the corresponding message.
        let mut lifetime = self.lifetime.clone();
        tokio::select! {
            result = timeout(Duration::from_secs(5), ready) => {
                result.context("等待远端无线副屏确认超时")?.context("远端桌面连接已结束")
            }
            _ = lifetime.changed() => bail!("远端桌面连接已结束"),
        }
    }

    pub async fn disable_wireless_display(&self) -> Result<()> {
        self.require_display_control()?;
        self.send(ClientDesktopMsg::RemoveVirtualDisplay).await
    }

    fn require_display_control(&self) -> Result<()> {
        ensure!(!self.view_only, "只读观看模式下无法更改远端显示设置");
        Ok(())
    }

    pub fn telemetry(&self) -> Result<DesktopTelemetry> {
        self.frames.has_changed().context("远端桌面连接已结束")?;
        Ok(self.frames.borrow().telemetry.clone())
    }

    pub(crate) fn is_active(&self) -> bool {
        self.frames.has_changed().is_ok()
    }

    pub fn frame(&self) -> Vec<u8> {
        self.frames
            .borrow()
            .visible_bytes(self.options.privacy_curtain)
            .into_owned()
    }

    /// A fallback reader needs a complete image from this session.
    pub(crate) fn recovery_frame(&self) -> Vec<u8> {
        let delivery = self.delivery.lock().unwrap();
        let frame = self.frames.borrow();
        frame.recovery_bytes(delivery.privacy || self.options.privacy_curtain)
    }

    pub(crate) async fn subscribe_frames(
        &self,
        label: String,
        channel: Channel<InvokeResponseBody>,
        fresh_only: bool,
    ) -> Result<()> {
        let needs_idr = {
            let mut delivery = self.delivery.lock().unwrap();
            let latest = self.frames.borrow();
            let stale = fresh_only && latest.arrived.elapsed() > Duration::from_secs(3);
            if stale && !delivery.privacy && !latest.options.privacy_curtain {
                // Do not flash a synthetic black frame on re-subscription; wait for the requested IDR.
                delivery.channels.subscribe_without_initial(label, channel);
                true
            } else {
                let bytes = latest.visible_bytes(delivery.privacy).into_owned();
                let needs_idr = bytes[8] == 4;
                delivery.channels.subscribe(label, channel, bytes)?;
                needs_idr
            }
        };
        if needs_idr {
            self.send(ClientDesktopMsg::RequestKeyframe).await?;
        }
        Ok(())
    }

    pub(crate) fn unsubscribe_frames(&self, label: &str, channel_id: Option<u32>) {
        self.delivery
            .lock()
            .unwrap()
            .channels
            .unsubscribe(label, channel_id);
    }

    pub(crate) fn clear_frame_subscriptions(&self) {
        self.delivery.lock().unwrap().channels.clear();
    }

    pub async fn options(&mut self, options: DesktopOptions) -> Result<DesktopTelemetry> {
        if options.privacy_curtain { self.standby.take(); }
        {
            let mut delivery = self.delivery.lock().unwrap();
            if options.privacy_curtain && !delivery.privacy {
                let latest = self.frames.borrow();
                delivery.channels.publish(&latest.visible_bytes(true));
            }
            delivery.privacy = options.privacy_curtain;
        }
        self.options = options;
        self.send(ClientDesktopMsg::SetOptions(options)).await?;
        let snapshot = timeout(
            FRAME_TIMEOUT,
            self.frames.wait_for(|frame| frame.options == options),
        )
        .await
        .context("等待远端桌面更新超时")??;
        Ok(snapshot.telemetry.clone())
    }

    pub async fn send(&self, message: ClientDesktopMsg) -> Result<()> {
        timeout(Duration::from_secs(2), self.commands.send(message))
            .await
            .context("远端桌面控制通道繁忙")?
            .map_err(|_| anyhow::anyhow!("远端桌面连接已结束"))
    }

    pub(crate) fn input_diagnostics(&self) -> DesktopInputDiagnostics {
        self.input_stats.lock().unwrap().clone()
    }

    pub(crate) async fn pause_for_lock(&mut self) {
        self.standby.take();
        self.resume_audio |= self.audio_enabled.swap(false, Ordering::Relaxed);
        if let Some(task) = self.audio_task.get_mut().unwrap().take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.mic_task.get_mut().take() {
            task.stop().await;
        }
        if let Err(error) = self.input_sender().set_paused(true).await {
            tracing::warn!(%error, "could not pause remote input");
        }
    }

    pub(crate) async fn resume_after_unlock(&mut self, app: &AppHandle) {
        if let Err(error) = self.input_sender().set_paused(false).await {
            tracing::warn!(%error, "could not restore remote input after unlock");
            desktop_event(
                app,
                &self.session_id,
                &self.device_id,
                "desktop-input-error",
                format!("远控输入恢复失败，请重新连接（{error}）"),
            );
        }
        if std::mem::take(&mut self.resume_audio) {
            self.set_audio_enabled(true);
        }
    }

    pub(crate) fn input_sender(&self) -> InputSender {
        InputSender {
            commands: self.commands.clone(),
            view_only: self.view_only,
            diagnostics: self.input_stats.clone(),
        }
    }

    pub fn set_audio_enabled(&self, enabled: bool) -> bool {
        self.audio_enabled.store(enabled, Ordering::Relaxed);
        let mut task = self.audio_task.lock().unwrap();
        if !enabled {
            if let Some(task) = task.take() {
                task.abort();
            }
            return false;
        }
        if enabled && task.as_ref().is_none_or(|task| task.inner().is_finished()) {
            *task = Some(spawn_audio(
                self.connection.clone(),
                self.lifetime.clone(),
                self.audio_enabled.clone(),
            ));
        }
        enabled
    }

    pub async fn set_mic_enabled(&self, enabled: bool) -> Result<bool> {
        ensure!(!self.view_only, "只读观看模式下已禁用麦克风远传");
        let mut active = self.mic_task.lock().await;
        if !enabled {
            if let Some(task) = active.take() {
                task.stop().await;
            }
            return Ok(false);
        }
        if active
            .as_ref()
            .is_some_and(|mic| !mic.task.inner().is_finished())
        {
            return Ok(true);
        }
        active.take();
        let mut lifetime = self.lifetime.clone();
        let (send, recv, capture) = tokio::select! {
            biased;
            _ = lifetime.changed() => bail!("远端桌面连接已结束"),
            result = async {
                let (send, recv) = timeout(Duration::from_secs(3), self.connection.open_stream(STREAM_TAG_MIC, 5))
                    .await.context("打开远端麦克风通道超时")??;
                let capture = AudioCapture::microphone().await?;
                Ok::<_, anyhow::Error>((send, recv, capture))
            } => result?,
        };
        let (stop, stopping) = oneshot::channel();
        let task = tauri::async_runtime::spawn(async move {
            if let Err(error) = send_mic(send, recv, capture, stopping, lifetime).await {
                tracing::debug!(%error, "microphone forwarding ended");
            }
        });
        *active = Some(MicTask {
            stop: Some(stop),
            task,
        });
        Ok(true)
    }

    pub async fn stop(&mut self) {
        self.standby.take();
        if let Some(mic) = self.mic_task.get_mut().take() {
            mic.stop().await;
        }
        self.abort_audio();
        let _ = self.send(ClientDesktopMsg::Stop).await;
        let _ = timeout(Duration::from_secs(2), &mut self.task).await;
    }

    fn abort_audio(&mut self) {
        if let Some(task) = self.audio_task.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

// The current session task owns this future. Closing that session cancels the
// handoff, even while waiting for the peer to release the old desktop stream.
fn switch_path<'a>(
    app: &'a AppHandle, session: &'a str, target: &'a str,
    owner: &'a mpsc::Sender<ClientDesktopMsg>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
    Box::pin(async move {
        use crate::state::{ActiveDesktop, AppState};
        let state = app.state::<AppState>();
        if state.is_locked().await { return false; }
        let (mut standby, options, view_only, audio_enabled) = {
            let mut active = state.desktop.lock().await;
            let Some(ActiveDesktop::Remote(old)) = active.as_mut() else { return false };
            if !owner.same_channel(&old.commands) ||
                !can_switch(old.input_diagnostics().host, old.options) { return false; }
            let Some(standby) = old.standby.take() else { return false };
            old.connection.close();
            (standby, old.options, old.view_only, old.audio_enabled.load(Ordering::Relaxed))
        };
        desktop_event(app, session, target, "desktop-switching", true);
        let Ok(Ok(Ok(conn))) = timeout(Duration::from_secs(4), &mut standby.0).await else {
            return false;
        };
        if conn.connection.close_reason().is_some() || state.is_locked().await { return false; }
        let start = async {
            loop {
                let result = RemoteDesktop::start(
                    app.clone(), conn.clone(), session.to_owned(), target.to_owned(),
                    options.sharp_444, options.vdd, view_only,
                ).await;
                match result {
                    Err(err) if err.to_string() == "远端桌面已有活动会话" => {
                        time::sleep(Duration::from_millis(300)).await;
                        if state.is_locked().await { bail!("桌面已锁定"); }
                    }
                    result => return result,
                }
            }
        };
        let Ok(Ok(next)) = timeout(Duration::from_secs(12), start).await else { return false };
        // The first frame can overtake the status reply on a fresh stream.
        if timeout(Duration::from_secs(2), async {
            while next.input_diagnostics().host.is_none() && !next.is_finished() {
                time::sleep(Duration::from_millis(30)).await;
            }
        }).await.is_err() { return false; }
        let mut active = state.desktop.lock().await;
        let Some(ActiveDesktop::Remote(old)) = active.as_mut() else { return false };
        if state.is_locked().await || !owner.same_channel(&old.commands)
            || old.options != options || next.is_finished()
            || !can_switch(next.input_diagnostics().host, next.options) { return false; }
        {
            let mut delivery = next.delivery.lock().unwrap();
            delivery.channels = std::mem::take(&mut old.delivery.lock().unwrap().channels);
            let frame = next.frames.borrow();
            let bytes = frame.visible_bytes(delivery.privacy);
            delivery.channels.publish(&bytes);
        }
        *old = next;
        if audio_enabled { old.set_audio_enabled(true); }
        desktop_event(app, session, target, "desktop-switching", false);
        true
    })
}

impl Drop for RemoteDesktop {
    fn drop(&mut self) {
        self.mic_task.get_mut().take();
        self.abort_audio();
        self.connection.close();
        self.task.abort();
    }
}

fn remember_display(displays: &mut Vec<DisplayInfo>, info: DisplayInfo) {
    if let Some(display) = displays
        .iter_mut()
        .find(|display| display.index == info.index)
    {
        *display = info;
    } else {
        displays.push(info);
    }
}

fn spawn_audio(
    connection: RemoteConnection,
    mut lifetime: watch::Receiver<()>,
    enabled: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        tokio::select! {
            _ = lifetime.changed() => {},
            result = play_remote_audio(&connection, enabled) => {
                if let Err(error) = result {
                    tracing::debug!(%error, "remote audio ended");
                }
            }
        }
    })
}

async fn play_remote_audio(connection: &RemoteConnection, enabled: Arc<AtomicBool>) -> Result<()> {
    let (mut send, mut recv) = connection.open_stream(STREAM_TAG_AUDIO, 5).await?;
    send.finish()?;
    let mut playback = None;
    while let Some(packet) = read_audio_packet(&mut recv).await? {
        if !enabled.load(Ordering::Relaxed) {
            playback = None;
            continue;
        }
        let output = match &mut playback {
            Some(output) => output,
            slot => slot.insert(AudioPlayback::default_output(enabled.clone()).await?),
        };
        if enabled.load(Ordering::Relaxed) {
            output.push(&packet.pcm_i16_le)?;
        }
    }
    Ok(())
}

async fn send_mic(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    mut capture: AudioCapture,
    mut stopping: oneshot::Receiver<()>,
    mut lifetime: watch::Receiver<()>,
) -> Result<()> {
    loop {
        let packet = tokio::select! {
            biased;
            _ = &mut stopping => break,
            _ = lifetime.changed() => break,
            result = recv.read_chunk(1, true) => {
                result?;
                break;
            }
            packet = capture.recv() => packet,
        };
        let Some(packet) = packet else {
            break;
        };
        match timeout(AUDIO_WRITE_TIMEOUT, write_frame(&mut send, &packet)).await {
            Ok(Ok(())) => {}
            error => {
                let _ = send.reset(1u32.into());
                return error.context("远端麦克风通道写入超时")?.map_err(Into::into);
            }
        }
    }
    drop(capture);
    send.finish()?;
    let _ = timeout(Duration::from_millis(400), recv.read_chunk(1, true)).await;
    Ok(())
}

pub(crate) fn desktop_event<T: Clone + Serialize>(
    app: &AppHandle,
    session_id: &str,
    device_id: &str,
    name: &str,
    value: T,
) {
    let event = DesktopEvent {
        session_id: session_id.into(),
        device_id: device_id.into(),
        value,
    };
    if name == "desktop-frame-ready" {
        let _ = app.emit_to("pip", name, &event);
    }
    let _ = app.emit_to("desktop", name, &event);
    let _ = app.emit_to("main", name, event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_never_overrides_lock_privacy_or_peer_disconnect() {
        use miryn_host::connection::BridgeMode;
        assert_eq!(backup_mode(Route::Relay), Some(BridgeMode::TcpRelayOnly));
        assert_eq!(backup_mode(Route::TcpRelay), Some(BridgeMode::UdpRelayOnly));
        assert!(backup_mode(Route::Direct).is_none());
        let mut opts = DesktopOptions { vdd: false, sharp_444: true, privacy_curtain: false };
        assert!(!can_switch(None, opts));
        let mut status = DesktopStatus::default();
        assert!(can_switch(Some(status), opts));
        status.session_locked = true;
        assert!(!can_switch(Some(status), opts));
        status.session_locked = false;
        status.os_locked = true;
        assert!(!can_switch(Some(status), opts));
        opts.privacy_curtain = true;
        assert!(!can_switch(Some(DesktopStatus::default()), opts));
        assert!(!timed_out(&anyhow::anyhow!("peer stopped")));
        assert!(timed_out(&anyhow::Error::new(quinn::ConnectionError::TimedOut)));
    }

    #[tokio::test]
    async fn input_counts_writes_not_enqueues_and_retains_no_content() {
        let (commands, mut rx) = mpsc::channel(1);
        let sender = InputSender {
            commands,
            view_only: false,
            diagnostics: Default::default(),
        };
        sender
            .send_input(InputEvent::MouseMove {
                x: 1234,
                y: 5678,
                normalized: true,
            })
            .await
            .unwrap();
        let msg = rx.recv().await.unwrap();
        let mut stats = sender.diagnostics.lock().unwrap();
        assert_eq!(stats.sent_moves, 0);
        stats.written(&msg);
        stats.written(&ClientDesktopMsg::SetViewOnly(true));
        stats.written(&ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: miryn_proto::MouseButton::Left,
            pressed: true,
        }));
        stats.written(&ClientDesktopMsg::Input(InputEvent::MouseWheel {
            dx: 0,
            dy: 1,
        }));
        stats.written(&ClientDesktopMsg::Input(InputEvent::Key {
            code: "KeyA".into(),
            pressed: true,
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
        }));
        assert_eq!(
            serde_json::to_value(&*stats).unwrap(),
            serde_json::json!({
                "sentMoves":1, "sentButtons":1, "sentKeys":1, "sentWheels":1,
                "sendErrors":0, "lastSendError":null, "viewOnly":true
            })
        );
    }

    #[tokio::test]
    async fn resume_preserves_manual_read_only_and_retries_once_unless_relocked() {
        let (commands, mut rx) = mpsc::channel(1);
        let mut sender = InputSender {
            commands,
            view_only: true,
            diagnostics: Default::default(),
        };
        sender.update_pause(false, || false).await.unwrap();
        assert!(rx.try_recv().is_err());
        sender.view_only = false;
        assert!(sender.update_pause(false, || true).await.is_err());
        assert!(rx.try_recv().is_err());
        sender.update_pause(false, || false).await.unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientDesktopMsg::SetViewOnly(false))
        ));
        drop(rx);
        assert!(sender.update_pause(false, || false).await.is_err());
        assert_eq!(sender.diagnostics.lock().unwrap().send_errors, 2);
        assert!(sender.update_pause(false, || true).await.is_err());
        assert_eq!(sender.diagnostics.lock().unwrap().send_errors, 3);
    }

    #[test]
    fn desktop_event_identifies_the_session_and_device() {
        let event = DesktopEvent {
            session_id: "session".into(),
            device_id: "peer".into(),
            value: "ended",
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({"sessionId": "session", "deviceId": "peer", "value": "ended"})
        );
    }

    #[test]
    fn cursor_event_encodes_custom_png_and_omits_empty_png() {
        let std_event = RemoteCursorEvent::from_shape(CursorShape::standard("text"));
        assert_eq!(std_event.css, "text");
        assert!(std_event.data_url.is_none());

        let custom = RemoteCursorEvent::from_shape(CursorShape {
            css: "auto".into(),
            png: vec![137, 80, 78, 71],
            hotspot_x: 3,
            hotspot_y: 5,
            width: 32,
            height: 32,
        });
        assert_eq!(custom.data_url.as_deref(), Some("data:image/png;base64,iVBORw=="));
        assert_eq!((custom.hotspot_x, custom.hotspot_y), (3, 5));
    }

    #[test]
    fn frame_rate_counts_all_arrivals_in_the_last_second() {
        let start = Instant::now();
        let mut arrivals = VecDeque::new();
        for index in 0..120 {
            let offset = Duration::from_millis(index * 1000 / 120);
            assert_eq!(
                record_frame(&mut arrivals, start + offset),
                index as f32 + 1.0
            );
        }
        assert_eq!(
            record_frame(&mut arrivals, start + Duration::from_secs(1)),
            120.0
        );
        assert_eq!(
            record_frame(&mut arrivals, start + Duration::from_secs(2)),
            1.0
        );
        assert_eq!(
            record_frame(&mut arrivals, start + Duration::from_secs(2)),
            2.0
        );
    }

    #[test]
    fn frame_envelope_and_channel_preserve_codec_and_payload() -> Result<()> {
        let pixels = [
            (FramePixels::Black, 0, "—"),
            (FramePixels::Jpeg(vec![9]), 1, "JPEG"),
            (FramePixels::Rgba(vec![9]), 2, "RGBA"),
            (
                FramePixels::H264 {
                    data: vec![9],
                    keyframe: true,
                },
                3,
                "H.264",
            ),
            (
                FramePixels::H264 {
                    data: vec![9],
                    keyframe: false,
                },
                4,
                "H.264",
            ),
        ];
        let mut channels = FrameChannels::default();
        let (send, recv) = std::sync::mpsc::channel();
        let channel = Channel::new(move |body| {
            send.send(body).unwrap();
            Ok(())
        });
        channels.subscribe("main".into(), channel, desktop_frame_packet(10, 20, 0, &[]))?;
        let read = || {
            let InvokeResponseBody::Raw(bytes) = recv.try_recv().unwrap() else {
                panic!("expected raw frame");
            };
            bytes
        };
        assert_eq!(read(), [10, 0, 0, 0, 20, 0, 0, 0, 0]);
        for (pixels, kind, codec) in pixels {
            let mut snapshot = Snapshot::new(
                DesktopFrame {
                    frame_id: 1,
                    width: 2560,
                    height: 1440,
                    pixels,
                    capture_ms: 0.0,
                    encode_ms: 0.0,
                    options: DesktopOptions {
                        sharp_444: true,
                        privacy_curtain: false,
                        vdd: false,
                    },
                    vdd_active: false,
                    vdd_simulated: false,
                },
                "direct",
                0.0,
                120.0,
            );
            assert_eq!(snapshot.telemetry.codec, codec);
            assert_eq!(snapshot.recovery_bytes(false)[8], if kind <= 2 { kind } else { 0 });
            assert_eq!(snapshot.recovery_bytes(true)[8], 0);
            snapshot.arrived -= Duration::from_secs(4);
            assert_eq!(snapshot.recovery_bytes(false)[8], 0);
            assert!(channels.publish(&snapshot.bytes));
            let pushed = read();
            assert_eq!(pushed, snapshot.bytes);
            assert_eq!(&pushed[..9], &[0, 10, 0, 0, 160, 5, 0, 0, kind]);
            assert_eq!(&pushed[9..], if kind == 0 { &[][..] } else { &[9][..] });
            assert_eq!(
                snapshot.visible_bytes(true).as_ref(),
                &[0, 10, 0, 0, 160, 5, 0, 0, 0]
            );
        }
        Ok(())
    }
}
