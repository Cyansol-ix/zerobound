import ApplicationServices
import AudioToolbox
import AVFoundation
import Cocoa
import CoreAudio
import CoreGraphics
import CoreImage
import CoreMedia
import CoreVideo
import Darwin
import FlutterMacOS
import Foundation
import IOKit
import IOKit.hidsystem
import IOKit.pwr_mgt
import Metal
import ScreenCaptureKit
import VideoToolbox

/// High-frame-rate (60-120 FPS) macOS live desktop host running inside `ZeroBound.app`
/// (`com.zerobound.zbUi`) so macOS TCC Screen Recording and Accessibility (`CGEventPost`)
/// match the app bundle 100%.
///
/// Key invariants:
/// - NEVER triggers unsolicited macOS Screen Recording or Accessibility system popups on incoming
///   connections (strictly uses read-only `CGPreflightScreenCaptureAccess()` and returns `ZBPM`
///   to the viewer if Screen Recording is not granted yet).
/// - Caches `SCDisplay` across sessions so `SCShareableContent` is not re-queried unnecessarily.
/// - Injects remote mouse/wheel/keyboard via `CGEventSource(.hidSystemState)` with
///   `localEventsSuppressionInterval = 0.0` on `.cgSessionEventTap`, preserving click state and
///   modifier flags and releasing all held buttons/keys cleanly on disconnect.
@available(macOS 12.3, *)
final class MacLiveHost: NSObject {
    static let shared = MacLiveHost()

    private let listenQueue = DispatchQueue(label: "com.zerobound.livehost.listen", qos: .userInteractive)
    private let sessionsLock = NSLock()
    private var activeSessions: [ObjectIdentifier: MacLiveSession] = [:]
    private let displayLock = NSLock()
    private var cachedMainDisplay: SCDisplay?
    private let workspaceLock = NSLock()
    private var cachedFrontmostPid: pid_t = 0
    private var frontmostEpoch: UInt64 = 0
    private var cachedDockPid: pid_t = 0
    private var cachedFinderPid: pid_t = 0
    private var cachedVisibleRectCG: CGRect = .zero
    private var workspaceObserver: NSObjectProtocol?
    private var screenObserver: NSObjectProtocol?
    private var listenFd: Int32 = -1
    private var started = false

    func startIfMainApp(port: UInt16 = 47990) {
        if ProcessInfo.processInfo.environment["ZB_VIEWER_MODE"] == "1" {
            return
        }
        guard !started else { return }
        started = true
        refreshWorkspaceMetadataOnMain()
        workspaceObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didActivateApplicationNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            if let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication {
                self?.setFrontmostPid(app.processIdentifier)
            } else {
                self?.refreshWorkspaceMetadataOnMain()
            }
        }
        screenObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didChangeScreenParametersNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            self?.refreshWorkspaceMetadataOnMain()
        }
        listenQueue.async { [weak self] in
            self?.runAcceptLoop(port: port)
        }
    }

    fileprivate func refreshWorkspaceMetadataOnMain() {
        let frontPid = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        let dockPid = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.dock").first?.processIdentifier ?? 0
        let finderPid = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.finder").first?.processIdentifier ?? 0
        var visCG = CGRect.zero
        if let mainScr = NSScreen.screens.first {
            let full = mainScr.frame
            let vis = mainScr.visibleFrame
            // Convert AppKit bottom-left visibleFrame to CoreGraphics top-left display coords
            visCG = CGRect(
                x: vis.origin.x - full.origin.x,
                y: full.maxY - vis.maxY,
                width: vis.width,
                height: vis.height
            )
        }
        workspaceLock.lock()
        if frontPid > 0 && frontPid != cachedFrontmostPid {
            cachedFrontmostPid = frontPid
            frontmostEpoch &+= 1
        }
        if dockPid > 0 { cachedDockPid = dockPid }
        if finderPid > 0 { cachedFinderPid = finderPid }
        if visCG.width > 1 && visCG.height > 1 { cachedVisibleRectCG = visCG }
        workspaceLock.unlock()
    }

    fileprivate func setFrontmostPid(_ pid: pid_t) {
        guard pid > 0 else { return }
        workspaceLock.lock()
        if pid != cachedFrontmostPid {
            cachedFrontmostPid = pid
            frontmostEpoch &+= 1
        }
        workspaceLock.unlock()
    }

    fileprivate func getFrontmostPid() -> pid_t {
        workspaceLock.lock()
        let v = cachedFrontmostPid
        workspaceLock.unlock()
        return v
    }

    fileprivate func getFrontmostState() -> (pid: pid_t, epoch: UInt64) {
        workspaceLock.lock()
        let state = (cachedFrontmostPid, frontmostEpoch)
        workspaceLock.unlock()
        return state
    }

    fileprivate func getWorkspaceFallbackTargets() -> (dockPid: pid_t, finderPid: pid_t, visibleRectCG: CGRect) {
        workspaceLock.lock()
        let res = (cachedDockPid, cachedFinderPid, cachedVisibleRectCG)
        workspaceLock.unlock()
        return res
    }

    fileprivate func getCachedDisplay() -> SCDisplay? {
        displayLock.lock()
        let d = cachedMainDisplay
        displayLock.unlock()
        return d
    }

    fileprivate func setCachedDisplay(_ display: SCDisplay?) {
        displayLock.lock()
        cachedMainDisplay = display
        displayLock.unlock()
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
            // Generous 2 MB send buffer + DSCP EF (0xB8) prevents burst stalling at 2K@100fps High Profile
            var sndBuf: Int32 = 2 * 1024 * 1024
            setsockopt(clientFd, SOL_SOCKET, SO_SNDBUF, &sndBuf, socklen_t(MemoryLayout<Int32>.size))
            var tos: Int32 = 0xB8
            setsockopt(clientFd, IPPROTO_IP, IP_TOS, &tos, socklen_t(MemoryLayout<Int32>.size))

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

/// Bit-exact H.264 Annex-E SPS VUI injector: VideoToolbox High/Main/Baseline SPS omits
/// `bitstream_restriction_flag` (`vui = 0`), causing Windows MediaFoundation `CLSID_CMSH264DecoderMFT`
/// to buffer 4+ frames in its DPB reorder queue (stutter + lag!). Injecting explicit BT.709 Studio
/// Range VUI + `max_num_reorder_frames = 0` + `max_dec_frame_buffering = max(1, max_num_ref_frames)`
/// unlocks razor-sharp High Profile (CABAC + 8x8 DCT) with true 0-frame decoder latency!
private enum H264SpsLowLatencyPatcher {
    private final class BitReader {
        let bytes: [UInt8]
        var bitOffset: Int = 0
        var overflow: Bool = false

        init(_ bytes: [UInt8]) { self.bytes = bytes }

        func readBits(_ count: Int) -> UInt32 {
            var val: UInt32 = 0
            for _ in 0..<count {
                let byteIdx = bitOffset >> 3
                if byteIdx >= bytes.count {
                    overflow = true
                    return 0
                }
                let shift = 7 - (bitOffset & 7)
                val = (val << 1) | UInt32((bytes[byteIdx] >> shift) & 1)
                bitOffset += 1
            }
            return val
        }

        func readUE() -> UInt32 {
            var zeros = 0
            while !overflow && readBits(1) == 0 {
                zeros += 1
                if zeros > 31 { overflow = true; return 0 }
            }
            if overflow || zeros == 0 { return 0 }
            return ((1 << zeros) - 1) + readBits(zeros)
        }

        func readSE() -> Int32 {
            let v = readUE()
            return (v & 1) != 0 ? Int32((v + 1) >> 1) : -Int32(v >> 1)
        }
    }

    private final class BitWriter {
        var bits: [UInt8] = []

        func appendBit(_ b: UInt8) { bits.append(b & 1) }

        func appendBits(_ val: UInt32, count: Int) {
            for i in stride(from: count - 1, through: 0, by: -1) {
                bits.append(UInt8((val >> i) & 1))
            }
        }

        func appendUE(_ val: UInt32) {
            let v = val &+ 1
            let bitLen = 32 - v.leadingZeroBitCount
            for _ in 0..<(bitLen - 1) { bits.append(0) }
            appendBits(v, count: bitLen)
        }

        func finishRbsp() -> [UInt8] {
            bits.append(1) // rbsp_stop_one_bit
            while (bits.count & 7) != 0 { bits.append(0) }
            var out = [UInt8](repeating: 0, count: bits.count >> 3)
            for i in 0..<out.count {
                var b: UInt8 = 0
                for j in 0..<8 {
                    b = (b << 1) | bits[(i << 3) + j]
                }
                out[i] = b
            }
            return out
        }
    }

    static func patchSps(_ nal: Data) -> Data {
        let raw = [UInt8](nal)
        guard raw.count >= 5, (raw[0] & 0x1F) == 7 else { return nal }
        // 1. Unescape emulation-prevention 0x00 0x00 0x03 bytes from RBSP
        var rbsp: [UInt8] = []
        rbsp.reserveCapacity(raw.count)
        var i = 1
        while i < raw.count {
            if i + 2 < raw.count && raw[i] == 0 && raw[i + 1] == 0 && raw[i + 2] == 3 {
                rbsp.append(0)
                rbsp.append(0)
                i += 3
            } else {
                rbsp.append(raw[i])
                i += 1
            }
        }

        // 2. Parse SPS fields up to `vui_parameters_present_flag`
        let r = BitReader(rbsp)
        let profileIdc = r.readBits(8)
        _ = r.readBits(8) // constraint_set_flags
        _ = r.readBits(8) // level_idc
        _ = r.readUE()    // seq_parameter_set_id

        let highProfiles: Set<UInt32> = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134]
        if highProfiles.contains(profileIdc) {
            let chromaFormatIdc = r.readUE()
            if chromaFormatIdc == 3 { _ = r.readBits(1) }
            _ = r.readUE() // bit_depth_luma_minus8
            _ = r.readUE() // bit_depth_chroma_minus8
            _ = r.readBits(1) // qpprime_y_zero_transform_bypass_flag
            if r.readBits(1) == 1 { // seq_scaling_matrix_present_flag
                let count = (chromaFormatIdc == 3) ? 12 : 8
                for idx in 0..<count {
                    if r.readBits(1) == 1 {
                        let size = (idx < 6) ? 16 : 64
                        var lastScale: Int32 = 8
                        var nextScale: Int32 = 8
                        for _ in 0..<size {
                            if nextScale != 0 {
                                nextScale = (lastScale + r.readSE() + 256) % 256
                            }
                            lastScale = (nextScale == 0) ? lastScale : nextScale
                        }
                    }
                }
            }
        }

        _ = r.readUE() // log2_max_frame_num_minus4
        let pocType = r.readUE()
        if pocType == 0 {
            _ = r.readUE()
        } else if pocType == 1 {
            _ = r.readBits(1)
            _ = r.readSE()
            _ = r.readSE()
            let cycleLen = r.readUE()
            for _ in 0..<min(cycleLen, 256) { _ = r.readSE() }
        }
        let maxNumRefFrames = r.readUE()
        _ = r.readBits(1) // gaps_in_frame_num_value_allowed_flag
        _ = r.readUE()    // pic_width_in_mbs_minus1
        _ = r.readUE()    // pic_height_in_map_units_minus1
        if r.readBits(1) == 0 { // frame_mbs_only_flag
            _ = r.readBits(1)   // mb_adaptive_frame_field_flag
        }
        _ = r.readBits(1) // direct_8x8_inference_flag
        if r.readBits(1) == 1 { // frame_cropping_flag
            _ = r.readUE(); _ = r.readUE(); _ = r.readUE(); _ = r.readUE()
        }

        let vuiBitPos = r.bitOffset
        guard !r.overflow, vuiBitPos > 24, vuiBitPos <= rbsp.count * 8 else {
            return nal
        }

        // 3. Copy exact pre-VUI bits verbatim and append low-latency BT.709 Studio VUI
        let w = BitWriter()
        w.bits.reserveCapacity(vuiBitPos + 128)
        for bIdx in 0..<vuiBitPos {
            let bit = (rbsp[bIdx >> 3] >> (7 - (bIdx & 7))) & 1
            w.appendBit(bit)
        }
        w.appendBit(1)           // vui_parameters_present_flag = 1
        w.appendBit(0)           // aspect_ratio_info_present_flag = 0
        w.appendBit(0)           // overscan_info_present_flag = 0
        w.appendBit(1)           // video_signal_type_present_flag = 1
        w.appendBits(5, count: 3)// video_format = 5 (Unspecified)
        w.appendBit(0)           // video_full_range_flag = 0 (Studio 16..235)
        w.appendBit(1)           // colour_description_present_flag = 1
        w.appendBits(1, count: 8)// colour_primaries = 1 (BT.709)
        w.appendBits(1, count: 8)// transfer_characteristics = 1 (BT.709)
        w.appendBits(1, count: 8)// matrix_coefficients = 1 (BT.709)
        w.appendBit(0)           // chroma_loc_info_present_flag = 0
        w.appendBit(0)           // timing_info_present_flag = 0
        w.appendBit(0)           // nal_hrd_parameters_present_flag = 0
        w.appendBit(0)           // vcl_hrd_parameters_present_flag = 0
        w.appendBit(0)           // pic_struct_present_flag = 0
        w.appendBit(1)           // bitstream_restriction_flag = 1
        w.appendBit(1)           // motion_vectors_over_pic_boundaries_flag = 1
        w.appendUE(0)            // max_bytes_per_pic_denom = 0
        w.appendUE(0)            // max_bits_per_mb_denom = 0
        w.appendUE(16)           // log2_max_mv_length_horizontal = 16
        w.appendUE(16)           // log2_max_mv_length_vertical = 16
        w.appendUE(0)            // max_num_reorder_frames = 0 (ZERO DPB reorder latency!)
        w.appendUE(max(1, maxNumRefFrames)) // max_dec_frame_buffering >= max_num_ref_frames

        let newRbsp = w.finishRbsp()
        // 4. Re-apply emulation-prevention 0x00 0x00 0x03 escaping
        var escaped: [UInt8] = [raw[0]]
        escaped.reserveCapacity(newRbsp.count + 4)
        var zeroRun = 0
        for b in newRbsp {
            if zeroRun >= 2 && b <= 3 {
                escaped.append(3)
                zeroRun = 0
            }
            escaped.append(b)
            zeroRun = (b == 0) ? (zeroRun + 1) : 0
        }
        return Data(escaped)
    }
}

/// Read-only CoreGraphics / IOKit cursor & event-tap diagnostics plus zero-warning dynamic loader
/// for `IOHIDPostEvent`. Never calls any TCC-prompting API (`IOHIDRequestAccess` / `CGRequest*`).
@available(macOS 12.3, *)
private enum MacInputBridge {
    typealias FnCursorIsVisible = @convention(c) () -> boolean_t
    typealias FnIOHIDPostEvent = @convention(c) (
        io_connect_t,
        UInt32,
        IOGPoint,
        UnsafePointer<NXEventData>,
        UInt32,
        IOOptionBits,
        IOOptionBits
    ) -> kern_return_t

    struct HitWindow {
        let pid: pid_t
        let windowId: CGWindowID
        let layer: Int
        var bounds: CGRect
        let isWindowServer: Bool
    }

    enum AxDragMode {
        case move
        case resize(left: Bool, right: Bool, top: Bool, bottom: Bool)
    }

    struct AxWindowDragSession {
        let axWindow: AXUIElement?
        let windowId: CGWindowID
        let isOwnProcess: Bool
        let mode: AxDragMode
        let initialOrigin: CGPoint
        let initialSize: CGSize
        let downPt: CGPoint
        let requireStuckCheck: Bool
        var activated: Bool
    }

    private static let nonDraggableAxRoles: Set<String> = [
        "AXButton", "AXTextField", "AXTextArea", "AXComboBox", "AXSearchField",
        "AXTab", "AXTabGroup", "AXTabButton", "AXRadioButton", "AXPopUpButton",
        "AXMenuButton", "AXMenuItem", "AXCheckBox", "AXSlider", "AXScrollBar",
        "AXLink", "AXWebArea", "AXImage", "AXTable", "AXOutline", "AXList",
        "AXCell", "AXRow", "AXSegmentedControl", "AXIncrementor", "AXColorWell",
        "AXDisclosureTriangle",
    ]

