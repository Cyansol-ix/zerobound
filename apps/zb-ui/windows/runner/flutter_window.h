#ifndef ZB_UI_WINDOWS_FLUTTER_WINDOW_H_
#define ZB_UI_WINDOWS_FLUTTER_WINDOW_H_

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>

#include "dcomp_video_host.h"

#ifdef _WIN32
#include <flutter/dart_project.h>
#include <flutter/flutter_view_controller.h>
#include <flutter/method_channel.h>
#include <flutter/standard_method_codec.h>
#include <windows.h>
#endif

namespace zerobound::win {

/// Exact 16-byte `ZbIpcHeader` + 8-byte `UiDetach` binary frame constants
/// matching `crates/zb-proto` and `crates/zb-ffi/src/imp/ipc_client.rs`.
inline constexpr uint16_t kZbIpcMagic = 0x5A42;
inline constexpr uint8_t kZbIpcVersion = 0x01;
inline constexpr uint16_t kZbIpcMsgUiDetach = 0x0020;
inline constexpr uint32_t kMaxUiDetachDeadlineMs = 1000;
inline constexpr const char* kNativeSurfaceChannel = "com.zerobound/native_surface";

/// Encodes the exact 24-byte little-endian `UiDetach` binary IPC frame
/// (`16B ZbIpcHeader + 8B UiDetachPayload(ui_pid, exit_deadline_ms)`).
std::array<uint8_t, 24> EncodeBinaryUiDetachFrame(
    uint32_t seq_id,
    uint32_t ui_pid,
    uint32_t exit_deadline_ms) noexcept;

/// Sends `UiDetach` to `\\.\pipe\zerobound-ipc-v1` (clamping `exit_deadline_ms <= 1000`)
/// and waits for the mandatory 24-byte binary ACK frame with a bounded timeout.
bool SendBinaryUiDetachOverNamedPipe(uint32_t exit_deadline_ms) noexcept;

/// Main Windows runner window combining DirectComposition video visual + transparent Flutter overlay.
class FlutterWindow {
 public:
#ifdef _WIN32
  explicit FlutterWindow(const flutter::DartProject& project);
#else
  FlutterWindow() = default;
#endif
  ~FlutterWindow();

  FlutterWindow(const FlutterWindow&) = delete;
  FlutterWindow& operator=(const FlutterWindow&) = delete;

#ifdef _WIN32
  bool Create(const wchar_t* title, int x, int y, int width, int height);
  void Destroy();
  HWND handle() const noexcept { return hwnd_; }
#endif

  bool has_active_stream() const noexcept { return has_active_stream_; }
  void set_active_stream(bool active) noexcept { has_active_stream_ = active; }
  bool relative_pointer_locked() const noexcept { return relative_pointer_locked_; }

 private:
#ifdef _WIN32
  static LRESULT CALLBACK WndProc(HWND hwnd, UINT message, WPARAM wparam, LPARAM lparam);
  LRESULT HandleMessage(UINT message, WPARAM wparam, LPARAM lparam);
  void RegisterSurfaceMethodChannel();
  void SetRelativePointerLock(bool enabled);
  void ArmFallbackExitWatchdog(uint32_t deadline_ms);
  void TerminateWithinBudget(uint32_t deadline_ms);

  flutter::DartProject project_;
  HWND hwnd_ = nullptr;
  std::unique_ptr<flutter::FlutterViewController> flutter_controller_;
  std::unique_ptr<flutter::MethodChannel<flutter::EncodableValue>> surface_channel_;
  std::atomic<bool> exit_initiated_{false};
  bool close_in_progress_ = false;
#endif

  DcompVideoHost video_host_;
  bool has_active_stream_ = false;
  bool relative_pointer_locked_ = false;
};

}  // namespace zerobound::win

#endif  // ZB_UI_WINDOWS_FLUTTER_WINDOW_H_
