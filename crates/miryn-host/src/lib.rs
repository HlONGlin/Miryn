//! Host agent and shared client protocol.

#[cfg(target_os = "android")]
pub mod android;
pub mod audio;
pub mod auth;
pub mod capture;
pub mod clipboard;
pub mod config;
pub mod connection;
pub mod easytier_bridge;
pub mod file;
mod input;
pub mod iroh_bridge;
pub mod lan_discovery;
pub mod protocol;
pub mod service_ipc;
pub mod session;
pub mod ws_relay;
