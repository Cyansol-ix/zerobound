import ApplicationServices
import AVFoundation
import Cocoa
import CoreGraphics
import CoreMedia
import FlutterMacOS
import Foundation
import ImageIO
import IOKit.pwr_mgt

/// Root container view that accepts macOS Finder drag-and-drop file URLs transparently
/// over both the native video layer and Flutter HUD without breaking pointer events.
private final class ZBRootDragView: NSView {
    var canAcceptFileDrop: (() -> Bool)?
    var onFileDropHover: ((Bool) -> Void)?
    var onFilesDropped: (([URL]) -> Void)?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        registerForDraggedTypes([.fileURL])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    private func extractFileURLs(_ sender: NSDraggingInfo) -> [URL] {
        let opts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        guard let objs = sender.draggingPasteboard.readObjects(forClasses: [NSURL.self], options: opts) as? [URL] else {
            return []
        }
        return objs.filter { $0.isFileURL }
    }

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        guard canAcceptFileDrop?() == true, !extractFileURLs(sender).isEmpty else {
            return []
        }
        onFileDropHover?(true)
        return .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        guard canAcceptFileDrop?() == true else { return [] }
        return .copy
    }

    override func draggingExited(_ sender: NSDraggingInfo?) {
        onFileDropHover?(false)
    }

    override func draggingEnded(_ sender: NSDraggingInfo) {
        onFileDropHover?(false)
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        onFileDropHover?(false)
        guard canAcceptFileDrop?() == true else { return false }
        let urls = extractFileURLs(sender)
        guard !urls.isEmpty else { return false }
        onFilesDropped?(urls)
        return true
    }
}

/// Container `NSViewController` that owns both the zero-copy `ZBVideoHostView` (bottom)
/// and the transparent `FlutterViewController` (top) without ever detaching
/// `window.contentViewController` or breaking AppKit's responder/mouse tracking chain.
private final class ZBRootViewController: NSViewController {
    let videoHostView: ZBVideoHostView
    let flutterVC: FlutterViewController
    let rootDragView = ZBRootDragView(frame: NSRect(x: 0, y: 0, width: 1280, height: 800))
    private let baseBgColor: CGColor

    init(videoHostView: ZBVideoHostView, flutterVC: FlutterViewController, isViewerWindow: Bool) {
        self.videoHostView = videoHostView
        self.flutterVC = flutterVC
        self.baseBgColor = isViewerWindow ? NSColor.black.cgColor : NSColor.white.cgColor
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func loadView() {
        let root = rootDragView
        root.autoresizingMask = [.width, .height]
        root.wantsLayer = true
        root.layer?.backgroundColor = baseBgColor

        videoHostView.frame = root.bounds
        videoHostView.autoresizingMask = [.width, .height]

        let flutterView = flutterVC.view
        flutterView.frame = root.bounds
        flutterView.autoresizingMask = [.width, .height]
        flutterView.wantsLayer = true
        flutterView.layer?.isOpaque = false
        flutterView.layer?.backgroundColor = NSColor.clear.cgColor

        addChild(flutterVC)
        root.addSubview(videoHostView)
        root.addSubview(flutterView, positioned: .above, relativeTo: videoHostView)
        self.view = root
    }

    override func viewDidLayout() {
        super.viewDidLayout()
        videoHostView.frame = view.bounds
        flutterVC.view.frame = view.bounds
    }
}

/// Persisted window geometry & mode saved independently per window role
/// (`window_state_main.json` for main app vs `window_state_viewer.json` for remote viewer).
private struct ZBWindowBoundsState: Codable {
    var x: Double
    var y: Double
    var width: Double
    var height: Double
    var zoomed: Bool
    var fullScreen: Bool
}

/// macOS `MainFlutterWindow` hosting a native zero-copy `AVSampleBufferDisplayLayer`
/// directly underneath the transparent `FlutterViewController` for true 60/90/120 FPS
/// hardware H.264 decoding (`VideoToolbox` -> `IOSurface` -> WindowServer, zero `FlutterTexture`).
class MainFlutterWindow: NSWindow, NSWindowDelegate {
    private var flutterVC: FlutterViewController?
    private var rootVC: ZBRootViewController?
    private let videoHostView = ZBVideoHostView(frame: .zero)
    private var liveClient: ZBMacLiveClient?
    private var videoChannel: FlutterMethodChannel?
    private var permChannel: FlutterMethodChannel?
    private var systemChannel: FlutterMethodChannel?
    private var viewOnlyMode: Bool = false
    private var remoteAudioEnabled: Bool = true
    private var micEnabled: Bool = false
    private var lastLeftMouseDownEvent: NSEvent?
    private var nativePressedKeyHids = Set<UInt16>()
    private var lastCapsLockFlag: Bool = false

    // Independent per-role window geometry persistence
    private var isViewerWindow: Bool = false
    private var windowStateReady: Bool = false
    private var isTransitioningFullScreen: Bool = false
    private var lastNormalFrame: NSRect = .zero
    private var pendingSaveWork: DispatchWorkItem?

    // Exact macOS CGKeyCode -> USB HID Usage Page 0x07 table so ALL physical keys (A-Z, 0-9,
    // modifiers, Ctrl/Alt/Cmd combos, F1-F15, arrows, navigation, Numpad, punctuation) reach
    // the remote host with ZERO local macOS Chinese IME interception or Flutter Focus loss!
    private static func macKeyCodeToHid(_ keyCode: UInt16) -> UInt16 {
        switch keyCode {
        case 0x00: return 0x04 // A
        case 0x0B: return 0x05 // B
        case 0x08: return 0x06 // C
        case 0x02: return 0x07 // D
        case 0x0E: return 0x08 // E
        case 0x03: return 0x09 // F
        case 0x05: return 0x0A // G
        case 0x04: return 0x0B // H
        case 0x22: return 0x0C // I
        case 0x26: return 0x0D // J
        case 0x28: return 0x0E // K
        case 0x25: return 0x0F // L
        case 0x2E: return 0x10 // M
        case 0x2D: return 0x11 // N
        case 0x1F: return 0x12 // O
        case 0x23: return 0x13 // P
        case 0x0C: return 0x14 // Q
        case 0x0F: return 0x15 // R
        case 0x01: return 0x16 // S
        case 0x11: return 0x17 // T
        case 0x20: return 0x18 // U
        case 0x09: return 0x19 // V
        case 0x0D: return 0x1A // W
        case 0x07: return 0x1B // X
        case 0x10: return 0x1C // Y
        case 0x06: return 0x1D // Z
        case 0x12: return 0x1E // 1
        case 0x13: return 0x1F // 2
        case 0x14: return 0x20 // 3
        case 0x15: return 0x21 // 4
        case 0x17: return 0x22 // 5
        case 0x16: return 0x23 // 6
        case 0x1A: return 0x24 // 7
        case 0x1C: return 0x25 // 8
        case 0x19: return 0x26 // 9
        case 0x1D: return 0x27 // 0
        case 0x24: return 0x28 // Return
        case 0x35: return 0x29 // Escape
        case 0x33: return 0x2A // Backspace
        case 0x30: return 0x2B // Tab
        case 0x31: return 0x2C // Space
        case 0x1B: return 0x2D // -
        case 0x18: return 0x2E // =
        case 0x21: return 0x2F // [
        case 0x1E: return 0x30 // ]
        case 0x2A: return 0x31 // \
        case 0x29: return 0x33 // ;
        case 0x27: return 0x34 // '
        case 0x32: return 0x35 // `
        case 0x2B: return 0x36 // ,
        case 0x2F: return 0x37 // .
        case 0x2C: return 0x38 // /
        case 0x39: return 0x39 // CapsLock
        case 0x7A: return 0x3A // F1
        case 0x78: return 0x3B // F2
        case 0x63: return 0x3C // F3
        case 0x76: return 0x3D // F4
        case 0x60: return 0x3E // F5
        case 0x61: return 0x3F // F6
        case 0x62: return 0x40 // F7
        case 0x64: return 0x41 // F8
        case 0x65: return 0x42 // F9
        case 0x6D: return 0x43 // F10
        case 0x67: return 0x44 // F11
        case 0x6F: return 0x45 // F12
        case 0x69: return 0x46 // F13 / PrintScreen
        case 0x6B: return 0x47 // F14 / ScrollLock
        case 0x71: return 0x48 // F15 / Pause
        case 0x72: return 0x49 // Help / Insert
        case 0x73: return 0x4A // Home
        case 0x74: return 0x4B // PageUp
        case 0x75: return 0x4C // Forward Delete
        case 0x77: return 0x4D // End
        case 0x79: return 0x4E // PageDown
        case 0x7C: return 0x4F // Right Arrow
        case 0x7B: return 0x50 // Left Arrow
        case 0x7D: return 0x51 // Down Arrow
        case 0x7E: return 0x52 // Up Arrow
        case 0x47: return 0x53 // Keypad Clear / NumLock
        case 0x4B: return 0x54 // Keypad /
        case 0x43: return 0x55 // Keypad *
        case 0x4E: return 0x56 // Keypad -
        case 0x45: return 0x57 // Keypad +
        case 0x4C: return 0x58 // Keypad Enter
        case 0x53: return 0x59 // Keypad 1
        case 0x54: return 0x5A // Keypad 2
        case 0x55: return 0x5B // Keypad 3
        case 0x56: return 0x5C // Keypad 4
        case 0x57: return 0x5D // Keypad 5
        case 0x58: return 0x5E // Keypad 6
        case 0x59: return 0x5F // Keypad 7
        case 0x5B: return 0x60 // Keypad 8
        case 0x5C: return 0x61 // Keypad 9
        case 0x52: return 0x62 // Keypad 0
        case 0x41: return 0x63 // Keypad .
        case 0x0A: return 0x64 // ISO Section
        case 0x51: return 0x67 // Keypad =
        case 0x3B: return 0xE0 // LCtrl
        case 0x38: return 0xE1 // LShift
        case 0x3A: return 0xE2 // LOption / LAlt
        case 0x37: return 0xE3 // LCommand / LWin
        case 0x3E: return 0xE4 // RCtrl
        case 0x3C: return 0xE5 // RShift
        case 0x3D: return 0xE6 // ROption / RAlt
        case 0x36: return 0xE7 // RCommand / RWin
        default: return 0
        }
    }

    private func releaseNativePressedKeys() {
        guard !nativePressedKeyHids.isEmpty else { return }
        let held = nativePressedKeyHids
        nativePressedKeyHids.removeAll()
        for hid in held {
            liveClient?.sendInput(kind: 4, a: Int32(hid), b: 0)
        }
    }

