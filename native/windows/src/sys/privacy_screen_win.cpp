#include "zb_native_win.h"
#include "privacy_watchdog.h"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <wincodec.h>
#include <physicalmonitorenumerationapi.h>
#include <highlevelmonitorconfigurationapi.h>
#ifdef _MSC_VER
#pragma comment(lib, "windowscodecs.lib")
#endif

extern "C" {
ZbWinStatus zb_win_virtual_display_snapshot_topology(void);
ZbWinStatus zb_win_virtual_display_restore_topology(void);
ZbWinStatus zb_win_virtual_display_isolate_physical_outputs(uint32_t keep_virtual_display_id);
}
#endif

namespace zb::win_sys {

#ifdef _WIN32

constexpr DWORD kWdaExcludeFromCapture = 0x00000011u;
constexpr wchar_t kPrivacyWindowClass[] = L"ZeroBoundPrivacyCurtainWindow";

struct SavedMonitorBrightness {
    HANDLE physical_monitor = nullptr;
    DWORD original_brightness = 50;
    bool dimmed = false;
};

using PfnGetNumberOfPhysicalMonitorsFromHMONITOR = BOOL(WINAPI*)(HMONITOR, LPDWORD);
using PfnGetPhysicalMonitorsFromHMONITOR = BOOL(WINAPI*)(HMONITOR, DWORD, LPPHYSICAL_MONITOR);
using PfnDestroyPhysicalMonitors = BOOL(WINAPI*)(DWORD, LPPHYSICAL_MONITOR);
using PfnGetMonitorBrightness = BOOL(WINAPI*)(HANDLE, LPDWORD, LPDWORD, LPDWORD);
using PfnSetMonitorBrightness = BOOL(WINAPI*)(HANDLE, DWORD);

struct Dxva2BrightnessApi {
    HMODULE dll = nullptr;
    PfnGetNumberOfPhysicalMonitorsFromHMONITOR get_count = nullptr;
    PfnGetPhysicalMonitorsFromHMONITOR get_monitors = nullptr;
    PfnDestroyPhysicalMonitors destroy_monitors = nullptr;
    PfnGetMonitorBrightness get_brightness = nullptr;
    PfnSetMonitorBrightness set_brightness = nullptr;

    bool load() noexcept {
        if (dll != nullptr) {
            return true;
        }
        HMODULE mod = LoadLibraryW(L"dxva2.dll");
        if (mod == nullptr) {
            return false;
        }
        get_count = reinterpret_cast<PfnGetNumberOfPhysicalMonitorsFromHMONITOR>(
            GetProcAddress(mod, "GetNumberOfPhysicalMonitorsFromHMONITOR")
        );
        get_monitors = reinterpret_cast<PfnGetPhysicalMonitorsFromHMONITOR>(
            GetProcAddress(mod, "GetPhysicalMonitorsFromHMONITOR")
        );
        destroy_monitors = reinterpret_cast<PfnDestroyPhysicalMonitors>(
            GetProcAddress(mod, "DestroyPhysicalMonitors")
        );
        get_brightness = reinterpret_cast<PfnGetMonitorBrightness>(
            GetProcAddress(mod, "GetMonitorBrightness")
        );
        set_brightness = reinterpret_cast<PfnSetMonitorBrightness>(
            GetProcAddress(mod, "SetMonitorBrightness")
        );
        if (get_count == nullptr || get_monitors == nullptr || destroy_monitors == nullptr ||
            get_brightness == nullptr || set_brightness == nullptr) {
            FreeLibrary(mod);
            return false;
        }
        dll = mod;
        return true;
    }

    void unload() noexcept {
        if (dll != nullptr) {
            FreeLibrary(dll);
            dll = nullptr;
        }
        get_count = nullptr;
        get_monitors = nullptr;
        destroy_monitors = nullptr;
        get_brightness = nullptr;
        set_brightness = nullptr;
    }
};

class WinPrivacyController {
public:
    static WinPrivacyController& instance() noexcept {
        static WinPrivacyController ctrl;
        return ctrl;
    }

    ZbWinStatus enable(bool prefer_idd_blackout) noexcept {
        return enable_ex(
            PrivacyDisplayMode::DisplayOff,
            PrivacyScreensaverTheme::ObsidianShield,
            prefer_idd_blackout,
            desired_block_local_input_.load(std::memory_order_acquire),
            nullptr,
            nullptr
        );
    }

