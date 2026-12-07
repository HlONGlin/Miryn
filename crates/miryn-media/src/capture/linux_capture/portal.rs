//! xdg-desktop-portal ScreenCast client. GIO is loaded only on Wayland.

use anyhow::{ensure, Context, Result};
use std::{
    ffi::{c_char, c_int, c_uint, c_void, CStr, CString},
    os::fd::{FromRawFd, OwnedFd},
    ptr::null_mut,
    sync::OnceLock,
    time::{Duration, Instant},
};

type Ptr = *mut c_void;
type Signal =
    unsafe extern "C" fn(Ptr, *const c_char, *const c_char, *const c_char, *const c_char, Ptr, Ptr);

extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> Ptr;
    fn dlsym(handle: Ptr, symbol: *const c_char) -> Ptr;
    fn dlclose(handle: Ptr) -> c_int;
}

struct Library(Ptr);

// The dynamic loader handle is shared by the immutable GIO bindings.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { dlclose(self.0) };
    }
}

macro_rules! gio_api {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        struct Gio {
            _library: Library,
            $($name: $ty),+
        }

        impl Gio {
            fn shared() -> Result<&'static Self> {
                // GIO keeps background D-Bus workers. Keep the library mapped
                // for their lifetime, including between capture sessions.
                static API: OnceLock<std::result::Result<Gio, String>> = OnceLock::new();
                API.get_or_init(|| Self::load().map_err(|error| error.to_string()))
                    .as_ref().map_err(|message| anyhow::anyhow!("{message}"))
            }

            fn load() -> Result<Self> {
                let library = Library(unsafe { dlopen(c"libgio-2.0.so.0".as_ptr(), 2) });
                ensure!(!library.0.is_null(), "Wayland ScreenCast requires libgio-2.0");
                $(
                    let symbol = concat!(stringify!($name), "\0");
                    let address = unsafe { dlsym(library.0, symbol.as_ptr().cast()) };
                    ensure!(!address.is_null(), "libgio does not export {}", stringify!($name));
                    let $name = unsafe { std::mem::transmute::<Ptr, $ty>(address) };
                )+
                Ok(Self { _library: library, $($name),+ })
            }
        }
    }
}

gio_api! {
    g_bus_get_sync: unsafe extern "C" fn(c_int, Ptr, *mut Ptr) -> Ptr,
    g_object_unref: unsafe extern "C" fn(Ptr),
    g_dbus_connection_get_unique_name: unsafe extern "C" fn(Ptr) -> *const c_char,
    g_dbus_connection_call_with_unix_fd_list_sync: unsafe extern "C" fn(
        Ptr, *const c_char, *const c_char, *const c_char, *const c_char, Ptr,
        Ptr, c_int, c_int, Ptr, *mut Ptr, Ptr, *mut Ptr,
    ) -> Ptr,
    g_dbus_connection_signal_subscribe: unsafe extern "C" fn(
        Ptr, *const c_char, *const c_char, *const c_char, *const c_char, *const c_char,
        c_int, Signal, Ptr, Option<unsafe extern "C" fn(Ptr)>,
    ) -> c_uint,
    g_dbus_connection_signal_unsubscribe: unsafe extern "C" fn(Ptr, c_uint),
    g_main_context_new: unsafe extern "C" fn() -> Ptr,
    g_main_context_unref: unsafe extern "C" fn(Ptr),
    g_main_context_push_thread_default: unsafe extern "C" fn(Ptr),
    g_main_context_pop_thread_default: unsafe extern "C" fn(Ptr),
    g_main_context_iteration: unsafe extern "C" fn(Ptr, c_int) -> c_int,
    g_variant_parse: unsafe extern "C" fn(Ptr, *const c_char, *const c_char, *mut *const c_char, *mut Ptr) -> Ptr,
    g_variant_ref: unsafe extern "C" fn(Ptr) -> Ptr,
    g_variant_unref: unsafe extern "C" fn(Ptr),
    g_variant_n_children: unsafe extern "C" fn(Ptr) -> usize,
    g_variant_get_child_value: unsafe extern "C" fn(Ptr, usize) -> Ptr,
    g_variant_lookup_value: unsafe extern "C" fn(Ptr, *const c_char, Ptr) -> Ptr,
    g_variant_get_string: unsafe extern "C" fn(Ptr, *mut usize) -> *const c_char,
    g_variant_get_uint32: unsafe extern "C" fn(Ptr) -> u32,
    g_variant_get_handle: unsafe extern "C" fn(Ptr) -> c_int,
    g_unix_fd_list_get: unsafe extern "C" fn(Ptr, c_int, *mut Ptr) -> c_int,
}

