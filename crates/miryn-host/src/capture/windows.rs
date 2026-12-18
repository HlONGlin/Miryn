use std::{
    sync::{mpsc as control, Arc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use miryn_media::{
    capture::windows_dxgi::{BgraFrame, DxgiCapturer},
    desktop_state::is_desktop_locked,
    mf_h264::{AccessUnit, MfH264Encoder},
    ScreenCapturer,
};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    encode_jpeg, fit_dimensions, CaptureVideo, CapturedFrame, FramePixels, JpegScratch, PixelSource,
};

const KEEPALIVE: Duration = Duration::from_millis(500);
const REOPEN_DELAY: Duration = Duration::from_millis(250);
const PENDING_PLACEHOLDER_DELAY: Duration = Duration::from_millis(600);
const FAILURES_BEFORE_RESCAN: u8 = 3;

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
    control: control::Sender<Option<CaptureSource>>,
    raw: watch::Receiver<CaptureState>,
    locked: watch::Receiver<bool>,
    display_failures: watch::Receiver<Option<String>>,
    encoder: mpsc::Sender<Request>,
    polling: Option<(u64, u32)>,
    output: Option<String>,
    source: u64,
    resolution: Option<(u32, u32)>,
    in_placeholder: bool,
    last_placeholder: Option<Instant>,
    pending_since: Option<Instant>,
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

impl NativeCapture {
    pub(super) fn new() -> Result<Self> {
        let initial_locked = is_desktop_locked();
        let initial = (!initial_locked)
            .then(|| DxgiCapturer::new().ok())
            .flatten();
        let dimensions = initial
            .as_ref()
            .map(ScreenCapturer::dimensions)
            .or_else(|| {
                DxgiCapturer::enumerate_displays()
                    .ok()?
                    .into_iter()
                    .find(|d| d.primary)
                    .map(|d| (d.width, d.height))
            })
            .unwrap_or((1920, 1080));
        let (control, commands) = control::channel();
        let initial_state = if initial_locked {
            CaptureState::Locked
        } else {
            CaptureState::Pending
        };
        let (latest, raw) = watch::channel(initial_state);
        let (lock_tx, locked) = watch::channel(initial_locked);
        let (failed, display_failures) = watch::channel(None);
        let (encoder, mut requests) = mpsc::channel::<Request>(1);
        thread::Builder::new()
            .name("miryn-dxgi".into())
            .spawn(move || capture_loop(initial, commands, latest, lock_tx, failed))?;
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
            control,
            raw,
            locked,
            display_failures,
            encoder,
            polling: None,
            output: None,
            source: 0,
            resolution: None,
            in_placeholder: false,
            last_placeholder: None,
            pending_since: None,
        })
    }

    pub(super) fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub(super) fn display_failures(&self) -> watch::Receiver<Option<String>> {
        self.display_failures.clone()
    }

    pub(super) fn lock_state(&self) -> watch::Receiver<bool> {
        self.locked.clone()
    }

    pub(super) fn select(&mut self, output: Option<String>, resolution: Option<(u32, u32)>) {
        if output != self.output || output.is_some() && resolution != self.resolution {
            self.source = self.source.wrapping_add(1);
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

fn capture_loop(
    initial: Option<DxgiCapturer>,
    control: control::Receiver<Option<CaptureSource>>,
    latest: watch::Sender<CaptureState>,
    lock_tx: watch::Sender<bool>,
    failed: watch::Sender<Option<String>>,
) {
    let _high_res_timer = HighResTimer::enable();
    let mut source = None::<CaptureSource>;
    let mut opened_generation = 0;
    let mut capture = initial;
    let mut next_poll = Instant::now();
    let mut sequence = 0u64;
    let mut consecutive_failures = 0;
    let mut pixels = Vec::new();
    let mut retired = Vec::with_capacity(2);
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
                    update_lock_watch(&lock_tx, is_desktop_locked());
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
                let locked = is_desktop_locked();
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
        if is_desktop_locked() {
            capture = None;
            update_lock_watch(&lock_tx, true);
            retire_state(&mut retired, latest.send_replace(CaptureState::Locked));
            consecutive_failures = 0;
            failed.send_if_modified(|output| output.take().is_some());
            next_poll = Instant::now() + REOPEN_DELAY;
            continue;
        }
        update_lock_watch(&lock_tx, false);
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
        let frame = (|| {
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
        if frame.is_ok() {
            consecutive_failures = 0;
            failed.send_if_modified(|output| output.take().is_some());
        }
        match frame {
            Ok(Some(surface)) => {
                sequence = sequence.wrapping_add(1);
                let interval = Duration::from_secs_f64(1.0 / f64::from(source.fps));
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
                tracing::trace!(%error, "DXGI capture waiting for an available desktop");
                capture = None;
                let locked = is_desktop_locked();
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
            .unwrap_or_else(|| fit_dimensions((raw.width, raw.height), request.bounds));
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
        ((u64::from(max_x as u32) << 8) / u64::from(dst_w - 1)) as usize
    } else {
        0
    };
    let y_step = if dst_h > 1 {
        ((u64::from(max_y as u32) << 8) / u64::from(dst_h - 1)) as usize
    } else {
        0
    };
    for y in 0..dst_h as usize {
        let sy_fp = y * y_step;
        let y0 = (sy_fp >> 8).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = sy_fp & 0xff;
        let wy0 = 256 - wy1;
        let row0 = y0 * src_stride;
        let row1 = y1 * src_stride;
        let dst_row = y * dst_w as usize * 4;
        for x in 0..dst_w as usize {
            let sx_fp = x * x_step;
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
    let source = PixelSource {
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        data: &frame.pixels,
        bgra: true,
    };
    let encoded = encode_jpeg(source, (width, height), sharp, capture_ms, scratch)?;
    *ready = true;
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_emits_on_enter_suppresses_within_keepalive_and_honors_force() -> Result<()> {
        let mut capture = NativeCapture::new()?;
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
