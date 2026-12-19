#[cfg(target_os = "linux")]
use std::time::Duration;
use std::time::Instant;

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
#[cfg(not(target_os = "android"))]
use miryn_media::vdd::NativeDisplay;
use miryn_media::{capture::mock::MockCapturer, RawFrame, ScreenCapturer};

use crate::{
    config::CaptureConfig,
    protocol::{DisplayInfo, FramePixels},
};

#[cfg(target_os = "windows")]
mod windows;

#[derive(Clone)]
pub(crate) struct DisplayRegion {
    pub(crate) info: DisplayInfo,
    #[cfg(not(target_os = "android"))]
    pub(crate) x: i32,
    #[cfg(not(target_os = "android"))]
    pub(crate) y: i32,
    #[cfg(not(target_os = "android"))]
    pub(crate) output: Option<String>,
}

impl DisplayRegion {
    fn primary((width, height): (u32, u32)) -> Self {
        Self {
            info: DisplayInfo {
                index: 0,
                name: "Primary".into(),
                width,
                height,
                primary: true,
            },
            #[cfg(not(target_os = "android"))]
            x: 0,
            #[cfg(not(target_os = "android"))]
            y: 0,
            #[cfg(not(target_os = "android"))]
            output: None,
        }
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn virtual_output(info: DisplayInfo, native: &NativeDisplay) -> Self {
        Self {
            info,
            output: Some(native.output.clone()),
            x: native.x,
            y: native.y,
        }
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn pointer_position(&self, x: i32, y: i32, normalized: bool) -> (i32, i32) {
        if !normalized {
            return (x, y);
        }
        let scale = |value: i32, span: u32| {
            (i64::from(value.clamp(0, 65535)) * i64::from(span.saturating_sub(1)) / 65535) as i32
        };
        (
            self.x.saturating_add(scale(x, self.info.width)),
            self.y.saturating_add(scale(y, self.info.height)),
        )
    }
}

#[cfg(target_os = "windows")]
pub(crate) async fn windows_displays() -> Result<Vec<DisplayRegion>> {
    let list = tokio::task::spawn_blocking(
        miryn_media::capture::windows_dxgi::DxgiCapturer::enumerate_displays,
    )
    .await??;
    Ok(list
        .into_iter()
        .enumerate()
        .map(|(index, item)| DisplayRegion {
            info: DisplayInfo {
                index: index as u32,
                name: if item.primary {
                    format!("显示器 {} (主屏)", index + 1)
                } else {
                    format!("显示器 {}", index + 1)
                },
                width: item.width,
                height: item.height,
                primary: item.primary,
            },
            x: item.x,
            y: item.y,
            output: Some(item.device_name),
        })
        .collect())
}

pub async fn list_displays(config: &CaptureConfig) -> Vec<DisplayInfo> {
    Capture::new(config.clone())
        .displays()
        .await
        .into_iter()
        .map(|region| region.info)
        .collect()
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: FramePixels,
    pub capture_ms: f32,
    pub encode_ms: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct CaptureVideo {
    pub(crate) target_fps: u32,
    #[cfg(target_os = "windows")]
    pub(crate) viewport: Option<(u32, u32)>,
    #[cfg(target_os = "windows")]
    pub(crate) relay: bool,
    #[cfg(target_os = "windows")]
    pub(crate) prefer_h264: bool,
    #[cfg(target_os = "windows")]
    pub(crate) force_keyframe: bool,
    #[cfg(target_os = "windows")]
    pub(crate) bitrate_scale_pct: u16,
}

pub(crate) struct Capture {
    config: CaptureConfig,
    mock: MockCapturer,
    resolution: Option<(u32, u32)>,
    jpeg_scratch: JpegScratch,
    #[cfg(target_os = "windows")]
    native: Option<windows::NativeCapture>,
    #[cfg(target_os = "windows")]
    selected_output: Option<String>,
    #[cfg(target_os = "windows")]
    lock_tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
    #[cfg(target_os = "linux")]
    ffmpeg: Option<((bool, u32), x11::Ffmpeg)>,
    #[cfg(target_os = "linux")]
    retry_at: Instant,
    #[cfg(target_os = "linux")]
    selected: Option<DisplayRegion>,
    #[cfg(target_os = "linux")]
    dimmed: Option<String>,
    #[cfg(target_os = "android")]
    last_android_frame: Option<u64>,
    dimensions: (u32, u32),
}

impl Capture {
    pub(crate) fn new(config: CaptureConfig) -> Self {
        let dimensions = (config.width, config.height);
        let mock = MockCapturer::new(dimensions.0, dimensions.1);
        #[cfg(target_os = "windows")]
        let initial_blocked = !config.mock
            && if config.allow_secure_desktop {
                !miryn_media::desktop_state::is_input_desktop_accessible()
            } else {
                miryn_media::desktop_state::is_desktop_locked()
            };
        #[cfg(target_os = "windows")]
        let lock_tx = std::sync::Arc::new(tokio::sync::watch::channel(initial_blocked).0);
        Self {
            #[cfg(target_os = "windows")]
            native: if config.mock {
                None
            } else {
                windows::NativeCapture::new(
                    std::sync::Arc::clone(&lock_tx),
                    config.allow_secure_desktop,
                )
                .ok()
            },
            #[cfg(target_os = "windows")]
            selected_output: None,
            #[cfg(target_os = "windows")]
            lock_tx,
            #[cfg(target_os = "linux")]
            ffmpeg: None,
            #[cfg(target_os = "linux")]
            retry_at: Instant::now(),
            #[cfg(target_os = "linux")]
            selected: None,
            #[cfg(target_os = "linux")]
            dimmed: None,
            config,
            mock,
            resolution: None,
            jpeg_scratch: JpegScratch::default(),
            #[cfg(target_os = "android")]
            last_android_frame: None,
            dimensions,
        }
    }

    pub(crate) async fn displays(&self) -> Vec<DisplayRegion> {
        #[cfg(target_os = "linux")]
        if !self.config.mock {
            if let Ok(Ok(displays)) = tokio::time::timeout(Duration::from_secs(2), async {
                match x11::displays(&self.config).await {
                    Ok(displays) => Ok(displays),
                    Err(_) => x11::geometry(&self.config)
                        .await
                        .map(|size| vec![DisplayRegion::primary(size)]),
                }
            })
            .await
            {
                return displays;
            }
        }
        #[cfg(target_os = "windows")]
        if !self.config.mock {
            if let Ok(list) = windows_displays().await {
                if !list.is_empty() {
                    return list;
                }
            }
            if let Some(native) = &self.native {
                return vec![DisplayRegion::primary(native.dimensions())];
            }
        }
        #[cfg(target_os = "android")]
        if let Some(frame) = crate::android::frame() {
            return vec![DisplayRegion::primary((frame.width, frame.height))];
        }
        vec![DisplayRegion::primary(self.dimensions)]
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn display_failures(&self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
        self.native
            .as_ref()
            .map(windows::NativeCapture::display_failures)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn cursor_state(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<Option<crate::protocol::CursorShape>>> {
        self.native
            .as_ref()
            .map(windows::NativeCapture::cursor_state)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn lock_state(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        (!self.config.mock).then(|| self.lock_tx.subscribe())
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn lock_monitor(&self) -> std::sync::Arc<tokio::sync::watch::Sender<bool>> {
        self.lock_tx.clone()
    }

    pub(crate) fn select_display(
        &mut self,
        display: DisplayRegion,
        resolution: Option<(u32, u32)>,
    ) {
        self.resolution = resolution;
        self.dimensions = resolution.unwrap_or_else(|| {
            fit_dimensions(
                (display.info.width, display.info.height),
                (self.config.width, self.config.height),
            )
        });
        #[cfg(target_os = "linux")]
        {
            self.selected = Some(display);
            self.ffmpeg = None;
            self.retry_at = Instant::now();
        }
        #[cfg(target_os = "windows")]
        {
            self.selected_output = display.output.clone();
            if let Some(native) = &mut self.native {
                native.select(display.output, resolution);
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn privacy(&mut self, enabled: bool, primary: &DisplayRegion) {
        if self.config.mock {
            return;
        }
        if enabled && self.dimmed.is_none() {
            if let Some(output) = &primary.output {
                // Record the output before awaiting so Drop restores it if cancelled.
                self.dimmed = Some(output.clone());
                x11::brightness(&self.config, output, "0.0").await;
            }
        } else if !enabled {
            if let Some(output) = &self.dimmed {
                if x11::brightness(&self.config, output, "1.0").await {
                    self.dimmed = None;
                }
            }
        }
    }

    pub(crate) async fn next(
        &mut self,
        sharp: bool,
        privacy: bool,
        video: CaptureVideo,
    ) -> Result<Option<CapturedFrame>> {
        let started = Instant::now();
        let mut dimensions = self.resolution.unwrap_or(self.dimensions);
        let mut timings = None;
        let pixels = if privacy {
            #[cfg(target_os = "windows")]
            if let Some(native) = &mut self.native {
                native.pause();
            }
            #[cfg(target_os = "linux")]
            {
                self.ffmpeg = None;
            }
            FramePixels::Black
        } else {
            #[cfg(target_os = "windows")]
            let native_frame = if self.config.mock {
                None
            } else {
                if self.native.is_none() {
                    self.native = windows::NativeCapture::new(
                        std::sync::Arc::clone(&self.lock_tx),
                        self.config.allow_secure_desktop,
                    )
                    .ok();
                    if let Some(native) = &mut self.native {
                        native.select(self.selected_output.clone(), self.resolution);
                    }
                }
                if let Some(native) = &mut self.native {
                    let bounds = if video.relay && video.viewport.is_none() {
                        let cap = if sharp { (1920, 1080) } else { (1600, 900) };
                        (self.config.width.min(cap.0), self.config.height.min(cap.1))
                    } else {
                        (self.config.width, self.config.height)
                    };
                    match native
                        .next(sharp, bounds, video)
                        .await
                    {
                        Ok(None) => return Ok(None),
                        Ok(frame) => frame,
                        Err(error) => {
                            tracing::debug!(%error, "Windows capture worker unavailable; restarting");
                            self.native = windows::NativeCapture::new(
                                std::sync::Arc::clone(&self.lock_tx),
                                self.config.allow_secure_desktop,
                            )
                            .ok();
                            if let Some(native) = &mut self.native {
                                native.select(self.selected_output.clone(), self.resolution);
                            }
                            Some(CapturedFrame {
                                width: dimensions.0,
                                height: dimensions.1,
                                pixels: FramePixels::Black,
                                capture_ms: 0.0,
                                encode_ms: 0.0,
                            })
                        }
                    }
                } else {
                    Some(CapturedFrame {
                        width: dimensions.0,
                        height: dimensions.1,
                        pixels: FramePixels::Black,
                        capture_ms: 0.0,
                        encode_ms: 0.0,
                    })
                }
            };
            #[cfg(target_os = "linux")]
            let native_frame = self.native_frame(sharp, video.target_fps).await;
            #[cfg(target_os = "android")]
            let native_frame = if self.config.mock {
                None
            } else {
                let Some(frame) = crate::android::frame() else {
                    if crate::android::is_capture_active() {
                        return Ok(None);
                    }
                    anyhow::bail!("Android 录屏未授权或已停止，请在被控手机上开启屏幕共享");
                };
                if self.last_android_frame == Some(frame.timestamp_us) {
                    return Ok(None);
                }
                self.last_android_frame = Some(frame.timestamp_us);
                let _ = video.target_fps;
                let bounds = self
                    .resolution
                    .unwrap_or((self.config.width, self.config.height));
                // Preserve the aspect ratio in both orientations.
                let bounds = if frame.width < frame.height && bounds.0 > bounds.1 {
                    (bounds.1, bounds.0)
                } else {
                    bounds
                };
                let target = fit_dimensions((frame.width, frame.height), bounds);
                let mut scratch = std::mem::take(&mut self.jpeg_scratch);
                let (scratch, encoded) = tokio::task::spawn_blocking(move || {
                    let encoded = encode_jpeg((&*frame).into(), target, sharp, 0.0, &mut scratch);
                    (scratch, encoded)
                })
                .await?;
                self.jpeg_scratch = scratch;
                Some(encoded?)
            };
            match native_frame {
                Some(native) => {
                    dimensions = (native.width, native.height);
                    timings = Some((native.capture_ms, native.encode_ms));
                    native.pixels
                }
                None if self.config.mock => {
                    let frame = self.mock.capture_frame()?;
                    dimensions = (frame.width, frame.height);
                    let target = self.resolution.or_else(|| {
                        (frame.rgba.len() > miryn_proto::stream::MAX_FRAME_SIZE - 1024)
                            .then_some(dimensions)
                    });
                    if let Some(target) = target {
                        let capture_ms = started.elapsed().as_secs_f32() * 1000.0;
                        let mut scratch = std::mem::take(&mut self.jpeg_scratch);
                        let (scratch, encoded) = tokio::task::spawn_blocking(move || {
                            let encoded = encode_jpeg(
                                (&frame).into(),
                                target,
                                sharp,
                                capture_ms,
                                &mut scratch,
                            );
                            (scratch, encoded)
                        })
                        .await?;
                        self.jpeg_scratch = scratch;
                        let frame = encoded?;
                        dimensions = (frame.width, frame.height);
                        timings = Some((frame.capture_ms, frame.encode_ms));
                        frame.pixels
                    } else {
                        FramePixels::Rgba(frame.rgba)
                    }
                }
                None => FramePixels::Black,
            }
        };
        self.dimensions = dimensions;
        let (capture_ms, encode_ms) =
            timings.unwrap_or_else(|| (started.elapsed().as_secs_f32() * 1000.0, 0.0));
        Ok(Some(CapturedFrame {
            width: dimensions.0,
            height: dimensions.1,
            pixels,
            capture_ms,
            encode_ms,
        }))
    }

    #[cfg(target_os = "linux")]
    async fn native_frame(&mut self, sharp: bool, target_fps: u32) -> Option<CapturedFrame> {
        if self.config.mock || Instant::now() < self.retry_at {
            return None;
        }
        let started = Instant::now();
        let result = async {
            let settings = (sharp, target_fps);
            if !self
                .ffmpeg
                .as_ref()
                .is_some_and(|(current, _)| *current == settings)
            {
                self.ffmpeg = None;
                self.ffmpeg = Some((
                    settings,
                    x11::Ffmpeg::launch(
                        &self.config,
                        sharp,
                        self.selected.as_ref(),
                        self.resolution,
                        target_fps,
                    )
                    .await?,
                ));
            }
            let (_, ffmpeg) = self.ffmpeg.as_mut().context("capture child missing")?;
            let jpeg = ffmpeg.read().await?;
            let (width, height) = jpeg_dimensions(&jpeg).context("invalid JPEG dimensions")?;
            // FFmpeg emits completed JPEGs and exposes no separate stage timings on this pipe.
            Ok::<_, anyhow::Error>(CapturedFrame {
                width,
                height,
                pixels: FramePixels::Jpeg(jpeg),
                capture_ms: started.elapsed().as_secs_f32() * 1000.0,
                encode_ms: 0.0,
            })
        };
        match tokio::time::timeout(Duration::from_secs(3), result).await {
            Ok(Ok(frame)) => Some(frame),
            failure => {
                tracing::debug!(reason = ?failure.err(), "X11 capture unavailable; retrying shortly");
                self.ffmpeg = None;
                self.retry_at = Instant::now() + Duration::from_secs(2);
                None
            }
        }
    }
}

fn fit_dimensions((width, height): (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(bounds.0) / f64::from(width))
        .min(f64::from(bounds.1) / f64::from(height))
        .min(1.0);
    (
        (f64::from(width) * scale).max(1.0) as u32,
        (f64::from(height) * scale).max(1.0) as u32,
    )
}

const MAX_JPEG_BYTES: usize = miryn_proto::stream::MAX_FRAME_SIZE / 2;

struct PixelSource<'a> {
    width: u32,
    height: u32,
    stride: usize,
    data: &'a [u8],
    bgra: bool,
}

impl<'a> From<&'a RawFrame> for PixelSource<'a> {
    fn from(frame: &'a RawFrame) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            data: &frame.rgba,
            bgra: false,
        }
    }
}

#[derive(Default)]
struct JpegScratch {
    #[cfg(target_os = "windows")]
    scaled: Vec<u8>,
    rgb: Vec<u8>,
    jpeg: Vec<u8>,
    columns: Vec<usize>,
}

fn encode_jpeg(
    frame: PixelSource<'_>,
    (width, height): (u32, u32),
    sharp: bool,
    capture_ms: f32,
    scratch: &mut JpegScratch,
) -> Result<CapturedFrame> {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

    let started = Instant::now();
    let (pixels, color) =
        if (width, height) == (frame.width, frame.height) && frame.stride == width as usize * 4 {
            // The encoder accepts contiguous DXGI pixels directly and can convert them with SIMD.
            (
                frame.data,
                if frame.bgra {
                    ColorType::Bgra
                } else {
                    ColorType::Rgba
                },
            )
        } else {
            scratch.rgb.clear();
            scratch.rgb.reserve(width as usize * height as usize * 3);
            scratch.columns.clear();
            scratch
                .columns
                .extend((0..width).map(|x| (x * frame.width / width) as usize * 4));
            let (r, b) = if frame.bgra { (2, 0) } else { (0, 2) };
            for y in 0..height {
                let row = (y * frame.height / height) as usize * frame.stride;
                for column in &scratch.columns {
                    let offset = row + column;
                    scratch.rgb.extend_from_slice(&[
                        frame.data[offset + r],
                        frame.data[offset + 1],
                        frame.data[offset + b],
                    ]);
                }
            }
            (scratch.rgb.as_slice(), ColorType::Rgb)
        };
    let jpeg = &mut scratch.jpeg;
    let quality = if sharp { 75 } else { 62 };
    for quality in [quality, 45, 25] {
        jpeg.clear();
        let mut encoder = Encoder::new(&mut *jpeg, quality);
        encoder.set_sampling_factor(if sharp {
            SamplingFactor::R_4_4_4
        } else {
            SamplingFactor::R_4_2_0
        });
        encoder.encode(pixels, width.try_into()?, height.try_into()?, color)?;
        if jpeg.len() <= MAX_JPEG_BYTES {
            break;
        }
    }
    anyhow::ensure!(
        jpeg.len() <= MAX_JPEG_BYTES,
        "desktop JPEG exceeded the frame budget"
    );
    Ok(CapturedFrame {
        width,
        height,
        pixels: FramePixels::Jpeg(jpeg.clone()),
        capture_ms,
        encode_ms: started.elapsed().as_secs_f32() * 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use anyhow::{bail, Result};
    use miryn_media::capture::RawFrame;

    use super::{encode_jpeg, fit_dimensions, FramePixels, JpegScratch};

    #[test]
    fn encodes_padded_rgba_rows_as_native_and_scaled_jpeg() -> Result<()> {
        let width = 64;
        let height = 32;
        let stride = width as usize * 4 + 16;
        let frame = RawFrame {
            width,
            height,
            timestamp_us: 0,
            stride,
            rgba: (0..stride * height as usize)
                .map(|i| (i % 251) as u8)
                .collect(),
        };
        let mut scratch = JpegScratch::default();
        for dimensions in [(width, height), fit_dimensions((width, height), (32, 32))] {
            for sharp in [true, false] {
                let encoded = encode_jpeg((&frame).into(), dimensions, sharp, 1.0, &mut scratch)?;
                let FramePixels::Jpeg(bytes) = encoded.pixels else {
                    bail!("expected JPEG");
                };
                let decoded =
                    image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)?;
                assert_eq!((decoded.width(), decoded.height()), dimensions);
                let sof = bytes
                    .windows(2)
                    .position(|marker| marker == [0xff, 0xc0])
                    .ok_or_else(|| anyhow::anyhow!("missing baseline JPEG frame header"))?;
                assert_eq!(bytes[sof + 11], if sharp { 0x11 } else { 0x22 });
                assert_eq!(encoded.capture_ms, 1.0);
                assert!(encoded.encode_ms > 0.0);
            }
        }
        Ok(())
    }

    #[test]
    fn encodes_5k_frames_with_headroom_for_quic_framing() -> Result<()> {
        use miryn_media::capture::{mock::MockCapturer, ScreenCapturer};

        let mut capture = MockCapturer::new(640, 360);
        let encoded = encode_jpeg(
            (&capture.capture_frame()?).into(),
            (5120, 2160),
            true,
            0.0,
            &mut JpegScratch::default(),
        )?;
        let FramePixels::Jpeg(bytes) = encoded.pixels else {
            bail!("expected JPEG");
        };
        assert!(bytes.len() <= super::MAX_JPEG_BYTES);
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)?;
        assert_eq!((decoded.width(), decoded.height()), (5120, 2160));
        Ok(())
    }

    #[tokio::test]
    async fn non_mock_capture_never_falls_back_to_mock_rgba() -> Result<()> {
        let mut capture = super::Capture::new(crate::config::CaptureConfig {
            mock: false,
            width: 320,
            height: 180,
            fps: 30,
            lock_on_connect: false,
            allow_secure_desktop: false,
            #[cfg(target_os = "linux")]
            display: ":99".into(),
            #[cfg(target_os = "linux")]
            xauthority: None,
        });
        for _ in 0..5 {
            if let Some(frame) = capture
                .next(
                    false,
                    false,
                    super::CaptureVideo {
                        target_fps: 30,
                        #[cfg(target_os = "windows")]
                        viewport: None,
                        #[cfg(target_os = "windows")]
                        relay: true,
                        #[cfg(target_os = "windows")]
                        prefer_h264: false,
                        #[cfg(target_os = "windows")]
                        force_keyframe: true,
                        #[cfg(target_os = "windows")]
                        bitrate_scale_pct: 100,
                    },
                )
                .await?
            {
                assert!(
                    !matches!(frame.pixels, FramePixels::Rgba(_)),
                    "non-mock capture must never fall back to MockCapturer RGBA"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(output) = &self.dimmed {
            x11::restore_brightness(&self.config, output);
        }
    }
}

#[cfg(target_os = "linux")]
fn jpeg_dimensions(jpeg: &[u8]) -> Option<(u32, u32)> {
    let mut offset = 2;
    while jpeg.get(offset) == Some(&0xff) {
        let marker = *jpeg.get(offset + 1)?;
        offset += 2;
        if marker == 0xff {
            offset -= 1;
            continue;
        }
        let size = u16::from_be_bytes([*jpeg.get(offset)?, *jpeg.get(offset + 1)?]) as usize;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) && size >= 7 {
            let height = u16::from_be_bytes([*jpeg.get(offset + 3)?, *jpeg.get(offset + 4)?]);
            let width = u16::from_be_bytes([*jpeg.get(offset + 5)?, *jpeg.get(offset + 6)?]);
            return (width > 0 && height > 0).then_some((width.into(), height.into()));
        }
        if marker == 0xda || size < 2 {
            break;
        }
        offset += size;
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) mod x11 {
    use anyhow::{bail, ensure, Context, Result};
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, ChildStdout, Command},
    };

    use super::{DisplayInfo, DisplayRegion, MAX_JPEG_BYTES};
    use crate::config::CaptureConfig;

    pub(crate) fn command(tool: &str, config: &CaptureConfig) -> Command {
        let mut command = Command::new(tool);
        command.env("DISPLAY", &config.display).kill_on_drop(true);
        if let Some(path) = &config.xauthority {
            command.env("XAUTHORITY", path);
        }
        command
    }

    pub(crate) async fn geometry(config: &CaptureConfig) -> Result<(u32, u32)> {
        if let Ok(result) = command("xrandr", config).arg("--current").output().await {
            if result.status.success() {
                let output = String::from_utf8_lossy(&result.stdout);
                if let Some((_, rest)) = output
                    .lines()
                    .next()
                    .and_then(|line| line.split_once("current "))
                {
                    let current = rest.split(',').next().unwrap_or_default();
                    if let Some((width, height)) = current.split_once('x') {
                        return Ok((width.trim().parse()?, height.trim().parse()?));
                    }
                }
            }
        }
        let result = command("xdotool", config)
            .arg("getdisplaygeometry")
            .output()
            .await?;
        ensure!(
            result.status.success(),
            "X11 display {} is unavailable",
            config.display
        );
        let output = String::from_utf8_lossy(&result.stdout);
        let mut values = output.split_whitespace();
        Ok((
            values.next().context("missing X11 width")?.parse()?,
            values.next().context("missing X11 height")?.parse()?,
        ))
    }

    pub(super) async fn displays(config: &CaptureConfig) -> Result<Vec<DisplayRegion>> {
        let output = command("xrandr", config)
            .arg("--listmonitors")
            .output()
            .await?;
        ensure!(output.status.success(), "could not enumerate X11 monitors");
        let displays: Vec<_> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(parse_monitor)
            .collect();
        ensure!(!displays.is_empty(), "no X11 monitors found");
        Ok(displays)
    }

    fn parse_monitor(line: &str) -> Option<DisplayRegion> {
        let mut fields = line.split_whitespace();
        let index = fields.next()?.strip_suffix(':')?.parse().ok()?;
        let name_flags = fields.next()?;
        let name = name_flags.trim_start_matches(['+', '*']).to_owned();
        let primary = name_flags.contains('*');
        let (width, rest) = fields.next()?.split_once('x')?;
        let height_end = rest.find(['+', '-'])?;
        let (height, offsets) = rest.split_at(height_end);
        let y_start = offsets[1..].find(['+', '-'])? + 1;
        let (x, y) = offsets.split_at(y_start);
        let width: u32 = width.split('/').next()?.parse().ok()?;
        let height: u32 = height.split('/').next()?.parse().ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        Some(DisplayRegion {
            info: DisplayInfo {
                index,
                name,
                width,
                height,
                primary,
            },
            x: x.parse().ok()?,
            y: y.parse().ok()?,
            output: fields
                .next()
                .filter(|output| *output != "none")
                .map(str::to_owned),
        })
    }

    pub(super) async fn brightness(config: &CaptureConfig, output: &str, value: &str) -> bool {
        let mut cmd = command("xrandr", config);
        cmd.args(["--output", output, "--brightness", value])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        matches!(tokio::time::timeout(Duration::from_secs(1), cmd.status()).await, Ok(Ok(status)) if status.success())
    }

    pub(super) fn restore_brightness(config: &CaptureConfig, output: &str) {
        let mut command = std::process::Command::new("xrandr");
        command.env("DISPLAY", &config.display);
        if let Some(path) = &config.xauthority {
            command.env("XAUTHORITY", path);
        }
        let Ok(mut child) = command
            .args(["--output", output, "--brightness", "1.0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                _ => return,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    pub(crate) struct Ffmpeg {
        _child: Child,
        stdout: BufReader<ChildStdout>,
    }

    impl Ffmpeg {
        pub(crate) async fn launch(
            config: &CaptureConfig,
            sharp: bool,
            region: Option<&DisplayRegion>,
            resolution: Option<(u32, u32)>,
            fps: u32,
        ) -> Result<Self> {
            let (width, height, x, y) = match region {
                Some(region) => (region.info.width, region.info.height, region.x, region.y),
                None => {
                    let (width, height) = geometry(config).await?;
                    (width, height, 0, 0)
                }
            };
            let filter = match resolution {
                Some((width, height)) => format!("scale={width}:{height}"),
                None => format!(
                    "scale=w='min(iw,{})':h='min(ih,{})':force_original_aspect_ratio=decrease:force_divisible_by=2",
                    config.width, config.height
                ),
            };
            let large = resolution.unwrap_or((width, height));
            let mut child = command("ffmpeg", config)
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "x11grab",
                    "-framerate",
                    &fps.to_string(),
                    "-video_size",
                    &format!("{width}x{height}"),
                    "-grab_x",
                    &x.to_string(),
                    "-grab_y",
                    &y.to_string(),
                    "-i",
                    &config.display,
                    "-vf",
                    &filter,
                    "-threads",
                    "1",
                    "-pix_fmt",
                    if sharp { "yuvj444p" } else { "yuvj420p" },
                    "-q:v",
                    match (large.0 * large.1 >= 3840 * 2160, sharp) {
                        (true, true) => "6",
                        (true, false) => "10",
                        (false, true) => "4",
                        (false, false) => "8",
                    },
                    "-f",
                    "mjpeg",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let stdout = BufReader::new(child.stdout.take().context("FFmpeg stdout unavailable")?);
            Ok(Self {
                _child: child,
                stdout,
            })
        }

        pub(crate) async fn read(&mut self) -> Result<Vec<u8>> {
            let mut frame = Vec::new();
            let mut previous = 0;
            loop {
                let buffer = self.stdout.fill_buf().await?;
                if buffer.is_empty() {
                    bail!("FFmpeg closed its frame stream");
                }
                let mut found = None;
                for (index, &byte) in buffer.iter().enumerate() {
                    if frame.is_empty() && previous == 0xff && byte == 0xd8 {
                        frame.push(0xff);
                    }
                    if !frame.is_empty() {
                        frame.push(byte);
                        ensure!(frame.len() <= MAX_JPEG_BYTES, "FFmpeg JPEG too large");
                        if previous == 0xff && byte == 0xd9 {
                            found = Some(index + 1);
                            break;
                        }
                    }
                    previous = byte;
                }
                let consumed = found.unwrap_or(buffer.len());
                self.stdout.consume(consumed);
                if found.is_some() {
                    return Ok(frame);
                }
            }
        }
    }
}
