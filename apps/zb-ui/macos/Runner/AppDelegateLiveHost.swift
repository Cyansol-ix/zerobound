import Cocoa
import FlutterMacOS
import ApplicationServices
import CoreGraphics
import CoreImage
import CoreMedia
import CoreVideo
import Foundation
import Metal
import ScreenCaptureKit

/// High-frame-rate (60-120 FPS) macOS live desktop capture & input injector running
/// directly inside `ZeroBound.app` (`com.zerobound.zbUi`) so macOS TCC Screen Recording
/// and Accessibility (`CGEventPost`) permissions match the app bundle 100%.
@available(macOS 12.3, *)
final class MacLiveHost: NSObject {
    static let shared = MacLiveHost()

    private let listenQueue = DispatchQueue(label: "com.zerobound.livehost.listen", qos: .userInteractive)
    private let sessionsLock = NSLock()
    private var activeSessions: [ObjectIdentifier: MacLiveSession] = [:]
    private var listenFd: Int32 = -1
    private var started = false

    func startIfMainApp(port: UInt16 = 47990) {
        if ProcessInfo.processInfo.environment["ZB_VIEWER_MODE"] == "1" {
            return
        }
        guard !started else { return }
        started = true
        listenQueue.async { [weak self] in
            self?.runAcceptLoop(port: port)
        }
    }

    private func runAcceptLoop(port: UInt16) {
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        setsockopt(fd, SOL_SOCKET, SO_REUSEPORT, &yes, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr = in_addr(s_addr: INADDR_ANY.bigEndian)

        let bindOk = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0
            }
        }
        guard bindOk, Darwin.listen(fd, 8) == 0 else {
            Darwin.close(fd)
            return
        }
        listenFd = fd

        while true {
            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFd = withUnsafeMutablePointer(to: &clientAddr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.accept(fd, $0, &clientLen)
                }
            }
            if clientFd < 0 { continue }
            var one: Int32 = 1
            setsockopt(clientFd, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
            setsockopt(clientFd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
            var sndBuf: Int32 = 2 * 1024 * 1024
            setsockopt(clientFd, SOL_SOCKET, SO_SNDBUF, &sndBuf, socklen_t(MemoryLayout<Int32>.size))

            let session = MacLiveSession(clientFd: clientFd) { [weak self] finished in
                self?.removeSession(finished)
            }
            addSession(session)
            session.start()
        }
    }

    private func addSession(_ session: MacLiveSession) {
        sessionsLock.lock()
        activeSessions[ObjectIdentifier(session)] = session
        sessionsLock.unlock()
    }

    private func removeSession(_ session: MacLiveSession) {
        sessionsLock.lock()
        activeSessions.removeValue(forKey: ObjectIdentifier(session))
        sessionsLock.unlock()
    }
}

@available(macOS 12.3, *)
private final class MacLiveSession: NSObject, SCStreamOutput, SCStreamDelegate {
    private let fd: Int32
    private let onClosed: (MacLiveSession) -> Void
    private let sendLock = NSLock()
    private let encodeSem = DispatchSemaphore(value: 2)
    private let encodeQueue = DispatchQueue(
        label: "com.zerobound.livehost.encode",
        qos: .userInteractive,
        attributes: .concurrent
    )
    private let captureQueue = DispatchQueue(label: "com.zerobound.livehost.capture", qos: .userInteractive)
    private let inputQueue = DispatchQueue(label: "com.zerobound.livehost.input", qos: .userInteractive)

    private let colorSpace = CGColorSpaceCreateDeviceRGB()
    private let ciContexts: [CIContext]
    private var ctxIndex = 0
    private let ctxLock = NSLock()

    private var stream: SCStream?
    private var displayWidth: Int = 1920
    private var displayHeight: Int = 1080
    private var targetMaxWidth: Int = 1920
    private var targetFps: Int = 60
    private var jpegQuality: Double = 0.78
    private var closed = false
    private let startTime = CFAbsoluteTimeGetCurrent()

    // Mouse state
    private var lastX: CGFloat = 0
    private var lastY: CGFloat = 0
    private var leftDown = false
    private var rightDown = false
    private var lastClickTime: CFAbsoluteTime = 0
    private var clickCount: Int64 = 1