    private static func copyAxString(_ el: AXUIElement, _ attr: String) -> String? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attr as CFString, &val) == .success,
              let s = val as? String else {
            return nil
        }
        return s
    }

    private static func copyAxPoint(_ el: AXUIElement, _ attr: String) -> CGPoint? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attr as CFString, &val) == .success,
              let cf = val, CFGetTypeID(cf) == AXValueGetTypeID() else {
            return nil
        }
        let axVal = unsafeBitCast(cf, to: AXValue.self)
        var pt = CGPoint.zero
        return AXValueGetValue(axVal, .cgPoint, &pt) ? pt : nil
    }

    private static func copyAxSize(_ el: AXUIElement, _ attr: String) -> CGSize? {
        var val: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attr as CFString, &val) == .success,
              let cf = val, CFGetTypeID(cf) == AXValueGetTypeID() else {
            return nil
        }
        let axVal = unsafeBitCast(cf, to: AXValue.self)
        var sz = CGSize.zero
        return AXValueGetValue(axVal, .cgSize, &sz) ? sz : nil
    }

    private static func isAxAttrSettable(_ el: AXUIElement, _ attr: String) -> Bool {
        var settable = DarwinBoolean(false)
        return AXUIElementIsAttributeSettable(el, attr as CFString, &settable) == .success && settable.boolValue
    }

    /// Prepares an Accessibility (`AXUIElement`) window move/resize session when LMB is pressed
    /// on a window's titlebar or resize border. Enables 120 FPS window dragging/resizing even
    /// when `directPidMode` (`CGEventPostToPid`) is active or WindowServer rejects synthetic drags.
    static func prepareAxWindowDrag(at pt: CGPoint, hit: HitWindow?, requireStuckCheck: Bool) -> AxWindowDragSession? {
        guard AXIsProcessTrusted(),
              let h = hit,
              h.pid > 0,
              h.layer == 0,
              !h.isWindowServer,
              h.bounds.width >= 80.0,
              h.bounds.height >= 40.0 else {
            return nil
        }
        let nearLeft = abs(pt.x - h.bounds.minX) <= 7.0
        let nearRight = abs(pt.x - h.bounds.maxX) <= 7.0
        let nearTop = abs(pt.y - h.bounds.minY) <= 5.0
        let nearBottom = abs(pt.y - h.bounds.maxY) <= 7.0
        let isResize = nearLeft || nearRight || nearTop || nearBottom

        if !isResize {
            // Only arm titlebar move within standard titlebar chrome, excluding traffic-light buttons.
            let inOuterStrip = pt.y >= h.bounds.minY && pt.y <= (h.bounds.minY + 52.0)
            let onTrafficLights = pt.x < (h.bounds.minX + 76.0) && pt.y < (h.bounds.minY + 34.0)
            guard inOuterStrip && !onTrafficLights else { return nil }
        }

        // CRITICAL: Never invoke `AXUIElement*` on `ownPid` from a background queue!
        // HIServices bypasses Mach IPC for same-PID targets and calls AppKit synchronously on
        // the caller thread, triggering `Must only be used from the main thread` (`SIGTRAP`).
        // Move/resize our own NSWindow directly via `DispatchQueue.main.async` instead.
        if h.pid == ownPid {
            guard h.windowId != 0 else { return nil }
            if !isResize && pt.y > (h.bounds.minY + 44.0) {
                return nil
            }
            let mode: AxDragMode = isResize
                ? .resize(left: nearLeft, right: nearRight, top: nearTop, bottom: nearBottom)
                : .move
            return AxWindowDragSession(
                axWindow: nil,
                windowId: h.windowId,
                isOwnProcess: true,
                mode: mode,
                initialOrigin: h.bounds.origin,
                initialSize: h.bounds.size,
                downPt: pt,
                requireStuckCheck: requireStuckCheck,
                activated: false
            )
        }

        let appAx = AXUIElementCreateApplication(h.pid)
        AXUIElementSetMessagingTimeout(appAx, 0.04)

        var hitElem: AXUIElement?
        let elemStatus = AXUIElementCopyElementAtPosition(appAx, Float(pt.x), Float(pt.y), &hitElem)
        var axWin: AXUIElement?
        if elemStatus == .success, let el = hitElem {
            // Enforce per-element 40ms AX IPC timeout so hung apps never stall inputQueue.
            AXUIElementSetMessagingTimeout(el, 0.04)
            let role = copyAxString(el, kAXRoleAttribute) ?? ""
            if !isResize {
                if nonDraggableAxRoles.contains(role) {
                    return nil
                }
                if role == "AXStaticText" {
                    if pt.y > (h.bounds.minY + 36.0) {
                        return nil
                    }
                    var parentRef: CFTypeRef?
                    if AXUIElementCopyAttributeValue(el, kAXParentAttribute as CFString, &parentRef) == .success,
                       let pf = parentRef, CFGetTypeID(pf) == AXUIElementGetTypeID() {
                        let parentEl = unsafeBitCast(pf, to: AXUIElement.self)
                        AXUIElementSetMessagingTimeout(parentEl, 0.04)
                        let parentRole = copyAxString(parentEl, kAXRoleAttribute) ?? ""
                        if nonDraggableAxRoles.contains(parentRole) {
                            return nil
                        }
                    }
                }
                // For generic container roles (`AXWindow`/`AXGroup`), keep strictly inside the top
                // 36pt titlebar strip so browser URL bars & editor tabs below y+36 are never captured.
                if role != "AXTitleBar" && role != "AXToolbar" && pt.y > (h.bounds.minY + 36.0) {
                    return nil
                }
            }
            if role == "AXWindow" {
                axWin = el
            } else {
                var winRef: CFTypeRef?
                if AXUIElementCopyAttributeValue(el, kAXWindowAttribute as CFString, &winRef) == .success,
                   let wf = winRef, CFGetTypeID(wf) == AXUIElementGetTypeID() {
                    axWin = unsafeBitCast(wf, to: AXUIElement.self)
                }
            }
        }
        // Fallback: match the target window by live bounds inside app's AXWindows list.
        if axWin == nil {
            if !isResize && pt.y > (h.bounds.minY + 36.0) {
                return nil
            }
            var winsRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(appAx, kAXWindowsAttribute as CFString, &winsRef) == .success,
               let wins = winsRef as? [AXUIElement] {
                for w in wins {
                    AXUIElementSetMessagingTimeout(w, 0.04)
                    if let wp = copyAxPoint(w, kAXPositionAttribute),
                       let ws = copyAxSize(w, kAXSizeAttribute),
                       abs(wp.x - h.bounds.origin.x) <= 6.0,
                       abs(wp.y - h.bounds.origin.y) <= 6.0,
                       abs(ws.width - h.bounds.width) <= 8.0,
                       abs(ws.height - h.bounds.height) <= 8.0 {
                        axWin = w
                        break
                    }
                }
            }
        }
        guard let targetWin = axWin else { return nil }
        AXUIElementSetMessagingTimeout(targetWin, 0.04)
        guard let curOrigin = copyAxPoint(targetWin, kAXPositionAttribute),
              let curSize = copyAxSize(targetWin, kAXSizeAttribute),
              curSize.width >= 60.0, curSize.height >= 40.0 else {
            return nil
        }

        let mode: AxDragMode
        if isResize {
            guard isAxAttrSettable(targetWin, kAXSizeAttribute) else { return nil }
            mode = .resize(left: nearLeft, right: nearRight, top: nearTop, bottom: nearBottom)
        } else {
            guard isAxAttrSettable(targetWin, kAXPositionAttribute) else { return nil }
            mode = .move
        }

        return AxWindowDragSession(
            axWindow: targetWin,
            windowId: h.windowId,
            isOwnProcess: false,
            mode: mode,
            initialOrigin: curOrigin,
            initialSize: curSize,
            downPt: pt,
            requireStuckCheck: requireStuckCheck,
            activated: false
        )
    }

    enum AxDragUpdateResult {
        case waiting
        case applied(CGRect)
        case cancelledByNative
    }

    private static func applyOwnWindowFrameOnMain(windowId: CGWindowID, cgRect: CGRect) {
        let primaryH = CGDisplayBounds(CGMainDisplayID()).height
        let appKitRect = NSRect(
            x: cgRect.origin.x,
            y: primaryH - (cgRect.origin.y + cgRect.size.height),
            width: cgRect.size.width,
            height: cgRect.size.height
        )
        DispatchQueue.main.async {
            guard let win = NSApp.window(withWindowNumber: Int(windowId)),
                  !win.styleMask.contains(.fullScreen) else {
                return
            }
            win.setFrame(appKitRect, display: true)
        }
    }

    static func updateAxWindowDrag(
        _ drag: inout AxWindowDragSession,
        currentPt pt: CGPoint,
        displayBounds: CGRect
    ) -> AxDragUpdateResult {
        let dx = pt.x - drag.downPt.x
        let dy = pt.y - drag.downPt.y
        if !drag.activated {
            let threshold: CGFloat = drag.requireStuckCheck ? 12.0 : 3.0
            guard hypot(dx, dy) >= threshold else { return .waiting }
            if let live = liveBounds(forWindowId: drag.windowId) {
                let movedNative = hypot(live.origin.x - drag.initialOrigin.x, live.origin.y - drag.initialOrigin.y)
                let resizedNative = abs(live.width - drag.initialSize.width) + abs(live.height - drag.initialSize.height)
                if movedNative >= 2.0 || resizedNative >= 2.0 {
                    return .cancelledByNative
                }
            }
            drag.activated = true
        }

        switch drag.mode {
        case .move:
            let minY = displayBounds.origin.y + 24.0
            var newOrigin = CGPoint(
                x: (drag.initialOrigin.x + dx).rounded(),
                y: max(minY, (drag.initialOrigin.y + dy).rounded())
            )
            let nextRect = CGRect(origin: newOrigin, size: drag.initialSize)
            if drag.isOwnProcess {
                applyOwnWindowFrameOnMain(windowId: drag.windowId, cgRect: nextRect)
            } else if let axWin = drag.axWindow, let posVal = AXValueCreate(.cgPoint, &newOrigin) {
                AXUIElementSetAttributeValue(axWin, kAXPositionAttribute as CFString, posVal)
            }
            return .applied(nextRect)

        case .resize(let left, let right, let top, let bottom):
            var newOrigin = drag.initialOrigin
            var newSize = drag.initialSize
            let minW: CGFloat = 200.0
            let minH: CGFloat = 120.0
            if right {
                newSize.width = max(minW, (drag.initialSize.width + dx).rounded())
            } else if left {
                let maxShift = drag.initialSize.width - minW
                let shift = min(maxShift, dx.rounded())
                newOrigin.x = drag.initialOrigin.x + shift
                newSize.width = drag.initialSize.width - shift
            }
            if bottom {
                newSize.height = max(minH, (drag.initialSize.height + dy).rounded())
            } else if top {
                let maxShift = drag.initialSize.height - minH
                let shift = min(maxShift, dy.rounded())
                newOrigin.y = max(displayBounds.origin.y + 24.0, drag.initialOrigin.y + shift)
                newSize.height = max(minH, drag.initialSize.height - (newOrigin.y - drag.initialOrigin.y))
            }
            let nextRect = CGRect(origin: newOrigin, size: newSize)
            if drag.isOwnProcess {
                applyOwnWindowFrameOnMain(windowId: drag.windowId, cgRect: nextRect)
            } else if let axWin = drag.axWindow {
                if left || top, let posVal = AXValueCreate(.cgPoint, &newOrigin) {
                    AXUIElementSetAttributeValue(axWin, kAXPositionAttribute as CFString, posVal)
                }
                if let sizeVal = AXValueCreate(.cgSize, &newSize) {
                    AXUIElementSetAttributeValue(axWin, kAXSizeAttribute as CFString, sizeVal)
                }
            }
            return .applied(nextRect)
        }
    }

    static let ownPid: pid_t = getpid()
    // CoreGraphics CGEventField 51 maps directly to NSEvent.windowNumber across CGEventPostToPid.
    static let windowNumberEventField = CGEventField(rawValue: 51)
    // RTLD_DEFAULT ((void *)-2) searches already-linked CoreGraphics & IOKit without leaking dlopen handles
    private static let rtldDefault = UnsafeMutableRawPointer(bitPattern: -2)

    private static let fnCursorIsVisible: FnCursorIsVisible? = {
        guard let sym = dlsym(rtldDefault, "CGCursorIsVisible") else { return nil }
        return unsafeBitCast(sym, to: FnCursorIsVisible.self)
    }()

    private static let fnIOHIDPostEvent: FnIOHIDPostEvent? = {
        guard let sym = dlsym(rtldDefault, "IOHIDPostEvent") else { return nil }
        return unsafeBitCast(sym, to: FnIOHIDPostEvent.self)
    }()

    static func isCursorVisible() -> Bool {
        guard let fn = fnCursorIsVisible else { return true }
        return fn() != 0
    }

    /// Returns true if another running process (e.g. software KVM or cursor-hiding utility) has an
    /// enabled active `kCGSessionEventTap` filter (`loc=1`, `opt=0`) intercepting mouse input.
    /// Pure read-only CoreGraphics query — requires zero TCC permissions and never prompts.
    static func hasActiveExternalSessionMouseTap() -> Bool {
        var count: UInt32 = 0
        guard CGGetEventTapList(0, nil, &count) == .success, count > 0 else {
            return false
        }
        // Over-allocate to avoid TOCTOU truncation if a new tap registers between calls
        let capacity = Int(count) + 8
        var taps = [CGEventTapInformation](repeating: CGEventTapInformation(), count: capacity)
        var actualCount = UInt32(capacity)
        guard CGGetEventTapList(actualCount, &taps, &actualCount) == .success else {
            return false
        }
        let mouseMask: CGEventMask =
            (1 << CGEventType.mouseMoved.rawValue) |
            (1 << CGEventType.leftMouseDown.rawValue) |
            (1 << CGEventType.leftMouseUp.rawValue)
        let n = min(Int(actualCount), taps.count)
        for i in 0..<n {
            let t = taps[i]
            if t.enabled &&
                t.tappingProcess != ownPid &&
                t.tapPoint == .cgSessionEventTap &&
                t.options == .defaultTap &&
                (t.eventsOfInterest & mouseMask) != 0 {
                return true
            }
        }
        return false
    }

    /// Front-to-back window hit-test at global CG display coordinate `pt`, with Dock & Desktop fallbacks.
    static func hitTestWindow(at pt: CGPoint, displayBounds: CGRect) -> HitWindow? {
        let fb = MacLiveHost.shared.getWorkspaceFallbackTargets()
        if let list = CGWindowListCopyWindowInfo(
            [.optionOnScreenOnly, .excludeDesktopElements],
            kCGNullWindowID
        ) as? [[String: Any]] {
            for info in list {
                let alpha = info[kCGWindowAlpha as String] as? Double ?? 0.0
                if alpha <= 0.01 { continue }
                guard let boundsDict = info[kCGWindowBounds as String] as? [String: Any],
                      let rect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary),
                      rect.width > 1.0, rect.height > 1.0,
                      rect.contains(pt) else {
                    continue
                }
                let pid = info[kCGWindowOwnerPID as String] as? pid_t ?? 0
                if pid <= 0 { continue }
                let layer = info[kCGWindowLayer as String] as? Int ?? 0
                let owner = info[kCGWindowOwnerName as String] as? String ?? ""
                let name = info[kCGWindowName as String] as? String ?? ""
                // Ignore Window Server cursor/compositor overlays above popup menus (layer > 105)
                if owner == "Window Server" && layer > 105 { continue }
                // Ignore the Dock's full-screen transparent hit-pass layer (layer 20 covering entire display)
                if layer == 20 &&
                    ((fb.dockPid > 0 && pid == fb.dockPid) || name == "Dock") &&
                    rect.width >= displayBounds.width - 2.0 &&
                    rect.height >= displayBounds.height - 2.0 {
                    continue
                }
                let wid = info[kCGWindowNumber as String] as? CGWindowID ?? 0
                return HitWindow(
                    pid: pid,
                    windowId: wid,
                    layer: layer,
                    bounds: rect,
                    isWindowServer: (owner == "Window Server")
                )
            }
        }
        // Pass 2: point is on the Dock strip or bare Finder desktop
        let inDockStrip: Bool = {
            if fb.visibleRectCG.width > 1 && fb.visibleRectCG.height > 1 {
                let inMenuBar = pt.y < fb.visibleRectCG.minY
                return !inMenuBar && !fb.visibleRectCG.contains(pt)
            }
            return pt.y >= (displayBounds.maxY - 76.0)
        }()
        if inDockStrip && fb.dockPid > 0 {
            return HitWindow(pid: fb.dockPid, windowId: 0, layer: 20, bounds: .zero, isWindowServer: false)
        }
        if fb.finderPid > 0 {
            return HitWindow(pid: fb.finderPid, windowId: 0, layer: -1, bounds: .zero, isWindowServer: false)
        }
        let frontPid = MacLiveHost.shared.getFrontmostPid()
        if frontPid > 0 {
            return HitWindow(pid: frontPid, windowId: 0, layer: 0, bounds: .zero, isWindowServer: false)
        }
        return nil
    }

    /// Queries the current live screen bounds of a single window (~0.18ms warm) so active window
    /// titlebar/resize drags never suffer coordinate drift from stale mouseDown bounds.
    static func liveBounds(forWindowId wid: CGWindowID) -> CGRect? {
        guard wid != 0,
              let list = CGWindowListCopyWindowInfo([.optionIncludingWindow], wid) as? [[String: Any]],
              let info = list.first,
              let boundsDict = info[kCGWindowBounds as String] as? [String: Any],
              let rect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary),
              rect.width > 1.0, rect.height > 1.0 else {
            return nil
        }
        return rect
    }

    static func isWindowOnScreen(_ wid: CGWindowID) -> Bool {
        guard wid != 0,
              let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .optionIncludingWindow], wid) as? [[String: Any]],
              let info = list.first else {
            return false
        }
        let alpha = info[kCGWindowAlpha as String] as? Double ?? 0.0
        return alpha > 0.01
    }

    /// Finds the primary visible main window ID owned by `pid` (for keyboard delivery in `directPidMode`),
    /// skipping 1x1 off-screen helper windows and menu-bar status-item windows (`layer >= 20`).
    static func topWindowId(forPid pid: pid_t) -> CGWindowID {
        guard pid > 0,
              let list = CGWindowListCopyWindowInfo(
                  [.optionOnScreenOnly, .excludeDesktopElements],
                  kCGNullWindowID
              ) as? [[String: Any]] else {
            return 0
        }
        var fallbackNormalSmall: CGWindowID = 0
        var fallbackPanelLarge: CGWindowID = 0
        var fallbackPanelSmall: CGWindowID = 0
        for info in list {
            guard (info[kCGWindowOwnerPID as String] as? pid_t) == pid else { continue }
            let alpha = info[kCGWindowAlpha as String] as? Double ?? 0.0
            if alpha <= 0.01 { continue }
            guard let boundsDict = info[kCGWindowBounds as String] as? [String: Any],
                  let rect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary),
                  rect.width > 1.0, rect.height > 1.0 else {
                continue
            }
            let layer = info[kCGWindowLayer as String] as? Int ?? 0
            if layer < 0 || layer >= 20 { continue }
            guard let wid = info[kCGWindowNumber as String] as? CGWindowID, wid != 0 else { continue }
            let isSubstantial = rect.width >= 50.0 && rect.height >= 50.0
            if layer == 0 {
                if isSubstantial { return wid }
                if fallbackNormalSmall == 0 { fallbackNormalSmall = wid }
            } else {
                if isSubstantial && fallbackPanelLarge == 0 { fallbackPanelLarge = wid }
                if fallbackPanelSmall == 0 { fallbackPanelSmall = wid }
            }
        }
        if fallbackNormalSmall != 0 { return fallbackNormalSmall }
        if fallbackPanelLarge != 0 { return fallbackPanelLarge }
        return fallbackPanelSmall
    }

    private static func nsModifierFlags(from cg: CGEventFlags) -> NSEvent.ModifierFlags {
        var out: NSEvent.ModifierFlags = []
        if cg.contains(.maskControl) { out.insert(.control) }
        if cg.contains(.maskShift) { out.insert(.shift) }
        if cg.contains(.maskAlternate) { out.insert(.option) }
        if cg.contains(.maskCommand) { out.insert(.command) }
        return out
    }

    private static func nsEventType(from cg: CGEventType) -> NSEvent.EventType? {
        switch cg {
        case .mouseMoved: return .mouseMoved
        case .leftMouseDown: return .leftMouseDown
        case .leftMouseUp: return .leftMouseUp
        case .leftMouseDragged: return .leftMouseDragged
        case .rightMouseDown: return .rightMouseDown
        case .rightMouseUp: return .rightMouseUp
        case .rightMouseDragged: return .rightMouseDragged
        case .otherMouseDown: return .otherMouseDown
        case .otherMouseUp: return .otherMouseUp
        case .otherMouseDragged: return .otherMouseDragged
        default: return nil
        }
    }

    /// Builds a `CGEvent` for direct `CGEventPostToPid` delivery carrying exact `windowNumber` and
    /// window-local coordinates via public `NSEvent.mouseEvent` -> `.cgEvent` so the target app's
    /// AppKit / Chromium / Electron view hierarchy resolves `event.window` and `locationInWindow`.
    static func makeDirectMouseCGEvent(
        cgType: CGEventType,
        button: CGMouseButton,
        globalPt: CGPoint,
        hit: HitWindow?,
        modifiers: CGEventFlags,
        eventNum: Int64,
        clickCount: Int64,
        pressure: Float,
        source: CGEventSource?
    ) -> CGEvent? {
        if let h = hit, h.windowId != 0, h.bounds.width > 1.0, h.bounds.height > 1.0,
           let nsType = nsEventType(from: cgType) {
            let encodedPt: NSPoint
            if h.pid == ownPid {
                encodedPt = NSPoint(
                    x: globalPt.x - h.bounds.origin.x,
                    y: h.bounds.maxY - globalPt.y
                )
            } else {
                // External windows are not in our NSApp window table, so AppKit flips `location.y`
                // against the primary display height; encoding `primaryH - (pt.y - bounds.minY)`
                // makes the receiver reconstruct exact AppKit window-local `bounds.maxY - pt.y`.
                let primaryH = CGDisplayBounds(CGMainDisplayID()).height
                encodedPt = NSPoint(
                    x: globalPt.x - h.bounds.origin.x,
                    y: primaryH - (globalPt.y - h.bounds.origin.y)
                )
            }
            if let ns = NSEvent.mouseEvent(
                with: nsType,
                location: encodedPt,
                modifierFlags: nsModifierFlags(from: modifiers),
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: Int(h.windowId),
                context: nil,
                eventNumber: Int(eventNum),
                clickCount: Int(clickCount),
                pressure: pressure
            ), let cg = ns.cgEvent {
                if cgType != .mouseMoved {
                    cg.setIntegerValueField(.mouseEventButtonNumber, value: Int64(button.rawValue))
                }
                return cg
            }
        }
        let fallback = CGEvent(mouseEventSource: source, mouseType: cgType, mouseCursorPosition: globalPt, mouseButton: button)
        if let cg = fallback, cgType != .mouseMoved {
            cg.setIntegerValueField(.mouseEventButtonNumber, value: Int64(button.rawValue))
        }
        return fallback
    }

    static func openHidSystemIfGranted() -> io_connect_t {
        guard IOHIDCheckAccess(kIOHIDRequestTypePostEvent) == kIOHIDAccessTypeGranted else {
            return 0
        }
        let service = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching(kIOHIDSystemClass))
        guard service != 0 else { return 0 }
        defer { IOObjectRelease(service) }
        var conn: io_connect_t = 0
        guard IOServiceOpen(service, mach_task_self_, UInt32(kIOHIDParamConnectType), &conn) == KERN_SUCCESS else {
            return 0
        }
        return conn
    }

    /// Posts a hardware-level `IOHIDSystem` relative mouse micro-nudge (`kIOHIDSetRelativeCursorPosition`)
    /// so macOS clears `NSCursor.setHiddenUntilMouseMoves(true)` and wakes dormant Mac mini HID state.
    static func postHidRelativeWake(conn: io_connect_t, at pt: CGPoint) {
        guard conn != 0, let post = fnIOHIDPostEvent else { return }
        let gx = Int16(clamping: Int(pt.x.rounded()))
        let gy = Int16(clamping: Int(pt.y.rounded()))
        let loc = IOGPoint(x: gx, y: gy)
        var ev1 = NXEventData()
        ev1.mouseMove.dx = 1
        ev1.mouseMove.dy = 0
        ev1.mouseMove.subType = UInt8(NX_SUBTYPE_DEFAULT)
        _ = withUnsafePointer(to: &ev1) { ptr in
            post(conn, UInt32(NX_MOUSEMOVED), loc, ptr, UInt32(kNXEventDataVersion), 0, IOOptionBits(kIOHIDSetRelativeCursorPosition))
        }
        var ev2 = NXEventData()
        ev2.mouseMove.dx = -1
        ev2.mouseMove.dy = 0
        ev2.mouseMove.subType = UInt8(NX_SUBTYPE_DEFAULT)
        _ = withUnsafePointer(to: &ev2) { ptr in
            post(conn, UInt32(NX_MOUSEMOVED), loc, ptr, UInt32(kNXEventDataVersion), 0, IOOptionBits(kIOHIDSetRelativeCursorPosition))
        }
    }
}

/// Low-latency 48kHz stereo PCM16 ring buffer & CoreAudio output player for MacLiveSession
/// incoming client microphone audio (`0x08`). Automatically prefers an installed virtual audio
/// cable (BlackHole / VB-Cable / ZeroBound) so remote macOS apps receive the client's voice as a
/// system microphone input, falling back cleanly to default speakers (echo-excluded via SCStream).
@available(macOS 12.3, *)
private final class ZBMacHostMicPlayer {
    private let ringLock = NSLock()
    private var ring = [Int16](repeating: 0, count: 16384)
    private var rPos = 0
    private var wPos = 0
    private var count = 0
    private let maxLatencySamples = 6240   // 65ms @ 48kHz stereo
    private let trimTargetSamples = 1920   // 20ms @ 48kHz stereo

    private let engineLock = NSLock()
    private var engineStopped = false
    private var engine: AVAudioEngine?
    private var sourceNode: AVAudioSourceNode?
    private var configObserver: NSObjectProtocol?
    private(set) var routeKind: String
    private(set) var deviceName: String
    private(set) var isStarted: Bool = false

