use anyhow::Result;
use miryn_proto::InputEvent;
use std::sync::Mutex;

/// Distinguishes an input event actually submitted to the OS input queue from
/// one that fell back to `SetCursorPos` (indicating `SendInput` did not move
/// the cursor — e.g. silently intercepted by an OS/security input filter) or
/// was intentionally skipped because the interactive desktop was locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectOutcome {
    Injected,
    InjectedCursorFallback,
    SkippedLocked,
}

pub trait InputInjector: Send + Sync {
    fn inject(&self, event: &InputEvent) -> Result<()>;
}

#[derive(Default)]
pub struct MockInputInjector {
    events: Mutex<Vec<InputEvent>>,
}

impl MockInputInjector {
    pub fn events(&self) -> Vec<InputEvent> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl InputInjector for MockInputInjector {
    fn inject(&self, event: &InputEvent) -> Result<()> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event.clone());
        Ok(())
    }
}

/// Enables Per-Monitor-V2 DPI awareness on Windows so `GetSystemMetrics`,
/// `GetCursorPos`, `SetCursorPos`, and `SendInput` coordinates match DXGI
/// physical display coordinates on HiDPI / scaled monitors.
pub fn enable_dpi_awareness() {
    #[cfg(target_os = "windows")]
    windows_input::enable_dpi_awareness();
}