const PORTAL_BUS: &CStr = c"org.freedesktop.portal.Desktop";
const PORTAL_PATH: &CStr = c"/org/freedesktop/portal/desktop";
const SCREEN_CAST: &CStr = c"org.freedesktop.portal.ScreenCast";
const REQUEST: &CStr = c"org.freedesktop.portal.Request";
const SESSION: &CStr = c"org.freedesktop.portal.Session";

struct Variant<'a>(&'a Gio, Ptr);

impl<'a> Variant<'a> {
    fn child(&self, index: usize) -> Result<Self> {
        ensure!(
            index < unsafe { (self.0.g_variant_n_children)(self.1) },
            "incomplete portal reply"
        );
        Ok(Self(self.0, unsafe {
            (self.0.g_variant_get_child_value)(self.1, index)
        }))
    }

    fn lookup(&self, key: &CStr) -> Result<Self> {
        let value = unsafe { (self.0.g_variant_lookup_value)(self.1, key.as_ptr(), null_mut()) };
        ensure!(
            !value.is_null(),
            "portal reply omitted {}",
            key.to_string_lossy()
        );
        Ok(Self(self.0, value))
    }

    fn string(&self) -> Result<&str> {
        let value = unsafe { (self.0.g_variant_get_string)(self.1, null_mut()) };
        ensure!(!value.is_null(), "invalid portal string");
        Ok(unsafe { CStr::from_ptr(value) }.to_str()?)
    }
}

impl Drop for Variant<'_> {
    fn drop(&mut self) {
        unsafe { (self.0.g_variant_unref)(self.1) };
    }
}

struct Connection {
    gio: &'static Gio,
    bus: Ptr,
}

// GDBusConnection supports concurrent calls from any thread. The portal
// handshake's thread-local event context is scoped to individual requests.
unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

impl Connection {
    fn connect() -> Result<Self> {
        let gio = Gio::shared()?;
        let bus = unsafe { (gio.g_bus_get_sync)(2, null_mut(), null_mut()) };
        ensure!(
            !bus.is_null(),
            "Wayland ScreenCast requires a D-Bus session bus"
        );
        Ok(Self { gio, bus })
    }

    fn call(
        &self,
        path: &CStr,
        interface: &CStr,
        method: &CStr,
        args: &str,
        reply_type: &CStr,
        received_fds: Option<&mut Ptr>,
    ) -> Result<Variant<'_>> {
        let args = CString::new(args)?;
        let value = unsafe {
            (self.gio.g_variant_parse)(
                null_mut(),
                args.as_ptr(),
                std::ptr::null(),
                null_mut(),
                null_mut(),
            )
        };
        ensure!(!value.is_null(), "invalid portal request arguments");
        let args = Variant(self.gio, value);
        let response = unsafe {
            (self.gio.g_dbus_connection_call_with_unix_fd_list_sync)(
                self.bus,
                PORTAL_BUS.as_ptr(),
                path.as_ptr(),
                interface.as_ptr(),
                method.as_ptr(),
                args.1,
                reply_type.as_ptr().cast_mut().cast(),
                0,
                2_000,
                null_mut(),
                received_fds.map_or(null_mut(), |fds| fds),
                null_mut(),
                null_mut(),
            )
        };
        ensure!(
            !response.is_null(),
            "xdg-desktop-portal {} failed",
            method.to_string_lossy()
        );
        Ok(Variant(self.gio, response))
    }

    fn request(&self, method: &CStr, token: &str, args: &str) -> Result<Variant<'_>> {
        let name = unsafe { (self.gio.g_dbus_connection_get_unique_name)(self.bus) };
        ensure!(!name.is_null(), "D-Bus connection has no unique name");
        let sender = unsafe { CStr::from_ptr(name) }
            .to_str()?
            .trim_start_matches(':')
            .replace('.', "_");
        let path = CString::new(format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{token}"
        ))?;
        let context = unsafe { (self.gio.g_main_context_new)() };
        let capture = SignalResponse {
            response: null_mut(),
            reference: self.gio.g_variant_ref,
        };
        let mut pending = PendingRequest {
            connection: self,
            context,
            subscription: 0,
            capture: Box::new(capture),
        };
        // Subscribe before invoking the method so an immediate response is queued.
        unsafe {
            (self.gio.g_main_context_push_thread_default)(context);
            pending.subscription = (self.gio.g_dbus_connection_signal_subscribe)(
                self.bus,
                PORTAL_BUS.as_ptr(),
                REQUEST.as_ptr(),
                c"Response".as_ptr(),
                path.as_ptr(),
                std::ptr::null(),
                0,
                receive_response,
                std::ptr::from_mut(pending.capture.as_mut()).cast(),
                None,
            );
        }
        let handle = self.call(PORTAL_PATH, SCREEN_CAST, method, args, c"(o)", None)?;
        ensure!(
            handle.child(0)?.string()?.as_bytes() == path.as_bytes(),
            "unsupported portal request handle"
        );

        let deadline = Instant::now() + Duration::from_secs(120);
        while pending.capture.response.is_null() {
            if Instant::now() >= deadline {
                let _ = self.call(&path, REQUEST, c"Close", "()", c"()", None);
                anyhow::bail!("timed out waiting for portal {}", method.to_string_lossy());
            }
            if unsafe { (self.gio.g_main_context_iteration)(context, 0) } == 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let result = Variant(
            self.gio,
            std::mem::replace(&mut pending.capture.response, null_mut()),
        );
        let code = unsafe { (self.gio.g_variant_get_uint32)(result.child(0)?.1) };
        ensure!(
            code == 0,
            "portal {} was declined or cancelled ({code})",
            method.to_string_lossy()
        );
        result.child(1)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { (self.gio.g_object_unref)(self.bus) };
    }
}