    static func probeRoute() -> (kind: String, name: String, deviceId: AudioDeviceID?) {
        var propAddr = AudioObjectPropertyAddress(
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain
        )
        var dataSize: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &propAddr, 0, nil, &dataSize) == noErr,
              dataSize > 0 else {
            return ("speaker", "", nil)
        }
        let devCount = Int(dataSize) / MemoryLayout<AudioDeviceID>.size
        var devices = [AudioDeviceID](repeating: 0, count: devCount)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &propAddr, 0, nil, &dataSize, &devices) == noErr else {
            return ("speaker", "", nil)
        }
        for devId in devices {
            // Require at least 1 output stream channel
            var outAddr = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyStreamConfiguration,
                mScope: kAudioDevicePropertyScopeOutput,
                mElement: kAudioObjectPropertyElementMain
            )
            var outSize: UInt32 = 0
            if AudioObjectGetPropertyDataSize(devId, &outAddr, 0, nil, &outSize) != noErr || outSize == 0 {
                continue
            }
            let rawBuf = UnsafeMutableRawPointer.allocate(byteCount: Int(outSize), alignment: MemoryLayout<AudioBufferList>.alignment)
            defer { rawBuf.deallocate() }
            let ablPtr = rawBuf.assumingMemoryBound(to: AudioBufferList.self)
            guard AudioObjectGetPropertyData(devId, &outAddr, 0, nil, &outSize, ablPtr) == noErr else {
                continue
            }
            let abl = UnsafeMutableAudioBufferListPointer(ablPtr)
            let outCh = abl.reduce(0) { $0 + Int($1.mNumberChannels) }
            guard outCh > 0 else { continue }

            var nameAddr = AudioObjectPropertyAddress(
                mSelector: kAudioDevicePropertyDeviceNameCFString,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain
            )
            var cfName: Unmanaged<CFString>?
            var nameSize = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
            guard AudioObjectGetPropertyData(devId, &nameAddr, 0, nil, &nameSize, &cfName) == noErr,
                  let name = cfName?.takeRetainedValue() as String? else {
                continue
            }
            let low = name.lowercased()
            if low.contains("blackhole") || low.contains("vb-cable") || low.contains("cable input") || low.contains("zerobound") {
                return ("virtual", name, devId)
            }
        }
        return ("speaker", "系统扬声器", nil)
    }

    init() {
        let probed = ZBMacHostMicPlayer.probeRoute()
        self.routeKind = probed.kind
        self.deviceName = probed.name
        startEngine(preferredDeviceId: probed.deviceId)
    }

    private func startEngine(preferredDeviceId: AudioDeviceID?) {
        func tryStart(deviceId: AudioDeviceID?) -> Bool {
            let eng = AVAudioEngine()
            if let devId = deviceId, let outUnit = eng.outputNode.audioUnit {
                var mutableId = devId
                let st = AudioUnitSetProperty(
                    outUnit,
                    kAudioOutputUnitProperty_CurrentDevice,
                    kAudioUnitScope_Global,
                    0,
                    &mutableId,
                    UInt32(MemoryLayout<AudioDeviceID>.size)
                )
                if st != noErr {
                    return false
                }
            }
            let outHwFmt = eng.outputNode.outputFormat(forBus: 0)
            guard outHwFmt.sampleRate > 0, outHwFmt.channelCount > 0,
                  let fmt = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2) else {
                return false
            }
            let node = AVAudioSourceNode(format: fmt) { [weak self] _, _, frameCount, audioBufferList -> OSStatus in
                let abl = UnsafeMutableAudioBufferListPointer(audioBufferList)
                guard let self = self, abl.count >= 2,
                      let lPtr = abl[0].mData?.assumingMemoryBound(to: Float.self),
                      let rPtr = abl[1].mData?.assumingMemoryBound(to: Float.self) else {
                    for buf in abl {
                        if let d = buf.mData { memset(d, 0, Int(buf.mDataByteSize)) }
                    }
                    return noErr
                }
                let nFrames = Int(frameCount)
                self.ringLock.lock()
                let availFrames = min(nFrames, self.count / 2)
                let cap = self.ring.count
                let scale: Float = 1.0 / 32768.0
                for i in 0..<availFrames {
                    let sL = self.ring[self.rPos]
                    self.rPos = (self.rPos + 1) % cap
                    let sR = self.ring[self.rPos]
                    self.rPos = (self.rPos + 1) % cap
                    lPtr[i] = Float(sL) * scale
                    rPtr[i] = Float(sR) * scale
                }
                self.count -= availFrames * 2
                self.ringLock.unlock()
                if availFrames < nFrames {
                    for i in availFrames..<nFrames {
                        lPtr[i] = 0
                        rPtr[i] = 0
                    }
                }
                return noErr
            }
            eng.attach(node)
            eng.connect(node, to: eng.mainMixerNode, format: fmt)
            engineLock.lock()
            guard !engineStopped else {
                engineLock.unlock()
                eng.stop()
                return false
            }
            do {
                try eng.start()
                self.engine = eng
                self.sourceNode = node
                self.isStarted = true
                self.configObserver = NotificationCenter.default.addObserver(
                    forName: .AVAudioEngineConfigurationChange,
                    object: eng,
                    queue: nil
                ) { [weak self] _ in
                    guard let self = self else { return }
                    self.engineLock.lock()
                    let e = self.engineStopped ? nil : self.engine
                    self.engineLock.unlock()
                    if let e = e, !e.isRunning {
                        try? e.start()
                    }
                }
                engineLock.unlock()
                return true
            } catch {
                engineLock.unlock()
                eng.stop()
                return false
            }
        }

        if let devId = preferredDeviceId {
            if tryStart(deviceId: devId) {
                return
            }
            // Virtual cable failed to open: fall back cleanly to default system speaker.
            self.routeKind = "speaker"
            self.deviceName = "系统扬声器"
        }
        if !tryStart(deviceId: nil) {
            self.routeKind = "none"
            self.deviceName = ""
            self.isStarted = false
        }
    }

    func pushPcm16(channels: Int, data: Data) {
        let sampleCount = data.count / 2
        guard sampleCount > 0 else { return }
        ringLock.lock()
        let cap = ring.count
        data.withUnsafeBytes { raw in
            guard let ptr = raw.baseAddress?.assumingMemoryBound(to: Int16.self) else { return }
            if channels == 1 {
                for i in 0..<sampleCount {
                    let s = Int16(littleEndian: ptr[i])
                    if count + 2 > cap {
                        rPos = (rPos + 2) % cap
                        count -= 2
                    }
                    ring[wPos] = s
                    wPos = (wPos + 1) % cap
                    ring[wPos] = s
                    wPos = (wPos + 1) % cap
                    count += 2
                }
            } else {
                let aligned = sampleCount & ~1
                for i in 0..<aligned {
                    if count >= cap {
                        rPos = (rPos + 2) % cap
                        count -= 2
                    }
                    ring[wPos] = Int16(littleEndian: ptr[i])
                    wPos = (wPos + 1) % cap
                    count += 1
                }
            }
        }
        if count > maxLatencySamples {
            let drop = (count - trimTargetSamples) & ~1
            rPos = (rPos + drop) % cap
            count -= drop
        }
        ringLock.unlock()
    }

    func stop() {
        engineLock.lock()
        engineStopped = true
        let obs = configObserver
        configObserver = nil
        let eng = engine
        engine = nil
        let node = sourceNode
        sourceNode = nil
        engineLock.unlock()
        if let obs = obs {
            NotificationCenter.default.removeObserver(obs)
        }
        eng?.stop()
        if let n = node {
            eng?.detach(n)
        }
        ringLock.lock()
        rPos = 0
        wPos = 0
        count = 0
        ringLock.unlock()
    }

    deinit {
        stop()
    }
}

@available(macOS 12.3, *)
private final class MacLiveSession: NSObject, SCStreamOutput, SCStreamDelegate {
    private let fd: Int32
    private let onClosed: (MacLiveSession) -> Void
    private let sendLock = NSLock()
    private let txQueueLock = NSLock()
    private let netSendQueue = DispatchQueue(label: "com.zerobound.livehost.netsend", qos: .userInteractive)
    private var pendingFrames: [(frameType: UInt8, payload: Data, isKey: Bool)] = []
    private var pendingAudioFrames: [Data] = []
    private var pendingControlFrames: [(frameType: UInt8, payload: Data)] = []
    private var netSendScheduled = false
    private var waitingForKeyFrame = false
    private var pendingDeferredIdr = false
    private var lastDropIdrTime: CFAbsoluteTime = 0

    // Bidirectional System Audio (0x07) & Microphone (0x08)
    private let audioCaptureQueue = DispatchQueue(label: "com.zerobound.livehost.audiocap", qos: .userInteractive)
    private let audioLock = NSLock()
    private var remoteAudioEnabled: Bool = false
    private var micEnabled: Bool = false
    private var audioAccum = Data()
    private var audioSilentStreak: Int = 31
    private var audioOutSeq: UInt32 = 0
    private var micPlayer: ZBMacHostMicPlayer? = nil

    // Cross-device drag-and-drop file receiver state (0x04)
    private struct IncomingFileTransfer {
        let transferId: UInt32
        let sanitizedName: String
        let destDir: URL
        let tmpURL: URL
        let totalSize: UInt64
        var received: UInt64
        var handle: FileHandle?
    }
    private let fileTransferLock = NSLock()
    private var activeFileTransfer: IncomingFileTransfer? = nil
    private let fileOutQueue = DispatchQueue(label: "com.zerobound.livehost.fileout", qos: .utility)
    private var nextHostTransferId: UInt32 = 1
    // Bidirectional text & image clipboard sync (0x06, <= 32 MiB, anti-loop; active only during session)
    private let clipQueue = DispatchQueue(label: "com.zerobound.livehost.clip", qos: .utility)
    private let clipLock = NSLock()
    private var clipTimer: DispatchSourceTimer?
    private var clipStopped: Bool = false
    private var clipLastChangeCount: Int = -1
    private var clipLastSyncedHash: UInt64 = 0
    private var clipLastRemoteSeq: UInt32 = 0
    private var clipOutSeq: UInt32 = 0
    private let vtLock = NSLock()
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

    private let eventSource: CGEventSource?
    private let streamLock = NSLock()
    private let inputStateLock = NSLock()

    private var stream: SCStream?
    private var activeDisplay: SCDisplay?
    private var streamStarted = false
    private var pendingConfigUpdate = false
    private var vtSession: VTCompressionSession?
    private var vtWidth: Int32 = 0
    private var vtHeight: Int32 = 0
    private var useH264: Bool = true
    private var forceNextKeyFrame: Bool = true

    private var displayBounds: CGRect = CGRect(x: 0, y: 0, width: 1920, height: 1080)
    private var displayWidth: Int = 1920
    private var displayHeight: Int = 1080
    private var targetMaxWidth: Int = 1920
    private var targetFps: Int = 120
    private var qualityPct: Int = 85
    private var closed = false
    private let startTime = CFAbsoluteTimeGetCurrent()

    // Mouse & modifier state
    private var lastX: CGFloat = 0
    private var lastY: CGFloat = 0
    private var hasSentFirstMove = false
    private var lastMoveEventTime: CFAbsoluteTime = 0
    private var lastCursorWakeTime: CFAbsoluteTime = 0
    private var leftDown = false
    private var rightDown = false
    private var middleDown = false
    private var btn3Down = false
    private var btn4Down = false
    private var lastClickTime: CFAbsoluteTime = 0
    private var lastClickPos: CGPoint = .zero
    private var clickCount: Int64 = 1
    private var mouseEventSeq: Int64 = 1
    private var activeButtonEventNum: Int64 = 1
    private var activeModifiers: CGEventFlags = []
    private var pressedKeyCodes: Set<CGKeyCode> = []
    private var lastHidWakeTime: CFAbsoluteTime = 0
    private var hidWakeAssertion: IOPMAssertionID = 0
    private var hidConnect: io_connect_t = 0

    // Self-verifying event-tap resilience (detects active kCGSessionEventTap filters / auto-hidden
    // cursor states that swallow .cghidEventTap events and switches to direct CGEventPostToPid!)
    private var directPidMode = false
    private var directModeFromHiddenTap = false
    private var directModeEnteredTime: CFAbsoluteTime = 0
    private var pendingVerifyOrigin: CGPoint? = nil
    private var pendingVerifyTime: CFAbsoluteTime = 0
    private var lastPostedTarget: CGPoint = .zero
    private var consecutiveSwallowedCount = 0
    private var cachedHasSessionTap = false
    private var lastTapListCheckTime: CFAbsoluteTime = 0
    private var cachedHitWindow: MacInputBridge.HitWindow? = nil
    private var cachedHitTime: CFAbsoluteTime = 0
    private var cachedHitPos: CGPoint = .zero
    private var dragTargetWindow: MacInputBridge.HitWindow? = nil
    private var dragBoundsRefreshTime: CFAbsoluteTime = 0
    private var axWindowDrag: MacInputBridge.AxWindowDragSession? = nil
    private var lastFocusedWindow: MacInputBridge.HitWindow? = nil
    private var lastFocusedEpoch: UInt64 = 0
    private var lastKeyTarget: (pid: pid_t, wid: CGWindowID)? = nil

    // V014-B4: Host Privacy Mode (DisplayOff / Screensaver) + 5000ms hard watchdog + SCK exclusion.
    private let privacyManager = MacLivePrivacyManager()
    private var privacyRevision: UInt16 = 0