    ZbWinStatus enable_ex(
        PrivacyDisplayMode mode,
        PrivacyScreensaverTheme style,
        bool prefer_idd_blackout,
        bool block_local_input,
        const char* image_path_utf8,
        const char* caption_utf8
    ) noexcept {
        if (mode == PrivacyDisplayMode::Off) {
            return disable();
        }
        std::lock_guard<std::mutex> lock(ctrl_mutex_);

        desired_block_local_input_.store(block_local_input, std::memory_order_release);
        const bool same_mode =
            watchdog_.is_active() &&
            active_mode_.load(std::memory_order_acquire) == static_cast<uint8_t>(mode);

        // Update visual configuration (theme, custom caption, optional WIC image path).
        {
            std::lock_guard<std::mutex> vlock(visual_mutex_);
            active_style_ = style;
            custom_caption_ = (caption_utf8 != nullptr) ? std::string(caption_utf8) : std::string();
            if (image_path_utf8 != nullptr && is_safe_privacy_image_path(image_path_utf8)) {
                custom_image_path_ = image_path_utf8;
            } else if (style != PrivacyScreensaverTheme::CustomImage) {
                custom_image_path_.clear();
            }
            reload_custom_bitmap_locked();
        }

        if (same_mode) {
            block_local_input_.store(block_local_input, std::memory_order_release);
            watchdog_.heartbeat();
            invalidate_curtain_windows();
            return ZB_WIN_OK;
        }

        // Tear down any previous mode cleanly before switching (e.g. DisplayOff <-> Screensaver).
        watchdog_.disarm(true, PrivacyRestoreReason::ManualDisable);

        active_mode_.store(static_cast<uint8_t>(mode), std::memory_order_release);
        block_local_input_.store(block_local_input, std::memory_order_release);
        idd_blackout_active_.store(false, std::memory_order_release);
        privacy_virtual_display_id_.store(0u, std::memory_order_release);

        // Layer 1A: For DisplayOff mode only, prefer ZeroBound IDD hardware-blackout
        // (no-signal physical screens). Screensaver mode keeps physical displays lit.
        if (mode == PrivacyDisplayMode::DisplayOff && prefer_idd_blackout) {
            (void)zb_win_virtual_display_snapshot_topology();
            uint32_t vdisp_id = 0;
            if (zb_win_virtual_display_create(1920u, 1080u, 60u, &vdisp_id) == ZB_WIN_OK &&
                vdisp_id != 0u) {
                if (zb_win_virtual_display_isolate_physical_outputs(vdisp_id) == ZB_WIN_OK) {
                    privacy_virtual_display_id_.store(vdisp_id, std::memory_order_release);
                    idd_blackout_active_.store(true, std::memory_order_release);
                } else {
                    (void)zb_win_virtual_display_destroy(vdisp_id);
                }
            }
        }

        // Layer 1B: Deploy WDA_EXCLUDEFROMCAPTURE borderless topmost windows on all physical
        // monitors (remote DXGI/WGC capture sees real desktop underneath) + Layer 2 input hooks.
        if (!start_overlay_and_hook_thread()) {
            teardown_layers_immediately();
            return ZB_WIN_ERR_INTERNAL;
        }

        if (mode == PrivacyDisplayMode::DisplayOff) {
            dim_physical_monitors_ddcci();
        }

        // Arm the independent high-priority 5000ms hard watchdog + SAS/Winlogon probe.
        PrivacyWatchdogConfig wd_cfg{};
        wd_cfg.heartbeat_timeout_ms = kPrivacyDefaultHeartbeatTimeoutMs;
        wd_cfg.poll_interval_ms = kPrivacyDefaultPollIntervalMs;
        wd_cfg.force_restore_deadline_ms = kPrivacyForceRestoreMaxMs;

        if (!watchdog_.arm(wd_cfg, &on_watchdog_force_restore, &probe_secure_desktop_sas, this)) {
            teardown_layers_immediately();
            return ZB_WIN_ERR_INTERNAL;
        }

        return ZB_WIN_OK;
    }

    ZbWinStatus disable() noexcept {
        std::lock_guard<std::mutex> lock(ctrl_mutex_);
        // Stop watchdog first so it cannot concurrently fire while tearing down.
        // Note: on_watchdog_force_restore never acquires ctrl_mutex_, preventing deadlock.
        watchdog_.disarm(true, PrivacyRestoreReason::ManualDisable);
        return ZB_WIN_OK;
    }

    void heartbeat() noexcept {
        watchdog_.heartbeat();
    }

    bool is_active() const noexcept {
        return watchdog_.is_active();
    }

    void set_block_local_input(bool block) noexcept {
        desired_block_local_input_.store(block, std::memory_order_release);
        if (watchdog_.is_active()) {
            block_local_input_.store(block, std::memory_order_release);
        }
    }