    override func sendEvent(_ event: NSEvent) {
        if event.type == .leftMouseDown {
            lastLeftMouseDownEvent = event
        } else if event.type == .leftMouseUp {
            lastLeftMouseDownEvent = nil
        }

        // Capture ALL physical keyboard states natively in Viewer window so local macOS Chinese
        // IME, AppKit menu shortcuts, and Flutter Focus traversal NEVER eat remote keystrokes!
        if isViewerWindow, !viewOnlyMode, let client = liveClient {
            switch event.type {
            case .keyDown:
                let hid = Self.macKeyCodeToHid(event.keyCode)
                if hid != 0 {
                    nativePressedKeyHids.insert(hid)
                    client.sendInput(kind: 4, a: Int32(hid), b: 1)
                    return
                }
            case .keyUp:
                let hid = Self.macKeyCodeToHid(event.keyCode)
                if hid != 0 {
                    nativePressedKeyHids.remove(hid)
                    client.sendInput(kind: 4, a: Int32(hid), b: 0)
                    return
                }
            case .flagsChanged:
                let kc = event.keyCode
                let raw = event.modifierFlags.rawValue
                if kc == 0x39 {
                    let nowCaps = event.modifierFlags.contains(.capsLock)
                    if nowCaps != lastCapsLockFlag {
                        lastCapsLockFlag = nowCaps
                        client.sendInput(kind: 4, a: 0x39, b: 1)
                        client.sendInput(kind: 4, a: 0x39, b: 0)
                    }
                    return
                }
                let hid = Self.macKeyCodeToHid(kc)
                if hid != 0 {
                    let isDown: Bool
                    switch kc {
                    case 0x3B: isDown = (raw & 0x0001) != 0 // LCtrl
                    case 0x38: isDown = (raw & 0x0002) != 0 // LShift
                    case 0x3C: isDown = (raw & 0x0004) != 0 // RShift
                    case 0x37: isDown = (raw & 0x0008) != 0 // LCmd
                    case 0x36: isDown = (raw & 0x0010) != 0 // RCmd
                    case 0x3A: isDown = (raw & 0x0020) != 0 // LAlt
                    case 0x3D: isDown = (raw & 0x0040) != 0 // RAlt
                    case 0x3E: isDown = (raw & 0x2000) != 0 // RCtrl
                    default: isDown = false
                    }
                    if isDown {
                        nativePressedKeyHids.insert(hid)
                    } else {
                        nativePressedKeyHids.remove(hid)
                    }
                    client.sendInput(kind: 4, a: Int32(hid), b: isDown ? 1 : 0)
                    return
                }
            default:
                break
            }
        }
        super.sendEvent(event)
    }

    override func awakeFromNib() {
        let controller = FlutterViewController()
        controller.backgroundColor = .clear
        self.flutterVC = controller
        RegisterGeneratedPlugins(registry: controller)

        self.isViewerWindow = (ProcessInfo.processInfo.environment["ZB_VIEWER_MODE"] == "1")
        let container = ZBRootViewController(
            videoHostView: videoHostView,
            flutterVC: controller,
            isViewerWindow: self.isViewerWindow
        )
        self.rootVC = container
        container.rootDragView.canAcceptFileDrop = { [weak self] in
            guard let self = self else { return false }
            return !self.viewOnlyMode && self.liveClient != nil
        }
        container.rootDragView.onFileDropHover = { [weak self] hovering in
            DispatchQueue.main.async {
                self?.videoChannel?.invokeMethod("onFileDropHover", arguments: ["hovering": hovering])
            }
        }
        container.rootDragView.onFilesDropped = { [weak self] urls in
            self?.liveClient?.sendFiles(urls)
        }

        self.isRestorable = false
        self.minSize = self.isViewerWindow
            ? NSSize(width: 640, height: 420)
            : NSSize(width: 860, height: 580)

        self.contentViewController = container

        // Keep the NSWindow itself opaque so macOS WindowServer NEVER passes mouse clicks
        // through alpha=0 regions of `flutterView` (only `flutterView` is transparent inside).
        self.isOpaque = true
        self.backgroundColor = self.isViewerWindow ? NSColor.black : NSColor.white
        self.acceptsMouseMovedEvents = true
        self.makeFirstResponder(controller.view)

        let channel = FlutterMethodChannel(
            name: "com.zerobound/live_video",
            binaryMessenger: controller.engine.binaryMessenger
        )
        self.videoChannel = channel
        channel.setMethodCallHandler { [weak self] call, result in
            self?.handleVideoCall(call, result: result)
        }

        // Zero-popup permission status & explicit user-initiated grant channel.
        let permissions = FlutterMethodChannel(
            name: "com.zerobound/permissions",
            binaryMessenger: controller.engine.binaryMessenger
        )
        self.permChannel = permissions
        permissions.setMethodCallHandler { [weak self] call, result in
            self?.handlePermissionsCall(call, result: result)
        }

        // System integration channel: LaunchAgent autostart, IOPM prevent-sleep, menubar tray & view-only.
        let system = FlutterMethodChannel(
            name: "com.zerobound/system",
            binaryMessenger: controller.engine.binaryMessenger
        )
        self.systemChannel = system
        system.setMethodCallHandler { [weak self] call, result in
            self?.handleSystemCall(call, result: result)
        }

        if !self.isViewerWindow {
            AppDelegate.primaryMainWindow = self
        }

        self.delegate = self
        // Unified seamless macOS titlebar on BOTH main window and viewer window:
        // eliminates the solid grey system titlebar block so the sidebar & white header
        // extend cleanly edge-to-edge under the native traffic-light buttons!
        self.styleMask.insert(.fullSizeContentView)
        self.titlebarAppearsTransparent = true
        self.titleVisibility = .hidden
        self.isMovableByWindowBackground = false
        if self.isViewerWindow {
            if let name = ProcessInfo.processInfo.environment["ZB_VIEWER_NAME"], !name.isEmpty {
                self.title = "ZeroBound · \(name)"
            } else {
                self.title = "ZeroBound"
            }
        } else {
            self.title = "ZeroBound"
        }

        restoreSavedWindowState()
        super.awakeFromNib()
    }

    private func windowStateFileURL() -> URL? {
        let fm = FileManager.default
        guard let appSupport = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else {
            return nil
        }
        let dir = appSupport.appendingPathComponent("ZeroBound", isDirectory: true)
        let name = isViewerWindow ? "window_state_viewer.json" : "window_state_main.json"
        return dir.appendingPathComponent(name)
    }

    private func clampedFrameToVisibleScreens(_ raw: NSRect) -> NSRect {
        let minW = max(400.0, self.minSize.width)
        let minH = max(300.0, self.minSize.height)
        let screens = NSScreen.screens
        var bestScreen = NSScreen.main ?? screens.first
        var bestArea: CGFloat = 0
        for s in screens {
            let inter = s.visibleFrame.intersection(raw)
            let area = inter.isNull ? 0 : (inter.width * inter.height)
            if area > bestArea {
                bestArea = area
                bestScreen = s
            }
        }
        guard let vis = bestScreen?.visibleFrame, vis.width > 100, vis.height > 100 else {
            return NSRect(x: raw.origin.x, y: raw.origin.y, width: max(minW, raw.width), height: max(minH, raw.height))
        }
        let w = min(max(raw.width, minW), vis.width)
        let h = min(max(raw.height, minH), vis.height)
        var x = raw.origin.x
        var y = raw.origin.y
        if bestArea < 4000 {
            x = vis.midX - w * 0.5
            y = vis.midY - h * 0.5
        } else {
            x = min(max(x, vis.minX), vis.maxX - w)
            y = min(max(y, vis.minY), vis.maxY - h)
        }
        return NSRect(x: x.rounded(), y: y.rounded(), width: w.rounded(), height: h.rounded())
    }

    private func defaultWindowFrame() -> NSRect {
        let defSize = isViewerWindow ? NSSize(width: 1280, height: 760) : NSSize(width: 1060, height: 700)
        if let vis = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            let w = min(defSize.width, vis.width)
            let h = min(defSize.height, vis.height)
            return NSRect(
                x: (vis.midX - w * 0.5).rounded(),
                y: (vis.midY - h * 0.5).rounded(),
                width: w.rounded(),
                height: h.rounded()
            )
        }
        return NSRect(origin: CGPoint(x: 120, y: 120), size: defSize)
    }