    init(clientFd: Int32, onClosed: @escaping (MacLiveSession) -> Void) {
        self.fd = clientFd
        self.onClosed = onClosed
        let src = CGEventSource(stateID: .hidSystemState)
        // Critical: disable macOS's default 0.25s post-event suppression so clicks immediately
        // following cursor moves/warps are NEVER swallowed, and permit local/remote events cleanly!
        src?.localEventsSuppressionInterval = 0.0
        src?.setLocalEventsFilterDuringSuppressionState(
            [.permitLocalMouseEvents, .permitLocalKeyboardEvents, .permitSystemDefinedEvents],
            state: .eventSuppressionStateSuppressionInterval
        )
        src?.setLocalEventsFilterDuringSuppressionState(
            [.permitLocalMouseEvents, .permitLocalKeyboardEvents, .permitSystemDefinedEvents],
            state: .eventSuppressionStateRemoteMouseDrag
        )
        self.eventSource = src
        self.hidConnect = MacInputBridge.openHidSystemIfGranted()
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
        // 1. Handshake: read 10B "ZBH2<6-digit pin>" (H.264) or "ZBHI<6-digit pin>" (JPEG)
        var hello = [UInt8](repeating: 0, count: 10)
        guard readExact(&hello, count: 10),
              hello[0] == 0x5A, hello[1] == 0x42, hello[2] == 0x48,
              (hello[3] == 0x32 || hello[3] == 0x49) else {
            closeSession()
            return
        }
        useH264 = (hello[3] == 0x32)

        // Read-only preflight check: NEVER trigger macOS modal permission popups automatically!
        if !CGPreflightScreenCaptureAccess() {
            var permErr: [UInt8] = [0x5A, 0x42, 0x50, 0x4D, 0, 0, 0, 0] // "ZBPM"
            _ = writeAll(&permErr, count: permErr.count)
            closeSession()
            return
        }

        let mainDisp = CGMainDisplayID()
        let bounds = CGDisplayBounds(mainDisp)
        displayBounds = bounds
        displayWidth = max(1280, Int(bounds.width.rounded()))
        displayHeight = max(720, Int(bounds.height.rounded()))
        inputStateLock.lock()
        lastX = bounds.midX
        lastY = bounds.midY
        inputStateLock.unlock()
        // Default targetMaxWidth to host's real display width (e.g. 2560 on 2K Mac!)
        streamLock.lock()
        targetMaxWidth = displayWidth
        streamLock.unlock()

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

        // 2. Wake macOS HID/cursor session immediately and refresh Dock/Finder/frontmost PIDs
        DispatchQueue.main.async {
            MacLiveHost.shared.refreshWorkspaceMetadataOnMain()
        }
        wakeMacHidSystem(force: true)

        // 3. Start GPU ScreenCaptureKit stream using cached SCDisplay whenever available.
        startScreenCaptureStream()
        startClipboardMonitor()

        // 4. Read 10B real-time input, dynamic config, 0x04 drag-drop files, 0x06 clipboard & 0x09 privacy config
        var pkt = [UInt8](repeating: 0, count: 10)
        var filePayloadBuf = [UInt8]()
        while !isSessionClosed() && readExact(&pkt, count: 10) {
            if pkt[0] == 0x05 {
                privacyManager.heartbeat()
                continue
            } // Ping + privacy watchdog keepalive
            if pkt[0] == 0x09 {
                let cfgLen = Int(UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: UInt32.self) }))
                if cfgLen <= 0 || cfgLen > (2 * 1024 * 1024 + 512) {
                    break
                }
                var cfgBuf = [UInt8](repeating: 0, count: cfgLen)
                guard readExact(&cfgBuf, count: cfgLen) else { break }
                handleIncomingPrivacyConfig(Data(cfgBuf))
                continue
            }
            if pkt[0] == 0x08 {
                let codecCh = pkt[1]
                let audioLen = Int(UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: UInt32.self) }))
                if audioLen <= 0 || audioLen > 16_384 {
                    break
                }
                var audioBuf = [UInt8](repeating: 0, count: audioLen)
                guard readExact(&audioBuf, count: audioLen) else { break }
                if (codecCh & 0x0F) == 1 {
                    let ch = max(1, min(2, Int((codecCh >> 4) & 0x0F)))
                    audioLock.lock()
                    let activeMic = micEnabled ? micPlayer : nil
                    audioLock.unlock()
                    activeMic?.pushPcm16(channels: ch, data: Data(audioBuf))
                }
                continue
            }
            if pkt[0] == 0x06 {
                let clipKind = pkt[1]
                let clipSeq = UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 2, as: UInt32.self) })
                let clipLen = Int(UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: UInt32.self) }))
                if clipLen <= 0 || clipLen > 32 * 1024 * 1024 {
                    break
                }
                var clipBuf = [UInt8](repeating: 0, count: clipLen)
                guard readExact(&clipBuf, count: clipLen) else { break }
                handleIncomingClipboard(kind: clipKind, remoteSeq: clipSeq, data: Data(clipBuf))
                continue
            }
            if pkt[0] == 0x04 {
                let subKind = pkt[1]
                let transferId = UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 2, as: UInt32.self) })
                let payloadLen = Int(UInt32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: UInt32.self) }))
                if payloadLen < 0 || payloadLen > 65_536 {
                    cleanupActiveFileTransfer()
                    sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "chunk_too_large")
                    break
                }
                if payloadLen > 0 {
                    if filePayloadBuf.count < payloadLen {
                        filePayloadBuf = [UInt8](repeating: 0, count: payloadLen)
                    }
                    guard readExact(&filePayloadBuf, count: payloadLen) else { break }
                }
                if subKind == 5 {
                    handlePullSelectedFilesRequest()
                } else {
                    handleIncomingFilePacket(
                        subKind: subKind,
                        transferId: transferId,
                        payload: payloadLen > 0 ? Data(bytes: filePayloadBuf, count: payloadLen) : Data()
                    )
                }
                continue
            }
            guard pkt[0] == 0x03 else { break }
            privacyManager.heartbeat()
            let kind = pkt[1]
            let a = Int32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 2, as: Int32.self) })
            let b = Int32(littleEndian: pkt.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 6, as: Int32.self) })

            if kind == 5 {
                // SET_CONFIG: a = max_width, b = fps
                var changed = false
                streamLock.lock()
                if a >= 640 {
                    let nw = min(max(Int(a), 640), 3840)
                    if nw != targetMaxWidth { targetMaxWidth = nw; changed = true }
                }
                if b >= 15 {
                    let nf = min(max(Int(b), 15), 240)
                    if nf != targetFps { targetFps = nf; changed = true }
                }
                streamLock.unlock()
                if changed {
                    applyStreamConfiguration()
                }
            } else if kind == 6 {
                // SET_QUALITY: a = 35..95 -> update bitrate & JPEG quality live
                if a >= 30 {
                    qualityPct = min(max(Int(a), 35), 95)
                    updateBitrateLive()
                }
            } else if kind == 7 {
                // REQUEST_IDR
                vtLock.lock()
                forceNextKeyFrame = true
                vtLock.unlock()
            } else if kind == 8 {
                // SET_SUPER_SCREEN (Windows virtual display command; on Mac update resolution/FPS)
                if a >= 640 {
                    let nw = min(max(Int(a), 640), 3840)
                    let nf = Int(b & 0xFFFF)
                    var changed = false
                    streamLock.lock()
                    if nw != targetMaxWidth { targetMaxWidth = nw; changed = true }
                    if nf >= 15 && nf <= 240 && nf != targetFps { targetFps = nf; changed = true }
                    streamLock.unlock()
                    if changed { applyStreamConfiguration() }
                }
            } else if kind == 13 {
                // SET_PRIVACY_MODE: a = mode | (style << 8) | (flags << 16)
                let packed = UInt32(bitPattern: a)
                let mode = UInt8(packed & 0xFF)
                let style = UInt8((packed >> 8) & 0xFF)
                let flags = UInt8((packed >> 16) & 0xFF)
                let blockLocal = (flags & 0x01) != 0
                handleSetPrivacyMode(mode: mode, style: style, blockLocalInput: blockLocal)
            } else if kind == 9 {
                // SET_AUDIO_CONFIG: a = remoteAudioEnabled (0|1), b = micEnabled (0|1)
                // Offload CoreAudio route probe & AVAudioEngine start off inputQueue so remote
                // mouse & keyboard never stall during audio device negotiation.
                let wantAudio = (a != 0)
                let wantMic = (b != 0)
                audioCaptureQueue.async { [weak self] in
                    guard let self = self, !self.isSessionClosed() else { return }
                    var audioChanged = false
                    var routeKind = "speaker"
                    var devName = ""
                    var micActive = false
                    var oldPlayer: ZBMacHostMicPlayer? = nil

                    self.audioLock.lock()
                    if wantAudio != self.remoteAudioEnabled {
                        self.remoteAudioEnabled = wantAudio
                        audioChanged = true
                    }
                    self.micEnabled = wantMic
                    let existingPlayer = self.micPlayer
                    if !wantMic {
                        oldPlayer = existingPlayer
                        self.micPlayer = nil
                    }
                    self.audioLock.unlock()

                    oldPlayer?.stop()

                    if wantMic {
                        var player = existingPlayer
                        if player == nil || player?.isStarted == false {
                            let created = ZBMacHostMicPlayer()
                            self.audioLock.lock()
                            if self.micEnabled && !self.isSessionClosed() {
                                let prev = self.micPlayer
                                self.micPlayer = created.isStarted ? created : nil
                                self.audioLock.unlock()
                                prev?.stop()
                                if !created.isStarted { created.stop() }
                                player = created
                            } else {
                                self.audioLock.unlock()
                                created.stop()
                                return
                            }
                        }
                        if let p = player {
                            routeKind = p.routeKind
                            devName = p.deviceName
                            micActive = p.isStarted && p.routeKind != "none"
                        }
                    } else {
                        let probed = ZBMacHostMicPlayer.probeRoute()
                        routeKind = probed.kind
                        devName = probed.name
                        micActive = false
                    }

                    if audioChanged {
                        self.applyStreamConfiguration()
                    }
                    let audioSupported: Bool
                    if #available(macOS 13.0, *) {
                        audioSupported = true
                    } else {
                        audioSupported = false
                    }
                    let statusJson = "{\"hostOs\":\"macos\",\"audioSupported\":\(audioSupported ? "true" : "false"),\"micRequested\":\(wantMic ? "true" : "false"),\"micActive\":\(micActive ? "true" : "false"),\"micRoute\":\"\(Self.jsonEscape(routeKind))\",\"micDevice\":\"\(Self.jsonEscape(devName))\"}"
                    var statusPkt = Data([0x80, 0, 48, 0, 0, 0, 0, 0])
                    statusPkt.append(contentsOf: statusJson.utf8)
                    self.enqueueControlFrame(frameType: 0x07, payload: statusPkt)
                }
            } else {
                injectInput(kind: kind, a: a, b: b)
            }
        }

        closeSession()
    }

    private func isSessionClosed() -> Bool {
        streamLock.lock()
        let v = closed
        streamLock.unlock()
        return v
    }

    private func targetBitrateBps() -> Int {
        // High-clarity LAN bitrates scaled for 4K@144Hz (up to 115 Mbps) and 1080p@240Hz (up to 65 Mbps).
        streamLock.lock()
        let curW = targetMaxWidth
        let curFps = targetFps
        streamLock.unlock()
        let base: Int
        if curW >= 3840 && curFps >= 120 {
            base = 105_000_000
        } else if curW >= 3840 {
            base = 65_000_000
        } else if curFps >= 200 {
            base = 60_000_000
        } else if curFps >= 120 {
            base = 48_000_000
        } else {
            base = 34_000_000
        }
        let scalePct: Int
        if qualityPct >= 90 {
            scalePct = 110
        } else if qualityPct >= 80 {
            scalePct = 90
        } else if qualityPct >= 65 {
            scalePct = 65
        } else {
            scalePct = 42
        }
        return min(max((base * scalePct) / 100, 8_000_000), 120_000_000)
    }

    private func targetVtQuality() -> Double {
        if qualityPct >= 90 { return 0.93 }
        if qualityPct >= 80 { return 0.86 }
        if qualityPct >= 65 { return 0.78 }
        return 0.66
    }

    private func buildStreamConfig(display: SCDisplay, maxW: Int, fps: Int) -> SCStreamConfiguration {
        let cfg = SCStreamConfiguration()
        let srcW = max(1, display.width)
        let srcH = max(1, display.height)
        let capW = min(srcW, maxW)
        let capH = max(2, (srcH * capW) / srcW)
        cfg.width = capW & ~1
        cfg.height = capH & ~1
        cfg.pixelFormat = useH264 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA
        cfg.colorSpaceName = CGColorSpace.sRGB
        cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2
        if #available(macOS 14.0, *) {
            cfg.captureResolution = .best
        }
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(max(15, min(fps, 240))))
        cfg.queueDepth = 6
        cfg.showsCursor = true
        if #available(macOS 13.0, *) {
            audioLock.lock()
            let capAudio = remoteAudioEnabled
            audioLock.unlock()
            cfg.capturesAudio = capAudio
            cfg.sampleRate = 48000
            cfg.channelCount = 2
            cfg.excludesCurrentProcessAudio = true
        }
        return cfg
    }

    private func attachAndStartStream(display: SCDisplay) {
        streamLock.lock()
        if closed {
            streamLock.unlock()
            return
        }
        activeDisplay = display
        streamStarted = false
        let curMaxW = targetMaxWidth
        let curFps = targetFps
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let cfg = buildStreamConfig(display: display, maxW: curMaxW, fps: curFps)
        let scStream = SCStream(filter: filter, configuration: cfg, delegate: self)
        do {
            try scStream.addStreamOutput(self, type: .screen, sampleHandlerQueue: captureQueue)
            if #available(macOS 13.0, *) {
                try? scStream.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioCaptureQueue)
            }
            self.stream = scStream
            streamLock.unlock()
            scStream.startCapture { [weak self] err in
                guard let self = self else { return }
                if err != nil {
                    MacLiveHost.shared.setCachedDisplay(nil)
                    self.closeSession()
                    return
                }
                self.streamLock.lock()
                if self.closed {
                    self.streamLock.unlock()
                    scStream.stopCapture { _ in }
                    return
                }
                self.streamStarted = true
                let needApply = self.pendingConfigUpdate
                self.pendingConfigUpdate = false
                self.streamLock.unlock()
                if needApply {
                    self.applyStreamConfiguration()
                }
            }
        } catch {
            streamLock.unlock()
            MacLiveHost.shared.setCachedDisplay(nil)
            closeSession()
        }
    }

    private func startScreenCaptureStream() {
        guard CGPreflightScreenCaptureAccess() else { return }
        if let cached = MacLiveHost.shared.getCachedDisplay() {
            attachAndStartStream(display: cached)
            return
        }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { [weak self] content, err in
            guard let self = self, !self.isSessionClosed(), err == nil, let display = content?.displays.first else {
                return
            }
            MacLiveHost.shared.setCachedDisplay(display)
            self.attachAndStartStream(display: display)
        }
    }

    private func applyStreamConfiguration() {
        streamLock.lock()
        if closed {
            streamLock.unlock()
            return
        }
        let started = streamStarted
        let scStream = stream
        let display = activeDisplay
        let curMaxW = targetMaxWidth
        let curFps = targetFps
        if !started {
            pendingConfigUpdate = true
            streamLock.unlock()
            return
        }
        streamLock.unlock()

        guard let sc = scStream, let disp = display else { return }
        let cfg = buildStreamConfig(display: disp, maxW: curMaxW, fps: curFps)
        sc.updateConfiguration(cfg) { _ in }
        vtLock.lock()
        if let vt = vtSession {
            VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: curFps as CFNumber)
            VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: (curFps * 300) as CFNumber)
            VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, value: 0 as CFNumber)
        }
        forceNextKeyFrame = true
        vtLock.unlock()
    }

    private func updateBitrateLive() {
        vtLock.lock()
        defer { vtLock.unlock() }
        if let vt = vtSession {
            let bps = targetBitrateBps()
            VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AverageBitRate, value: bps as CFNumber)
            // Tight 250ms 1.25x window suppresses periodic 1s burst/throttle oscillations at 120Hz;
            // never force a giant IDR just for a live bitrate adjustment.
            let maxBytesPerQuarterSec = max(250_000.0, (Double(bps) / 8.0) * 1.25 * 0.25)
            VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_DataRateLimits, value: [maxBytesPerQuarterSec, 0.25] as CFArray)
        }
    }

    private func ensureVtEncoder(width: Int32, height: Int32) -> VTCompressionSession? {
        vtLock.lock()
        defer { vtLock.unlock() }
        if let existing = vtSession, vtWidth == width, vtHeight == height {
            return existing
        }
        if let old = vtSession {
            VTCompressionSessionInvalidate(old)
            vtSession = nil
        }

        var sessionOut: VTCompressionSession?
        let encoderSpec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true,
        ]
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: width,
            height: height,
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: encoderSpec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: nil,
            refcon: nil,
            compressionSessionOut: &sessionOut
        )
        guard status == noErr, let vt = sessionOut else {
            return nil
        }
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxFrameDelayCount, value: 0 as CFNumber)
        // High Profile (CABAC + 8x8 DCT) keeps small macOS UI text razor-sharp; our SPS VUI
        // patcher injects `max_num_reorder_frames = 0` so Windows D3D11VA has 0-frame delay!
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_High_AutoLevel)
        streamLock.lock()
        let curFps = targetFps
        streamLock.unlock()
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: curFps as CFNumber)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: (curFps * 300) as CFNumber)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, value: 0 as CFNumber)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, value: kCFBooleanTrue)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ColorPrimaries, value: kCVImageBufferColorPrimaries_ITU_R_709_2)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_TransferFunction, value: kCVImageBufferTransferFunction_ITU_R_709_2)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_YCbCrMatrix, value: kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        let bps = targetBitrateBps()
        // Do NOT mix VBR Quality with AverageBitRate+DataRateLimits (causes 1s periodic VBV pump).
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AverageBitRate, value: bps as CFNumber)
        let maxBytesPerQuarterSec = max(250_000.0, (Double(bps) / 8.0) * 1.25 * 0.25)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_DataRateLimits, value: [maxBytesPerQuarterSec, 0.25] as CFArray)
        VTCompressionSessionPrepareToEncodeFrames(vt)

        vtSession = vt
        vtWidth = width
        vtHeight = height
        forceNextKeyFrame = true
        return vt
    }

    private func handleCapturedAudioSampleBuffer(_ sampleBuffer: CMSampleBuffer) {
        audioLock.lock()
        let enabled = remoteAudioEnabled
        audioLock.unlock()
        guard enabled, !isSessionClosed(),
              let fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer),
              let asbdPtr = CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc) else {
            return
        }
        let asbd = asbdPtr.pointee
        let numFrames = CMSampleBufferGetNumSamples(sampleBuffer)
        guard numFrames > 0 else { return }

        var blockBuf: CMBlockBuffer?
        var neededBytes = 0
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: &neededBytes,
            bufferListOut: nil,
            bufferListSize: 0,
            blockBufferAllocator: nil,
            blockBufferMemoryAllocator: nil,
            flags: 0,
            blockBufferOut: nil
        )
        guard neededBytes > 0 else { return }
        let rawAbl = UnsafeMutableRawPointer.allocate(byteCount: neededBytes, alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { rawAbl.deallocate() }
        let ablPtr = rawAbl.assumingMemoryBound(to: AudioBufferList.self)
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            bufferListSizeNeededOut: nil,
            bufferListOut: ablPtr,
            bufferListSize: neededBytes,
            blockBufferAllocator: kCFAllocatorDefault,
            blockBufferMemoryAllocator: kCFAllocatorDefault,
            flags: kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            blockBufferOut: &blockBuf
        )
        guard status == noErr else { return }
        let abl = UnsafeMutableAudioBufferListPointer(ablPtr)
        guard !abl.isEmpty else { return }

        let isFloat = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        let isNonInterleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0
        var stereoPcm = [Int16](repeating: 0, count: numFrames * 2)

        if isFloat && isNonInterleaved {
            guard let lPtr = abl[0].mData?.assumingMemoryBound(to: Float.self) else { return }
            let rPtr = (abl.count >= 2 ? abl[1].mData?.assumingMemoryBound(to: Float.self) : nil) ?? lPtr
            for i in 0..<numFrames {
                let lf = max(-1.0, min(1.0, lPtr[i]))
                let rf = max(-1.0, min(1.0, rPtr[i]))
                stereoPcm[i * 2] = Int16(max(-32768.0, min(32767.0, (lf * 32767.0).rounded()))).littleEndian
                stereoPcm[i * 2 + 1] = Int16(max(-32768.0, min(32767.0, (rf * 32767.0).rounded()))).littleEndian
            }
        } else if isFloat {
            let ch = max(1, Int(asbd.mChannelsPerFrame))
            guard let ptr = abl[0].mData?.assumingMemoryBound(to: Float.self) else { return }
            for i in 0..<numFrames {
                let lf = max(-1.0, min(1.0, ptr[i * ch]))
                let rf = max(-1.0, min(1.0, ptr[i * ch + (ch >= 2 ? 1 : 0)]))
                stereoPcm[i * 2] = Int16(max(-32768.0, min(32767.0, (lf * 32767.0).rounded()))).littleEndian
                stereoPcm[i * 2 + 1] = Int16(max(-32768.0, min(32767.0, (rf * 32767.0).rounded()))).littleEndian
            }
        } else if asbd.mBitsPerChannel == 16 && !isNonInterleaved {
            let ch = max(1, Int(asbd.mChannelsPerFrame))
            guard let ptr = abl[0].mData?.assumingMemoryBound(to: Int16.self) else { return }
            for i in 0..<numFrames {
                stereoPcm[i * 2] = ptr[i * ch].littleEndian
                stereoPcm[i * 2 + 1] = ptr[i * ch + (ch >= 2 ? 1 : 0)].littleEndian
            }
        } else {
            return
        }

        stereoPcm.withUnsafeBytes { raw in
            audioAccum.append(contentsOf: raw)
        }
        let frameBytes = 480 * 2 * 2 // 10ms @ 48kHz stereo PCM16 = 1920 bytes
        while audioAccum.count >= frameBytes {
            let chunk = audioAccum.prefix(frameBytes)
            audioAccum.removeFirst(frameBytes)
            var peak: Int = 0
            chunk.withUnsafeBytes { raw in
                let s = raw.bindMemory(to: Int16.self)
                for i in 0..<s.count {
                    let v = abs(Int(Int16(littleEndian: s[i])))
                    if v > peak { peak = v }
                }
            }
            if peak < 16 {
                audioSilentStreak += 1
            } else {
                audioSilentStreak = 0
            }
            if audioSilentStreak <= 30 {
                audioOutSeq &+= 1
                var seqLe = audioOutSeq.littleEndian
                var pkt = Data(capacity: 8 + frameBytes)
                pkt.append(contentsOf: [0x01, 2, 48, 0])
                withUnsafeBytes(of: &seqLe) { pkt.append(contentsOf: $0) }
                pkt.append(chunk)
                enqueueAudioFrame(pkt)
            }
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        if #available(macOS 13.0, *), type == .audio {
            handleCapturedAudioSampleBuffer(sampleBuffer)
            return
        }
        guard type == .screen, !isSessionClosed(),
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }

        if useH264 {
            let w = Int32(CVPixelBufferGetWidth(pixelBuffer))
            let h = Int32(CVPixelBufferGetHeight(pixelBuffer))
            guard w >= 16, h >= 16, let vt = ensureVtEncoder(width: w, height: h) else {
                return
            }
            vtLock.lock()
            let needKey = forceNextKeyFrame
            forceNextKeyFrame = false
            vtLock.unlock()

            let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
            let frameProps: CFDictionary? = needKey
                ? ([kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary)
                : nil

            VTCompressionSessionEncodeFrame(
                vt,
                imageBuffer: pixelBuffer,
                presentationTimeStamp: pts,
                duration: .invalid,
                frameProperties: frameProps,
                infoFlagsOut: nil
            ) { [weak self] status, _, encodedSample in
                guard status == noErr, let self = self, !self.isSessionClosed(),
                      let sample = encodedSample else {
                    return
                }
                self.emitH264SampleBuffer(sample)
            }
            return
        }

        // Legacy ZBHI JPEG fallback
        guard encodeSem.wait(timeout: .now()) == .success else { return }
        let q = Double(qualityPct) / 100.0
        encodeQueue.async { [weak self] in
            defer { self?.encodeSem.signal() }
            guard let self = self, !self.isSessionClosed() else { return }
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
            self.sendVideoFrame(frameType: 0x01, payload: jpegData)
        }
    }

    private func emitH264SampleBuffer(_ sample: CMSampleBuffer) {
        guard let blockBuf = CMSampleBufferGetDataBuffer(sample) else { return }
        var annexB = Data()
        let startCode: [UInt8] = [0x00, 0x00, 0x00, 0x01]

        var isKeyFrame = false
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]],
           let first = attachments.first {
            let notSync = (first[kCMSampleAttachmentKey_NotSync] as? Bool) ?? false
            isKeyFrame = !notSync
        }

        if isKeyFrame, let fmt = CMSampleBufferGetFormatDescription(sample) {
            var spsPtr: UnsafePointer<UInt8>?
            var spsSize = 0
            var ppsPtr: UnsafePointer<UInt8>?
            var ppsSize = 0
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: &spsPtr,
                parameterSetSizeOut: &spsSize, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
            ) == noErr, let sps = spsPtr, spsSize > 0 {
                let rawSps = Data(bytes: sps, count: spsSize)
                let patchedSps = H264SpsLowLatencyPatcher.patchSps(rawSps)
                annexB.append(contentsOf: startCode)
                annexB.append(patchedSps)
            }
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 1, parameterSetPointerOut: &ppsPtr,
                parameterSetSizeOut: &ppsSize, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
            ) == noErr, let pps = ppsPtr, ppsSize > 0 {
                annexB.append(contentsOf: startCode)
                annexB.append(pps, count: ppsSize)
            }
        }

        var totalLen = 0
        var dataPtr: UnsafeMutablePointer<Int8>?
        guard CMBlockBufferGetDataPointer(blockBuf, atOffset: 0, lengthAtOffsetOut: nil, totalLengthOut: &totalLen, dataPointerOut: &dataPtr) == noErr,
              let basePtr = dataPtr, totalLen > 4 else {
            return
        }
        let rawBytes = UnsafeRawPointer(basePtr)
        var offset = 0
        while offset + 4 <= totalLen {
            let beLen = rawBytes.loadUnaligned(fromByteOffset: offset, as: UInt32.self)
            let nalLen = Int(UInt32(bigEndian: beLen))
            offset += 4
            if nalLen <= 0 || offset + nalLen > totalLen { break }
            annexB.append(contentsOf: startCode)
            annexB.append(rawBytes.advanced(by: offset).assumingMemoryBound(to: UInt8.self), count: nalLen)
            offset += nalLen
        }

        guard !annexB.isEmpty, annexB.count <= 8 * 1024 * 1024 else { return }
        enqueueVideoFrame(frameType: 0x02, payload: annexB, isKey: isKeyFrame)
    }

    private func sendVideoFrame(frameType: UInt8, payload: Data) {
        enqueueVideoFrame(frameType: frameType, payload: payload, isKey: true)
    }

    /// Decouples TCP socket writes from VideoToolbox / ScreenCaptureKit callback threads so
    /// transient Wi-Fi jitter NEVER backpressures SCStream or stalls 100Hz capture!
    private func enqueueVideoFrame(frameType: UInt8, payload: Data, isKey: Bool) {
        if isSessionClosed() { return }
        txQueueLock.lock()
        if isKey {
            // Fresh IDR clears any waiting-for-IDR gate and supersedes stale queued frames.
            waitingForKeyFrame = false
            pendingDeferredIdr = false
            pendingFrames.removeAll(keepingCapacity: true)
            pendingFrames.append((frameType, payload, true))
        } else if waitingForKeyFrame {
            // Discard orphaned in-flight P-frames until the recovery IDR arrives (zero DPB corruption!).
            // If an IDR was deferred due to the 1.0s debounce window, fire it as soon as the cooldown elapses.
            if pendingDeferredIdr {
                let now = CFAbsoluteTimeGetCurrent()
                if now - lastDropIdrTime >= 1.0 {
                    lastDropIdrTime = now
                    pendingDeferredIdr = false
                    vtLock.lock()
                    forceNextKeyFrame = true
                    vtLock.unlock()
                }
            }
            txQueueLock.unlock()
            return
        } else if pendingFrames.count >= 8 {
            // Brief 120Hz backlog: ALWAYS gate subsequent P-frames until a recovery IDR arrives
            // (preventing 5-minute DPB corruption on long GOPs) while debouncing IDR emission to >= 1.0s.
            pendingFrames.removeAll(keepingCapacity: true)
            waitingForKeyFrame = true
            let now = CFAbsoluteTimeGetCurrent()
            if now - lastDropIdrTime >= 1.0 {
                lastDropIdrTime = now
                pendingDeferredIdr = false
                vtLock.lock()
                forceNextKeyFrame = true
                vtLock.unlock()
            } else {
                pendingDeferredIdr = true
            }
            txQueueLock.unlock()
            return
        } else {
            pendingFrames.append((frameType, payload, false))
        }
        let shouldSchedule = !netSendScheduled
        if shouldSchedule { netSendScheduled = true }
        txQueueLock.unlock()

        if shouldSchedule {
            netSendQueue.async { [weak self] in
                self?.drainNetSendQueue()
            }
        }
    }

    private func enqueueAudioFrame(_ payload: Data) {
        if isSessionClosed() { return }
        txQueueLock.lock()
        if pendingAudioFrames.count >= 6 {
            pendingAudioFrames.removeFirst()
        }
        pendingAudioFrames.append(payload)
        let shouldSchedule = !netSendScheduled
        if shouldSchedule { netSendScheduled = true }
        txQueueLock.unlock()

        if shouldSchedule {
            netSendQueue.async { [weak self] in
                self?.drainNetSendQueue()
            }
        }
    }

    private func enqueueControlFrame(frameType: UInt8, payload: Data) {
        if isSessionClosed() { return }
        txQueueLock.lock()
        pendingControlFrames.append((frameType, payload))
        let shouldSchedule = !netSendScheduled
        if shouldSchedule { netSendScheduled = true }
        txQueueLock.unlock()

        if shouldSchedule {
            netSendQueue.async { [weak self] in
                self?.drainNetSendQueue()
            }
        }
    }

    private func drainNetSendQueue() {
        while true {
            txQueueLock.lock()
            if isSessionClosed() || (pendingAudioFrames.isEmpty && pendingControlFrames.isEmpty && pendingFrames.isEmpty) {
                pendingAudioFrames.removeAll(keepingCapacity: false)
                pendingControlFrames.removeAll(keepingCapacity: false)
                pendingFrames.removeAll(keepingCapacity: false)
                netSendScheduled = false
                txQueueLock.unlock()
                return
            }
            let item: (frameType: UInt8, payload: Data)
            if !pendingAudioFrames.isEmpty {
                item = (0x07, pendingAudioFrames.removeFirst())
            } else if !pendingControlFrames.isEmpty {
                item = pendingControlFrames.removeFirst()
            } else {
                let vf = pendingFrames.removeFirst()
                item = (vf.frameType, vf.payload)
            }
            txQueueLock.unlock()

            let tsUs = UInt64(max(0, (CFAbsoluteTimeGetCurrent() - startTime) * 1_000_000.0))
            var lenLe = UInt32(item.payload.count).littleEndian
            var tsLe = tsUs.littleEndian
            var hdr = [UInt8](repeating: 0, count: 13)
            hdr[0] = item.frameType
            withUnsafeBytes(of: &lenLe) { hdr.replaceSubrange(1..<5, with: $0) }
            withUnsafeBytes(of: &tsLe) { hdr.replaceSubrange(5..<13, with: $0) }

            sendLock.lock()
            let ok1 = !isSessionClosed() && writeAllRaw(&hdr, count: 13)
            let ok2 = ok1 && item.payload.withUnsafeBytes { rawBuf in
                guard let base = rawBuf.baseAddress else { return false }
                return writeAllRaw(base, count: item.payload.count)
            }
            sendLock.unlock()
            if !ok2 {
                txQueueLock.lock()
                pendingControlFrames.removeAll(keepingCapacity: false)
                pendingFrames.removeAll(keepingCapacity: false)
                netSendScheduled = false
                txQueueLock.unlock()
                closeSession()
                return
            }
        }
    }

    // ---- Cross-Device Drag-and-Drop File Receiver (0x04) ----

    private static func jsonEscape(_ s: String) -> String {
        var out = ""
        out.reserveCapacity(s.count)
        for ch in s {
            switch ch {
            case "\"": out.append("\\\"")
            case "\\": out.append("\\\\")
            case "\n": out.append("\\n")
            case "\r": out.append("\\r")
            case "\t": out.append("\\t")
            default:
                if let ascii = ch.asciiValue, ascii < 0x20 { continue }
                out.append(ch)
            }
        }
        return out
    }

    private static func sanitizeTransferFilename(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 512 else { return nil }
        if trimmed.hasPrefix("/") || trimmed.hasPrefix("\\") { return nil }
        let scalars = Array(trimmed.unicodeScalars)
        if scalars.count >= 2 &&
           ((scalars[0].value >= 65 && scalars[0].value <= 90) || (scalars[0].value >= 97 && scalars[0].value <= 122)) &&
           scalars[1] == ":" {
            return nil
        }
        if trimmed.contains("/") || trimmed.contains("\\") { return nil }
        if trimmed == "." || trimmed == ".." { return nil }

        let illegal: Set<Character> = ["<", ">", ":", "\"", "/", "\\", "|", "?", "*"]
        var cleaned = ""
        cleaned.reserveCapacity(trimmed.count)
        for ch in trimmed {
            if let ascii = ch.asciiValue, ascii < 0x20 || ascii == 0x7F { continue }
            cleaned.append(illegal.contains(ch) ? "_" : ch)
        }
        while cleaned.hasSuffix(".") || cleaned.hasSuffix(" ") {
            cleaned.removeLast()
        }
        cleaned = cleaned.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleaned.isEmpty, cleaned != ".", cleaned != ".." else { return nil }

        let stemUpper = (cleaned.split(separator: ".", maxSplits: 1).first.map(String.init) ?? cleaned).uppercased()
        let reserved: Set<String> = [
            "CON", "PRN", "AUX", "NUL",
            "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
            "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        var finalName = reserved.contains(stemUpper) ? "_\(cleaned)" : cleaned
        if finalName.utf8.count > 200 {
            let ext = (finalName as NSString).pathExtension
            if !ext.isEmpty && ext.utf8.count <= 16 {
                let maxStem = max(1, 200 - ext.utf8.count - 1)
                let base = (finalName as NSString).deletingPathExtension
                var truncated = ""
                for ch in base {
                    if truncated.utf8.count + String(ch).utf8.count > maxStem { break }
                    truncated.append(ch)
                }
                finalName = "\(truncated).\(ext)"
            } else {
                var truncated = ""
                for ch in finalName {
                    if truncated.utf8.count + String(ch).utf8.count > 200 { break }
                    truncated.append(ch)
                }
                finalName = truncated
            }
        }
        while finalName.hasSuffix(".") || finalName.hasSuffix(" ") {
            finalName.removeLast()
        }
        guard !finalName.isEmpty, finalName != ".", finalName != ".." else { return nil }
        return finalName
    }

    private static func sanitizeTransferRelPath(_ raw: String) -> [String]? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 480 else { return nil }
        if trimmed.hasPrefix("/") || trimmed.hasPrefix("\\") { return nil }
        let scalars = Array(trimmed.unicodeScalars)
        if scalars.count >= 2 &&
           ((scalars[0].value >= 65 && scalars[0].value <= 90) || (scalars[0].value >= 97 && scalars[0].value <= 122)) &&
           scalars[1] == ":" {
            return nil
        }
        let normalized = trimmed.replacingOccurrences(of: "\\", with: "/")
        let rawSegs = normalized.split(separator: "/", omittingEmptySubsequences: false)
        guard !rawSegs.isEmpty, rawSegs.count <= 16 else { return nil }
        var out: [String] = []
        out.reserveCapacity(rawSegs.count)
        for seg in rawSegs {
            let s = String(seg)
            if s.isEmpty || s == "." || s == ".." { return nil }
            guard let clean = sanitizeTransferFilename(s) else { return nil }
            out.append(clean)
        }
        return out
    }

    private static func ensureSafeSubdirectory(baseDir: URL, segments: [String]) -> URL? {
        let fm = FileManager.default
        var cur = baseDir
        for seg in segments {
            cur = cur.appendingPathComponent(seg, isDirectory: true)
            var st = stat()
            if lstat(cur.path, &st) == 0 {
                if (st.st_mode & S_IFMT) == S_IFLNK || (st.st_mode & S_IFMT) != S_IFDIR {
                    return nil
                }
            } else {
                do {
                    try fm.createDirectory(at: cur, withIntermediateDirectories: false)
                } catch {
                    if lstat(cur.path, &st) != 0 || (st.st_mode & S_IFMT) != S_IFDIR {
                        return nil
                    }
                }
            }
        }
        return cur
    }

    private struct PullTransferEntry {
        let localURL: URL
        let relPath: String
        let isDir: Bool
    }

    private static func collectPullEntries(from urls: [URL], maxEntries: Int = 2000, maxDepth: Int = 16) -> [PullTransferEntry] {
        let fm = FileManager.default
        var entries: [PullTransferEntry] = []

        func walkDir(dirURL: URL, relPrefix: String, depth: Int) {
            if entries.count >= maxEntries || depth > maxDepth { return }
            guard let children = try? fm.contentsOfDirectory(
                at: dirURL,
                includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey, .isRegularFileKey],
                options: []
            ) else {
                entries.append(PullTransferEntry(localURL: dirURL, relPath: relPrefix, isDir: true))
                return
            }
            var addedChild = false
            for child in children {
                if entries.count >= maxEntries { break }
                guard let rv = try? child.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey, .isRegularFileKey]),
                      rv.isSymbolicLink != true else { continue }
                let childRel = "\(relPrefix)/\(child.lastPathComponent)"
                if childRel.utf8.count > 480 { continue }
                if rv.isDirectory == true {
                    addedChild = true
                    walkDir(dirURL: child, relPrefix: childRel, depth: depth + 1)
                } else if rv.isRegularFile == true {
                    addedChild = true
                    entries.append(PullTransferEntry(localURL: child, relPath: childRel, isDir: false))
                }
            }
            if !addedChild && entries.count < maxEntries {
                entries.append(PullTransferEntry(localURL: dirURL, relPath: relPrefix, isDir: true))
            }
        }

        for url in urls {
            if entries.count >= maxEntries { break }
            guard let rv = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey, .isRegularFileKey]),
                  rv.isSymbolicLink != true else { continue }
            let base = url.lastPathComponent
            guard !base.isEmpty, base.utf8.count <= 480 else { continue }
            if rv.isDirectory == true {
                walkDir(dirURL: url, relPrefix: base, depth: 1)
            } else if rv.isRegularFile == true {
                entries.append(PullTransferEntry(localURL: url, relPath: base, isDir: false))
            }
        }
        return entries
    }

    private func sendFileAck(transferId: UInt32, ok: Bool, savedPath: String, error: String) {
        let json = "{\"transferId\":\(transferId),\"ok\":\(ok ? "true" : "false"),\"savedPath\":\"\(MacLiveSession.jsonEscape(savedPath))\",\"error\":\"\(MacLiveSession.jsonEscape(error))\"}"
        if let data = json.data(using: .utf8) {
            enqueueControlFrame(frameType: 0x04, payload: data)
        }
    }

    private func cleanupActiveFileTransfer() {
        fileTransferLock.lock()
        let cur = activeFileTransfer
        activeFileTransfer = nil
        fileTransferLock.unlock()
        if let cur = cur {
            try? cur.handle?.close()
            try? FileManager.default.removeItem(at: cur.tmpURL)
        }
    }

    private func enqueueControlFrameBackpressured(frameType: UInt8, payload: Data) -> Bool {
        while !isSessionClosed() {
            txQueueLock.lock()
            let qlen = pendingControlFrames.count
            if qlen < 16 {
                pendingControlFrames.append((frameType, payload))
                let shouldSchedule = !netSendScheduled
                if shouldSchedule { netSendScheduled = true }
                txQueueLock.unlock()
                if shouldSchedule {
                    netSendQueue.async { [weak self] in
                        self?.drainNetSendQueue()
                    }
                }
                return true
            }
            txQueueLock.unlock()
            usleep(2000)
        }
        return false
    }

    private func activeFinderDirectory() -> URL? {
        inputStateLock.lock()
        let curPt = CGPoint(x: lastX, y: lastY)
        let bounds = displayBounds
        inputStateLock.unlock()
        let hitUnderCursor = MacInputBridge.hitTestWindow(at: curPt, displayBounds: bounds)
        let cursorOnFinderWindow: Bool = {
            guard let h = hitUnderCursor, h.layer == 0, h.windowId != 0,
                  let app = NSRunningApplication(processIdentifier: h.pid) else { return false }
            return app.bundleIdentifier == "com.apple.finder"
        }()

        let query = { () -> String? in
            let frontBundle = NSWorkspace.shared.frontmostApplication?.bundleIdentifier ?? ""
            guard frontBundle == "com.apple.finder" || cursorOnFinderWindow else {
                return nil
            }
            let src = """
            tell application "Finder"
                if (count of Finder windows) > 0 then
                    if collapsed of front Finder window is false then
                        return POSIX path of (target of front Finder window as alias)
                    end if
                end if
            end tell
            return ""
            """
            guard let script = NSAppleScript(source: src) else { return nil }
            var err: NSDictionary?
            let res = script.executeAndReturnError(&err)
            if err != nil { return nil }
            let p = res.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            return p.isEmpty ? nil : p
        }
        let path: String? = Thread.isMainThread ? query() : DispatchQueue.main.sync(execute: query)
        guard let p = path else { return nil }
        let fm = FileManager.default
        var isDir: ObjCBool = false
        if fm.fileExists(atPath: p, isDirectory: &isDir), isDir.boolValue, fm.isWritableFile(atPath: p) {
            return URL(fileURLWithPath: p, isDirectory: true)
        }
        return nil
    }

    private func selectedFinderItems() -> [URL] {
        let query = { () -> [String] in
            let src = """
            tell application "Finder"
                set sel to selection as list
                set outText to ""
                repeat with itemRef in sel
                    try
                        set p to POSIX path of (itemRef as alias)
                        if outText is not "" then set outText to outText & linefeed
                        set outText to outText & p
                    end try
                end repeat
                return outText
            end tell
            """
            guard let script = NSAppleScript(source: src) else { return [] }
            var err: NSDictionary?
            let res = script.executeAndReturnError(&err)
            if err != nil { return [] }
            let raw = res.stringValue ?? ""
            return raw.split(separator: "\n").map { String($0).trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
        }
        let paths: [String] = Thread.isMainThread ? query() : DispatchQueue.main.sync(execute: query)
        var out: [URL] = []
        for p in paths.prefix(64) {
            var st = stat()
            if lstat(p, &st) == 0 && (st.st_mode & S_IFMT) != S_IFLNK {
                let kind = st.st_mode & S_IFMT
                if kind == S_IFREG || kind == S_IFDIR {
                    out.append(URL(fileURLWithPath: p, isDirectory: kind == S_IFDIR))
                }
            }
        }
        return out
    }

    private func handlePullSelectedFilesRequest() {
        // Cleanly abort any active Finder drag ghost (Escape BEFORE LMB UP) before reading selection
        injectInput(kind: 4, a: 0x29, b: 1)
        injectInput(kind: 4, a: 0x29, b: 0)
        injectInput(kind: 2, a: 0, b: 0)

        fileOutQueue.async { [weak self] in
            usleep(35_000)
            guard let self = self, !self.isSessionClosed() else { return }
            let selected = self.selectedFinderItems()
            let entries = MacLiveSession.collectPullEntries(from: selected)
            if entries.isEmpty {
                var emptyPkt = Data([0x05])
                emptyPkt.append(contentsOf: "远端未选中可传输的文件或文件夹".utf8)
                _ = self.enqueueControlFrameBackpressured(frameType: 0x04, payload: emptyPkt)
                return
            }

            let maxTotalBytes: UInt64 = 4 * 1024 * 1024 * 1024
            let chunkSize = 65_536
            let fm = FileManager.default

            for entry in entries {
                if self.isSessionClosed() { break }
                guard let segs = MacLiveSession.sanitizeTransferRelPath(entry.relPath),
                      let relData = segs.joined(separator: "/").data(using: .utf8),
                      relData.count <= 480 else { continue }

                self.fileTransferLock.lock()
                let tid = self.nextHostTransferId
                self.nextHostTransferId &+= 1
                if self.nextHostTransferId == 0 { self.nextHostTransferId = 1 }
                self.fileTransferLock.unlock()

                if entry.isDir {
                    var mkPkt = Data(capacity: 5 + relData.count)
                    mkPkt.append(0x06)
                    var tidLe = tid.littleEndian
                    withUnsafeBytes(of: &tidLe) { mkPkt.append(contentsOf: $0) }
                    mkPkt.append(relData)
                    if !self.enqueueControlFrameBackpressured(frameType: 0x04, payload: mkPkt) { break }
                    continue
                }

                let url = entry.localURL
                guard let attrs = try? fm.attributesOfItem(atPath: url.path),
                      let szNum = attrs[.size] as? NSNumber else { continue }
                let totalSize = szNum.uint64Value
                guard totalSize <= maxTotalBytes,
                      let fh = try? FileHandle(forReadingFrom: url) else { continue }
                defer { try? fh.close() }

                var startPkt = Data(capacity: 13 + relData.count)
                startPkt.append(0x01)
                var tidLe = tid.littleEndian
                var totalLe = totalSize.littleEndian
                withUnsafeBytes(of: &tidLe) { startPkt.append(contentsOf: $0) }
                withUnsafeBytes(of: &totalLe) { startPkt.append(contentsOf: $0) }
                startPkt.append(relData)
                guard self.enqueueControlFrameBackpressured(frameType: 0x04, payload: startPkt) else { break }

                var failed = false
                while !self.isSessionClosed() {
                    let chunk: Data?
                    do {
                        chunk = try fh.read(upToCount: chunkSize)
                    } catch {
                        failed = true
                        break
                    }
                    guard let data = chunk, !data.isEmpty else { break }
                    var chunkPkt = Data(capacity: 5 + data.count)
                    chunkPkt.append(0x02)
                    withUnsafeBytes(of: &tidLe) { chunkPkt.append(contentsOf: $0) }
                    chunkPkt.append(data)
                    if !self.enqueueControlFrameBackpressured(frameType: 0x04, payload: chunkPkt) {
                        failed = true
                        break
                    }
                    usleep(1000)
                }

                var endPkt = Data(capacity: 5)
                endPkt.append((failed || self.isSessionClosed()) ? 0x04 : 0x03)
                withUnsafeBytes(of: &tidLe) { endPkt.append(contentsOf: $0) }
                _ = self.enqueueControlFrameBackpressured(frameType: 0x04, payload: endPkt)
                if failed { break }
            }
        }
    }

    private func defaultFileDropDir() -> URL? {
        // 1. Save directly into currently open frontmost Finder window if active
        if let activeDir = activeFinderDirectory() {
            return activeDir
        }
        // 2. Fallback to Desktop, then Downloads/ZeroBound
        let fm = FileManager.default
        if let desktop = fm.urls(for: .desktopDirectory, in: .userDomainMask).first {
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: desktop.path, isDirectory: &isDir), isDir.boolValue {
                return desktop
            }
        }
        if let downloads = fm.urls(for: .downloadsDirectory, in: .userDomainMask).first {
            let dir = downloads.appendingPathComponent("ZeroBound", isDirectory: true)
            try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
            return dir
        }
        return nil
    }

    private func allocateUniqueDestURL(dir: URL, sanitizedName: String) -> URL {
        let fm = FileManager.default
        let direct = dir.appendingPathComponent(sanitizedName, isDirectory: false)
        if !fm.fileExists(atPath: direct.path) {
            return direct
        }
        let ns = sanitizedName as NSString
        let ext = ns.pathExtension
        let stem = ext.isEmpty ? sanitizedName : ns.deletingPathExtension
        for idx in 1...999 {
            let candName = ext.isEmpty ? "\(stem) (\(idx))" : "\(stem) (\(idx)).\(ext)"
            let cand = dir.appendingPathComponent(candName, isDirectory: false)
            if !fm.fileExists(atPath: cand.path) {
                return cand
            }
        }
        let ts = Int(Date().timeIntervalSince1970)
        return dir.appendingPathComponent("\(ts)_\(sanitizedName)", isDirectory: false)
    }

    private func handleIncomingFilePacket(subKind: UInt8, transferId: UInt32, payload: Data) {
        let maxTotalBytes: UInt64 = 4 * 1024 * 1024 * 1024
        switch subKind {
        case 6: // FILE_MKDIR (empty directory marker)
            guard !payload.isEmpty, payload.count <= 480,
                  let rawRel = String(data: payload, encoding: .utf8),
                  let segs = MacLiveSession.sanitizeTransferRelPath(rawRel) else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "invalid_dirname")
                return
            }
            guard let baseDir = defaultFileDropDir(),
                  MacLiveSession.ensureSafeSubdirectory(baseDir: baseDir, segments: segs) != nil else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "mkdir_failed")
                return
            }
            let leaf = baseDir.lastPathComponent
            let dirLabel: String
            if leaf.caseInsensitiveCompare("Desktop") == .orderedSame || leaf.isEmpty {
                dirLabel = "桌面"
            } else if leaf.caseInsensitiveCompare("ZeroBound") == .orderedSame {
                dirLabel = "下载/ZeroBound"
            } else {
                dirLabel = leaf
            }
            sendFileAck(transferId: transferId, ok: true, savedPath: "\(dirLabel)/\(segs.first ?? "")", error: "")

        case 1: // FILE_START
            cleanupActiveFileTransfer()
            guard payload.count >= 9, payload.count <= 512 else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "invalid_start_header")
                return
            }
            let totalSize = UInt64(littleEndian: payload.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 0, as: UInt64.self) })
            guard totalSize <= maxTotalBytes else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "file_too_large")
                return
            }
            guard let rawName = String(data: payload.subdata(in: 8..<payload.count), encoding: .utf8),
                  let segs = MacLiveSession.sanitizeTransferRelPath(rawName),
                  let sanitized = segs.last else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "invalid_filename")
                return
            }
            guard let baseDir = defaultFileDropDir() else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "dest_dir_unavailable")
                return
            }
            let parentSegs = segs.count > 1 ? Array(segs.dropLast()) : []
            guard let destDir = MacLiveSession.ensureSafeSubdirectory(baseDir: baseDir, segments: parentSegs) else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "mkdir_failed")
                return
            }
            let tmpName = ".zb_\(getpid())_\(transferId)_\(Int(Date().timeIntervalSince1970 * 1000)).zbpart"
            let tmpURL = destDir.appendingPathComponent(tmpName, isDirectory: false)
            let tmpFd = Darwin.open(tmpURL.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
            guard tmpFd >= 0 else {
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "create_temp_failed")
                return
            }
            let fh = FileHandle(fileDescriptor: tmpFd, closeOnDealloc: true)
            fileTransferLock.lock()
            activeFileTransfer = IncomingFileTransfer(
                transferId: transferId,
                sanitizedName: sanitized,
                destDir: destDir,
                tmpURL: tmpURL,
                totalSize: totalSize,
                received: 0,
                handle: fh
            )
            fileTransferLock.unlock()

        case 2: // FILE_CHUNK
            fileTransferLock.lock()
            guard var cur = activeFileTransfer, cur.transferId == transferId else {
                fileTransferLock.unlock()
                return
            }
            let nextTotal = cur.received &+ UInt64(payload.count)
            if nextTotal < cur.received || nextTotal > cur.totalSize || nextTotal > maxTotalBytes {
                activeFileTransfer = nil
                fileTransferLock.unlock()
                try? cur.handle?.close()
                try? FileManager.default.removeItem(at: cur.tmpURL)
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "size_overflow")
                return
            }
            do {
                try cur.handle?.write(contentsOf: payload)
                cur.received = nextTotal
                activeFileTransfer = cur
                fileTransferLock.unlock()
            } catch {
                activeFileTransfer = nil
                fileTransferLock.unlock()
                try? cur.handle?.close()
                try? FileManager.default.removeItem(at: cur.tmpURL)
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "disk_write_failed")
            }

        case 3: // FILE_FINISH
            fileTransferLock.lock()
            let taken = activeFileTransfer
            activeFileTransfer = nil
            fileTransferLock.unlock()
            guard let cur = taken, cur.transferId == transferId, cur.received == cur.totalSize else {
                if let cur = taken {
                    try? cur.handle?.close()
                    try? FileManager.default.removeItem(at: cur.tmpURL)
                }
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "size_mismatch")
                return
            }
            do {
                try cur.handle?.synchronize()
                try cur.handle?.close()
            } catch {
                try? FileManager.default.removeItem(at: cur.tmpURL)
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "flush_failed")
                return
            }
            let dstURL = allocateUniqueDestURL(dir: cur.destDir, sanitizedName: cur.sanitizedName)
            guard dstURL.deletingLastPathComponent().standardizedFileURL == cur.destDir.standardizedFileURL else {
                try? FileManager.default.removeItem(at: cur.tmpURL)
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "invalid_dest_parent")
                return
            }
            do {
                try FileManager.default.moveItem(at: cur.tmpURL, to: dstURL)
                let leaf = cur.destDir.lastPathComponent
                let dirLabel: String
                if leaf.caseInsensitiveCompare("Desktop") == .orderedSame || leaf.isEmpty {
                    dirLabel = "桌面"
                } else if leaf.caseInsensitiveCompare("ZeroBound") == .orderedSame {
                    dirLabel = "下载/ZeroBound"
                } else {
                    dirLabel = leaf
                }
                sendFileAck(transferId: transferId, ok: true, savedPath: "\(dirLabel)/\(dstURL.lastPathComponent)", error: "")
            } catch {
                try? FileManager.default.removeItem(at: cur.tmpURL)
                sendFileAck(transferId: transferId, ok: false, savedPath: "", error: "rename_failed")
            }

        case 4: // FILE_CANCEL
            cleanupActiveFileTransfer()

        default:
            break
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        closeSession()
    }

    /// Wakes macOS HID & cursor presentation state (equivalent to physically touching the Mac
    /// mouse) so remote mouse clicks & movement work immediately upon connecting AND recover
    /// automatically whenever macOS or a third-party utility auto-hides the cursor mid-session.
    private func unhideMacCursorOnMain() {
        DispatchQueue.main.async {
            NSCursor.setHiddenUntilMouseMoves(false)
            NSCursor.unhide()
            NSCursor.arrow.set()
        }
    }

    private func wakeMacHidSystem(force: Bool) {
        let now = CFAbsoluteTimeGetCurrent()
        inputStateLock.lock()
        if !force && (now - lastHidWakeTime) < 8.0 {
            inputStateLock.unlock()
            return
        }
        lastHidWakeTime = now
        displayBounds = CGDisplayBounds(CGMainDisplayID())
        var aid: IOPMAssertionID = 0
        if IOPMAssertionDeclareUserActivity(
            "ZeroBound remote control activity" as CFString,
            kIOPMUserActiveLocal,
            &aid
        ) == kIOReturnSuccess {
            if hidWakeAssertion != 0 {
                IOPMAssertionRelease(hidWakeAssertion)
            }
            hidWakeAssertion = aid
        }
        CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
        CGDisplayShowCursor(CGMainDisplayID())
        if force {
            if let curPt = CGEvent(source: nil)?.location {
                lastX = curPt.x
                lastY = curPt.y
            }
            let lx = lastX
            let ly = lastY
            let bounds = displayBounds
            let cursorHidden = !MacInputBridge.isCursorVisible()
            cachedHasSessionTap = MacInputBridge.hasActiveExternalSessionMouseTap()
            lastTapListCheckTime = now
            // Only nudge IOHIDSystem when cursor is actually hidden without an active session KVM tap,
            // avoiding async HID cursor-offset races against the very first remote MOUSE_ABS packet.
            if cursorHidden && !cachedHasSessionTap && hidConnect != 0 {
                MacInputBridge.postHidRelativeWake(conn: hidConnect, at: CGPoint(x: lx, y: ly))
            }
            inputStateLock.unlock()
            if cursorHidden {
                unhideMacCursorOnMain()
            }
            let localPt = CGPoint(x: lx - bounds.origin.x, y: ly - bounds.origin.y)
            CGDisplayMoveCursorToPoint(CGMainDisplayID(), localPt)
            let pt1 = CGPoint(x: min(bounds.maxX - 1, lx + 1), y: ly)
            let pt0 = CGPoint(x: lx, y: ly)
            if let ev1 = CGEvent(mouseEventSource: eventSource, mouseType: .mouseMoved, mouseCursorPosition: pt1, mouseButton: .left) {
                ev1.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                ev1.setIntegerValueField(.mouseEventDeltaX, value: 1)
                ev1.setIntegerValueField(.mouseEventDeltaY, value: 0)
                ev1.post(tap: .cghidEventTap)
            }
            if let ev0 = CGEvent(mouseEventSource: eventSource, mouseType: .mouseMoved, mouseCursorPosition: pt0, mouseButton: .left) {
                ev0.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                ev0.setIntegerValueField(.mouseEventDeltaX, value: -1)
                ev0.setIntegerValueField(.mouseEventDeltaY, value: 0)
                ev0.post(tap: .cghidEventTap)
            }
            return
        }
        inputStateLock.unlock()
    }

    /// Must be called with `inputStateLock` held.
    private func stampMouseEvent(
        _ ev: CGEvent,
        deltaX: Int64?,
        deltaY: Int64?,
        eventNum: Int64?
    ) {
        ev.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        ev.flags = activeModifiers
        ev.setIntegerValueField(.mouseEventSubtype, value: Int64(CGEventMouseSubtype.defaultType.rawValue))
        if let dx = deltaX, let dy = deltaY {
            ev.setIntegerValueField(.mouseEventDeltaX, value: dx)
            ev.setIntegerValueField(.mouseEventDeltaY, value: dy)
            ev.setDoubleValueField(.mouseEventDeltaX, value: Double(dx))
            ev.setDoubleValueField(.mouseEventDeltaY, value: Double(dy))
        }
        if let num = eventNum {
            ev.setIntegerValueField(.mouseEventNumber, value: num)
        }
    }

    /// Must be called with `inputStateLock` held.
    private func cachedOrFreshHitWindow(at pt: CGPoint, now: CFAbsoluteTime, force: Bool) -> MacInputBridge.HitWindow? {
        if !force,
           let cached = cachedHitWindow,
           (now - cachedHitTime) < 0.04,
           hypot(pt.x - cachedHitPos.x, pt.y - cachedHitPos.y) < 24.0 {
            return cached
        }
        let hit = MacInputBridge.hitTestWindow(at: pt, displayBounds: displayBounds)
        cachedHitWindow = hit
        cachedHitTime = now
        cachedHitPos = pt
        return hit
    }

    /// Must be called with `inputStateLock` held.
    private func annotateEvent(_ ev: CGEvent, hit: MacInputBridge.HitWindow?) {
        guard let h = hit else { return }
        ev.setIntegerValueField(.eventTargetUnixProcessID, value: Int64(h.pid))
        if h.windowId != 0 {
            ev.setIntegerValueField(.mouseEventWindowUnderMousePointer, value: Int64(h.windowId))
            ev.setIntegerValueField(.mouseEventWindowUnderMousePointerThatCanHandleThisEvent, value: Int64(h.windowId))
        }
    }

    /// Must be called with `inputStateLock` held.
    /// Continuously detects BOTH macOS cursor auto-hide (`CGCursorIsVisible() == 0`) AND active
    /// external `kCGSessionEventTap` mouse filters (e.g. software KVMs / cursor-hiders) that swallow
    /// `.cghidEventTap` events mid-session, switching cleanly to direct `CGEventPostToPid` delivery
    /// (verified on macOS 27 to deliver directly past active `kCGSessionEventTap` filters)!
    private func evaluateTapAndCursorHealth(targetPt: CGPoint, now: CFAbsoluteTime, isPress: Bool) {
        if (now - lastTapListCheckTime) >= 1.0 {
            cachedHasSessionTap = MacInputBridge.hasActiveExternalSessionMouseTap()
            lastTapListCheckTime = now
        }

        let anyButtonDown = leftDown || rightDown || middleDown || btn3Down || btn4Down
        // Never flip delivery modes mid-drag while a mouse button is held down!
        if anyButtonDown && !isPress {
            return
        }
        let cursorVisible = MacInputBridge.isCursorVisible()
        if !cursorVisible && !anyButtonDown && (now - lastCursorWakeTime) >= 0.50 {
            lastCursorWakeTime = now
            CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
            CGDisplayShowCursor(CGMainDisplayID())
            unhideMacCursorOnMain()
            // Only send IOHIDSystem relative wake when no external session KVM tap is holding the cursor
            if !cachedHasSessionTap && hidConnect != 0 {
                MacInputBridge.postHidRelativeWake(conn: hidConnect, at: targetPt)
            }
        }

        // Exact signature verified live on macOS 27: when an external kCGSessionEventTap filter
        // (e.g. Oink KVM) hides the Mac cursor (`CGCursorIsVisible() == 0`), it swallows 100% of
        // `.cghidEventTap` events even though `CGEventGetLocation` still advances. Switch to
        // direct `CGEventPostToPid` immediately (0 ms) and stay in it while cursor remains hidden!
        if !cursorVisible && cachedHasSessionTap {
            if !directPidMode {
                directPidMode = true
                directModeFromHiddenTap = true
                directModeEnteredTime = now
                consecutiveSwallowedCount = 0
                pendingVerifyOrigin = nil
            }
            return
        }

        // Secondary self-verifying check: if `.cghidEventTap` failed to move the OS cursor away
        // from `pendingVerifyOrigin` after the 10ms settle window, escalate to `directPidMode`.
        if !directPidMode {
            let canCheck = (now - pendingVerifyTime) >= 0.010
            if let origin = pendingVerifyOrigin, canCheck {
                if let actual = CGEvent(source: nil)?.location {
                    let actualMoved = hypot(actual.x - origin.x, actual.y - origin.y)
                    let requestedMoved = hypot(lastPostedTarget.x - origin.x, lastPostedTarget.y - origin.y)
                    pendingVerifyOrigin = nil
                    if actualMoved < 4.0 && requestedMoved >= 18.0 {
                        consecutiveSwallowedCount += 1
                        if isPress || !cursorVisible || consecutiveSwallowedCount >= 2 {
                            directPidMode = true
                            directModeFromHiddenTap = false
                            directModeEnteredTime = now
                            consecutiveSwallowedCount = 0
                            return
                        }
                    } else {
                        consecutiveSwallowedCount = 0
                    }
                } else {
                    pendingVerifyOrigin = nil
                }
            }
            if isPress && (now - lastMoveEventTime) >= 0.010 {
                if let actual = CGEvent(source: nil)?.location,
                   hypot(actual.x - targetPt.x, actual.y - targetPt.y) >= 18.0 {
                    directPidMode = true
                    directModeFromHiddenTap = false
                    directModeEnteredTime = now
                    consecutiveSwallowedCount = 0
                    pendingVerifyOrigin = nil
                    return
                }
            }
        } else if !anyButtonDown && !isPress && cursorVisible &&
                  (directModeFromHiddenTap || (now - directModeEnteredTime) >= 3.0) {
            // Cursor is visible again (and no buttons held): return cleanly to native `.cghidEventTap`!
            directPidMode = false
            directModeFromHiddenTap = false
            consecutiveSwallowedCount = 0
            pendingVerifyOrigin = nil
        }
    }

    private func injectInput(kind: UInt8, a: Int32, b: Int32) {
        wakeMacHidSystem(force: false)
        inputStateLock.lock()
        let now = CFAbsoluteTimeGetCurrent()
        switch kind {
        case 1: // MOUSE_ABS
            let normX = CGFloat(min(max(Int(a), 0), 65535)) / 65535.0
            let normY = CGFloat(min(max(Int(b), 0), 65535)) / 65535.0
            let x = displayBounds.origin.x + normX * displayBounds.width
            let y = displayBounds.origin.y + normY * displayBounds.height
            var dx = Int64((x - lastX).rounded())
            let dy = Int64((y - lastY).rounded())
            let firstMove = !hasSentFirstMove
            let idleWake = (now - lastMoveEventTime) > 1.0
            if (firstMove || idleWake) && dx == 0 && dy == 0 {
                dx = 1
            }
            hasSentFirstMove = true
            lastX = x
            lastY = y
            lastMoveEventTime = now
            let pt = CGPoint(x: x, y: y)

            evaluateTapAndCursorHealth(targetPt: pt, now: now, isPress: false)

            let anyButtonDown = leftDown || rightDown || middleDown || btn3Down || btn4Down
            if (firstMove || idleWake) && !anyButtonDown && !MacInputBridge.isCursorVisible() && (now - lastCursorWakeTime) >= 0.50 {
                lastCursorWakeTime = now
                CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                CGDisplayShowCursor(CGMainDisplayID())
                unhideMacCursorOnMain()
            }

            let evType: CGEventType
            let btn: CGMouseButton
            let dragBtnNum: Int64
            if leftDown {
                evType = .leftMouseDragged
                btn = .left
                dragBtnNum = 0
            } else if rightDown {
                evType = .rightMouseDragged
                btn = .right
                dragBtnNum = 1
            } else if middleDown {
                evType = .otherMouseDragged
                btn = .center
                dragBtnNum = 2
            } else if btn3Down {
                evType = .otherMouseDragged
                btn = CGMouseButton(rawValue: 3) ?? .center
                dragBtnNum = 3
            } else if btn4Down {
                evType = .otherMouseDragged
                btn = CGMouseButton(rawValue: 4) ?? .center
                dragBtnNum = 4
            } else {
                evType = .mouseMoved
                btn = .left
                dragBtnNum = 0
            }
            let dragNum: Int64? = anyButtonDown ? activeButtonEventNum : nil

            // Apply real-time Accessibility window move/resize assist whenever active (fixes window
            // dragging in `directPidMode` and whenever WindowServer suppresses synthetic titlebar drags).
            var handledByAxDirect = false
            if leftDown, var axDrag = axWindowDrag {
                let res = MacInputBridge.updateAxWindowDrag(&axDrag, currentPt: pt, displayBounds: displayBounds)
                switch res {
                case .waiting:
                    axWindowDrag = axDrag
                case .applied(let newBounds):
                    axWindowDrag = axDrag
                    if var drag = dragTargetWindow {
                        drag.bounds = newBounds
                        dragTargetWindow = drag
                    }
                    if directPidMode {
                        CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                        CGDisplayMoveCursorToPoint(
                            CGMainDisplayID(),
                            CGPoint(x: x - displayBounds.origin.x, y: y - displayBounds.origin.y)
                        )
                        handledByAxDirect = true
                    }
                case .cancelledByNative:
                    axWindowDrag = nil
                }
            }

            if handledByAxDirect {
                // Cursor and AX window position already updated at full frame rate above.
            } else if directPidMode {
                CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                CGDisplayMoveCursorToPoint(
                    CGMainDisplayID(),
                    CGPoint(x: x - displayBounds.origin.x, y: y - displayBounds.origin.y)
                )
                // Preserve latched drag target (pid/wid/layer) while refreshing live window bounds
                // every 16ms so moving/resizing a window never drifts quadratically!
                let hit: MacInputBridge.HitWindow?
                if anyButtonDown, var drag = dragTargetWindow {
                    if drag.windowId != 0 && (now - dragBoundsRefreshTime) >= 0.016 {
                        dragBoundsRefreshTime = now
                        if let updated = MacInputBridge.liveBounds(forWindowId: drag.windowId) {
                            drag.bounds = updated
                            dragTargetWindow = drag
                        }
                    }
                    hit = drag
                } else {
                    hit = cachedOrFreshHitWindow(at: pt, now: now, force: false)
                }
                if let ev = MacInputBridge.makeDirectMouseCGEvent(
                    cgType: evType,
                    button: btn,
                    globalPt: pt,
                    hit: hit,
                    modifiers: activeModifiers,
                    eventNum: dragNum ?? 0,
                    clickCount: anyButtonDown ? (leftDown ? clickCount : 1) : 0,
                    pressure: anyButtonDown ? 1.0 : 0.0,
                    source: eventSource
                ) {
                    stampMouseEvent(ev, deltaX: dx, deltaY: dy, eventNum: dragNum)
                    annotateEvent(ev, hit: hit)
                    if let h = hit {
                        ev.postToPid(h.pid)
                    } else {
                        ev.post(tap: .cghidEventTap)
                    }
                }
            } else {
                let needOrigin = !anyButtonDown && (pendingVerifyOrigin == nil)
                let preLoc = needOrigin ? CGEvent(source: nil)?.location : nil
                if let ev = CGEvent(mouseEventSource: eventSource, mouseType: evType, mouseCursorPosition: pt, mouseButton: btn) {
                    stampMouseEvent(ev, deltaX: dx, deltaY: dy, eventNum: dragNum)
                    if anyButtonDown {
                        ev.setIntegerValueField(.mouseEventButtonNumber, value: dragBtnNum)
                        ev.setIntegerValueField(.mouseEventClickState, value: leftDown ? clickCount : 1)
                        ev.setDoubleValueField(.mouseEventPressure, value: 1.0)
                    }
                    ev.post(tap: .cghidEventTap)
                }
                lastPostedTarget = pt
                if needOrigin, let pre = preLoc, hypot(pre.x - pt.x, pre.y - pt.y) >= 18.0 {
                    pendingVerifyOrigin = pre
                    pendingVerifyTime = now
                }
            }

        case 2: // MOUSE_BTN (0=left, 1=right, 2=middle, 3=X1/Back, 4=X2/Forward)
            let pt = CGPoint(x: lastX, y: lastY)
            let pressed = (b != 0)
            let wasAnyButtonDown = leftDown || rightDown || middleDown || btn3Down || btn4Down
            evaluateTapAndCursorHealth(targetPt: pt, now: now, isPress: pressed)

            if a == 0 && pressed {
                if (now - lastClickTime) <= 0.45 && hypot(pt.x - lastClickPos.x, pt.y - lastClickPos.y) <= 8.0 {
                    clickCount = min(clickCount + 1, 3)
                } else {
                    clickCount = 1
                }
                lastClickTime = now
                lastClickPos = pt
            }
            let evClickCount: Int64 = (a == 0) ? clickCount : 1
            if pressed {
                mouseEventSeq &+= 1
                if mouseEventSeq <= 0 { mouseEventSeq = 1 }
                activeButtonEventNum = mouseEventSeq
            }
            let evNum = activeButtonEventNum

            if a == 0 { leftDown = pressed }
            if a == 1 { rightDown = pressed }
            if a == 2 { middleDown = pressed }
            if a == 3 { btn3Down = pressed }
            if a == 4 { btn4Down = pressed }
            let nowAnyButtonDown = leftDown || rightDown || middleDown || btn3Down || btn4Down

            let (evType, btn): (CGEventType, CGMouseButton)
            switch a {
            case 0:
                (evType, btn) = (pressed ? .leftMouseDown : .leftMouseUp, .left)
            case 1:
                (evType, btn) = (pressed ? .rightMouseDown : .rightMouseUp, .right)
            case 3:
                (evType, btn) = (pressed ? .otherMouseDown : .otherMouseUp, CGMouseButton(rawValue: 3) ?? .center)
            case 4:
                (evType, btn) = (pressed ? .otherMouseDown : .otherMouseUp, CGMouseButton(rawValue: 4) ?? .center)
            default:
                (evType, btn) = (pressed ? .otherMouseDown : .otherMouseUp, .center)
            }

            if directPidMode {
                CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                CGDisplayMoveCursorToPoint(
                    CGMainDisplayID(),
                    CGPoint(x: pt.x - displayBounds.origin.x, y: pt.y - displayBounds.origin.y)
                )
                let hit: MacInputBridge.HitWindow?
                if pressed {
                    let fresh = cachedOrFreshHitWindow(at: pt, now: now, force: true)
                    if !wasAnyButtonDown {
                        dragTargetWindow = fresh
                        dragBoundsRefreshTime = now
                    }
                    // Never latch Window Server, Dock, Menu Bar, or popup menus (layer >= 20) as keyboard focus!
                    if let f = fresh, f.windowId != 0, !f.isWindowServer, f.layer >= 0, f.layer < 20 {
                        lastFocusedWindow = f
                        lastFocusedEpoch = MacLiveHost.shared.getFrontmostState().epoch
                    } else {
                        lastFocusedWindow = nil
                    }
                    hit = dragTargetWindow ?? fresh
                } else {
                    if var drag = dragTargetWindow {
                        if drag.windowId != 0, let updated = MacInputBridge.liveBounds(forWindowId: drag.windowId) {
                            drag.bounds = updated
                        }
                        hit = drag
                    } else {
                        hit = cachedOrFreshHitWindow(at: pt, now: now, force: false)
                    }
                    if !nowAnyButtonDown {
                        dragTargetWindow = nil
                    }
                }
                // Bring clicked background app to foreground BEFORE posting mouseDown so the
                // target window is key/active when `CGEventPostToPid` delivers the click!
                if pressed, let h = hit, h.layer == 0, h.pid != MacLiveHost.shared.getFrontmostPid() {
                    let pid = h.pid
                    inputStateLock.unlock()
                    DispatchQueue.main.async {
                        let activated: Bool
                        if let app = NSRunningApplication(processIdentifier: pid) {
                            if #available(macOS 14.0, *) {
                                activated = app.activate(options: [])
                            } else {
                                activated = app.activate(options: [.activateIgnoringOtherApps])
                            }
                        } else {
                            activated = false
                        }
                        if activated {
                            MacLiveHost.shared.setFrontmostPid(pid)
                        } else {
                            MacLiveHost.shared.refreshWorkspaceMetadataOnMain()
                        }
                    }
                    usleep(10_000)
                    inputStateLock.lock()
                    if isSessionClosed() {
                        inputStateLock.unlock()
                        return
                    }
                }
                if pressed && (now - lastMoveEventTime) > 0.008 {
                    if let mv = MacInputBridge.makeDirectMouseCGEvent(
                        cgType: .mouseMoved,
                        button: .left,
                        globalPt: pt,
                        hit: hit,
                        modifiers: activeModifiers,
                        eventNum: 0,
                        clickCount: 0,
                        pressure: 0.0,
                        source: eventSource
                    ) {
                        stampMouseEvent(mv, deltaX: 0, deltaY: 0, eventNum: nil)
                        annotateEvent(mv, hit: hit)
                        if let h = hit {
                            mv.postToPid(h.pid)
                        } else {
                            mv.post(tap: .cghidEventTap)
                        }
                    }
                    lastMoveEventTime = now
                }
                if pressed && a == 0 && evClickCount == 1 {
                    axWindowDrag = MacInputBridge.prepareAxWindowDrag(at: pt, hit: hit, requireStuckCheck: false)
                } else if !pressed && a == 0 {
                    axWindowDrag = nil
                }
                if let ev = MacInputBridge.makeDirectMouseCGEvent(
                    cgType: evType,
                    button: btn,
                    globalPt: pt,
                    hit: hit,
                    modifiers: activeModifiers,
                    eventNum: evNum,
                    clickCount: evClickCount,
                    pressure: pressed ? 1.0 : 0.0,
                    source: eventSource
                ) {
                    stampMouseEvent(ev, deltaX: 0, deltaY: 0, eventNum: evNum)
                    ev.setIntegerValueField(.mouseEventClickState, value: evClickCount)
                    ev.setIntegerValueField(.mouseEventButtonNumber, value: Int64(a))
                    annotateEvent(ev, hit: hit)
                    if let h = hit {
                        ev.postToPid(h.pid)
                    } else {
                        ev.post(tap: .cghidEventTap)
                    }
                }
            } else {
                // Native `.cghidEventTap` mode drives WindowServer drags directly with pressure +
                // clickState fields below, so never arm AX drag override here (prevents Chromium/
                // Electron tab-strip or address-bar false captures).
                if !pressed && a == 0 {
                    axWindowDrag = nil
                }
                if !nowAnyButtonDown {
                    dragTargetWindow = nil
                }
                if pressed && (now - lastMoveEventTime) > 0.015 {
                    if let mv = CGEvent(mouseEventSource: eventSource, mouseType: .mouseMoved, mouseCursorPosition: pt, mouseButton: .left) {
                        stampMouseEvent(mv, deltaX: 0, deltaY: 0, eventNum: nil)
                        mv.post(tap: .cghidEventTap)
                    }
                    lastMoveEventTime = now
                }
                if let ev = CGEvent(mouseEventSource: eventSource, mouseType: evType, mouseCursorPosition: pt, mouseButton: btn) {
                    stampMouseEvent(ev, deltaX: 0, deltaY: 0, eventNum: evNum)
                    ev.setIntegerValueField(.mouseEventClickState, value: evClickCount)
                    ev.setIntegerValueField(.mouseEventButtonNumber, value: Int64(a))
                    ev.setDoubleValueField(.mouseEventPressure, value: pressed ? 1.0 : 0.0)
                    ev.post(tap: .cghidEventTap)
                }
            }

        case 3: // MOUSE_WHEEL
            let pt = CGPoint(x: lastX, y: lastY)
            evaluateTapAndCursorHealth(targetPt: pt, now: now, isPress: false)
            if let ev = CGEvent(
                scrollWheelEvent2Source: eventSource,
                units: .line,
                wheelCount: 2,
                wheel1: b * 3,
                wheel2: a * 3,
                wheel3: 0
            ) {
                ev.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                ev.location = pt
                ev.flags = activeModifiers
                if directPidMode {
                    CGAssociateMouseAndMouseCursorPosition(boolean_t(1))
                    CGDisplayMoveCursorToPoint(
                        CGMainDisplayID(),
                        CGPoint(x: pt.x - displayBounds.origin.x, y: pt.y - displayBounds.origin.y)
                    )
                    let hit = cachedOrFreshHitWindow(at: pt, now: now, force: false)
                    annotateEvent(ev, hit: hit)
                    if let h = hit {
                        ev.postToPid(h.pid)
                    } else {
                        ev.post(tap: .cghidEventTap)
                    }
                } else {
                    ev.post(tap: .cghidEventTap)
                }
            }

        case 4: // KEY (USB HID Usage Page 0x07 -> macOS CGKeyCode)
            let hid = UInt16(a & 0xFF)
            let isDown = (b != 0)
            updateModifierFlags(hid: hid, down: isDown)
            if let vk = Self.hidToMacKeyCode(hid) {
                if isDown {
                    pressedKeyCodes.insert(vk)
                } else {
                    pressedKeyCodes.remove(vk)
                }
                if let ev = CGEvent(keyboardEventSource: eventSource, virtualKey: vk, keyDown: isDown) {
                    ev.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                    var keyFlags = activeModifiers
                    if (0x53...0x63).contains(hid) || hid == 0x67 {
                        // macOS Numpad keys MUST carry `.maskNumericPad` so Terminal/Calc/IDEs accept keypad input.
                        keyFlags.insert(.maskNumericPad)
                    } else if (0x4F...0x52).contains(hid) {
                        keyFlags.insert([.maskNumericPad, .maskSecondaryFn])
                    } else if (0x3A...0x45).contains(hid) || (0x49...0x4E).contains(hid) {
                        keyFlags.insert(.maskSecondaryFn)
                    }
                    ev.flags = keyFlags
                    if directPidMode {
                        let front = MacLiveHost.shared.getFrontmostState()
                        let targetPid: pid_t
                        let targetWid: CGWindowID
                        if let focused = lastFocusedWindow, focused.windowId != 0, !focused.isWindowServer,
                           (focused.pid == front.pid ||
                            (focused.layer > 0 && focused.layer < 20 &&
                             lastFocusedEpoch == front.epoch &&
                             MacInputBridge.isWindowOnScreen(focused.windowId))) {
                            targetPid = focused.pid
                            targetWid = focused.windowId
                        } else {
                            targetPid = front.pid
                            targetWid = MacInputBridge.topWindowId(forPid: front.pid)
                        }
                        if targetPid > 0 {
                            if isDown {
                                lastKeyTarget = (targetPid, targetWid)
                            }
                            ev.setIntegerValueField(.eventTargetUnixProcessID, value: Int64(targetPid))
                            if targetWid != 0, let wf = MacInputBridge.windowNumberEventField {
                                ev.setIntegerValueField(wf, value: Int64(targetWid))
                            }
                            ev.postToPid(targetPid)
                        } else {
                            ev.post(tap: .cghidEventTap)
                        }
                    } else {
                        ev.post(tap: .cghidEventTap)
                    }
                }
            }

        case 10: // INPUT_SYNC_LOCK_STATE (a = lock_bits, b = valid_mask; bit 0 = CapsLock)
            let validMask = UInt32(bitPattern: b)
            if (validMask & 0x01) != 0 {
                let desiredCaps = (UInt32(bitPattern: a) & 0x01) != 0
                let hostCaps = CGEventSource.flagsState(.hidSystemState).contains(.maskAlphaShift)
                if desiredCaps != hostCaps {
                    if let down = CGEvent(keyboardEventSource: eventSource, virtualKey: 0x39, keyDown: true),
                       let up = CGEvent(keyboardEventSource: eventSource, virtualKey: 0x39, keyDown: false) {
                        down.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                        up.timestamp = down.timestamp &+ 1_000_000
                        down.post(tap: .cghidEventTap)
                        up.post(tap: .cghidEventTap)
                    }
                }
            }

        case 12: // INPUT_UNICODE_CHAR (a = Unicode scalar value, b = flags)
            let rawScalar = UInt32(bitPattern: a)
            guard rawScalar != 0, let scalar = UnicodeScalar(rawScalar) else { break }
            let utf16Units = Array(String(scalar).utf16)
            guard !utf16Units.isEmpty else { break }
            let baseTs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
            for (idx, isDown) in [(0, true), (1, false)] {
                guard let ev = CGEvent(keyboardEventSource: eventSource, virtualKey: 0, keyDown: isDown) else {
                    continue
                }
                ev.timestamp = baseTs &+ UInt64(idx) * 500_000
                // Never leak latched Shift/Ctrl/Cmd modifiers into committed Unicode characters.
                ev.flags = []
                utf16Units.withUnsafeBufferPointer { buf in
                    if let base = buf.baseAddress {
                        ev.keyboardSetUnicodeString(stringLength: buf.count, unicodeString: base)
                    }
                }
                if directPidMode {
                    let front = MacLiveHost.shared.getFrontmostState()
                    let targetPid: pid_t
                    let targetWid: CGWindowID
                    if let focused = lastFocusedWindow, focused.windowId != 0, !focused.isWindowServer,
                       (focused.pid == front.pid ||
                        (focused.layer > 0 && focused.layer < 20 &&
                         lastFocusedEpoch == front.epoch &&
                         MacInputBridge.isWindowOnScreen(focused.windowId))) {
                        targetPid = focused.pid
                        targetWid = focused.windowId
                    } else {
                        targetPid = front.pid
                        targetWid = MacInputBridge.topWindowId(forPid: front.pid)
                    }
                    if targetPid > 0 {
                        ev.setIntegerValueField(.eventTargetUnixProcessID, value: Int64(targetPid))
                        if targetWid != 0, let wf = MacInputBridge.windowNumberEventField {
                            ev.setIntegerValueField(wf, value: Int64(targetWid))
                        }
                        ev.postToPid(targetPid)
                    } else {
                        ev.post(tap: .cghidEventTap)
                    }
                } else {
                    ev.post(tap: .cghidEventTap)
                }
            }

        default:
            break
        }
        inputStateLock.unlock()
    }

    private func updateModifierFlags(hid: UInt16, down: Bool) {
        let flag: CGEventFlags
        switch hid {
        case 0xE0, 0xE4: flag = .maskControl
        case 0xE1, 0xE5: flag = .maskShift
        case 0xE2, 0xE6: flag = .maskAlternate
        case 0xE3, 0xE7: flag = .maskCommand
        default: return
        }
        if down {
            activeModifiers.insert(flag)
        } else {
            activeModifiers.remove(flag)
        }
    }

    private func releaseHeldInputs() {
        inputStateLock.lock()
        let useDirect = directPidMode
        let pt = CGPoint(x: lastX, y: lastY)
        let bounds = displayBounds
        let evNum = activeButtonEventNum
        let relLeft = leftDown
        let relRight = rightDown
        let relMiddle = middleDown
        let relBtn3 = btn3Down
        let relBtn4 = btn4Down
        let relKeys = pressedKeyCodes
        let relTarget = dragTargetWindow ?? cachedHitWindow
        let relKeyTarget = lastKeyTarget
        leftDown = false
        rightDown = false
        middleDown = false
        btn3Down = false
        btn4Down = false
        activeModifiers = []
        pressedKeyCodes.removeAll(keepingCapacity: false)
        dragTargetWindow = nil
        axWindowDrag = nil
        lastFocusedWindow = nil
        lastKeyTarget = nil
        inputStateLock.unlock()

        let resolvedTarget: MacInputBridge.HitWindow? = useDirect
            ? (relTarget ?? MacInputBridge.hitTestWindow(at: pt, displayBounds: bounds))
            : nil

        let makeAndPostMouseRelease: (CGEventType, CGMouseButton) -> Void = { evType, btn in
            let ev: CGEvent?
            if useDirect {
                ev = MacInputBridge.makeDirectMouseCGEvent(
                    cgType: evType,
                    button: btn,
                    globalPt: pt,
                    hit: resolvedTarget,
                    modifiers: [],
                    eventNum: evNum,
                    clickCount: 1,
                    pressure: 0.0,
                    source: self.eventSource
                )
            } else {
                ev = CGEvent(mouseEventSource: self.eventSource, mouseType: evType, mouseCursorPosition: pt, mouseButton: btn)
            }
            guard let ev = ev else { return }
            ev.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
            ev.setIntegerValueField(.mouseEventNumber, value: evNum)
            if useDirect, let h = resolvedTarget {
                ev.setIntegerValueField(.eventTargetUnixProcessID, value: Int64(h.pid))
                if h.windowId != 0 {
                    ev.setIntegerValueField(.mouseEventWindowUnderMousePointer, value: Int64(h.windowId))
                    ev.setIntegerValueField(.mouseEventWindowUnderMousePointerThatCanHandleThisEvent, value: Int64(h.windowId))
                }
                ev.postToPid(h.pid)
            } else {
                ev.post(tap: .cghidEventTap)
            }
        }

        if relLeft { makeAndPostMouseRelease(.leftMouseUp, .left) }
        if relRight { makeAndPostMouseRelease(.rightMouseUp, .right) }
        if relMiddle { makeAndPostMouseRelease(.otherMouseUp, .center) }
        if relBtn3, let b3 = CGMouseButton(rawValue: 3) { makeAndPostMouseRelease(.otherMouseUp, b3) }
        if relBtn4, let b4 = CGMouseButton(rawValue: 4) { makeAndPostMouseRelease(.otherMouseUp, b4) }
        // Release every held key/modifier cleanly on disconnect (AGENTS.md §4.5 anti-stuck-key rule)
        let keyPid: pid_t
        let keyWid: CGWindowID
        if useDirect {
            if let kt = relKeyTarget, kt.pid > 0 {
                keyPid = kt.pid
                keyWid = kt.wid
            } else {
                let fp = MacLiveHost.shared.getFrontmostPid()
                keyPid = fp
                keyWid = MacInputBridge.topWindowId(forPid: fp)
            }
        } else {
            keyPid = 0
            keyWid = 0
        }
        for vk in relKeys {
            if let ev = CGEvent(keyboardEventSource: eventSource, virtualKey: vk, keyDown: false) {
                ev.timestamp = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                ev.flags = []
                if useDirect && keyPid > 0 {
                    ev.setIntegerValueField(.eventTargetUnixProcessID, value: Int64(keyPid))
                    if keyWid != 0, let wf = MacInputBridge.windowNumberEventField {
                        ev.setIntegerValueField(wf, value: Int64(keyWid))
                    }
                    ev.postToPid(keyPid)
                } else {
                    ev.post(tap: .cghidEventTap)
                }
            }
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
        case 0x3A: return 0x7A // F1
        case 0x3B: return 0x78 // F2
        case 0x3C: return 0x63 // F3
        case 0x3D: return 0x76 // F4
        case 0x3E: return 0x60 // F5
        case 0x3F: return 0x61 // F6
        case 0x40: return 0x62 // F7
        case 0x41: return 0x64 // F8
        case 0x42: return 0x65 // F9
        case 0x43: return 0x6D // F10
        case 0x44: return 0x67 // F11
        case 0x45: return 0x6F // F12
        case 0x46: return 0x69 // PrintScreen -> F13
        case 0x47: return 0x6B // ScrollLock -> F14
        case 0x48: return 0x71 // Pause -> F15
        case 0x49: return 0x72 // Insert / Help
        case 0x4A: return 0x73 // Home
        case 0x4B: return 0x74 // PageUp
        case 0x4C: return 0x75 // Forward Delete
        case 0x4D: return 0x77 // End
        case 0x4E: return 0x79 // PageDown
        case 0x4F: return 0x7C // Right Arrow
        case 0x50: return 0x7B // Left Arrow
        case 0x51: return 0x7D // Down Arrow
        case 0x52: return 0x7E // Up Arrow
        case 0x53: return 0x47 // Keypad Clear / NumLock
        case 0x54: return 0x4B // Keypad /
        case 0x55: return 0x43 // Keypad *
        case 0x56: return 0x4E // Keypad -
        case 0x57: return 0x45 // Keypad +
        case 0x58: return 0x4C // Keypad Enter
        case 0x59: return 0x53 // Keypad 1
        case 0x5A: return 0x54 // Keypad 2
        case 0x5B: return 0x55 // Keypad 3
        case 0x5C: return 0x56 // Keypad 4
        case 0x5D: return 0x57 // Keypad 5
        case 0x5E: return 0x58 // Keypad 6
        case 0x5F: return 0x59 // Keypad 7
        case 0x60: return 0x5B // Keypad 8
        case 0x61: return 0x5C // Keypad 9
        case 0x62: return 0x52 // Keypad 0
        case 0x63: return 0x41 // Keypad .
        case 0x64: return 0x0A // Non-US \ (ISO Section)
        case 0x67: return 0x51 // Keypad =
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

    // ---- Bidirectional Text & Image Clipboard Sync (0x06, <= 32 MiB, Anti-Loop) ----

    private static func clipHash(kind: UInt8, data: Data) -> UInt64 {
        var h: UInt64 = 0xcbf29ce484222325
        h ^= UInt64(kind)
        h &*= 0x00000100000001b3
        data.withUnsafeBytes { raw in
            for b in raw {
                h ^= UInt64(b)
                h &*= 0x00000100000001b3
            }
        }
        return h
    }

    private func startClipboardMonitor() {
        let initialCount: Int = Thread.isMainThread
            ? NSPasteboard.general.changeCount
            : DispatchQueue.main.sync { NSPasteboard.general.changeCount }
        clipLock.lock()
        if clipStopped || isSessionClosed() {
            clipLock.unlock()
            return
        }
        clipLastChangeCount = initialCount
        let timer = DispatchSource.makeTimerSource(queue: clipQueue)
        timer.schedule(deadline: .now() + .milliseconds(200), repeating: .milliseconds(200), leeway: .milliseconds(50))
        timer.setEventHandler { [weak self] in
            self?.pollLocalClipboard()
        }
        clipTimer = timer
        clipLock.unlock()
        timer.resume()
    }

    private func stopClipboardMonitor() {
        clipLock.lock()
        clipStopped = true
        let t = clipTimer
        clipTimer = nil
        clipLock.unlock()
        t?.cancel()
    }

    private func pollLocalClipboard() {
        if isSessionClosed() { return }
        let maxBytes = 32 * 1024 * 1024
        // Read raw pasteboard bytes on main thread ONLY; offload heavy TIFF->PNG encoding to clipQueue.
        let rawSnap: (changed: Bool, rawKind: UInt8, rawData: Data?, text: String?) = DispatchQueue.main.sync {
            if self.isSessionClosed() { return (false, 0, nil, nil) }
            let pb = NSPasteboard.general
            let cnt = pb.changeCount
            self.clipLock.lock()
            let prev = self.clipLastChangeCount
            if cnt == prev {
                self.clipLock.unlock()
                return (false, 0, nil, nil)
            }
            self.clipLastChangeCount = cnt
            self.clipLock.unlock()

            // Skip Finder file copies (Finder exposes filename as .string & file icon as .tiff).
            if let types = pb.types, types.contains(.fileURL), pb.data(forType: .png) == nil {
                return (true, 0, nil, nil)
            }
            if let png = pb.data(forType: .png), !png.isEmpty, png.count <= maxBytes {
                return (true, 2, png, nil)
            }
            if let tiff = pb.data(forType: .tiff), !tiff.isEmpty, tiff.count <= 96 * 1024 * 1024 {
                return (true, 3, tiff, nil)
            }
            if let text = pb.string(forType: .string), !text.isEmpty {
                return (true, 1, nil, text)
            }
            return (true, 0, nil, nil)
        }
        guard rawSnap.changed, rawSnap.rawKind != 0 else { return }

        var finalKind: UInt8 = 0
        var finalPayload: Data? = nil
        autoreleasepool {
            if rawSnap.rawKind == 2, let png = rawSnap.rawData, !png.isEmpty, png.count <= maxBytes {
                finalKind = 2
                finalPayload = png
            } else if rawSnap.rawKind == 3, let tiff = rawSnap.rawData,
                      let rep = NSBitmapImageRep(data: tiff),
                      let png = rep.representation(using: .png, properties: [:]),
                      !png.isEmpty, png.count <= maxBytes {
                finalKind = 2
                finalPayload = png
            } else if rawSnap.rawKind == 1, let text = rawSnap.text,
                      let utf8 = text.data(using: .utf8), !utf8.isEmpty, utf8.count <= maxBytes {
                finalKind = 1
                finalPayload = utf8
            }
        }
        guard finalKind != 0, let payload = finalPayload, !payload.isEmpty else { return }

        let h = Self.clipHash(kind: finalKind, data: payload)
        clipLock.lock()
        if h == clipLastSyncedHash {
            clipLock.unlock()
            return
        }
        clipLastSyncedHash = h
        clipOutSeq &+= 1
        let seq = clipOutSeq
        clipLock.unlock()

        var frame = Data(capacity: 5 + payload.count)
        frame.append(finalKind)
        var seqLe = seq.littleEndian
        withUnsafeBytes(of: &seqLe) { frame.append(contentsOf: $0) }
        frame.append(payload)
        enqueueControlFrame(frameType: 0x06, payload: frame)
    }

    private func handleIncomingClipboard(kind: UInt8, remoteSeq: UInt32, data: Data) {
        guard (kind == 1 || kind == 2), !data.isEmpty, data.count <= 32 * 1024 * 1024 else { return }
        let h = Self.clipHash(kind: kind, data: data)
        clipLock.lock()
        if (remoteSeq != 0 && remoteSeq == clipLastRemoteSeq) || h == clipLastSyncedHash {
            clipLock.unlock()
            return
        }
        if remoteSeq != 0 {
            clipLastRemoteSeq = remoteSeq
        }
        clipLastSyncedHash = h
        clipLock.unlock()

        // Pre-decode UTF-8 / TIFF off the AppKit main thread inside autoreleasepool so UI never stalls.
        var decodedText: String? = nil
        var decodedTiff: Data? = nil
        autoreleasepool {
            if kind == 1 {
                decodedText = String(data: data, encoding: .utf8)
            } else if kind == 2 {
                decodedTiff = NSImage(data: data)?.tiffRepresentation
            }
        }

        let newCount: Int = DispatchQueue.main.sync {
            if self.isSessionClosed() { return -1 }
            let pb = NSPasteboard.general
            pb.clearContents()
            if kind == 1, let str = decodedText {
                pb.setString(str, forType: .string)
            } else if kind == 2 {
                pb.setData(data, forType: .png)
                if let tiff = decodedTiff {
                    pb.setData(tiff, forType: .tiff)
                }
            }
            return pb.changeCount
        }
        if newCount >= 0 {
            clipLock.lock()
            clipLastChangeCount = newCount
            clipLock.unlock()
        }
    }

    private func closeSession() {
        streamLock.lock()
        if closed {
            streamLock.unlock()
            return
        }
        closed = true
        let scToStop = stream
        stream = nil
        activeDisplay = nil
        streamStarted = false
        pendingConfigUpdate = false
        streamLock.unlock()

        stopClipboardMonitor()
        privacyManager.disable(reasonCode: 6, notify: false)
        releaseHeldInputs()
        cleanupActiveFileTransfer()
        audioLock.lock()
        remoteAudioEnabled = false
        micEnabled = false
        let oldMicPlayer = micPlayer
        micPlayer = nil
        audioLock.unlock()
        oldMicPlayer?.stop()
        txQueueLock.lock()
        pendingAudioFrames.removeAll(keepingCapacity: false)
        pendingControlFrames.removeAll(keepingCapacity: false)
        pendingFrames.removeAll(keepingCapacity: false)
        txQueueLock.unlock()
        scToStop?.stopCapture { _ in }
        vtLock.lock()
        if let vt = vtSession {
            VTCompressionSessionInvalidate(vt)
            vtSession = nil
        }
        vtLock.unlock()
        inputStateLock.lock()
        let aid = hidWakeAssertion
        hidWakeAssertion = 0
        let conn = hidConnect
        hidConnect = 0
        inputStateLock.unlock()
        if aid != 0 {
            IOPMAssertionRelease(aid)
        }
        if conn != 0 {
            IOServiceClose(conn)
        }
        // Only shutdown() here to unblock any concurrent recv()/send(); defer Darwin.close(fd)
        // to deinit after inputQueue & netSendQueue have released `self` (eliminates FD reuse race!).
        Darwin.shutdown(fd, SHUT_RDWR)
        onClosed(self)
    }

    private func sendPrivacyStatusFrame(mode: UInt8, style: UInt8, restoreCode: UInt8) {
        privacyRevision &+= 1
        var payload = Data(count: 8)
        payload[0] = mode
        payload[1] = style
        payload[2] = 0x08 // PRIVACY_FLAG_HOST_STATUS_REPORT
        payload[3] = restoreCode
        payload[4] = UInt8(5000 & 0xFF)
        payload[5] = UInt8((5000 >> 8) & 0xFF)
        payload[6] = UInt8(privacyRevision & 0xFF)
        payload[7] = UInt8((privacyRevision >> 8) & 0xFF)
        enqueueControlFrame(frameType: 0x0A, payload: payload)
    }

    private func handleSetPrivacyMode(mode: UInt8, style: UInt8, blockLocalInput: Bool) {
        if mode == 0 {
            privacyManager.disable(reasonCode: 1, notify: false)
            refreshScreenCapturePrivacyExclusion()
            sendPrivacyStatusFrame(mode: 0, style: style, restoreCode: 1)
            return
        }
        privacyManager.apply(
            mode: mode,
            style: style,
            blockLocalInput: blockLocalInput,
            onAutoRestored: { [weak self] reasonCode in
                guard let self = self, !self.isSessionClosed() else { return }
                self.refreshScreenCapturePrivacyExclusion()
                self.sendPrivacyStatusFrame(mode: 0, style: style, restoreCode: reasonCode)
            }
        ) { [weak self] activeMode in
            guard let self = self, !self.isSessionClosed() else { return }
            self.refreshScreenCapturePrivacyExclusion()
            self.sendPrivacyStatusFrame(mode: activeMode, style: style, restoreCode: 0)
        }
    }

    private func handleIncomingPrivacyConfig(_ data: Data) {
        guard data.count >= 4 else { return }
        let style = data[0]
        let flags = data[1]
        let blockLocal = (flags & 0x01) != 0
        let captionLen = Int(UInt16(data[2]) | (UInt16(data[3]) << 8))
        guard captionLen <= 128, 4 + captionLen <= data.count else { return }
        let captionData = data.subdata(in: 4..<(4 + captionLen))
        let caption = String(data: captionData, encoding: .utf8) ?? ""
        let imgStart = 4 + captionLen
        var stagedPath: String? = nil
        if imgStart < data.count {
            let imgData = data.subdata(in: imgStart..<data.count)
            if let ext = Self.detectSafeImageExtension(imgData) {
                let dstUrl = URL(fileURLWithPath: NSTemporaryDirectory())
                    .appendingPathComponent("zb_privacy_screensaver.\(ext)")
                let tmpUrl = URL(fileURLWithPath: NSTemporaryDirectory())
                    .appendingPathComponent("zb_privacy_screensaver.\(ext).tmp")
                do {
                    try imgData.write(to: tmpUrl, options: .atomic)
                    if FileManager.default.fileExists(atPath: dstUrl.path) {
                        try? FileManager.default.removeItem(at: dstUrl)
                    }
                    try FileManager.default.moveItem(at: tmpUrl, to: dstUrl)
                    stagedPath = dstUrl.path
                } catch {
                    try? FileManager.default.removeItem(at: tmpUrl)
                }
            }
        }
        privacyManager.updateVisualConfig(
            style: style,
            blockLocalInput: blockLocal,
            caption: caption,
            imagePath: stagedPath
        ) { [weak self] in
            self?.refreshScreenCapturePrivacyExclusion()
        }
    }

    private static func detectSafeImageExtension(_ data: Data) -> String? {
        guard data.count >= 12, data.count <= 2 * 1024 * 1024 else { return nil }
        let b = [UInt8](data.prefix(12))
        if b[0] == 0x89 && b[1] == 0x50 && b[2] == 0x4E && b[3] == 0x47 {
            return "png"
        }
        if b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
            return "jpg"
        }
        if b[0] == 0x42 && b[1] == 0x4D {
            return "bmp"
        }
        if b[0] == 0x52 && b[1] == 0x49 && b[2] == 0x46 && b[3] == 0x46 &&
           b[8] == 0x57 && b[9] == 0x45 && b[10] == 0x42 && b[11] == 0x50 {
            return "webp"
        }
        return nil
    }

    /// Dynamically updates `SCStream` content filter so every ZeroBound privacy curtain NSWindow
    /// is explicitly excluded from ScreenCaptureKit capture (preventing macOS 13-15 black overlays).
    private func refreshScreenCapturePrivacyExclusion() {
        streamLock.lock()
        guard !closed, let sc = stream, let display = activeDisplay else {
            streamLock.unlock()
            return
        }
        streamLock.unlock()

        let excludedIds = privacyManager.currentWindowNumbers()
        if excludedIds.isEmpty {
            let filter = SCContentFilter(display: display, excludingWindows: [])
            sc.updateContentFilter(filter) { _ in }
            return
        }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: false) { [weak self] content, _ in
            guard let self = self, !self.isSessionClosed(), let content = content else { return }
            let excludedWindows = content.windows.filter { excludedIds.contains($0.windowID) }
            let filter = SCContentFilter(display: display, excludingWindows: excludedWindows)
            sc.updateContentFilter(filter) { _ in }
        }
    }

    deinit {
        privacyManager.disable(reasonCode: 6, notify: false)
        if hidConnect != 0 {
            IOServiceClose(hidConnect)
        }
        if fd >= 0 {
            Darwin.close(fd)
        }
    }
}