    void notify_sas_or_hotkey() noexcept {
        watchdog_.trigger_emergency_hotkey();
    }

private:
    WinPrivacyController() noexcept = default;
    ~WinPrivacyController() noexcept {
        watchdog_.disarm(true, PrivacyRestoreReason::ProcessShutdown);
        std::lock_guard<std::mutex> vlock(visual_mutex_);
        free_custom_bitmap_locked();
    }

    static bool probe_secure_desktop_sas(void* /*user_ctx*/) noexcept {
        // When user presses Ctrl+Alt+Del or Win+L, Windows switches input desktop
        // to WinSta0\Winlogon. OpenInputDesktop either fails with ACCESS_DENIED
        // (for non-SYSTEM processes) or returns a desktop name != "Default".
        HDESK desk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
        if (desk == nullptr) {
            return true; // Secure desktop (Winlogon / UAC / Lock screen) active!
        }
        wchar_t name_buf[128]{};
        DWORD needed = 0;
        const BOOL ok = GetUserObjectInformationW(
            desk,
            UOI_NAME,
            name_buf,
            static_cast<DWORD>(sizeof(name_buf)),
            &needed
        );
        CloseDesktop(desk);
        if (!ok) {
            return true;
        }
        return _wcsicmp(name_buf, L"Default") != 0;
    }

    static void on_watchdog_force_restore(void* user_ctx, PrivacyRestoreReason /*reason*/) noexcept {
        if (user_ctx == nullptr) {
            return;
        }
        static_cast<WinPrivacyController*>(user_ctx)->teardown_layers_immediately();
    }

    static std::wstring utf8_to_wide(const std::string& utf8) noexcept {
        if (utf8.empty()) {
            return {};
        }
        const int needed = MultiByteToWideChar(
            CP_UTF8, 0, utf8.c_str(), static_cast<int>(utf8.size()), nullptr, 0);
        if (needed <= 0) {
            return {};
        }
        std::wstring out(static_cast<size_t>(needed), L'\0');
        MultiByteToWideChar(CP_UTF8, 0, utf8.c_str(), static_cast<int>(utf8.size()), out.data(), needed);
        return out;
    }

    void free_custom_bitmap_locked() noexcept {
        if (custom_bitmap_ != nullptr) {
            DeleteObject(custom_bitmap_);
            custom_bitmap_ = nullptr;
            custom_bitmap_w_ = 0;
            custom_bitmap_h_ = 0;
        }
    }

    void reload_custom_bitmap_locked() noexcept {
        free_custom_bitmap_locked();
        if (active_style_ != PrivacyScreensaverTheme::CustomImage || custom_image_path_.empty()) {
            return;
        }
        const std::wstring wpath = utf8_to_wide(custom_image_path_);
        if (wpath.empty()) {
            return;
        }
        // Guard file size <= 8 MiB before WIC decode.
        WIN32_FILE_ATTRIBUTE_DATA fad{};
        if (!GetFileAttributesExW(wpath.c_str(), GetFileExInfoStandard, &fad)) {
            return;
        }
        const uint64_t fsize = (static_cast<uint64_t>(fad.nFileSizeHigh) << 32) | fad.nFileSizeLow;
        if (fsize == 0u || fsize > 8u * 1024u * 1024u) {
            return;
        }
        const HRESULT com_hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
        const bool need_uninit = SUCCEEDED(com_hr);
        IWICImagingFactory* factory = nullptr;
        IWICBitmapDecoder* decoder = nullptr;
        IWICBitmapFrameDecode* frame = nullptr;
        IWICFormatConverter* converter = nullptr;
        if (SUCCEEDED(CoCreateInstance(
                CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory))) &&
            factory != nullptr) {
            if (SUCCEEDED(factory->CreateDecoderFromFilename(
                    wpath.c_str(), nullptr, GENERIC_READ, WICDecodeMetadataCacheOnLoad, &decoder)) &&
                decoder != nullptr &&
                SUCCEEDED(decoder->GetFrame(0, &frame)) && frame != nullptr &&
                SUCCEEDED(factory->CreateFormatConverter(&converter)) && converter != nullptr) {
                UINT iw = 0, ih = 0;
                if (SUCCEEDED(frame->GetSize(&iw, &ih)) && iw > 0 && ih > 0 && iw <= 7680 && ih <= 4320 &&
                    SUCCEEDED(converter->Initialize(
                        frame, GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone,
                        nullptr, 0.0, WICBitmapPaletteTypeCustom))) {
                    BITMAPINFO bmi{};
                    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
                    bmi.bmiHeader.biWidth = static_cast<LONG>(iw);
                    bmi.bmiHeader.biHeight = -static_cast<LONG>(ih);
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = BI_RGB;
                    void* bits = nullptr;
                    HBITMAP hbm = CreateDIBSection(nullptr, &bmi, DIB_RGB_COLORS, &bits, nullptr, 0);
                    if (hbm != nullptr && bits != nullptr) {
                        const UINT stride = iw * 4u;
                        if (SUCCEEDED(converter->CopyPixels(nullptr, stride, stride * ih, static_cast<BYTE*>(bits)))) {
                            custom_bitmap_ = hbm;
                            custom_bitmap_w_ = static_cast<int>(iw);
                            custom_bitmap_h_ = static_cast<int>(ih);
                        } else {
                            DeleteObject(hbm);
                        }
                    }
                }
            }
        }
        if (converter != nullptr) converter->Release();
        if (frame != nullptr) frame->Release();
        if (decoder != nullptr) decoder->Release();
        if (factory != nullptr) factory->Release();
        if (need_uninit) {
            CoUninitialize();
        }
    }

