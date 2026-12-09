package io.miryn.desktop

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.provider.Settings
import android.view.WindowManager
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import java.io.File
import java.lang.ref.WeakReference
import java.nio.ByteBuffer
import java.util.UUID
import kotlin.concurrent.thread

class MainActivity : TauriActivity() {
    private var multicast: WifiManager.MulticastLock? = null
    private var consentPending = false
    private var allowCapture = false
    private var notificationsAsked = false
    private var immersive = false
    private var darkSystemBars = false
    private var targetOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    private var pickRequest = 0L
    private var pickLimit = 0L
    private val notificationPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        if (allowCapture) launchCaptureConsent() else consentPending = false
    }

    private val projectionConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        consentPending = false
        val data = result.data
        if (allowCapture && result.resultCode == Activity.RESULT_OK && data != null) {
            val service = Intent(this, MirynScreenCaptureService::class.java)
                .putExtra("consentCode", result.resultCode).putExtra("consent", data)
            if (Build.VERSION.SDK_INT >= 26) startForegroundService(service) else startService(service)
        } else {
            MirynNative.nativeStatusChanged()
        }
    }

    private val documents = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val request = pickRequest
        val limit = pickLimit
        pickRequest = 0L
        if (request == 0L) return@registerForActivityResult
        if (uri == null) {
            MirynNative.nativePicked(request, null, null)
        } else {
            thread(name = "miryn-document-copy") { stageDocument(uri, request, limit) }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        immersive = savedInstanceState?.getBoolean("immersive") ?: false
        darkSystemBars = savedInstanceState?.getBoolean("darkSystemBars") ?: false
        targetOrientation = savedInstanceState?.getInt("targetOrientation")
            ?: ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        pickRequest = savedInstanceState?.getLong("pickRequest") ?: 0L
        pickLimit = savedInstanceState?.getLong("pickLimit") ?: 0L
        applyWindowState()
        MirynNative.bind(this)
        forwardLink(intent)
        val wifi = applicationContext.getSystemService(WifiManager::class.java)
        multicast = runCatching {
            wifi.createMulticastLock("Miryn LAN discovery").apply {
                setReferenceCounted(false)
                acquire()
            }
        }.getOrNull()
        // A cancelled transfer may leave a staged document until the next launch.
        thread(name = "miryn-document-cleanup") {
            val cutoff = System.currentTimeMillis() - 24 * 60 * 60 * 1000L
            File(cacheDir, "miryn-uploads").listFiles()?.filter { it.lastModified() < cutoff }
                ?.forEach { it.deleteRecursively() }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        forwardLink(intent)
    }

    override fun onResume() {
        super.onResume()
        applyWindowState()
        MirynNative.nativeStatusChanged()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) applyWindowState()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        applyWindowState()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean("immersive", immersive)
        outState.putBoolean("darkSystemBars", darkSystemBars)
        outState.putInt("targetOrientation", targetOrientation)
        outState.putLong("pickRequest", pickRequest)
        outState.putLong("pickLimit", pickLimit)
    }

    fun setRemoteOrientation(mode: Int) {
        targetOrientation = when (mode) {
            1 -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            2 -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
            else -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
        applyWindowState()
    }

    fun setDarkSystemBars(dark: Boolean) {
        darkSystemBars = dark
        applyWindowState()
    }

    fun setRemoteImmersive(enabled: Boolean) {
        immersive = enabled
        applyWindowState()
    }

    private fun applyWindowState() {
        if (requestedOrientation != targetOrientation) requestedOrientation = targetOrientation
        if (Build.VERSION.SDK_INT >= 28) {
            val attrs = window.attributes
            val cutoutMode = if (immersive) {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            } else {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT
            }
            if (attrs.layoutInDisplayCutoutMode != cutoutMode) {
                attrs.layoutInDisplayCutoutMode = cutoutMode
                window.attributes = attrs
            }
        }
        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !darkSystemBars
            isAppearanceLightNavigationBars = !darkSystemBars
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            if (immersive) hide(WindowInsetsCompat.Type.systemBars())
            else show(WindowInsetsCompat.Type.systemBars())
        }
    }

    override fun onDestroy() {
        multicast?.let { if (it.isHeld) it.release() }
        super.onDestroy()
    }

    private fun forwardLink(intent: Intent?) {
        val uri = intent?.data ?: return
        if (uri.scheme == "miryn" && uri.host == "connect") MirynNative.nativeLink(uri.toString())
    }

    fun requestCapture(enabled: Boolean) {
        allowCapture = enabled
        if (!enabled) {
            stopService(Intent(this, MirynScreenCaptureService::class.java))
        } else if (!MirynScreenCaptureService.active && !consentPending) {
            consentPending = true
            if (Build.VERSION.SDK_INT >= 33 && !notificationsAsked &&
                checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                notificationsAsked = true
                notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
            } else {
                launchCaptureConsent()
            }
        }
    }

    private fun launchCaptureConsent() {
        val manager = getSystemService(MediaProjectionManager::class.java)
        val intent = if (Build.VERSION.SDK_INT >= 34) {
            manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
        } else {
            manager.createScreenCaptureIntent()
        }
        projectionConsent.launch(intent)
    }

    fun pickDocument(request: Long, limit: Long) {
        if (!MirynNative.nativePickActive(request)) return
        if (pickRequest != 0L) {
            MirynNative.nativePicked(request, null, "请先关闭上一次 Android 文件选择窗口")
            return
        }
        pickRequest = request
        pickLimit = limit
        runCatching { documents.launch(arrayOf("*/*")) }.onFailure {
            pickRequest = 0L
            MirynNative.nativePicked(request, null, "无法打开 Android 文件选择器")
        }
    }

    private fun stageDocument(uri: Uri, request: Long, limit: Long) {
        var directory: File? = null
        val result = runCatching {
            val title = contentResolver.query(uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)
                ?.use {
                    if (!it.moveToFirst()) return@use null
                    val size = it.getColumnIndex(OpenableColumns.SIZE)
                    check(size < 0 || it.isNull(size) || it.getLong(size) <= limit) { "所选文件超过大小上限" }
                    val name = it.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (name >= 0) it.getString(name) else null
                }
            val name = title
                ?.replace(Regex("[/\\\\\\p{Cntrl}]"), "_")
                ?.take(150)?.takeIf { it.isNotBlank() && it != "." && it != ".." } ?: "document"
            val folder = File(cacheDir, "miryn-uploads/${UUID.randomUUID()}")
            check(folder.mkdirs())
            directory = folder
            val file = File(folder, name)
            requireNotNull(contentResolver.openInputStream(uri)).use { input ->
                file.outputStream().use { output ->
                    val buffer = ByteArray(64 * 1024)
                    var total = 0L
                    while (MirynNative.nativePickActive(request)) {
                        val count = input.read(buffer)
                        if (count < 0) break
                        total += count
                        check(total <= limit) { "所选文件超过大小上限" }
                        output.write(buffer, 0, count)
                    }
                    check(MirynNative.nativePickActive(request)) { "文件选择已取消或超时" }
                }
            }
            file.absolutePath
        }
        val output = result.getOrNull()
        val error = result.exceptionOrNull()?.let { "无法暂存选中的文件 · ${it.localizedMessage.orEmpty()}" }
        if (!MirynNative.nativePicked(request, output, error) || output == null) directory?.deleteRecursively()
    }
}

