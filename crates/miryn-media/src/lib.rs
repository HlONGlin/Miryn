//! Miryn cross-platform screen capture, encoding, input injection, VDD, and WOL.

pub mod capture;
pub mod desktop_state;
pub mod encoder;
pub mod input;
#[cfg(any(target_os = "windows", test))]
pub mod mf_h264;
pub mod pipeline;
pub mod vdd;
pub mod wol;

pub use capture::{create_capturer, detect_platform, RawFrame, ScreenCapturer};
pub use encoder::{decode_frame_packet, EncoderProber, SoftwareFallbackEncoder, VideoEncoder};
pub use pipeline::MediaEngine;