    init(clientFd: Int32, onClosed: @escaping (MacLiveSession) -> Void) {
        self.fd = clientFd
        self.onClosed = onClosed
        if let dev = MTLCreateSystemDefaultDevice() {
            self.ciContexts = [
                CIContext(mtlDevice: dev, options: [.cacheIntermediates: false]),
                CIContext(mtlDevice: dev, options: [.cacheIntermediates: false]),
            ]
        } else {
            self.ciContexts = [CIContext(), CIContext()]
        }
        super.init()
    }

    func start() {
        inputQueue.async {
            self.runSession()
        }
    }

    private func runSession() {
        // 1. Handshake: read 10B "ZBHI<6-digit pin>"
        var hello = [UInt8](repeating: 0, count: 10)
        guard readExact(&hello, count: 10),
              hello[0] == 0x5A, hello[1] == 0x42, hello[2] == 0x48, hello[3] == 0x49 else {
            closeSession()
            return
        }

        let mainDisp = CGMainDisplayID()
        displayWidth = max(1280, Int(CGDisplayPixelsWide(mainDisp)))
        displayHeight = max(720, Int(CGDisplayPixelsHigh(mainDisp)))

        // Prompt Accessibility permission from inside ZeroBound.app if not trusted yet.
        DispatchQueue.main.async {
            if !AXIsProcessTrusted() {
                let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
                _ = AXIsProcessTrustedWithOptions(opts)
            }
        }

        // Send 8B "ZBOK<w:u16 LE><h:u16 LE>"
        let w16 = UInt16(min(displayWidth, 65535)).littleEndian
        let h16 = UInt16(min(displayHeight, 65535)).littleEndian
        var resp: [UInt8] = [
            0x5A, 0x42, 0x4F, 0x4B,
            UInt8(w16 & 0xFF), UInt8((w16 >> 8) & 0xFF),
            UInt8(h16 & 0xFF), UInt8((h16 >> 8) & 0xFF),
        ]
        guard writeAll(&resp, count: resp.count) else {
            closeSession()
            return
        }

        // 2. Start GPU ScreenCaptureKit stream
        startScreenCaptureStream()

        // 3. Read 10B real-time input & dynamic config packets
        var pkt = [UInt8](repeating: 0, count: 10)
        while !closed && readExact(&pkt, count: 10) {
            if pkt[0] == 0x05 { continue } // Ping
            guard pkt[0] == 0x03 else { break }
            let kind = pkt[1]
            let a = Int32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 2, as: Int32.self) })
            let b = Int32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: Int32.self) })

            if kind == 5 {
                // SET_CONFIG: a = max_width, b = fps
                var changed = false
                if a >= 640 {
                    let nw = min(max(Int(a), 640), 3840)
                    if nw != targetMaxWidth { targetMaxWidth = nw; changed = true }
                }
                if b >= 15 {
                    let nf = min(max(Int(b), 15), 144)
                    if nf != targetFps { targetFps = nf; changed = true }
                }
                if changed {
                    applyStreamConfiguration()
                }
            } else if kind == 6 {
                // SET_QUALITY: a = 35..95
                if a >= 30 {
                    jpegQuality = Double(min(max(Int(a), 35), 95)) / 100.0
                }
            } else {
                injectInput(kind: kind, a: a, b: b)
            }
        }

        closeSession()
    }

    private func buildStreamConfig(display: SCDisplay) -> SCStreamConfiguration {
        let cfg = SCStreamConfiguration()
        let srcW = max(1, display.width)
        let srcH = max(1, display.height)
        let capW = min(srcW, targetMaxWidth)
        let capH = max(2, (srcH * capW) / srcW)
        // Align to even pixel dimensions for Metal / VideoToolbox
        cfg.width = capW & ~1
        cfg.height = capH & ~1
        cfg.pixelFormat = kCVPixelFormatType_32BGRA
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(max(15, min(targetFps, 144))))
        cfg.queueDepth = 3
        cfg.showsCursor = true
        return cfg
    }

    private func startScreenCaptureStream() {
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { [weak self] content, err in
            guard let self = self, !self.closed, err == nil, let display = content?.displays.first else {
                return
            }
            let filter = SCContentFilter(display: display, excludingWindows: [])
            let cfg = self.buildStreamConfig(display: display)
            let scStream = SCStream(filter: filter, configuration: cfg, delegate: self)
            do {
                try scStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: self.captureQueue)
                scStream.startCapture { _ in }
                self.stream = scStream
            } catch {
                self.closeSession()
            }
        }
    }

    private func applyStreamConfiguration() {
        guard let scStream = stream else { return }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { [weak self] content, _ in
            guard let self = self, !self.closed, let display = content?.displays.first else { return }
            let cfg = self.buildStreamConfig(display: display)
            scStream.updateConfiguration(cfg) { _ in }
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, !closed,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }
        // Non-blocking backpressure: drop frame if 2 Metal encoders are already busy.
        guard encodeSem.wait(timeout: .now()) == .success else {
            return
        }
        let q = jpegQuality
        encodeQueue.async { [weak self] in
            defer { self?.encodeSem.signal() }
            guard let self = self, !self.closed else { return }
            let ciImage = CIImage(cvPixelBuffer: pixelBuffer)
            self.ctxLock.lock()
            let ctx = self.ciContexts[self.ctxIndex % self.ciContexts.count]
            self.ctxIndex &+= 1
            self.ctxLock.unlock()

            guard let jpegData = ctx.jpegRepresentation(
                of: ciImage,
                colorSpace: self.colorSpace,
                options: [kCGImageDestinationLossyCompressionQuality as CIImageRepresentationOption: q]
            ), !jpegData.isEmpty, jpegData.count <= 8 * 1024 * 1024 else {
                return
            }

            let tsUs = UInt64(max(0, (CFAbsoluteTimeGetCurrent() - self.startTime) * 1_000_000.0))
            var lenLe = UInt32(jpegData.count).littleEndian
            var tsLe = tsUs.littleEndian
            var hdr = [UInt8](repeating: 0, count: 13)
            hdr[0] = 0x01
            withUnsafeBytes(of: &lenLe) { hdr.replaceSubrange(1..<5, with: $0) }
            withUnsafeBytes(of: &tsLe) { hdr.replaceSubrange(5..<13, with: $0) }

            self.sendLock.lock()
            let ok1 = self.writeAllRaw(&hdr, count: 13)
            let ok2 = ok1 && jpegData.withUnsafeBytes { rawBuf in
                guard let base = rawBuf.baseAddress else { return false }
                return self.writeAllRaw(base, count: jpegData.count)
            }
            self.sendLock.unlock()
            if !ok2 {
                self.closeSession()
            }
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        closeSession()
    }

    private func injectInput(kind: UInt8, a: Int32, b: Int32) {
        let tap = CGEventTapLocation.cgSessionEventTap
        switch kind {
        case 1: // MOUSE_ABS
            let x = (CGFloat(min(max(Int(a), 0), 65535)) / 65535.0) * CGFloat(displayWidth)
            let y = (CGFloat(min(max(Int(b), 0), 65535)) / 65535.0) * CGFloat(displayHeight)
            lastX = x
            lastY = y
            let pt = CGPoint(x: x, y: y)
            let evType: CGEventType
            let btn: CGMouseButton
            if leftDown {
                evType = .leftMouseDragged
                btn = .left
            } else if rightDown {
                evType = .rightMouseDragged
                btn = .right
            } else {
                CGWarpMouseCursorPosition(pt)
                CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                evType = .mouseMoved
                btn = .left
            }
            if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: pt, mouseButton: btn) {
                ev.post(tap: tap)
            }

        case 2: // MOUSE_BTN (0=left, 1=right, 2=middle)
            let pt = CGPoint(x: lastX, y: lastY)
            let pressed = (b != 0)
            let now = CFAbsoluteTimeGetCurrent()
            if a == 0 && pressed {
                if now - lastClickTime <= 0.45 {
                    clickCount = min(clickCount + 1, 3)
                } else {
                    clickCount = 1
                }
                lastClickTime = now
            }
            if a == 0 { leftDown = pressed }
            if a == 1 { rightDown = pressed }

            let (evType, btn): (CGEventType, CGMouseButton)
            switch a {
            case 0:
                (evType, btn) = (pressed ? .leftMouseDown : .leftMouseUp, .left)
            case 1:
                (evType, btn) = (pressed ? .rightMouseDown : .rightMouseUp, .right)
            default:
                (evType, btn) = (pressed ? .otherMouseDown : .otherMouseUp, .center)
            }
            CGWarpMouseCursorPosition(pt)
            if let ev = CGEvent(mouseEventSource: nil, mouseType: evType, mouseCursorPosition: pt, mouseButton: btn) {
                ev.setIntegerValueField(.mouseEventClickState, value: clickCount)
                ev.post(tap: tap)
            }

        case 3: // MOUSE_WHEEL
            if let ev = CGEvent(
                scrollWheelEvent2Source: nil,
                units: .line,
                wheelCount: 2,
                wheel1: b,
                wheel2: a,
                wheel3: 0
            ) {
                ev.post(tap: tap)
            }

        case 4: // KEY (USB HID Usage Page 0x07 -> macOS CGKeyCode)
            if let vk = Self.hidToMacKeyCode(UInt16(a & 0xFF)) {
                if let ev = CGEvent(keyboardEventSource: nil, virtualKey: vk, keyDown: b != 0) {
                    ev.post(tap: tap)
                }
            }

        default:
            break
        }
    }

    private static func hidToMacKeyCode(_ hid: UInt16) -> CGKeyCode? {
        switch hid {
        case 0x04: return 0x00 // A
        case 0x05: return 0x0B // B
        case 0x06: return 0x08 // C
        case 0x07: return 0x02 // D
        case 0x08: return 0x0E // E
        case 0x09: return 0x03 // F
        case 0x0A: return 0x05 // G
        case 0x0B: return 0x04 // H
        case 0x0C: return 0x22 // I
        case 0x0D: return 0x26 // J
        case 0x0E: return 0x28 // K
        case 0x0F: return 0x25 // L
        case 0x10: return 0x2E // M
        case 0x11: return 0x2D // N
        case 0x12: return 0x1F // O
        case 0x13: return 0x23 // P
        case 0x14: return 0x0C // Q
        case 0x15: return 0x0F // R
        case 0x16: return 0x01 // S
        case 0x17: return 0x11 // T
        case 0x18: return 0x20 // U
        case 0x19: return 0x09 // V
        case 0x1A: return 0x0D // W
        case 0x1B: return 0x07 // X
        case 0x1C: return 0x10 // Y
        case 0x1D: return 0x06 // Z
        case 0x1E: return 0x12 // 1
        case 0x1F: return 0x13 // 2
        case 0x20: return 0x14 // 3
        case 0x21: return 0x15 // 4
        case 0x22: return 0x17 // 5
        case 0x23: return 0x16 // 6
        case 0x24: return 0x1A // 7
        case 0x25: return 0x1C // 8
        case 0x26: return 0x19 // 9
        case 0x27: return 0x1D // 0
        case 0x28: return 0x24 // Return
        case 0x29: return 0x35 // Escape
        case 0x2A: return 0x33 // Backspace
        case 0x2B: return 0x30 // Tab
        case 0x2C: return 0x31 // Space
        case 0x2D: return 0x1B // -
        case 0x2E: return 0x18 // =
        case 0x2F: return 0x21 // [
        case 0x30: return 0x1E // ]
        case 0x31: return 0x2A // \
        case 0x33: return 0x29 // ;
        case 0x34: return 0x27 // '
        case 0x35: return 0x32 // `
        case 0x36: return 0x2B // ,
        case 0x37: return 0x2F // .
        case 0x38: return 0x2C // /
        case 0x39: return 0x39 // CapsLock
        case 0x4C: return 0x75 // Forward Delete
        case 0x4F: return 0x7C // Right Arrow
        case 0x50: return 0x7B // Left Arrow
        case 0x51: return 0x7D // Down Arrow
        case 0x52: return 0x7E // Up Arrow
        case 0xE0: return 0x3B // Left Control
        case 0xE1: return 0x38 // Left Shift
        case 0xE2: return 0x3A // Left Option
        case 0xE3: return 0x37 // Left Command
        case 0xE4: return 0x3E // Right Control
        case 0xE5: return 0x3C // Right Shift
        case 0xE6: return 0x3D // Right Option
        case 0xE7: return 0x36 // Right Command
        default: return nil
        }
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
        return writeAllRaw(&buf, count: count)
    }

    private func writeAllRaw(_ ptr: UnsafeRawPointer, count: Int) -> Bool {
        var offset = 0
        while offset < count {
            let n = Darwin.send(fd, ptr.advanced(by: offset), count - offset, 0)
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func closeSession() {
        guard !closed else { return }
        closed = true
        stream?.stopCapture { _ in }
        stream = nil
        Darwin.shutdown(fd, SHUT_RDWR)
        Darwin.close(fd)
        onClosed(self)
    }
}

@main
class AppDelegate: FlutterAppDelegate {
  override init() {
    super.init()
    DispatchQueue.main.async {
      if #available(macOS 12.3, *) {
        MacLiveHost.shared.startIfMainApp(port: 47990)
      }
    }
  }

  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    return true
  }

  override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
    return true
  }
}