    void invalidate_curtain_windows() noexcept {
        std::lock_guard<std::mutex> lock(active_hwnds_mutex_);
        for (HWND hwnd : active_hwnds_) {
            if (hwnd != nullptr && IsWindow(hwnd) != FALSE) {
                (void)InvalidateRect(hwnd, nullptr, TRUE);
            }
        }
    }

    void paint_curtain(HWND hwnd, HDC hdc) noexcept {
        RECT rc{};
        GetClientRect(hwnd, &rc);
        const int w = rc.right - rc.left;
        const int h = rc.bottom - rc.top;
        const auto mode = static_cast<PrivacyDisplayMode>(active_mode_.load(std::memory_order_acquire));
        if (mode != PrivacyDisplayMode::Screensaver) {
            FillRect(hdc, &rc, static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH)));
            return;
        }

        std::lock_guard<std::mutex> vlock(visual_mutex_);
        COLORREF bg_col = RGB(10, 14, 24);
        COLORREF accent_col = RGB(56, 189, 248);
        const wchar_t* default_title = L"ZeroBound \u9690\u79c1\u9632\u7aa5\u4fdd\u62a4\u4e2d";
        if (active_style_ == PrivacyScreensaverTheme::SystemMaintenance) {
            bg_col = RGB(15, 23, 42);
            accent_col = RGB(96, 165, 250);
            default_title = L"\u7cfb\u7edf\u6b63\u5728\u6267\u884c\u8fdc\u7a0b\u7ef4\u62a4\uff0c\u8bf7\u52ff\u5173\u95ed\u7535\u6e90";
        } else if (active_style_ == PrivacyScreensaverTheme::FocusWave) {
            bg_col = RGB(12, 19, 32);
            accent_col = RGB(52, 211, 153);
            default_title = L"\u4e13\u6ce8\u9690\u79c1\u5c4f\u4fdd\u5df2\u5f00\u542f";
        }

        HBRUSH bg_brush = CreateSolidBrush(bg_col);
        FillRect(hdc, &rc, bg_brush);
        DeleteObject(bg_brush);

        bool drew_image = false;
        if (active_style_ == PrivacyScreensaverTheme::CustomImage &&
            custom_bitmap_ != nullptr && custom_bitmap_w_ > 0 && custom_bitmap_h_ > 0 && w > 0 && h > 0) {
            HDC mem_dc = CreateCompatibleDC(hdc);
            if (mem_dc != nullptr) {
                HGDIOBJ old_bm = SelectObject(mem_dc, custom_bitmap_);
                SetStretchBltMode(hdc, HALFTONE);
                const double scale_x = static_cast<double>(w) / static_cast<double>(custom_bitmap_w_);
                const double scale_y = static_cast<double>(h) / static_cast<double>(custom_bitmap_h_);
                const double scale = (scale_x > scale_y) ? scale_x : scale_y;
                const int draw_w = static_cast<int>(custom_bitmap_w_ * scale);
                const int draw_h = static_cast<int>(custom_bitmap_h_ * scale);
                const int draw_x = (w - draw_w) / 2;
                const int draw_y = (h - draw_h) / 2;
                StretchBlt(
                    hdc, draw_x, draw_y, draw_w, draw_h,
                    mem_dc, 0, 0, custom_bitmap_w_, custom_bitmap_h_, SRCCOPY);
                SelectObject(mem_dc, old_bm);
                DeleteDC(mem_dc);
                drew_image = true;
            }
        }

        SetBkMode(hdc, TRANSPARENT);
        if (!drew_image) {
            // Draw minimal shield accent bar + headline text.
            RECT bar{w / 2 - 48, h / 2 - 64, w / 2 + 48, h / 2 - 58};
            HBRUSH acc_brush = CreateSolidBrush(accent_col);
            FillRect(hdc, &bar, acc_brush);
            DeleteObject(acc_brush);

            HFONT title_font = CreateFontW(
                -34, 0, 0, 0, FW_SEMIBOLD, FALSE, FALSE, FALSE,
                DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY, DEFAULT_PITCH | FF_SWISS, L"Microsoft YaHei UI");
            HGDIOBJ old_f = SelectObject(hdc, title_font);
            SetTextColor(hdc, RGB(241, 245, 249));
            const std::wstring wcap = utf8_to_wide(custom_caption_);
            const wchar_t* title = wcap.empty() ? default_title : wcap.c_str();
            RECT text_rc{w / 8, h / 2 - 36, w - w / 8, h / 2 + 36};
            DrawTextW(hdc, title, -1, &text_rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            SelectObject(hdc, old_f);
            DeleteObject(title_font);
        }

        // Always render subtle physical emergency escape hint at the bottom.
        HFONT hint_font = CreateFontW(
            -16, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, DEFAULT_PITCH | FF_SWISS, L"Microsoft YaHei UI");
        HGDIOBJ old_hf = SelectObject(hdc, hint_font);
        SetTextColor(hdc, RGB(148, 163, 184));
        RECT hint_rc{0, h - 56, w, h - 18};
        DrawTextW(
            hdc,
            L"\u6309 Ctrl+Alt+P \u6216 Ctrl+Alt+Del \u53ef\u7acb\u5373\u9000\u51fa\u9632\u7aa5\u6a21\u5f0f",
            -1,
            &hint_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(hdc, old_hf);
        DeleteObject(hint_font);
    }

    static LRESULT CALLBACK curtain_wnd_proc(HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam) noexcept {
        if (msg == WM_ERASEBKGND) {
            return 1;
        }
        if (msg == WM_PAINT) {
            PAINTSTRUCT ps{};
            HDC hdc = BeginPaint(hwnd, &ps);
            WinPrivacyController::instance().paint_curtain(hwnd, hdc);
            EndPaint(hwnd, &ps);
            return 0;
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    static LRESULT CALLBACK low_level_kb_proc(int code, WPARAM wparam, LPARAM lparam) noexcept {
        if (code == HC_ACTION && lparam != 0) {
            const auto* kb = reinterpret_cast<const KBDLLHOOKSTRUCT*>(lparam);
            // Always pass through remote injected keystrokes from ZeroBound!
            if ((kb->flags & LLKHF_INJECTED) != 0) {
                return CallNextHookEx(nullptr, code, wparam, lparam);
            }

            const bool key_down = (wparam == WM_KEYDOWN || wparam == WM_SYSKEYDOWN);
            auto& ctrl = WinPrivacyController::instance();

            // Check emergency escape chord Ctrl+Shift+Alt+Esc (always allowed & exits privacy).
            if (ctrl.emergency_chord_.is_escape_chord(kb->vkCode, key_down)) {
                ctrl.watchdog_.trigger_emergency_hotkey();
                return CallNextHookEx(nullptr, code, wparam, lparam);
            }

            // Never suppress Delete while Ctrl+Alt are held so SAS / Ctrl+Alt+Del stays unobstructed.
            if (kb->vkCode == VK_DELETE && ctrl.emergency_chord_.ctrl_down && ctrl.emergency_chord_.alt_down) {
                ctrl.watchdog_.trigger_sas();
                return CallNextHookEx(nullptr, code, wparam, lparam);
            }

            if (ctrl.block_local_input_.load(std::memory_order_acquire)) {
                return 1; // Block unauthorized local physical keyboard input
            }
        }
        return CallNextHookEx(nullptr, code, wparam, lparam);
    }

    static LRESULT CALLBACK low_level_mouse_proc(int code, WPARAM wparam, LPARAM lparam) noexcept {
        if (code == HC_ACTION && lparam != 0) {
            const auto* ms = reinterpret_cast<const MSLLHOOKSTRUCT*>(lparam);
            // Always pass through remote injected mouse events from ZeroBound!
            if ((ms->flags & LLMHF_INJECTED) != 0) {
                return CallNextHookEx(nullptr, code, wparam, lparam);
            }
            if (WinPrivacyController::instance().block_local_input_.load(std::memory_order_acquire)) {
                return 1; // Block local physical mouse movement/clicks
            }
        }
        return CallNextHookEx(nullptr, code, wparam, lparam);
    }

    static BOOL CALLBACK enum_monitor_create_curtain(
        HMONITOR /*hmon*/,
        HDC /*hdc*/,
        LPRECT rect,
        LPARAM lparam
    ) noexcept {
        auto* windows = reinterpret_cast<std::vector<HWND>*>(lparam);
        if (rect == nullptr || windows == nullptr) {
            return TRUE;
        }
        const int w = rect->right - rect->left;
        const int h = rect->bottom - rect->top;
        if (w <= 0 || h <= 0) {
            return TRUE;
        }

        HWND hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            kPrivacyWindowClass,
            L"ZeroBoundPrivacy",
            WS_POPUP,
            rect->left,
            rect->top,
            w,
            h,
            nullptr,
            nullptr,
            GetModuleHandleW(nullptr),
            nullptr
        );
        if (hwnd != nullptr) {
            // Exclude curtain window from DXGI/WGC desktop capture so remote client
            // continues seeing the real desktop while physical screens stay pure black.
            (void)SetWindowDisplayAffinity(hwnd, kWdaExcludeFromCapture);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                rect->left,
                rect->top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW
            );
            windows->push_back(hwnd);
        }
        return TRUE;
    }

    bool start_overlay_and_hook_thread() noexcept {
        std::lock_guard<std::mutex> lock(ui_mutex_);
        if (ui_thread_.joinable()) {
            return true;
        }

        // Level-triggered manual-reset stop event: can never lose a wakeup
        // (unlike PostThreadMessageW) and outlives ui_thread_ until after join().
        HANDLE stop_ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (stop_ev == nullptr) {
            return false;
        }

        {
            std::lock_guard<std::mutex> rlock(ui_ready_mutex_);
            ui_ready_signaled_ = false;
            ui_init_ok_ = false;
        }
        ui_stop_event_ = stop_ev;
        emergency_chord_.reset();

        try {
            ui_thread_ = std::thread([this, stop_ev]() noexcept { run_overlay_and_hook_loop(stop_ev); });
        } catch (...) {
            CloseHandle(stop_ev);
            ui_stop_event_ = nullptr;
            return false;
        }

        bool init_ok = false;
        {
            std::unique_lock<std::mutex> rlock(ui_ready_mutex_);
            const bool ready = ui_ready_cv_.wait_for(
                rlock,
                std::chrono::milliseconds(1000),
                [this]() noexcept { return ui_ready_signaled_; }
            );
            init_ok = ready && ui_init_ok_;
        }

        if (!init_ok) {
            // Reap the UI thread cleanly on timeout or failure so no orphan windows
            // or dangling low-level hooks survive.
            (void)SetEvent(stop_ev);
            if (ui_thread_.joinable()) {
                ui_thread_.join();
            }
            CloseHandle(stop_ev);
            ui_stop_event_ = nullptr;
            return false;
        }
        return true;
    }

    void run_overlay_and_hook_loop(HANDLE stop_event) noexcept {
        WNDCLASSEXW wc{};
        wc.cbSize = sizeof(wc);
        wc.lpfnWndProc = &curtain_wnd_proc;
        wc.hInstance = GetModuleHandleW(nullptr);
        wc.hbrBackground = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
        wc.lpszClassName = kPrivacyWindowClass;
        (void)RegisterClassExW(&wc);

        std::vector<HWND> windows;
        if (!idd_blackout_active_.load(std::memory_order_acquire)) {
            (void)EnumDisplayMonitors(
                nullptr,
                nullptr,
                &enum_monitor_create_curtain,
                reinterpret_cast<LPARAM>(&windows)
            );
        }
        {
            std::lock_guard<std::mutex> hlock(active_hwnds_mutex_);
            active_hwnds_ = windows;
        }

        HHOOK kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, &low_level_kb_proc, GetModuleHandleW(nullptr), 0);
        HHOOK ms_hook = SetWindowsHookExW(WH_MOUSE_LL, &low_level_mouse_proc, GetModuleHandleW(nullptr), 0);

        {
            std::lock_guard<std::mutex> rlock(ui_ready_mutex_);
            ui_init_ok_ = true;
            ui_ready_signaled_ = true;
        }
        ui_ready_cv_.notify_all();

        for (;;) {
            if (WaitForSingleObject(stop_event, 0) == WAIT_OBJECT_0) {
                break;
            }
            MSG msg{};
            bool got_quit = false;
            while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE) != FALSE) {
                if (msg.message == WM_QUIT) {
                    got_quit = true;
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if (got_quit) {
                break;
            }
            const DWORD wait_res = MsgWaitForMultipleObjects(1, &stop_event, FALSE, 50, QS_ALLINPUT);
            if (wait_res == WAIT_OBJECT_0 || wait_res == WAIT_FAILED) {
                break;
            }
        }

        if (kb_hook != nullptr) {
            (void)UnhookWindowsHookEx(kb_hook);
        }
        if (ms_hook != nullptr) {
            (void)UnhookWindowsHookEx(ms_hook);
        }
        {
            std::lock_guard<std::mutex> hlock(active_hwnds_mutex_);
            active_hwnds_.clear();
        }
        for (HWND hwnd : windows) {
            if (hwnd != nullptr && IsWindow(hwnd) != FALSE) {
                (void)DestroyWindow(hwnd);
            }
        }
        emergency_chord_.reset();
    }

    static BOOL CALLBACK enum_monitor_dim_ddcci(
        HMONITOR hmon,
        HDC /*hdc*/,
        LPRECT /*rect*/,
        LPARAM lparam
    ) noexcept {
        auto* self = reinterpret_cast<WinPrivacyController*>(lparam);
        if (self == nullptr || self->dxva2_.dll == nullptr) {
            return TRUE;
        }
        DWORD count = 0;
        if (!self->dxva2_.get_count(hmon, &count) || count == 0u) {
            return TRUE;
        }
        std::vector<PHYSICAL_MONITOR> mons(count);
        if (!self->dxva2_.get_monitors(hmon, count, mons.data())) {
            return TRUE;
        }
        for (DWORD i = 0; i < count; ++i) {
            DWORD min_b = 0;
            DWORD cur_b = 0;
            DWORD max_b = 0;
            if (self->dxva2_.get_brightness(mons[i].hPhysicalMonitor, &min_b, &cur_b, &max_b)) {
                if (self->dxva2_.set_brightness(mons[i].hPhysicalMonitor, min_b)) {
                    SavedMonitorBrightness saved{};
                    saved.physical_monitor = mons[i].hPhysicalMonitor;
                    saved.original_brightness = cur_b;
                    saved.dimmed = true;
                    self->dimmed_monitors_.push_back(saved);
                    continue;
                }
            }
            (void)self->dxva2_.destroy_monitors(1, &mons[i]);
        }
        return TRUE;
    }

    void dim_physical_monitors_ddcci() noexcept {
        std::lock_guard<std::mutex> lock(brightness_mutex_);
        if (idd_blackout_active_.load(std::memory_order_acquire) || !dimmed_monitors_.empty()) {
            return;
        }
        if (!dxva2_.load()) {
            return;
        }
        (void)EnumDisplayMonitors(nullptr, nullptr, &enum_monitor_dim_ddcci, reinterpret_cast<LPARAM>(this));
    }

    void restore_physical_monitors_ddcci() noexcept {
        std::lock_guard<std::mutex> lock(brightness_mutex_);
        if (dxva2_.dll != nullptr) {
            for (const auto& saved : dimmed_monitors_) {
                if (saved.physical_monitor != nullptr) {
                    if (saved.dimmed && dxva2_.set_brightness != nullptr) {
                        (void)dxva2_.set_brightness(saved.physical_monitor, saved.original_brightness);
                    }
                    PHYSICAL_MONITOR pm{};
                    pm.hPhysicalMonitor = saved.physical_monitor;
                    if (dxva2_.destroy_monitors != nullptr) {
                        (void)dxva2_.destroy_monitors(1, &pm);
                    }
                }
            }
        }
        dimmed_monitors_.clear();
        dxva2_.unload();
    }

    void teardown_layers_immediately() noexcept {
        // 1. Instantly release local input block flag before message-loop teardown.
        block_local_input_.store(false, std::memory_order_release);

        // 2. Signal level-triggered stop event & reap overlay/hook thread (<< 50 ms).
        {
            std::lock_guard<std::mutex> lock(ui_mutex_);
            if (ui_stop_event_ != nullptr) {
                (void)SetEvent(ui_stop_event_);
            }
            if (ui_thread_.joinable()) {
                if (ui_thread_.get_id() != std::this_thread::get_id()) {
                    ui_thread_.join();
                } else {
                    ui_thread_.detach();
                }
            }
            if (ui_stop_event_ != nullptr) {
                CloseHandle(ui_stop_event_);
                ui_stop_event_ = nullptr;
            }
        }

        // 3. Restore physical display topology FIRST (before slow DDC/CI I2C calls)
        //    so hardware screens immediately receive video signal within <= 500 ms SLA.
        if (idd_blackout_active_.exchange(false, std::memory_order_acq_rel)) {
            (void)zb_win_virtual_display_restore_topology();
            const uint32_t vdisp_id = privacy_virtual_display_id_.exchange(0u, std::memory_order_acq_rel);
            if (vdisp_id != 0u) {
                (void)zb_win_virtual_display_destroy(vdisp_id);
            }
        }

        // 4. Restore DDC/CI physical monitor brightness after physical displays are unblocked.
        restore_physical_monitors_ddcci();
        active_mode_.store(static_cast<uint8_t>(PrivacyDisplayMode::Off), std::memory_order_release);
    }

    std::mutex ctrl_mutex_;
    std::mutex ui_mutex_;
    std::mutex ui_ready_mutex_;
    std::condition_variable ui_ready_cv_;
    std::mutex brightness_mutex_;
    std::mutex visual_mutex_;
    std::mutex active_hwnds_mutex_;

    PrivacyHardWatchdog watchdog_{};
    EmergencyChordState emergency_chord_{};
    std::atomic<uint8_t> active_mode_{0};
    PrivacyScreensaverTheme active_style_{PrivacyScreensaverTheme::ObsidianShield};
    std::string custom_image_path_;
    std::string custom_caption_;
    HBITMAP custom_bitmap_ = nullptr;
    int custom_bitmap_w_ = 0;
    int custom_bitmap_h_ = 0;
    std::vector<HWND> active_hwnds_;
    std::atomic<bool> desired_block_local_input_{true};
    std::atomic<bool> block_local_input_{true};
    bool ui_ready_signaled_ = false;
    bool ui_init_ok_ = false;
    HANDLE ui_stop_event_ = nullptr;
    std::thread ui_thread_;

    std::atomic<bool> idd_blackout_active_{false};
    std::atomic<uint32_t> privacy_virtual_display_id_{0};

    Dxva2BrightnessApi dxva2_{};
    std::vector<SavedMonitorBrightness> dimmed_monitors_;
};

