mod cursor;
mod gdi;

use std::{
    sync::{mpsc as control, Arc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use miryn_media::{
    capture::windows_dxgi::{BgraFrame, DxgiCapturer},
    desktop_state::{
        is_desktop_locked, is_input_desktop_accessible, ScopedInputDesktop, ThreadDesktopTracker,
    },
    mf_h264::{AccessUnit, MfH264Encoder},
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::protocol::CursorShape;

use super::{
    encode_jpeg, fit_dimensions, CaptureVideo, CapturedFrame, FramePixels, JpegScratch, PixelSource,
};

const KEEPALIVE: Duration = Duration::from_millis(500);
const REOPEN_DELAY: Duration = Duration::from_millis(250);
const GDI_FALLBACK_DELAY: Duration = Duration::from_millis(250);
const PENDING_PLACEHOLDER_DELAY: Duration = Duration::from_millis(1500);
const FAILURES_BEFORE_RESCAN: u8 = 3;
const IDLE_PROBE: Duration = Duration::from_secs(3);

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

struct HighResTimer;

impl HighResTimer {
    fn enable() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

pub(super) struct NativeCapture {
    dimensions: (u32, u32),
    allow_secure_desktop: bool,
    control: control::Sender<Option<CaptureSource>>,
    raw: watch::Receiver<CaptureState>,
    display_failures: watch::Receiver<Option<String>>,
    cursor: watch::Receiver<Option<CursorShape>>,
    encoder: mpsc::Sender<Request>,
    polling: Option<(u64, u32)>,
    output: Option<String>,
    source: u64,
    resolution: Option<(u32, u32)>,
    in_placeholder: bool,
    last_placeholder: Option<Instant>,
    pending_since: Option<Instant>,
    placeholder_since: Option<Instant>,
    retry_compat_at: Option<Instant>,
}

struct CaptureSource {
    generation: u64,
    output: Option<String>,
    fps: u32,
}

#[derive(Clone)]
struct RawCapture {
    generation: u64,
    sequence: u64,
    surface: Arc<BgraFrame>,
    capture_ms: f32,
}

#[derive(Clone)]
enum CaptureState {
    Pending,
    Locked,
    Unavailable,
    Frame(RawCapture),
}

struct Request {
    raw: RawCapture,
    resolution: Option<(u32, u32)>,
    bounds: (u32, u32),
    sharp: bool,
    video: CaptureVideo,
    reset_encoder: bool,
    reply: oneshot::Sender<Result<Option<CapturedFrame>>>,
}

fn capture_blocked(allow_secure_desktop: bool) -> bool {
    if allow_secure_desktop {
        !is_input_desktop_accessible()
    } else {
        is_desktop_locked()
    }
}

impl NativeCapture {
    pub(super) fn new(lock_tx: Arc<watch::Sender<bool>>, allow_secure_desktop: bool) -> Result<Self> {
        let initial_locked = capture_blocked(allow_secure_desktop);
        update_lock_watch(&lock_tx, initial_locked);
        // Create all duplication objects on the capture worker. A stuck GPU
        // driver must not prevent the independent JPEG path from starting.
        let dimensions = DxgiCapturer::enumerate_displays()
            .ok()
            .and_then(|list| list.into_iter().find(|d| d.primary))
            .map(|d| (d.width, d.height))
            .unwrap_or((1920, 1080));
        let (control, commands) = control::channel();
        let initial_state = if initial_locked {
            CaptureState::Locked
        } else {
            CaptureState::Pending
        };
        let (latest, raw) = watch::channel(initial_state);
        let (failed, display_failures) = watch::channel(None);
        let (cursor_tx, cursor) = watch::channel(None);
        let (encoder, mut requests) = mpsc::channel::<Request>(1);
        thread::Builder::new()
            .name("miryn-dxgi".into())
            .spawn(move || {
                capture_loop(commands, latest, lock_tx, failed, cursor_tx, allow_secure_desktop)
            })?;
        thread::Builder::new()
            .name("miryn-encode".into())
            .spawn(move || {
                let mut worker = EncodeWorker::default();
                while let Some(request) = requests.blocking_recv() {
                    let frame = worker.next(&request);
                    let _ = request.reply.send(frame);
                }
            })?;
        Ok(Self {
            dimensions,
            allow_secure_desktop,
            control,
            raw,
            display_failures,
            cursor,
            encoder,
            polling: None,
            output: None,
            source: 0,
            resolution: None,
            in_placeholder: false,
            last_placeholder: None,
            pending_since: None,
            placeholder_since: None,
            retry_compat_at: None,
        })
    }

    pub(super) fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub(super) fn display_failures(&self) -> watch::Receiver<Option<String>> {
        self.display_failures.clone()
    }

    pub(super) fn cursor_state(&self) -> watch::Receiver<Option<CursorShape>> {
        self.cursor.clone()
    }

    pub(super) fn select(&mut self, output: Option<String>, resolution: Option<(u32, u32)>) {
        if output != self.output || output.is_some() && resolution != self.resolution {
            self.source = self.source.wrapping_add(1);
            self.placeholder_since = None;
            self.retry_compat_at = None;
            self.pending_since = None;
        }
        self.output = output;
        self.resolution = resolution;
    }

    pub(super) fn pause(&mut self) {
        if self.polling.take().is_some() {
            self.source = self.source.wrapping_add(1);
            self.pending_since = None;
            let _ = self.control.send(None);
        }
    }

    fn emit_placeholder(
        &mut self,
        bounds: (u32, u32),
        force: bool,
    ) -> Option<CapturedFrame> {
        let entered = !self.in_placeholder;
        self.in_placeholder = true;
        self.placeholder_since.get_or_insert_with(Instant::now);
        let due = entered
            || force
            || self
                .last_placeholder
                .is_none_or(|last| last.elapsed() >= KEEPALIVE);
        if !due {
            return None;
        }
        self.last_placeholder = Some(Instant::now());
        let (width, height) = self
            .resolution
            .unwrap_or_else(|| fit_dimensions(self.dimensions, bounds));
        Some(CapturedFrame {
            width,
            height,
            pixels: FramePixels::Black,
            capture_ms: 0.0,
            encode_ms: 0.0,
        })
    }

    pub(super) async fn next(
        &mut self,
        sharp: bool,
        bounds: (u32, u32),
        mut video: CaptureVideo,
    ) -> Result<Option<CapturedFrame>> {
        let fps = video.target_fps.clamp(1, 120);
        let low_rate_jpeg = !video.prefer_h264 && fps <= 15;
        let stalled = self.placeholder_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2));
        let allow_secure = self.allow_secure_desktop;
        if (low_rate_jpeg || stalled)
            && self.retry_compat_at.is_none_or(|t| Instant::now() >= t)
            && !capture_blocked(allow_secure)
        {
            let output = self.output.clone();
            let result = tokio::task::spawn_blocking(move || {
                compatibility_image(output.as_deref(), bounds, sharp, video.viewport, allow_secure)
            }).await?;
            match result {
                Ok(frame) if !capture_blocked(allow_secure) => {
                    // Invalidate cached DXGI surfaces so returning to H.264
                    // always starts with a newly acquired image and an IDR.
                    self.pause();
                    self.in_placeholder = true;
                    self.placeholder_since = None;
                    self.retry_compat_at = None;
                    return Ok(Some(frame));
                }
                Ok(_) => return Ok(self.emit_placeholder(bounds, true)),
                Err(error) => {
                    tracing::debug!(%error, "independent desktop snapshot unavailable");
                    self.retry_compat_at = Some(Instant::now() + Duration::from_secs(2));
                }
            }
        }
        if self.polling != Some((self.source, fps)) {
            self.control
                .send(Some(CaptureSource {
                    generation: self.source,
                    output: self.output.clone(),
                    fps,
                }))
                .map_err(|_| anyhow::anyhow!("Windows capture worker stopped"))?;
            self.polling = Some((self.source, fps));
            self.pending_since = Some(Instant::now());
        }
        self.raw
            .has_changed()
            .map_err(|_| anyhow::anyhow!("Windows capture worker stopped"))?;
        let state = self.raw.borrow_and_update().clone();
        match state {
            CaptureState::Frame(raw) if raw.generation == self.source => {
                self.placeholder_since = None;
                self.pending_since = None;
                self.dimensions = (raw.surface.width, raw.surface.height);
                let recovered = std::mem::replace(&mut self.in_placeholder, false);
                self.last_placeholder = None;
                if recovered {
                    video.force_keyframe = true;
                }
                let (reply, result) = oneshot::channel();
                self.encoder
                    .send(Request {
                        raw,
                        resolution: self.resolution,
                        bounds,
                        sharp,
                        video,
                        reset_encoder: recovered,
                        reply,
                    })
                    .await
                    .map_err(|_| anyhow::anyhow!("Windows encoding worker stopped"))?;
                result.await?
            }
            CaptureState::Locked | CaptureState::Unavailable => {
                self.pending_since = None;
                Ok(self.emit_placeholder(bounds, video.force_keyframe))
            }
            CaptureState::Pending | CaptureState::Frame(_) => {
                let waited = self
                    .pending_since
                    .get_or_insert_with(Instant::now)
                    .elapsed();
                if waited >= PENDING_PLACEHOLDER_DELAY {
                    Ok(self.emit_placeholder(bounds, video.force_keyframe))
                } else {
                    Ok(None)
                }
            }
        }
    }
}

fn physical_size(source: (u32, u32), bounds: (u32, u32), viewport: Option<(u32, u32)>,
                 relay: bool, sharp: bool, scale: u16) -> (u32, u32) {
    let Some((vw, vh)) = viewport else { return fit_dimensions(source, bounds); };
    // Keep the physical aspect ratio. A tall display uses the same pixel budget.
    let (long, short) = match (relay, sharp, scale) {
        (false, _, _) => (8192, 8192),
        (true, true, 70..) => (2560, 1440),
        (true, true, _) | (true, false, 70..) => (1920, 1080),
        _ => (1600, 900),
    };
    let (w, h) = if source.0 >= source.1 { (long, short) } else { (short, long) };
    let limit = (bounds.0.min(w).min(vw), bounds.1.min(h).min(vh));
    let (width, height) = fit_dimensions(source, limit);
    (width.max(2) & !1, height.max(2) & !1)
}

fn compatibility_image(
    output: Option<&str>,
    bounds: (u32, u32),
    sharp: bool,
    viewport: Option<(u32, u32)>,
    allow_secure_desktop: bool,
) -> Result<CapturedFrame> {
    ensure!(!capture_blocked(allow_secure_desktop), "desktop locked");
    let _desktop = if allow_secure_desktop {
        Some(ScopedInputDesktop::enter()?)
    } else {
        None
    };
    // No ES_CONTINUOUS on pool threads. Reset the idle timer only for this sample.
    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    let start = Instant::now();
    let raw = gdi::snapshot(output, &mut Vec::new())?;
    ensure!(!capture_blocked(allow_secure_desktop), "desktop locked during capture");
    let capture_ms = start.elapsed().as_secs_f32() * 1000.0;
    let cap = if sharp { (1600, 900) } else { (1280, 720) };
    let cap = if raw.width < raw.height { (cap.1, cap.0) } else { cap };
    let size = physical_size((raw.width, raw.height),
        (bounds.0.min(cap.0), bounds.1.min(cap.1)), viewport, false, sharp, 100);
    let mut scaled = Vec::new();
    let (data, stride) = surface(&raw, size, &mut scaled);
    encode_jpeg(
        PixelSource {
            width: size.0,
            height: size.1,
            stride,
            data,
            bgra: true,
        },
        size,
        sharp,
        capture_ms,
        &mut JpegScratch::default(),
    )
}

fn blank(surface: &BgraFrame) -> bool {
    surface.pixels.chunks_exact(4).all(|p| p[..3] == [0; 3])
}

// DXGI and GDI can use different alpha values for identical visible pixels.
fn same_desktop(left: &BgraFrame, right: &BgraFrame) -> bool {
    (left.width, left.height, left.stride) == (right.width, right.height, right.stride)
        && left.pixels.chunks_exact(4).zip(right.pixels.chunks_exact(4))
            .all(|(a, b)| a[..3] == b[..3])
}

// Once DXGI has delivered a frame, a timeout normally means a static desktop.
fn needs_gdi(
    frame: &Result<Option<BgraFrame>>,
    waiting_since: Option<Instant>,
    fallback: bool,
) -> bool {
    match frame {
        Ok(Some(_)) => false,
        Err(_) => true,
        Ok(None) => fallback || waiting_since.is_some_and(|t| t.elapsed() >= GDI_FALLBACK_DELAY),
    }
}

fn capture_loop(
    control: control::Receiver<Option<CaptureSource>>,
    latest: watch::Sender<CaptureState>,
    lock_tx: Arc<watch::Sender<bool>>,
    failed: watch::Sender<Option<String>>,
    cursor_tx: watch::Sender<Option<CursorShape>>,
    allow_secure_desktop: bool,
) {
    let _high_res_timer = HighResTimer::enable();
    let mut desktop_tracker = ThreadDesktopTracker::default();
    let mut cursor_tracker = cursor::WindowsCursorTracker::new();
    let mut source = None::<CaptureSource>;
    let mut opened_generation = 0;
    let mut capture = None::<DxgiCapturer>;
    let mut next_poll = Instant::now();
    let mut sequence = 0u64;
    let mut consecutive_failures = 0;
    let mut pixels = Vec::new();
    let mut retired = Vec::with_capacity(2);
    let mut waiting_since = Some(Instant::now());
    let mut wake_at = Instant::now();
    let mut fallback = false;
    let mut retry_dxgi = Instant::now();
    let mut last_size = None;
    let mut probe_at = Instant::now() + IDLE_PROBE;
    let mut black_probe_at = Instant::now();
    loop {
        let command = if source.is_some() {
            let remaining = next_poll.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                match control.try_recv() {
                    Ok(command) => Some(command),
                    Err(control::TryRecvError::Empty) => None,
                    Err(control::TryRecvError::Disconnected) => break,
                }
            } else {
                match control.recv_timeout(remaining) {
                    Ok(command) => Some(command),
                    Err(control::RecvTimeoutError::Timeout) => None,
                    Err(control::RecvTimeoutError::Disconnected) => break,
                }
            }
        } else {
            // While paused (e.g. privacy curtain), still refresh OS lock state periodically.
            match control.recv_timeout(REOPEN_DELAY) {
                Ok(command) => Some(command),
                Err(control::RecvTimeoutError::Timeout) => {
                    update_lock_watch(&lock_tx, capture_blocked(allow_secure_desktop));
                    continue;
                }
                Err(control::RecvTimeoutError::Disconnected) => break,
            }
        };
        if let Some(command) = command {
            if command
                .as_ref()
                .is_none_or(|source| source.generation != opened_generation)
            {
                capture = None;
                waiting_since = Some(Instant::now());
                fallback = false;
                last_size = None;
                wake_at = Instant::now();
                let locked = capture_blocked(allow_secure_desktop);
                update_lock_watch(&lock_tx, locked);
                let next_state = if locked {
                    CaptureState::Locked
                } else {
                    CaptureState::Pending
                };
                retire_state(&mut retired, latest.send_replace(next_state));
                consecutive_failures = 0;
                failed.send_if_modified(|output| output.take().is_some());
            }
            source = command;
            next_poll = Instant::now();
            continue;
        }
        let Some(source) = &source else {
            continue;
        };
        if allow_secure_desktop {
            match desktop_tracker.sync_to_input_desktop(false) {
                Ok(true) => {
                    tracing::info!(
                        desktop = desktop_tracker.current_name().unwrap_or("unknown"),
                        "switched Windows capture thread to active input desktop"
                    );
                    capture = None;
                    waiting_since = Some(Instant::now());
                    fallback = false;
                    retry_dxgi = Instant::now();
                    last_size = None;
                    cursor_tracker.reset();
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, "waiting for interactive Windows input desktop");
                    capture = None;
                    waiting_since = Some(Instant::now());
                    fallback = false;
                    last_size = None;
                    wake_at = Instant::now();
                    update_lock_watch(&lock_tx, true);
                    retire_state(&mut retired, latest.send_replace(CaptureState::Locked));
                    consecutive_failures = 0;
                    failed.send_if_modified(|output| output.take().is_some());
                    next_poll = Instant::now() + REOPEN_DELAY;
                    continue;
                }
            }
        } else if is_desktop_locked() {
            capture = None;
            waiting_since = Some(Instant::now());
            fallback = false;
            last_size = None;
            wake_at = Instant::now();
            update_lock_watch(&lock_tx, true);
            retire_state(&mut retired, latest.send_replace(CaptureState::Locked));
            consecutive_failures = 0;
            failed.send_if_modified(|output| output.take().is_some());
            next_poll = Instant::now() + REOPEN_DELAY;
            continue;
        }
        update_lock_watch(&lock_tx, false);
        if let Some(shape) = cursor_tracker.poll() {
            let _ = cursor_tx.send_replace(Some(shape));
        }
        if Instant::now() >= wake_at {
            use windows_sys::Win32::System::Power::{
                SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            };
            // Reset idle timers only during active, unlocked capture.
            unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
            wake_at = Instant::now() + Duration::from_secs(15);
        }
        if pixels.capacity() == 0 {
            if let Some(index) = retired
                .iter()
                .position(|surface| Arc::strong_count(surface) == 1)
            {
                if let Ok(surface) = Arc::try_unwrap(retired.swap_remove(index)) {
                    pixels = surface.pixels;
                }
            }
        }
        let started = Instant::now();
        let wait_ms = (1000 / source.fps.max(1)).clamp(4, 16);
        let mut frame = (|| {
            if fallback && started < retry_dxgi {
                return Ok(None);
            }
            if capture.is_none() {
                capture = Some(match &source.output {
                    Some(output) => DxgiCapturer::for_output(output)?,
                    None => DxgiCapturer::new()?,
                });
                opened_generation = source.generation;
            }
            capture
                .as_mut()
                .expect("DXGI capture initialized")
                .capture_changed_bgra_reusing(wait_ms, &mut pixels)
        })();
        // A display power cycle can leave a valid duplication object returning
        // only timeouts, or a solid black image. Verify it against the same
        // unlocked output before replacing the cached surface.
        let idle = matches!(frame, Ok(None)) && !fallback && waiting_since.is_none()
            && started >= probe_at;
        let black = started >= black_probe_at && matches!(&frame, Ok(Some(surface)) if blank(surface));
        if (idle || black) && !capture_blocked(allow_secure_desktop) {
            black_probe_at = started + Duration::from_secs(1);
            probe_at = started + IDLE_PROBE;
            if let Ok(probe) = gdi::snapshot(source.output.as_deref(), &mut pixels) {
                let changed = if black {
                    !blank(&probe)
                } else {
                    matches!(&*latest.borrow(), CaptureState::Frame(last)
                        if !same_desktop(&last.surface, &probe))
                };
                if capture_blocked(allow_secure_desktop) {
                    frame = Err(anyhow::anyhow!("desktop changed during verification"));
                } else if changed {
                    capture = None;
                    retry_dxgi = started + Duration::from_secs(1);
                    frame = Ok(Some(probe));
                } else {
                    pixels = probe.pixels;
                }
            }
        }
        let mut refresh_display = false;
        if matches!(frame, Ok(Some(_))) && capture.is_none() {
            refresh_display = !fallback;
            fallback = true;
        } else if matches!(frame, Ok(Some(_))) {
            probe_at = started + IDLE_PROBE;
            waiting_since = None;
            if fallback {
                tracing::info!("DXGI desktop capture recovered");
                refresh_display = true;
                fallback = false;
            }
        } else if needs_gdi(&frame, waiting_since, fallback) {
            if frame.is_err() {
                capture = None;
                waiting_since = Some(started);
                retry_dxgi = started + Duration::from_secs(1);
            }
            if !capture_blocked(allow_secure_desktop) {
                frame = gdi::snapshot(source.output.as_deref(), &mut pixels).map(Some);
                if frame.is_ok() && !capture_blocked(allow_secure_desktop) {
                    if !fallback {
                        tracing::info!("using GDI while waiting for DXGI desktop capture");
                        refresh_display = true;
                        fallback = true;
                    }
                } else if frame.is_ok() {
                    frame = Err(anyhow::anyhow!("desktop locked during GDI capture"));
                }
            } else {
                frame = Err(anyhow::anyhow!("desktop locked before GDI capture"));
            }
        }
        if frame.is_ok() {
            consecutive_failures = 0;
        }
        match frame {
            Ok(Some(surface)) => {
                let size = (surface.width, surface.height);
                if last_size.replace(size) != Some(size) || refresh_display {
                    if let Some(output) = &source.output {
                        failed.send_replace(Some(output.clone()));
                    }
                }
                sequence = sequence.wrapping_add(1);
                let fps = if fallback { source.fps.min(10) } else { source.fps };
                let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
                next_poll = started + interval;
                // Only the latest raw surface waits for encoding. The encoder owns its
                // current surface independently, and encoded frames remain ordered.
                retire_state(
                    &mut retired,
                    latest.send_replace(CaptureState::Frame(RawCapture {
                        generation: source.generation,
                        sequence,
                        surface: Arc::new(surface),
                        capture_ms: started.elapsed().as_secs_f32() * 1000.0,
                    })),
                );
            }
            Ok(None) => {
                next_poll = Instant::now();
            }
            Err(error) => {
                last_size = None;
                tracing::trace!(%error, "waiting for an available desktop");
                capture = None;
                let locked = capture_blocked(allow_secure_desktop);
                update_lock_watch(&lock_tx, locked);
                if locked {
                    retire_state(&mut retired, latest.send_replace(CaptureState::Locked));
                    consecutive_failures = 0;
                    failed.send_if_modified(|output| output.take().is_some());
                } else {
                    retire_state(
                        &mut retired,
                        latest.send_replace(CaptureState::Unavailable),
                    );
                    consecutive_failures += 1;
                    if consecutive_failures == FAILURES_BEFORE_RESCAN {
                        consecutive_failures = 0;
                        if let Some(output) = &source.output {
                            failed.send_replace(Some(output.clone()));
                        }
                    }
                }
                next_poll = Instant::now() + REOPEN_DELAY;
            }
        }
    }
}

