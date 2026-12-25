import AVFoundation
import Cocoa
import CoreMedia
import FlutterMacOS
import Foundation
import ImageIO

/// macOS `MainFlutterWindow` hosting a native zero-copy `AVSampleBufferDisplayLayer`
/// directly underneath the transparent `FlutterViewController` for true 60/90/120 FPS
/// hardware H.264 decoding (`VideoToolbox` -> `IOSurface` -> WindowServer, zero `FlutterTexture`).
class MainFlutterWindow: NSWindow, NSWindowDelegate {
    private var flutterVC: FlutterViewController?
    private let videoHostView = ZBVideoHostView(frame: .zero)
    private var liveClient: ZBMacLiveClient?
    private var videoChannel: FlutterMethodChannel?

    override func awakeFromNib() {
        let controller = FlutterViewController()
        controller.backgroundColor = .clear
        self.flutterVC = controller
        let windowFrame = self.frame
        self.contentViewController = controller
        self.setFrame(windowFrame, display: true)

        RegisterGeneratedPlugins(registry: controller)

        // Two-layer native video architecture:
        // Bottom: `ZBVideoHostView` (AVSampleBufferDisplayLayer + JPEG fallback layer)
        // Top: Transparent `FlutterViewController` view (`backgroundColor = .clear`) for UU top bar.
        let flutterView = controller.view
        flutterView.wantsLayer = true
        flutterView.layer?.isOpaque = false
        flutterView.layer?.backgroundColor = NSColor.clear.cgColor

        let root = NSView(frame: flutterView.bounds)
        root.autoresizingMask = [.width, .height]
        root.wantsLayer = true
        root.layer?.backgroundColor = NSColor.black.cgColor

        videoHostView.frame = root.bounds
        videoHostView.autoresizingMask = [.width, .height]
        flutterView.frame = root.bounds
        flutterView.autoresizingMask = [.width, .height]

        root.addSubview(videoHostView)
        root.addSubview(flutterView, positioned: .above, relativeTo: videoHostView)
        self.contentView = root
        self.isOpaque = false
        self.backgroundColor = NSColor.black

        let channel = FlutterMethodChannel(
            name: "com.zerobound/live_video",
            binaryMessenger: controller.engine.binaryMessenger
        )
        self.videoChannel = channel
        channel.setMethodCallHandler { [weak self] call, result in
            self?.handleVideoCall(call, result: result)
        }

        self.delegate = self
        if ProcessInfo.processInfo.environment["ZB_VIEWER_MODE"] == "1",
           let name = ProcessInfo.processInfo.environment["ZB_VIEWER_NAME"], !name.isEmpty {
            self.title = "ZeroBound · \(name)"
        } else {
            self.title = "ZeroBound"
        }

        super.awakeFromNib()
    }

    private func handleVideoCall(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        let args = call.arguments as? [String: Any] ?? [:]
        switch call.method {
        case "start":
            let host = (args["host"] as? String) ?? "127.0.0.1"
            let port = UInt16((args["port"] as? Int) ?? 47990)
            let pin = (args["pin"] as? String) ?? "000000"
            let width = Int32((args["width"] as? Int) ?? 1920)
            let fps = Int32((args["fps"] as? Int) ?? 60)
            let quality = Int32((args["quality"] as? Int) ?? 78)
            let fill = (args["fill"] as? Bool) ?? false
            let topInset = CGFloat((args["topInset"] as? Double) ?? 38.0)

            videoHostView.setTopInset(topInset)
            videoHostView.setFillViewport(fill)
            videoHostView.isHidden = false

            liveClient?.stop()
            let client = ZBMacLiveClient(
                displayLayer: videoHostView.displayLayer,
                fallbackLayer: videoHostView.fallbackLayer,
                onMetrics: { [weak self] metrics in
                    DispatchQueue.main.async {
                        self?.videoChannel?.invokeMethod("onMetrics", arguments: metrics)
                    }
                },
                onClosed: { [weak self] reason in
                    DispatchQueue.main.async {
                        self?.videoChannel?.invokeMethod("onDisconnected", arguments: ["reason": reason ?? ""])
                    }
                }
            )
            self.liveClient = client
            client.start(host: host, port: port, pin: pin, width: width, fps: fps, quality: quality) { ok, w, h, rttMs, errMsg in
                DispatchQueue.main.async {
                    if ok {
                        result(["ok": true, "width": w, "height": h, "rttMs": rttMs])
                    } else {
                        result(["ok": false, "error": errMsg ?? "连接失败"])
                    }
                }
            }

        case "sendInput":
            let kind = UInt8((args["kind"] as? Int) ?? 0)
            let a = Int32((args["a"] as? Int) ?? 0)
            let b = Int32((args["b"] as? Int) ?? 0)
            liveClient?.sendInput(kind: kind, a: a, b: b)
            result(nil)

        case "setFillViewport":
            let fill = (args["fill"] as? Bool) ?? false
            videoHostView.setFillViewport(fill)
            result(nil)

        case "setTopInset":
            let inset = CGFloat((args["topInset"] as? Double) ?? 38.0)
            videoHostView.setTopInset(inset)
            result(nil)

        case "stop":
            liveClient?.stop()
            liveClient = nil
            videoHostView.flushAndHide()
            result(nil)

        default:
            result(FlutterMethodNotImplemented)
        }
    }