#endif // _WIN32

} // namespace zb::win_sys

extern "C" {

ZbWinStatus zb_win_privacy_enable(bool prefer_idd_blackout) {
#ifdef _WIN32
    return zb::win_sys::WinPrivacyController::instance().enable(prefer_idd_blackout);
#else
    (void)prefer_idd_blackout;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_privacy_enable_ex(
    uint8_t mode,
    uint8_t style_id,
    bool prefer_idd_blackout,
    bool block_local_input,
    const char* image_path_utf8,
    const char* caption_utf8
) {
#ifdef _WIN32
    if (mode > 2u || style_id > 3u) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    return zb::win_sys::WinPrivacyController::instance().enable_ex(
        static_cast<zb::win_sys::PrivacyDisplayMode>(mode),
        static_cast<zb::win_sys::PrivacyScreensaverTheme>(style_id),
        prefer_idd_blackout,
        block_local_input,
        image_path_utf8,
        caption_utf8
    );
#else
    (void)mode;
    (void)style_id;
    (void)prefer_idd_blackout;
    (void)block_local_input;
    (void)image_path_utf8;
    (void)caption_utf8;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_privacy_disable(void) {
#ifdef _WIN32
    return zb::win_sys::WinPrivacyController::instance().disable();
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

void zb_win_privacy_heartbeat(void) {
#ifdef _WIN32
    zb::win_sys::WinPrivacyController::instance().heartbeat();
#endif
}

bool zb_win_privacy_is_active(void) {
#ifdef _WIN32
    return zb::win_sys::WinPrivacyController::instance().is_active();
#else
    return false;
#endif
}

void zb_win_privacy_set_input_block(bool block_local_input) {
#ifdef _WIN32
    zb::win_sys::WinPrivacyController::instance().set_block_local_input(block_local_input);
#else
    (void)block_local_input;
#endif
}

void zb_win_privacy_notify_sas_or_hotkey(void) {
#ifdef _WIN32
    zb::win_sys::WinPrivacyController::instance().notify_sas_or_hotkey();
#endif
}

ZbWinStatus zb_win_session0_send_sas(void) {
#ifdef _WIN32
    using PfnSendSAS = VOID(WINAPI*)(BOOL);
    HMODULE sas_dll = LoadLibraryW(L"sas.dll");
    if (sas_dll == nullptr) {
        return ZB_WIN_ERR_DRIVER_MISSING;
    }
    auto send_sas = reinterpret_cast<PfnSendSAS>(GetProcAddress(sas_dll, "SendSAS"));
    if (send_sas == nullptr) {
        FreeLibrary(sas_dll);
        return ZB_WIN_ERR_UNSUPPORTED;
    }
    // AsUser = FALSE requires Session 0 LocalSystem service (zb-service.exe)
    // and SoftwareSASGeneration policy enabled.
    send_sas(FALSE);
    FreeLibrary(sas_dll);
    return ZB_WIN_OK;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

} // extern "C"
