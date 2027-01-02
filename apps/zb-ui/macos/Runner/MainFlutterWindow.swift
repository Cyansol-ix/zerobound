import Cocoa
import FlutterMacOS
import UniformTypeIdentifiers

/// Main macOS window hosting a two-layer zero-copy view hierarchy:
/// 1. Bottom layer: `ZBMetalVideoView` (`CAMetalLayer` bound directly to `zb-ffi` / Metal renderer).
/// 2. Top layer: Transparent `FlutterViewController` (`alpha = 0` background) for HUD & controls.
class MainFlutterWindow: NSWindow, NSWindowDelegate {
    private static let surfaceChannelName = "com.zerobound/native_surface"

    private let videoView = ZBMetalVideoView(frame: .zero)
    /// Strong reference preventing ARC from releasing `FlutterViewController` after swapping `contentView`.
    private var flutterViewController: FlutterViewController?
    private var surfaceChannel: FlutterMethodChannel?
    private var relativePointerLocked: Bool = false
    private var closeInProgress: Bool = false
    private(set) var hasActiveStreamSession: Bool = false

    override func awakeFromNib() {
        let controller = FlutterViewController()
        self.flutterViewController = controller
        let windowFrame = self.frame
        self.contentViewController = controller
        self.setFrame(windowFrame, display: true)

        configureTransparentOverlayHierarchy(flutterViewController: controller)
        registerSurfaceMethodChannel(flutterViewController: controller)
        RegisterGeneratedPlugins(registry: controller)

        self.delegate = self
        self.title = "ZeroBound"
        self.isOpaque = false
        self.backgroundColor = NSColor.clear

        super.awakeFromNib()
    }

    private func configureTransparentOverlayHierarchy(flutterViewController: FlutterViewController) {
        let flutterView = flutterViewController.view
        flutterView.wantsLayer = true
        flutterView.layer?.isOpaque = false
        flutterView.layer?.backgroundColor = NSColor.clear.cgColor

        let rootContainer = NSView(frame: flutterView.bounds)
        rootContainer.autoresizingMask = [.width, .height]
        rootContainer.wantsLayer = true
        rootContainer.layer?.backgroundColor = NSColor.black.cgColor

        videoView.frame = rootContainer.bounds
        videoView.autoresizingMask = [.width, .height]

        flutterView.frame = rootContainer.bounds
        flutterView.autoresizingMask = [.width, .height]

        rootContainer.addSubview(videoView)
        rootContainer.addSubview(flutterView, positioned: .above, relativeTo: videoView)
        self.contentView = rootContainer
    }

    private func registerSurfaceMethodChannel(flutterViewController: FlutterViewController) {
        let channel = FlutterMethodChannel(
            name: MainFlutterWindow.surfaceChannelName,
            binaryMessenger: flutterViewController.engine.binaryMessenger
        )
        channel.setMethodCallHandler { [weak self] call, result in
            guard let self = self else {
                result(FlutterError(code: "DEALLOCATED", message: "Window released", details: nil))
                return
            }
            self.handleSurfaceMethodCall(call, result: result)
        }
        self.surfaceChannel = channel
    }