fn update_lock_watch(tx: &watch::Sender<bool>, locked: bool) {
    tx.send_if_modified(|current| {
        if *current == locked {
            false
        } else {
            *current = locked;
            true
        }
    });
}

fn retire_state(retired: &mut Vec<Arc<BgraFrame>>, old: CaptureState) {
    if let CaptureState::Frame(old) = old {
        if retired.len() == 2 {
            retired.remove(0);
        }
        retired.push(old.surface);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    width: u32,
    height: u32,
    fps: u32,
    prefer_h264: bool,
    sharp: bool,
    bitrate_bps: u32,
}

impl Settings {
    fn same_encoder_shape(self, other: Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.fps == other.fps
            && self.prefer_h264 == other.prefer_h264
    }
}

fn target_h264_bitrate_bps(
    width: u32,
    height: u32,
    fps: u32,
    sharp: bool,
    bitrate_scale_pct: u16,
) -> u32 {
    let base = u64::from(width) * u64::from(height) * u64::from(fps) / 24;
    let sharp_boosted = if sharp { base * 135 / 100 } else { base };
    let scale = u64::from(bitrate_scale_pct.clamp(25, 140));
    (sharp_boosted * scale / 100).clamp(800_000, 45_000_000) as u32
}

#[derive(Default)]
struct EncodeWorker {
    jpeg: JpegScratch,
    jpeg_ready: bool,
    encoder: Option<MfH264Encoder>,
    scaled: Vec<u8>,
    last_settings: Option<Settings>,
    last_sent: Option<Instant>,
    source: u64,
    last_sequence: Option<u64>,
}

impl EncodeWorker {
    fn next(&mut self, request: &Request) -> Result<Option<CapturedFrame>> {
        let source_changed = self.source != request.raw.generation || request.reset_encoder;
        self.source = request.raw.generation;
        if request.reset_encoder {
            self.last_sequence = None;
            self.last_sent = None;
        }
        let dirty = self.last_sequence != Some(request.raw.sequence);
        let raw = &request.raw.surface;
        let (width, height) = request
            .resolution
            .unwrap_or_else(|| physical_size((raw.width, raw.height), request.bounds,
                request.video.viewport, request.video.relay, request.sharp, request.video.bitrate_scale_pct));
        let bitrate_bps = target_h264_bitrate_bps(
            width,
            height,
            request.video.target_fps,
            request.sharp,
            request.video.bitrate_scale_pct,
        );
        let settings = Settings {
            width,
            height,
            fps: request.video.target_fps,
            prefer_h264: request.video.prefer_h264,
            sharp: request.sharp,
            bitrate_bps,
        };
        let shape_changed = source_changed
            || self
                .last_settings
                .is_none_or(|prev| !prev.same_encoder_shape(settings));
        let quality_changed = self
            .last_settings
            .is_none_or(|prev| prev.sharp != settings.sharp || prev.bitrate_bps != settings.bitrate_bps);
        let force = request.video.force_keyframe || request.reset_encoder;
        if !dirty
            && !shape_changed
            && !(quality_changed && self.encoder.is_none())
            && !(force && self.encoder.is_some())
            && self
                .last_sent
                .is_some_and(|last| last.elapsed() < KEEPALIVE)
        {
            return Ok(None);
        }
        if shape_changed {
            self.last_settings = Some(settings);
            self.encoder = settings
                .prefer_h264
                .then(|| open_encoder(settings))
                .flatten();
        } else if quality_changed {
            self.last_settings = Some(settings);
            if let Some(encoder) = &mut self.encoder {
                let _ = encoder.set_bitrate_bps(settings.bitrate_bps);
            }
        }
        if shape_changed || quality_changed || dirty {
            self.jpeg_ready = false;
        }

        let capture_ms = if dirty { request.raw.capture_ms } else { 0.0 };
        let frame = if let Some(encoder) = &mut self.encoder {
            let encoded_at = Instant::now();
            let (bgra, stride) = surface(raw, (width, height), &mut self.scaled);
            let result = encoder.encode(bgra, stride, force).and_then(checked_h264);
            match result {
                Ok(unit) => CapturedFrame {
                    width,
                    height,
                    capture_ms,
                    encode_ms: encoded_at.elapsed().as_secs_f32() * 1000.0,
                    pixels: FramePixels::H264 {
                        data: unit.data,
                        keyframe: unit.keyframe,
                    },
                },
                Err(error) => {
                    tracing::debug!(%error, "Media Foundation H.264 failed; using JPEG");
                    self.encoder = None;
                    jpeg(
                        raw,
                        settings,
                        capture_ms,
                        &mut self.jpeg,
                        &mut self.jpeg_ready,
                    )?
                }
            }
        } else {
            jpeg(
                raw,
                settings,
                capture_ms,
                &mut self.jpeg,
                &mut self.jpeg_ready,
            )?
        };
        self.last_sequence = Some(request.raw.sequence);
        self.last_sent = Some(Instant::now());
        Ok(Some(frame))
    }
}

fn open_encoder(settings: Settings) -> Option<MfH264Encoder> {
    MfH264Encoder::new_with_bitrate(
        settings.width,
        settings.height,
        settings.fps,
        settings.bitrate_bps,
    )
    .map_err(|error| tracing::debug!(%error, "Media Foundation H.264 unavailable; using JPEG"))
    .ok()
}

fn checked_h264(unit: AccessUnit) -> Result<AccessUnit> {
    ensure!(
        unit.data.len() <= miryn_proto::stream::MAX_FRAME_SIZE - 1024,
        "H.264 access unit exceeded the frame budget"
    );
    Ok(unit)
}

fn surface<'a>(
    frame: &'a BgraFrame,
    (width, height): (u32, u32),
    scaled: &'a mut Vec<u8>,
) -> (&'a [u8], usize) {
    if (width, height) == (frame.width, frame.height) {
        return (&frame.pixels, frame.stride);
    }
    scale_bgra_bilinear(
        &frame.pixels,
        frame.width,
        frame.height,
        frame.stride,
        width,
        height,
        scaled,
    );
    (scaled, width as usize * 4)
}

