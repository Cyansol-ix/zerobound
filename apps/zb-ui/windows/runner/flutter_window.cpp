#include "flutter_window.h"

#include <algorithm>
#include <cstring>

#ifdef _WIN32
#include <dwmapi.h>
#include <thread>
#endif

namespace zerobound::win {

namespace {

constexpr void WriteU16Le(std::array<uint8_t, 24>& buf, size_t offset, uint16_t val) noexcept {
  buf[offset] = static_cast<uint8_t>(val & 0xFFu);
  buf[offset + 1] = static_cast<uint8_t>((val >> 8u) & 0xFFu);
}

constexpr void WriteU32Le(std::array<uint8_t, 24>& buf, size_t offset, uint32_t val) noexcept {
  buf[offset] = static_cast<uint8_t>(val & 0xFFu);
  buf[offset + 1] = static_cast<uint8_t>((val >> 8u) & 0xFFu);
  buf[offset + 2] = static_cast<uint8_t>((val >> 16u) & 0xFFu);
  buf[offset + 3] = static_cast<uint8_t>((val >> 24u) & 0xFFu);
}

}  // namespace

std::array<uint8_t, 24> EncodeBinaryUiDetachFrame(
    uint32_t seq_id,
    uint32_t ui_pid,
    uint32_t exit_deadline_ms) noexcept {
  std::array<uint8_t, 24> frame{};
  const uint32_t clamped_deadline = std::clamp<uint32_t>(exit_deadline_ms, 100u, kMaxUiDetachDeadlineMs);

  // 16-byte ZbIpcHeader (little-endian).
  WriteU16Le(frame, 0, kZbIpcMagic);
  frame[2] = kZbIpcVersion;
  frame[3] = 0u;
  WriteU16Le(frame, 4, kZbIpcMsgUiDetach);
  WriteU16Le(frame, 6, 0u);
  WriteU32Le(frame, 8, seq_id);
  WriteU32Le(frame, 12, 8u);

  // 8-byte UiDetachPayload: ui_pid (u32 LE) + exit_deadline_ms (u32 LE).
  WriteU32Le(frame, 16, ui_pid);
  WriteU32Le(frame, 20, clamped_deadline);
  return frame;
}

bool SendBinaryUiDetachOverNamedPipe(uint32_t exit_deadline_ms) noexcept {
#ifdef _WIN32
  constexpr wchar_t kPipeName[] = L"\\\\.\\pipe\\zerobound-ipc-v1";
  if (!WaitNamedPipeW(kPipeName, 200)) {
    return false;
  }
  HANDLE pipe = CreateFileW(
      kPipeName,
      GENERIC_READ | GENERIC_WRITE,
      0,
      nullptr,
      OPEN_EXISTING,
      FILE_ATTRIBUTE_NORMAL,
      nullptr);
  if (pipe == INVALID_HANDLE_VALUE) {
    return false;
  }

  const auto frame = EncodeBinaryUiDetachFrame(1u, GetCurrentProcessId(), exit_deadline_ms);
  DWORD bytes_written = 0;
  const BOOL wrote_ok = WriteFile(
      pipe,
      frame.data(),
      static_cast<DWORD>(frame.size()),
      &bytes_written,
      nullptr);

  bool ack_ok = false;
  if (wrote_ok && bytes_written == frame.size()) {
    FlushFileBuffers(pipe);
    std::array<uint8_t, 24> ack_buf{};
    DWORD bytes_read = 0;
    const BOOL read_ok = ReadFile(
        pipe,
        ack_buf.data(),
        static_cast<DWORD>(ack_buf.size()),
        &bytes_read,
        nullptr);
    if (read_ok && bytes_read == ack_buf.size()) {
      const uint16_t magic = static_cast<uint16_t>(ack_buf[0] | (ack_buf[1] << 8u));
      const uint16_t msg_type = static_cast<uint16_t>(ack_buf[4] | (ack_buf[5] << 8u));
      ack_ok = (magic == kZbIpcMagic && ack_buf[2] == kZbIpcVersion && msg_type == kZbIpcMsgUiDetach);
    }
  }

  CloseHandle(pipe);
  return ack_ok;
#else
  (void)exit_deadline_ms;
  return false;
#endif
}

#ifdef _WIN32
FlutterWindow::FlutterWindow(const flutter::DartProject& project)
    : project_(project) {}
#endif

FlutterWindow::~FlutterWindow() {
  video_host_.Shutdown();
#ifdef _WIN32
  Destroy();
#endif
}

#ifdef _WIN32
bool FlutterWindow::Create(const wchar_t* title, int x, int y, int width, int height) {
  constexpr wchar_t kWindowClass[] = L"ZeroBoundMainWindow";
  WNDCLASSEXW wc{};
  wc.cbSize = sizeof(WNDCLASSEXW);
  wc.style = CS_HREDRAW | CS_VREDRAW;
  wc.lpfnWndProc = FlutterWindow::WndProc;
  wc.hInstance = GetModuleHandleW(nullptr);
  wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
  wc.lpszClassName = kWindowClass;
  RegisterClassExW(&wc);

  hwnd_ = CreateWindowExW(
      WS_EX_NOREDIRECTIONBITMAP,
      kWindowClass,
      title,
      WS_OVERLAPPEDWINDOW | WS_VISIBLE,
      x,
      y,
      width,
      height,
      nullptr,
      nullptr,
      wc.hInstance,
      this);
  if (hwnd_ == nullptr) {
    return false;
  }

  // Enable transparent DWM frame composition so top Flutter visual blends with alpha = 0.
  const MARGINS margins{-1, -1, -1, -1};
  DwmExtendFrameIntoClientArea(hwnd_, &margins);

  RECT client_rect{};
  GetClientRect(hwnd_, &client_rect);
  const uint32_t client_w = static_cast<uint32_t>(std::max<LONG>(1, client_rect.right - client_rect.left));
  const uint32_t client_h = static_cast<uint32_t>(std::max<LONG>(1, client_rect.bottom - client_rect.top));
  const float dpi_scale = static_cast<float>(GetDpiForWindow(hwnd_)) / 96.0f;

  if (!video_host_.Initialize(hwnd_, client_w, client_h, dpi_scale)) {
    return false;
  }

  flutter_controller_ = std::make_unique<flutter::FlutterViewController>(
      static_cast<int>(client_w),
      static_cast<int>(client_h),
      project_);
  if (!flutter_controller_->engine() || !flutter_controller_->view()) {
    return false;
  }

  HWND flutter_hwnd = flutter_controller_->view()->GetNativeWindow();
  SetParent(flutter_hwnd, hwnd_);
  SetWindowPos(
      flutter_hwnd,
      HWND_TOP,
      0,
      0,
      static_cast<int>(client_w),
      static_cast<int>(client_h),
      SWP_SHOWWINDOW | SWP_NOACTIVATE);

  RegisterSurfaceMethodChannel();
  ShowWindow(hwnd_, SW_SHOWNORMAL);
  UpdateWindow(hwnd_);
  return true;
}

void FlutterWindow::Destroy() {
  SetRelativePointerLock(false);
  video_host_.Shutdown();
  surface_channel_.reset();
  flutter_controller_.reset();
  if (hwnd_ != nullptr) {
    DestroyWindow(hwnd_);
    hwnd_ = nullptr;
  }
}

void FlutterWindow::RegisterSurfaceMethodChannel() {
  surface_channel_ = std::make_unique<flutter::MethodChannel<flutter::EncodableValue>>(
      flutter_controller_->engine()->messenger(),
      kNativeSurfaceChannel,
      &flutter::StandardMethodCodec::GetInstance());

  surface_channel_->SetMethodCallHandler(
      [this](const flutter::MethodCall<flutter::EncodableValue>& call,
             std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>> result) {
        const auto* args = std::get_if<flutter::EncodableMap>(call.arguments());

        if (call.method_name() == "getNativeSurfaceHandle") {
          result->Success(flutter::EncodableValue(static_cast<int64_t>(video_host_.NativeHandleAddress())));
          return;
        }

        if (call.method_name() == "attachNativeSurface") {
          uintptr_t runtime_addr = 0;
          uint64_t session_id = 0;
          if (args != nullptr) {
            if (auto it = args->find(flutter::EncodableValue("runtimeAddr")); it != args->end()) {
              runtime_addr = static_cast<uintptr_t>(it->second.LongValue());
            }
            if (auto it = args->find(flutter::EncodableValue("sessionId")); it != args->end()) {
              session_id = static_cast<uint64_t>(it->second.LongValue());
            }
          }
          const int32_t status = video_host_.AttachToFfiSession(runtime_addr, session_id);
          has_active_stream_ = (status == 0);
          result->Success(flutter::EncodableValue(status));
          return;
        }

        if (call.method_name() == "detachNativeSurface") {
          const int32_t status = video_host_.DetachFromFfiSession();
          has_active_stream_ = false;
          SetRelativePointerLock(false);
          result->Success(flutter::EncodableValue(status));
          return;
        }

        if (call.method_name() == "setStreamActive") {
          if (args != nullptr) {
            if (auto it = args->find(flutter::EncodableValue("active")); it != args->end()) {
              if (const auto* active = std::get_if<bool>(&it->second)) {
                has_active_stream_ = *active;
              }
            }
          }
          result->Success();
          return;
        }

        if (call.method_name() == "resizeSurface") {
          RECT rc{};
          GetClientRect(hwnd_, &rc);
          const uint32_t w = static_cast<uint32_t>(std::max<LONG>(1, rc.right - rc.left));
          const uint32_t h = static_cast<uint32_t>(std::max<LONG>(1, rc.bottom - rc.top));
          const float scale = static_cast<float>(GetDpiForWindow(hwnd_)) / 96.0f;
          video_host_.Resize(w, h, scale);
          result->Success();
          return;
        }

        if (call.method_name() == "setRelativePointerLock") {
          bool enabled = false;
          if (args != nullptr) {
            if (auto it = args->find(flutter::EncodableValue("enabled")); it != args->end()) {
              if (const auto* val = std::get_if<bool>(&it->second)) {
                enabled = *val;
              }
            }
          }
          SetRelativePointerLock(enabled);
          result->Success();
          return;
        }

        if (call.method_name() == "requestImmediateExit") {
          uint32_t deadline_ms = kMaxUiDetachDeadlineMs;
          if (args != nullptr) {
            if (auto it = args->find(flutter::EncodableValue("exitDeadlineMs")); it != args->end()) {
              deadline_ms = static_cast<uint32_t>(it->second.LongValue());
            }
          }
          result->Success();
          TerminateWithinBudget(deadline_ms);
          return;
        }

        result->NotImplemented();
      });
}

void FlutterWindow::SetRelativePointerLock(bool enabled) {
  if (relative_pointer_locked_ == enabled) {
    return;
  }
  relative_pointer_locked_ = enabled;

  RAWINPUTDEVICE rid{};
  rid.usUsagePage = 0x01;  // HID Generic Desktop Controls
  rid.usUsage = 0x02;      // Mouse
  rid.dwFlags = enabled ? RIDEV_INPUTSINK : RIDEV_REMOVE;
  rid.hwndTarget = enabled ? hwnd_ : nullptr;
  RegisterRawInputDevices(&rid, 1, sizeof(rid));

  if (enabled && hwnd_ != nullptr) {
    RECT rc{};
    GetClientRect(hwnd_, &rc);
    POINT tl{rc.left, rc.top};
    POINT br{rc.right, rc.bottom};
    ClientToScreen(hwnd_, &tl);
    ClientToScreen(hwnd_, &br);
    RECT clip{tl.x, tl.y, br.x, br.y};
    ClipCursor(&clip);
    ShowCursor(FALSE);
  } else {
    ClipCursor(nullptr);
    ShowCursor(TRUE);
  }
}

void FlutterWindow::ArmFallbackExitWatchdog(uint32_t deadline_ms) {
  const uint32_t clamped = std::clamp<uint32_t>(deadline_ms, 200u, kMaxUiDetachDeadlineMs);
  std::thread([this, clamped]() {
    Sleep(clamped);
    if (!exit_initiated_.load(std::memory_order_acquire)) {
      TerminateWithinBudget(200u);
    }
  }).detach();
}

void FlutterWindow::TerminateWithinBudget(uint32_t deadline_ms) {
  if (exit_initiated_.exchange(true, std::memory_order_acq_rel)) {
    return;
  }
  const uint32_t clamped = std::clamp<uint32_t>(deadline_ms, 100u, kMaxUiDetachDeadlineMs);
  SetRelativePointerLock(false);
  video_host_.Shutdown();

  // Hard watchdog guaranteeing AGENTS.md §1.3 <= 1000 ms process exit even if teardown hangs.
  std::thread([clamped]() {
    Sleep(std::min<uint32_t>(clamped, 900u));
    ExitProcess(0);
  }).detach();

  (void)SendBinaryUiDetachOverNamedPipe(clamped);
  PostQuitMessage(0);
  ExitProcess(0);
}

LRESULT CALLBACK FlutterWindow::WndProc(
    HWND hwnd,
    UINT message,
    WPARAM wparam,
    LPARAM lparam) {
  FlutterWindow* self = nullptr;
  if (message == WM_NCCREATE) {
    auto* cs = reinterpret_cast<CREATESTRUCTW*>(lparam);
    self = static_cast<FlutterWindow*>(cs->lpCreateParams);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(self));
    self->hwnd_ = hwnd;
  } else {
    self = reinterpret_cast<FlutterWindow*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
  }