/// Self-contained macOS Host Privacy Mode & 5000ms Hard Watchdog manager for `MacLiveSession`.
/// - Mode 1 (`DisplayOff`): dims physical brightness via DisplayServices + black curtain NSWindow.
/// - Mode 2 (`Screensaver`): preserves brightness + renders preset theme or custom NSImage curtain.
/// - Guarantees `<= 500ms` physical restoration on 5s heartbeat timeout, screen lock, `Ctrl+Opt+P`,
///   `Cmd+Opt+Ctrl+Esc`, or session disconnect.
private final class ZBPrivacyTapCallbackBox {
    weak var manager: MacLivePrivacyManager?
    init(_ manager: MacLivePrivacyManager) {
        self.manager = manager
    }
}

private func zbPrivacyTapCallback(
    _ proxy: CGEventTapProxy,
    _ type: CGEventType,
    _ event: CGEvent,
    _ userInfo: UnsafeMutableRawPointer?
) -> Unmanaged<CGEvent>? {
    guard let userInfo = userInfo else { return Unmanaged.passUnretained(event) }
    let cbBox = Unmanaged<ZBPrivacyTapCallbackBox>.fromOpaque(userInfo).takeUnretainedValue()
    guard let mgr = cbBox.manager else { return Unmanaged.passUnretained(event) }
    return mgr.handleTapEvent(type: type, event: event)
}

