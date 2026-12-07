//! Miryn built-in SSH / PTY tunnel over QUIC streams.

#[cfg(not(target_os = "android"))]
pub mod pty;
#[cfg(target_os = "android")]
#[path = "pty_android.rs"]
pub mod pty;
pub mod tunnel;

pub use pty::PtySession;
pub use tunnel::{serve_ssh_stream, SshClientTunnel};