    private func restoreSavedWindowState() {
        var restored = defaultWindowFrame()
        var wantZoom = false
        var wantFullScreen = false

        if let url = windowStateFileURL(),
           let data = try? Data(contentsOf: url),
           let saved = try? JSONDecoder().decode(ZBWindowBoundsState.self, from: data),
           saved.width.isFinite, saved.height.isFinite, saved.x.isFinite, saved.y.isFinite,
           saved.width >= 320, saved.height >= 240 {
            let raw = NSRect(x: saved.x, y: saved.y, width: saved.width, height: saved.height)
            restored = clampedFrameToVisibleScreens(raw)
            wantZoom = saved.zoomed
            wantFullScreen = saved.fullScreen
        }

        lastNormalFrame = restored
        self.setFrame(restored, display: true)

        if wantFullScreen {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.12) { [weak self] in
                guard let self = self else { return }
                if !self.isVisible {
                    self.makeKeyAndOrderFront(nil)
                }
                if !self.styleMask.contains(.fullScreen) {
                    self.toggleFullScreen(nil)
                }
                // Keep windowStateReady false during fullscreen enter transition so intermediate
                // frames never overwrite saved state; fallback timer enables persistence if AppKit
                // declines transition without invoking delegate callbacks.
                if !self.isTransitioningFullScreen {
                    self.windowStateReady = true
                } else {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in
                        guard let self = self else { return }
                        if !self.windowStateReady {
                            self.isTransitioningFullScreen = false
                            self.windowStateReady = true
                        }
                    }
                }
            }
        } else if wantZoom {
            DispatchQueue.main.async { [weak self] in
                guard let self = self else { return }
                if !self.isZoomed {
                    self.zoom(nil)
                }
                self.windowStateReady = true
            }
        } else {
            self.windowStateReady = true
        }
    }

    private func scheduleSaveWindowState(immediate: Bool) {
        guard windowStateReady else { return }
        pendingSaveWork?.cancel()
        pendingSaveWork = nil
        if immediate {
            persistWindowStateNow()
            return
        }
        let work = DispatchWorkItem { [weak self] in
            self?.persistWindowStateNow()
        }
        pendingSaveWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.18, execute: work)
    }

    private func persistWindowStateNow() {
        guard windowStateReady, !isTransitioningFullScreen else { return }
        let isFs = self.styleMask.contains(.fullScreen)
        let zoomed = !isFs && self.isZoomed
        if !isFs && !zoomed {
            let cur = self.frame
            if cur.width >= self.minSize.width && cur.height >= self.minSize.height {
                lastNormalFrame = cur
            }
        }
        let base = (lastNormalFrame.width >= 320 && lastNormalFrame.height >= 240)
            ? lastNormalFrame
            : self.frame
        let state = ZBWindowBoundsState(
            x: Double(base.origin.x),
            y: Double(base.origin.y),
            width: Double(base.size.width),
            height: Double(base.size.height),
            zoomed: zoomed,
            fullScreen: isFs
        )
        guard let url = windowStateFileURL() else { return }
        do {
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            let data = try JSONEncoder().encode(state)
            try data.write(to: url, options: .atomic)
        } catch {
            // Non-fatal in read-only sandbox
        }
    }

    private func handlePermissionsCall(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        switch call.method {
        case "getStatus":
            // Strictly read-only preflight queries — NEVER pop up system modals automatically.
            let screenOk = CGPreflightScreenCaptureAccess()
            let axOk = AXIsProcessTrusted()
            result([
                "screenRecording": screenOk,
                "accessibility": axOk,
            ])

        case "requestScreenRecording":
            _ = CGRequestScreenCaptureAccess()
            if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture") {
                NSWorkspace.shared.open(url)
            }
            result(CGPreflightScreenCaptureAccess())

        case "requestAccessibility":
            let opts = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
            let trusted = AXIsProcessTrustedWithOptions(opts)
            if !trusted,
               let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility") {
                NSWorkspace.shared.open(url)
            }
            result(trusted)

        default:
            result(FlutterMethodNotImplemented)
        }
    }

    private func handleSystemCall(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        let args = call.arguments as? [String: Any] ?? [:]
        switch call.method {
        case "setAutoStart":
            let enabled = (args["enabled"] as? Bool) ?? false
            result(AppDelegate.setAutoStart(enabled))

        case "setPreventSleep":
            let enabled = (args["enabled"] as? Bool) ?? false
            AppDelegate.setPreventSleep(enabled)
            result(true)

        case "configureCloseBehavior":
            let closeToTray = (args["closeToTray"] as? Bool) ?? true
            let startHidden = (args["startHidden"] as? Bool) ?? false
            if !self.isViewerWindow {
                AppDelegate.configureCloseBehavior(
                    closeToTray: closeToTray,
                    startHidden: startHidden,
                    window: self
                )
            }
            result(true)

        case "setViewOnly":
            let enabled = (args["enabled"] as? Bool) ?? false
            self.viewOnlyMode = enabled
            if enabled {
                releaseNativePressedKeys()
                if self.micEnabled {
                    self.micEnabled = false
                }
            }
            liveClient?.setViewOnly(enabled)
            result(nil)

        default:
            result(FlutterMethodNotImplemented)
        }
    }

    private func handleVideoCall(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        let args = call.arguments as? [String: Any] ?? [:]
        switch call.method {
        case "start":
            let host = (args["host"] as? String) ?? "127.0.0.1"
            let port = UInt16((args["port"] as? Int) ?? 47990)
            let pin = (args["pin"] as? String) ?? "000000"
            let width = Int32((args["width"] as? Int) ?? 0)
            let fps = Int32((args["fps"] as? Int) ?? 120)
            let quality = Int32((args["quality"] as? Int) ?? 78)
            let fill = (args["fill"] as? Bool) ?? false
            let topInset = CGFloat((args["topInset"] as? Double) ?? 34.0)
            let wantAudio = (args["remoteAudioEnabled"] as? Bool) ?? true
            self.remoteAudioEnabled = wantAudio
            self.micEnabled = false
            self.nativePressedKeyHids.removeAll()

            videoHostView.setTopInset(topInset)
            videoHostView.setFillViewport(fill)
            videoHostView.isHidden = false
            self.acceptsMouseMovedEvents = true
            if let fv = self.flutterVC?.view {
                self.makeFirstResponder(fv)
            }

            liveClient?.stop()
            let client = ZBMacLiveClient(
                displayLayer: videoHostView.displayLayer,
                fallbackLayer: videoHostView.fallbackLayer,
                onMetrics: { [weak self] metrics in
                    DispatchQueue.main.async {
                        self?.videoChannel?.invokeMethod("onMetrics", arguments: metrics)
                    }
                },
                onFileTransfer: { [weak self] info in
                    DispatchQueue.main.async {
                        self?.videoChannel?.invokeMethod("onFileTransferProgress", arguments: info)
                    }
                },
                onAudioStatus: { [weak self] info in
                    DispatchQueue.main.async {
                        if let denied = info["micPermissionDenied"] as? Bool, denied {
                            self?.micEnabled = false
                        }
                        self?.videoChannel?.invokeMethod("onAudioStatus", arguments: info)
                    }
                },
                onClosed: { [weak self] reason in
                    DispatchQueue.main.async {
                        self?.videoChannel?.invokeMethod("onDisconnected", arguments: ["reason": reason ?? ""])
                    }
                }
            )
            self.liveClient = client
            client.setViewOnly(self.viewOnlyMode)
            client.setInitialAudioConfig(remoteAudio: wantAudio)
            client.start(host: host, port: port, pin: pin, width: width, fps: fps, quality: quality) { ok, w, h, rttMs, errMsg in
                DispatchQueue.main.async {
                    if ok {
                        if let fv = self.flutterVC?.view {
                            self.makeFirstResponder(fv)
                        }
                        result(["ok": true, "width": w, "height": h, "rttMs": rttMs])
                    } else {
                        result(["ok": false, "error": errMsg ?? "连接失败"])
                    }
                }
            }

        case "setAudioConfig":
            let wantAudio = (args["remoteAudioEnabled"] as? Bool) ?? self.remoteAudioEnabled
            let wantMic = ((args["micEnabled"] as? Bool) ?? self.micEnabled) && !self.viewOnlyMode
            self.remoteAudioEnabled = wantAudio
            self.micEnabled = wantMic
            liveClient?.setAudioConfig(remoteAudio: wantAudio, mic: wantMic)
            result(nil)

        case "sendInput":
            let kind = UInt8((args["kind"] as? Int) ?? 0)
            let a = Int32((args["a"] as? Int) ?? 0)
            let b = Int32((args["b"] as? Int) ?? 0)
            liveClient?.sendInput(kind: kind, a: a, b: b)
            result(nil)

        case "sendFiles":
            if let paths = args["paths"] as? [String], !paths.isEmpty {
                let urls = paths.map { URL(fileURLWithPath: $0) }
                liveClient?.sendFiles(urls)
            }
            result(nil)

        case "pullRemoteFiles":
            let args = call.arguments as? [String: Any]
            let fromEdgeDrag = (args?["fromEdgeDrag"] as? Bool) ?? false
            liveClient?.pullRemoteFiles(fromEdgeDrag: fromEdgeDrag)
            result(nil)

        case "setFillViewport":
            let fill = (args["fill"] as? Bool) ?? false
            videoHostView.setFillViewport(fill)
            result(nil)

        case "setTopInset":
            let inset = CGFloat((args["topInset"] as? Double) ?? 34.0)
            videoHostView.setTopInset(inset)
            result(nil)

        case "toggleFullScreen":
            self.toggleFullScreen(nil)
            result(self.styleMask.contains(.fullScreen))

        case "setFullScreen":
            let want = (args["fullScreen"] as? Bool) ?? false
            let cur = self.styleMask.contains(.fullScreen)
            if want != cur {
                self.toggleFullScreen(nil)
            }
            result(want)

        case "isFullScreen":
            result(self.styleMask.contains(.fullScreen))

        case "startWindowDrag":
            if !self.styleMask.contains(.fullScreen), (NSEvent.pressedMouseButtons & 1) != 0 {
                let candidate = (NSApp.currentEvent?.type == .leftMouseDown)
                    ? NSApp.currentEvent
                    : lastLeftMouseDownEvent
                if let ev = candidate, ev.type == .leftMouseDown, ev.clickCount == 1 {
                    self.performDrag(with: ev)
                    self.lastLeftMouseDownEvent = nil
                    // AppKit's modal performDrag(with:) consumes the terminating leftMouseUp without
                    // forwarding it to FlutterView; synthesize a closing mouseUp so Flutter never
                    // holds a stale primary-button state after dragging the titlebar.
                    if (NSEvent.pressedMouseButtons & 1) == 0,
                       let fv = self.flutterVC?.view,
                       let upEv = NSEvent.mouseEvent(
                           with: .leftMouseUp,
                           location: self.mouseLocationOutsideOfEventStream,
                           modifierFlags: [],
                           timestamp: ProcessInfo.processInfo.systemUptime,
                           windowNumber: self.windowNumber,
                           context: nil,
                           eventNumber: ev.eventNumber,
                           clickCount: 1,
                           pressure: 0.0
                       ) {
                        fv.mouseUp(with: upEv)
                    }
                }
            }
            result(nil)

        case "toggleZoom":
            if !self.styleMask.contains(.fullScreen) {
                self.zoom(nil)
            }
            result(nil)

        case "stop":
            scheduleSaveWindowState(immediate: true)
            releaseNativePressedKeys()
            liveClient?.stop()
            liveClient = nil
            videoHostView.flushAndHide()
            result(nil)

        default:
            result(FlutterMethodNotImplemented)
        }
    }

    func windowWillEnterFullScreen(_ notification: Notification) {
        if !self.styleMask.contains(.fullScreen) && !self.isZoomed {
            let cur = self.frame
            if cur.width >= self.minSize.width && cur.height >= self.minSize.height {
                lastNormalFrame = cur
            }
        }
        isTransitioningFullScreen = true
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        isTransitioningFullScreen = false
        windowStateReady = true
        self.acceptsMouseMovedEvents = true
        if let fv = self.flutterVC?.view {
            self.makeFirstResponder(fv)
        }
        scheduleSaveWindowState(immediate: true)
        videoChannel?.invokeMethod("onFullScreenChanged", arguments: ["fullScreen": true])
    }

    func windowDidFailToEnterFullScreen(_ window: NSWindow) {
        isTransitioningFullScreen = false
        windowStateReady = true
    }

    func windowWillExitFullScreen(_ notification: Notification) {
        isTransitioningFullScreen = true
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        isTransitioningFullScreen = false
        windowStateReady = true
        self.acceptsMouseMovedEvents = true
        if let fv = self.flutterVC?.view {
            self.makeFirstResponder(fv)
        }
        scheduleSaveWindowState(immediate: true)
        videoChannel?.invokeMethod("onFullScreenChanged", arguments: ["fullScreen": false])
    }

    func windowDidFailToExitFullScreen(_ window: NSWindow) {
        isTransitioningFullScreen = false
        windowStateReady = true
    }

    func windowDidResize(_ notification: Notification) {
        if !isTransitioningFullScreen {
            scheduleSaveWindowState(immediate: false)
        }
    }

    func windowDidEndLiveResize(_ notification: Notification) {
        if !isTransitioningFullScreen {
            scheduleSaveWindowState(immediate: true)
        }
    }

    func windowDidMove(_ notification: Notification) {
        if !isTransitioningFullScreen {
            scheduleSaveWindowState(immediate: false)
        }
    }

    func windowDidBecomeKey(_ notification: Notification) {
        self.acceptsMouseMovedEvents = true
        if let fv = self.flutterVC?.view {
            self.makeFirstResponder(fv)
        }
    }

    func windowDidResignKey(_ notification: Notification) {
        releaseNativePressedKeys()
        videoChannel?.invokeMethod("onWindowBlur", arguments: nil)
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if !isViewerWindow && AppDelegate.closeToTrayEnabled && !AppDelegate.allowQuit {
            scheduleSaveWindowState(immediate: true)
            self.orderOut(nil)
            return false
        }
        return true
    }

    func windowWillClose(_ notification: Notification) {
        scheduleSaveWindowState(immediate: true)
        releaseNativePressedKeys()
        liveClient?.stop()
        liveClient = nil
    }
}