    func windowWillClose(_ notification: Notification) {
        liveClient?.stop()
        liveClient = nil
    }
}

/// Native macOS view holding `AVSampleBufferDisplayLayer` (zero-copy hardware H.264)
/// positioned cleanly below the 38pt UU-style top control bar.
private final class ZBVideoHostView: NSView {
    let displayLayer = AVSampleBufferDisplayLayer()
    let fallbackLayer = CALayer()
    private var topInset: CGFloat = 38.0

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        displayLayer.videoGravity = .resizeAspect
        displayLayer.backgroundColor = NSColor.black.cgColor
        fallbackLayer.contentsGravity = .resizeAspect
        fallbackLayer.backgroundColor = NSColor.clear.cgColor
        layer?.addSublayer(displayLayer)
        layer?.addSublayer(fallbackLayer)
        isHidden = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    func setTopInset(_ inset: CGFloat) {
        topInset = max(0, inset)
        needsLayout = true
        layoutSubtreeIfNeeded()
    }

    func setFillViewport(_ fill: Bool) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        displayLayer.videoGravity = fill ? .resize : .resizeAspect
        fallbackLayer.contentsGravity = fill ? .resize : .resizeAspect
        CATransaction.commit()
    }

    func flushAndHide() {
        displayLayer.flushAndRemoveImage()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        fallbackLayer.contents = nil
        CATransaction.commit()
        isHidden = true
    }

    override func layout() {
        super.layout()
        let h = max(1, bounds.height - topInset)
        // AppKit origin is bottom-left, so leaving `topInset` at top means y = 0, height = bounds.height - topInset
        let rect = CGRect(x: 0, y: 0, width: bounds.width, height: h)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        displayLayer.frame = rect
        fallbackLayer.frame = rect
        CATransaction.commit()
    }
}

/// Native TCP `ZBH2` H.264 + `ZBHI` JPEG client feeding `AVSampleBufferDisplayLayer` directly.
private final class ZBMacLiveClient {
    private let displayLayer: AVSampleBufferDisplayLayer
    private let fallbackLayer: CALayer
    private let onMetrics: ([String: Any]) -> Void
    private let onClosed: (String?) -> Void

    private let ioQueue = DispatchQueue(label: "com.zerobound.liveclient.io", qos: .userInteractive)
    private let sendLock = NSLock()
    private var fd: Int32 = -1
    private var stopped = false

    private var formatDesc: CMVideoFormatDescription?
    private var lastSps: Data?
    private var lastPps: Data?
    private var rttMs: Double = 1.0
    private var remoteW: Int = 1920
    private var remoteH: Int = 1080
    private var framesInWindow = 0
    private var bytesInWindow = 0
    private var windowStart = CFAbsoluteTimeGetCurrent()

    init(
        displayLayer: AVSampleBufferDisplayLayer,
        fallbackLayer: CALayer,
        onMetrics: @escaping ([String: Any]) -> Void,
        onClosed: @escaping (String?) -> Void
    ) {
        self.displayLayer = displayLayer
        self.fallbackLayer = fallbackLayer
        self.onMetrics = onMetrics
        self.onClosed = onClosed
    }

