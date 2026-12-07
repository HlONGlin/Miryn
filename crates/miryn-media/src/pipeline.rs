use crate::{
    capture::{RawFrame, ScreenCapturer},
    encoder::{decode_frame_packet, VideoEncoder},
    vdd::VddController,
};
use anyhow::Result;
use miryn_proto::{LatencyBreakdown, QualityMode, VideoFramePacket};
use std::time::{Duration, Instant};

pub struct MediaEngine {
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    vdd: VddController,
    force_keyframe: bool,
    last_privacy_curtain: bool,
    last_timestamp_us: Option<u64>,
}

impl MediaEngine {
    pub fn new(capturer: Box<dyn ScreenCapturer>, encoder: Box<dyn VideoEncoder>) -> Self {
        Self::with_vdd(capturer, encoder, VddController::new())
    }

    pub fn with_vdd(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        vdd: VddController,
    ) -> Self {
        Self {
            capturer,
            encoder,
            vdd,
            force_keyframe: true,
            last_privacy_curtain: false,
            last_timestamp_us: None,
        }
    }

    pub fn vdd(&mut self) -> &mut VddController {
        &mut self.vdd
    }

    pub fn set_quality_mode(&mut self, mode: QualityMode) {
        self.encoder.set_quality_mode(mode);
        self.force_keyframe = true;
    }

    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.encoder.set_bitrate_kbps(kbps);
    }

    pub fn capture_and_encode(
        &mut self,
        force_keyframe: bool,
    ) -> Result<(VideoFramePacket, LatencyBreakdown)> {
        let started = Instant::now();
        let privacy_curtain = self.vdd.privacy_curtain();
        let mut frame = if privacy_curtain {
            let (width, height) = self.capturer.dimensions();
            self.vdd.black_frame(width, height)?
        } else {
            self.capturer.capture_frame()?
        };
        if let Some(last) = self.last_timestamp_us {
            frame.timestamp_us = frame.timestamp_us.max(last.saturating_add(1));
        }
        let capture_ms = milliseconds(started.elapsed());
        let started = Instant::now();
        let packet = self.encoder.encode(
            &frame,
            force_keyframe || self.force_keyframe || privacy_curtain != self.last_privacy_curtain,
        )?;
        self.force_keyframe = false;
        self.last_privacy_curtain = privacy_curtain;
        self.last_timestamp_us = Some(frame.timestamp_us);
        Ok((
            packet,
            LatencyBreakdown::new(capture_ms, milliseconds(started.elapsed()), 0.0, 0.0),
        ))
    }

    pub fn decode(
        packet: &VideoFramePacket,
        sender: LatencyBreakdown,
        network: Duration,
    ) -> Result<(RawFrame, LatencyBreakdown)> {
        let started = Instant::now();
        let frame = decode_frame_packet(packet)?;
        Ok((
            frame,
            LatencyBreakdown::new(
                sender.capture_ms,
                sender.encode_ms,
                milliseconds(network),
                milliseconds(started.elapsed()),
            ),
        ))
    }
}

fn milliseconds(duration: Duration) -> f32 {
    duration.as_secs_f32() * 1000.0
}