  if (self != nullptr) {
    return self->HandleMessage(message, wparam, lparam);
  }
  return DefWindowProcW(hwnd, message, wparam, lparam);
}

LRESULT FlutterWindow::HandleMessage(UINT message, WPARAM wparam, LPARAM lparam) {
  if (flutter_controller_) {
    if (auto handled = flutter_controller_->HandleTopLevelWindowProc(hwnd_, message, wparam, lparam)) {
      return *handled;
    }
  }

  switch (message) {
    case WM_SIZE: {
      const uint32_t width = static_cast<uint32_t>(LOWORD(lparam));
      const uint32_t height = static_cast<uint32_t>(HIWORD(lparam));
      const float dpi_scale = static_cast<float>(GetDpiForWindow(hwnd_)) / 96.0f;
      video_host_.Resize(width, height, dpi_scale);
      if (flutter_controller_ && flutter_controller_->view()) {
        MoveWindow(
            flutter_controller_->view()->GetNativeWindow(),
            0,
            0,
            static_cast<int>(width),
            static_cast<int>(height),
            TRUE);
      }
      return 0;
    }

    case WM_DPICHANGED: {
      const float dpi_scale = static_cast<float>(HIWORD(wparam)) / 96.0f;
      const auto* suggested = reinterpret_cast<const RECT*>(lparam);
      if (suggested != nullptr) {
        const uint32_t w = static_cast<uint32_t>(std::max<LONG>(1, suggested->right - suggested->left));
        const uint32_t h = static_cast<uint32_t>(std::max<LONG>(1, suggested->bottom - suggested->top));
        SetWindowPos(
            hwnd_,
            nullptr,
            suggested->left,
            suggested->top,
            static_cast<int>(w),
            static_cast<int>(h),
            SWP_NOZORDER | SWP_NOACTIVATE);
        video_host_.Resize(w, h, dpi_scale);
      }
      return 0;
    }

    case WM_KILLFOCUS: {
      if (relative_pointer_locked_) {
        SetRelativePointerLock(false);
      }
      // Unconditionally release pressed keys on focus loss during any active stream (AGENTS.md §4.5).
      if (has_active_stream_ && surface_channel_) {
        surface_channel_->InvokeMethod("onFocusLostReleaseKeys", nullptr);
      }
      return 0;
    }

    case WM_CLOSE: {
      if (close_in_progress_) {
        return 0;
      }
      close_in_progress_ = true;
      SetRelativePointerLock(false);

      if (!has_active_stream_) {
        // Idle close (AGENTS.md §1.3): detach immediately and exit(0) <= 1000 ms.
        TerminateWithinBudget(kMaxUiDetachDeadlineMs);
        return 0;
      }

      // Active stream close (AGENTS.md §4.5): let Dart finish disconnect() + releaseAllKeys()
      // and invoke `requestImmediateExit`, backed by a bounded 1000 ms fallback watchdog.
      if (surface_channel_) {
        surface_channel_->InvokeMethod("onWindowClosing", nullptr);
        ArmFallbackExitWatchdog(kMaxUiDetachDeadlineMs);
      } else {
        TerminateWithinBudget(kMaxUiDetachDeadlineMs);
      }
      return 0;
    }

    case WM_DESTROY: {
      PostQuitMessage(0);
      return 0;
    }

    default:
      break;
  }

  return DefWindowProcW(hwnd_, message, wparam, lparam);
}
#endif

}  // namespace zerobound::win
