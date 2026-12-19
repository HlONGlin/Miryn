use anyhow::Result;
use miryn_media::input::InjectOutcome;
use miryn_proto::InputEvent;

use crate::{capture::DisplayRegion, config::CaptureConfig};

// Keep Windows input on one thread per session, separate from QUIC workers.
// Only one request is outstanding. Never replay a button, wheel or key event.
#[cfg(windows)]
type InputJob = (InputEvent, tokio::sync::oneshot::Sender<Result<InjectOutcome>>);

#[cfg(windows)]
#[derive(Default)]
struct WindowsInput {
    tx: Option<std::sync::mpsc::Sender<InputJob>>,
    last_restart: Option<std::time::Instant>,
    allow_secure_desktop: bool,
    sas_handler: Option<miryn_media::input::SasHandler>,
}

#[cfg(windows)]
impl WindowsInput {
    fn new(allow_secure_desktop: bool, sas_handler: Option<miryn_media::input::SasHandler>) -> Self {
        Self {
            tx: None,
            last_restart: None,
            allow_secure_desktop,
            sas_handler,
        }
    }

    async fn submit(&mut self, event: InputEvent) -> Result<InjectOutcome> {
        if self.tx.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<InputJob>();
            let allow_secure = self.allow_secure_desktop;
            let sas_handler = self.sas_handler.clone();
            std::thread::Builder::new().name("miryn-input".into()).spawn(move || {
                let injector = if allow_secure {
                    miryn_media::input::SendInputInjector::with_secure_desktop(sas_handler)
                } else {
                    miryn_media::input::SendInputInjector::default()
                };
                for (event, reply) in rx {
                    if !reply.is_closed() {
                        let _ = reply.send(injector.inject_checked(&event));
                    }
                }
            })?;
            self.tx = Some(tx);
        }
        let (reply, result) = tokio::sync::oneshot::channel();
        if self.tx.as_ref().unwrap().send((event, reply)).is_err() {
            self.tx = None;
            anyhow::bail!("Windows input worker stopped");
        }
        result.await?
    }

    async fn inject(&mut self, event: InputEvent) -> Result<InjectOutcome> {
        let outcome = self.submit(event.clone()).await;
        if outcome.is_err() && matches!(event, InputEvent::MouseMove { .. })
            && self.last_restart.is_none_or(|at| at.elapsed().as_secs() >= 3)
        {
            self.last_restart = Some(std::time::Instant::now());
            self.tx = None;
            return self.submit(event).await;
        }
        outcome
    }
}

pub(crate) struct DesktopInput {
    config: CaptureConfig,
    display: DisplayRegion,
    #[cfg(target_os = "linux")]
    position: Option<(i32, i32)>,
    #[cfg(target_os = "linux")]
    child: Option<tokio::process::Child>,
    #[cfg(target_os = "linux")]
    modifiers: std::collections::HashSet<&'static str>,
    #[cfg(target_os = "android")]
    pointer: (i32, i32),
    #[cfg(target_os = "windows")]
    windows: WindowsInput,
}

impl DesktopInput {
    pub(crate) fn new(
        config: CaptureConfig,
        display: DisplayRegion,
        #[cfg(target_os = "windows")] sas_handler: Option<miryn_media::input::SasHandler>,
    ) -> Self {
        #[cfg(target_os = "windows")]
        let allow_secure = config.allow_secure_desktop;
        Self {
            config,
            display,
            #[cfg(target_os = "linux")]
            position: None,
            #[cfg(target_os = "linux")]
            child: None,
            #[cfg(target_os = "linux")]
            modifiers: Default::default(),
            #[cfg(target_os = "android")]
            pointer: (32768, 32768),
            #[cfg(target_os = "windows")]
            windows: WindowsInput::new(allow_secure, sas_handler),
        }
    }

    pub(crate) fn select_display(&mut self, display: DisplayRegion) {
        self.display = display;
        #[cfg(target_os = "linux")]
        {
            self.position = None;
        }
    }

