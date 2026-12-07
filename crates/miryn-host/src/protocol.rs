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
