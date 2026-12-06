#include "dcomp_video_host.h"

#include <algorithm>

namespace zerobound::win {

DcompVideoHost::~DcompVideoHost() {
  Shutdown();
}

#ifdef _WIN32
bool DcompVideoHost::Initialize(
    HWND hwnd,
    uint32_t initial_width,
    uint32_t initial_height,
    float dpi_scale) {
  if (hwnd == nullptr) {
    return false;
  }
  hwnd_ = hwnd;
  metrics_.width_px = std::max<uint32_t>(1, initial_width);
  metrics_.height_px = std::max<uint32_t>(1, initial_height);
  metrics_.dpi_scale = std::max(0.5f, dpi_scale);

  constexpr UINT creation_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
  const D3D_FEATURE_LEVEL feature_levels[] = {
      D3D_FEATURE_LEVEL_11_1,
      D3D_FEATURE_LEVEL_11_0,
  };
  D3D_FEATURE_LEVEL actual_level = D3D_FEATURE_LEVEL_11_0;

  HRESULT hr = D3D11CreateDevice(
      nullptr,
      D3D_DRIVER_TYPE_HARDWARE,
      nullptr,
      creation_flags,
      feature_levels,
      static_cast<UINT>(sizeof(feature_levels) / sizeof(feature_levels[0])),
      D3D11_SDK_VERSION,
      &d3d_device_,
      &actual_level,
      nullptr);
  if (FAILED(hr)) {
    return false;
  }

  hr = d3d_device_.As(&dxgi_device_);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = DCompositionCreateDevice(dxgi_device_.Get(), IID_PPV_ARGS(&dcomp_device_));
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_device_->CreateTargetForHwnd(hwnd_, TRUE, &dcomp_target_);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_device_->CreateVisual(&root_visual_);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_device_->CreateVisual(&video_visual_);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_device_->CreateVisual(&overlay_visual_);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  // Video visual sits at the bottom; transparent Flutter overlay visual sits above it.
  hr = root_visual_->AddVisual(video_visual_.Get(), FALSE, nullptr);
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = root_visual_->AddVisual(overlay_visual_.Get(), TRUE, video_visual_.Get());
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_target_->SetRoot(root_visual_.Get());
  if (FAILED(hr)) {
    Shutdown();
    return false;
  }

  hr = dcomp_device_->Commit();
  return SUCCEEDED(hr);
}

bool DcompVideoHost::AttachOverlayVisual(IUnknown* flutter_surface_or_swapchain) {
  if (!dcomp_device_ || !overlay_visual_ || flutter_surface_or_swapchain == nullptr) {
    return false;
  }
  HRESULT hr = overlay_visual_->SetContent(flutter_surface_or_swapchain);
  if (FAILED(hr)) {
    return false;
  }
  return SUCCEEDED(dcomp_device_->Commit());
}

void* DcompVideoHost::NativeVideoVisualHandle() const noexcept {
  if (video_visual_) {
    return static_cast<void*>(video_visual_.Get());
  }
  return static_cast<void*>(hwnd_);
}
#endif

uintptr_t DcompVideoHost::NativeHandleAddress() const noexcept {
#ifdef _WIN32
  return reinterpret_cast<uintptr_t>(NativeVideoVisualHandle());
#else
  return reinterpret_cast<uintptr_t>(this);
#endif
}

int32_t DcompVideoHost::AttachToFfiSession(uintptr_t runtime_addr, uint64_t session_id) {
  if (runtime_addr == 0 || session_id == 0) {
    return -1;
  }
#ifdef _WIN32
  void* native_handle = NativeVideoVisualHandle();
  if (native_handle == nullptr) {
    return -3;
  }
  auto* runtime_ptr = reinterpret_cast<ZbFfiRuntimeHandle*>(runtime_addr);
  const int32_t status = zb_ffi_attach_native_window(runtime_ptr, session_id, native_handle);
  if (status == 0) {
    bound_runtime_addr_ = runtime_addr;
    metrics_.bound_session_id = session_id;
    metrics_.surface_attached = true;
    if (dcomp_device_) {
      dcomp_device_->Commit();
    }
  }
  return status;
#else
  bound_runtime_addr_ = runtime_addr;
  metrics_.bound_session_id = session_id;
  metrics_.surface_attached = false;
  return -3;
#endif
}

int32_t DcompVideoHost::DetachFromFfiSession() {
  if (!metrics_.surface_attached || bound_runtime_addr_ == 0 || metrics_.bound_session_id == 0) {
    bound_runtime_addr_ = 0;
    metrics_.bound_session_id = 0;
    metrics_.surface_attached = false;
    return 0;
  }
#ifdef _WIN32
  auto* runtime_ptr = reinterpret_cast<ZbFfiRuntimeHandle*>(bound_runtime_addr_);
  const int32_t status = zb_ffi_detach_native_window(runtime_ptr, metrics_.bound_session_id);
  bound_runtime_addr_ = 0;
  metrics_.bound_session_id = 0;
  metrics_.surface_attached = false;
  if (video_visual_) {
    video_visual_->SetContent(nullptr);
  }
  if (dcomp_device_) {
    dcomp_device_->Commit();
  }
  return status;
#else
  bound_runtime_addr_ = 0;
  metrics_.bound_session_id = 0;
  metrics_.surface_attached = false;
  return 0;
#endif
}

void DcompVideoHost::Resize(uint32_t width_px, uint32_t height_px, float dpi_scale) {
  metrics_.width_px = std::max<uint32_t>(1, width_px);
  metrics_.height_px = std::max<uint32_t>(1, height_px);
  metrics_.dpi_scale = std::max(0.5f, dpi_scale);
#ifdef _WIN32
  if (video_visual_ && dcomp_device_) {
    D2D_RECT_F clip_rect{
        0.0f,
        0.0f,
        static_cast<float>(metrics_.width_px),
        static_cast<float>(metrics_.height_px),
    };
    video_visual_->SetClip(clip_rect);
    dcomp_device_->Commit();
  }
#endif
}

void DcompVideoHost::Shutdown() {
  (void)DetachFromFfiSession();
#ifdef _WIN32
  if (overlay_visual_) {
    overlay_visual_->SetContent(nullptr);
    overlay_visual_.Reset();
  }
  if (video_visual_) {
    video_visual_->SetContent(nullptr);
    video_visual_.Reset();
  }
  root_visual_.Reset();
  dcomp_target_.Reset();
  if (dcomp_device_) {
    dcomp_device_->Commit();
    dcomp_device_.Reset();
  }
  dxgi_device_.Reset();
  d3d_device_.Reset();
  hwnd_ = nullptr;
#endif
}

}  // namespace zerobound::win
