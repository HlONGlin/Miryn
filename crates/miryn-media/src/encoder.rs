use crate::capture::RawFrame;
use anyhow::{anyhow, bail, ensure, Context, Result};
use miryn_proto::{PlatformKind, QualityMode, VideoCodec, VideoEncoderKind, VideoFramePacket};
use std::{
    future::Future,
    io::Write,
    process::{Command, Stdio},
    time::Duration,
};

pub trait VideoEncoder: Send {
    fn kind(&self) -> VideoEncoderKind;
    fn set_quality_mode(&mut self, mode: QualityMode);
    fn set_bitrate_kbps(&mut self, kbps: u32);
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<VideoFramePacket>;
}

pub struct EncoderProber;

impl EncoderProber {
    pub const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

    pub fn candidates(platform: PlatformKind) -> &'static [VideoEncoderKind] {
        use VideoEncoderKind::*;
        match platform {
            PlatformKind::Windows => &[Nvenc, IntelQsv, AmdAmf, OpenH264Software],
            _ => &[VaApi, Nvenc, OpenH264Software],
        }
    }

    pub async fn probe(platform: PlatformKind) -> Box<dyn VideoEncoder> {
        Self::probe_with(platform, probe_ffmpeg).await
    }

    pub async fn probe_with<F, Fut>(platform: PlatformKind, mut probe: F) -> Box<dyn VideoEncoder>
    where
        F: FnMut(VideoEncoderKind) -> Fut,
        Fut: Future<Output = Result<Box<dyn VideoEncoder>>>,
    {
        for &kind in Self::candidates(platform) {
            if kind == VideoEncoderKind::OpenH264Software {
                return Box::new(SoftwareFallbackEncoder::new());
            }
            match tokio::time::timeout(Self::PROBE_TIMEOUT, async { probe(kind).await }).await {
                Ok(Ok(encoder)) => return encoder,
                Ok(Err(error)) => tracing::debug!(?kind, %error, "hardware encoder unavailable"),
                Err(_) => tracing::debug!(?kind, "hardware encoder probe timed out"),
            }
        }
        Box::new(SoftwareFallbackEncoder::new())
    }
}

struct FrameSequence {
    next_frame_id: u64,
    mode: QualityMode,
}

impl Default for FrameSequence {
    fn default() -> Self {
        Self {
            next_frame_id: 0,
            mode: QualityMode::SmoothMotion420,
        }
    }
}

impl FrameSequence {
    fn packet(
        &mut self,
        frame: &RawFrame,
        codec: VideoCodec,
        payload: Vec<u8>,
    ) -> VideoFramePacket {
        let frame_id = self.next_frame_id;
        self.next_frame_id += 1;
        VideoFramePacket {
            frame_id,
            timestamp_us: frame.timestamp_us,
            width: frame.width,
            height: frame.height,
            codec,
            quality_mode: self.mode,
            is_keyframe: true, // Each packet carries an independently decodable frame.
            payload,
            lightweight_tag: None,
        }
    }
}

/// Lossless software fallback. The frozen wire protocol carries framed RLE
/// using RawRgbaMock until a dedicated codec discriminator is available.
#[derive(Default)]
pub struct SoftwareFallbackEncoder {
    frames: FrameSequence,
    bitrate_kbps: Option<u32>,
}

impl SoftwareFallbackEncoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VideoEncoder for SoftwareFallbackEncoder {
    fn kind(&self) -> VideoEncoderKind {
        VideoEncoderKind::OpenH264Software
    }

    fn set_quality_mode(&mut self, mode: QualityMode) {
        self.frames.mode = mode;
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = Some(kbps.max(1));
    }

    fn encode(&mut self, frame: &RawFrame, _force_keyframe: bool) -> Result<VideoFramePacket> {
        let packed = frame.packed()?;
        let (codec, payload) = software_frame(
            frame,
            &packed,
            self.frames.mode,
            self.bitrate_kbps.unwrap_or(8_000),
        );
        Ok(self.frames.packet(frame, codec, payload))
    }
}

#[cfg(feature = "mock")]
#[derive(Default)]
pub struct MockEncoder {
    frames: FrameSequence,
}

#[cfg(feature = "mock")]
impl MockEncoder {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(feature = "mock")]
impl VideoEncoder for MockEncoder {
    fn kind(&self) -> VideoEncoderKind {
        VideoEncoderKind::MockRaw
    }

    fn set_quality_mode(&mut self, mode: QualityMode) {
        self.frames.mode = mode;
    }

    fn set_bitrate_kbps(&mut self, _kbps: u32) {}

    fn encode(&mut self, frame: &RawFrame, _force_keyframe: bool) -> Result<VideoFramePacket> {
        Ok(self
            .frames
            .packet(frame, VideoCodec::RawRgbaMock, frame.packed()?.into_owned()))
    }
}

const RLE_HEADER: &[u8] = b"MRLE\x01";