/// Fast fixed-point 2x2 bilinear BGRA scaler for crisp text when downscaling HiDPI screens.
fn scale_bgra_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
    dst: &mut Vec<u8>,
) {
    dst.clear();
    let dst_len = dst_w as usize * dst_h as usize * 4;
    dst.resize(dst_len, 0);
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let max_x = src_w.saturating_sub(1) as usize;
    let max_y = src_h.saturating_sub(1) as usize;
    let x_step = if dst_w > 1 {
        ((u64::from(max_x as u32) << 24) / u64::from(dst_w - 1)) as usize
    } else {
        0
    };
    let y_step = if dst_h > 1 {
        ((u64::from(max_y as u32) << 24) / u64::from(dst_h - 1)) as usize
    } else {
        0
    };
    for y in 0..dst_h as usize {
        let sy_fp = (y * y_step + 32768) >> 16;
        let y0 = (sy_fp >> 8).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = sy_fp & 0xff;
        let wy0 = 256 - wy1;
        let row0 = y0 * src_stride;
        let row1 = y1 * src_stride;
        let dst_row = y * dst_w as usize * 4;
        for x in 0..dst_w as usize {
            let sx_fp = (x * x_step + 32768) >> 16;
            let x0 = (sx_fp >> 8).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let wx1 = sx_fp & 0xff;
            let wx0 = 256 - wx1;
            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;
            let out = dst_row + x * 4;
            for c in 0..3 {
                let top = src[i00 + c] as usize * wx0 + src[i10 + c] as usize * wx1;
                let bot = src[i01 + c] as usize * wx0 + src[i11 + c] as usize * wx1;
                dst[out + c] = ((top * wy0 + bot * wy1 + 32768) >> 16) as u8;
            }
            dst[out + 3] = 255;
        }
    }
}