/// Native macOS view holding `AVSampleBufferDisplayLayer` (zero-copy hardware H.264)
/// positioned cleanly below the 34pt UU-style top control bar (or 0pt when auto-hidden/fullscreen).
private final class ZBVideoHostView: NSView {
    let displayLayer = AVSampleBufferDisplayLayer()
    let fallbackLayer = CALayer()
    private var topInset: CGFloat = 34.0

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

    // Never intercept pointer events; let FlutterView above handle 100% of UI & remote input.
    override func hitTest(_ point: NSPoint) -> NSView? {
        return nil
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

/// Low-latency 48kHz stereo CoreAudio playback engine for incoming Host System Audio (`0x07`).
/// Uses `AVAudioSourceNode` + lock-protected ring buffer with <= 65ms catch-up and auto-recovers
/// across headphone / Bluetooth / AirPods output changes.
private final class ZBMacClientAudioPlayer {
    private let ringLock = NSLock()
    private var ring = [Int16](repeating: 0, count: 16384)
    private var rPos = 0
    private var wPos = 0
    private var count = 0
    private var muted = false
    private let maxLatencySamples = 6240
    private let trimTargetSamples = 1920

    private let engineLock = NSLock()
    private var engineStopped = false
    private var engine: AVAudioEngine?
    private var sourceNode: AVAudioSourceNode?
    private var configObserver: NSObjectProtocol?

    init() {
        startEngine()
    }

    private func startEngine() {
        let eng = AVAudioEngine()
        guard let fmt = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2) else { return }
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
            let isMuted = self.muted
            let availFrames = isMuted ? 0 : min(nFrames, self.count / 2)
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
            return
        }
        do {
            try eng.start()
            self.engine = eng
            self.sourceNode = node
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
        } catch {
            engineLock.unlock()
            eng.stop()
        }
    }

    func setMuted(_ m: Bool) {
        ringLock.lock()
        muted = m
        if m {
            rPos = 0
            wPos = 0
            count = 0
        }
        ringLock.unlock()
    }

    func pushPcm16(channels: Int, data: Data) {
        let sampleCount = data.count / 2
        guard sampleCount > 0 else { return }
        ringLock.lock()
        if muted {
            ringLock.unlock()
            return
        }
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

/// On-demand macOS microphone capturer (`48kHz mono PCM16`, 10ms chunks with DTX silence gate).
/// Strictly created ONLY when user explicitly enables the Mic button and immediately released
/// when muted or disconnected (zero background mic indicator).
private final class ZBMacClientMicCapturer {
    private var engine: AVAudioEngine?
    private var converter: AVAudioConverter?
    private var targetFormat: AVAudioFormat?
    private var accum = Data()
    private var silentStreak = 31
    private let onChunk: (Data) -> Void
    private let lock = NSLock()
    private var stopped = false

    init(onChunk: @escaping (Data) -> Void) {
        self.onChunk = onChunk
    }

    func start() -> Bool {
        lock.lock()
        if stopped || engine != nil {
            lock.unlock()
            return engine != nil
        }
        let eng = AVAudioEngine()
        let input = eng.inputNode
        let hwFormat = input.outputFormat(forBus: 0)
        guard hwFormat.sampleRate > 0, hwFormat.channelCount > 0,
              let dstFmt = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 48000, channels: 1, interleaved: true),
              let conv = AVAudioConverter(from: hwFormat, to: dstFmt) else {
            lock.unlock()
            return false
        }
        self.targetFormat = dstFmt
        self.converter = conv
        let tapFrames = AVAudioFrameCount(max(256, Int((hwFormat.sampleRate * 0.01).rounded())))
        input.installTap(onBus: 0, bufferSize: tapFrames, format: hwFormat) { [weak self] buf, _ in
            self?.processInputBuffer(buf)
        }
        do {
            try eng.start()
            self.engine = eng
            lock.unlock()
            return true
        } catch {
            input.removeTap(onBus: 0)
            self.converter = nil
            self.targetFormat = nil
            lock.unlock()
            return false
        }
    }

    private func processInputBuffer(_ inBuf: AVAudioPCMBuffer) {
        lock.lock()
        if stopped {
            lock.unlock()
            return
        }
        guard let conv = converter, let dstFmt = targetFormat else {
            lock.unlock()
            return
        }
        let ratio = dstFmt.sampleRate / max(1.0, inBuf.format.sampleRate)
        let outCap = AVAudioFrameCount(max(64, Int(ceil(Double(inBuf.frameLength) * ratio)) + 16))
        guard let outBuf = AVAudioPCMBuffer(pcmFormat: dstFmt, frameCapacity: outCap) else {
            lock.unlock()
            return
        }
        var consumed = false
        var err: NSError?
        let st = conv.convert(to: outBuf, error: &err) { _, outStatus in
            if consumed {
                outStatus.pointee = .noDataNow
                return nil
            }
            consumed = true
            outStatus.pointee = .haveData
            return inBuf
        }
        guard (st == .haveData || st == .inputRanDry), err == nil,
              outBuf.frameLength > 0,
              let samples = outBuf.int16ChannelData?[0] else {
            lock.unlock()
            return
        }
        let byteLen = Int(outBuf.frameLength) * 2
        accum.append(UnsafeBufferPointer(start: samples, count: Int(outBuf.frameLength)))
        let frameBytes = 480 * 2 // 10ms @ 48kHz mono PCM16 = 960 bytes
        var readyChunks: [Data] = []
        while accum.count >= frameBytes {
            let chunk = Data(accum.prefix(frameBytes))
            accum.removeFirst(frameBytes)
            var peak = 0
            chunk.withUnsafeBytes { raw in
                let s = raw.bindMemory(to: Int16.self)
                for i in 0..<s.count {
                    let v = abs(Int(Int16(littleEndian: s[i])))
                    if v > peak { peak = v }
                }
            }
            if peak < 24 {
                silentStreak += 1
            } else {
                silentStreak = 0
            }
            if silentStreak <= 30 {
                readyChunks.append(chunk)
            }
        }
        _ = byteLen
        lock.unlock()

        for c in readyChunks {
            onChunk(c)
        }
    }

    func stop() {
        lock.lock()
        stopped = true
        let eng = engine
        engine = nil
        converter = nil
        targetFormat = nil
        accum.removeAll(keepingCapacity: false)
        lock.unlock()
        if let e = eng {
            e.inputNode.removeTap(onBus: 0)
            e.stop()
        }
    }

    deinit {
        stop()
    }
}

/// Native TCP `ZBH2` H.264 + `ZBHI` JPEG client feeding `AVSampleBufferDisplayLayer` directly.
private final class ZBMacLiveClient {
    private let displayLayer: AVSampleBufferDisplayLayer
    private let fallbackLayer: CALayer
    private let onMetrics: ([String: Any]) -> Void
    private let onFileTransfer: ([String: Any]) -> Void
    private let onAudioStatus: ([String: Any]) -> Void
    private let onClosed: (String?) -> Void

    private let ioQueue = DispatchQueue(label: "com.zerobound.liveclient.io", qos: .userInteractive)
    private let sendQueue = DispatchQueue(label: "com.zerobound.liveclient.send", qos: .userInteractive)
    private let fileSendQueue = DispatchQueue(label: "com.zerobound.liveclient.filesend", qos: .utility)
    private let clipQueue = DispatchQueue(label: "com.zerobound.liveclient.clip", qos: .utility)
    private let stateLock = NSLock()
    private var fd: Int32 = -1
    private var stopped = false
    private var viewOnlyMode = false
    private var remoteAudioEnabled = true
    private var micEnabled = false
    private var hostAudioCapable = false
    private var connectedAt: CFAbsoluteTime = 0
    private var micOutSeq: UInt32 = 0
    private var audioPlayer: ZBMacClientAudioPlayer? = nil
    private var micCapturer: ZBMacClientMicCapturer? = nil
    private var clipTimer: DispatchSourceTimer?
    private var clipLastChangeCount: Int = -1
    private var clipLastSyncedHash: UInt64 = 0
    private var clipLastRemoteSeq: UInt32 = 0
    private var clipOutSeq: UInt32 = 0
    private var nextTransferId: UInt32 = 1
    private var transferMetaById: [UInt32: (name: String, totalBytes: Int64)] = [:]

    // Reverse Host -> Client download state (0x04)
    private struct IncomingDownloadState {
        let transferId: UInt32
        let sanitizedName: String
        let destDir: URL
        let tmpURL: URL
        let totalSize: UInt64
        var received: UInt64
        var handle: FileHandle?
        var lastReportTime: CFAbsoluteTime
    }
    private var pullDestDir: URL? = nil
    private var activeDownload: IncomingDownloadState? = nil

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
        onFileTransfer: @escaping ([String: Any]) -> Void,
        onAudioStatus: @escaping ([String: Any]) -> Void,
        onClosed: @escaping (String?) -> Void
    ) {
        self.displayLayer = displayLayer
        self.fallbackLayer = fallbackLayer
        self.onMetrics = onMetrics
        self.onFileTransfer = onFileTransfer
        self.onAudioStatus = onAudioStatus
        self.onClosed = onClosed
    }