private final class MacLivePrivacyManager {
    private typealias GetBrightnessFn = @convention(c) (CGDirectDisplayID, UnsafeMutablePointer<Float>) -> Int32
    private typealias SetBrightnessFn = @convention(c) (CGDirectDisplayID, Float) -> Int32

    private let stateLock = NSLock()
    private let watchdogQueue = DispatchQueue(label: "com.zerobound.mac.privacy.watchdog", qos: .userInteractive)
    private var watchdogTimer: DispatchSourceTimer?
    private var sessionGen: UInt64 = 0
    private var activeMode: UInt8 = 0
    private var activeStyle: UInt8 = 0
    private var blockLocalInput: Bool = true
    private var customCaption: String = ""
    private var customImagePath: String? = nil
    private var lastHeartbeatNs: UInt64 = 0
    private var curtainWindows: [NSWindow] = []
    private var windowIds: Set<CGWindowID> = []
    private var savedBrightness: [(CGDirectDisplayID, Float)] = []
    private var displayServicesHandle: UnsafeMutableRawPointer? = nil
    private var lockObserver: NSObjectProtocol? = nil
    private var resignObserver: NSObjectProtocol? = nil
    private var eventTap: CFMachPort? = nil
    private var tapSource: CFRunLoopSource? = nil
    private var tapRunLoop: CFRunLoop? = nil
    private var tapThread: Thread? = nil
    private var tapExitSem: DispatchSemaphore? = nil
    private var onAutoRestoredCallback: ((UInt8) -> Void)? = nil
    private let selfPid: Int64 = Int64(getpid())

