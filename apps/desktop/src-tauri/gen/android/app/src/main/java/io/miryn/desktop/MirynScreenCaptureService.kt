package io.miryn.desktop

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.WindowManager
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.roundToInt

class MirynScreenCaptureService : Service() {
    companion object {
        @Volatile var active = false
            private set
        private const val CHANNEL = "miryn_screen_share"
        private const val STOP = "io.miryn.desktop.STOP_CAPTURE"
        private val generations = AtomicLong()
    }

    private val main = Handler(Looper.getMainLooper())
    private val frameThread = HandlerThread("miryn-screen-frames")
    private lateinit var frames: Handler
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    @Volatile private var reader: ImageReader? = null
    private var screenSize: Pair<Int, Int>? = null
    private var lastFrame = 0L
    private var generation = 0L

    private val callback = object : MediaProjection.Callback() {
        override fun onStop() { stopSelf() }
        override fun onCapturedContentResize(width: Int, height: Int) {
            if (width > 0 && height > 0) {
                runCatching { configure(width, height) }.onFailure { stopSelf() }
            }
        }
    }

    override fun onCreate() {
        super.onCreate()
        frameThread.start()
        frames = Handler(frameThread.looper)
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP || intent == null) {
            stopSelf()
            return START_NOT_STICKY
        }
        if (projection != null) return START_NOT_STICKY
        runCatching {
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(1, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
            } else {
                startForeground(1, notification())
            }
            val data = if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra("consent", Intent::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra<Intent>("consent")
            }
            val manager = getSystemService(MediaProjectionManager::class.java)
            projection = requireNotNull(manager.getMediaProjection(intent.getIntExtra("consentCode", 0), requireNotNull(data)))
            projection?.registerCallback(callback, main)
            val (width, height) = displaySize()
            generation = generations.incrementAndGet()
            MirynNative.nativeCaptureStarted(generation)
            configure(width, height)
            active = true
            MirynNative.nativeStatusChanged()
        }.onFailure { err ->
            Log.e("MirynCapture", "Failed to start MediaProjection service", err)
            stopSelf()
        }
        return START_NOT_STICKY
    }

    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        if (active && Build.VERSION.SDK_INT < 34) {
            val (width, height) = displaySize()
            runCatching { configure(width, height) }.onFailure { stopSelf() }
        }
    }

    private fun displaySize(): Pair<Int, Int> {
        val wm = getSystemService(WindowManager::class.java)
        if (Build.VERSION.SDK_INT >= 30) {
            return wm.maximumWindowMetrics.bounds.let { it.width() to it.height() }
        }
        val point = android.graphics.Point()
        @Suppress("DEPRECATION")
        wm.defaultDisplay.getRealSize(point)
        return point.x to point.y
    }

    private fun configure(width: Int, height: Int) {
        val session = projection ?: return
        val scale = minOf(1.0, 1920.0 / maxOf(width, height))
        val size = (width * scale).roundToInt().coerceAtLeast(1) to
            (height * scale).roundToInt().coerceAtLeast(1)
        if (screenSize == size) return
        val (w, h) = size
        val density = resources.displayMetrics.densityDpi
        val next = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 3)
        val old = reader
        val captureGeneration = generation
        reader = next
        screenSize = size
        next.setOnImageAvailableListener({ source ->
            if (reader !== source) return@setOnImageAvailableListener
            source.acquireLatestImage()?.use { image ->
                val now = SystemClock.elapsedRealtimeNanos()
                if (reader === source && (lastFrame == 0L || now - lastFrame >= 32_000_000L)) {
                    val plane = image.planes.first()
                    if (plane.pixelStride == 4) {
                        lastFrame = now
                        MirynNative.nativeFrame(captureGeneration, plane.buffer.slice(), w, h, plane.rowStride, now / 1000)
                    }
                }
            }
        }, frames)
        try {
            val current = display
            if (current == null) {
                display = requireNotNull(session.createVirtualDisplay(
                    "Miryn", w, h, density, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    next.surface, null, main))
            } else {
                current.resize(w, h, density)
                current.surface = next.surface
            }
            frames.post { old?.close() }
        } catch (error: RuntimeException) {
            reader = old
            next.close()
            throw error
        }
    }

    private fun notification(): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        val builder = if (Build.VERSION.SDK_INT >= 26) {
            manager.createNotificationChannel(NotificationChannel(CHANNEL, "Miryn 屏幕共享", NotificationManager.IMPORTANCE_LOW))
            Notification.Builder(this, CHANNEL)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        val stop = PendingIntent.getService(this, 0, Intent(this, javaClass).setAction(STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        return builder.setContentTitle("Miryn 正在共享屏幕")
            .setContentText("点按打开 Miryn，或停止共享")
            .setSmallIcon(R.mipmap.ic_launcher).setOngoing(true)
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, "停止共享", stop).build())
            .build()
    }

    override fun onDestroy() {
        active = false
        projection?.unregisterCallback(callback)
        display?.release()
        projection?.stop()
        val last = reader
        reader = null
        MirynInputAccessibilityService.current?.cancelPending()
        MirynNative.nativeCaptureStopped(generation)
        frames.post {
            last?.close()
            frameThread.quitSafely()
        }
        MirynNative.nativeStatusChanged()
        super.onDestroy()
    }
}
