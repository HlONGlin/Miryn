use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use miryn_proto::InputEvent;
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub const STREAM_TAG_DESKTOP: u8 = 0x01;
pub const STREAM_TAG_SSH: u8 = 0x02;
pub const STREAM_TAG_FILE: u8 = 0x03;
pub const STREAM_TAG_FILE_LIST: u8 = 0x04;
pub const STREAM_TAG_FILE_DOWNLOAD: u8 = 0x05;
pub const STREAM_TAG_AUDIO: u8 = 0x06;
pub const STREAM_TAG_TUNNEL: u8 = 0x07;
pub const STREAM_TAG_MIC: u8 = 0x08;

/// A legacy host echoes this reserved Ping as a normal Pong. Only peers that
/// explicitly negotiate feedback may exchange the appended variants below.
pub const RELAY_FEEDBACK_V1: u64 = u64::from_be_bytes(*b"MRYNACK1");

/// Optional physical viewport in device pixels packed in Ping.sent_ms.
/// Legacy hosts return a Pong which the viewer excludes from RTT measurements.
pub const VIEWPORT_V1: u64 = u64::from_be_bytes(*b"MRYNVP01");

/// Opt-in negotiation for dynamic remote cursor shape updates (`HostDesktopMsg::Cursor`).
/// Legacy hosts echo this reserved Ping as a normal Pong, which the viewer ignores.
pub const CURSOR_V1: u64 = u64::from_be_bytes(*b"MRYNCRS1");

/// Maximum custom cursor PNG payload accepted on the wire (64 KiB).
pub const MAX_CURSOR_PNG_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorShape {
    /// Standard CSS cursor keyword (e.g. `"default"`, `"text"`, `"pointer"`, `"ew-resize"`, `"none"`).
    pub css: String,
    /// Optional PNG image bytes for custom application cursors; empty for standard system cursors.
    pub png: Vec<u8>,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub width: u16,
    pub height: u16,
}

impl CursorShape {
    pub fn standard(css: impl Into<String>) -> Self {
        Self {
            css: css.into(),
            png: Vec::new(),
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopStatus {
    pub os_locked: bool,
    pub session_locked: bool,
    pub view_only: bool,
    pub privacy: bool,
    pub received: u64,
    pub injected: u64,
    pub blocked: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopOptions {
    pub sharp_444: bool,
    pub vdd: bool,
    pub privacy_curtain: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientDesktopMsg {
    Start {
        sharp_444: bool,
        vdd: bool,
    },
    SetOptions(DesktopOptions),
    Input(InputEvent),
    Ping {
        seq: u64,
        sent_ms: u64,
    },
    Stop,
    Clipboard(String),
    SelectDisplay(u32),
    SetViewOnly(bool),
    SetVirtualResolution {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    ClearVirtualResolution,
    ExtendVirtualDisplay {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    RemoveVirtualDisplay,
    SetCodecPreference {
        prefer_h264: bool,
        target_fps: u32,
    },
    RequestKeyframe,
    /// Cumulative acknowledgement of complete frames, never partial reads.
    FrameAck(u64),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TunnelOpenRequest {
    pub target_host: String,
    pub target_port: u16,
    pub tcp: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TunnelOpenResponse {
    pub accepted: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum FramePixels {
    Jpeg(Vec<u8>),
    Rgba(Vec<u8>),
    Black,
    H264 { data: Vec<u8>, keyframe: bool },
}

#[cfg(test)]
mod video_tests {
    use super::*;

    #[test]
    fn video_extensions_roundtrip_with_appended_discriminants() -> anyhow::Result<()> {
        let check_tag = |bytes: &[u8], tag: u32| assert_eq!(&bytes[..4], &tag.to_le_bytes());
        let preference = ClientDesktopMsg::SetCodecPreference {
            prefer_h264: true,
            target_fps: 120,
        };
        let bytes = bincode::serialize(&preference)?;
        check_tag(&bytes, 12);
        assert!(matches!(
            bincode::deserialize::<ClientDesktopMsg>(&bytes)?,
            ClientDesktopMsg::SetCodecPreference {
                prefer_h264: true,
                target_fps: 120
            }
        ));
        let bytes = bincode::serialize(&ClientDesktopMsg::RequestKeyframe)?;
        check_tag(&bytes, 13);
        check_tag(&bincode::serialize(&ClientDesktopMsg::FrameAck(7))?, 14);
        check_tag(&bincode::serialize(&HostDesktopMsg::Status(DesktopStatus::default()))?, 6);
        let cursor = CursorShape {
            css: "text".into(),
            png: vec![137, 80, 78, 71],
            hotspot_x: 4,
            hotspot_y: 8,
            width: 32,
            height: 32,
        };
        let cursor_bytes = bincode::serialize(&HostDesktopMsg::Cursor(cursor.clone()))?;
        check_tag(&cursor_bytes, 7);
        assert!(matches!(
            bincode::deserialize::<HostDesktopMsg>(&cursor_bytes)?,
            HostDesktopMsg::Cursor(decoded) if decoded == cursor
        ));
        assert!(matches!(
            bincode::deserialize::<ClientDesktopMsg>(&bytes)?,
            ClientDesktopMsg::RequestKeyframe
        ));
        check_tag(&bincode::serialize(&FramePixels::Black)?, 2);
        for keyframe in [true, false] {
            let data = vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }];
            let bytes = bincode::serialize(&FramePixels::H264 {
                data: data.clone(),
                keyframe,
            })?;
            check_tag(&bytes, 3);
            let FramePixels::H264 {
                data: decoded,
                keyframe: decoded_key,
            } = bincode::deserialize(&bytes)?
            else {
                anyhow::bail!("expected H.264");
            };
            assert_eq!((decoded, decoded_key), (data, keyframe));
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DesktopFrame {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: FramePixels,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub options: DesktopOptions,
    pub vdd_active: bool,
    pub vdd_simulated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum HostDesktopMsg {
    Frame(DesktopFrame),
    Pong { seq: u64, echo_ms: u64 },
    Error(String),
    Clipboard(String),
    Displays(Vec<DisplayInfo>),
    VirtualDisplayReady(DisplayInfo),
    Status(DesktopStatus),
    /// Dynamic remote cursor shape update, only emitted when client negotiated `CURSOR_V1`.
    Cursor(CursorShape),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileDownloadRequest {
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileListRequest {
    pub dir: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileListResponse {
    pub dir: String,
    pub entries: Vec<RemoteFileEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AudioPacket {
    pub seq: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub pcm_i16_le: Vec<u8>,
}

/// Adapts Quinn's bidirectional stream to the PTY tunnel's duplex I/O interface.
pub struct QuicIo(pub SendStream, pub RecvStream);

impl AsyncRead for QuicIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.1), cx, buf)
    }
}

impl AsyncWrite for QuicIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.0), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.0), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.0), cx)
    }
}
