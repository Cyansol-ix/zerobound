import Cocoa
import Darwin
import FlutterMacOS

/// macOS application delegate enforcing AGENTS.md §1.3 on-demand UI lifecycle:
/// closing the main window when idle sends the 16-byte binary `UiDetach` IPC frame to
/// `$TMPDIR/zb-agent-<uid>.sock` and terminates the UI process within `<= 1000 ms`.
@main
class AppDelegate: FlutterAppDelegate {
    private static let ipcMagic: UInt16 = 0x5A42
    private static let ipcVersion: UInt8 = 0x01
    private static let ipcMsgUiDetach: UInt16 = 0x0020
    private static let maxExitDeadlineMs: UInt32 = 1000

    private var terminationScheduled = false
    private var fallbackWorkItem: DispatchWorkItem?

    override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        return true
    }

    override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
        return true
    }

    /// Arms a bounded fallback timer while an active streaming session runs graceful `disconnect()`
    /// and `releaseAllKeys()` in Dart before invoking `requestImmediateExit`.
    func armFallbackTermination(deadlineMs: UInt32) {
        fallbackWorkItem?.cancel()
        let clamped = min(max(deadlineMs, 200), AppDelegate.maxExitDeadlineMs)
        let work = DispatchWorkItem { [weak self] in
            self?.detachAndTerminateWithinBudget(deadlineMs: 200)
        }
        fallbackWorkItem = work
        DispatchQueue.main.asyncAfter(
            deadline: .now() + DispatchTimeInterval.milliseconds(Int(clamped)),
            execute: work
        )
    }

    /// Sends a strict 16-byte little-endian `ZbIpcHeader` + 8-byte `UiDetach` payload to
    /// `zb-agent` and guarantees process exit within `<= 1000 ms` (hard watchdog `exit(0)`).
    func detachAndTerminateWithinBudget(deadlineMs: UInt32) {
        fallbackWorkItem?.cancel()
        fallbackWorkItem = nil
        guard !terminationScheduled else { return }
        terminationScheduled = true

        let clampedDeadline = min(max(deadlineMs, 100), AppDelegate.maxExitDeadlineMs)
        let watchdogDelay = DispatchTimeInterval.milliseconds(Int(min(clampedDeadline, 900)))

        // Hard safety watchdog: even if AppKit teardown stalls, force exit(0) <= 1000 ms.
        DispatchQueue.global(qos: .userInteractive).asyncAfter(deadline: .now() + watchdogDelay) {
            Darwin.exit(0)
        }

        // Send 16-byte header + 8-byte UiDetach frame synchronously on a background queue with short socket timeout.
        DispatchQueue.global(qos: .userInitiated).async {
            Self.sendBinaryUiDetachToDaemon(exitDeadlineMs: clampedDeadline)
            DispatchQueue.main.async {
                NSApp.terminate(nil)
                Darwin.exit(0)
            }
        }
    }

    private static func defaultDaemonSocketPath() -> String {
        let tmp = NSTemporaryDirectory()
        let uid = getuid()
        if tmp.hasSuffix("/") {
            return "\(tmp)zb-agent-\(uid).sock"
        }
        return "\(tmp)/zb-agent-\(uid).sock"
    }

    /// Wire-compatible with `crates/zb-proto` `ZbIpcHeader` (16 B LE) + `UiDetachPayload` (8 B LE).
    private static func sendBinaryUiDetachToDaemon(exitDeadlineMs: UInt32) {
        let path = defaultDaemonSocketPath()
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        defer { Darwin.close(fd) }

        var tv = timeval(tv_sec: 0, tv_usec: 250_000) // 250 ms I/O cap
        withUnsafePointer(to: &tv) { ptr in
            _ = Darwin.setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, ptr, socklen_t(MemoryLayout<timeval>.size))
            _ = Darwin.setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, ptr, socklen_t(MemoryLayout<timeval>.size))
        }

        var addr = sockaddr_un()
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = path.utf8CString
        let maxSunPath = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count <= maxSunPath else { return }
        withUnsafeMutableBytes(of: &addr.sun_path) { dest in
            pathBytes.withUnsafeBytes { src in
                dest.copyBytes(from: src.prefix(maxSunPath))
            }
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connectResult = withUnsafePointer(to: &addr) { ptr -> Int32 in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        guard connectResult == 0 else { return }

        // Build 24-byte frame: 16B ZbIpcHeader + 8B UiDetach(ui_pid: u32, exit_deadline_ms: u32).
        var frame = [UInt8](repeating: 0, count: 24)
        writeU16LE(&frame, offset: 0, value: ipcMagic)
        frame[2] = ipcVersion
        frame[3] = 0
        writeU16LE(&frame, offset: 4, value: ipcMsgUiDetach)
        writeU16LE(&frame, offset: 6, value: 0)
        writeU32LE(&frame, offset: 8, value: 1)
        writeU32LE(&frame, offset: 12, value: 8)
        writeU32LE(&frame, offset: 16, value: UInt32(getpid()))
        writeU32LE(&frame, offset: 20, value: exitDeadlineMs)

        let sent = frame.withUnsafeBytes { rawBuf -> Int in
            guard let base = rawBuf.baseAddress else { return -1 }
            return Darwin.send(fd, base, frame.count, 0)
        }
        guard sent == frame.count else { return }

        // Read mandatory 16B header + 8B UiDetach ACK before closing socket.
        var ackBuf = [UInt8](repeating: 0, count: 24)
        _ = ackBuf.withUnsafeMutableBytes { rawBuf -> Int in
            guard let base = rawBuf.baseAddress else { return -1 }
            return Darwin.recv(fd, base, 24, MSG_WAITALL)
        }
    }

    private static func writeU16LE(_ buf: inout [UInt8], offset: Int, value: UInt16) {
        buf[offset] = UInt8(value & 0xFF)
        buf[offset + 1] = UInt8((value >> 8) & 0xFF)
    }

    private static func writeU32LE(_ buf: inout [UInt8], offset: Int, value: UInt32) {
        buf[offset] = UInt8(value & 0xFF)
        buf[offset + 1] = UInt8((value >> 8) & 0xFF)
        buf[offset + 2] = UInt8((value >> 16) & 0xFF)
        buf[offset + 3] = UInt8((value >> 24) & 0xFF)
    }
}