    func heartbeat() {
        stateLock.lock()
        lastHeartbeatNs = DispatchTime.now().uptimeNanoseconds
        stateLock.unlock()
    }

    func currentWindowNumbers() -> Set<CGWindowID> {
        stateLock.lock()
        let ids = windowIds
        stateLock.unlock()
        return ids
    }

    func updateVisualConfig(
        style: UInt8,
        blockLocalInput: Bool,
        caption: String,
        imagePath: String?,
        onUpdated: @escaping () -> Void
    ) {
        stateLock.lock()
        self.activeStyle = style
        self.blockLocalInput = blockLocalInput
        self.customCaption = caption
        if let p = imagePath {
            self.customImagePath = p
        }
        let mode = self.activeMode
        if mode == 2 {
            self.sessionGen &+= 1
        }
        let gen = self.sessionGen
        stateLock.unlock()

        if mode == 2 {
            rebuildCurtainWindows(mode: 2, expectedGen: gen) {
                onUpdated()
            }
        }
    }

    func apply(
        mode: UInt8,
        style: UInt8,
        blockLocalInput: Bool,
        onAutoRestored: @escaping (UInt8) -> Void,
        completion: @escaping (UInt8) -> Void
    ) {
        guard mode == 1 || mode == 2 else {
            disable(reasonCode: 1, notify: false)
            completion(0)
            return
        }
        stateLock.lock()
        let prevMode = activeMode
        sessionGen &+= 1
        let gen = sessionGen
        activeMode = mode
        activeStyle = style
        self.blockLocalInput = blockLocalInput
        lastHeartbeatNs = DispatchTime.now().uptimeNanoseconds
        onAutoRestoredCallback = onAutoRestored
        stateLock.unlock()

        if prevMode == 1 && mode == 2 {
            restorePhysicalBrightness()
        } else if mode == 1 && prevMode != 1 {
            dimPhysicalBrightness()
        }
        installSystemObservers()
        startEventTapIfNeeded()
        armWatchdog()
        rebuildCurtainWindows(mode: mode, expectedGen: gen) {
            completion(mode)
        }
    }

