package com.zerobound.client

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.graphics.PixelFormat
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
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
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
import android.widget.FrameLayout
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import io.flutter.embedding.android.FlutterActivity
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
 *    to NDK `AMediaCodec` (`KEY_LOW_LATENCY = 1`) via JNI for SurfaceFlinger/HWC zero-copy display.
 * 2. Top transparent [FlutterSurfaceView] (`setZOrderMediaOverlay(true)`, `PixelFormat.TRANSLUCENT`):
 *    renders purely the `alpha = 0` floating HUD, controls, and link-topology badge.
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
    private var boundRuntimePtr: Long = 0L
    private var boundSessionId: Long = 0L
    private var targetStreamFps: Float = 60.0f
    private var pointerCaptured: Boolean = false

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

    override fun getTransparencyMode(): TransparencyMode = TransparencyMode.transparent

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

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
            holder.addCallback(this@MainActivity)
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
            configureTransparentFlutterSurface(existingFlutterHost)
            rootFrame.addView(existingFlutterHost)
        }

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
                window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                setImmersiveSystemBars(true)
                if (::rootFrame.isInitialized) {
                    rootFrame.setBackgroundColor(android.graphics.Color.BLACK)
                }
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
                                if (s.isValid) applySurfaceFrameRateHint(s, targetStreamFps)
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
                            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                            setImmersiveSystemBars(false)
                            videoRightInsetPx = 0
                            videoBottomInsetPx = 0
                            if (::rootFrame.isInitialized) {
                                rootFrame.setBackgroundColor(0xFFF5F6FA.toInt())
                            }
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
                pendingMicEnableAfterGrant = false
                ioExecutor.execute { c?.stop() }
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                setImmersiveSystemBars(false)
                videoRightInsetPx = 0
                videoBottomInsetPx = 0
                if (::rootFrame.isInitialized) {
                    rootFrame.setBackgroundColor(0xFFF5F6FA.toInt())
                }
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

                val surface = currentSurface
                if (surface != null && surface.isValid && boundRuntimePtr != 0L && boundSessionId != 0L) {
                    applySurfaceFrameRateHint(surface, targetStreamFps)
                    val status = safeNativeAttach(boundRuntimePtr, boundSessionId, surface, targetStreamFps)
                    result.success(status)
                } else {
                    result.success(0)
                }
            }

            "detachNativeSurface" -> {
                val status = detachCurrentSurface()
                setPointerCaptureEnabled(false)
                setGyroAimActive(false)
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
                if (active) {
                    acquireWifiLowLatencyLock()
                } else {
                    releaseWifiLowLatencyLock()
                }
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

    // --- SurfaceHolder.Callback (zero-copy ANativeWindow lifecycle) ---

    override fun surfaceCreated(holder: SurfaceHolder) {
        val surface = holder.surface
        currentSurface = surface
        if (surface.isValid) {
            if (liveClient != null || boundSessionId != 0L) {
                applySurfaceFrameRateHint(surface, targetStreamFps)
            }
            if (boundRuntimePtr != 0L && boundSessionId != 0L) {
                safeNativeAttach(boundRuntimePtr, boundSessionId, surface, targetStreamFps)
            }
            liveClient?.onSurfaceAvailable(surface)
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        val surface = holder.surface
        currentSurface = surface
        if (surface.isValid && (liveClient != null || boundSessionId != 0L)) {
            applySurfaceFrameRateHint(surface, targetStreamFps)
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        liveClient?.onSurfaceDestroyed()
        detachCurrentSurface()
        currentSurface = null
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

    private fun detachCurrentSurface(): Int {
        val runtimePtr = boundRuntimePtr
        val sessionId = boundSessionId
        boundRuntimePtr = 0L
        boundSessionId = 0L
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

    override fun onPause() {
        super.onPause()
        setPointerCaptureEnabled(false)
        setGyroAimActive(false)
        surfaceChannel?.invokeMethod("onFocusLostReleaseKeys", null)
    }

    override fun onDestroy() {
        val c = liveClient
        liveClient = null
        c?.stop()
        ioExecutor.shutdownNow()
        setGyroAimActive(false)
        releaseWifiLowLatencyLock()
        detachCurrentSurface()
        super.onDestroy()
    }
}
