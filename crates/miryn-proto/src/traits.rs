use crate::device::{MeshKind, MeshPeer};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

/// Object-safe bidirectional async byte transport returned by user-space MeshProviders.
pub trait AsyncTransport: AsyncRead + AsyncWrite + Unpin + Send + Sync {}

impl<T> AsyncTransport for T where T: AsyncRead + AsyncWrite + Unpin + Send + Sync {}

/// Frozen MeshProvider contract (Miryn Architecture Spec Section 4.1).
#[async_trait::async_trait]
pub trait MeshProvider: Send + Sync {
    fn kind(&self) -> MeshKind;
    async fn is_available(&self) -> bool;
    async fn discover_peers(&self) -> anyhow::Result<Vec<MeshPeer>>;
    /// Returns whether the underlying mesh already provides a strong encrypted tunnel,
    /// allowing the transport layer to skip redundant application-layer double encryption.
    fn is_encrypted_tunnel(&self) -> bool {
        true
    }
    /// Establishes a pure user-space virtual stream to a peer without requiring a system TUN driver.
    async fn dial_peer(&self, peer_id: &str, port: u16) -> anyhow::Result<Box<dyn AsyncTransport>>;
}

/// Full end-to-end latency breakdown surfaced in the Desktop HUD.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct LatencyBreakdown {
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub network_ms: f32,
    pub decode_ms: f32,
    pub total_ms: f32,
}

impl LatencyBreakdown {
    pub fn new(capture_ms: f32, encode_ms: f32, network_ms: f32, decode_ms: f32) -> Self {
        Self {
            capture_ms,
            encode_ms,
            network_ms,
            decode_ms,
            total_ms: capture_ms + encode_ms + network_ms + decode_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoEncoderKind {
    Nvenc,
    IntelQsv,
    AmdAmf,
    VaApi,
    OpenH264Software,
    MockRaw,
}
