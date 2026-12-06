#ifndef ZB_UI_WINDOWS_DCOMP_VIDEO_HOST_H_
#define ZB_UI_WINDOWS_DCOMP_VIDEO_HOST_H_

#include <cstdint>

#ifdef _WIN32
#include <d3d11.h>
#include <dcomp.h>
#include <dxgi1_4.h>
#include <windows.h>
#include <wrl/client.h>
#endif

extern "C" {
struct ZbFfiRuntimeHandle;
int32_t zb_ffi_attach_native_window(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id,
    void* native_handle);
int32_t zb_ffi_detach_native_window(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id);
}

namespace zerobound::win {

/// Portable geometry and lifecycle snapshot for the DirectComposition dual-visual surface host.
struct SurfaceViewportMetrics {
  uint32_t width_px = 0;
  uint32_t height_px = 0;
  float dpi_scale = 1.0f;
  bool surface_attached = false;
  uint64_t bound_session_id = 0;
};

/// DirectComposition dual-visual host:
///   Root Visual
///     ├── video_visual_   (bottom z-order: native DXGI FLIP_DISCARD | ALLOW_TEARING swap chain)
///     └── overlay_visual_ (top z-order: transparent alpha=0 Flutter Impeller HUD overlay)
///
/// Video frames stay strictly in GPU VRAM and never pass through CPU memory or Flutter textures.
class DcompVideoHost {
 public:
  DcompVideoHost() = default;
  ~DcompVideoHost();

  DcompVideoHost(const DcompVideoHost&) = delete;
  DcompVideoHost& operator=(const DcompVideoHost&) = delete;

#ifdef _WIN32
  /// Initializes the D3D11/DXGI device and DirectComposition visual tree bound to `hwnd`.
  bool Initialize(HWND hwnd, uint32_t initial_width, uint32_t initial_height, float dpi_scale);

  /// Binds the top-level transparent Flutter visual above the bottom video visual.
  bool AttachOverlayVisual(IUnknown* flutter_surface_or_swapchain);

  /// Returns the bottom video visual pointer (`IDCompositionVisual*`) or `HWND` for `zb-ffi`.
  void* NativeVideoVisualHandle() const noexcept;
#endif

  /// Binds the underlying native video surface handle to `zb-ffi` via `zb_ffi_attach_native_window`.
  int32_t AttachToFfiSession(uintptr_t runtime_addr, uint64_t session_id);

  /// Detaches the video surface from `zb-ffi` and commits an empty visual tree update.
  int32_t DetachFromFfiSession();

  /// Updates the DirectComposition viewport scale/clip rect upon `WM_SIZE` or DPI change.
  void Resize(uint32_t width_px, uint32_t height_px, float dpi_scale);

  /// Releases DirectComposition and D3D11 references cleanly.
  void Shutdown();

  SurfaceViewportMetrics metrics() const noexcept { return metrics_; }
  uintptr_t NativeHandleAddress() const noexcept;

 private:
  SurfaceViewportMetrics metrics_{};
  uintptr_t bound_runtime_addr_ = 0;

#ifdef _WIN32
  HWND hwnd_ = nullptr;
  Microsoft::WRL::ComPtr<ID3D11Device> d3d_device_;
  Microsoft::WRL::ComPtr<IDXGIDevice> dxgi_device_;
  Microsoft::WRL::ComPtr<IDCompositionDevice> dcomp_device_;
  Microsoft::WRL::ComPtr<IDCompositionTarget> dcomp_target_;
  Microsoft::WRL::ComPtr<IDCompositionVisual> root_visual_;
  Microsoft::WRL::ComPtr<IDCompositionVisual> video_visual_;
  Microsoft::WRL::ComPtr<IDCompositionVisual> overlay_visual_;
#endif
};

}  // namespace zerobound::win

#endif  // ZB_UI_WINDOWS_DCOMP_VIDEO_HOST_H_
