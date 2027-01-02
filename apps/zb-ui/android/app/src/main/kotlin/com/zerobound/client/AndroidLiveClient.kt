package com.zerobound.client

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.MediaRecorder
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.DataInputStream
import java.io.EOFException
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Zero-copy Android ZBH2 hardware H.264/HEVC video + 48kHz PCM16 audio/mic client.
 *
 * Renders decoded video directly from async `MediaCodec` (`KEY_LOW_LATENCY = 1` on API 30+,
 * with graceful fallback across OEM ROMs) onto the native `SurfaceView`'s `Surface`
 * (`ANativeWindow`) with zero CPU pixel readback.
 */
class AndroidLiveClient(
    private val host: String,
    private val port: Int,
    private val pin6: String,
    private val requestedWidth: Int,
    private val targetFps: Int,
    private val quality: Int,
    remoteAudioInit: Boolean,
    private val surfaceProvider: () -> Surface?,
    private val onResolutionChanged: (Int, Int) -> Unit,
    private val onMetrics: (fps: Double, bitrateKbps: Int, rttMs: Double, remoteW: Int, remoteH: Int) -> Unit,
    private val onAudioStatus: (Map<String, Any>) -> Unit,
    private val onDisconnected: (String?) -> Unit,
    private val onIdrRequested: (String) -> Unit = {},
    private val onPrivacyStatus: (mode: Int, style: Int, reason: Int) -> Unit = { _, _, _ -> }
) {
    companion object {
        private const val TAG = "ZB-AndroidLive"
        private const val INPUT_KEY_HID = 4
        private const val INPUT_REQUEST_IDR = 7
        private const val INPUT_UNICODE_CHAR = 12
        private const val WATCHDOG_INITIAL_MS = 1200L
        private const val WATCHDOG_MAX_MS = 5000L
    }

    data class ConnectResult(
        val ok: Boolean,
        val width: Int = 1920,
        val height: Int = 1080,
        val rttMs: Double = 1.0,
        val error: String? = null
    )

    private data class ParsedAu(
        val isHevc: Boolean,
        val vps: ByteArray?,
        val sps: ByteArray?,
        val pps: ByteArray?,
        val isIdr: Boolean,
        val hasVclSlice: Boolean
    )

    private val running = AtomicBoolean(false)
    private val stopped = AtomicBoolean(false)
    private val remoteAudioEnabled = AtomicBoolean(remoteAudioInit)
    private val micEnabled = AtomicBoolean(false)
    private val viewOnlyMode = AtomicBoolean(false)

    private var socket: Socket? = null
    private val txQueue = LinkedBlockingQueue<ByteArray>(512)
    private var rxThread: Thread? = null
    private var txThread: Thread? = null
    private var micThread: Thread? = null
    private var watchdogThread: Thread? = null

    private var codecCallbackThread: HandlerThread? = null
    private var codecCallbackHandler: Handler? = null
    private val freeInputIndices = ArrayBlockingQueue<Int>(64)
    private val pendingOutputIndex = AtomicInteger(-1)
    private val codecGeneration = AtomicLong(0L)
    private val codecFaulted = AtomicBoolean(false)

    private var codec: MediaCodec? = null
    private var isHevcStream: Boolean = false
    private var configuredVps: ByteArray? = null
    private var configuredSps: ByteArray? = null
    private var configuredPps: ByteArray? = null
    private var configuredMaxInputBytes: Int = 0
    @Volatile
    private var configuredSurface: Surface? = null
    private var codecConfigured = false
    private var waitingForIdr = true

    // Cached initial IDR AU if received while Surface is mid-creation or rotating.
    private var pendingIdrAu: ByteArray? = null
    private var pendingIdrPtsUs: Long = 0L
    private val pendingIdrReplayRequested = AtomicBoolean(false)
    private val watchdogWakeLock = ReentrantLock()
    private val watchdogWakeCond = watchdogWakeLock.newCondition()

    private var audioTrack: AudioTrack? = null

    @Volatile
    var remoteWidth: Int = 1920
        private set

    @Volatile
    var remoteHeight: Int = 1080
        private set

    private val decodedFramesWindow = AtomicInteger(0)
    private val totalRenderedFrames = AtomicLong(0L)
    private val rxVideoFrames = AtomicLong(0L)
    private val lastRenderedMs = AtomicLong(0L)
    private val lastWatchdogArmMs = AtomicLong(0L)
    private val lastIdrRequestMs = AtomicLong(0L)
    private var rxBytesWindow = 0L
    private var windowStartNs = System.nanoTime()
    private var initialRttMs = 1.0

    fun connectAndStart(): ConnectResult {
        val startNs = System.nanoTime()
        val sock = Socket()
        try {
            sock.tcpNoDelay = true
            sock.receiveBufferSize = 2 * 1024 * 1024
            sock.sendBufferSize = 512 * 1024
            sock.connect(InetSocketAddress(host, port), 5000)
            sock.soTimeout = 5000

            val cleanPin = if (pin6.length == 6) pin6 else "000000"
            val hello = "ZBH2$cleanPin".toByteArray(Charsets.US_ASCII)
            val out = sock.getOutputStream()
            out.write(hello)
            out.flush()

            val din = DataInputStream(BufferedInputStream(sock.getInputStream(), 256 * 1024))
            val reply = ByteArray(8)
            din.readFully(reply)
            val rttMs = ((System.nanoTime() - startNs) / 1_000_000.0).coerceIn(0.4, 250.0)
            initialRttMs = rttMs

            if (reply[0] == 0x5A.toByte() && reply[1] == 0x42.toByte() &&
                reply[2] == 0x50.toByte() && reply[3] == 0x4D.toByte()
            ) {
                sock.close()
                return ConnectResult(
                    ok = false,
                    error = "Mac 被控端尚未开启「录屏与系统录音」权限，请在被控端授权后重试"
                )
            }
            if (reply[0] != 0x5A.toByte() || reply[1] != 0x42.toByte() ||
                reply[2] != 0x4F.toByte() || reply[3] != 0x4B.toByte()
            ) {
                sock.close()
                return ConnectResult(ok = false, error = "配对验证码校验失败或被控端拒绝连接")
            }

            val bb = ByteBuffer.wrap(reply).order(ByteOrder.LITTLE_ENDIAN)
            remoteWidth = bb.getShort(4).toInt() and 0xFFFF
            remoteHeight = bb.getShort(6).toInt() and 0xFFFF
            if (remoteWidth < 64) remoteWidth = 1920
            if (remoteHeight < 64) remoteHeight = 1080
            onResolutionChanged(remoteWidth, remoteHeight)

            // Switch to blocking read without short timeout for active stream.
            sock.soTimeout = 0
            socket = sock
            running.set(true)
            val nowMs = SystemClock.elapsedRealtime()
            lastWatchdogArmMs.set(nowMs)
            lastRenderedMs.set(0L)
            totalRenderedFrames.set(0L)
            rxVideoFrames.set(0L)

            ensureCodecCallbackThread()
            startTxThread(out)
            // Apply initial stream preferences and request immediate IDR keyframe.
            if (requestedWidth > 0) {
                sendInput(5, requestedWidth, targetFps)
            } else {
                sendInput(5, remoteWidth, targetFps)
            }
            sendInput(6, quality, 0)
            sendInput(9, if (remoteAudioEnabled.get()) 1 else 0, 0)
            requestIdr("connect", force = true)

            startRxThread(din)
            startWatchdogThread()
            return ConnectResult(ok = true, width = remoteWidth, height = remoteHeight, rttMs = rttMs)
        } catch (e: Exception) {
            try {
                sock.close()
            } catch (_: Exception) {
            }
            return ConnectResult(ok = false, error = "连接远端失败: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    fun sendInput(kind: Int, a: Int, b: Int) {
        if (!running.get()) return
        if (viewOnlyMode.get() && (kind == 1 || kind == 2 || kind == 3 || kind == 4 || kind == INPUT_UNICODE_CHAR)) {
            return
        }
        val pkt = ByteArray(10)
        pkt[0] = 0x03
        pkt[1] = kind.toByte()
        ByteBuffer.wrap(pkt).order(ByteOrder.LITTLE_ENDIAN).apply {
            putInt(2, a)
            putInt(6, b)
        }
        if (kind == 1 && txQueue.size > 16) {
            // Drop stale mouse moves under congestion while never dropping clicks/keys/text.
            return
        }
        txQueue.offer(pkt)
    }

    /** Sends a lightweight 10-byte `0x05` keepalive frame to feed Host's 5s privacy watchdog. */
    fun sendPing() {
        if (!running.get()) return
        val pkt = ByteArray(10)
        pkt[0] = 0x05
        txQueue.offer(pkt)
    }

    /** Sends `FRAME_TYPE_PRIVACY_CONFIG (0x09)` payload (style, UTF-8 caption, optional image). */
    fun sendPrivacyConfig(payload: ByteArray) {
        if (!running.get() || payload.isEmpty() || payload.size > (2 * 1024 * 1024 + 512)) return
        val frame = ByteArray(10 + payload.size)
        frame[0] = 0x09
        ByteBuffer.wrap(frame, 0, 10).order(ByteOrder.LITTLE_ENDIAN).putInt(6, payload.size)
        System.arraycopy(payload, 0, frame, 10, payload.size)
        txQueue.offer(frame)
    }

    /**
     * Sends a committed Unicode string (Chinese, full-width punctuation, ASCII, emoji) to the
     * remote host using backward-compatible 10-byte `kind == 12` (`INPUT_UNICODE_CHAR`) packets,
     * mapping newline/tab to universal HID key events.
     */
    fun sendUnicodeText(text: String) {
        if (!running.get() || viewOnlyMode.get() || text.isEmpty()) return
        var i = 0
        while (i < text.length) {
            val cp = Character.codePointAt(text, i)
            i += Character.charCount(cp)
            when (cp) {
                '\n'.code -> {
                    sendInput(INPUT_KEY_HID, 0x28, 1)
                    sendInput(INPUT_KEY_HID, 0x28, 0)
                }
                '\r'.code -> {
                    // Ignore CR; LF emits Enter.
                }
                '\t'.code -> {
                    sendInput(INPUT_KEY_HID, 0x2B, 1)
                    sendInput(INPUT_KEY_HID, 0x2B, 0)
                }
                else -> {
                    sendInput(INPUT_UNICODE_CHAR, cp, 0)
                }
            }
        }
    }

    fun requestIdr(reason: String, force: Boolean = false) {
        if (!running.get()) return
        val nowMs = SystemClock.elapsedRealtime()
        val prev = lastIdrRequestMs.get()
        if (!force && (nowMs - prev) < 180L) {
            return
        }
        lastIdrRequestMs.set(nowMs)
        sendInput(INPUT_REQUEST_IDR, 0, 0)
        try {
            onIdrRequested(reason)
        } catch (_: Throwable) {
        }
    }

    fun setViewOnly(enabled: Boolean) {
        viewOnlyMode.set(enabled)
        if (enabled && micEnabled.get()) {
            setAudioConfig(remoteAudioEnabled.get(), false, hasMicPermission = false)
        }
    }

    fun setAudioConfig(remoteAudio: Boolean, mic: Boolean, hasMicPermission: Boolean) {
        remoteAudioEnabled.set(remoteAudio)
        val effMic = mic && !viewOnlyMode.get()
        if (!remoteAudio) {
            stopAudioTrack()
        }
        if (effMic && !hasMicPermission) {
            micEnabled.set(false)
            stopMicCapture()
            sendInput(9, if (remoteAudio) 1 else 0, 0)
            onAudioStatus(
                mapOf(
                    "micPermissionDenied" to true,
                    "error" to "请授予 ZeroBound 麦克风权限后再开启语音传音"
                )
            )
            return
        }
        micEnabled.set(effMic)
        sendInput(9, if (remoteAudio) 1 else 0, if (effMic) 1 else 0)
        if (effMic) {
            startMicCapture()
        } else {
            stopMicCapture()
        }
    }

    fun onSurfaceAvailable(surface: Surface) {
        if (!running.get() || !surface.isValid) return
        lastWatchdogArmMs.set(SystemClock.elapsedRealtime())
        var needIdr = true
        var shouldReplayCachedIdr = false

        synchronized(this) {
            val mc = codec
            if (codecConfigured && mc != null) {
                if (configuredSurface === surface) {
                    needIdr = totalRenderedFrames.get() == 0L
                } else {
                    // Try seamless output surface swap first (API 23+); recreate cleanly on failure.
                    val swapped = try {
                        mc.setOutputSurface(surface)
                        configuredSurface = surface
                        true
                    } catch (e: Exception) {
                        Log.w(TAG, "setOutputSurface failed, reconfiguring decoder: ${e.message}")
                        false
                    }
                    if (!swapped) {
                        releaseCodecLocked(clearParameterSets = false)
                        tryConfigureFromCachedLocked(surface)
                    }
                    shouldReplayCachedIdr = pendingIdrAu != null
                }
            } else {
                if (tryConfigureFromCachedLocked(surface)) {
                    shouldReplayCachedIdr = pendingIdrAu != null
                }
            }
        }

        if (shouldReplayCachedIdr) {
            pendingIdrReplayRequested.set(true)
            watchdogWakeLock.withLock {
                watchdogWakeCond.signalAll()
            }
        }
        if (needIdr) {
            requestIdr("surface_created", force = true)
        }
    }

    fun onSurfaceChanged(surface: Surface) {
        if (!running.get() || !surface.isValid) return
        val needsRebind = synchronized(this) {
            !codecConfigured || configuredSurface !== surface
        }
        if (needsRebind) {
            onSurfaceAvailable(surface)
        } else if (totalRenderedFrames.get() == 0L) {
            requestIdr("surface_changed")
        }
    }

    fun onSurfaceDestroyed() {
        synchronized(this) {
            // Detach MediaCodec from the dying Surface immediately to avoid BufferQueue abandoned,
            // while keeping cached VPS/SPS/PPS for instant recovery on next surfaceCreated.
            releaseCodecLocked(clearParameterSets = false)
        }
    }

    fun onActivityResumed(surface: Surface?) {
        if (!running.get()) return
        lastWatchdogArmMs.set(SystemClock.elapsedRealtime())
        if (surface != null && surface.isValid) {
            onSurfaceAvailable(surface)
        }
        requestIdr("resume", force = true)
    }

    fun stop() {
        if (!stopped.compareAndSet(false, true)) return
        running.set(false)
        stopMicCapture()
        try {
            socket?.close()
        } catch (_: Exception) {
        }
        socket = null
        watchdogThread?.interrupt()
        watchdogThread = null
        txThread?.interrupt()
        rxThread?.interrupt()
        synchronized(this) {
            releaseCodecLocked(clearParameterSets = true)
            pendingIdrAu = null
        }
        stopCodecCallbackThread()
        stopAudioTrack()
    }

    private fun ensureCodecCallbackThread() {
        if (codecCallbackThread != null) return
        val ht = HandlerThread("ZB-Android-Codec", Process.THREAD_PRIORITY_URGENT_DISPLAY)
        ht.start()
        codecCallbackThread = ht
        codecCallbackHandler = Handler(ht.looper)
    }

    private fun stopCodecCallbackThread() {
        val ht = codecCallbackThread
        codecCallbackThread = null
        codecCallbackHandler = null
        try {
            ht?.quitSafely()
        } catch (_: Exception) {
        }
    }

    private fun startWatchdogThread() {
        watchdogThread = Thread({
            var backoffMs = WATCHDOG_INITIAL_MS
            var lastRenderedSeen = 0L
            var lastRxSeen = 0L
            try {
                while (running.get()) {
                    watchdogWakeLock.withLock {
                        if (!pendingIdrReplayRequested.get()) {
                            watchdogWakeCond.await(400L, TimeUnit.MILLISECONDS)
                        }
                    }
                    if (!running.get()) break
                    if (pendingIdrReplayRequested.getAndSet(false)) {
                        var replayAu: ByteArray? = null
                        var replayPts = 0L
                        synchronized(this) {
                            replayAu = pendingIdrAu
                            replayPts = pendingIdrPtsUs
                        }
                        val au = replayAu
                        if (au != null) {
                            decodeAccessUnit(au, replayPts)
                        }
                    }
                    val nowMs = SystemClock.elapsedRealtime()
                    val rendered = totalRenderedFrames.get()
                    val rxFrames = rxVideoFrames.get()

                    if (rendered != lastRenderedSeen) {
                        lastRenderedSeen = rendered
                        lastRxSeen = rxFrames
                        backoffMs = WATCHDOG_INITIAL_MS
                        continue
                    }

                    val refMs = maxOf(lastRenderedMs.get(), lastWatchdogArmMs.get())
                    val stalledMs = nowMs - refMs
                    val stalledOnFirstFrame = rendered == 0L && stalledMs >= backoffMs
                    val stalledMidStream = rendered > 0L && rxFrames > lastRxSeen && stalledMs >= backoffMs

                    if (stalledOnFirstFrame || stalledMidStream) {
                        lastRxSeen = rxFrames
                        lastWatchdogArmMs.set(nowMs)
                        val surface = surfaceProvider()
                        if (surface != null && surface.isValid) {
                            synchronized(this) {
                                if (!codecConfigured || configuredSurface !== surface || codecFaulted.get()) {
                                    releaseCodecLocked(clearParameterSets = false)
                                    tryConfigureFromCachedLocked(surface)
                                }
                            }
                        }
                        Log.w(
                            TAG,
                            "0-frame watchdog firing (rendered=$rendered rx=$rxFrames stalled=${stalledMs}ms), requesting IDR"
                        )
                        requestIdr("zero_frame_watchdog", force = true)
                        backoffMs = (backoffMs * 2L).coerceAtMost(WATCHDOG_MAX_MS)
                    }
                }
            } catch (_: InterruptedException) {
            } catch (_: Exception) {
            }
        }, "ZB-Android-Watchdog").apply {
            isDaemon = true
            start()
        }
    }

    private fun startTxThread(out: OutputStream) {
        txThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
            try {
                while (running.get()) {
                    val pkt = txQueue.poll(100, TimeUnit.MILLISECONDS) ?: continue
                    out.write(pkt)
                    // Coalesce burst packets (including multi-char Unicode commits) before flushing.
                    while (true) {
                        val more = txQueue.poll() ?: break
                        out.write(more)
                    }
                    out.flush()
                }
            } catch (_: InterruptedException) {
            } catch (_: Exception) {
            }
        }, "ZB-Android-TX").apply {
            isDaemon = true
            start()
        }
    }

    private fun startRxThread(din: DataInputStream) {
        rxThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
            val hdr = ByteArray(13)
            val hdrBuf = ByteBuffer.wrap(hdr).order(ByteOrder.LITTLE_ENDIAN)
            var disconnectReason: String? = null
            try {
                while (running.get()) {
                    din.readFully(hdr)
                    val ftype = hdr[0].toInt() and 0xFF
                    val frameLen = hdrBuf.getInt(1)
                    val ptsUs = hdrBuf.getLong(5)
                    if (frameLen < 0 || frameLen > 34 * 1024 * 1024) {
                        disconnectReason = "无效数据帧长度 ($frameLen)"
                        break
                    }
                    rxBytesWindow += (13 + frameLen)
                    when (ftype) {
                        0x02 -> {
                            val payload = ByteArray(frameLen)
                            din.readFully(payload)
                            rxVideoFrames.incrementAndGet()
                            decodeAccessUnit(payload, ptsUs)
                        }
                        0x07 -> {
                            val payload = ByteArray(frameLen)
                            din.readFully(payload)
                            handleAudioDownPayload(payload)
                        }
                        0x0A -> {
                            val payload = ByteArray(frameLen)
                            din.readFully(payload)
                            if (payload.size >= 4) {
                                onPrivacyStatus(
                                    payload[0].toInt() and 0xFF,
                                    payload[1].toInt() and 0xFF,
                                    payload[3].toInt() and 0xFF
                                )
                            }
                        }
                        else -> {
                            // Safely skip clipboard/control/file frames without breaking framing.
                            skipFully(din, frameLen)
                        }
                    }
                    maybePublishMetrics()
                }
            } catch (_: EOFException) {
                if (running.get()) disconnectReason = "远端主机已断开连接"
            } catch (e: Exception) {
                if (running.get()) disconnectReason = "连接中断: ${e.message ?: e.javaClass.simpleName}"
            } finally {
                val notify = running.getAndSet(false)
                watchdogThread?.interrupt()
                stopMicCapture()
                synchronized(this) {
                    releaseCodecLocked(clearParameterSets = true)
                    pendingIdrAu = null
                }
                stopCodecCallbackThread()
                stopAudioTrack()
                if (notify) {
                    onDisconnected(disconnectReason)
                }
            }
        }, "ZB-Android-RX").apply {
            isDaemon = true
            start()
        }
    }

    private fun skipFully(din: DataInputStream, count: Int) {
        var rem = count
        val scratch = ByteArray(minOf(count, 8192))
        while (rem > 0) {
            val chunk = minOf(rem, scratch.size)
            din.readFully(scratch, 0, chunk)
            rem -= chunk
        }
    }

    private fun decodeAccessUnit(au: ByteArray, ptsUs: Long) {
        val parsed = parseAnnexBAu(au, isHevcStream)

        // Always update cached parameter sets & pending IDR BEFORE checking Surface validity,
        // so frames arriving during portrait->landscape rotation or SurfaceView creation are never lost.
        var needResolutionIdr = false
        val surface = surfaceProvider()

        synchronized(this) {
            if (parsed.isHevc != isHevcStream && (parsed.vps != null || parsed.sps != null)) {
                isHevcStream = parsed.isHevc
                configuredVps = null
                configuredSps = null
                configuredPps = null
                releaseCodecLocked(clearParameterSets = false)
            }

            val vpsChanged = parsed.vps != null && (configuredVps == null || !parsed.vps.contentEquals(configuredVps))
            val spsChanged = parsed.sps != null && (configuredSps == null || !parsed.sps.contentEquals(configuredSps))
            val ppsChanged = parsed.pps != null && (configuredPps == null || !parsed.pps.contentEquals(configuredPps))

            if (parsed.vps != null) configuredVps = parsed.vps
            if (parsed.sps != null) configuredSps = parsed.sps
            if (parsed.pps != null) configuredPps = parsed.pps

            if (parsed.isIdr) {
                pendingIdrAu = au.copyOf()
                pendingIdrPtsUs = ptsUs
            }

            if (surface == null || !surface.isValid) {
                return
            }

            val faulted = codecFaulted.getAndSet(false)
            val paramChanged = vpsChanged || spsChanged || ppsChanged
            val needLargerInput = codecConfigured && au.size > configuredMaxInputBytes && configuredMaxInputBytes > 0

            if (!codecConfigured || configuredSurface !== surface || paramChanged || faulted || needLargerInput) {
                if (!tryConfigureFromCachedLocked(surface, minInputBytes = au.size)) {
                    needResolutionIdr = true
                } else if (paramChanged && !parsed.isIdr) {
                    needResolutionIdr = true
                }
            }

            // Parameter-set-only AU (no VCL slice): already applied to csd-0/csd-1; wait for IDR slice.
            if (!parsed.hasVclSlice) {
                return
            }

            // Never feed non-IDR P-frames as the first frame into a fresh/reconfigured MediaCodec.
            if (waitingForIdr && !parsed.isIdr) {
                return
            }

            val mc = codec ?: return
            val submitBytes = if (parsed.isIdr && parsed.sps == null) {
                prependCachedParameterSets(au)
            } else {
                au
            }

            val waitMs = if (parsed.isIdr) 120L else 12L
            val inIdx = try {
                freeInputIndices.poll(waitMs, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                null
            }

            if (inIdx == null || inIdx < 0) {
                if (parsed.isIdr) {
                    Log.w(TAG, "Timed out waiting for MediaCodec input buffer on IDR; requesting fresh IDR")
                    needResolutionIdr = true
                }
                return
            }

            try {
                val inBuf = mc.getInputBuffer(inIdx)
                if (inBuf == null) {
                    freeInputIndices.offer(inIdx)
                    return
                }
                inBuf.clear()
                if (inBuf.capacity() < submitBytes.size) {
                    // Input buffer too small for oversized 2K/4K IDR -> recreate with larger capacity.
                    Log.w(TAG, "Input buffer capacity (${inBuf.capacity()}) < AU (${submitBytes.size}); reconfiguring")
                    releaseCodecLocked(clearParameterSets = false)
                    tryConfigureFromCachedLocked(surface, minInputBytes = submitBytes.size)
                    needResolutionIdr = true
                } else {
                    inBuf.put(submitBytes)
                    val flags = if (parsed.isIdr) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                    mc.queueInputBuffer(inIdx, 0, submitBytes.size, ptsUs, flags)
                    if (parsed.isIdr) {
                        waitingForIdr = false
                        pendingIdrAu = null
                    }
                }
            } catch (e: Exception) {
                Log.w(TAG, "MediaCodec queueInputBuffer failed: ${e.message}")
                releaseCodecLocked(clearParameterSets = false)
                needResolutionIdr = true
            }
        }

        if (needResolutionIdr) {
            requestIdr("codec_recovery")
        }
    }

    private fun prependCachedParameterSets(au: ByteArray): ByteArray {
        val vps = if (isHevcStream) configuredVps else null
        val sps = configuredSps
        val pps = configuredPps
        val extra = (vps?.size ?: 0) + (sps?.size ?: 0) + (pps?.size ?: 0)
        if (extra == 0) return au
        val out = ByteArray(extra + au.size)
        var pos = 0
        if (vps != null) {
            System.arraycopy(vps, 0, out, pos, vps.size)
            pos += vps.size
        }
        if (sps != null) {
            System.arraycopy(sps, 0, out, pos, sps.size)
            pos += sps.size
        }
        if (pps != null) {
            System.arraycopy(pps, 0, out, pos, pps.size)
            pos += pps.size
        }
        System.arraycopy(au, 0, out, pos, au.size)
        return out
    }

    private fun tryConfigureFromCachedLocked(surface: Surface, minInputBytes: Int = 0): Boolean {
        val sps = configuredSps ?: return false
        val pps = configuredPps ?: return false
        val vps = configuredVps
        if (isHevcStream && vps == null) return false
        return reconfigureCodecLocked(surface, vps, sps, pps, minInputBytes)
    }

    private fun readCodedDimension(fmt: MediaFormat, maxKey: String, minKey: String, fallbackKey: String): Int {
        return try {
            if (fmt.containsKey(maxKey) && fmt.containsKey(minKey)) {
                fmt.getInteger(maxKey) - fmt.getInteger(minKey) + 1
            } else if (fmt.containsKey(fallbackKey)) {
                fmt.getInteger(fallbackKey)
            } else {
                0
            }
        } catch (_: Exception) {
            0
        }
    }

    private data class CodecConfigTier(
        val label: String,
        val lowLatency: Boolean,
        val priority: Boolean,
        val operatingRate: Boolean
    )

    private fun reconfigureCodecLocked(
        surface: Surface,
        vps: ByteArray?,
        sps: ByteArray,
        pps: ByteArray,
        minInputBytes: Int = 0
    ): Boolean {
        releaseCodecLocked(clearParameterSets = false)
        if (!surface.isValid) return false
        ensureCodecCallbackThread()

        val mime = if (isHevcStream) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val w = remoteWidth.coerceAtLeast(320)
        val h = remoteHeight.coerceAtLeast(240)
        val desiredMaxInput = maxOf(
            2 * 1024 * 1024,
            minInputBytes + 256 * 1024,
            (w * h).coerceAtMost(8 * 1024 * 1024)
        ).coerceAtMost(12 * 1024 * 1024)

        val tiers = listOf(
            CodecConfigTier("low_latency+priority+op_rate", true, true, true),
            CodecConfigTier("low_latency+priority", true, true, false),
            CodecConfigTier("priority_only", false, true, false),
            CodecConfigTier("baseline_hw_surface", false, false, false)
        )

        for (tier in tiers) {
            var mc: MediaCodec? = null
            try {
                mc = MediaCodec.createDecoderByType(mime)
                val fmt = MediaFormat.createVideoFormat(mime, w, h)
                fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, desiredMaxInput)
                if (isHevcStream) {
                    val vpsBytes = vps ?: ByteArray(0)
                    val csd0 = ByteArray(vpsBytes.size + sps.size + pps.size)
                    var pos = 0
                    System.arraycopy(vpsBytes, 0, csd0, pos, vpsBytes.size)
                    pos += vpsBytes.size
                    System.arraycopy(sps, 0, csd0, pos, sps.size)
                    pos += sps.size
                    System.arraycopy(pps, 0, csd0, pos, pps.size)
                    fmt.setByteBuffer("csd-0", ByteBuffer.wrap(csd0))
                } else {
                    fmt.setByteBuffer("csd-0", ByteBuffer.wrap(sps))
                    fmt.setByteBuffer("csd-1", ByteBuffer.wrap(pps))
                }
                if (tier.lowLatency && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
                if (tier.priority) {
                    fmt.setInteger(MediaFormat.KEY_PRIORITY, 0)
                }
                if (tier.operatingRate) {
                    fmt.setInteger(MediaFormat.KEY_OPERATING_RATE, targetFps.coerceIn(60, 240))
                }

                val gen = codecGeneration.incrementAndGet()
                freeInputIndices.clear()
                pendingOutputIndex.set(-1)
                codecFaulted.set(false)

                mc.setCallback(buildCodecCallback(gen), codecCallbackHandler)
                mc.configure(fmt, surface, null, 0)
                mc.start()

                codec = mc
                configuredSurface = surface
                configuredMaxInputBytes = desiredMaxInput
                codecConfigured = true
                waitingForIdr = true
                Log.i(TAG, "MediaCodec started ($mime ${w}x$h tier=${tier.label})")
                return true
            } catch (e: Exception) {
                Log.w(TAG, "MediaCodec configure/start failed on tier=${tier.label}: ${e.message}")
                try {
                    mc?.stop()
                } catch (_: Exception) {
                }
                try {
                    mc?.release()
                } catch (_: Exception) {
                }
            }
        }
        return false
    }

    private fun buildCodecCallback(gen: Long): MediaCodec.Callback {
        return object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(mc: MediaCodec, index: Int) {
                if (codecGeneration.get() != gen || index < 0) return
                freeInputIndices.offer(index)
            }

            override fun onOutputBufferAvailable(
                mc: MediaCodec,
                index: Int,
                info: MediaCodec.BufferInfo
            ) {
                if (codecGeneration.get() != gen || index < 0) {
                    try {
                        mc.releaseOutputBuffer(index, false)
                    } catch (_: Exception) {
                    }
                    return
                }
                // Never accumulate > 1 output frame: drop any previous unrendered index immediately.
                val stale = pendingOutputIndex.getAndSet(index)
                if (stale >= 0) {
                    try {
                        mc.releaseOutputBuffer(stale, false)
                    } catch (_: Exception) {
                    }
                }
                val renderIdx = pendingOutputIndex.getAndSet(-1)
                if (renderIdx >= 0) {
                    val isCodecConfig = (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                    val surf = configuredSurface
                    val canRender = !isCodecConfig && info.size > 0 && surf != null && surf.isValid
                    try {
                        // Zero-copy render directly to SurfaceView's ANativeWindow.
                        mc.releaseOutputBuffer(renderIdx, canRender)
                        if (canRender) {
                            decodedFramesWindow.incrementAndGet()
                            totalRenderedFrames.incrementAndGet()
                            lastRenderedMs.set(SystemClock.elapsedRealtime())
                        }
                    } catch (e: Exception) {
                        Log.w(TAG, "releaseOutputBuffer failed: ${e.message}")
                        codecFaulted.set(true)
                        requestIdr("render_error")
                    }
                }
            }

            override fun onError(mc: MediaCodec, e: MediaCodec.CodecException) {
                if (codecGeneration.get() != gen) return
                Log.w(TAG, "MediaCodec async error (recoverable=${e.isRecoverable}): ${e.message}")
                codecFaulted.set(true)
                requestIdr("codec_error", force = true)
            }

            override fun onOutputFormatChanged(mc: MediaCodec, format: MediaFormat) {
                if (codecGeneration.get() != gen) return
                val w = readCodedDimension(format, "crop-right", "crop-left", MediaFormat.KEY_WIDTH)
                val h = readCodedDimension(format, "crop-bottom", "crop-top", MediaFormat.KEY_HEIGHT)
                if (w >= 64 && h >= 64 && (w != remoteWidth || h != remoteHeight)) {
                    remoteWidth = w
                    remoteHeight = h
                    onResolutionChanged(w, h)
                }
            }
        }
    }

    private fun releaseCodecLocked(clearParameterSets: Boolean) {
        codecGeneration.incrementAndGet()
        codecConfigured = false
        configuredSurface = null
        configuredMaxInputBytes = 0
        waitingForIdr = true
        freeInputIndices.clear()
        pendingOutputIndex.set(-1)
        if (clearParameterSets) {
            configuredVps = null
            configuredSps = null
            configuredPps = null
        }
        val mc = codec
        codec = null
        if (mc != null) {
            try {
                mc.stop()
            } catch (_: Exception) {
            }
            try {
                mc.release()
            } catch (_: Exception) {
            }
        }
    }

    private fun parseAnnexBAu(au: ByteArray, currentlyHevc: Boolean): ParsedAu {
        var hevc = currentlyHevc
        var vps: ByteArray? = null
        var sps: ByteArray? = null
        var pps: ByteArray? = null
        var isIdr = false
        var hasVcl = false

        val n = au.size
        var i = 0
        while (i + 3 < n) {
            val scLen = startCodeLen(au, i)
            if (scLen == 0) {
                i++
                continue
            }
            val nalStart = i + scLen
            if (nalStart >= n) break
            var next = nalStart + 1
            while (next + 2 < n && startCodeLen(au, next) == 0) {
                next++
            }
            val nalEnd = if (next + 2 < n && startCodeLen(au, next) > 0) next else n
            val nalLen = nalEnd - nalStart
            if (nalLen > 0) {
                val b0 = au[nalStart].toInt() and 0xFF
                val hevcType = (b0 ushr 1) and 0x3F
                val avcType = b0 and 0x1F

                // Detect HEVC unambiguously when VPS (32) appears (b0=0x40 => avcType=0, invalid in H.264).
                if (!hevc && nalLen >= 2 && (b0 and 0x80) == 0 && hevcType == 32 && avcType == 0) {
                    hevc = true
                }

                if (hevc) {
                    when (hevcType) {
                        32 -> vps = wrapAnnexBNal(au, nalStart, nalLen)
                        33 -> sps = wrapAnnexBNal(au, nalStart, nalLen)
                        34 -> pps = wrapAnnexBNal(au, nalStart, nalLen)
                        19, 20, 21 -> {
                            isIdr = true
                            hasVcl = true
                        }
                        in 0..18 -> hasVcl = true
                    }
                } else {
                    when (avcType) {
                        7 -> sps = wrapAnnexBNal(au, nalStart, nalLen)
                        8 -> pps = wrapAnnexBNal(au, nalStart, nalLen)
                        5 -> {
                            isIdr = true
                            hasVcl = true
                        }
                        in 1..4 -> hasVcl = true
                    }
                }
            }
            i = nalEnd
        }
        return ParsedAu(
            isHevc = hevc,
            vps = vps,
            sps = sps,
            pps = pps,
            isIdr = isIdr,
            hasVclSlice = hasVcl
        )
    }

    private fun wrapAnnexBNal(au: ByteArray, nalStart: Int, nalLen: Int): ByteArray {
        val out = ByteArray(4 + nalLen)
        out[0] = 0
        out[1] = 0
        out[2] = 0
        out[3] = 1
        System.arraycopy(au, nalStart, out, 4, nalLen)
        return out
    }

    private fun startCodeLen(buf: ByteArray, idx: Int): Int {
        if (idx + 3 < buf.size &&
            buf[idx] == 0.toByte() && buf[idx + 1] == 0.toByte() &&
            buf[idx + 2] == 0.toByte() && buf[idx + 3] == 1.toByte()
        ) {
            return 4
        }
        if (idx + 2 < buf.size &&
            buf[idx] == 0.toByte() && buf[idx + 1] == 0.toByte() &&
            buf[idx + 2] == 1.toByte()
        ) {
            return 3
        }
        return 0
    }

    // --- 48kHz Stereo PCM16 Remote Audio Playback (Low-Latency AudioTrack) ---

    private fun handleAudioDownPayload(payload: ByteArray) {
        // Both Windows (live_host.rs) and macOS (AppDelegateLiveHost.swift) prefix 0x07 with
        // an 8-byte sub-header:
        //   payload[0] == 0x80 -> UTF-8 audio capability / mic route JSON at payload[8..]
        //   payload[0] == 0x01 -> PCM16 samples at payload[8..], channels = payload[1] (1 or 2)
        if (payload.size <= 8) return
        val tag = payload[0].toInt() and 0xFF
        if (tag == 0x80) {
            handleAudioCapabilityJson(String(payload, 8, payload.size - 8, Charsets.UTF_8))
            return
        }
        if (tag != 0x01 || !remoteAudioEnabled.get()) return
        val channels = (payload[1].toInt() and 0xFF).coerceIn(1, 2)
        val pcmOffset = 8
        val pcmLen = payload.size - pcmOffset
        if (pcmLen <= 1) return
        if (channels == 2) {
            playPcm16Range(payload, pcmOffset, pcmLen)
        } else {
            val stereoLen = (pcmLen / 2) * 4
            val stereo = ByteArray(stereoLen)
            var s = pcmOffset
            var d = 0
            while (s + 1 < payload.size && d + 3 < stereoLen) {
                val lo = payload[s]
                val hi = payload[s + 1]
                stereo[d++] = lo
                stereo[d++] = hi
                stereo[d++] = lo
                stereo[d++] = hi
                s += 2
            }
            playPcm16Range(stereo, 0, stereoLen)
        }
    }

    private fun ensureAudioTrack(): AudioTrack? {
        val existing = audioTrack
        if (existing != null) return existing
        val minBuf = AudioTrack.getMinBufferSize(
            48000,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuf <= 0) return null
        // Never clamp below HAL's getMinBufferSize (Bluetooth/high-latency HALs can exceed 15 KB).
        val bufBytes = maxOf(minBuf, 7680)
        return try {
            val track = AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(48000)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                        .build()
                )
                .setBufferSizeInBytes(bufBytes)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .build()
            track.play()
            audioTrack = track
            track
        } catch (_: Exception) {
            null
        }
    }

    private fun playPcm16Range(buf: ByteArray, offset: Int, length: Int) {
        val track = ensureAudioTrack() ?: return
        try {
            track.write(buf, offset, length, AudioTrack.WRITE_NON_BLOCKING)
        } catch (_: Exception) {
            stopAudioTrack()
        }
    }

    private fun stopAudioTrack() {
        val t = audioTrack
        audioTrack = null
        if (t != null) {
            try {
                t.pause()
                t.flush()
                t.release()
            } catch (_: Exception) {
            }
        }
    }

    // --- On-Demand 48kHz Stereo PCM16 Mic Uplink (Zero Standby Overhead) ---

    @SuppressLint("MissingPermission")
    private fun startMicCapture() {
        if (micThread != null) return
        micThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            val minBuf = AudioRecord.getMinBufferSize(
                48000,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT
            ).coerceAtLeast(3840)
            var recorder: AudioRecord? = null
            try {
                recorder = AudioRecord(
                    MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                    48000,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    minBuf * 2
                )
                if (recorder.state != AudioRecord.STATE_INITIALIZED) {
                    onAudioStatus(
                        mapOf(
                            "micPermissionDenied" to true,
                            "error" to "Android 麦克风初始化失败，请确认麦克风未被占用"
                        )
                    )
                    return@Thread
                }
                recorder.startRecording()
                // 20ms mono @ 48kHz = 960 samples (1920 bytes) -> duplicated to stereo (3840 bytes)
                // Wire format matching live_host.rs & AppDelegateLiveHost.swift (10-byte header):
                // [0x08, (channels << 4) | 0x01, u32_le seq, u32_le payloadLen, pcm16Bytes...]
                val monoBuf = ByteArray(1920)
                var micSeq = 0
                while (running.get() && micEnabled.get()) {
                    val read = recorder.read(monoBuf, 0, monoBuf.size)
                    if (read <= 1) continue
                    val stereoLen = (read / 2) * 4
                    if (stereoLen <= 0 || stereoLen > 16_384) continue
                    micSeq += 1
                    val frame = ByteArray(10 + stereoLen)
                    frame[0] = 0x08
                    frame[1] = 0x21 // 2 channels (stereo) | AUDIO_CODEC_PCM16 (1)
                    ByteBuffer.wrap(frame).order(ByteOrder.LITTLE_ENDIAN).apply {
                        putInt(2, micSeq)
                        putInt(6, stereoLen)
                    }
                    var outIdx = 10
                    var inIdx = 0
                    while (inIdx + 1 < read) {
                        val lo = monoBuf[inIdx]
                        val hi = monoBuf[inIdx + 1]
                        frame[outIdx++] = lo
                        frame[outIdx++] = hi
                        frame[outIdx++] = lo
                        frame[outIdx++] = hi
                        inIdx += 2
                    }
                    if (txQueue.size < 48) {
                        txQueue.offer(frame)
                    }
                }
            } catch (e: SecurityException) {
                micEnabled.set(false)
                onAudioStatus(
                    mapOf(
                        "micPermissionDenied" to true,
                        "error" to "麦克风权限被系统拒绝，请在系统设置中授予录音权限"
                    )
                )
            } catch (_: Exception) {
            } finally {
                try {
                    recorder?.stop()
                } catch (_: Exception) {
                }
                try {
                    recorder?.release()
                } catch (_: Exception) {
                }
                micThread = null
            }
        }, "ZB-Android-MIC").apply {
            isDaemon = true
            start()
        }
    }

    private fun stopMicCapture() {
        val t = micThread
        micThread = null
        t?.interrupt()
    }

    private fun handleAudioCapabilityJson(jsonText: String) {
        try {
            val obj = JSONObject(jsonText)
            val map = mutableMapOf<String, Any>()
            if (obj.has("audioSupported")) {
                map["audioSupported"] = obj.optBoolean("audioSupported", true)
            }
            val route = obj.optString("micRoute", "")
            if (route.isNotEmpty()) map["micRoute"] = route
            val dev = obj.optString("micDevice", "")
            if (dev.isNotEmpty()) map["micDevice"] = dev
            if (map.isNotEmpty()) {
                onAudioStatus(map)
            }
        } catch (_: Exception) {
        }
    }

    private fun maybePublishMetrics() {
        val nowNs = System.nanoTime()
        val elapsedNs = nowNs - windowStartNs
        if (elapsedNs >= 500_000_000L) {
            val elapsedSec = elapsedNs / 1_000_000_000.0
            val frames = decodedFramesWindow.getAndSet(0)
            val fps = frames / elapsedSec
            val kbps = ((rxBytesWindow * 8.0) / (elapsedSec * 1000.0)).toInt()
            rxBytesWindow = 0L
            windowStartNs = nowNs
            onMetrics(fps, kbps, initialRttMs, remoteWidth, remoteHeight)
        }
    }
}
