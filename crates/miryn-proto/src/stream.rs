use crate::device::LinkQuality;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum framed protocol message size (16 MiB) to guard against OOM on corrupted streams.
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Codec(#[from] bincode::Error),
    #[error("frame too large: {0} bytes")]
    FrameTooLarge(usize),
}

/// Logical QUIC multi-stream channel identifiers (Spec Section 4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StreamChannel {
    /// BiStream 0: signaling, auth, resolution, VDD, clipboard, heartbeat.
    Control = 0,
    /// Datagram / UniStream 1: real-time video frames & reliable keyframes.
    Video = 1,
    /// UniStream 2: low-latency Opus audio frames.
    Audio = 2,
    /// BiStream 3: highest-priority keyboard & mouse input events.
    Input = 3,
    /// BiStream 4+: resumable file transfer.
    FileTransfer = 4,
    /// BiStream 4+: built-in SSH / PTY tunnel stream.
    SshTunnel = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityMode {
    /// 4:4:4 crisp text mode (ideal for IDEs / terminals).
    SharpText444,
    /// 4:2:0 smooth high-refresh mode (up to 120Hz).
    SmoothMotion420,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VddAction {
    CreateVirtualDisplay {
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    RemoveVirtualDisplay,
    QueryStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VddStatus {
    pub active: bool,
    pub driver_installed: bool,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMessage {
    AuthHello {
        protocol_version: u16,
        device_id: String,
        token: String,
        skip_app_encryption: bool,
    },
    AuthAck {
        accepted: bool,
        reason: Option<String>,
        negotiated_mtu: u16,
    },
    QualityModeChange(QualityMode),
    ResolutionNegotiate {
        width: u32,
        height: u32,
        fps: u32,
    },
    VddCommand(VddAction),
    VddState(VddStatus),
    PrivacyCurtain(bool),
    ClipboardSync(String),
    LinkHeartbeat {
        seq: u64,
        sent_ms: u64,
        link_quality: LinkQuality,
    },
    LinkHeartbeatAck {
        seq: u64,
        echo_ms: u64,
    },
    AbrHint {
        target_bitrate_kbps: u32,
        target_fps: u32,
        reason: String,
    },
    WolRequest {
        mac_address: String,
    },
    Disconnect {
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    RawRgbaMock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFramePacket {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub quality_mode: QualityMode,
    pub is_keyframe: bool,
    pub payload: Vec<u8>,
    /// Optional 16-byte lightweight HMAC tag used when skipping double encryption.
    pub lightweight_tag: Option<[u8; 16]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioFramePacket {
    pub seq: u64,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub opus_payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEvent {
    MouseMove {
        x: i32,
        y: i32,
        normalized: bool,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseWheel {
        dx: i32,
        dy: i32,
    },
    Key {
        /// Platform-independent key code (USB HID / DOM KeyboardEvent.code string).
        code: String,
        pressed: bool,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SshTunnelMessage {
    Open {
        cols: u16,
        rows: u16,
        term: String,
    },
    Data(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
    },
    Close {
        exit_code: Option<i32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FileTransferMessage {
    Offer {
        transfer_id: String,
        file_name: String,
        total_bytes: u64,
        sha256: String,
    },
    ResumeFrom {
        transfer_id: String,
        offset: u64,
    },
    Chunk {
        transfer_id: String,
        offset: u64,
        data: Vec<u8>,
    },
    Complete {
        transfer_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayRole {
    Host,
    Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayConnectRequest {
    pub session_id: String,
    pub token: String,
    pub device_id: String,
    pub role: RelayRole,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayConnectResponse {
    pub accepted: bool,
    pub peer_connected: bool,
    pub reason: Option<String>,
}

/// Write a length-prefixed bincode message onto any async stream.
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), WireError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let encoded = bincode::serialize(msg)?;
    if encoded.len() > MAX_FRAME_SIZE {
        return Err(WireError::FrameTooLarge(encoded.len()));
    }
    let len = encoded.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a length-prefixed bincode message from any async stream.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, WireError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(WireError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let decoded = bincode::deserialize(&payload)?;
    Ok(decoded)
}