struct SignalResponse {
    response: Ptr,
    reference: unsafe extern "C" fn(Ptr) -> Ptr,
}

unsafe extern "C" fn receive_response(
    _: Ptr,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    params: Ptr,
    data: Ptr,
) {
    let capture = unsafe { &mut *data.cast::<SignalResponse>() };
    if capture.response.is_null() {
        capture.response = unsafe { (capture.reference)(params) };
    }
}

struct PendingRequest<'a> {
    connection: &'a Connection,
    context: Ptr,
    subscription: c_uint,
    capture: Box<SignalResponse>,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        let gio = self.connection.gio;
        unsafe {
            (gio.g_dbus_connection_signal_unsubscribe)(self.connection.bus, self.subscription);
            (gio.g_main_context_pop_thread_default)(self.context);
            (gio.g_main_context_unref)(self.context);
            if !self.capture.response.is_null() {
                (gio.g_variant_unref)(self.capture.response);
            }
        }
    }
}

pub(super) struct Session {
    connection: Connection,
    path: CString,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self
            .connection
            .call(&self.path, SESSION, c"Close", "()", c"()", None);
    }
}

pub(super) fn open() -> Result<(Session, OwnedFd, u32)> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let token = |suffix| format!("miryn_{id}_{suffix}");
    let connection = Connection::connect()?;
    let create = token("create");
    let session_token = token("session");
    let path = {
        let result = connection.request(
            c"CreateSession",
            &create,
            &format!(
                "({{'handle_token': <'{create}'>, 'session_handle_token': <'{session_token}'>}},)"
            ),
        )?;
        let path = CString::new(result.lookup(c"session_handle")?.string()?)?;
        ensure!(
            path.as_bytes()
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'/')),
            "invalid portal session path"
        );
        path
    };
    let session = Session { connection, path };
    let connection = &session.connection;
    let path = session.path.to_str()?;
    let select = token("select");
    connection.request(c"SelectSources", &select, &format!(
        "(objectpath '{path}', {{'handle_token': <'{select}'>, 'types': <uint32 1>, 'multiple': <false>}})"
    ))?;
    let start = token("start");
    let streams = connection
        .request(
            c"Start",
            &start,
            &format!("(objectpath '{path}', '', {{'handle_token': <'{start}'>}})"),
        )?
        .lookup(c"streams")?;
    let node = unsafe { (connection.gio.g_variant_get_uint32)(streams.child(0)?.child(0)?.1) };
    drop(streams);

    let mut received_fds = null_mut();
    let response = connection.call(
        PORTAL_PATH,
        SCREEN_CAST,
        c"OpenPipeWireRemote",
        &format!("(objectpath '{path}', @a{{sv}} {{}})"),
        c"(h)",
        Some(&mut received_fds),
    );
    let fd = if received_fds.is_null() {
        None
    } else {
        let result = response
            .as_ref()
            .ok()
            .and_then(|reply| reply.child(0).ok())
            .map(|handle| {
                let index = unsafe { (connection.gio.g_variant_get_handle)(handle.1) };
                unsafe { (connection.gio.g_unix_fd_list_get)(received_fds, index, null_mut()) }
            });
        unsafe { (connection.gio.g_object_unref)(received_fds) };
        result
            .filter(|fd| *fd >= 0)
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    drop(response?);
    Ok((
        session,
        fd.context("portal did not provide a PipeWire descriptor")?,
        node,
    ))
}