    func setInitialAudioConfig(remoteAudio: Bool) {
        stateLock.lock()
        remoteAudioEnabled = remoteAudio
        micEnabled = false
        stateLock.unlock()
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
            self.stateLock.lock()
            self.fd = sock
            self.stateLock.unlock()

            let pin6 = pin.count == 6 ? pin : "000000"
            var hello = Array("ZBH2\(pin6)".utf8)
            guard self.writeAllDirect(sock: sock, ptr: &hello, count: 10) else {
                self.closeInternal(reason: "握手发送失败")
                completion(false, 0, 0, 0, "握手发送失败")
                return
            }

            var reply = [UInt8](repeating: 0, count: 8)
            guard self.readExact(sock: sock, &reply, count: 8) else {
                self.closeInternal(reason: "远端主机未响应握手")
                completion(false, 0, 0, 0, "远端主机未响应握手")
                return
            }
            if reply[0] == 0x5A, reply[1] == 0x42, reply[2] == 0x50, reply[3] == 0x4D {
                self.closeInternal(reason: "远端 Mac 尚未授予「录屏与系统录音」权限")
                completion(false, 0, 0, 0, "远端 Mac 尚未授予「录屏与系统录音」权限，请在 Mac 端 ZeroBound 主界面完成授权并重启")
                return
            }
            guard reply[0] == 0x5A, reply[1] == 0x42, reply[2] == 0x4F, reply[3] == 0x4B else {
                self.closeInternal(reason: "配对密码错误或主机拒绝连接")
                completion(false, 0, 0, 0, "配对密码错误或主机拒绝连接")
                return
            }

            self.rttMs = max(0.4, (CFAbsoluteTimeGetCurrent() - t0) * 1000.0)
            self.remoteW = Int(UInt16(reply[4]) | (UInt16(reply[5]) << 8))
            self.remoteH = Int(UInt16(reply[6]) | (UInt16(reply[7]) << 8))
            self.windowStart = CFAbsoluteTimeGetCurrent()

            // Clear recv timeout after handshake so static 0fps screens never time out.
            var zeroTv = timeval(tv_sec: 0, tv_usec: 0)
            setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &zeroTv, socklen_t(MemoryLayout<timeval>.size))

            // Follow host's native resolution by default unless caller explicitly requested a width.
            let effectiveW = width > 0 ? width : Int32(self.remoteW)
            self.sendInput(kind: 5, a: effectiveW, b: fps)
            self.sendInput(kind: 6, a: quality, b: 0)
            self.sendInput(kind: 7, a: 0, b: 0) // Request immediate IDR keyframe
            self.stateLock.lock()
            let wantAudio = self.remoteAudioEnabled
            self.connectedAt = CFAbsoluteTimeGetCurrent()
            self.stateLock.unlock()
            self.sendInput(kind: 9, a: wantAudio ? 1 : 0, b: 0)

