package com.zerobound.client

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.drawable.ColorDrawable
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.CombinedVibration
import android.os.Handler
import android.os.Looper
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.provider.Settings
import android.text.InputType
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputConnectionWrapper
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.android.FlutterActivityLaunchConfigs.BackgroundMode
import io.flutter.embedding.android.FlutterSurfaceView
import io.flutter.embedding.android.RenderMode
import io.flutter.embedding.android.TransparencyMode
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.util.concurrent.Executors
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * ZeroBound Android zero-copy video host Activity.
 *
 * View hierarchy inside root [FrameLayout]:
 * 1. Bottom full-screen native [SurfaceView]: its [Surface] (`ANativeWindow*`) is bound directly
 *    to hardware `MediaCodec` / NDK `AMediaCodec` (`KEY_LOW_LATENCY = 1`) for SurfaceFlinger/HWC
 *    zero-copy display.
 * 2. Top transparent [FlutterSurfaceView] (`setZOrderMediaOverlay(true)`, `PixelFormat.TRANSLUCENT`):
 *    renders purely the `alpha = 0` floating HUD, controls, and link-topology badge.
 * 3. Lightweight 1px native IME proxy [EditText] for full Chinese / CJK / emoji IME composition.
 */
class MainActivity : FlutterActivity(), SurfaceHolder.Callback, SensorEventListener {

    companion object {
        private const val SURFACE_CHANNEL = "com.zerobound/native_surface"
        private const val PERIPHERALS_CHANNEL = "com.zerobound/android_peripherals"
        private const val LIVE_VIDEO_CHANNEL = "com.zerobound/android_video"
        private const val UPDATER_CHANNEL = "com.zerobound/android_updater"
        private const val REQ_RECORD_AUDIO = 4799
        private const val GYRO_DEADZONE_RAD_S = 0.015f

        init {
            try {
                System.loadLibrary("zb_ffi")
            } catch (_: Throwable) {
                // Native library is loaded when packaged with arm64-v8a Rust artifacts.
            }
        }
    }

    private external fun nativeAttachSurface(
        runtimePtr: Long,
        sessionId: Long,
        surface: Surface,
        targetFps: Float
    ): Int

    private external fun nativeDetachSurface(runtimePtr: Long, sessionId: Long): Int

    private external fun nativePushGamepadState(
        runtimePtr: Long,
        sessionId: Long,
        slotIndex: Int,
        buttons: Int,
        lt: Int,
        rt: Int,
        lx: Int,
        ly: Int,
        rx: Int,
        ry: Int
    ): Int

    private external fun nativePushRelativeMouse(
        runtimePtr: Long,
        sessionId: Long,
        dx: Int,
        dy: Int
    ): Int

    private lateinit var rootFrame: FrameLayout
    private lateinit var videoSurfaceView: SurfaceView
    private var imeProxyEditText: NativeImeProxyEditText? = null
    private var imeDirectSendToLiveClient: Boolean = false

    private var surfaceChannel: MethodChannel? = null
    private var peripheralsChannel: MethodChannel? = null
    private var liveVideoChannel: MethodChannel? = null
    private var updaterChannel: MethodChannel? = null

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var liveClient: AndroidLiveClient? = null
    private var videoRemoteW: Int = 1920
    private var videoRemoteH: Int = 1080
    private var videoFillViewport: Boolean = false
    private var videoRightInsetPx: Int = 0
    private var videoBottomInsetPx: Int = 0
    private var pendingMicRemoteAudio: Boolean = true
    private var pendingMicEnableAfterGrant: Boolean = false

    private var currentSurface: Surface? = null
    private var currentSurfaceWidth: Int = 0
    private var currentSurfaceHeight: Int = 0
    private var boundRuntimePtr: Long = 0L
    private var boundSessionId: Long = 0L
    private var targetStreamFps: Float = 60.0f
    private var pointerCaptured: Boolean = false
    private var streamActiveFlag: Boolean = false

    private var wifiLowLatencyLock: WifiManager.WifiLock? = null
    private var sensorManager: SensorManager? = null
    private var gyroSensor: Sensor? = null
    private var gyroAimEnabled: Boolean = false
    private var gyroSensitivityYaw: Float = 18.0f
    private var gyroSensitivityPitch: Float = 14.0f
    private var gyroSubPxX: Float = 0.0f
    private var gyroSubPxY: Float = 0.0f

    private var gamepadButtonMask: Int = 0
    private var lastGamepadLt: Int = 0
    private var lastGamepadRt: Int = 0
    private var lastGamepadLx: Int = 0
    private var lastGamepadLy: Int = 0
    private var lastGamepadRx: Int = 0
    private var lastGamepadRy: Int = 0

    override fun getRenderMode(): RenderMode = RenderMode.surface

    override fun getBackgroundMode(): BackgroundMode = BackgroundMode.transparent

    override fun getTransparencyMode(): TransparencyMode = TransparencyMode.transparent

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        try {
            window.setFormat(PixelFormat.TRANSLUCENT)
            window.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
        } catch (t: Throwable) {
            Log.w("ZeroBound", "Translucent window format setup skipped", t)
        }

        try {
            sensorManager = getSystemService(Context.SENSOR_SERVICE) as? SensorManager
            gyroSensor = sensorManager?.getDefaultSensor(Sensor.TYPE_GYROSCOPE_UNCALIBRATED)
                ?: sensorManager?.getDefaultSensor(Sensor.TYPE_GYROSCOPE)
        } catch (t: Throwable) {
            Log.w("ZeroBound", "SensorManager init skipped", t)
        }