fn jpeg(
    frame: &BgraFrame,
    settings: Settings,
    capture_ms: f32,
    scratch: &mut JpegScratch,
    ready: &mut bool,
) -> Result<CapturedFrame> {
    let Settings {
        width,
        height,
        sharp,
        ..
    } = settings;
    if *ready {
        return Ok(CapturedFrame {
            width,
            height,
            capture_ms,
            encode_ms: 0.0,
            pixels: FramePixels::Jpeg(scratch.jpeg.clone()),
        });
    }
    let mut scaled = std::mem::take(&mut scratch.scaled);
    let (data, stride) = surface(frame, (width, height), &mut scaled);
    let source = PixelSource { width, height, stride, data, bgra: true };
    let result = encode_jpeg(source, (width, height), sharp, capture_ms, scratch);
    scratch.scaled = scaled;
    let encoded = result?;
    *ready = true;
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "reads the unlocked desktop in memory without sending input"]
    async fn black_keepalives_recover_on_an_independent_worker() -> Result<()> {
        let (lock_tx, _) = watch::channel(false);
        let mut capture = NativeCapture::new(Arc::new(lock_tx), false)?;
        let bounds = (1600, 900);
        capture.emit_placeholder(bounds, true);
        capture.placeholder_since = Some(Instant::now() - Duration::from_secs(4));
        capture.emit_placeholder(bounds, true);
        let video = CaptureVideo {
            viewport: None, target_fps: 30, prefer_h264: true, relay: true, force_keyframe: false, bitrate_scale_pct: 75,
        };
        let frame = capture.next(true, bounds, video).await?.expect("fresh image");
        assert!(capture.polling.is_none());
        assert!(frame.width <= 1600 && frame.height <= 900);
        let FramePixels::Jpeg(data) = frame.pixels else { anyhow::bail!("no JPEG"); };
        let rgb = image::load_from_memory(&data)?.into_rgb8();
        assert!(rgb.as_raw().iter().any(|v| *v > 8));
        Ok(())
    }

    #[test]
    fn desktop_probe_compares_color_and_geometry_but_ignores_alpha() {
        let a = BgraFrame { width: 1, height: 1, stride: 4, pixels: vec![0, 0, 0, 255] };
        let mut b = BgraFrame { width: 1, height: 1, stride: 4, pixels: vec![0; 4] };
        assert!(blank(&a) && blank(&b) && same_desktop(&a, &b));
        b.pixels[1] = 1;
        assert!(!blank(&b) && !same_desktop(&a, &b));
        b.pixels[1] = 0;
        b.width = 2;
        assert!(!same_desktop(&a, &b));
    }

    #[test]
    fn fallback_handles_first_frame_timeout_errors_and_recovery() {
        let expired = Some(Instant::now() - PENDING_PLACEHOLDER_DELAY);
        assert!(!needs_gdi(&Ok(None), Some(Instant::now()), false));
        assert!(needs_gdi(&Ok(None), expired, false));
        assert!(needs_gdi(&Err(anyhow::anyhow!("lost output")), None, false));
        assert!(needs_gdi(&Ok(None), None, true));
        let recovered = BgraFrame {
            width: 1,
            height: 1,
            stride: 4,
            pixels: vec![255; 4],
        };
        assert!(!needs_gdi(&Ok(Some(recovered)), expired, true));
        assert!(!needs_gdi(&Ok(None), None, false));
    }

    #[test]
    fn placeholder_emits_on_enter_suppresses_within_keepalive_and_honors_force() -> Result<()> {
        let (lock_tx, _lock_rx) = watch::channel(false);
        let mut capture = NativeCapture::new(Arc::new(lock_tx), false)?;
        let first = capture
            .emit_placeholder((1280, 720), false)
            .expect("first lock transition must emit a black frame immediately");
        assert!(matches!(first.pixels, FramePixels::Black));
        assert!(
            capture.emit_placeholder((1280, 720), false).is_none(),
            "repeated placeholder within keepalive should be throttled"
        );
        let forced = capture
            .emit_placeholder((1280, 720), true)
            .expect("forced option update while locked must emit immediately");
        assert!(matches!(forced.pixels, FramePixels::Black));
        Ok(())
    }

    #[test]
    fn sharp_mode_and_abr_scale_adjust_h264_bitrate() {
        let normal = target_h264_bitrate_bps(1920, 1080, 60, false, 100);
        let sharp = target_h264_bitrate_bps(1920, 1080, 60, true, 100);
        let congested = target_h264_bitrate_bps(1920, 1080, 60, false, 40);
        assert!(sharp > normal);
        assert!(congested < normal);
        assert!(congested >= 800_000);
    }

    #[test]
    fn viewport_preserves_aspect_and_never_upscales() {
        let fit = |src, view, scale| physical_size(src, (3840, 2160), Some(view), true, true, scale);
        assert_eq!(fit((2560, 1440), (2560, 1440), 75), (2560, 1440));
        assert_eq!(fit((2560, 1440), (1600, 1000), 75), (1600, 900));
        assert_eq!(fit((1080, 1920), (1440, 2160), 75), (1080, 1920));
        assert_eq!(fit((3840, 2160), (3840, 2160), 30), (1920, 1080));
        assert_eq!(fit((1280, 720), (1920, 1080), 100), (1280, 720));
    }

    #[test]
    fn scaler_keeps_last_column_on_1440p_desktop() {
        let mut src = vec![0; 2560 * 4];
        src[2559 * 4] = 255;
        let mut dst = Vec::new();
        scale_bgra_bilinear(&src, 2560, 1, 2560 * 4, 1920, 1, &mut dst);
        assert_eq!(dst[1919 * 4], 255);
    }

    #[test]
    fn bilinear_scaler_smoothly_interpolates_checkerboard() {
        // 2x2 BGRA image: top-left=0, top-right=200, bottom-left=0, bottom-right=200
        let src = vec![
            0, 0, 0, 255, 200, 100, 50, 255, // row 0
            0, 0, 0, 255, 200, 100, 50, 255, // row 1
        ];
        let mut dst = Vec::new();
        scale_bgra_bilinear(&src, 2, 2, 8, 3, 2, &mut dst);
        assert_eq!(dst.len(), 3 * 2 * 4);
        // Middle pixel (x=1) should be exact midpoint (100, 50, 25, 255)
        assert_eq!(&dst[4..8], &[100, 50, 25, 255]);
    }
}