    func start(
        host: String,
        port: UInt16,
        pin: String,
        width: Int32,
        fps: Int32,
        quality: Int32,
        completion: @escaping (Bool, Int, Int, Double, String?) -> Void
    ) {
        ioQueue.async {
            let t0 = CFAbsoluteTimeGetCurrent()
            let sock = self.connectTcp(host: host, port: port, timeoutSec: 4)
            guard sock >= 0 else {
                completion(false, 0, 0, 0, "连接远端主机 \(host):\(port) 失败（请检查 IP 与防火墙）")
                return
            }
            self.fd = sock

            let pin6 = pin.count == 6 ? pin : "000000"
            var hello = Array("ZBH2\(pin6)".utf8)
            guard self.writeAll(&hello, count: 10) else {
                self.closeInternal(reason: "握手发送失败")
                completion(false, 0, 0, 0, "握手发送失败")
                return
            }

            var reply = [UInt8](repeating: 0, count: 8)
            guard self.readExact(&reply, count: 8),
                  reply[0] == 0x5A, reply[1] == 0x42, reply[2] == 0x4F, reply[3] == 0x4B else {
                self.closeInternal(reason: "配对密码错误或主机拒绝连接")
                completion(false, 0, 0, 0, "配对密码错误或主机拒绝连接")
                return
            }

            self.rttMs = max(0.4, (CFAbsoluteTimeGetCurrent() - t0) * 1000.0)
            self.remoteW = Int(UInt16(reply[4]) | (UInt16(reply[5]) << 8))
            self.remoteH = Int(UInt16(reply[6]) | (UInt16(reply[7]) << 8))
            self.windowStart = CFAbsoluteTimeGetCurrent()

            // Follow host's native resolution by default unless caller explicitly requested smaller
            let effectiveW = width > 0 ? width : Int32(self.remoteW)
            self.sendInput(kind: 5, a: effectiveW, b: fps)
            self.sendInput(kind: 6, a: quality, b: 0)
            self.sendInput(kind: 7, a: 0, b: 0) // Request immediate IDR keyframe

            // Clear recv timeout after handshake so static 0fps screens never time out.
            var zeroTv = timeval(tv_sec: 0, tv_usec: 0)
            setsockopt(self.fd, SOL_SOCKET, SO_RCVTIMEO, &zeroTv, socklen_t(MemoryLayout<timeval>.size))

            completion(true, self.remoteW, self.remoteH, self.rttMs, nil)
            self.readLoop()
        }
    }

    func sendInput(kind: UInt8, a: Int32, b: Int32) {
        sendLock.lock()
        defer { sendLock.unlock() }
        guard fd >= 0 && !stopped else { return }
        var aLe = a.littleEndian
        var bLe = b.littleEndian
        var pkt = [UInt8](repeating: 0, count: 10)
        pkt[0] = 0x03
        pkt[1] = kind
        withUnsafeBytes(of: &aLe) { pkt.replaceSubrange(2..<6, with: $0) }
        withUnsafeBytes(of: &bLe) { pkt.replaceSubrange(6..<10, with: $0) }
        _ = writeAllLocked(&pkt, count: 10)
    }

    func stop() {
        closeInternal(reason: nil)
    }

    private func readLoop() {
        var hdr = [UInt8](repeating: 0, count: 13)
        var payloadBuf = [UInt8]()
        while !stopped && readExact(&hdr, count: 13) {
            let ftype = hdr[0]
            let frameLen = Int(UInt32(littleEndian: hdr.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 1, as: UInt32.self) }))
            guard frameLen > 0 && frameLen <= 12 * 1024 * 1024 else { break }
            if payloadBuf.count < frameLen {
                payloadBuf = [UInt8](repeating: 0, count: frameLen)
            }
            guard readExact(&payloadBuf, count: frameLen) else { break }

            if ftype == 0x02 {
                // Hardware H.264 Annex-B -> AVSampleBufferDisplayLayer zero-copy decode
                let data = Data(bytes: payloadBuf, count: frameLen)
                enqueueAnnexBH264(data)
            } else if ftype == 0x01 {
                // JPEG fallback -> fallbackLayer
                let data = Data(bytes: payloadBuf, count: frameLen) as CFData
                if let src = CGImageSourceCreateWithData(data, nil),
                   let img = CGImageSourceCreateImageAtIndex(src, 0, nil) {
                    DispatchQueue.main.async {
                        CATransaction.begin()
                        CATransaction.setDisableActions(true)
                        self.fallbackLayer.contents = img
                        CATransaction.commit()
                    }
                }
            }

