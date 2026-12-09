use std::{
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use jni::{
    objects::{GlobalRef, JByteBuffer, JClass, JString, JValue},
    sys::{jboolean, jint, jlong},
    JNIEnv, JavaVM,
};
use miryn_media::RawFrame;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::oneshot;

use crate::state::AppState;

struct Native {
    vm: JavaVM,
    class: GlobalRef,
}

static NATIVE: OnceLock<Native> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();
static EARLY_LINK: Mutex<Option<String>> = Mutex::new(None);
const STAGED_UPLOAD_LIMIT: jlong = 2 * 1024 * 1024 * 1024;
const PICK_TIMEOUT: Duration = Duration::from_secs(300);
static NEXT_PICK: AtomicI64 = AtomicI64::new(1);
type PickResult = Result<Option<StagedDocument>, String>;
static PICK: Mutex<Option<(jlong, oneshot::Sender<PickResult>)>> = Mutex::new(None);
static STAGED_UPLOAD: Mutex<Option<StagedDocument>> = Mutex::new(None);

pub(crate) struct StagedDocument {
    path: String,
}

impl StagedDocument {
    pub(crate) fn path(&self) -> &Path {
        Path::new(&self.path)
    }
}

impl Drop for StagedDocument {
    fn drop(&mut self) {
        if let Some(directory) = self.path().parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

pub(crate) fn setup(app: AppHandle) {
    let _ = APP.set(app);
    configure_easytier_binary();
    if let Some(link) = EARLY_LINK
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
    {
        deliver_link(link);
    }
    miryn_host::android::install_input(|action, x, y, value| {
        let accepted = call(
            "input",
            "(IIII)Z",
            &[action.into(), x.into(), y.into(), value.into()],
        )?;
        ensure!(accepted != 0, "请在被控手机上启用 Miryn 无障碍控制");
        Ok(())
    });
}

fn call(name: &str, sig: &str, args: &[JValue<'_, '_>]) -> Result<i32> {
    let native = NATIVE.get().context("Android 原生服务尚未就绪")?;
    let mut env = native.vm.attach_current_thread()?;
    let class: &JClass<'_> = native.class.as_obj().into();
    let result = env.call_static_method(class, name, sig, args);
    if env.exception_check()? {
        env.exception_clear()?;
    }
    let result = result?;
    match result {
        jni::objects::JValueOwned::Bool(value) => Ok(i32::from(value)),
        jni::objects::JValueOwned::Int(value) => Ok(value),
        _ => Ok(0),
    }
}

pub(crate) fn android_mesh_snapshot() -> Result<String> {
    let native = NATIVE.get().context("Android 原生服务尚未就绪")?;
    let mut env = native.vm.attach_current_thread()?;
    let class: &JClass<'_> = native.class.as_obj().into();
    env.with_local_frame(4, |env| {
        let result = env.call_static_method(class, "meshSnapshot", "()Ljava/lang/String;", &[]);
        if env.exception_check()? {
            env.exception_clear()?;
        }
        let result = JString::from(result?.l()?);
        let value = env.get_string(&result)?;
        Ok(value.into())
    })
}

fn configure_easytier_binary() {
    if std::env::var_os("MIRYN_EASYTIER_BIN")
        .map(std::path::PathBuf::from)
        .is_some_and(|p| p.is_file())
    {
        return;
    }
    let Some(native) = NATIVE.get() else {
        return;
    };
    let Ok(mut env) = native.vm.attach_current_thread() else {
        return;
    };
    let class: &JClass<'_> = native.class.as_obj().into();
    let dir: Option<String> = env
        .with_local_frame::<_, _, jni::errors::Error>(4, |env| {
            let result = env.call_static_method(
                class,
                "nativeLibraryDir",
                "()Ljava/lang/String;",
                &[],
            );
            if env.exception_check()? {
                env.exception_clear()?;
                return Ok(None);
            }
            let obj = result?.l()?;
            if obj.is_null() {
                return Ok(None);
            }
            let jstr = JString::from(obj);
            let value = env.get_string(&jstr)?;
            Ok(Some(value.into()))
        })
        .ok()
        .flatten();
    if let Some(dir) = dir {
        let candidate = std::path::PathBuf::from(dir).join("libeasytier_core.so");
        if candidate.is_file() {
            std::env::set_var("MIRYN_EASYTIER_BIN", &candidate);
            tracing::info!(path = %candidate.display(), "configured bundled Android easytier-core");
        }
    }
}

#[tauri::command]
pub(crate) async fn android_launch_mesh_app(
    state: State<'_, AppState>,
    kind: String,
) -> Result<(), String> {
    let _transition = state.lock_transition.lock().await;
    if state.is_locked().await {
        return Err("应用已锁定".into());
    }
    let package = match kind.as_str() {
        "tailscale" => "com.tailscale.ipn",
        "zerotier" => "com.zerotier.one",
        "netbird" => "io.netbird.client",
        "wireguard" => "com.wireguard.android",
        _ => return Err("未知组网提供方".into()),
    };
    let launch = || -> Result<()> {
        let native = NATIVE.get().context("Android 原生服务尚未就绪")?;
        let mut env = native.vm.attach_current_thread()?;
        let class: &JClass<'_> = native.class.as_obj().into();
        env.with_local_frame(4, |env| {
            let package = env.new_string(package)?;
            let result = env.call_static_method(
                class,
                "launchApp",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&package)],
            );
            if env.exception_check()? {
                env.exception_clear()?;
            }
            ensure!(result?.z()?, "无法打开组网应用，请确认应用已安装");
            Ok(())
        })
    };
    launch().map_err(|error| error.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ControlStatus {
    capture: bool,
    accessibility: bool,
}

#[tauri::command]
pub(crate) fn android_control_status() -> Result<ControlStatus, String> {
    let bits = call("status", "()I", &[]).map_err(|error| error.to_string())?;
    Ok(ControlStatus {
        capture: bits & 1 != 0,
        accessibility: bits & 2 != 0,
    })
}

#[tauri::command]
pub(crate) async fn android_capture_permission(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<(), String> {
    if state.is_locked().await {
        return Err("应用已锁定".into());
    }
    if enabled && state.host_port().await.is_none() {
        return Err("请先开启允许被控".into());
    }
    set_capture(enabled).map_err(|error| error.to_string())
}

pub(crate) fn set_capture(enabled: bool) -> Result<()> {
    ensure!(
        call("capture", "(Z)Z", &[JValue::Bool(u8::from(enabled))])? != 0,
        "请先打开 Miryn 主界面"
    );
    Ok(())
}

#[tauri::command]
pub(crate) fn android_accessibility_settings() -> Result<(), String> {
    call("accessibilitySettings", "()V", &[])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) fn android_orientation(mode: i32) -> Result<(), String> {
    call("orientation", "(I)V", &[mode.into()])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) fn android_system_bars(dark: bool) -> Result<(), String> {
    call("systemBars", "(Z)V", &[JValue::Bool(u8::from(dark))])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) fn android_fullscreen(enabled: bool) -> Result<(), String> {
    call("fullscreen", "(Z)V", &[JValue::Bool(u8::from(enabled))])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn clipboard_on_main<T: Send + 'static>(
    action: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, receive) = oneshot::channel();
    APP.get()
        .context("Android 原生服务尚未就绪")?
        .run_on_main_thread(move || {
            if !send.is_closed() {
                let _ = send.send(action());
            }
        })?;
    tokio::time::timeout(Duration::from_secs(2), receive).await??
}

pub(crate) async fn read_clipboard() -> Result<Option<String>> {
    clipboard_on_main(|| {
        let native = NATIVE.get().context("Android 原生服务尚未就绪")?;
        let mut env = native.vm.attach_current_thread()?;
        let class: &JClass<'_> = native.class.as_obj().into();
        env.with_local_frame(4, |env| {
            let result =
                env.call_static_method(class, "readClipboard", "()Ljava/lang/String;", &[]);
            if env.exception_check()? {
                env.exception_clear()?;
            }
            let value = JString::from(result?.l()?);
            if value.is_null() {
                return Ok(None);
            }
            let text: String = env.get_string(&value)?.into();
            Ok((text.len() <= 1024 * 1024).then_some(text))
        })
    })
    .await
}

pub(crate) async fn write_clipboard(text: String) -> Result<()> {
    ensure!(text.len() <= 1024 * 1024, "剪贴板文字过长");
    clipboard_on_main(move || {
        let native = NATIVE.get().context("Android 原生服务尚未就绪")?;
        let mut env = native.vm.attach_current_thread()?;
        let class: &JClass<'_> = native.class.as_obj().into();
        env.with_local_frame(4, |env| {
            let value = env.new_string(text)?;
            let result = env.call_static_method(
                class,
                "writeClipboard",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&value)],
            );
            if env.exception_check()? {
                env.exception_clear()?;
            }
            ensure!(result?.z()?, "请先打开 Miryn 主界面");
            Ok(())
        })
    })
    .await
}

pub(crate) async fn pick_file(limit: jlong) -> Result<Option<StagedDocument>> {
    let request = NEXT_PICK.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    {
        let mut pick = PICK.lock().unwrap_or_else(|error| error.into_inner());
        ensure!(
            pick.as_ref().is_none_or(|(_, sender)| sender.is_closed()),
            "文件选择窗口已打开"
        );
        *pick = Some((request, tx));
    }
    let result = if matches!(
        call("pickFile", "(JJ)Z", &[request.into(), limit.into()]),
        Ok(1)
    ) {
        tokio::time::timeout(PICK_TIMEOUT, rx)
            .await
            .context("Android 文件选择或暂存超时")
    } else {
        Err(anyhow::anyhow!("无法打开 Android 文件选择器"))
    };
    let mut pick = PICK.lock().unwrap_or_else(|error| error.into_inner());
    if pick.as_ref().is_some_and(|(id, _)| *id == request) {
        pick.take();
    }
    result??.map_err(anyhow::Error::msg)
}

pub(crate) async fn pick_upload() -> Result<Option<String>> {
    let Some(document) = pick_file(STAGED_UPLOAD_LIMIT).await? else {
        return Ok(None);
    };
    let path = document.path.clone();
    *STAGED_UPLOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(document);
    let expiring = path.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(PICK_TIMEOUT).await;
        discard_upload(&expiring);
    });
    Ok(Some(path))
}