    func disable(reasonCode: UInt8, notify: Bool) {
        stateLock.lock()
        let wasActive = activeMode != 0
        sessionGen &+= 1
        activeMode = 0
        let cb = notify ? onAutoRestoredCallback : nil
        onAutoRestoredCallback = nil
        let timer = watchdogTimer
        watchdogTimer = nil
        stateLock.unlock()

        timer?.cancel()
        stopEventTap()
        removeSystemObservers()
        restorePhysicalBrightness()
        destroyCurtainWindows()

        if wasActive, let cb = cb {
            cb(reasonCode)
        }
    }

    private func armWatchdog() {
        stateLock.lock()
        watchdogTimer?.cancel()
        let timer = DispatchSource.makeTimerSource(queue: watchdogQueue)
        timer.schedule(deadline: .now() + .milliseconds(100), repeating: .milliseconds(100))
        timer.setEventHandler { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            let active = self.activeMode != 0
            let lastNs = self.lastHeartbeatNs
            self.stateLock.unlock()
            guard active else { return }
            let nowNs = DispatchTime.now().uptimeNanoseconds
            if nowNs >= lastNs && (nowNs - lastNs) >= 5_000_000_000 {
                self.disable(reasonCode: 2, notify: true)
            }
        }
        watchdogTimer = timer
        stateLock.unlock()
        timer.resume()
    }

    private func rebuildCurtainWindows(mode: UInt8, expectedGen: UInt64, completion: @escaping () -> Void) {
        stateLock.lock()
        let style = activeStyle
        let caption = customCaption
        let imgPath = customImagePath
        stateLock.unlock()

        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            let stillValidBefore = (self.sessionGen == expectedGen && self.activeMode == mode && mode != 0)
            self.stateLock.unlock()
            guard stillValidBefore else { return }

            self.destroyCurtainWindowsOnMain()

            var customImg: NSImage? = nil
            if mode == 2 && style == 3, let path = imgPath, !path.contains("..") {
                customImg = NSImage(contentsOfFile: path)
            }

            var created: [NSWindow] = []
            var ids: Set<CGWindowID> = []
            for screen in NSScreen.screens {
                let win = NSWindow(
                    contentRect: screen.frame,
                    styleMask: [.borderless],
                    backing: .buffered,
                    defer: false
                )
                win.isOpaque = true
                win.hasShadow = false
                win.isReleasedWhenClosed = false
                win.level = NSWindow.Level(rawValue: Int(CGShieldingWindowLevel()))
                win.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
                win.sharingType = .none
                win.ignoresMouseEvents = true

                if mode == 2 {
                    let bg: NSColor
                    let defaultTitle: String
                    if style == 1 {
                        bg = NSColor(srgbRed: 0.059, green: 0.09, blue: 0.165, alpha: 1.0)
                        defaultTitle = "系统正在执行远程维护，请勿关闭电源"
                    } else if style == 2 {
                        bg = NSColor(srgbRed: 0.047, green: 0.075, blue: 0.125, alpha: 1.0)
                        defaultTitle = "专注隐私屏保已开启"
                    } else {
                        bg = NSColor(srgbRed: 0.04, green: 0.055, blue: 0.095, alpha: 1.0)
                        defaultTitle = "ZeroBound 隐私防窥保护中"
                    }
                    win.backgroundColor = bg
                    let bounds = NSRect(origin: .zero, size: screen.frame.size)
                    let root = NSView(frame: bounds)
                    root.wantsLayer = true
                    root.layer?.backgroundColor = bg.cgColor

                    if let img = customImg {
                        let iv = NSImageView(frame: bounds)
                        iv.image = img
                        iv.imageScaling = .scaleProportionallyUpOrDown
                        iv.autoresizingMask = [.width, .height]
                        root.addSubview(iv)
                    } else {
                        let titleText = caption.isEmpty ? defaultTitle : caption
                        let lbl = NSTextField(labelWithString: titleText)
                        lbl.alignment = .center
                        lbl.textColor = NSColor(srgbRed: 0.945, green: 0.961, blue: 0.976, alpha: 1.0)
                        lbl.font = NSFont.systemFont(ofSize: 32, weight: .semibold)
                        lbl.frame = NSRect(x: bounds.width * 0.1, y: bounds.height * 0.5 - 24, width: bounds.width * 0.8, height: 48)
                        root.addSubview(lbl)
                    }

                    let hint = NSTextField(labelWithString: "按 Ctrl+Option+P 或 Cmd+Option+Ctrl+Esc 可立即退出防窥模式")
                    hint.alignment = .center
                    hint.textColor = NSColor(srgbRed: 0.58, green: 0.64, blue: 0.72, alpha: 0.9)
                    hint.font = NSFont.systemFont(ofSize: 14, weight: .regular)
                    hint.frame = NSRect(x: 0, y: 24, width: bounds.width, height: 24)
                    root.addSubview(hint)
                    win.contentView = root
                } else {
                    win.backgroundColor = .black
                }

                win.orderFrontRegardless()
                created.append(win)
                if win.windowNumber > 0 {
                    ids.insert(CGWindowID(win.windowNumber))
                }
            }

            self.stateLock.lock()
            let stillValidAfter = (self.sessionGen == expectedGen && self.activeMode == mode && mode != 0)
            if stillValidAfter {
                self.curtainWindows = created
                self.windowIds = ids
            }
            self.stateLock.unlock()

            if !stillValidAfter {
                for w in created {
                    w.orderOut(nil)
                    w.close()
                }
                return
            }
            completion()
        }
    }

    private func destroyCurtainWindowsOnMain() {
        stateLock.lock()
        let old = curtainWindows
        curtainWindows = []
        windowIds = []
        stateLock.unlock()
        for w in old {
            w.orderOut(nil)
            w.close()
        }
    }

    private func destroyCurtainWindows() {
        if Thread.isMainThread {
            destroyCurtainWindowsOnMain()
            return
        }
        let sem = DispatchSemaphore(value: 0)
        DispatchQueue.main.async { [weak self] in
            self?.destroyCurtainWindowsOnMain()
            sem.signal()
        }
        _ = sem.wait(timeout: .now() + .milliseconds(180))
    }

    private func dimPhysicalBrightness() {
        stateLock.lock()
        if displayServicesHandle == nil {
            displayServicesHandle = dlopen("/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices", RTLD_LAZY | RTLD_LOCAL)
        }
        guard let h = displayServicesHandle,
              let gPtr = dlsym(h, "DisplayServicesGetBrightness"),
              let sPtr = dlsym(h, "DisplayServicesSetBrightness") else {
            stateLock.unlock()
            return
        }
        let getFn = unsafeBitCast(gPtr, to: GetBrightnessFn.self)
        let setFn = unsafeBitCast(sPtr, to: SetBrightnessFn.self)
        savedBrightness.removeAll()
        var count: UInt32 = 0
        if CGGetOnlineDisplayList(0, nil, &count) == .success && count > 0 {
            var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
            if CGGetOnlineDisplayList(count, &ids, &count) == .success {
                for did in ids.prefix(Int(count)) {
                    var orig: Float = 0
                    if getFn(did, &orig) == 0 && setFn(did, 0.0) == 0 {
                        savedBrightness.append((did, orig))
                    }
                }
            }
        }
        stateLock.unlock()
    }

    private func restorePhysicalBrightness() {
        stateLock.lock()
        let saved = savedBrightness
        savedBrightness.removeAll()
        let h = displayServicesHandle
        stateLock.unlock()
        guard let handle = h, let sPtr = dlsym(handle, "DisplayServicesSetBrightness") else { return }
        let setFn = unsafeBitCast(sPtr, to: SetBrightnessFn.self)
        for (did, orig) in saved {
            _ = setFn(did, orig)
        }
    }

    private func installSystemObservers() {
        stateLock.lock()
        if lockObserver == nil {
            lockObserver = DistributedNotificationCenter.default().addObserver(
                forName: NSNotification.Name("com.apple.screenIsLocked"),
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.disable(reasonCode: 5, notify: true)
            }
        }
        if resignObserver == nil {
            resignObserver = NSWorkspace.shared.notificationCenter.addObserver(
                forName: NSWorkspace.sessionDidResignActiveNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.disable(reasonCode: 5, notify: true)
            }
        }
        stateLock.unlock()
    }

    private func removeSystemObservers() {
        stateLock.lock()
        let l = lockObserver
        let r = resignObserver
        lockObserver = nil
        resignObserver = nil
        stateLock.unlock()
        if let l = l {
            DistributedNotificationCenter.default().removeObserver(l)
        }
        if let r = r {
            NSWorkspace.shared.notificationCenter.removeObserver(r)
        }
    }

    private func startEventTapIfNeeded() {
        stateLock.lock()
        if tapThread != nil {
            stateLock.unlock()
            return
        }
        let sem = DispatchSemaphore(value: 0)
        tapExitSem = sem
        let thread = Thread { [weak self] in
            guard let self = self else {
                sem.signal()
                return
            }
            self.runEventTapLoop(exitSem: sem)
        }
        thread.name = "zb-mac-privacy-tap"
        tapThread = thread
        stateLock.unlock()
        thread.start()
    }

    private func runEventTapLoop(exitSem: DispatchSemaphore) {
        let box = ZBPrivacyTapCallbackBox(self)
        let retainedBox = Unmanaged.passRetained(box)
        var createdTap: CFMachPort? = nil
        var createdSource: CFRunLoopSource? = nil
        var currentRl: CFRunLoop? = nil

        defer {
            if let tap = createdTap {
                CGEvent.tapEnable(tap: tap, enable: false)
                CFMachPortInvalidate(tap)
            }
            if let rl = currentRl, let src = createdSource {
                CFRunLoopRemoveSource(rl, src, .commonModes)
            }
            stateLock.lock()
            eventTap = nil
            tapSource = nil
            tapRunLoop = nil
            tapThread = nil
            if tapExitSem === exitSem {
                tapExitSem = nil
            }
            stateLock.unlock()
            retainedBox.release()
            exitSem.signal()
        }

        let mask: CGEventMask =
            (1 << CGEventType.keyDown.rawValue) |
            (1 << CGEventType.keyUp.rawValue) |
            (1 << CGEventType.flagsChanged.rawValue) |
            (1 << CGEventType.leftMouseDown.rawValue) |
            (1 << CGEventType.leftMouseUp.rawValue) |
            (1 << CGEventType.rightMouseDown.rawValue) |
            (1 << CGEventType.rightMouseUp.rawValue) |
            (1 << CGEventType.mouseMoved.rawValue) |
            (1 << CGEventType.scrollWheel.rawValue)
        let refcon = retainedBox.toOpaque()
        guard let tap = CGEvent.tapCreate(
            tap: .cghidEventTap,
            place: .headInsertEventTap,
            options: .defaultTap,
            eventsOfInterest: mask,
            callback: zbPrivacyTapCallback,
            userInfo: refcon
        ) else {
            return
        }
        createdTap = tap
        guard let src = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0) else {
            return
        }
        createdSource = src
        let rl = CFRunLoopGetCurrent()
        currentRl = rl
        stateLock.lock()
        eventTap = tap
        tapSource = src
        tapRunLoop = rl
        stateLock.unlock()

        CFRunLoopAddSource(rl, src, .commonModes)
        CGEvent.tapEnable(tap: tap, enable: true)
        while true {
            stateLock.lock()
            let stillActive = activeMode != 0
            stateLock.unlock()
            if !stillActive { break }
            CFRunLoopRunInMode(.defaultMode, 0.05, false)
        }
    }

    fileprivate func handleTapEvent(type: CGEventType, event: CGEvent) -> Unmanaged<CGEvent>? {
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            stateLock.lock()
            let tap = eventTap
            let active = activeMode != 0
            stateLock.unlock()
            if active, let tap = tap {
                CGEvent.tapEnable(tap: tap, enable: true)
            }
            return Unmanaged.passUnretained(event)
        }
        let srcPid = event.getIntegerValueField(.eventSourceUnixProcessID)
        if srcPid == selfPid {
            return Unmanaged.passUnretained(event)
        }
        if type == .keyDown {
            let keycode = event.getIntegerValueField(.keyboardEventKeycode)
            let flags = event.flags
            let isCmdOptCtrlEsc = (keycode == 0x35) && flags.contains([.maskCommand, .maskAlternate, .maskControl])
            let isCtrlOptP = (keycode == 0x23) && flags.contains([.maskControl, .maskAlternate])
            if isCmdOptCtrlEsc || isCtrlOptP {
                watchdogQueue.async { [weak self] in
                    self?.disable(reasonCode: 4, notify: true)
                }
                return Unmanaged.passUnretained(event)
            }
        }
        stateLock.lock()
        let shouldBlock = (activeMode != 0) && blockLocalInput
        stateLock.unlock()
        return shouldBlock ? nil : Unmanaged.passUnretained(event)
    }

    private func stopEventTap() {
        stateLock.lock()
        let tap = eventTap
        let rl = tapRunLoop
        let thread = tapThread
        let sem = tapExitSem
        stateLock.unlock()
        if let tap = tap {
            CGEvent.tapEnable(tap: tap, enable: false)
        }
        if let rl = rl {
            CFRunLoopStop(rl)
        }
        if let thread = thread, thread != Thread.current, let sem = sem {
            _ = sem.wait(timeout: .now() + .milliseconds(150))
        }
    }

    deinit {
        disable(reasonCode: 6, notify: false)
        if let h = displayServicesHandle {
            dlclose(h)
        }
    }
}

@main
class AppDelegate: FlutterAppDelegate {
  static var closeToTrayEnabled: Bool = true
  static var allowQuit: Bool = false
  static weak var primaryMainWindow: NSWindow?
  private static var statusItem: NSStatusItem?
  private static var sleepAssertionId: IOPMAssertionID = 0
  private static weak var sharedDelegate: AppDelegate?

  override init() {
    super.init()
    AppDelegate.sharedDelegate = self
    DispatchQueue.main.async {
      if #available(macOS 12.3, *) {
        MacLiveHost.shared.startIfMainApp(port: 47990)
      }
    }
  }

  static func setPreventSleep(_ enabled: Bool) {
    if enabled {
      if sleepAssertionId == 0 {
        var aid: IOPMAssertionID = 0
        let kr = IOPMAssertionCreateWithName(
          kIOPMAssertionTypePreventUserIdleSystemSleep as CFString,
          IOPMAssertionLevel(kIOPMAssertionLevelOn),
          "ZeroBound remote desktop prevent idle sleep" as CFString,
          &aid
        )
        if kr == kIOReturnSuccess {
          sleepAssertionId = aid
        }
      }
    } else if sleepAssertionId != 0 {
      IOPMAssertionRelease(sleepAssertionId)
      sleepAssertionId = 0
    }
  }

  static func setAutoStart(_ enabled: Bool) -> Bool {
    let fm = FileManager.default
    let agentsDir = fm.homeDirectoryForCurrentUser
      .appendingPathComponent("Library", isDirectory: true)
      .appendingPathComponent("LaunchAgents", isDirectory: true)
    let plistUrl = agentsDir.appendingPathComponent("com.zerobound.ui.plist")
    if !enabled {
      if fm.fileExists(atPath: plistUrl.path) {
        try? fm.removeItem(at: plistUrl)
      }
      return true
    }
    guard let exePath = Bundle.main.executablePath, !exePath.isEmpty else {
      return false
    }
    do {
      try fm.createDirectory(at: agentsDir, withIntermediateDirectories: true)
      let dict: [String: Any] = [
        "Label": "com.zerobound.ui",
        "ProgramArguments": [exePath, "--autostart"],
        "RunAtLoad": true,
        "ProcessType": "Interactive",
      ]
      let data = try PropertyListSerialization.data(
        fromPropertyList: dict,
        format: .xml,
        options: 0
      )
      try data.write(to: plistUrl, options: .atomic)
      return true
    } catch {
      return false
    }
  }

  static func configureCloseBehavior(closeToTray: Bool, startHidden: Bool, window: NSWindow?) {
    if let w = window {
      primaryMainWindow = w
    }
    closeToTrayEnabled = closeToTray
    if closeToTray {
      ensureStatusItem()
      if startHidden, let w = primaryMainWindow {
        w.orderOut(nil)
      }
    } else {
      removeStatusItem()
      if let w = primaryMainWindow, !w.isVisible {
        w.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
      }
    }
  }

  static func hideToTray(window: NSWindow?) {
    if let w = window {
      primaryMainWindow = w
    }
    ensureStatusItem()
    primaryMainWindow?.orderOut(nil)
  }

  private static func ensureStatusItem() {
    if statusItem != nil { return }
    let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    if let btn = item.button {
      if let appIcon = NSApp.applicationIconImage?.copy() as? NSImage {
        appIcon.size = NSSize(width: 18, height: 18)
        btn.image = appIcon
      } else if #available(macOS 11.0, *),
                let sym = NSImage(systemSymbolName: "display", accessibilityDescription: "ZeroBound") {
        sym.isTemplate = true
        btn.image = sym
      } else {
        btn.title = "ZB"
      }
      btn.toolTip = "ZeroBound（零界远程）"
    }
    let menu = NSMenu()
    let openItem = NSMenuItem(
      title: "打开 ZeroBound",
      action: #selector(AppDelegate.handleTrayOpen(_:)),
      keyEquivalent: ""
    )
    openItem.target = sharedDelegate
    menu.addItem(openItem)
    menu.addItem(NSMenuItem.separator())
    let quitItem = NSMenuItem(
      title: "退出 ZeroBound",
      action: #selector(AppDelegate.handleTrayQuit(_:)),
      keyEquivalent: "q"
    )
    quitItem.target = sharedDelegate
    menu.addItem(quitItem)
    item.menu = menu
    statusItem = item
  }

  private static func removeStatusItem() {
    if let item = statusItem {
      NSStatusBar.system.removeStatusItem(item)
      statusItem = nil
    }
  }

  @objc func handleTrayOpen(_ sender: Any?) {
    if let w = AppDelegate.primaryMainWindow {
      w.makeKeyAndOrderFront(nil)
    }
    NSApp.activate(ignoringOtherApps: true)
  }

  @objc func handleTrayQuit(_ sender: Any?) {
    AppDelegate.allowQuit = true
    AppDelegate.setPreventSleep(false)
    AppDelegate.removeStatusItem()
    NSApp.terminate(nil)
  }

  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    if ProcessInfo.processInfo.environment["ZB_VIEWER_MODE"] == "1" {
      return true
    }
    return !AppDelegate.closeToTrayEnabled || AppDelegate.allowQuit
  }

  override func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
    if !flag, let w = AppDelegate.primaryMainWindow {
      w.makeKeyAndOrderFront(nil)
      sender.activate(ignoringOtherApps: true)
    }
    return true
  }

  override func applicationWillTerminate(_ notification: Notification) {
    AppDelegate.setPreventSleep(false)
    AppDelegate.removeStatusItem()
  }

  override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
    // Window bounds & fullscreen state are persisted independently per window role
    // (window_state_main.json vs window_state_viewer.json) so main app & viewer never cross-restore.
    return false
  }
}