/// Returns `true` when the current process holds an elevated administrator token
/// on Windows (`TokenElevation != 0`). Always returns `false` on non-Windows.
pub fn is_process_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_input::is_process_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
mod windows_input {
    use super::*;
    use crate::desktop_state::{
        is_desktop_locked, is_input_desktop_accessible, send_sas_local, ThreadDesktopTracker,
    };
    use anyhow::{anyhow, ensure};
    use miryn_proto::MouseButton;
    use std::sync::Arc;
    use windows::Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::{
                GetCursorPos, GetSystemMetrics, SetCursorPos, SetProcessDPIAware, SM_CXSCREEN,
                SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN,
            },
        },
    };

    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: *mut std::ffi::c_void,
            desired_access: u32,
            token_handle: *mut *mut std::ffi::c_void,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: *mut std::ffi::c_void,
            token_information_class: u32,
            token_information: *mut std::ffi::c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: u32 = 20;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

    pub(super) fn is_process_elevated() -> bool {
        let mut token: *mut std::ffi::c_void = std::ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 || token.is_null() {
            return false;
        }
        let mut elevation: u32 = 0;
        let mut returned: u32 = 0;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elevation as *mut u32).cast::<std::ffi::c_void>(),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            )
        };
        unsafe {
            CloseHandle(token);
        }
        ok != 0 && elevation != 0
    }

    pub(super) fn enable_dpi_awareness() {
        let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if ok == 0 {
            let _ = unsafe { SetProcessDPIAware() };
        }
    }

    pub type SasHandler = Arc<dyn Fn() -> Result<()> + Send + Sync>;

    pub struct SendInputInjector {
        serialized: Mutex<ThreadDesktopTracker>,
        allow_secure_desktop: bool,
        sas_handler: Option<SasHandler>,
    }

    impl Default for SendInputInjector {
        fn default() -> Self {
            Self {
                serialized: Mutex::new(ThreadDesktopTracker::default()),
                allow_secure_desktop: false,
                sas_handler: None,
            }
        }
    }

    pub fn is_ctrl_alt_del(event: &InputEvent) -> bool {
        matches!(
            event,
            InputEvent::Key {
                code,
                pressed: true,
                ctrl: true,
                alt: true,
                shift: false,
                meta: false,
            } if code == "Delete" || code == "NumpadDecimal"
        )
    }

    impl SendInputInjector {
        /// Creates an injector for a `LocalSystem` console-session host that
        /// dynamically switches its worker thread between `Default` and
        /// `Winlogon` desktops and translates `Ctrl+Alt+Del` into `SendSAS`.
        pub fn with_secure_desktop(sas_handler: Option<SasHandler>) -> Self {
            Self {
                serialized: Mutex::new(ThreadDesktopTracker::default()),
                allow_secure_desktop: true,
                sas_handler,
            }
        }

        pub fn move_cursor_to(&self, x: i32, y: i32) -> Result<()> {
            self.move_cursor_to_checked(x, y).map(|_| ())
        }

        pub fn move_cursor_to_checked(&self, x: i32, y: i32) -> Result<InjectOutcome> {
            let mut tracker = self
                .serialized
                .lock()
                .map_err(|_| anyhow!("SendInput lock poisoned"))?;
            if !self.prepare_desktop(&mut tracker)? {
                return Ok(InjectOutcome::SkippedLocked);
            }
            move_cursor_locked(x, y, self.allow_secure_desktop, &mut tracker)
        }

        fn prepare_desktop(&self, tracker: &mut ThreadDesktopTracker) -> Result<bool> {
            if !self.allow_secure_desktop {
                return Ok(!is_desktop_locked());
            }
            match tracker.sync_to_input_desktop(false) {
                Ok(_) => Ok(true),
                Err(_) => Ok(false),
            }
        }

        pub fn inject_checked(&self, event: &InputEvent) -> Result<InjectOutcome> {
            let mut tracker = self
                .serialized
                .lock()
                .map_err(|_| anyhow!("SendInput lock poisoned"))?;
            if !self.prepare_desktop(&mut tracker)? {
                return Ok(InjectOutcome::SkippedLocked);
            }
            if self.allow_secure_desktop && is_ctrl_alt_del(event) {
                if let Some(handler) = &self.sas_handler {
                    handler()?;
                } else {
                    send_sas_local()?;
                }
                return Ok(InjectOutcome::Injected);
            }
            let mut inputs = Vec::with_capacity(9);
            match *event {
                InputEvent::MouseMove { x, y, normalized } => {
                    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
                    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
                    let (px, py) = if normalized {
                        let scale = |v: i32, span: i32| {
                            (i64::from(v.clamp(0, 65535)) * i64::from(span.saturating_sub(1).max(1))
                                / 65535) as i32
                        };
                        (scale(x, width), scale(y, height))
                    } else {
                        (x, y)
                    };
                    return move_cursor_locked(px, py, self.allow_secure_desktop, &mut tracker);
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (down, up, data) = match button {
                        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                        MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                        MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                    };
                    inputs.push(mouse(if pressed { down } else { up }, 0, 0, data));
                }
                InputEvent::MouseWheel { dx, dy } => {
                    if dx != 0 {
                        inputs.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx as u32));
                    }
                    if dy != 0 {
                        inputs.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, dy as u32));
                    }
                }
                InputEvent::Key {
                    ref code,
                    pressed,
                    ctrl,
                    alt,
                    shift,
                    meta,
                } => {
                    let vk =
                        virtual_key(code).ok_or_else(|| anyhow!("unsupported DOM key {code:?}"))?;
                    let modifiers = [
                        (ctrl, VK_CONTROL, VK_LCONTROL, VK_RCONTROL),
                        (alt, VK_MENU, VK_LMENU, VK_RMENU),
                        (shift, VK_SHIFT, VK_LSHIFT, VK_RSHIFT),
                        (meta, VK_LWIN, VK_LWIN, VK_RWIN),
                    ];
                    let temporary: Vec<_> = modifiers
                        .into_iter()
                        .filter(|&(enabled, general, left, right)| {
                            enabled
                                && vk != left
                                && vk != right
                                && unsafe { GetAsyncKeyState(i32::from(general.0)) } >= 0
                                && unsafe { GetAsyncKeyState(i32::from(right.0)) } >= 0
                        })
                        .map(|(_, _, left, _)| left)
                        .collect();
                    inputs.extend(temporary.iter().map(|&key| keyboard(key, true, false)));
                    inputs.push(keyboard(vk, pressed, code == "NumpadEnter"));
                    inputs.extend(
                        temporary
                            .iter()
                            .rev()
                            .map(|&key| keyboard(key, false, false)),
                    );
                }
            }
            if !inputs.is_empty() {
                let mut sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
                if sent == 0 && self.allow_secure_desktop && tracker.sync_to_input_desktop(true).is_ok() {
                    sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
                }
                ensure!(
                    sent as usize == inputs.len(),
                    "SendInput inserted {sent}/{} events",
                    inputs.len()
                );
            }
            Ok(InjectOutcome::Injected)
        }
    }

    fn desktop_unavailable(allow_secure_desktop: bool) -> bool {
        if allow_secure_desktop {
            !is_input_desktop_accessible()
        } else {
            is_desktop_locked()
        }
    }

    fn move_cursor_locked(
        x: i32,
        y: i32,
        allow_secure_desktop: bool,
        tracker: &mut ThreadDesktopTracker,
    ) -> Result<InjectOutcome> {
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        if vw > 1 && vh > 1 {
            let nx = normalize(x.saturating_sub(vx), vw);
            let ny = normalize(y.saturating_sub(vy), vh);
            let input = [mouse(
                MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
                nx,
                ny,
                0,
            )];
            let mut sent = unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) };
            if sent == 0 && allow_secure_desktop && tracker.sync_to_input_desktop(true).is_ok() {
                sent = unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) };
            }
            if sent == 1 && cursor_reached(x, y) {
                return Ok(InjectOutcome::Injected);
            }
        }
        if desktop_unavailable(allow_secure_desktop) {
            return Ok(InjectOutcome::SkippedLocked);
        }
        unsafe {
            windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
            SetCursorPos(x, y).map_err(|error| anyhow!("SetCursorPos failed: {error}"))?;
        }
        // A second desktop client can delay cursor updates. Recheck once
        // before treating the move as failed and suppressing the next press.
        if !cursor_reached(x, y) {
            std::thread::sleep(std::time::Duration::from_millis(4));
            if desktop_unavailable(allow_secure_desktop) {
                return Ok(InjectOutcome::SkippedLocked);
            }
            ensure!(cursor_reached(x, y), "Windows did not move the pointer to the requested position");
        }
        Ok(InjectOutcome::InjectedCursorFallback)
    }

    fn cursor_reached(target_x: i32, target_y: i32) -> bool {
        let mut actual = POINT::default();
        if unsafe { GetCursorPos(&mut actual) }.is_err() {
            return false;
        }
        actual.x.abs_diff(target_x) <= 2 && actual.y.abs_diff(target_y) <= 2
    }

    impl InputInjector for SendInputInjector {
        fn inject(&self, event: &InputEvent) -> Result<()> {
            self.inject_checked(event).map(|_| ())
        }
    }

    fn normalize(pixel: i32, size: i32) -> i32 {
        // Aim at the centre of the physical pixel, including negative-origin monitors.
        let span = size.max(1);
        ((i64::from(pixel.clamp(0, span - 1)) * 65536 + 32768) / i64::from(span)) as i32
    }

    fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    }

    fn keyboard(key: VIRTUAL_KEY, pressed: bool, extended: bool) -> INPUT {
        let mut flags = if pressed {
            KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        if extended
            || matches!(
                key,
                VK_RCONTROL
                    | VK_RMENU
                    | VK_LEFT
                    | VK_RIGHT
                    | VK_UP
                    | VK_DOWN
                    | VK_HOME
                    | VK_END
                    | VK_PRIOR
                    | VK_NEXT
                    | VK_INSERT
                    | VK_DELETE
                    | VK_LWIN
                    | VK_RWIN
                    | VK_APPS
                    | VK_DIVIDE
                    | VK_NUMLOCK
                    | VK_SNAPSHOT
            )
        {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let scan = unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) as u16 };
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    wScan: scan,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        }
    }

    pub fn virtual_key(code: &str) -> Option<VIRTUAL_KEY> {
        match code.as_bytes() {
            [b'K', b'e', b'y', letter @ b'A'..=b'Z'] => {
                return Some(VIRTUAL_KEY(u16::from(*letter)))
            }
            [b'D', b'i', b'g', b'i', b't', digit @ b'0'..=b'9'] => {
                return Some(VIRTUAL_KEY(u16::from(*digit)))
            }
            [b'N', b'u', b'm', b'p', b'a', b'd', digit @ b'0'..=b'9'] => {
                return Some(VIRTUAL_KEY(VK_NUMPAD0.0 + u16::from(*digit - b'0')));
            }
            _ => {}
        }
        if let Some(n) = code
            .strip_prefix('F')
            .and_then(|suffix| suffix.parse::<u16>().ok())
            .filter(|n| (1..=24).contains(n))
        {
            return Some(VIRTUAL_KEY(VK_F1.0 + n - 1));
        }
        Some(match code {
            "Backspace" => VK_BACK,
            "Tab" => VK_TAB,
            "Enter" | "NumpadEnter" => VK_RETURN,
            "Escape" => VK_ESCAPE,
            "Space" => VK_SPACE,
            "PageUp" => VK_PRIOR,
            "PageDown" => VK_NEXT,
            "End" => VK_END,
            "Home" => VK_HOME,
            "ArrowLeft" => VK_LEFT,
            "ArrowUp" => VK_UP,
            "ArrowRight" => VK_RIGHT,
            "ArrowDown" => VK_DOWN,
            "Insert" => VK_INSERT,
            "Delete" => VK_DELETE,
            "ShiftLeft" => VK_LSHIFT,
            "ShiftRight" => VK_RSHIFT,
            "ControlLeft" => VK_LCONTROL,
            "ControlRight" => VK_RCONTROL,
            "AltLeft" => VK_LMENU,
            "AltRight" => VK_RMENU,
            "MetaLeft" => VK_LWIN,
            "MetaRight" => VK_RWIN,
            "CapsLock" => VK_CAPITAL,
            "NumLock" => VK_NUMLOCK,
            "ScrollLock" => VK_SCROLL,
            "PrintScreen" => VK_SNAPSHOT,
            "Pause" => VK_PAUSE,
            "ContextMenu" => VK_APPS,
            "Minus" => VK_OEM_MINUS,
            "Equal" => VK_OEM_PLUS,
            "BracketLeft" => VK_OEM_4,
            "BracketRight" => VK_OEM_6,
            "Backslash" => VK_OEM_5,
            "Semicolon" => VK_OEM_1,
            "Quote" => VK_OEM_7,
            "Backquote" => VK_OEM_3,
            "Comma" => VK_OEM_COMMA,
            "Period" => VK_OEM_PERIOD,
            "Slash" => VK_OEM_2,
            "IntlBackslash" => VK_OEM_102,
            "NumpadAdd" => VK_ADD,
            "NumpadSubtract" => VK_SUBTRACT,
            "NumpadMultiply" => VK_MULTIPLY,
            "NumpadDivide" => VK_DIVIDE,
            "NumpadDecimal" => VK_DECIMAL,
            _ => return None,
        })
    }

    /// Session 0 hosts services. A SYSTEM service uses a broker in the
    /// interactive user's session for input because SendInput is session-local.
    pub fn detect_elevated_service_mode() -> bool {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcessId() -> u32;
            fn ProcessIdToSessionId(pid: u32, session_id: *mut u32) -> i32;
        }

        let mut session_id = u32::MAX;
        unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) != 0 && session_id == 0
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_input::{
    detect_elevated_service_mode, is_ctrl_alt_del, virtual_key, SasHandler, SendInputInjector,
};

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn detects_ctrl_alt_del_and_dispatches_sas_handler() {
        let cad = InputEvent::Key {
            code: "Delete".into(),
            pressed: true,
            ctrl: true,
            alt: true,
            shift: false,
            meta: false,
        };
        let cad_up = InputEvent::Key {
            code: "Delete".into(),
            pressed: false,
            ctrl: true,
            alt: true,
            shift: false,
            meta: false,
        };
        let plain_del = InputEvent::Key {
            code: "Delete".into(),
            pressed: true,
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
        };
        assert!(is_ctrl_alt_del(&cad));
        assert!(!is_ctrl_alt_del(&cad_up));
        assert!(!is_ctrl_alt_del(&plain_del));

        if crate::desktop_state::is_input_desktop_accessible() {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let injector = SendInputInjector::with_secure_desktop(Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })));
            let outcome = injector.inject_checked(&cad).unwrap();
            assert_eq!(outcome, InjectOutcome::Injected);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_input {
    use super::*;
    use anyhow::{anyhow, ensure, Context};
    use miryn_proto::{MouseButton, PlatformKind};
    use std::{collections::HashSet, process::Command};

    pub struct LinuxInputInjector {
        backend: Box<dyn InputInjector>,
    }

    impl LinuxInputInjector {
        pub fn x11() -> Result<Self> {
            ensure!(
                std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()),
                "DISPLAY is unset"
            );
            Ok(Self {
                backend: Box::new(XTestInjector::default()),
            })
        }

        /// An authorized Wayland session can provide a libei or uinput adapter.
        pub fn with_libei_or_uinput(backend: Box<dyn InputInjector>) -> Self {
            Self { backend }
        }

        pub fn for_session(wayland_backend: Option<Box<dyn InputInjector>>) -> Result<Self> {
            match crate::detect_platform() {
                PlatformKind::LinuxX11 => Self::x11(),
                PlatformKind::LinuxWayland => wayland_backend
                    .map(Self::with_libei_or_uinput)
                    .context("Wayland input requires an authorized libei or uinput backend"),
                _ => Err(anyhow!("no Linux desktop input session")),
            }
        }
    }

    impl InputInjector for LinuxInputInjector {
        fn inject(&self, event: &InputEvent) -> Result<()> {
            self.backend.inject(event)
        }
    }

    #[derive(Default)]
    struct XTestInjector {
        pressed_keys: Mutex<HashSet<String>>,
    }

    impl InputInjector for XTestInjector {
        fn inject(&self, event: &InputEvent) -> Result<()> {
            let mut pressed_keys = self
                .pressed_keys
                .lock()
                .map_err(|_| anyhow!("XTest lock poisoned"))?;
            let mut command = Command::new("xdotool");
            let mut key_change = None;
            match *event {
                InputEvent::MouseMove {
                    mut x,
                    mut y,
                    normalized,
                } => {
                    if normalized {
                        let output = Command::new("xdotool")
                            .arg("getdisplaygeometry")
                            .output()
                            .context("query X11 geometry with xdotool")?;
                        ensure!(
                            output.status.success(),
                            "xdotool could not query display geometry"
                        );
                        let geometry = std::str::from_utf8(&output.stdout)?;
                        let mut dimensions = geometry.split_whitespace().map(str::parse::<u32>);
                        let width = dimensions.next().context("missing X11 width")??;
                        let height = dimensions.next().context("missing X11 height")??;
                        x = (i64::from(x.clamp(0, 65535)) * i64::from(width.saturating_sub(1))
                            / 65535) as i32;
                        y = (i64::from(y.clamp(0, 65535)) * i64::from(height.saturating_sub(1))
                            / 65535) as i32;
                    }
                    command.args(["mousemove", "--", &x.to_string(), &y.to_string()]);
                }
                InputEvent::MouseButton { button, pressed } => {
                    let button = match button {
                        MouseButton::Left => "1",
                        MouseButton::Middle => "2",
                        MouseButton::Right => "3",
                        MouseButton::Back => "8",
                        MouseButton::Forward => "9",
                    };
                    command.args([if pressed { "mousedown" } else { "mouseup" }, button]);
                }
                InputEvent::MouseWheel { dx, dy } => {
                    for (delta, negative, positive) in [(dx, "6", "7"), (dy, "5", "4")] {
                        if delta != 0 {
                            let steps = delta.unsigned_abs().div_ceil(120).min(32);
                            command.args([
                                "click",
                                "--delay",
                                "0",
                                "--repeat",
                                &steps.to_string(),
                                if delta > 0 { positive } else { negative },
                            ]);
                        }
                    }
                    if dx == 0 && dy == 0 {
                        return Ok(());
                    }
                }
                InputEvent::Key {
                    ref code,
                    pressed,
                    ctrl,
                    alt,
                    shift,
                    meta,
                } => {
                    let key =
                        x11_keysym(code).ok_or_else(|| anyhow!("unsupported DOM key {code:?}"))?;
                    let temporary: Vec<_> = [
                        (ctrl, "Control_L", "Control_R"),
                        (alt, "Alt_L", "Alt_R"),
                        (shift, "Shift_L", "Shift_R"),
                        (meta, "Super_L", "Super_R"),
                    ]
                    .into_iter()
                    .filter(|&(active, left, right)| {
                        active
                            && key != left
                            && key != right
                            && !pressed_keys.contains(left)
                            && !pressed_keys.contains(right)
                    })
                    .map(|(_, left, _)| left)
                    .collect();
                    for modifier in &temporary {
                        command.args(["keydown", modifier]);
                    }
                    command.args([if pressed { "keydown" } else { "keyup" }, &key]);
                    for modifier in temporary.into_iter().rev() {
                        command.args(["keyup", modifier]);
                    }
                    key_change = Some((key, pressed));
                }
            }
            let output = command
                .output()
                .context("inject XTest event with xdotool")?;
            ensure!(
                output.status.success(),
                "XTest input failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if let Some((key, pressed)) = key_change {
                if pressed {
                    pressed_keys.insert(key);
                } else {
                    pressed_keys.remove(&key);
                }
            }
            Ok(())
        }
    }

    pub fn x11_keysym(code: &str) -> Option<String> {
        match code.as_bytes() {
            [b'K', b'e', b'y', letter @ b'A'..=b'Z'] => {
                return Some(char::from(letter.to_ascii_lowercase()).to_string())
            }
            [b'D', b'i', b'g', b'i', b't', digit @ b'0'..=b'9'] => {
                return Some(char::from(*digit).to_string())
            }
            [b'N', b'u', b'm', b'p', b'a', b'd', digit @ b'0'..=b'9'] => {
                return Some(format!("KP_{}", char::from(*digit)))
            }
            _ => {}
        }
        if code
            .strip_prefix('F')
            .and_then(|suffix| suffix.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n))
        {
            return Some(code.to_owned());
        }
        Some(
            match code {
                "Backspace" => "BackSpace",
                "Tab" => "Tab",
                "Enter" => "Return",
                "NumpadEnter" => "KP_Enter",
                "Escape" => "Escape",
                "Space" => "space",
                "PageUp" => "Prior",
                "PageDown" => "Next",
                "End" => "End",
                "Home" => "Home",
                "ArrowLeft" => "Left",
                "ArrowUp" => "Up",
                "ArrowRight" => "Right",
                "ArrowDown" => "Down",
                "Insert" => "Insert",
                "Delete" => "Delete",
                "ShiftLeft" => "Shift_L",
                "ShiftRight" => "Shift_R",
                "ControlLeft" => "Control_L",
                "ControlRight" => "Control_R",
                "AltLeft" => "Alt_L",
                "AltRight" => "Alt_R",
                "MetaLeft" => "Super_L",
                "MetaRight" => "Super_R",
                "CapsLock" => "Caps_Lock",
                "NumLock" => "Num_Lock",
                "ScrollLock" => "Scroll_Lock",
                "PrintScreen" => "Print",
                "Pause" => "Pause",
                "ContextMenu" => "Menu",
                "Minus" => "minus",
                "Equal" => "equal",
                "BracketLeft" => "bracketleft",
                "BracketRight" => "bracketright",
                "Backslash" => "backslash",
                "Semicolon" => "semicolon",
                "Quote" => "apostrophe",
                "Backquote" => "grave",
                "Comma" => "comma",
                "Period" => "period",
                "Slash" => "slash",
                "IntlBackslash" => "less",
                "NumpadAdd" => "KP_Add",
                "NumpadSubtract" => "KP_Subtract",
                "NumpadMultiply" => "KP_Multiply",
                "NumpadDivide" => "KP_Divide",
                "NumpadDecimal" => "KP_Decimal",
                _ => return None,
            }
            .to_owned(),
        )
    }
}

#[cfg(target_os = "linux")]
pub use linux_input::{x11_keysym, LinuxInputInjector};