pub(crate) fn take_upload(path: &str) -> Option<StagedDocument> {
    let mut upload = STAGED_UPLOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if upload
        .as_ref()
        .is_some_and(|document| document.path == path)
    {
        return upload.take();
    }
    None
}

pub(crate) fn discard_upload(path: &str) {
    drop(take_upload(path));
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeInit(env: JNIEnv, class: JClass) {
    if let (Ok(vm), Ok(class)) = (env.get_java_vm(), env.new_global_ref(class)) {
        let _ = NATIVE.set(Native { vm, class });
        configure_easytier_binary();
    }
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeFrame(
    env: JNIEnv,
    _class: JClass,
    generation: jlong,
    pixels: JByteBuffer,
    width: jint,
    height: jint,
    stride: jint,
    timestamp_us: jlong,
) {
    let (Ok(width), Ok(height), Ok(stride)) = (
        u32::try_from(width),
        u32::try_from(height),
        usize::try_from(stride),
    ) else {
        return;
    };
    if width == 0 || height == 0 || width > 8192 || height > 8192 || stride < width as usize * 4 {
        return;
    }
    let Some(len) = stride
        .checked_mul(height as usize - 1)
        .and_then(|prefix| prefix.checked_add(width as usize * 4))
        .filter(|len| *len <= 64 * 1024 * 1024)
    else {
        return;
    };
    let (Ok(address), Ok(capacity)) = (
        env.get_direct_buffer_address(&pixels),
        env.get_direct_buffer_capacity(&pixels),
    ) else {
        return;
    };
    if capacity < len {
        return;
    }
    // ImageReader retains this plane for the full synchronous JNI call.
    let rgba = unsafe { std::slice::from_raw_parts(address.cast_const(), len) }.to_vec();
    miryn_host::android::publish_frame(
        generation,
        RawFrame {
            width,
            height,
            stride,
            timestamp_us: timestamp_us as u64,
            rgba,
        },
    );
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeCaptureStarted(
    _env: JNIEnv,
    _class: JClass,
    generation: jlong,
) {
    miryn_host::android::capture_started(generation);
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeCaptureStopped(
    _env: JNIEnv,
    _class: JClass,
    generation: jlong,
) {
    miryn_host::android::capture_stopped(generation);
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeStatusChanged(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Some(app) = APP.get() {
        let _ = app.emit("android-control-changed", ());
    }
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativePicked(
    mut env: JNIEnv,
    _class: JClass,
    request: jlong,
    path: JString,
    error: JString,
) -> jboolean {
    let value = if !error.is_null() {
        Err(env
            .get_string(&error)
            .map(Into::into)
            .unwrap_or_else(|_| "无法暂存选中的文件".into()))
    } else if path.is_null() {
        Ok(None)
    } else {
        let Ok(path) = env.get_string(&path) else {
            return 0;
        };
        Ok(Some(StagedDocument { path: path.into() }))
    };
    let mut pick = PICK.lock().unwrap_or_else(|error| error.into_inner());
    if pick.as_ref().is_none_or(|(id, _)| *id != request) {
        return 0;
    }
    u8::from(
        pick.take()
            .is_some_and(|(_, sender)| sender.send(value).is_ok()),
    )
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativePickActive(
    _env: JNIEnv,
    _class: JClass,
    request: jlong,
) -> jboolean {
    let pick = PICK.lock().unwrap_or_else(|error| error.into_inner());
    u8::from(
        pick.as_ref()
            .is_some_and(|(id, sender)| *id == request && !sender.is_closed()),
    )
}

#[no_mangle]
pub extern "system" fn Java_io_miryn_desktop_MirynNative_nativeLink(
    mut env: JNIEnv,
    _class: JClass,
    link: JString,
) {
    if let Ok(link) = env.get_string(&link) {
        let mut early = EARLY_LINK.lock().unwrap_or_else(|error| error.into_inner());
        if APP.get().is_none() {
            *early = Some(link.into());
        } else {
            deliver_link(link.into());
        }
    }
}

fn deliver_link(link: String) {
    if let Some(app) = APP.get() {
        if let Ok(mut pending) = app.state::<crate::PendingLink>().0.lock() {
            *pending = Some(link);
        }
        let _ = app.emit("instant-link", ());
    }
}