            completion(true, self.remoteW, self.remoteH, self.rttMs, nil)
            self.startClipboardMonitor()
            self.readLoop(sock: sock)
        }
    }

    func setViewOnly(_ enabled: Bool) {
        stateLock.lock()
        viewOnlyMode = enabled
        let hadMic = micEnabled
        if enabled && hadMic {
            micEnabled = false
        }
        let wantAudio = remoteAudioEnabled
        let oldMic = (enabled && hadMic) ? micCapturer : nil
        if enabled && hadMic {
            micCapturer = nil
        }
        stateLock.unlock()
        oldMic?.stop()
        if enabled && hadMic {
            sendInput(kind: 9, a: wantAudio ? 1 : 0, b: 0)
        }
    }

    func setAudioConfig(remoteAudio: Bool, mic: Bool) {
        stateLock.lock()
        var effMic = mic && !viewOnlyMode && !stopped
        let legacyHostRejected = effMic && !hostAudioCapable && connectedAt > 0 &&
            (CFAbsoluteTimeGetCurrent() - connectedAt) > 1.5
        if legacyHostRejected {
            effMic = false
        }
        remoteAudioEnabled = remoteAudio
        let playerToStop: ZBMacClientAudioPlayer? = remoteAudio ? nil : audioPlayer
        if !remoteAudio {
            audioPlayer = nil
        }
        let playerToUnmute: ZBMacClientAudioPlayer? = remoteAudio ? audioPlayer : nil
        if !effMic {
            micEnabled = false
            let oldMic = micCapturer
            micCapturer = nil
            stateLock.unlock()
            playerToStop?.stop()
            playerToUnmute?.setMuted(false)
            oldMic?.stop()
            sendInput(kind: 9, a: remoteAudio ? 1 : 0, b: 0)
            if legacyHostRejected {
                onAudioStatus(["micPermissionDenied": true, "error": "被控端版本较旧，不支持麦克风传音，请先更新远端 ZeroBound"])
            }
            return
        }
        let alreadyCapturing = (micCapturer != nil)
        micEnabled = true
        stateLock.unlock()
        playerToStop?.stop()
        playerToUnmute?.setMuted(false)

        if alreadyCapturing {
            sendInput(kind: 9, a: remoteAudio ? 1 : 0, b: 1)
            return
        }

        let startMicNow = { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            guard !self.stopped && self.micEnabled && !self.viewOnlyMode && self.micCapturer == nil else {
                self.stateLock.unlock()
                return
            }
            let capturer = ZBMacClientMicCapturer { [weak self] chunk in
                self?.sendMicChunk(chunk)
            }
            self.micCapturer = capturer
            let wantAudioNow = self.remoteAudioEnabled
            self.stateLock.unlock()
            if capturer.start() {
                self.sendInput(kind: 9, a: wantAudioNow ? 1 : 0, b: 1)
            } else {
                capturer.stop()
                self.stateLock.lock()
                let wasActive = (self.micCapturer === capturer)
                if wasActive {
                    self.micCapturer = nil
                    self.micEnabled = false
                }
                self.stateLock.unlock()
                if wasActive {
                    self.onAudioStatus(["micPermissionDenied": true, "error": "无法打开本机麦克风，请检查音频输入设备与权限"])
                }
            }
        }

        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            startMicNow()
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: .audio) { [weak self] granted in
                guard let self = self else { return }
                if granted {
                    startMicNow()
                } else {
                    self.stateLock.lock()
                    self.micEnabled = false
                    let wantAudioNow = self.remoteAudioEnabled
                    self.stateLock.unlock()
                    self.sendInput(kind: 9, a: wantAudioNow ? 1 : 0, b: 0)
                    self.onAudioStatus(["micPermissionDenied": true, "error": "未授予麦克风权限，请在「系统设置 → 隐私与安全性 → 麦克风」中允许 ZeroBound"])
                }
            }
        default:
            stateLock.lock()
            micEnabled = false
            stateLock.unlock()
            sendInput(kind: 9, a: remoteAudio ? 1 : 0, b: 0)
            onAudioStatus(["micPermissionDenied": true, "error": "未授予麦克风权限，请在「系统设置 → 隐私与安全性 → 麦克风」中允许 ZeroBound"])
        }
    }

    private func sendMicChunk(_ pcm: Data) {
        guard !pcm.isEmpty && pcm.count <= 16_384 else { return }
        sendQueue.async { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            let s = self.fd
            let active = !self.stopped && self.micEnabled && !self.viewOnlyMode && self.hostAudioCapable
            self.micOutSeq &+= 1
            let seq = self.micOutSeq
            self.stateLock.unlock()
            guard s >= 0 && active else { return }

            var seqLe = seq.littleEndian
            var lenLe = UInt32(pcm.count).littleEndian
            var hdr = [UInt8](repeating: 0, count: 10)
            hdr[0] = 0x08
            hdr[1] = 0x11 // mono (1 << 4) | PCM16 (1)
            withUnsafeBytes(of: &seqLe) { hdr.replaceSubrange(2..<6, with: $0) }
            withUnsafeBytes(of: &lenLe) { hdr.replaceSubrange(6..<10, with: $0) }
            guard self.writeAllDirect(sock: s, ptr: &hdr, count: 10) else { return }
            _ = pcm.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return false }
                return self.writeAllDirect(sock: s, ptr: base, count: pcm.count)
            }
        }
    }

    private func handleIncomingAudioDownFrame(_ data: Data) {
        guard data.count >= 8 else { return }
        let flagsCodec = data[0]
        if flagsCodec == 0x80 {
            stateLock.lock()
            hostAudioCapable = true
            stateLock.unlock()
            let jsonData = data.subdata(in: 8..<data.count)
            if let obj = try? JSONSerialization.jsonObject(with: jsonData) as? [String: Any] {
                onAudioStatus(obj)
            }
            return
        }
        guard flagsCodec == 0x01 else { return }
        let ch = max(1, min(2, Int(data[1])))
        let pcm = data.subdata(in: 8..<data.count)
        guard pcm.count >= 2 else { return }
        stateLock.lock()
        hostAudioCapable = true
        let enabled = remoteAudioEnabled && !stopped
        var player = audioPlayer
        if enabled && player == nil {
            player = ZBMacClientAudioPlayer()
            audioPlayer = player
        }
        stateLock.unlock()
        if enabled {
            player?.pushPcm16(channels: ch, data: pcm)
        }
    }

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
        let initialCount: Int = DispatchQueue.main.sync { NSPasteboard.general.changeCount }
        stateLock.lock()
        if stopped {
            stateLock.unlock()
            return
        }
        clipLastChangeCount = initialCount
        let timer = DispatchSource.makeTimerSource(queue: clipQueue)
        timer.schedule(deadline: .now() + .milliseconds(200), repeating: .milliseconds(200), leeway: .milliseconds(50))
        timer.setEventHandler { [weak self] in
            self?.pollLocalClipboard()
        }
        clipTimer = timer
        stateLock.unlock()
        timer.resume()
    }

    private func pollLocalClipboard() {
        stateLock.lock()
        let isStopped = stopped
        let isViewOnly = viewOnlyMode
        stateLock.unlock()
        if isStopped { return }

        let maxBytes = 32 * 1024 * 1024
        // Read raw pasteboard data on main thread ONLY; perform TIFF->PNG encoding on clipQueue.
        let rawSnap: (changed: Bool, rawKind: UInt8, rawData: Data?, text: String?) = DispatchQueue.main.sync {
            let pb = NSPasteboard.general
            let cnt = pb.changeCount
            self.stateLock.lock()
            if self.stopped {
                self.stateLock.unlock()
                return (false, 0, nil, nil)
            }
            let prev = self.clipLastChangeCount
            if cnt == prev {
                self.stateLock.unlock()
                return (false, 0, nil, nil)
            }
            self.clipLastChangeCount = cnt
            self.stateLock.unlock()
            if isViewOnly {
                return (false, 0, nil, nil)
            }
            // Skip Finder file copies (Finder exposes filename as .string & file icon as .tiff).
            if let types = pb.types, types.contains(.fileURL), pb.data(forType: .png) == nil {
                return (false, 0, nil, nil)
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
            return (false, 0, nil, nil)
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
        stateLock.lock()
        if h == clipLastSyncedHash {
            stateLock.unlock()
            return
        }
        clipLastSyncedHash = h
        clipOutSeq &+= 1
        let seq = clipOutSeq
        stateLock.unlock()

        sendClipboardFrame(kind: finalKind, seq: seq, payload: payload)
    }

    private func sendClipboardFrame(kind: UInt8, seq: UInt32, payload: Data) {
        sendQueue.async { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            let s = self.fd
            let isStopped = self.stopped
            self.stateLock.unlock()
            guard s >= 0 && !isStopped else { return }

            var seqLe = seq.littleEndian
            var lenLe = UInt32(payload.count).littleEndian
            var hdr = [UInt8](repeating: 0, count: 10)
            hdr[0] = 0x06
            hdr[1] = kind
            withUnsafeBytes(of: &seqLe) { hdr.replaceSubrange(2..<6, with: $0) }
            withUnsafeBytes(of: &lenLe) { hdr.replaceSubrange(6..<10, with: $0) }
            guard self.writeAllDirect(sock: s, ptr: &hdr, count: 10) else { return }
            _ = payload.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return false }
                return self.writeAllDirect(sock: s, ptr: base, count: payload.count)
            }
        }
    }

    private func handleIncomingClipboardFrame(_ data: Data) {
        guard data.count >= 6 else { return }
        let kind = data[0]
        guard kind == 1 || kind == 2 else { return }
        let remoteSeq = UInt32(littleEndian: data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 1, as: UInt32.self) })
        let payload = data.subdata(in: 5..<data.count)
        guard !payload.isEmpty, payload.count <= 32 * 1024 * 1024 else { return }
        let h = Self.clipHash(kind: kind, data: payload)
        stateLock.lock()
        if (remoteSeq != 0 && remoteSeq == clipLastRemoteSeq) || h == clipLastSyncedHash {
            stateLock.unlock()
            return
        }
        if remoteSeq != 0 {
            clipLastRemoteSeq = remoteSeq
        }
        clipLastSyncedHash = h
        stateLock.unlock()

        // Pre-decode UTF-8 / TIFF off the AppKit main thread inside autoreleasepool so UI stays responsive.
        var decodedText: String? = nil
        var decodedTiff: Data? = nil
        autoreleasepool {
            if kind == 1 {
                decodedText = String(data: payload, encoding: .utf8)
            } else if kind == 2 {
                decodedTiff = NSImage(data: payload)?.tiffRepresentation
            }
        }

        let newCount: Int = DispatchQueue.main.sync {
            if self.isStopped() { return -1 }
            let pb = NSPasteboard.general
            pb.clearContents()
            if kind == 1, let str = decodedText {
                pb.setString(str, forType: .string)
            } else if kind == 2 {
                pb.setData(payload, forType: .png)
                if let tiff = decodedTiff {
                    pb.setData(tiff, forType: .tiff)
                }
            }
            return pb.changeCount
        }
        if newCount >= 0 {
            stateLock.lock()
            clipLastChangeCount = newCount
            stateLock.unlock()
        }
    }

    /// Asynchronously writes a 10-byte input/config packet on a dedicated high-priority serial
    /// queue so AppKit main thread mouse/keyboard handlers NEVER block on TCP I/O.
    func sendInput(kind: UInt8, a: Int32, b: Int32) {
        sendQueue.async { [weak self] in
            guard let self = self else { return }
            self.stateLock.lock()
            let s = self.fd
            let isStopped = self.stopped
            self.stateLock.unlock()
            guard s >= 0 && !isStopped else { return }

            var aLe = a.littleEndian
            var bLe = b.littleEndian
            var pkt = [UInt8](repeating: 0, count: 10)
            pkt[0] = 0x03
            pkt[1] = kind
            withUnsafeBytes(of: &aLe) { pkt.replaceSubrange(2..<6, with: $0) }
            withUnsafeBytes(of: &bLe) { pkt.replaceSubrange(6..<10, with: $0) }
            _ = self.writeAllDirect(sock: s, ptr: &pkt, count: 10)
        }
    }

    private struct UploadTransferEntry {
        let localURL: URL
        let relPath: String
        let isDir: Bool
    }

    private static func collectUploadEntries(from urls: [URL], maxEntries: Int = 2000, maxDepth: Int = 16) -> [UploadTransferEntry] {
        let fm = FileManager.default
        var entries: [UploadTransferEntry] = []

        func walkDir(dirURL: URL, relPrefix: String, depth: Int) {
            if entries.count >= maxEntries || depth > maxDepth { return }
            guard let children = try? fm.contentsOfDirectory(
                at: dirURL,
                includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey, .isRegularFileKey],
                options: []
            ) else {
                entries.append(UploadTransferEntry(localURL: dirURL, relPath: relPrefix, isDir: true))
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
                    entries.append(UploadTransferEntry(localURL: child, relPath: childRel, isDir: false))
                }
            }
            if !addedChild && entries.count < maxEntries {
                entries.append(UploadTransferEntry(localURL: dirURL, relPath: relPrefix, isDir: true))
            }
        }

        for url in urls {
            if entries.count >= maxEntries { break }
            guard let rv = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey, .isRegularFileKey]),
                  rv.isSymbolicLink != true else { continue }
            let baseName = url.lastPathComponent
            guard !baseName.isEmpty, baseName.utf8.count <= 480 else { continue }
            if rv.isDirectory == true {
                walkDir(dirURL: url, relPrefix: baseName, depth: 1)
            } else if rv.isRegularFile == true {
                entries.append(UploadTransferEntry(localURL: url, relPath: baseName, isDir: false))
            }
        }
        return entries
    }

    /// Streams one or more local files or folders recursively to the remote host over `0x04`
    /// (64 KiB paced chunks) without ever starving real-time `0x03` input packets on `sendQueue`.
    func sendFiles(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        fileSendQueue.async { [weak self] in
            guard let self = self else { return }
            let maxFileSize: Int64 = 4 * 1024 * 1024 * 1024
            let chunkSize = 65_536
            let fm = FileManager.default
            let entries = ZBMacLiveClient.collectUploadEntries(from: urls)
            guard !entries.isEmpty else { return }

            for entry in entries {
                if self.isStopped() { break }
                let url = entry.localURL
                let fileName = entry.relPath
                guard let nameData = fileName.data(using: .utf8), !nameData.isEmpty, nameData.count <= 480 else {
                    self.onFileTransfer([
                        "transferId": 0,
                        "name": fileName,
                        "totalBytes": 0,
                        "sentBytes": 0,
                        "isUpload": true,
                        "completed": true,
                        "ok": false,
                        "savedPath": "",
                        "error": "文件名无效或过长",
                    ])
                    continue
                }

                if entry.isDir {
                    self.stateLock.lock()
                    let tid = self.nextTransferId
                    self.nextTransferId &+= 1
                    if self.nextTransferId == 0 { self.nextTransferId = 1 }
                    self.transferMetaById[tid] = (fileName, 0)
                    self.stateLock.unlock()
                    _ = self.sendFileFrameSync(subKind: 6, transferId: tid, payload: nameData)
                    continue
                }

                guard let attrs = try? fm.attributesOfItem(atPath: url.path),
                      let rawSize = attrs[.size] as? NSNumber else { continue }
                let totalSize = rawSize.int64Value
                if totalSize < 0 || totalSize > maxFileSize {
                    self.onFileTransfer([
                        "transferId": 0,
                        "name": fileName,
                        "totalBytes": totalSize,
                        "sentBytes": 0,
                        "isUpload": true,
                        "completed": true,
                        "ok": false,
                        "savedPath": "",
                        "error": "单个文件大小不能超过 4 GB",
                    ])
                    continue
                }
                guard let fh = try? FileHandle(forReadingFrom: url) else {
                    self.onFileTransfer([
                        "transferId": 0,
                        "name": fileName,
                        "totalBytes": totalSize,
                        "sentBytes": 0,
                        "isUpload": true,
                        "completed": true,
                        "ok": false,
                        "savedPath": "",
                        "error": "无法读取本地文件",
                    ])
                    continue
                }
                defer { try? fh.close() }

                self.stateLock.lock()
                let tid = self.nextTransferId
                self.nextTransferId &+= 1
                if self.nextTransferId == 0 { self.nextTransferId = 1 }
                self.transferMetaById[tid] = (fileName, totalSize)
                self.stateLock.unlock()

                self.onFileTransfer([
                    "transferId": Int(tid),
                    "name": fileName,
                    "totalBytes": totalSize,
                    "sentBytes": 0,
                    "isUpload": true,
                    "completed": false,
                    "ok": true,
                    "savedPath": "",
                    "error": "",
                ])

                // 1. Send FILE_START (subKind = 1)
                var startPayload = Data(capacity: 8 + nameData.count)
                var totalLe = UInt64(totalSize).littleEndian
                withUnsafeBytes(of: &totalLe) { startPayload.append(contentsOf: $0) }
                startPayload.append(nameData)
                guard self.sendFileFrameSync(subKind: 1, transferId: tid, payload: startPayload) else {
                    self.emitLocalTransferError(tid: tid, name: fileName, total: totalSize, sent: 0, error: "发送文件头失败")
                    break
                }

                // 2. Stream 64 KiB chunks with 1ms pacing so 0x03 mouse/keyboard stays < 1ms
                var sentBytes: Int64 = 0
                var lastReportTime = CFAbsoluteTimeGetCurrent()
                var writeFailed = false
                while !self.isStopped() {
                    let chunk: Data?
                    do {
                        chunk = try fh.read(upToCount: chunkSize)
                    } catch {
                        writeFailed = true
                        break
                    }
                    guard let data = chunk, !data.isEmpty else { break }
                    if !self.sendFileFrameSync(subKind: 2, transferId: tid, payload: data) {
                        writeFailed = true
                        break
                    }
                    sentBytes += Int64(data.count)
                    let now = CFAbsoluteTimeGetCurrent()
                    if now - lastReportTime >= 0.08 || sentBytes >= totalSize {
                        lastReportTime = now
                        self.onFileTransfer([
                            "transferId": Int(tid),
                            "name": fileName,
                            "totalBytes": totalSize,
                            "sentBytes": sentBytes,
                            "isUpload": true,
                            "completed": false,
                            "ok": true,
                            "savedPath": "",
                            "error": "",
                        ])
                    }
                    usleep(1000)
                }

                if writeFailed || self.isStopped() {
                    _ = self.sendFileFrameSync(subKind: 4, transferId: tid, payload: Data())
                    self.emitLocalTransferError(tid: tid, name: fileName, total: totalSize, sent: sentBytes, error: "文件传输中断")
                    break
                }

                // 3. Send FILE_FINISH (subKind = 3); host replies with 0x04 JSON ACK
                if !self.sendFileFrameSync(subKind: 3, transferId: tid, payload: Data()) {
                    self.emitLocalTransferError(tid: tid, name: fileName, total: totalSize, sent: sentBytes, error: "发送完成确认失败")
                    break
                }
            }
        }
    }

    func pullRemoteFiles(fromEdgeDrag: Bool = false) {
        // Resolve local save destination: exact Finder window under drop cursor (when dragged out)
        // or frontmost open Finder window (from Control Center), falling back to Desktop.
        let localDir = resolveLocalPullDirectory(fromEdgeDrag: fromEdgeDrag)
        stateLock.lock()
        pullDestDir = localDir
        stateLock.unlock()
        fileSendQueue.async { [weak self] in
            _ = self?.sendFileFrameSync(subKind: 5, transferId: 0, payload: Data())
        }
    }

    private func resolveLocalPullDirectory(fromEdgeDrag: Bool) -> URL? {
        let fm = FileManager.default
        let ownPid = getpid()

        let finderPath: String? = {
            let query = { () -> String? in
                // When dragged out past Viewer window edge, hit-test which window sits under the
                // mouse release point: if dropped directly on Desktop -> save to Desktop; if
                // dropped onto a Finder window -> match THAT Finder window's folder path!
                var matchedFinderTitle: String?
                var hitFinderWindow = false
                if fromEdgeDrag {
                    let cocoaPt = NSEvent.mouseLocation
                    let primaryH = NSScreen.screens.first?.frame.height ?? 0
                    let cgPt = CGPoint(x: cocoaPt.x, y: primaryH - cocoaPt.y)
                    if let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] {
                        for info in list {
                            let layer = (info[kCGWindowLayer as String] as? Int) ?? 0
                            if layer != 0 { continue }
                            let pid = (info[kCGWindowOwnerPID as String] as? Int32) ?? 0
                            if pid == ownPid { continue }
                            guard let bDict = info[kCGWindowBounds as String] as? [String: Any],
                                  let rect = CGRect(dictionaryRepresentation: bDict as CFDictionary),
                                  rect.contains(cgPt) else { continue }
                            let owner = (info[kCGWindowOwnerName as String] as? String) ?? ""
                            if owner == "Finder" {
                                hitFinderWindow = true
                                matchedFinderTitle = (info[kCGWindowName as String] as? String) ?? ""
                            }
                            break
                        }
                        if !hitFinderWindow {
                            // Released on Desktop or non-Finder window -> save cleanly to Desktop
                            return nil
                        }
                    }
                }

                let sanitizedTitle = (matchedFinderTitle ?? "").unicodeScalars.filter { $0.value >= 0x20 && $0.value != 0x7F }
                let targetTitleEsc = String(String.UnicodeScalarView(sanitizedTitle))
                    .replacingOccurrences(of: "\\", with: "\\\\")
                    .replacingOccurrences(of: "\"", with: "\\\"")
                let src = """
                tell application "Finder"
                    if (count of Finder windows) > 0 then
                        set targetTitle to "\(targetTitleEsc)"
                        if targetTitle is not "" then
                            repeat with w in Finder windows
                                try
                                    if (collapsed of w is false) and ((name of w as text) is targetTitle) then
                                        return POSIX path of (target of w as alias)
                                    end if
                                end try
                            end repeat
                        end if
                        repeat with w in Finder windows
                            try
                                if collapsed of w is false then
                                    return POSIX path of (target of w as alias)
                                end if
                            end try
                        end repeat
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
            return Thread.isMainThread ? query() : DispatchQueue.main.sync(execute: query)
        }()
        if let p = finderPath {
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: p, isDirectory: &isDir), isDir.boolValue, fm.isWritableFile(atPath: p) {
                return URL(fileURLWithPath: p, isDirectory: true)
            }
        }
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

    private static func sanitizeDownloadSegment(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 255 else { return nil }
        if trimmed == "." || trimmed == ".." { return nil }
        let scalars = Array(trimmed.unicodeScalars)
        if scalars.count >= 2 &&
           ((scalars[0].value >= 65 && scalars[0].value <= 90) || (scalars[0].value >= 97 && scalars[0].value <= 122)) &&
           scalars[1] == ":" {
            return nil
        }
        let illegal: Set<Character> = ["<", ">", ":", "\"", "/", "\\", "|", "?", "*"]
        var cleaned = ""
        cleaned.reserveCapacity(trimmed.count)
        for ch in trimmed {
            if let ascii = ch.asciiValue, ascii < 0x20 || ascii == 0x7F { continue }
            cleaned.append(illegal.contains(ch) ? "_" : ch)
        }
        while cleaned.hasSuffix(".") || cleaned.hasSuffix(" ") { cleaned.removeLast() }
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
            var truncated = ""
            for ch in finalName {
                if truncated.utf8.count + String(ch).utf8.count > 200 { break }
                truncated.append(ch)
            }
            finalName = truncated
        }
        while finalName.hasSuffix(".") || finalName.hasSuffix(" ") { finalName.removeLast() }
        guard !finalName.isEmpty, finalName != ".", finalName != ".." else { return nil }
        return finalName
    }

    private static func sanitizeDownloadRelPath(_ raw: String) -> [String]? {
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
        for s in rawSegs {
            let str = String(s)
            if str.isEmpty || str == "." || str == ".." { return nil }
            guard let clean = sanitizeDownloadSegment(str) else { return nil }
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

    private func allocateUniqueLocalURL(dir: URL, sanitizedName: String) -> URL {
        let fm = FileManager.default
        let direct = dir.appendingPathComponent(sanitizedName, isDirectory: false)
        if !fm.fileExists(atPath: direct.path) { return direct }
        let ns = sanitizedName as NSString
        let ext = ns.pathExtension
        let stem = ext.isEmpty ? sanitizedName : ns.deletingPathExtension
        for idx in 1...999 {
            let candName = ext.isEmpty ? "\(stem) (\(idx))" : "\(stem) (\(idx)).\(ext)"
            let cand = dir.appendingPathComponent(candName, isDirectory: false)
            if !fm.fileExists(atPath: cand.path) { return cand }
        }
        return dir.appendingPathComponent("\(Int(Date().timeIntervalSince1970))_\(sanitizedName)", isDirectory: false)
    }

    private func cleanupActiveDownload() {
        stateLock.lock()
        let cur = activeDownload
        activeDownload = nil
        stateLock.unlock()
        if let cur = cur {
            try? cur.handle?.close()
            try? FileManager.default.removeItem(at: cur.tmpURL)
        }
    }

    private func handleIncomingDownloadFrame(_ data: Data) {
        guard !data.isEmpty else { return }
        let maxTotalBytes: UInt64 = 4 * 1024 * 1024 * 1024
        let tag = data[0]

        if tag == 5 {
            let msg = data.count > 1 ? (String(data: data.subdata(in: 1..<data.count), encoding: .utf8) ?? "远端未选中可传输的文件") : "远端未选中可传输的文件"
            onFileTransfer([
                "transferId": 0,
                "name": "拉取远端文件",
                "totalBytes": 0,
                "sentBytes": 0,
                "isUpload": false,
                "completed": true,
                "ok": false,
                "savedPath": "",
                "error": msg,
            ])
            return
        }
        guard data.count >= 5 else { return }
        let tid = UInt32(littleEndian: data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 1, as: UInt32.self) })

        if tag == 6 {
            // HOST_FILE_MKDIR: [0x06][tid:u32][utf8_relpath]
            guard data.count >= 6, data.count <= 490,
                  let rawRel = String(data: data.subdata(in: 5..<data.count), encoding: .utf8),
                  let segs = ZBMacLiveClient.sanitizeDownloadRelPath(rawRel) else { return }
            stateLock.lock()
            let savedDir = pullDestDir
            stateLock.unlock()
            guard let baseDir = savedDir ?? resolveLocalPullDirectory(fromEdgeDrag: false),
                  ZBMacLiveClient.ensureSafeSubdirectory(baseDir: baseDir, segments: segs) != nil else { return }
            let leaf = baseDir.lastPathComponent
            let dirLabel = (leaf.caseInsensitiveCompare("Desktop") == .orderedSame || leaf.isEmpty) ? "桌面" : leaf
            onFileTransfer([
                "transferId": Int(tid),
                "name": segs.joined(separator: "/"),
                "totalBytes": 0,
                "sentBytes": 0,
                "isUpload": false,
                "completed": true,
                "ok": true,
                "savedPath": "\(dirLabel)/\(segs.first ?? "")",
                "error": "",
            ])
            return
        }

        if tag == 1 {
            cleanupActiveDownload()
            guard data.count >= 14, data.count <= 525 else { return }
            let totalSize = UInt64(littleEndian: data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 5, as: UInt64.self) })
            guard totalSize <= maxTotalBytes,
                  let rawName = String(data: data.subdata(in: 13..<data.count), encoding: .utf8),
                  let segs = ZBMacLiveClient.sanitizeDownloadRelPath(rawName),
                  let fileLeaf = segs.last else { return }
            let relDisplay = segs.joined(separator: "/")
            stateLock.lock()
            let savedDir = pullDestDir
            stateLock.unlock()
            guard let baseDir = savedDir ?? resolveLocalPullDirectory(fromEdgeDrag: false) else { return }
            let parentSegs = segs.count > 1 ? Array(segs.dropLast()) : []
            guard let destDir = ZBMacLiveClient.ensureSafeSubdirectory(baseDir: baseDir, segments: parentSegs) else { return }
            let tmpName = ".zb_dl_\(getpid())_\(tid)_\(Int(Date().timeIntervalSince1970 * 1000)).zbpart"
            let tmpURL = destDir.appendingPathComponent(tmpName, isDirectory: false)
            let tmpFd = Darwin.open(tmpURL.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
            guard tmpFd >= 0 else { return }
            let fh = FileHandle(fileDescriptor: tmpFd, closeOnDealloc: true)
            let dl = IncomingDownloadState(
                transferId: tid,
                sanitizedName: fileLeaf,
                destDir: destDir,
                tmpURL: tmpURL,
                totalSize: totalSize,
                received: 0,
                handle: fh,
                lastReportTime: CFAbsoluteTimeGetCurrent()
            )
            stateLock.lock()
            activeDownload = dl
            stateLock.unlock()
            onFileTransfer([
                "transferId": Int(tid),
                "name": relDisplay,
                "totalBytes": Int64(totalSize),
                "sentBytes": 0,
                "isUpload": false,
                "completed": false,
                "ok": true,
                "savedPath": "",
                "error": "",
            ])
        } else if tag == 2 {
            stateLock.lock()
            guard var cur = activeDownload, cur.transferId == tid else {
                stateLock.unlock()
                return
            }
            let chunk = data.subdata(in: 5..<data.count)
            let nextTotal = cur.received &+ UInt64(chunk.count)
            if chunk.count > 65_536 || nextTotal < cur.received || nextTotal > cur.totalSize {
                activeDownload = nil
                stateLock.unlock()
                try? cur.handle?.close()
                try? FileManager.default.removeItem(at: cur.tmpURL)
                onFileTransfer([
                    "transferId": Int(tid),
                    "name": cur.sanitizedName,
                    "totalBytes": Int64(cur.totalSize),
                    "sentBytes": Int64(cur.received),
                    "isUpload": false,
                    "completed": true,
                    "ok": false,
                    "savedPath": "",
                    "error": "拉取文件大小异常",
                ])
                return
            }
            do {
                if !chunk.isEmpty {
                    try cur.handle?.write(contentsOf: chunk)
                }
                cur.received = nextTotal
                let now = CFAbsoluteTimeGetCurrent()
                let shouldEmit = (now - cur.lastReportTime >= 0.08) || (cur.received >= cur.totalSize)
                if shouldEmit { cur.lastReportTime = now }
                activeDownload = cur
                stateLock.unlock()
                if shouldEmit {
                    onFileTransfer([
                        "transferId": Int(tid),
                        "name": cur.sanitizedName,
                        "totalBytes": Int64(cur.totalSize),
                        "sentBytes": Int64(cur.received),
                        "isUpload": false,
                        "completed": false,
                        "ok": true,
                        "savedPath": "",
                        "error": "",
                    ])
                }
            } catch {
                activeDownload = nil
                stateLock.unlock()
                try? cur.handle?.close()
                try? FileManager.default.removeItem(at: cur.tmpURL)
                onFileTransfer([
                    "transferId": Int(tid),
                    "name": cur.sanitizedName,
                    "totalBytes": Int64(cur.totalSize),
                    "sentBytes": Int64(cur.received),
                    "isUpload": false,
                    "completed": true,
                    "ok": false,
                    "savedPath": "",
                    "error": "写入本地文件失败",
                ])
            }
        } else if tag == 3 {
            stateLock.lock()
            guard let cur = activeDownload, cur.transferId == tid else {
                stateLock.unlock()
                return
            }
            activeDownload = nil
            stateLock.unlock()
            var ok = false
            var savedPath = ""
            if cur.received == cur.totalSize {
                do {
                    try cur.handle?.synchronize()
                    try cur.handle?.close()
                    let dstURL = allocateUniqueLocalURL(dir: cur.destDir, sanitizedName: cur.sanitizedName)
                    if dstURL.deletingLastPathComponent().standardizedFileURL == cur.destDir.standardizedFileURL {
                        try FileManager.default.moveItem(at: cur.tmpURL, to: dstURL)
                        let leaf = cur.destDir.lastPathComponent
                        let dirLabel = (leaf.caseInsensitiveCompare("Desktop") == .orderedSame || leaf.isEmpty) ? "桌面" : leaf
                        savedPath = "\(dirLabel)/\(dstURL.lastPathComponent)"
                        ok = true
                    }
                } catch {
                    ok = false
                }
            }
            if !ok {
                try? cur.handle?.close()
                try? FileManager.default.removeItem(at: cur.tmpURL)
            }
            onFileTransfer([
                "transferId": Int(tid),
                "name": cur.sanitizedName,
                "totalBytes": Int64(cur.totalSize),
                "sentBytes": ok ? Int64(cur.totalSize) : Int64(cur.received),
                "isUpload": false,
                "completed": true,
                "ok": ok,
                "savedPath": savedPath,
                "error": ok ? "" : "保存拉取文件失败",
            ])
        } else if tag == 4 {
            cleanupActiveDownload()
            onFileTransfer([
                "transferId": Int(tid),
                "name": "远端文件",
                "totalBytes": 0,
                "sentBytes": 0,
                "isUpload": false,
                "completed": true,
                "ok": false,
                "savedPath": "",
                "error": "远端文件传输中断",
            ])
        }
    }

    private func emitLocalTransferError(tid: UInt32, name: String, total: Int64, sent: Int64, error: String) {
        stateLock.lock()
        transferMetaById.removeValue(forKey: tid)
        stateLock.unlock()
        onFileTransfer([
            "transferId": Int(tid),
            "name": name,
            "totalBytes": total,
            "sentBytes": sent,
            "isUpload": true,
            "completed": true,
            "ok": false,
            "savedPath": "",
            "error": error,
        ])
    }

    private func sendFileFrameSync(subKind: UInt8, transferId: UInt32, payload: Data) -> Bool {
        var ok = false
        sendQueue.sync {
            self.stateLock.lock()
            let s = self.fd
            let isStopped = self.stopped
            self.stateLock.unlock()
            guard s >= 0 && !isStopped else { return }

            var tidLe = transferId.littleEndian
            var lenLe = UInt32(payload.count).littleEndian
            var hdr = [UInt8](repeating: 0, count: 10)
            hdr[0] = 0x04
            hdr[1] = subKind
            withUnsafeBytes(of: &tidLe) { hdr.replaceSubrange(2..<6, with: $0) }
            withUnsafeBytes(of: &lenLe) { hdr.replaceSubrange(6..<10, with: $0) }

            let ok1 = self.writeAllDirect(sock: s, ptr: &hdr, count: 10)
            if !ok1 { return }
            if payload.isEmpty {
                ok = true
                return
            }
            ok = payload.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return false }
                return self.writeAllDirect(sock: s, ptr: base, count: payload.count)
            }
        }
        return ok
    }

    func stop() {
        closeInternal(reason: nil)
    }

    private func readLoop(sock: Int32) {
        var hdr = [UInt8](repeating: 0, count: 13)
        var payloadBuf = [UInt8]()
        while !isStopped() && readExact(sock: sock, &hdr, count: 13) {
            let ftype = hdr[0]
            let frameLen = Int(UInt32(littleEndian: hdr.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: 1, as: UInt32.self) }))
            let maxLen = (ftype == 0x06) ? (33 * 1024 * 1024) : (12 * 1024 * 1024)
            guard frameLen > 0 && frameLen <= maxLen else { break }
            if ftype == 0x06 {
                var clipBuf = [UInt8](repeating: 0, count: frameLen)
                guard readExact(sock: sock, &clipBuf, count: frameLen) else { break }
                handleIncomingClipboardFrame(Data(clipBuf))
                continue
            }
            if payloadBuf.count < frameLen {
                payloadBuf = [UInt8](repeating: 0, count: frameLen)
            }
            guard readExact(sock: sock, &payloadBuf, count: frameLen) else { break }

            if ftype == 0x07 {
                handleIncomingAudioDownFrame(Data(bytes: payloadBuf, count: frameLen))
                continue
            }

            if ftype == 0x04 {
                let rawPayload = Data(bytes: payloadBuf, count: frameLen)
                if frameLen > 0 && payloadBuf[0] == 0x7B {
                    // Host upload completion ACK JSON (never count toward FPS!)
                    if let obj = try? JSONSerialization.jsonObject(with: rawPayload) as? [String: Any] {
                        let tid = UInt32((obj["transferId"] as? NSNumber)?.uint32Value ?? 0)
                        let ok = (obj["ok"] as? Bool) ?? false
                        let savedPath = (obj["savedPath"] as? String) ?? ""
                        let errMsg = (obj["error"] as? String) ?? ""
                        stateLock.lock()
                        let meta = transferMetaById.removeValue(forKey: tid)
                        stateLock.unlock()
                        onFileTransfer([
                            "transferId": Int(tid),
                            "name": meta?.name ?? "文件",
                            "totalBytes": meta?.totalBytes ?? 0,
                            "sentBytes": ok ? (meta?.totalBytes ?? 0) : 0,
                            "isUpload": true,
                            "completed": true,
                            "ok": ok,
                            "savedPath": savedPath,
                            "error": errMsg,
                        ])
                    }
                } else {
                    // Reverse Host -> Client file download frame (never count toward FPS!)
                    handleIncomingDownloadFrame(rawPayload)
                }
                continue
            }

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
        if !isStopped() {
            closeInternal(reason: "远端连接已断开")
        }
    }

    private func isStopped() -> Bool {
        stateLock.lock()
        let v = stopped
        stateLock.unlock()
        return v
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

        // Enqueue directly on ioQueue (AVSampleBufferDisplayLayer is thread-safe),
        // eliminating 2-8ms AppKit main-thread RunLoop scheduling jitter per frame!
        if self.displayLayer.status == .failed {
            self.displayLayer.flush()
            self.sendInput(kind: 7, a: 0, b: 0) // Request immediate IDR recovery
        }
        self.displayLayer.enqueue(sample)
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

    private func readExact(sock: Int32, _ buf: inout [UInt8], count: Int) -> Bool {
        var offset = 0
        while offset < count {
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.recv(sock, base.advanced(by: offset), count - offset, 0)
            }
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func writeAllDirect(sock: Int32, ptr: UnsafeRawPointer, count: Int) -> Bool {
        var offset = 0
        while offset < count {
            let n = Darwin.send(sock, ptr.advanced(by: offset), count - offset, 0)
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func closeInternal(reason: String?) {
        stateLock.lock()
        if stopped {
            stateLock.unlock()
            return
        }
        stopped = true
        let s = fd
        fd = -1
        let timerToStop = clipTimer
        clipTimer = nil
        let dlToClean = activeDownload
        activeDownload = nil
        let oldMic = micCapturer
        micCapturer = nil
        let oldPlayer = audioPlayer
        audioPlayer = nil
        micEnabled = false
        stateLock.unlock()
        timerToStop?.cancel()
        oldMic?.stop()
        oldPlayer?.stop()
        if let cur = dlToClean {
            try? cur.handle?.close()
            try? FileManager.default.removeItem(at: cur.tmpURL)
        }
        if s >= 0 {
            Darwin.shutdown(s, SHUT_RDWR)
            Darwin.close(s)
        }
        if let r = reason {
            onClosed(r)
        }
    }
}
