use super::{timestamp_us, RawFrame, ScreenCapturer};
use anyhow::Result;

pub struct MockCapturer {
    width: u32,
    height: u32,
    start_us: u64,
    frame_count: u64,
}

impl MockCapturer {
    pub const FPS: u64 = 60;

    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            start_us: timestamp_us(),
            frame_count: 0,
        }
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }
}

impl ScreenCapturer for MockCapturer {
    fn backend_name(&self) -> &'static str {
        "mock"
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture_frame(&mut self) -> Result<RawFrame> {
        let (stride, len) = RawFrame::layout(self.width, self.height)?;
        let mut rgba = vec![0; len];
        let bar = (self.frame_count % u64::from(self.height)) as usize;
        for (y, row) in rgba.chunks_exact_mut(stride).enumerate() {
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let gradient = ((x / 16 + y / 16 + self.frame_count as usize) & 255) as u8;
                let highlight = if y == bar { 255 } else { gradient };
                pixel.copy_from_slice(&[gradient, highlight, 255 - gradient, 255]);
            }
        }
        let timestamp_us = self.start_us + self.frame_count * 1_000_000 / Self::FPS;
        self.frame_count += 1;
        Ok(RawFrame {
            width: self.width,
            height: self.height,
            timestamp_us,
            stride,
            rgba,
        })
    }
}