fn encode_rle(rgba: &[u8]) -> Vec<u8> {
    let mut output = RLE_HEADER.to_vec();
    let mut position = 0;
    while position < rgba.len() {
        let pixel = &rgba[position..position + 4];
        let mut run = 1;
        while run < 255 && rgba.get(position + run * 4..position + (run + 1) * 4) == Some(pixel) {
            run += 1;
        }
        output.push(run as u8);
        output.extend_from_slice(pixel);
        if output.len() >= rgba.len() {
            return rgba.to_vec();
        }
        position += run * 4;
    }
    output
}

fn decode_rgba(payload: &[u8], len: usize) -> Result<Vec<u8>> {
    if payload.len() == len {
        return Ok(payload.to_vec());
    }
    let encoded = payload
        .strip_prefix(RLE_HEADER)
        .context("invalid RGBA packet size or header")?;
    ensure!(encoded.len() % 5 == 0, "truncated RGBA run");
    let decoded_len = encoded.as_chunks::<5>().0.iter().try_fold(0_usize, |count, run| {
        ensure!(run[0] > 0, "empty RGBA run");
        count
            .checked_add(usize::from(run[0]) * 4)
            .context("RGBA run size overflow")
    })?;
    ensure!(
        decoded_len == len,
        "RGBA run length does not match frame dimensions"
    );
    let mut rgba = Vec::with_capacity(len);
    for run in encoded.as_chunks::<5>().0 {
        for _ in 0..run[0] {
            rgba.extend_from_slice(&run[1..]);
        }
    }
    Ok(rgba)
}

pub fn decode_frame_packet(packet: &VideoFramePacket) -> Result<RawFrame> {
    let (stride, len) = RawFrame::layout(packet.width, packet.height)?;
    let rgba = match packet.codec {
        VideoCodec::RawRgbaMock => decode_rgba(&packet.payload, len)?,
        VideoCodec::H264 => {
            let rgba = run_ffmpeg(
                &[
                    "-f",
                    "h264",
                    "-i",
                    "pipe:0",
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgba",
                    "pipe:1",
                ],
                &packet.payload,
            )?;
            ensure!(
                rgba.len() == len,
                "decoded H.264 frame dimensions do not match the packet"
            );
            rgba
        }
        codec => bail!("unsupported video codec {codec:?}"),
    };
    Ok(RawFrame {
        width: packet.width,
        height: packet.height,
        timestamp_us: packet.timestamp_us,
        stride,
        rgba,
    })
}

async fn probe_ffmpeg(kind: VideoEncoderKind) -> Result<Box<dyn VideoEncoder>> {
    let encoder = FfmpegEncoder {
        kind,
        frames: FrameSequence::default(),
        bitrate_kbps: 8_000,
    };
    let mut command = tokio::process::Command::new("ffmpeg");
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    command
        .kill_on_drop(true)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    command.args(encoder.device_args());
    command.args(["-f", "lavfi", "-i", "color=size=128x128:rate=60"]);
    command.args(encoder.output_args(128, 128));
    let output = command.args(["-f", "h264", "pipe:1"]).output().await?;
    ensure!(
        output.status.success() && !output.stdout.is_empty(),
        "FFmpeg could not initialize {kind:?}"
    );
    Ok(Box::new(encoder))
}

struct FfmpegEncoder {
    kind: VideoEncoderKind,
    frames: FrameSequence,
    bitrate_kbps: u32,
}

impl FfmpegEncoder {
    fn device_args(&self) -> Vec<&'static str> {
        if self.kind == VideoEncoderKind::VaApi {
            vec!["-vaapi_device", "/dev/dri/renderD128"]
        } else {
            vec![]
        }
    }

    fn output_args(&self, width: u32, height: u32) -> Vec<String> {
        use VideoEncoderKind::*;
        let (encoder, pixel_format) = match self.kind {
            Nvenc if self.frames.mode == QualityMode::SharpText444 => ("h264_nvenc", "yuv444p"),
            Nvenc => ("h264_nvenc", "yuv420p"),
            IntelQsv => ("h264_qsv", "nv12"),
            AmdAmf => ("h264_amf", "nv12"),
            VaApi => ("h264_vaapi", "nv12"),
            _ => unreachable!("FFmpeg hardware encoders use hardware kinds"),
        };
        let filter = if self.kind == VaApi {
            format!("format={pixel_format},hwupload")
        } else {
            format!("format={pixel_format}")
        };
        let mut args: Vec<_> = ["-vf", &filter, "-c:v", encoder, "-frames:v", "1"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        args.extend(rate_args(width, height, self.bitrate_kbps));
        args
    }
}

impl VideoEncoder for FfmpegEncoder {
    fn kind(&self) -> VideoEncoderKind {
        self.kind
    }

    fn set_quality_mode(&mut self, mode: QualityMode) {
        self.frames.mode = mode;
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps.max(1);
    }