    private func handleSurfaceMethodCall(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
        let args = call.arguments as? [String: Any] ?? [:]
        switch call.method {
        case "getNativeSurfaceHandle":
            result(NSNumber(value: videoView.rawMetalLayerAddress))

        case "attachNativeSurface":
            let runtimeAddr = (args["runtimeAddr"] as? NSNumber)?.uintValue ?? 0
            let sessionId = (args["sessionId"] as? NSNumber)?.uint64Value ?? 0
            let status = videoView.attachToSession(runtimeAddr: runtimeAddr, sessionId: sessionId)
            hasActiveStreamSession = (status == 0)
            result(NSNumber(value: status))

        case "detachNativeSurface":
            let status = videoView.detachFromSession()
            hasActiveStreamSession = false
            setRelativePointerLock(enabled: false)
            result(NSNumber(value: status))

        case "setStreamActive":
            hasActiveStreamSession = (args["active"] as? Bool) ?? false
            result(nil)

        case "resizeSurface":
            videoView.updateDrawableGeometry()
            result(nil)

        case "configureHighRefresh":
            let targetFps = (args["targetFps"] as? NSNumber)?.intValue ?? 120
            let vrrLowLatency = (args["vrrLowLatency"] as? Bool) ?? true
            videoView.configureHighRefresh(targetFps: targetFps, vrrLowLatency: vrrLowLatency)
            result(nil)

        case "pickPrivacyImage":
            DispatchQueue.main.async {
                let panel = NSOpenPanel()
                panel.title = "选择隐私屏保图片"
                panel.canChooseFiles = true
                panel.canChooseDirectories = false
                panel.allowsMultipleSelection = false
                if #available(macOS 11.0, *) {
                    var types: [UTType] = [.png, .jpeg, .bmp]
                    if let webp = UTType("org.webmproject.webp") {
                        types.append(webp)
                    }
                    panel.allowedContentTypes = types
                } else {
                    panel.allowedFileTypes = ["png", "jpg", "jpeg", "bmp", "webp"]
                }
                let resp = panel.runModal()
                if resp == .OK, let url = panel.url {
                    result(url.path)
                } else {
                    result(nil)
                }
            }

        case "setRelativePointerLock":
            let enabled = (args["enabled"] as? Bool) ?? false
            setRelativePointerLock(enabled: enabled)
            result(nil)

        case "requestImmediateExit":
            let deadlineMs = (args["exitDeadlineMs"] as? NSNumber)?.uint32Value ?? 1000
            setRelativePointerLock(enabled: false)
            _ = videoView.detachFromSession()
            hasActiveStreamSession = false
            result(nil)
            if let appDelegate = NSApp.delegate as? AppDelegate {
                appDelegate.detachAndTerminateWithinBudget(deadlineMs: min(deadlineMs, 1000))
            } else {
                Darwin.exit(0)
            }

        default:
            result(FlutterMethodNotImplemented)
        }
    }

    private func setRelativePointerLock(enabled: Bool) {
        guard relativePointerLocked != enabled else { return }
        relativePointerLocked = enabled
        CGAssociateMouseAndMouseCursorPosition(boolean_t(enabled ? 0 : 1))
        if enabled {
            NSCursor.hide()
        } else {
            NSCursor.unhide()
        }
    }

    // MARK: - NSWindowDelegate

    func windowDidResize(_ notification: Notification) {
        videoView.updateDrawableGeometry()
    }

    func windowDidChangeBackingProperties(_ notification: Notification) {
        videoView.updateDrawableGeometry()
    }

    func windowDidResignKey(_ notification: Notification) {
        if relativePointerLocked {
            setRelativePointerLock(enabled: false)
        }
        // Unconditionally flush pressed keys on focus loss during any active stream (AGENTS.md §4.5).
        if hasActiveStreamSession {
            surfaceChannel?.invokeMethod("onFocusLostReleaseKeys", arguments: nil)
        }
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if closeInProgress {
            return false
        }
        closeInProgress = true

        if relativePointerLocked {
            setRelativePointerLock(enabled: false)
        }

        if !hasActiveStreamSession {
            // Idle close (AGENTS.md §1.3): detach immediately and exit(0) <= 1000 ms.
            _ = videoView.detachFromSession()
            if let appDelegate = NSApp.delegate as? AppDelegate {
                appDelegate.detachAndTerminateWithinBudget(deadlineMs: 1000)
                return false
            }
            Darwin.exit(0)
        }

        // Active stream close (AGENTS.md §4.5): let Dart complete disconnect() + releaseAllKeys()
        // before calling `requestImmediateExit`, protected by a bounded 1000 ms fallback watchdog.
        surfaceChannel?.invokeMethod("onWindowClosing", arguments: nil)
        if let appDelegate = NSApp.delegate as? AppDelegate {
            appDelegate.armFallbackTermination(deadlineMs: 1000)
        }
        return false
    }
}
