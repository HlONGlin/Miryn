pub mod auth;
pub mod device;
pub mod stream;
pub mod traits;

pub use auth::*;
pub use device::*;
pub use stream::*;
pub use traits::*;

/// Protocol wire version for framing negotiation (never rendered in UI).
pub const PROTOCOL_VERSION: u16 = 1;

/// Default maximum UDP payload for virtual mesh tunnels to avoid IP fragmentation (1180..=1200).
pub const MESH_SAFE_QUIC_MTU: u16 = 1192;

/// Default standard QUIC initial UDP payload on direct LAN/WAN links.
pub const DIRECT_QUIC_MTU: u16 = 1350;
