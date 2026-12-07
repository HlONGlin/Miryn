//! X11 capture uses FFmpeg's XCB grabber. Wayland capture uses the
//! ScreenCast portal and GStreamer's pipewiresrc and y4menc plugins.

use super::{timestamp_us, RawFrame, ScreenCapturer};
use anyhow::{bail, ensure, Context, Result};
use miryn_proto::PlatformKind;
use std::{
    io::{BufRead, BufReader, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, Stdio},
    sync::{mpsc, Mutex},
    time::Duration,
};

mod portal;

#[derive(Debug, thiserror::Error)]
#[error("no Linux desktop session detected")]
pub struct HeadlessSessionError;

impl HeadlessSessionError {
    pub fn platform(&self) -> PlatformKind {
        PlatformKind::LinuxHeadless
    }
}

pub fn session_kind(
    session_type: Option<&str>,
    wayland_display: bool,
    display: bool,
) -> PlatformKind {
    match session_type {
        Some(kind) if kind.eq_ignore_ascii_case("wayland") => PlatformKind::LinuxWayland,
        Some(kind) if kind.eq_ignore_ascii_case("x11") => PlatformKind::LinuxX11,
        _ if wayland_display => PlatformKind::LinuxWayland,
        _ if display => PlatformKind::LinuxX11,
        _ => PlatformKind::LinuxHeadless,
    }
}

pub fn detect_session() -> PlatformKind {
    session_kind(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()),
        std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()),
    )
}

pub fn create_capturer(platform: PlatformKind) -> Result<Box<dyn ScreenCapturer>> {
    match platform {
        PlatformKind::LinuxX11 => Ok(Box::new(XShmCapturer::new()?)),
        PlatformKind::LinuxWayland => Ok(Box::new(PipeWirePortalCapturer::new()?)),
        PlatformKind::LinuxHeadless => Err(HeadlessSessionError.into()),
        PlatformKind::Windows => bail!("Windows capture is unavailable on Linux"),
    }
}

pub struct XShmCapturer(DesktopProcess);

impl XShmCapturer {
    pub fn new() -> Result<Self> {
        let display = std::env::var("DISPLAY")
            .ok()
            .filter(|value| !value.is_empty())
            .context("X11 capture requires DISPLAY")?;
        let mut command = Command::new("ffmpeg");
        // x11grab uses the XCB MIT-SHM image path when the X server supports it.
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "x11grab",
            "-framerate",
            "60",
            "-i",
            &display,
            "-pix_fmt",
            "yuv444p",
            "-f",
            "yuv4mpegpipe",
            "pipe:1",
        ]);
        Ok(Self(
            DesktopProcess::start(command).context("start FFmpeg X11 capture")?,
        ))
    }
}

impl ScreenCapturer for XShmCapturer {
    fn backend_name(&self) -> &'static str {
        "x11-xshm"
    }

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions
    }

    fn capture_frame(&mut self) -> Result<RawFrame> {
        self.0.capture_frame()
    }
}

pub struct PipeWirePortalCapturer {
    capture: DesktopProcess,
    _session: portal::Session,
}