            framesInWindow += 1
            bytesInWindow += (13 + frameLen)
            let now = CFAbsoluteTimeGetCurrent()
            let dt = now - windowStart
            if dt >= 0.5 {
                let fps = Double(framesInWindow) / dt
                let kbps = Int((Double(bytesInWindow) * 8.0) / (dt * 1000.0))
                onMetrics([
                    "fps": fps,
                    "bitrateKbps": kbps,
                    "rttMs": rttMs,
                    "remoteW": remoteW,
                    "remoteH": remoteH,
                ])
                framesInWindow = 0
                bytesInWindow = 0
                windowStart = now
            }
        }
        if !stopped {
            closeInternal(reason: "远端连接已断开")
        }
    }

    private func enqueueAnnexBH264(_ data: Data) {
        let nalus = splitAnnexBNalus(data)
        var spsChanged = false
        var videoNalus: [Data] = []

        for nal in nalus {
            guard !nal.isEmpty else { continue }
            let nalType = nal[0] & 0x1F
            if nalType == 7 {
                if lastSps != nal { lastSps = nal; spsChanged = true }
            } else if nalType == 8 {
                if lastPps != nal { lastPps = nal; spsChanged = true }
            } else if nalType == 5 || nalType == 1 {
                videoNalus.append(nal)
            }
        }

        if spsChanged, let sps = lastSps, let pps = lastPps {
            var newDesc: CMVideoFormatDescription?
            let st: OSStatus = sps.withUnsafeBytes { spsRaw in
                pps.withUnsafeBytes { ppsRaw in
                    guard let spsBase = spsRaw.baseAddress?.assumingMemoryBound(to: UInt8.self),
                          let ppsBase = ppsRaw.baseAddress?.assumingMemoryBound(to: UInt8.self) else {
                        return -1
                    }
                    let ptrs: [UnsafePointer<UInt8>] = [spsBase, ppsBase]
                    let sizes: [Int] = [sps.count, pps.count]
                    return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        allocator: kCFAllocatorDefault,
                        parameterSetCount: 2,
                        parameterSetPointers: ptrs,
                        parameterSetSizes: sizes,
                        nalUnitHeaderLength: 4,
                        formatDescriptionOut: &newDesc
                    )
                }
            }
            if st == noErr, let desc = newDesc {
                formatDesc = desc
                let dims = CMVideoFormatDescriptionGetDimensions(desc)
                if dims.width > 0 && dims.height > 0 {
                    remoteW = Int(dims.width)
                    remoteH = Int(dims.height)
                }
            }
        }

        guard let desc = formatDesc, !videoNalus.isEmpty else { return }

        // Pack video NALUs with 4-byte big-endian AVCC length prefix
        var totalBytes = 0
        for n in videoNalus { totalBytes += 4 + n.count }
        var avcc = Data(capacity: totalBytes)
        for n in videoNalus {
            var lenBe = UInt32(n.count).bigEndian
            withUnsafeBytes(of: &lenBe) { avcc.append(contentsOf: $0) }
            avcc.append(n)
        }

        var blockBuf: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: avcc.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: avcc.count,
            flags: 0,
            blockBufferOut: &blockBuf
        ) == noErr, let blk = blockBuf else { return }

        let copyOk: OSStatus = avcc.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return -1 }
            return CMBlockBufferReplaceDataBytes(with: base, blockBuffer: blk, offsetIntoDestination: 0, dataLength: avcc.count)
        }
        guard copyOk == noErr else { return }

        var sampleBuf: CMSampleBuffer?
        var sampleSize = avcc.count
        var timing = CMSampleTimingInfo(
            duration: .invalid,
            presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()),
            decodeTimeStamp: .invalid
        )
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blk,
            formatDescription: desc,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuf
        ) == noErr, let sample = sampleBuf else { return }

        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true) {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }

        DispatchQueue.main.async {
            if self.displayLayer.status == .failed {
                self.displayLayer.flush()
            }
            self.displayLayer.enqueue(sample)
        }
    }

    private func splitAnnexBNalus(_ data: Data) -> [Data] {
        var result: [Data] = []
        let count = data.count
        data.withUnsafeBytes { raw in
            guard let p = raw.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return }
            var i = 0
            var nalStart = -1
            while i + 2 < count {
                var scLen = 0
                if i + 3 < count && p[i] == 0 && p[i + 1] == 0 && p[i + 2] == 0 && p[i + 3] == 1 {
                    scLen = 4
                } else if p[i] == 0 && p[i + 1] == 0 && p[i + 2] == 1 {
                    scLen = 3
                }
                if scLen > 0 {
                    if nalStart >= 0 && i > nalStart {
                        result.append(Data(bytes: p.advanced(by: nalStart), count: i - nalStart))
                    }
                    i += scLen
                    nalStart = i
                } else {
                    i += 1
                }
            }
            if nalStart >= 0 && count > nalStart {
                result.append(Data(bytes: p.advanced(by: nalStart), count: count - nalStart))
            }
        }
        return result
    }

    private func connectTcp(host: String, port: UInt16, timeoutSec: Int) -> Int32 {
        var hints = addrinfo(
            ai_flags: 0,
            ai_family: AF_UNSPEC,
            ai_socktype: SOCK_STREAM,
            ai_protocol: IPPROTO_TCP,
            ai_addrlen: 0,
            ai_canonname: nil,
            ai_addr: nil,
            ai_next: nil
        )
        var res: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, "\(port)", &hints, &res) == 0, let first = res else { return -1 }
        defer { freeaddrinfo(res) }

        let sock = Darwin.socket(first.pointee.ai_family, first.pointee.ai_socktype, first.pointee.ai_protocol)
        guard sock >= 0 else { return -1 }

        // Non-blocking connect with timeout
        let flags = fcntl(sock, F_GETFL, 0)
        _ = fcntl(sock, F_SETFL, flags | O_NONBLOCK)
        let rc = Darwin.connect(sock, first.pointee.ai_addr, first.pointee.ai_addrlen)
        if rc != 0 && errno != EINPROGRESS {
            Darwin.close(sock)
            return -1
        }
        if rc != 0 {
            var pfd = pollfd(fd: sock, events: Int16(POLLOUT), revents: 0)
            let pr = Darwin.poll(&pfd, 1, Int32(timeoutSec * 1000))
            if pr <= 0 {
                Darwin.close(sock)
                return -1
            }
            var soErr: Int32 = 0
            var soLen = socklen_t(MemoryLayout<Int32>.size)
            getsockopt(sock, SOL_SOCKET, SO_ERROR, &soErr, &soLen)
            if soErr != 0 {
                Darwin.close(sock)
                return -1
            }
        }
        _ = fcntl(sock, F_SETFL, flags)
        var one: Int32 = 1
        setsockopt(sock, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
        setsockopt(sock, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        var rcvBuf: Int32 = 4 * 1024 * 1024
        setsockopt(sock, SOL_SOCKET, SO_RCVBUF, &rcvBuf, socklen_t(MemoryLayout<Int32>.size))
        var tv = timeval(tv_sec: 4, tv_usec: 0)
        setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        return sock
    }

    private func readExact(_ buf: inout [UInt8], count: Int) -> Bool {
        var offset = 0
        while offset < count {
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.recv(fd, base.advanced(by: offset), count - offset, 0)
            }
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func writeAll(_ buf: inout [UInt8], count: Int) -> Bool {
        sendLock.lock()
        defer { sendLock.unlock() }
        return writeAllLocked(&buf, count: count)
    }

    private func writeAllLocked(_ ptr: UnsafeRawPointer, count: Int) -> Bool {
        var offset = 0
        while offset < count {
            let n = Darwin.send(fd, ptr.advanced(by: offset), count - offset, 0)
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func closeInternal(reason: String?) {
        sendLock.lock()
        if stopped {
            sendLock.unlock()
            return
        }
        stopped = true
        let s = fd
        fd = -1
        sendLock.unlock()
        if s >= 0 {
            Darwin.shutdown(s, SHUT_RDWR)
            Darwin.close(s)
        }
        if let r = reason {
            onClosed(r)
        }
    }
}