    pub(crate) async fn inject(&mut self, event: &InputEvent) -> Result<InjectOutcome> {
        if self.config.mock {
            return Ok(InjectOutcome::Injected);
        }
        #[cfg(target_os = "windows")]
        {
            if !self.config.allow_secure_desktop && miryn_media::desktop_state::is_desktop_locked() {
                return Ok(InjectOutcome::SkippedLocked);
            }
            if self.display.output.is_some() {
                if let InputEvent::MouseMove { x, y, normalized } = *event {
                    let (x, y) = self.display.pointer_position(x, y, normalized);
                    return self.windows.inject(InputEvent::MouseMove { x, y, normalized: false }).await;
                }
            }
            self.windows.inject(event.clone()).await
        }
        #[cfg(target_os = "android")]
        {
            use miryn_proto::MouseButton;
            let (x, y) = self.pointer;
            let res = match event {
                InputEvent::MouseMove { x, y, normalized } => {
                    self.pointer = if *normalized {
                        ((*x).clamp(0, 65535), (*y).clamp(0, 65535))
                    } else {
                        let scale = |value: i32, length: u32| {
                            (i64::from(value.max(0)) * 65535
                                / i64::from(length.saturating_sub(1).max(1)))
                            .min(65535) as i32
                        };
                        (
                            scale(*x, self.display.info.width),
                            scale(*y, self.display.info.height),
                        )
                    };
                    crate::android::input(0, self.pointer.0, self.pointer.1, 0)
                }
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed,
                } => crate::android::input(if *pressed { 1 } else { 2 }, x, y, 0),
                InputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: true,
                } => crate::android::input(3, x, y, 0),
                InputEvent::MouseWheel { dy, .. } if *dy != 0 => {
                    crate::android::input(4, x, y, *dy)
                }
                InputEvent::Key {
                    code,
                    pressed: true,
                    ..
                } => {
                    let action = match code.as_str() {
                        "Escape" | "BrowserBack" | "GoBack" => 5,
                        "Home" | "MetaLeft" | "MetaRight" => 6,
                        "End" | "ContextMenu" => 7,
                        "Enter" => 8,
                        _ => return Ok(InjectOutcome::Injected),
                    };
                    crate::android::input(action, x, y, 0)
                }
                _ => Ok(()),
            };
            res.map(|()| InjectOutcome::Injected)
        }
        #[cfg(target_os = "linux")]
        {
            match tokio::time::timeout(std::time::Duration::from_secs(2), self.x11(event)).await {
                Ok(result) => result.map(|()| InjectOutcome::Injected),
                Err(error) => {
                    self.child = None;
                    Err(error.into())
                }
            }
        }
    }

    pub(crate) async fn close(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), child.wait()).await;
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn cancel_gesture(&self) {
        let _ = crate::android::input(9, 0, 0, 0);
    }

    #[cfg(target_os = "linux")]
    async fn x11(&mut self, event: &InputEvent) -> Result<()> {
        use miryn_proto::MouseButton;
        use std::fmt::Write;

        let mut commands = String::new();
        let mut position = None;
        let mut modifier = None;
        match event {
            InputEvent::MouseMove { x, y, normalized } => {
                let (x, y) = self.display.pointer_position(*x, *y, *normalized);
                if self.position == Some((x, y))
                    && self
                        .child
                        .as_mut()
                        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
                {
                    return Ok(());
                }
                position = Some((x, y));
                writeln!(commands, "mousemove -- {x} {y}")?;
            }
            InputEvent::MouseButton { button, pressed } => {
                let button = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 9,
                };
                let action = if *pressed { "mousedown" } else { "mouseup" };
                writeln!(commands, "{action} {button}")?;
            }
            InputEvent::MouseWheel { dx, dy } => {
                for (delta, negative, positive) in [(*dx, 6, 7), (*dy, 5, 4)] {
                    if delta != 0 {
                        let repeat = delta.unsigned_abs().div_ceil(120).min(12);
                        let button = if delta > 0 { positive } else { negative };
                        writeln!(commands, "click --delay 0 --repeat {repeat} {button}")?;
                    }
                }
            }
            InputEvent::Key {
                code,
                pressed,
                ctrl,
                alt,
                shift,
                meta,
            } => {
                let Some(key) = miryn_media::input::x11_keysym(code) else {
                    return Ok(());
                };
                // Only allow an X keysym here, since xdotool interprets each line as a command.
                if !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    return Ok(());
                }
                let modifier_pairs = [
                    (*ctrl, "Control_L", "Control_R"),
                    (*alt, "Alt_L", "Alt_R"),
                    (*shift, "Shift_L", "Shift_R"),
                    (*meta, "Super_L", "Super_R"),
                ];
                let mut temporary = Vec::new();
                for (enabled, left, right) in modifier_pairs {
                    if key == left || key == right {
                        modifier = Some((if key == left { left } else { right }, *pressed));
                    } else if enabled
                        && !self.modifiers.contains(left)
                        && !self.modifiers.contains(right)
                    {
                        writeln!(commands, "keydown {left}")?;
                        temporary.push(left);
                    }
                }
                let action = if *pressed { "keydown" } else { "keyup" };
                writeln!(commands, "{action} {key}")?;
                for key in temporary.into_iter().rev() {
                    writeln!(commands, "keyup {key}")?;
                }
            }
        }
        if commands.is_empty() {
            return Ok(());
        }
        self.send_x11(commands.as_bytes()).await?;
        if let Some((modifier, pressed)) = modifier {
            if pressed {
                self.modifiers.insert(modifier);
            } else {
                self.modifiers.remove(modifier);
            }
        }
        if position.is_some() {
            self.position = position;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn send_x11(&mut self, commands: &[u8]) -> Result<()> {
        use anyhow::Context;
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        for _ in 0..2 {
            if let Some(child) = self.child.as_mut() {
                if child.try_wait()?.is_some() {
                    self.child = None;
                }
            }
            if self.child.is_none() {
                self.child = Some(
                    crate::capture::x11::command("xdotool", &self.config)
                        .arg("-")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()?,
                );
            }
            let stdin = self
                .child
                .as_mut()
                .and_then(|child| child.stdin.as_mut())
                .context("xdotool stdin unavailable")?;
            if stdin.write_all(commands).await.is_ok() {
                return Ok(());
            }
            self.child = None;
        }
        anyhow::bail!("xdotool closed its input")
    }
}