    fn encode(&mut self, frame: &RawFrame, _force_keyframe: bool) -> Result<VideoFramePacket> {
        let packed = frame.packed()?;
        let result = if self.frames.mode == QualityMode::SharpText444
            && self.kind != VideoEncoderKind::Nvenc
        {
            // These H.264 implementations expose only 4:2:0 encode surfaces.
            None
        } else {
            let options = self.output_args(frame.width, frame.height);
            match encode_h264(frame, &packed, self.device_args(), &options) {
                Ok(payload) => Some(payload),
                Err(error) => {
                    tracing::debug!(kind = ?self.kind, %error, "using lossless frame fallback");
                    None
                }
            }
        };
        let (codec, payload) = result.map_or_else(
            || software_frame(frame, &packed, self.frames.mode, self.bitrate_kbps),
            |payload| (VideoCodec::H264, payload),
        );
        Ok(self.frames.packet(frame, codec, payload))
    }
}

fn rate_args(width: u32, height: u32, base_kbps: u32) -> [String; 6] {
    let pixels = u64::from(width) * u64::from(height);
    let scale = (pixels as f64 / (1920.0 * 1080.0)).max(1.0);
    let bitrate = (f64::from(base_kbps) * scale).round().clamp(1.0, 40_000.0) as u32;
    let peak = (bitrate + bitrate.div_ceil(4)).min(40_000);
    [
        "-b:v".into(),
        format!("{bitrate}k"),
        "-maxrate".into(),
        format!("{peak}k"),
        "-bufsize".into(),
        format!("{peak}k"),
    ]
}

fn software_frame(
    frame: &RawFrame,
    packed: &[u8],
    mode: QualityMode,
    bitrate: u32,
) -> (VideoCodec, Vec<u8>) {
    let payload = encode_rle(packed);
    if payload.len() > miryn_proto::stream::MAX_FRAME_SIZE - 1024 {
        let pixel_format = if mode == QualityMode::SharpText444 {
            "yuv444p"
        } else {
            "yuv420p"
        };
        let mut options = [
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            pixel_format,
            "-frames:v",
            "1",
        ]
        .map(str::to_owned)
        .to_vec();
        options.extend(rate_args(frame.width, frame.height, bitrate));
        match encode_h264(frame, packed, vec![], &options) {
            Ok(encoded) => return (VideoCodec::H264, encoded),
            Err(error) => tracing::debug!(%error, "using lossless software frame"),
        }
    }
    (VideoCodec::RawRgbaMock, payload)
}

fn encode_h264(
    frame: &RawFrame,
    packed: &[u8],
    device: Vec<&'static str>,
    options: &[String],
) -> Result<Vec<u8>> {
    let dimensions = format!("{}x{}", frame.width, frame.height);
    let input = [
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-video_size",
        &dimensions,
        "-framerate",
        "60",
        "-i",
        "pipe:0",
    ];
    let args: Vec<_> = device
        .into_iter()
        .chain(input)
        .chain(options.iter().map(String::as_str))
        .chain(["-f", "h264", "pipe:1"])
        .collect();
    run_ffmpeg(&args, packed)
}

fn run_ffmpeg(args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut command = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start FFmpeg")?;
    let mut stdin = child.stdin.take().context("missing FFmpeg input pipe")?;
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output();
        let written = writer
            .join()
            .map_err(|_| anyhow!("FFmpeg input writer panicked"))?;
        let output = output.context("collect FFmpeg output")?;
        ensure!(
            output.status.success(),
            "FFmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        written.context("write FFmpeg input")?;
        Ok(output)
    })?;
    ensure!(!output.stdout.is_empty(), "FFmpeg returned no frame");
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_and_software_rates_scale_to_4k_and_cap_at_40_mbps() {
        use VideoEncoderKind::{AmdAmf, IntelQsv, Nvenc, VaApi};
        let full_hd = rate_args(1920, 1080, 8_000);
        let uhd = rate_args(3840, 2160, 8_000);
        let ultrawide = rate_args(5120, 2160, 8_000);
        assert_eq!(
            &full_hd,
            &["-b:v", "8000k", "-maxrate", "10000k", "-bufsize", "10000k"]
        );
        assert_eq!(
            &uhd,
            &["-b:v", "32000k", "-maxrate", "40000k", "-bufsize", "40000k"]
        );
        assert_eq!(ultrawide, rate_args(5120, 2880, 8_000));
        assert_eq!(ultrawide[1], "40000k");
        for kind in [Nvenc, IntelQsv, AmdAmf, VaApi] {
            let encoder = FfmpegEncoder {
                kind,
                frames: FrameSequence::default(),
                bitrate_kbps: 8_000,
            };
            assert!(encoder.output_args(3840, 2160).ends_with(&uhd));
            assert!(encoder.output_args(5120, 2160).ends_with(&ultrawide));
        }
    }
}