        try {
            installZeroCopyVideoSurfaceUnderlay()
        } catch (t: Throwable) {
            Log.e("ZeroBound", "installZeroCopyVideoSurfaceUnderlay failed", t)
        }
    }

    private fun installZeroCopyVideoSurfaceUnderlay() {
        val contentRoot = findViewById<ViewGroup>(android.R.id.content) ?: return
        val existingFlutterHost = if (contentRoot.childCount > 0) contentRoot.getChildAt(0) else null

        rootFrame = FrameLayout(this).apply {
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
            setBackgroundColor(0xFFF5F6FA.toInt())
        }

        videoSurfaceView = SurfaceView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
                Gravity.CENTER
            )
            setZOrderOnTop(false)
            setZOrderMediaOverlay(false)
            holder.setFormat(PixelFormat.OPAQUE)
            holder.addCallback(this@MainActivity)
            visibility = View.GONE
            setOnCapturedPointerListener { _, event ->
                handleCapturedPointerEvent(event)
            }
        }

        rootFrame.addOnLayoutChangeListener { _, left, top, right, bottom, oldLeft, oldTop, oldRight, oldBottom ->
            if ((right - left) != (oldRight - oldLeft) || (bottom - top) != (oldBottom - oldTop)) {
                updateVideoSurfaceBounds()
            }
        }

        rootFrame.addView(videoSurfaceView)

        if (existingFlutterHost != null) {
            contentRoot.removeView(existingFlutterHost)
            existingFlutterHost.setBackgroundColor(Color.TRANSPARENT)
            configureTransparentFlutterSurface(existingFlutterHost)
            if (existingFlutterHost is ViewGroup) {
                existingFlutterHost.setOnHierarchyChangeListener(
                    object : ViewGroup.OnHierarchyChangeListener {
                        override fun onChildViewAdded(parent: View?, child: View?) {
                            if (child != null) {
                                configureTransparentFlutterSurface(child)
                            }
                        }

                        override fun onChildViewRemoved(parent: View?, child: View?) {}
                    }
                )
            }
            rootFrame.addView(existingFlutterHost)
        }

        // Install lightweight 1px native IME proxy for reliable Chinese / CJK / emoji composition.
        val imeView = NativeImeProxyEditText(this).apply {
            layoutParams = FrameLayout.LayoutParams(1, 1, Gravity.TOP or Gravity.START)
            visibility = View.GONE
        }
        imeProxyEditText = imeView
        rootFrame.addView(imeView)

        contentRoot.addView(rootFrame)
    }

    private fun configureTransparentFlutterSurface(view: View) {
        if (view is FlutterSurfaceView) {
            view.setZOrderOnTop(false)
            view.setZOrderMediaOverlay(true)
            view.holder.setFormat(PixelFormat.TRANSLUCENT)
            return
        }
        if (view is ViewGroup) {
            for (i in 0 until view.childCount) {
                configureTransparentFlutterSurface(view.getChildAt(i))
            }
        }
    }

    private fun setVideoSurfaceVisible(visible: Boolean) {
        if (!::rootFrame.isInitialized || !::videoSurfaceView.isInitialized) return
        if (visible) {
            rootFrame.setBackgroundColor(Color.BLACK)
            if (videoSurfaceView.visibility != View.VISIBLE) {
                videoSurfaceView.visibility = View.VISIBLE
            }
            updateVideoSurfaceBounds()
        } else {
            hideNativeIme()
            if (videoSurfaceView.visibility != View.GONE) {
                videoSurfaceView.visibility = View.GONE
            }
            rootFrame.setBackgroundColor(0xFFF5F6FA.toInt())
        }
    }

    private fun notifySurfaceLifecycle(state: String, width: Int, height: Int, valid: Boolean) {
        mainHandler.post {
            surfaceChannel?.invokeMethod(
                "onSurfaceLifecycleChanged",
                mapOf(
                    "state" to state,
                    "width" to width,
                    "height" to height,
                    "valid" to valid
                )
            )
        }
    }

    private fun notifyNativeIdrRequested(reason: String) {
        mainHandler.post {
            surfaceChannel?.invokeMethod(
                "onNativeIdrRequested",
                mapOf("reason" to reason)
            )
        }
    }

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)

        surfaceChannel = MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            SURFACE_CHANNEL
        ).also { channel ->
            channel.setMethodCallHandler { call, result ->
                handleSurfaceMethodCall(call, result)
            }
        }

        peripheralsChannel = MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            PERIPHERALS_CHANNEL
        ).also { channel ->
            channel.setMethodCallHandler { call, result ->
                handlePeripheralsMethodCall(call, result)
            }
        }

        liveVideoChannel = MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            LIVE_VIDEO_CHANNEL
        ).also { channel ->
            channel.setMethodCallHandler { call, result ->
                handleLiveVideoMethodCall(call, result)
            }
        }

        updaterChannel = MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            UPDATER_CHANNEL
        ).also { channel ->
            channel.setMethodCallHandler { call, result ->
                handleUpdaterMethodCall(call, result)
            }
        }
    }

    private fun handleLiveVideoMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "start" -> {
                val host = call.argument<String>("host") ?: "127.0.0.1"
                val port = (call.argument<Number>("port"))?.toInt() ?: 47990
                val pin = call.argument<String>("pin") ?: "000000"
                val width = (call.argument<Number>("width"))?.toInt() ?: 0
                val fps = (call.argument<Number>("fps"))?.toInt() ?: 60
                val quality = (call.argument<Number>("quality"))?.toInt() ?: 85
                val fill = call.argument<Boolean>("fill") ?: false
                val remoteAudio = call.argument<Boolean>("remoteAudioEnabled") ?: true
                val landscape = call.argument<Boolean>("landscape") ?: true

                videoFillViewport = fill
                liveClient?.stop()
                liveClient = null
                streamActiveFlag = true
                window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                setImmersiveSystemBars(true)
                setVideoSurfaceVisible(true)
                acquireWifiLowLatencyLock()
                if (landscape) {
                    requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                }

                val client = AndroidLiveClient(
                    host = host,
                    port = port,
                    pin6 = pin,
                    requestedWidth = width,
                    targetFps = fps,
                    quality = quality,
                    remoteAudioInit = remoteAudio,
                    surfaceProvider = { currentSurface },
                    onResolutionChanged = { w, h ->
                        mainHandler.post {
                            videoRemoteW = w
                            videoRemoteH = h
                            updateVideoSurfaceBounds()
                        }
                    },
                    onMetrics = { curFps, kbps, rttMs, rw, rh ->
                        mainHandler.post {
                            liveVideoChannel?.invokeMethod(
                                "onMetrics",
                                mapOf(
                                    "fps" to curFps,
                                    "bitrateKbps" to kbps,
                                    "rttMs" to rttMs,
                                    "remoteW" to rw,
                                    "remoteH" to rh
                                )
                            )
                        }
                    },
                    onAudioStatus = { statusMap ->
                        mainHandler.post {
                            liveVideoChannel?.invokeMethod("onAudioStatus", statusMap)
                        }
                    },
                    onDisconnected = { reason ->
                        mainHandler.post {
                            liveVideoChannel?.invokeMethod(
                                "onDisconnected",
                                mapOf("reason" to (reason ?: ""))
                            )
                        }
                    },
                    onIdrRequested = { reason ->
                        notifyNativeIdrRequested(reason)
                    },
                    onPrivacyStatus = { mode, style, reason ->
                        mainHandler.post {
                            liveVideoChannel?.invokeMethod(
                                "onPrivacyStatus",
                                mapOf(
                                    "mode" to mode,
                                    "style" to style,
                                    "reason" to reason
                                )
                            )
                        }
                    }
                )
                liveClient = client
                ioExecutor.execute {
                    val res = client.connectAndStart()
                    mainHandler.post {
                        if (res.ok) {
                            videoRemoteW = res.width
                            videoRemoteH = res.height
                            targetStreamFps = fps.toFloat().coerceIn(30.0f, 240.0f)
                            currentSurface?.let { s ->
                                if (s.isValid) {
                                    applySurfaceFrameRateHint(s, targetStreamFps)
                                    client.onSurfaceAvailable(s)
                                }
                            }
                            updateVideoSurfaceBounds()
                            result.success(
                                mapOf(
                                    "ok" to true,
                                    "width" to res.width,
                                    "height" to res.height,
                                    "rttMs" to res.rttMs
                                )
                            )
                        } else {
                            if (liveClient === client) {
                                liveClient = null
                            }
                            streamActiveFlag = false
                            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                            setImmersiveSystemBars(false)
                            videoRightInsetPx = 0
                            videoBottomInsetPx = 0
                            setVideoSurfaceVisible(false)
                            releaseWifiLowLatencyLock()
                            requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
                            result.success(
                                mapOf(
                                    "ok" to false,
                                    "error" to (res.error ?: "连接失败")
                                )
                            )
                        }
                    }
                }
            }

            "stop" -> {
                val c = liveClient
                liveClient = null
                streamActiveFlag = false
                pendingMicEnableAfterGrant = false
                ioExecutor.execute { c?.stop() }
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                setImmersiveSystemBars(false)
                videoRightInsetPx = 0
                videoBottomInsetPx = 0
                setVideoSurfaceVisible(false)
                releaseWifiLowLatencyLock()
                requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
                updateVideoSurfaceBounds()
                result.success(null)
            }

            "sendInput" -> {
                val kind = (call.argument<Number>("kind"))?.toInt() ?: 0
                val a = (call.argument<Number>("a"))?.toInt() ?: 0
                val b = (call.argument<Number>("b"))?.toInt() ?: 0
                liveClient?.sendInput(kind, a, b)
                result.success(null)
            }

            "sendPing" -> {
                liveClient?.sendPing()
                result.success(null)
            }

            "sendPrivacyConfig" -> {
                val payload = call.argument<ByteArray>("payload")
                if (payload != null && payload.isNotEmpty()) {
                    liveClient?.sendPrivacyConfig(payload)
                }
                result.success(null)
            }

            "configureHighRefresh" -> {
                val fps = (call.argument<Number>("targetFps"))?.toFloat() ?: targetStreamFps
                targetStreamFps = fps.coerceIn(30.0f, 240.0f)
                currentSurface?.let { s ->
                    if (s.isValid) {
                        applySurfaceFrameRateHint(s, targetStreamFps)
                    }
                }
                result.success(null)
            }

            "sendUnicodeText" -> {
                val text = call.argument<String>("text") ?: ""
                if (text.isNotEmpty()) {
                    liveClient?.sendUnicodeText(text)
                }
                result.success(null)
            }

            "requestIdr" -> {
                liveClient?.requestIdr("dart_request", force = true)
                result.success(null)
            }

            "setAudioConfig" -> {
                val remoteAudio = call.argument<Boolean>("remoteAudioEnabled") ?: true
                val mic = call.argument<Boolean>("micEnabled") ?: false
                if (mic) {
                    val granted = ContextCompat.checkSelfPermission(
                        this,
                        Manifest.permission.RECORD_AUDIO
                    ) == PackageManager.PERMISSION_GRANTED
                    if (!granted) {
                        pendingMicRemoteAudio = remoteAudio
                        pendingMicEnableAfterGrant = true
                        ActivityCompat.requestPermissions(
                            this,
                            arrayOf(Manifest.permission.RECORD_AUDIO),
                            REQ_RECORD_AUDIO
                        )
                        result.success(null)
                        return
                    }
                    liveClient?.setAudioConfig(remoteAudio, true, hasMicPermission = true)
                } else {
                    pendingMicEnableAfterGrant = false
                    liveClient?.setAudioConfig(remoteAudio, false, hasMicPermission = false)
                }
                result.success(null)
            }

            "setFillViewport" -> {
                videoFillViewport = call.argument<Boolean>("fill") ?: false
                updateVideoSurfaceBounds()
                result.success(null)
            }

            "setViewOnly" -> {
                val enabled = call.argument<Boolean>("enabled") ?: false
                liveClient?.setViewOnly(enabled)
                if (enabled) {
                    hideNativeIme()
                }
                result.success(null)
            }

            "setOrientation" -> {
                val mode = call.argument<String>("mode") ?: "auto"
                requestedOrientation = when (mode) {
                    "landscape" -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                    "portrait" -> ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
                    else -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
                }
                result.success(null)
            }

            "setVideoInsets" -> {
                val rightDp = (call.argument<Number>("rightDp"))?.toFloat() ?: 0f
                val bottomDp = (call.argument<Number>("bottomDp"))?.toFloat() ?: 0f
                val density = resources.displayMetrics.density
                videoRightInsetPx = (rightDp.coerceAtLeast(0f) * density).roundToInt()
                videoBottomInsetPx = (bottomDp.coerceAtLeast(0f) * density).roundToInt()
                updateVideoSurfaceBounds()
                result.success(null)
            }

            else -> result.notImplemented()
        }
    }

    private fun handleUpdaterMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "getAppDirs" -> {
                val model = buildDeviceDisplayName()
                result.success(
                    mapOf(
                        "filesDir" to filesDir.absolutePath,
                        "cacheDir" to cacheDir.absolutePath,
                        "deviceModel" to model
                    )
                )
            }

            "getUpdateCacheDir" -> {
                val dir = File(cacheDir, "updates")
                if (!dir.exists()) dir.mkdirs()
                result.success(dir.absolutePath)
            }

            "installApk" -> {
                val apkPath = call.argument<String>("path") ?: ""
                val apkFile = File(apkPath)
                if (!apkFile.exists()) {
                    result.error("NOT_FOUND", "APK 文件不存在", null)
                    return
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
                    !packageManager.canRequestPackageInstalls()
                ) {
                    val permIntent = Intent(
                        Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                        Uri.parse("package:$packageName")
                    ).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    startActivity(permIntent)
                    result.success(mapOf("needsPermission" to true))
                    return
                }
                val contentUri = FileProvider.getUriForFile(
                    this,
                    "$packageName.fileprovider",
                    apkFile
                )
                val installIntent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(contentUri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                startActivity(installIntent)
                result.success(mapOf("needsPermission" to false))
            }

            else -> result.notImplemented()
        }
    }

    private fun buildDeviceDisplayName(): String {
        val brand = (Build.MANUFACTURER ?: "").trim()
        val model = (Build.MODEL ?: "").trim()
        if (model.isEmpty()) return "Android 设备"
        if (brand.isNotEmpty() && !model.startsWith(brand, ignoreCase = true)) {
            return "${brand.replaceFirstChar { it.uppercase() }} $model"
        }
        return model
    }

    private fun setImmersiveSystemBars(immersive: Boolean) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val ctrl = window.insetsController ?: return
                if (immersive) {
                    ctrl.hide(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
                    ctrl.systemBarsBehavior =
                        WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                } else {
                    ctrl.show(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
                }
            } else {
                @Suppress("DEPRECATION")
                window.decorView.systemUiVisibility = if (immersive) {
                    View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                        View.SYSTEM_UI_FLAG_FULLSCREEN or
                        View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                        View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                        View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or
                        View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                } else {
                    View.SYSTEM_UI_FLAG_VISIBLE
                }
            }
        } catch (_: Throwable) {
            // Non-fatal on restricted system UIs.
        }
    }

    private fun updateVideoSurfaceBounds() {
        if (!::rootFrame.isInitialized || !::videoSurfaceView.isInitialized) return
        val cw = (rootFrame.width - videoRightInsetPx).coerceAtLeast(1)
        val ch = (rootFrame.height - videoBottomInsetPx).coerceAtLeast(1)
        if (rootFrame.width <= 0 || rootFrame.height <= 0) return
        val rw = videoRemoteW.coerceAtLeast(1)
        val rh = videoRemoteH.coerceAtLeast(1)

        val targetW: Int
        val targetH: Int
        if (videoFillViewport) {
            targetW = cw
            targetH = ch
        } else {
            val containerRatio = cw.toDouble() / ch.toDouble()
            val videoRatio = rw.toDouble() / rh.toDouble()
            if (containerRatio > videoRatio) {
                targetH = ch
                targetW = (ch * videoRatio).roundToInt().coerceIn(1, cw)
            } else {
                targetW = cw
                targetH = (cw / videoRatio).roundToInt().coerceIn(1, ch)
            }
        }
        val marginLeft = ((cw - targetW) / 2).coerceAtLeast(0)
        val marginTop = ((ch - targetH) / 2).coerceAtLeast(0)
        val lp = (videoSurfaceView.layoutParams as? FrameLayout.LayoutParams)
            ?: FrameLayout.LayoutParams(targetW, targetH, Gravity.TOP or Gravity.LEFT)
        if (lp.width != targetW ||
            lp.height != targetH ||
            lp.gravity != (Gravity.TOP or Gravity.LEFT) ||
            lp.leftMargin != marginLeft ||
            lp.topMargin != marginTop
        ) {
            lp.width = targetW
            lp.height = targetH
            lp.gravity = Gravity.TOP or Gravity.LEFT
            lp.leftMargin = marginLeft
            lp.topMargin = marginTop
            videoSurfaceView.layoutParams = lp
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_RECORD_AUDIO && pendingMicEnableAfterGrant) {
            pendingMicEnableAfterGrant = false
            val granted = grantResults.isNotEmpty() &&
                grantResults[0] == PackageManager.PERMISSION_GRANTED
            liveClient?.setAudioConfig(
                pendingMicRemoteAudio,
                granted,
                hasMicPermission = granted
            )
            if (!granted) {
                liveVideoChannel?.invokeMethod(
                    "onAudioStatus",
                    mapOf(
                        "micPermissionDenied" to true,
                        "error" to "未授予麦克风权限，已保持静音"
                    )
                )
            }
        }
    }

    private fun handleSurfaceMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "attachNativeSurface" -> {
                val runtimeAddr = (call.argument<Number>("runtimeAddr"))?.toLong() ?: 0L
                val sessionId = (call.argument<Number>("sessionId"))?.toLong() ?: 0L
                val fps = (call.argument<Number>("targetFps"))?.toFloat() ?: 60.0f
                boundRuntimePtr = runtimeAddr
                boundSessionId = sessionId
                targetStreamFps = fps.coerceIn(30.0f, 240.0f)
                streamActiveFlag = true
                setVideoSurfaceVisible(true)

                val surface = currentSurface
                if (surface != null && surface.isValid && boundRuntimePtr != 0L && boundSessionId != 0L) {
                    applySurfaceFrameRateHint(surface, targetStreamFps)
                    val status = safeNativeAttach(boundRuntimePtr, boundSessionId, surface, targetStreamFps)
                    notifyNativeIdrRequested("attach_surface")
                    result.success(status)
                } else {
                    result.success(0)
                }
            }

            "detachNativeSurface" -> {
                val status = detachCurrentSurface(clearBinding = true)
                setPointerCaptureEnabled(false)
                setGyroAimActive(false)
                if (liveClient == null) {
                    streamActiveFlag = false
                    setVideoSurfaceVisible(false)
                }
                result.success(status)
            }

            "setTargetFps" -> {
                val fps = (call.argument<Number>("targetFps"))?.toFloat() ?: 60.0f
                targetStreamFps = fps.coerceIn(30.0f, 240.0f)
                currentSurface?.let { surface ->
                    if (surface.isValid) {
                        applySurfaceFrameRateHint(surface, targetStreamFps)
                    }
                }
                result.success(null)
            }

            "setRelativePointerLock" -> {
                val enabled = call.argument<Boolean>("enabled") ?: false
                setPointerCaptureEnabled(enabled)
                result.success(null)
            }

            "setStreamActive" -> {
                val active = call.argument<Boolean>("active") ?: false
                streamActiveFlag = active
                if (active) {
                    setVideoSurfaceVisible(true)
                    acquireWifiLowLatencyLock()
                } else {
                    if (liveClient == null) {
                        setVideoSurfaceVisible(false)
                    }
                    releaseWifiLowLatencyLock()
                }
                result.success(null)
            }

            "showNativeIme" -> {
                val directSend = call.argument<Boolean>("directSend") ?: false
                val ok = showNativeIme(directSend)
                result.success(ok)
            }

            "hideNativeIme" -> {
                hideNativeIme()
                result.success(null)
            }

            "requestSurfaceIdr" -> {
                liveClient?.requestIdr("dart_surface_request", force = true)
                notifyNativeIdrRequested("dart_surface_request")
                result.success(null)
            }

            else -> result.notImplemented()
        }
    }

    private fun handlePeripheralsMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "triggerRumble" -> {
                val largeMotor = (call.argument<Number>("largeMotor"))?.toInt() ?: 0
                val smallMotor = (call.argument<Number>("smallMotor"))?.toInt() ?: 0
                val deviceId = (call.argument<Number>("deviceId"))?.toInt() ?: -1
                dispatchRumble(deviceId, largeMotor.coerceIn(0, 65535), smallMotor.coerceIn(0, 65535))
                result.success(null)
            }

            "setGyroAim" -> {
                val enabled = call.argument<Boolean>("enabled") ?: false
                val yaw = (call.argument<Number>("sensitivityYaw"))?.toFloat() ?: 18.0f
                val pitch = (call.argument<Number>("sensitivityPitch"))?.toFloat() ?: 14.0f
                gyroSensitivityYaw = yaw.coerceIn(1.0f, 60.0f)
                gyroSensitivityPitch = pitch.coerceIn(1.0f, 60.0f)
                setGyroAimActive(enabled)
                result.success(null)
            }

            else -> result.notImplemented()
        }
    }

    // --- Native Chinese / CJK / Emoji IME Proxy ---

    private fun showNativeIme(directSend: Boolean): Boolean {
        val imeView = imeProxyEditText ?: return false
        imeDirectSendToLiveClient = directSend
        imeView.resetCleanBuffer()
        imeView.visibility = View.VISIBLE
        imeView.isFocusable = true
        imeView.isFocusableInTouchMode = true
        imeView.requestFocus()
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager ?: return false
        imeView.post {
            if (imeView.visibility == View.VISIBLE) {
                imeView.requestFocus()
                imm.showSoftInput(imeView, InputMethodManager.SHOW_IMPLICIT)
            }
        }
        return true
    }

    private fun hideNativeIme() {
        val imeView = imeProxyEditText ?: return
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
        imm?.hideSoftInputFromWindow(imeView.windowToken, 0)
        imeView.clearFocus()
        imeView.isFocusable = false
        imeView.isFocusableInTouchMode = false
        imeView.visibility = View.GONE
        imeDirectSendToLiveClient = false
    }

    private fun emitImeCommitText(text: String) {
        if (text.isEmpty()) return
        val handledNatively = imeDirectSendToLiveClient && liveClient != null
        if (handledNatively) {
            liveClient?.sendUnicodeText(text)
        }
        mainHandler.post {
            surfaceChannel?.invokeMethod(
                "onImeCommitText",
                mapOf(
                    "text" to text,
                    "handledNatively" to handledNatively
                )
            )
        }
    }

    private fun emitImeSpecialKey(keyName: String, hidCode: Int, repeat: Int = 1) {
        val count = repeat.coerceIn(1, 16)
        val handledNatively = imeDirectSendToLiveClient && liveClient != null
        if (handledNatively) {
            for (i in 0 until count) {
                liveClient?.sendInput(4, hidCode, 1)
                liveClient?.sendInput(4, hidCode, 0)
            }
        }
        mainHandler.post {
            surfaceChannel?.invokeMethod(
                "onImeSpecialKey",
                mapOf(
                    "key" to keyName,
                    "hid" to hidCode,
                    "repeat" to count,
                    "handledNatively" to handledNatively
                )
            )
        }
    }

    private inner class NativeImeProxyEditText(context: Context) : EditText(context) {
        init {
            setBackgroundColor(Color.TRANSPARENT)
            setTextColor(Color.TRANSPARENT)
            highlightColor = Color.TRANSPARENT
            isCursorVisible = false
            alpha = 0.0f
            isFocusable = false
            isFocusableInTouchMode = false
            // Never set VISIBLE_PASSWORD or NO_SUGGESTIONS: Chinese Pinyin IMEs require normal text class.
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or
                EditorInfo.IME_FLAG_NO_EXTRACT_UI or
                EditorInfo.IME_ACTION_NONE
        }

        fun resetCleanBuffer() {
            val ed = text
            if (ed != null && ed.isNotEmpty()) {
                ed.clear()
            }
        }

        override fun onCheckIsTextEditor(): Boolean = visibility == View.VISIBLE

        override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or
                EditorInfo.IME_FLAG_NO_EXTRACT_UI or
                EditorInfo.IME_ACTION_NONE
            val base = super.onCreateInputConnection(outAttrs) ?: return null
            return ProxyInputConnection(base)
        }

        private inner class ProxyInputConnection(
            target: InputConnection
        ) : InputConnectionWrapper(target, true) {

            override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
                // Keep composing text strictly local so Pinyin/Wubi/Cangjie candidate bars work
                // natively without leaking raw Pinyin letters to the remote host.
                return super.setComposingText(text, newCursorPosition)
            }

            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                val committed = text?.toString() ?: ""
                val ok = super.commitText(text, newCursorPosition)
                if (committed.isNotEmpty()) {
                    emitImeCommitText(committed)
                }
                trimBufferIfIdle()
                return ok
            }

            override fun finishComposingText(): Boolean {
                // Some Chinese IMEs (e.g. Huawei Celia / Sogou / Xiaomi) commit active composing
                // text via finishComposingText() without invoking commitText(). Capture it before
                // super clears the composing span.
                val ed = editableText
                var pendingComposing = ""
                if (ed != null) {
                    val start = BaseInputConnection.getComposingSpanStart(ed)
                    val end = BaseInputConnection.getComposingSpanEnd(ed)
                    if (start >= 0 && end > start && end <= ed.length) {
                        pendingComposing = ed.subSequence(start, end).toString()
                    }
                }
                val ok = super.finishComposingText()
                if (pendingComposing.isNotEmpty()) {
                    emitImeCommitText(pendingComposing)
                }
                trimBufferIfIdle()
                return ok
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                if (beforeLength > 0) {
                    emitImeSpecialKey("backspace", 0x2A, beforeLength)
                }
                if (afterLength > 0) {
                    emitImeSpecialKey("delete", 0x4C, afterLength)
                }
                return super.deleteSurroundingText(beforeLength, afterLength)
            }

            override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
                if (beforeLength > 0) {
                    emitImeSpecialKey("backspace", 0x2A, beforeLength)
                }
                if (afterLength > 0) {
                    emitImeSpecialKey("delete", 0x4C, afterLength)
                }
                return super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)
            }

            override fun performEditorAction(editorAction: Int): Boolean {
                if (editorAction != EditorInfo.IME_ACTION_NONE) {
                    emitImeSpecialKey("enter", 0x28, 1)
                    return true
                }
                return super.performEditorAction(editorAction)
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_MULTIPLE) {
                    @Suppress("DEPRECATION")
                    val chars = event.characters
                    if (!chars.isNullOrEmpty()) {
                        emitImeCommitText(chars)
                        return true
                    }
                }
                if (event.action == KeyEvent.ACTION_DOWN) {
                    when (event.keyCode) {
                        KeyEvent.KEYCODE_DEL -> {
                            emitImeSpecialKey("backspace", 0x2A, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_FORWARD_DEL -> {
                            emitImeSpecialKey("delete", 0x4C, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_ENTER,
                        KeyEvent.KEYCODE_NUMPAD_ENTER -> {
                            emitImeSpecialKey("enter", 0x28, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_TAB -> {
                            emitImeSpecialKey("tab", 0x2B, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_ESCAPE -> {
                            emitImeSpecialKey("escape", 0x29, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_DPAD_UP -> {
                            emitImeSpecialKey("up", 0x52, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_DPAD_DOWN -> {
                            emitImeSpecialKey("down", 0x51, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_DPAD_LEFT -> {
                            emitImeSpecialKey("left", 0x50, 1)
                            return true
                        }
                        KeyEvent.KEYCODE_DPAD_RIGHT -> {
                            emitImeSpecialKey("right", 0x4F, 1)
                            return true
                        }
                        else -> {
                            val cp = event.unicodeChar
                            if (cp != 0 && (cp and KeyCharacterMap.COMBINING_ACCENT) == 0 && !Character.isISOControl(cp)) {
                                emitImeCommitText(String(Character.toChars(cp)))
                                return true
                            }
                        }
                    }
                }
                return super.sendKeyEvent(event)
            }

            private fun trimBufferIfIdle() {
                val ed = editableText ?: return
                val compStart = BaseInputConnection.getComposingSpanStart(ed)
                if (compStart >= 0) return
                if (ed.length > 64) {
                    beginBatchEdit()
                    ed.delete(0, ed.length - 16)
                    endBatchEdit()
                }
            }
        }
    }

    // --- SurfaceHolder.Callback (zero-copy ANativeWindow lifecycle) ---

    override fun surfaceCreated(holder: SurfaceHolder) {
        val surface = holder.surface
        currentSurface = surface
        val frame = holder.surfaceFrame
        currentSurfaceWidth = frame?.width() ?: videoSurfaceView.width
        currentSurfaceHeight = frame?.height() ?: videoSurfaceView.height
        val valid = surface.isValid
        if (valid) {
            if (liveClient != null || boundSessionId != 0L) {
                applySurfaceFrameRateHint(surface, targetStreamFps)
            }
            if (boundRuntimePtr != 0L && boundSessionId != 0L) {
                safeNativeAttach(boundRuntimePtr, boundSessionId, surface, targetStreamFps)
                notifyNativeIdrRequested("surface_created")
            }
            liveClient?.onSurfaceAvailable(surface)
        }
        notifySurfaceLifecycle("created", currentSurfaceWidth, currentSurfaceHeight, valid)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val surface = holder.surface
        currentSurface = surface
        currentSurfaceWidth = width
        currentSurfaceHeight = height
        val valid = surface.isValid
        if (valid && (liveClient != null || boundSessionId != 0L)) {
            applySurfaceFrameRateHint(surface, targetStreamFps)
            if (boundRuntimePtr != 0L && boundSessionId != 0L) {
                safeNativeAttach(boundRuntimePtr, boundSessionId, surface, targetStreamFps)
                notifyNativeIdrRequested("surface_changed")
            }
            liveClient?.onSurfaceChanged(surface)
        }
        notifySurfaceLifecycle("changed", width, height, valid)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        liveClient?.onSurfaceDestroyed()
        // Detach native window while preserving boundRuntimePtr/boundSessionId so returning
        // from background or rotation seamlessly re-attaches on the next surfaceCreated().
        detachCurrentSurface(clearBinding = false)
        currentSurface = null
        currentSurfaceWidth = 0
        currentSurfaceHeight = 0
        notifySurfaceLifecycle("destroyed", 0, 0, false)
    }

    private fun applySurfaceFrameRateHint(surface: Surface, fps: Float) {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                surface.setFrameRate(
                    fps,
                    Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE,
                    Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS
                )
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                surface.setFrameRate(
                    fps,
                    Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE
                )
            }
        } catch (t: Throwable) {
            Log.w("ZeroBound", "applySurfaceFrameRateHint skipped", t)
        }
    }

    private fun safeNativeAttach(
        runtimePtr: Long,
        sessionId: Long,
        surface: Surface,
        fps: Float
    ): Int {
        return try {
            nativeAttachSurface(runtimePtr, sessionId, surface, fps)
        } catch (_: UnsatisfiedLinkError) {
            0
        }
    }

    private fun detachCurrentSurface(clearBinding: Boolean): Int {
        val runtimePtr = boundRuntimePtr
        val sessionId = boundSessionId
        if (clearBinding) {
            boundRuntimePtr = 0L
            boundSessionId = 0L
        }
        gamepadButtonMask = 0
        lastGamepadLt = 0
        lastGamepadRt = 0
        lastGamepadLx = 0
        lastGamepadLy = 0
        lastGamepadRx = 0
        lastGamepadRy = 0
        if (runtimePtr == 0L || sessionId == 0L) {
            return 0
        }
        return try {
            nativeDetachSurface(runtimePtr, sessionId)
        } catch (_: UnsatisfiedLinkError) {
            0
        }
    }

    // --- Wi-Fi Low-Latency Lock ---

    @Suppress("DEPRECATION")
    private fun acquireWifiLowLatencyLock() {
        try {
            val wifiMgr = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return
            if (wifiLowLatencyLock == null) {
                val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                } else {
                    WifiManager.WIFI_MODE_FULL_HIGH_PERF
                }
                wifiLowLatencyLock = wifiMgr.createWifiLock(mode, "ZeroBound:LowLatencyStream").apply {
                    setReferenceCounted(false)
                }
            }
            if (wifiLowLatencyLock?.isHeld == false) {
                wifiLowLatencyLock?.acquire()
            }
        } catch (t: Throwable) {
            Log.w("ZeroBound", "acquireWifiLowLatencyLock ignored", t)
        }
    }

    private fun releaseWifiLowLatencyLock() {
        try {
            if (wifiLowLatencyLock?.isHeld == true) {
                wifiLowLatencyLock?.release()
            }
        } catch (t: Throwable) {
            Log.w("ZeroBound", "releaseWifiLowLatencyLock ignored", t)
        }
    }

    // --- External Pointer Capture (FPS Relative Mouse) ---

    private fun setPointerCaptureEnabled(enabled: Boolean) {
        if (pointerCaptured == enabled || !::videoSurfaceView.isInitialized) return
        pointerCaptured = enabled
        if (enabled) {
            videoSurfaceView.isFocusable = true
            videoSurfaceView.isFocusableInTouchMode = true
            videoSurfaceView.requestFocus()
            videoSurfaceView.requestPointerCapture()
        } else {
            videoSurfaceView.releasePointerCapture()
        }
    }

    private fun handleCapturedPointerEvent(event: MotionEvent): Boolean {
        if (!pointerCaptured || boundRuntimePtr == 0L || boundSessionId == 0L) {
            return false
        }
        if (event.actionMasked == MotionEvent.ACTION_MOVE) {
            val dx = event.x.roundToInt().coerceIn(-32768, 32767)
            val dy = event.y.roundToInt().coerceIn(-32768, 32767)
            if (dx != 0 || dy != 0) {
                try {
                    nativePushRelativeMouse(boundRuntimePtr, boundSessionId, dx, dy)
                } catch (_: UnsatisfiedLinkError) {
                    // Ignored when native shared library is not loaded in host unit harness.
                }
            }
            return true
        }
        return false
    }

    // --- Physical Gamepad Bridge (XInput Normalized Y-Up Convention) ---

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        val isJoystick = (event.source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
        if (isJoystick && event.action == MotionEvent.ACTION_MOVE && boundRuntimePtr != 0L && boundSessionId != 0L) {
            lastGamepadLx = (event.getAxisValue(MotionEvent.AXIS_X) * 32767.0f).roundToInt().coerceIn(-32768, 32767)
            // Invert Android Y-down axis to XInput/ViGEm Y-up standard (doc 03 §3.1).
            lastGamepadLy = (-event.getAxisValue(MotionEvent.AXIS_Y) * 32767.0f).roundToInt().coerceIn(-32768, 32767)
            lastGamepadRx = (event.getAxisValue(MotionEvent.AXIS_Z) * 32767.0f).roundToInt().coerceIn(-32768, 32767)
            lastGamepadRy = (-event.getAxisValue(MotionEvent.AXIS_RZ) * 32767.0f).roundToInt().coerceIn(-32768, 32767)
            lastGamepadLt = (event.getAxisValue(MotionEvent.AXIS_LTRIGGER).coerceIn(0.0f, 1.0f) * 65535.0f).roundToInt()
            lastGamepadRt = (event.getAxisValue(MotionEvent.AXIS_RTRIGGER).coerceIn(0.0f, 1.0f) * 65535.0f).roundToInt()
            try {
                nativePushGamepadState(
                    boundRuntimePtr,
                    boundSessionId,
                    0,
                    gamepadButtonMask,
                    lastGamepadLt,
                    lastGamepadRt,
                    lastGamepadLx,
                    lastGamepadLy,
                    lastGamepadRx,
                    lastGamepadRy
                )
            } catch (_: UnsatisfiedLinkError) {
                // Native library loaded on target device.
            }
            return true
        }
        return super.onGenericMotionEvent(event)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val isGamepad = (event.source and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD
        if (isGamepad && boundRuntimePtr != 0L && boundSessionId != 0L) {
            val bit = mapAndroidGamepadKeyBit(event.keyCode)
            if (bit != 0) {
                gamepadButtonMask = if (event.action == KeyEvent.ACTION_DOWN) {
                    gamepadButtonMask or bit
                } else {
                    gamepadButtonMask and bit.inv()
                }
                try {
                    nativePushGamepadState(
                        boundRuntimePtr,
                        boundSessionId,
                        0,
                        gamepadButtonMask,
                        lastGamepadLt,
                        lastGamepadRt,
                        lastGamepadLx,
                        lastGamepadLy,
                        lastGamepadRx,
                        lastGamepadRy
                    )
                } catch (_: UnsatisfiedLinkError) {
                    // Native library loaded on target device.
                }
                return true
            }
        }
        return super.dispatchKeyEvent(event)
    }

    private fun mapAndroidGamepadKeyBit(keyCode: Int): Int = when (keyCode) {
        KeyEvent.KEYCODE_DPAD_UP -> 1 shl 0
        KeyEvent.KEYCODE_DPAD_DOWN -> 1 shl 1
        KeyEvent.KEYCODE_DPAD_LEFT -> 1 shl 2
        KeyEvent.KEYCODE_DPAD_RIGHT -> 1 shl 3
        KeyEvent.KEYCODE_BUTTON_START -> 1 shl 4
        KeyEvent.KEYCODE_BUTTON_SELECT -> 1 shl 5
        KeyEvent.KEYCODE_BUTTON_THUMBL -> 1 shl 6
        KeyEvent.KEYCODE_BUTTON_THUMBR -> 1 shl 7
        KeyEvent.KEYCODE_BUTTON_L1 -> 1 shl 8
        KeyEvent.KEYCODE_BUTTON_R1 -> 1 shl 9
        KeyEvent.KEYCODE_BUTTON_MODE -> 1 shl 10
        KeyEvent.KEYCODE_BUTTON_A -> 1 shl 12
        KeyEvent.KEYCODE_BUTTON_B -> 1 shl 13
        KeyEvent.KEYCODE_BUTTON_X -> 1 shl 14
        KeyEvent.KEYCODE_BUTTON_Y -> 1 shl 15
        else -> 0
    }

    // --- Rumble Feedback Bridge (External Gamepad VibratorManager + Phone Linear Actuator) ---

    @Suppress("DEPRECATION")
    private fun dispatchRumble(deviceId: Int, largeMotorU16: Int, smallMotorU16: Int) {
        val large8 = (largeMotorU16 ushr 8).coerceIn(0, 255)
        val small8 = (smallMotorU16 ushr 8).coerceIn(0, 255)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && deviceId >= 0) {
            val device = InputDevice.getDevice(deviceId)
            val devVibMgr = device?.vibratorManager
            if (devVibMgr != null && devVibMgr.vibratorIds.isNotEmpty()) {
                if (large8 == 0 && small8 == 0) {
                    devVibMgr.cancel()
                    return
                }
                val combined = CombinedVibration.startParallel()
                    .addVibrator(devVibMgr.vibratorIds[0], VibrationEffect.createOneShot(25, large8.coerceAtLeast(1)))
                if (devVibMgr.vibratorIds.size > 1) {
                    combined.addVibrator(
                        devVibMgr.vibratorIds[1],
                        VibrationEffect.createOneShot(25, small8.coerceAtLeast(1))
                    )
                }
                devVibMgr.vibrate(combined.combine())
                return
            }
        }

        val phoneVibrator: Vibrator? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            (getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager)?.defaultVibrator
        } else {
            getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
        }
        if (phoneVibrator == null || !phoneVibrator.hasVibrator()) return

        if (large8 == 0 && small8 == 0) {
            phoneVibrator.cancel()
            return
        }
        val amp = (large8 * 0.7f + small8 * 0.3f).roundToInt().coerceIn(1, 255)
        phoneVibrator.vibrate(VibrationEffect.createOneShot(25, amp))
    }

    // --- Gyroscope Aim Assist (TYPE_GYROSCOPE_UNCALIBRATED -> Relative Mouse Delta) ---

    private fun setGyroAimActive(enabled: Boolean) {
        if (gyroAimEnabled == enabled) return
        gyroAimEnabled = enabled
        gyroSubPxX = 0.0f
        gyroSubPxY = 0.0f
        val mgr = sensorManager ?: return
        val sensor = gyroSensor ?: return
        if (enabled) {
            mgr.registerListener(this, sensor, SensorManager.SENSOR_DELAY_GAME)
        } else {
            mgr.unregisterListener(this)
        }
    }

    override fun onSensorChanged(event: SensorEvent) {
        if (!gyroAimEnabled || boundRuntimePtr == 0L || boundSessionId == 0L) return
        val biasX = if (event.values.size >= 6) event.values[3] else 0.0f
        val biasY = if (event.values.size >= 6) event.values[4] else 0.0f
        val wx = event.values[0] - biasX
        val wy = event.values[1] - biasY

        val yawRate = if (abs(wy) < GYRO_DEADZONE_RAD_S) 0.0f else -wy
        val pitchRate = if (abs(wx) < GYRO_DEADZONE_RAD_S) 0.0f else -wx

        gyroSubPxX += yawRate * gyroSensitivityYaw
        gyroSubPxY += pitchRate * gyroSensitivityPitch
        val dx = gyroSubPxX.toInt()
        val dy = gyroSubPxY.toInt()
        gyroSubPxX -= dx
        gyroSubPxY -= dy

        if (dx != 0 || dy != 0) {
            try {
                nativePushRelativeMouse(boundRuntimePtr, boundSessionId, dx, dy)
            } catch (_: UnsatisfiedLinkError) {
                // Native library loaded on target device.
            }
        }
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) {
        // Sensor accuracy notifications do not require state mutation.
    }

    override fun onResume() {
        super.onResume()
        val active = streamActiveFlag || liveClient != null || boundSessionId != 0L
        if (active) {
            setVideoSurfaceVisible(true)
            setImmersiveSystemBars(true)
            val surf = currentSurface
            if (surf != null && surf.isValid) {
                applySurfaceFrameRateHint(surf, targetStreamFps)
                if (boundRuntimePtr != 0L && boundSessionId != 0L) {
                    safeNativeAttach(boundRuntimePtr, boundSessionId, surf, targetStreamFps)
                    notifyNativeIdrRequested("resume")
                }
            }
            liveClient?.onActivityResumed(surf)
            notifySurfaceLifecycle(
                "resumed",
                currentSurfaceWidth,
                currentSurfaceHeight,
                surf != null && surf.isValid
            )
        }
    }

    override fun onPause() {
        super.onPause()
        hideNativeIme()
        setPointerCaptureEnabled(false)
        setGyroAimActive(false)
        surfaceChannel?.invokeMethod("onFocusLostReleaseKeys", null)
    }

    override fun onDestroy() {
        hideNativeIme()
        val c = liveClient
        liveClient = null
        streamActiveFlag = false
        c?.stop()
        ioExecutor.shutdownNow()
        setGyroAimActive(false)
        releaseWifiLowLatencyLock()
        detachCurrentSurface(clearBinding = true)
        super.onDestroy()
    }
}
