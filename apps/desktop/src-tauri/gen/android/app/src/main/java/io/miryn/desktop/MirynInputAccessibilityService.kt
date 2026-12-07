package io.miryn.desktop

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Path
import android.graphics.Point
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent

class MirynInputAccessibilityService : AccessibilityService() {
    companion object {
        @Volatile var current: MirynInputAccessibilityService? = null
            private set
    }

    private val handler = Handler(Looper.getMainLooper())
    private data class Input(val action: Int, val x: Int, val y: Int, val value: Int)
    private sealed interface PendingGesture {
        data class Stroke(val path: Path, val duration: Long) : PendingGesture
        data class Scroll(val x: Float, val y: Float, val height: Int, val value: Int) : PendingGesture
    }
    private val inputQueue = ArrayDeque<Input>()
    private val gestures = ArrayDeque<PendingGesture>()
    private var draining = false
    private var gestureActive = false
    private var stroke: Path? = null
    private var strokeStart = 0L
    private var points = 0

    override fun onServiceConnected() {
        current = this
        MirynNative.nativeStatusChanged()
    }

    override fun onDestroy() {
        disconnect()
        handler.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    override fun onUnbind(intent: Intent?): Boolean {
        disconnect()
        return super.onUnbind(intent)
    }

    private fun disconnect() {
        if (current === this) current = null
        cancelPending()
        MirynNative.nativeStatusChanged()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit

    override fun onInterrupt() = cancelPending()

    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        cancelPending()
    }

    fun cancelPending() {
        synchronized(inputQueue) {
            inputQueue.clear()
            inputQueue.addLast(Input(9, 0, 0, 0))
            scheduleDrain()
        }
        if (Looper.myLooper() == handler.looper) clearGestures()
    }

    fun submit(action: Int, x: Int, y: Int, value: Int): Boolean {
        if (action == 9) {
            cancelPending()
            return true
        }
        if (!MirynScreenCaptureService.active || current !== this) return false
        synchronized(inputQueue) {
            val last = inputQueue.lastOrNull()
            if (last?.action == action && (action == 0 || action == 4)) {
                inputQueue.removeLast()
                val amount = if (action == 4) (last.value.toLong() + value).coerceIn(-600L, 600L).toInt() else value
                inputQueue.addLast(Input(action, x, y, amount))
            } else {
                if (inputQueue.size >= 256) {
                    inputQueue.clear()
                    inputQueue.addLast(Input(9, 0, 0, 0))
                }
                inputQueue.addLast(Input(action, x, y, value))
            }
            scheduleDrain()
        }
        return true
    }

    // The caller holds inputQueue's monitor.
    private fun scheduleDrain() {
        if (!draining) {
            draining = true
            handler.post(::drainInputs)
        }
    }

    private fun drainInputs() {
        repeat(64) {
            val input = synchronized(inputQueue) {
                if (inputQueue.isEmpty()) {
                    draining = false
                    return
                }
                inputQueue.removeFirst()
            }
            if (input.action == 9) clearGestures()
            else if (current === this && MirynScreenCaptureService.active) {
                applyInput(input.action, input.x, input.y, input.value)
            }
        }
        handler.post(::drainInputs)
    }

    private fun clearGestures() {
        stroke = null
        points = 0
        gestures.clear()
    }

    private fun applyInput(action: Int, x: Int, y: Int, value: Int) {
        val (width, height) = screenSize()
        val px = (width - 1) * x.coerceIn(0, 65535) / 65535f
        val py = (height - 1) * y.coerceIn(0, 65535) / 65535f
        when (action) {
            0 -> if (points < 512) { stroke?.lineTo(px, py); points++ }
            1 -> {
                stroke = Path().apply { moveTo(px, py) }
                strokeStart = SystemClock.uptimeMillis()
                points = 0
            }
            2 -> stroke?.let {
                it.lineTo(px, py)
                stroke = null
                gesture(it, (SystemClock.uptimeMillis() - strokeStart).coerceIn(40, 1500))
            }
            3 -> gesture(Path().apply { moveTo(px, py) }, 650)
            4 -> if (value != 0) scroll(px, py, height, value)
            5 -> performGlobalAction(GLOBAL_ACTION_BACK)
            6 -> performGlobalAction(GLOBAL_ACTION_HOME)
            7 -> performGlobalAction(GLOBAL_ACTION_RECENTS)
            8 -> gesture(Path().apply { moveTo(px, py) }, 50)
        }
    }

    private fun gesture(path: Path, duration: Long) {
        if (gestures.size >= 16) return
        gestures.addLast(PendingGesture.Stroke(path, duration))
        dispatchNextGesture()
    }

    private fun scroll(x: Float, y: Float, height: Int, value: Int) {
        val previous = gestures.lastOrNull() as? PendingGesture.Scroll
        if (previous != null) gestures.removeLast()
        else if (gestures.size >= 16) return
        val distance = ((previous?.value ?: 0).toLong() + value).coerceIn(-600L, 600L).toInt()
        if (distance != 0) gestures.addLast(PendingGesture.Scroll(x, y, height, distance))
        dispatchNextGesture()
    }

    private fun dispatchNextGesture() {
        if (gestureActive || current !== this || !MirynScreenCaptureService.active) return
        if (synchronized(inputQueue) { inputQueue.firstOrNull()?.action == 9 }) return
        while (gestures.isNotEmpty()) {
            val (path, duration) = when (val pending = gestures.removeFirst()) {
                is PendingGesture.Stroke -> pending.path to pending.duration
                is PendingGesture.Scroll -> Path().apply {
                    moveTo(pending.x, pending.y)
                    lineTo(pending.x, (pending.y - pending.value * pending.height / 1400f)
                        .coerceIn(0f, pending.height - 1f))
                } to 180L
            }
            val gesture = GestureDescription.Builder()
                .addStroke(GestureDescription.StrokeDescription(path, 0, duration))
                .build()
            gestureActive = true
            val accepted = dispatchGesture(gesture, object : GestureResultCallback() {
                override fun onCompleted(gestureDescription: GestureDescription) = next()
                override fun onCancelled(gestureDescription: GestureDescription) = next()
                private fun next() {
                    gestureActive = false
                    dispatchNextGesture()
                }
            }, handler)
            if (accepted) return
            gestureActive = false
        }
    }

    private fun screenSize(): Pair<Int, Int> {
        val wm = getSystemService(WindowManager::class.java)
        if (Build.VERSION.SDK_INT >= 30) {
            return wm.maximumWindowMetrics.bounds.let { it.width() to it.height() }
        }
        val point = Point()
        @Suppress("DEPRECATION")
        wm.defaultDisplay.getRealSize(point)
        return point.x to point.y
    }
}
