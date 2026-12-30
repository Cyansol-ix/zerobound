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
import android.os.Process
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
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Zero-copy Android ZBH2 hardware H.264 video + 48kHz PCM16 audio/mic client.
 *
 * Renders decoded video directly from MediaCodec (`KEY_LOW_LATENCY = 1` on API 30+)
 * onto the native `SurfaceView`'s `Surface` (`ANativeWindow`) with zero CPU pixel readback.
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
    private val onDisconnected: (String?) -> Unit
) {
    data class ConnectResult(
        val ok: Boolean,
        val width: Int = 1920,
        val height: Int = 1080,
        val rttMs: Double = 1.0,
        val error: String? = null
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

    private var codec: MediaCodec? = null
    private var configuredSps: ByteArray? = null
    private var configuredPps: ByteArray? = null
    private var configuredSurface: Surface? = null
    private var codecConfigured = false

    private var audioTrack: AudioTrack? = null

    @Volatile
    var remoteWidth: Int = 1920
        private set

    @Volatile
    var remoteHeight: Int = 1080
        private set

    private val decodedFramesWindow = AtomicInteger(0)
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

            startTxThread(out)
            // Apply initial stream preferences and request immediate IDR keyframe.
            if (requestedWidth > 0) {
                sendInput(5, requestedWidth, targetFps)
            } else {
                sendInput(5, remoteWidth, targetFps)
            }
            sendInput(6, quality, 0)
            sendInput(9, if (remoteAudioEnabled.get()) 1 else 0, 0)
            sendInput(7, 0, 0)

            startRxThread(din)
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
        if (viewOnlyMode.get() && (kind == 1 || kind == 2 || kind == 3 || kind == 4)) {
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
            // Drop stale mouse moves under congestion while never dropping clicks/keys.
            return
        }
        txQueue.offer(pkt)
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
        if (!running.get()) return
        // Reconfigure decoder onto newly created Surface and request an immediate IDR frame.
        if (configuredSurface !== surface) {
            synchronized(this) {
                releaseCodecLocked()
            }
            sendInput(7, 0, 0)
        }
    }

    fun onSurfaceDestroyed() {
        synchronized(this) {
            releaseCodecLocked()
        }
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
        txThread?.interrupt()
        rxThread?.interrupt()
        synchronized(this) {
            releaseCodecLocked()
        }
        stopAudioTrack()
    }

    private fun startTxThread(out: OutputStream) {
        txThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
            try {
                while (running.get()) {
                    val pkt = txQueue.poll(100, TimeUnit.MILLISECONDS) ?: continue
                    out.write(pkt)
                    // Coalesce burst packets before flushing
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
                            decodeH264AccessUnit(payload, ptsUs)
                        }
                        0x07 -> {
                            val payload = ByteArray(frameLen)
                            din.readFully(payload)
                            handleAudioDownPayload(payload)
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
                stopMicCapture()
                synchronized(this) {
                    releaseCodecLocked()
                }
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

    private fun decodeH264AccessUnit(au: ByteArray, ptsUs: Long) {
        val surface = surfaceProvider() ?: return
        if (!surface.isValid) return

        val (sps, pps) = extractSpsPps(au)
        synchronized(this) {
            val spsChanged = sps != null && (configuredSps == null || !sps.contentEquals(configuredSps))
            val ppsChanged = pps != null && (configuredPps == null || !pps.contentEquals(configuredPps))
            if (!codecConfigured || configuredSurface !== surface || spsChanged || ppsChanged) {
                val useSps = sps ?: configuredSps
                val usePps = pps ?: configuredPps
                if (useSps != null && usePps != null) {
                    reconfigureCodecLocked(surface, useSps, usePps)
                } else {
                    return
                }
            }

            val mc = codec ?: return
            try {
                val inIdx = mc.dequeueInputBuffer(5_000)
                if (inIdx >= 0) {
                    val inBuf = mc.getInputBuffer(inIdx)
                    if (inBuf != null) {
                        inBuf.clear()
                        if (inBuf.capacity() >= au.size) {
                            inBuf.put(au)
                            val flags = if (sps != null) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                            mc.queueInputBuffer(inIdx, 0, au.size, ptsUs, flags)
                        } else {
                            mc.queueInputBuffer(inIdx, 0, 0, ptsUs, 0)
                        }
                    }
                }

                val info = MediaCodec.BufferInfo()
                while (true) {
                    val outIdx = mc.dequeueOutputBuffer(info, 0)
                    if (outIdx >= 0) {
                        // Zero-copy render directly to SurfaceView's ANativeWindow.
                        mc.releaseOutputBuffer(outIdx, true)
                        decodedFramesWindow.incrementAndGet()
                    } else if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                        val fmt = mc.outputFormat
                        val w = readCodedDimension(fmt, "crop-right", "crop-left", MediaFormat.KEY_WIDTH)
                        val h = readCodedDimension(fmt, "crop-bottom", "crop-top", MediaFormat.KEY_HEIGHT)
                        if (w >= 64 && h >= 64 && (w != remoteWidth || h != remoteHeight)) {
                            remoteWidth = w
                            remoteHeight = h
                            onResolutionChanged(w, h)
                        }
                    } else {
                        break
                    }
                }
            } catch (_: Exception) {
                releaseCodecLocked()
                sendInput(7, 0, 0)
            }
        }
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

    private fun reconfigureCodecLocked(surface: Surface, sps: ByteArray, pps: ByteArray) {
        releaseCodecLocked()
        try {
            val mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            val fmt = MediaFormat.createVideoFormat(
                MediaFormat.MIMETYPE_VIDEO_AVC,
                remoteWidth.coerceAtLeast(320),
                remoteHeight.coerceAtLeast(240)
            )
            fmt.setByteBuffer("csd-0", ByteBuffer.wrap(sps))
            fmt.setByteBuffer("csd-1", ByteBuffer.wrap(pps))
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            fmt.setInteger(MediaFormat.KEY_PRIORITY, 0)
            fmt.setInteger(MediaFormat.KEY_OPERATING_RATE, targetFps.coerceIn(60, 240))
            mc.configure(fmt, surface, null, 0)
            mc.start()
            codec = mc
            configuredSps = sps.copyOf()
            configuredPps = pps.copyOf()
            configuredSurface = surface
            codecConfigured = true
        } catch (_: Exception) {
            releaseCodecLocked()
        }
    }

    private fun releaseCodecLocked() {
        codecConfigured = false
        configuredSurface = null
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

    private fun extractSpsPps(au: ByteArray): Pair<ByteArray?, ByteArray?> {
        var sps: ByteArray? = null
        var pps: ByteArray? = null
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
            val nalType = au[nalStart].toInt() and 0x1F
            if (nalType == 7 || nalType == 8) {
                val nalLen = nalEnd - nalStart
                val out = ByteArray(4 + nalLen)
                out[0] = 0
                out[1] = 0
                out[2] = 0
                out[3] = 1
                System.arraycopy(au, nalStart, out, 4, nalLen)
                if (nalType == 7) sps = out else pps = out
            }
            i = nalEnd
        }
        return Pair(sps, pps)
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
