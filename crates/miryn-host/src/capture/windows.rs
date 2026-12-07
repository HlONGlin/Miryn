use std::{
    sync::{mpsc as control, Arc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{ensure, Result};
use miryn_media::{
    capture::windows_dxgi::{BgraFrame, DxgiCapturer},
    mf_h264::{AccessUnit, MfH264Encoder},
    ScreenCapturer,
};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    encode_jpeg, fit_dimensions, CaptureVideo, CapturedFrame, FramePixels, JpegScratch, PixelSource,
};

const KEEPALIVE: Duration = Duration::from_millis(500);
const REOPEN_DELAY: Duration = Duration::from_millis(250);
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
    raw: watch::Receiver<Option<RawCapture>>,
    display_failures: watch::Receiver<Option<String>>,
    encoder: mpsc::Sender<Request>,
    polling: Option<(u64, u32)>,
    output: Option<String>,
    source: u64,
    resolution: Option<(u32, u32)>,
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

struct Request {
    raw: RawCapture,
    resolution: Option<(u32, u32)>,
    bounds: (u32, u32),
    sharp: bool,
    video: CaptureVideo,
    reply: oneshot::Sender<Result<Option<CapturedFrame>>>,
}

impl NativeCapture {
    pub(super) fn new() -> Result<Self> {
        let capture = DxgiCapturer::new()?;
        let dimensions = capture.dimensions();
        let (control, commands) = control::channel();
        let (latest, raw) = watch::channel(None);
        let (failed, display_failures) = watch::channel(None);
        let (encoder, mut requests) = mpsc::channel::<Request>(1);
        thread::Builder::new()
            .name("miryn-dxgi".into())
            .spawn(move || capture_loop(capture, commands, latest, failed))?;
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
            display_failures,
            encoder,
            polling: None,
            output: None,
            source: 0,
            resolution: None,
        })
    }

    pub(super) fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub(super) fn display_failures(&self) -> watch::Receiver<Option<String>> {
        self.display_failures.clone()
    }

    pub(super) fn select(&mut self, output: Option<String>, resolution: Option<(u32, u32)>) {
        if output != self.output || output.is_some() && resolution != self.resolution {
            self.source = self.source.wrapping_add(1);
        }
        self.output = output;
        self.resolution = resolution;
    }

    pub(super) fn pause(&mut self) {
        if self.polling.take().is_some() {
            self.source = self.source.wrapping_add(1);
            let _ = self.control.send(None);
        }
    }

    pub(super) async fn next(
        &mut self,
        sharp: bool,
        bounds: (u32, u32),
        video: CaptureVideo,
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
        }
        self.raw
            .has_changed()
            .map_err(|_| anyhow::anyhow!("Windows capture worker stopped"))?;
        let raw = self
            .raw
            .borrow_and_update()
            .as_ref()
            .filter(|raw| raw.generation == self.source)
            .cloned();
        let Some(raw) = raw else {
            return Ok(None);
        };
        let (reply, result) = oneshot::channel();
        self.encoder
            .send(Request {
                raw,
                resolution: self.resolution,
                bounds,
                sharp,
                video,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Windows encoding worker stopped"))?;
        result.await?
    }
}

fn capture_loop(
    initial: DxgiCapturer,
    control: control::Receiver<Option<CaptureSource>>,
    latest: watch::Sender<Option<RawCapture>>,
    failed: watch::Sender<Option<String>>,
) {
    let _high_res_timer = HighResTimer::enable();
    let mut source = None::<CaptureSource>;
    let mut opened_generation = 0;
    let mut capture = Some(initial);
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
            let Ok(command) = control.recv() else {
                break;
            };
            Some(command)
        };
        if let Some(command) = command {
            if command
                .as_ref()
                .is_none_or(|source| source.generation != opened_generation)
            {
                capture = None;
                retire_surface(&mut retired, latest.send_replace(None));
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
                retire_surface(
                    &mut retired,
                    latest.send_replace(Some(RawCapture {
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
                retire_surface(&mut retired, latest.send_replace(None));
                consecutive_failures += 1;
                if consecutive_failures == FAILURES_BEFORE_RESCAN {
                    consecutive_failures = 0;
                    if let Some(output) = &source.output {
                        failed.send_replace(Some(output.clone()));
                    }
                }
                next_poll = Instant::now() + REOPEN_DELAY;
            }
        }
    }
}

fn retire_surface(retired: &mut Vec<Arc<BgraFrame>>, old: Option<RawCapture>) {
    if let Some(old) = old {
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
        let source_changed = self.source != request.raw.generation;
        self.source = request.raw.generation;
        let dirty = self.last_sequence != Some(request.raw.sequence);
        let raw = &request.raw.surface;
        let (width, height) = request
            .resolution
            .unwrap_or_else(|| fit_dimensions((raw.width, raw.height), request.bounds));
        let settings = Settings {
            width,
            height,
            fps: request.video.target_fps,
            prefer_h264: request.video.prefer_h264,
            sharp: request.sharp,
        };
        let changed = source_changed || self.last_settings != Some(settings);
        let force = request.video.force_keyframe;
        if !dirty
            && !changed
            && !(force && self.encoder.is_some())
            && self
                .last_sent
                .is_some_and(|last| last.elapsed() < KEEPALIVE)
        {
            return Ok(None);
        }
        if changed {
            self.last_settings = Some(settings);
            self.encoder = settings
                .prefer_h264
                .then(|| open_encoder(settings))
                .flatten();
        }
        if changed || dirty {
            self.jpeg_ready = false;
        }

        let capture_ms = if dirty { request.raw.capture_ms } else { 0.0 };
        let frame = if let Some(encoder) = &mut self.encoder {
            let encoded_at = Instant::now();
            let (bgra, stride) = surface(
                raw,
                (width, height),
                &mut self.scaled,
                &mut self.jpeg.columns,
            );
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
    MfH264Encoder::new(settings.width, settings.height, settings.fps)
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
    columns: &mut Vec<usize>,
) -> (&'a [u8], usize) {
    if (width, height) == (frame.width, frame.height) {
        return (&frame.pixels, frame.stride);
    }
    scaled.clear();
    scaled.reserve(width as usize * height as usize * 4);
    columns.clear();
    columns.extend((0..width).map(|x| (x * frame.width / width) as usize * 4));
    for y in 0..height {
        let row = (y * frame.height / height) as usize * frame.stride;
        for column in columns.iter() {
            scaled.extend_from_slice(&frame.pixels[row + column..row + column + 4]);
        }
    }
    (scaled, width as usize * 4)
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
