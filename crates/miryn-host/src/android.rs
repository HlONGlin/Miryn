//! In-process frame and input bridge. The application supplies the Android services.
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use miryn_media::RawFrame;

pub type InputCallback = fn(i32, i32, i32, i32) -> Result<()>;
static INPUT: OnceLock<InputCallback> = OnceLock::new();
struct CaptureFrames {
    generation: i64,
    active: bool,
    latest: Option<Arc<RawFrame>>,
}
static FRAME: Mutex<CaptureFrames> = Mutex::new(CaptureFrames {
    generation: 0,
    active: false,
    latest: None,
});

pub fn install_input(callback: InputCallback) {
    let _ = INPUT.set(callback);
}

pub fn capture_started(generation: i64) {
    let mut state = FRAME.lock().unwrap_or_else(|error| error.into_inner());
    if generation > state.generation {
        *state = CaptureFrames { generation, active: true, latest: None };
    }
}

pub fn publish_frame(generation: i64, frame: RawFrame) {
    let mut state = FRAME.lock().unwrap_or_else(|error| error.into_inner());
    if state.generation == generation && state.active {
        state.latest = Some(Arc::new(frame));
    }
}

pub fn capture_stopped(generation: i64) {
    let mut state = FRAME.lock().unwrap_or_else(|error| error.into_inner());
    if state.generation == generation {
        state.active = false;
        state.latest = None;
    }
}

pub(crate) fn is_capture_active() -> bool {
    FRAME
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
}

pub(crate) fn frame() -> Option<Arc<RawFrame>> {
    FRAME
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .latest
        .clone()
}

pub(crate) fn input(action: i32, x: i32, y: i32, value: i32) -> Result<()> {
    INPUT.get().context("Android input bridge is unavailable")?(action, x, y, value)
}
