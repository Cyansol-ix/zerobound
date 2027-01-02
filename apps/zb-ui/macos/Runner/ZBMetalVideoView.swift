import Cocoa
import Metal
import QuartzCore

/// Zero-copy native macOS video host view backed directly by a `CAMetalLayer`.
///
/// The decoded `CVPixelBuffer` (`IOSurface`) is rendered directly into this layer via
/// `CVMetalTextureCacheCreateTextureFromImage` in `native/macos`. Flutter never receives
/// pixel buffers; it renders purely as a transparent (`alpha = 0`) overlay above this view.
final class ZBMetalVideoView: NSView {
    private let metalLayer: CAMetalLayer
    private var attachedRuntimePtr: UnsafeMutableRawPointer?
    private var attachedSessionId: UInt64 = 0
    private var isSurfaceBound: Bool = false

    override init(frame frameRect: NSRect) {
        self.metalLayer = CAMetalLayer()
        super.init(frame: frameRect)
        configureMetalLayer()
    }

    required init?(coder: NSCoder) {
        self.metalLayer = CAMetalLayer()
        super.init(coder: coder)
        configureMetalLayer()
    }

    override func makeBackingLayer() -> CALayer {
        return metalLayer
    }

    private func configureMetalLayer() {
        wantsLayer = true
        layerContentsRedrawPolicy = .duringViewResize

        metalLayer.device = MTLCreateSystemDefaultDevice()
        metalLayer.pixelFormat = .bgra8Unorm
        metalLayer.framebufferOnly = true
        metalLayer.maximumDrawableCount = 3
        // Mandatory low-latency presentation settings per AGENTS.md §1.2:
        // disable CoreAnimation transaction synchronization and align with ProMotion 120Hz VSync.
        metalLayer.presentsWithTransaction = false
        metalLayer.displaySyncEnabled = true
        metalLayer.backgroundColor = NSColor.black.cgColor
        metalLayer.contentsScale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2.0

        self.layer = metalLayer
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        updateDrawableGeometry()
    }

    override func layout() {
        super.layout()
        updateDrawableGeometry()
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        updateDrawableGeometry()
    }

    /// Dynamically tunes `CAMetalLayer.displaySyncEnabled` for ProMotion (120Hz) and external
    /// 144Hz/240Hz VRR panels: aligns with VSync when panel refresh >= targetFps, and unlocks
    /// immediate presentation when low-latency VRR is enabled above the panel's ProMotion cap.
    func configureHighRefresh(targetFps: Int, vrrLowLatency: Bool) {
        let clampedFps = max(15, min(240, targetFps))
        var panelMaxHz = 120
        if #available(macOS 12.0, *) {
            if let screenHz = window?.screen?.maximumFramesPerSecond, screenHz > 0 {
                panelMaxHz = screenHz
            } else if let mainHz = NSScreen.main?.maximumFramesPerSecond, mainHz > 0 {
                panelMaxHz = mainHz
            }
        }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        metalLayer.presentsWithTransaction = false
        metalLayer.displaySyncEnabled = !(vrrLowLatency && clampedFps > panelMaxHz)
        CATransaction.commit()
    }

    /// Synchronizes `CAMetalLayer.drawableSize` with backing pixel dimensions for crisp HiDPI rendering.
    func updateDrawableGeometry() {
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2.0
        metalLayer.contentsScale = scale
        let widthPx = max(1.0, bounds.width * scale)
        let heightPx = max(1.0, bounds.height * scale)
        metalLayer.drawableSize = CGSize(width: widthPx, height: heightPx)
    }

    /// Exposes the raw `CAMetalLayer*` address for zero-copy attachment into `zb-ffi`.
    var rawMetalLayerAddress: UInt {
        let ptr = Unmanaged.passUnretained(metalLayer).toOpaque()
        return UInt(bitPattern: ptr)
    }

    /// Attaches the underlying `CAMetalLayer*` directly to `zb-ffi` via `zb_ffi_attach_native_window`.
    @discardableResult
    func attachToSession(runtimeAddr: UInt, sessionId: UInt64) -> Int32 {
        guard runtimeAddr != 0, sessionId != 0 else {
            return -1
        }
        guard let runtimePtr = UnsafeMutableRawPointer(bitPattern: runtimeAddr) else {
            return -1
        }
        updateDrawableGeometry()
        let layerPtr = Unmanaged.passUnretained(metalLayer).toOpaque()
        let typedRuntime = runtimePtr.assumingMemoryBound(to: ZbFfiRuntimeHandle.self)
        let status = zb_ffi_attach_native_window(typedRuntime, sessionId, layerPtr)
        if status == 0 {
            attachedRuntimePtr = runtimePtr
            attachedSessionId = sessionId
            isSurfaceBound = true
            isHidden = false
        }
        return status
    }

    /// Detaches the `CAMetalLayer*` from `zb-ffi` so decoder/renderer resources are reclaimed cleanly.
    @discardableResult
    func detachFromSession() -> Int32 {
        guard isSurfaceBound, let runtimePtr = attachedRuntimePtr, attachedSessionId != 0 else {
            isSurfaceBound = false
            attachedRuntimePtr = nil
            attachedSessionId = 0
            return 0
        }
        let typedRuntime = runtimePtr.assumingMemoryBound(to: ZbFfiRuntimeHandle.self)
        let status = zb_ffi_detach_native_window(typedRuntime, attachedSessionId)
        isSurfaceBound = false
        attachedRuntimePtr = nil
        attachedSessionId = 0
        return status
    }

    deinit {
        _ = detachFromSession()
    }
}