impl PipeWirePortalCapturer {
    pub fn new() -> Result<Self> {
        let available = Command::new("gst-inspect-1.0")
            .arg("pipewiresrc")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("check the GStreamer PipeWire plugin")?;
        ensure!(available.success(), "GStreamer pipewiresrc is unavailable");
        let (session, fd, node) = portal::open()?;
        let mut command = Command::new("gst-launch-1.0");
        command.args([
            "-q",
            "pipewiresrc",
            "fd=3",
            &format!("path={node}"),
            "!",
            "queue",
            "leaky=downstream",
            "max-size-buffers=2",
            "!",
            "videoconvert",
            "!",
            "video/x-raw,format=I420,colorimetry=bt601",
            "!",
            "y4menc",
            "!",
            "fdsink",
            "fd=1",
            "sync=false",
        ]);
        let source = fd.as_raw_fd();
        extern "C" {
            fn dup2(src: i32, dst: i32) -> i32;
            fn fcntl(fd: i32, command: i32, ...) -> i32;
        }
        // Only the GStreamer child inherits the portal's remote descriptor.
        // The closure runs before exec and only invokes async-signal-safe syscalls.
        unsafe {
            command.pre_exec(move || {
                let inherited = if source == 3 {
                    fcntl(3, 2, 0_i32)
                } else {
                    dup2(source, 3)
                };
                if inherited == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let capture =
            DesktopProcess::start(command).context("start authorized PipeWire capture")?;
        Ok(Self {
            capture,
            _session: session,
        })
    }
}

impl ScreenCapturer for PipeWirePortalCapturer {
    fn backend_name(&self) -> &'static str {
        "wayland-pipewire"
    }

    fn dimensions(&self) -> (u32, u32) {
        self.capture.dimensions
    }

    fn capture_frame(&mut self) -> Result<RawFrame> {
        self.capture.capture_frame()
    }
}

struct DesktopProcess {
    child: Child,
    frames: Mutex<mpsc::Receiver<Result<RawFrame>>>,
    first_frame: Option<RawFrame>,
    dimensions: (u32, u32),
}

impl DesktopProcess {
    const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

    fn start(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("missing desktop capture pipe")?;
        let (send, frames) = mpsc::sync_channel(1);
        let mut process = Self {
            child,
            frames: Mutex::new(frames),
            first_frame: None,
            dimensions: (0, 0),
        };
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let mut reader = BufReader::new(stdout);
                let format = YuvFormat::read_header(&mut reader)?;
                while send.send(Ok(format.read_frame(&mut reader)?)).is_ok() {}
                Ok(())
            })();
            if let Err(error) = result {
                let _ = send.send(Err(error));
            }
        });

        let frame = process
            .capture_frame()
            .context("read first desktop frame")?;
        process.first_frame = Some(frame);
        Ok(process)
    }

    fn capture_frame(&mut self) -> Result<RawFrame> {
        let frame = match self.first_frame.take() {
            Some(frame) => frame,
            None => self
                .frames
                .get_mut()
                .expect("exclusive desktop receiver")
                .recv_timeout(Self::FRAME_TIMEOUT)
                .context("waiting for desktop frame")??,
        };
        self.dimensions = (frame.width, frame.height);
        Ok(frame)
    }
}

impl Drop for DesktopProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct YuvFormat {
    width: u32,
    height: u32,
    chroma_step: usize,
}

impl YuvFormat {
    fn read_header(reader: &mut impl BufRead) -> Result<Self> {
        let header = header_line(reader)?;
        let mut words = header.split_ascii_whitespace();
        ensure!(
            words.next() == Some("YUV4MPEG2"),
            "invalid desktop video header"
        );
        let mut width = 0;
        let mut height = 0;
        let mut chroma_step = 2;
        for item in words {
            let (field, value) = item.split_at(1);
            match field {
                "W" => width = value.parse()?,
                "H" => height = value.parse()?,
                "C" if value == "444" => chroma_step = 1,
                "C" if matches!(value, "420" | "420jpeg" | "420mpeg2" | "420paldv") => {
                    chroma_step = 2
                }
                "C" => bail!("unsupported desktop chroma layout {value}"),
                _ => {}
            }
        }
        RawFrame::layout(width, height)?;
        Ok(Self {
            width,
            height,
            chroma_step,
        })
    }

    fn read_frame(&self, reader: &mut impl BufRead) -> Result<RawFrame> {
        ensure!(
            header_line(reader)?.split_ascii_whitespace().next() == Some("FRAME"),
            "invalid desktop frame header"
        );
        let (stride, len) = RawFrame::layout(self.width, self.height)?;
        let (width, height) = (self.width as usize, self.height as usize);
        let luma_len = width * height;
        let chroma_width = width.div_ceil(self.chroma_step);
        let chroma_len = chroma_width * height.div_ceil(self.chroma_step);
        let mut planes = vec![0; luma_len + 2 * chroma_len];
        reader.read_exact(&mut planes)?;
        let mut rgba = vec![0; len];
        for (row, pixels) in rgba.chunks_exact_mut(stride).enumerate() {
            for (col, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                let uv = row / self.chroma_step * chroma_width + col / self.chroma_step;
                let y = 298 * (i32::from(planes[row * width + col]) - 16).max(0);
                let u = i32::from(planes[luma_len + uv]) - 128;
                let v = i32::from(planes[luma_len + chroma_len + uv]) - 128;
                let byte = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
                pixel.copy_from_slice(&[
                    byte(y + 409 * v),
                    byte(y - 100 * u - 208 * v),
                    byte(y + 516 * u),
                    255,
                ]);
            }
        }
        Ok(RawFrame {
            width: self.width,
            height: self.height,
            stride,
            timestamp_us: timestamp_us(),
            rgba,
        })
    }
}

fn header_line(reader: &mut impl BufRead) -> Result<String> {
    let mut line = String::new();
    reader.take(4096).read_line(&mut line)?;
    ensure!(
        line.ends_with('\n') && line.is_ascii(),
        "truncated or invalid desktop video header"
    );
    Ok(line)
}