object MirynNative {
    private var activity = WeakReference<MainActivity>(null)

    init { System.loadLibrary("miryn_desktop_lib") }

    fun bind(value: MainActivity) {
        activity = WeakReference(value)
        nativeInit()
    }

    @JvmStatic private external fun nativeInit()
    @JvmStatic external fun nativeFrame(generation: Long, pixels: ByteBuffer, width: Int, height: Int, stride: Int, timestampUs: Long)
    @JvmStatic external fun nativeCaptureStarted(generation: Long)
    @JvmStatic external fun nativeCaptureStopped(generation: Long)
    @JvmStatic external fun nativeStatusChanged()
    @JvmStatic external fun nativePicked(request: Long, path: String?, error: String?): Boolean
    @JvmStatic external fun nativePickActive(request: Long): Boolean
    @JvmStatic external fun nativeLink(link: String)
    @JvmStatic fun status(): Int =
        (if (MirynScreenCaptureService.active) 1 else 0) or
            (if (MirynInputAccessibilityService.current != null) 2 else 0)

    @JvmStatic fun input(action: Int, x: Int, y: Int, value: Int): Boolean =
        MirynInputAccessibilityService.current?.submit(action, x, y, value) ?: false

    @JvmStatic fun capture(enabled: Boolean): Boolean = withActivity { it.requestCapture(enabled) }
    @JvmStatic fun pickFile(request: Long, limit: Long): Boolean = withActivity { it.pickDocument(request, limit) }

    @JvmStatic fun meshSnapshot(): String =
        activity.get()?.let { MeshSnapshot.read(it) } ?: "{}"

    @JvmStatic fun nativeLibraryDir(): String? =
        activity.get()?.applicationInfo?.nativeLibraryDir

    @JvmStatic fun launchApp(packageName: String): Boolean {
        val view = activity.get() ?: return false
        if (packageName !in MeshSnapshot.packages.values) return false
        val intent = view.packageManager.getLaunchIntentForPackage(packageName) ?: return false
        return withActivity { runCatching { it.startActivity(intent) } }
    }

    @JvmStatic fun accessibilitySettings() {
        withActivity { it.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
    }

    @JvmStatic fun orientation(mode: Int) {
        withActivity { it.setRemoteOrientation(mode) }
    }

    @JvmStatic fun systemBars(dark: Boolean) {
        withActivity { it.setDarkSystemBars(dark) }
    }

    @JvmStatic fun fullscreen(enabled: Boolean) {
        withActivity { it.setRemoteImmersive(enabled) }
    }

    @JvmStatic fun readClipboard(): String? {
        val view = activity.get() ?: return null
        val clipboard = view.getSystemService(ClipboardManager::class.java)
        return clipboard.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text?.toString()
    }

    @JvmStatic fun writeClipboard(text: String): Boolean {
        val view = activity.get() ?: return false
        view.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("Miryn", text))
        return true
    }

    private fun withActivity(action: (MainActivity) -> Unit): Boolean {
        val view = activity.get()?.takeUnless { it.isFinishing || it.isDestroyed } ?: return false
        view.runOnUiThread { if (!view.isFinishing && !view.isDestroyed) action(view) }
        return true
    }
}
