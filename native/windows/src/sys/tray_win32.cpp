#include "zb_native_win.h"

#include <cstdint>
#include <cstring>
#include <new>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <shellapi.h>
#include <cwchar>
#endif

namespace zb::win_tray {

constexpr uint32_t kCmdOpenUi = 1u;
constexpr uint32_t kCmdDisconnect = 2u;
constexpr uint32_t kCmdExit = 3u;

using TrayCommandCallback = void (*)(void* user_ctx, uint32_t cmd_id);

#ifdef _WIN32

constexpr wchar_t kTrayWindowClass[] = L"ZeroBoundNativeTrayWindow";
constexpr UINT kWmTrayCallback = WM_APP + 0x42u;
constexpr UINT kTrayIconId = 1u;

struct WinTrayContext {
    HWND hwnd = nullptr;
    HINSTANCE hinstance = nullptr;
    HICON icon = nullptr;
    NOTIFYICONDATAW nid{};
    UINT wm_taskbar_created = 0;
    bool icon_added = false;
    uint8_t state = 0;
    TrayCommandCallback on_command = nullptr;
    void* user_ctx = nullptr;

    void set_tooltip_utf8(const char* utf8) noexcept {
        std::memset(nid.szTip, 0, sizeof(nid.szTip));
        if (utf8 == nullptr || utf8[0] == '\0') {
            wcsncpy_s(nid.szTip, L"ZeroBound", _TRUNCATE);
            return;
        }
        const int written = MultiByteToWideChar(
            CP_UTF8,
            0,
            utf8,
            -1,
            nid.szTip,
            static_cast<int>(sizeof(nid.szTip) / sizeof(nid.szTip[0]))
        );
        if (written <= 0) {
            nid.szTip[(sizeof(nid.szTip) / sizeof(nid.szTip[0])) - 1] = L'\0';
            if (nid.szTip[0] == L'\0') {
                wcsncpy_s(nid.szTip, L"ZeroBound", _TRUNCATE);
            }
        }
    }

    bool add_or_update_icon() noexcept {
        if (!icon_added) {
            if (Shell_NotifyIconW(NIM_ADD, &nid) == FALSE) {
                return false;
            }
            nid.uVersion = NOTIFYICON_VERSION_4;
            (void)Shell_NotifyIconW(NIM_SETVERSION, &nid);
            icon_added = true;
            return true;
        }
        return Shell_NotifyIconW(NIM_MODIFY, &nid) != FALSE;
    }

    void show_context_menu() noexcept {
        HMENU menu = CreatePopupMenu();
        if (menu == nullptr) {
            return;
        }
        (void)AppendMenuW(menu, MF_STRING, kCmdOpenUi, L"Open ZeroBound");
        if (state == 1u || state == 2u) {
            (void)AppendMenuW(menu, MF_STRING, kCmdDisconnect, L"Disconnect Session");
        }
        (void)AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
        (void)AppendMenuW(menu, MF_STRING, kCmdExit, L"Exit");

        POINT pt{};
        (void)GetCursorPos(&pt);
        (void)SetForegroundWindow(hwnd);
        const BOOL selected = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            hwnd,
            nullptr
        );
        (void)PostMessageW(hwnd, WM_NULL, 0, 0);
        (void)DestroyMenu(menu);

        if (selected > 0 && on_command != nullptr) {
            on_command(user_ctx, static_cast<uint32_t>(selected));
        }
    }
};

static LRESULT CALLBACK tray_wnd_proc(HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam) noexcept {
    auto* ctx = reinterpret_cast<WinTrayContext*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    if (msg == WM_NCCREATE) {
        const auto* cs = reinterpret_cast<const CREATESTRUCTW*>(lparam);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(cs->lpCreateParams));
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    if (ctx != nullptr) {
        if (ctx->wm_taskbar_created != 0 && msg == ctx->wm_taskbar_created) {
            ctx->icon_added = false;
            (void)ctx->add_or_update_icon();
            return 0;
        }
        if (msg == kWmTrayCallback) {
            const UINT event_code = LOWORD(static_cast<DWORD>(lparam));
            if (event_code == WM_RBUTTONUP || event_code == WM_CONTEXTMENU) {
                ctx->show_context_menu();
                return 0;
            }
            if (event_code == WM_LBUTTONDBLCLK || event_code == NIN_SELECT) {
                if (ctx->on_command != nullptr) {
                    ctx->on_command(ctx->user_ctx, kCmdOpenUi);
                }
                return 0;
            }
        }
    }

    return DefWindowProcW(hwnd, msg, wparam, lparam);
}

#endif // _WIN32

} // namespace zb::win_tray

extern "C" {

// Lightweight native Win32 system tray helper using Shell_NotifyIconW (zero Flutter/WebView dependency).
ZbWinStatus zb_win_tray_create(
    const char* tooltip_utf8,
    void (*on_command)(void* user_ctx, uint32_t cmd_id),
    void* user_ctx,
    void** out_handle
) {
    if (out_handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

#ifdef _WIN32
    auto* ctx = new (std::nothrow) zb::win_tray::WinTrayContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }

    ctx->hinstance = GetModuleHandleW(nullptr);
    ctx->on_command = on_command;
    ctx->user_ctx = user_ctx;
    ctx->wm_taskbar_created = RegisterWindowMessageW(L"TaskbarCreated");

    WNDCLASSEXW wc{};
    wc.cbSize = sizeof(wc);
    wc.lpfnWndProc = &zb::win_tray::tray_wnd_proc;
    wc.hInstance = ctx->hinstance;
    wc.lpszClassName = zb::win_tray::kTrayWindowClass;
    const ATOM atom = RegisterClassExW(&wc);
    if (atom == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS) {
        delete ctx;
        return ZB_WIN_ERR_INTERNAL;
    }

    // Unshown zero-size top-level window (never calls ShowWindow): avoids DWM
    // surfaces (< 1 MB RAM) while still receiving WM_TASKBARCREATED broadcasts.
    ctx->hwnd = CreateWindowExW(
        0,
        zb::win_tray::kTrayWindowClass,
        L"ZeroBoundTray",
        0,
        0,
        0,
        0,
        0,
        nullptr,
        nullptr,
        ctx->hinstance,
        ctx
    );
    if (ctx->hwnd == nullptr) {
        delete ctx;
        return ZB_WIN_ERR_INTERNAL;
    }

    ctx->icon = LoadIconW(nullptr, reinterpret_cast<LPCWSTR>(IDI_APPLICATION));
    ctx->nid.cbSize = sizeof(NOTIFYICONDATAW);
    ctx->nid.hWnd = ctx->hwnd;
    ctx->nid.uID = zb::win_tray::kTrayIconId;
    ctx->nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    ctx->nid.uCallbackMessage = zb::win_tray::kWmTrayCallback;
    ctx->nid.hIcon = ctx->icon;
    ctx->set_tooltip_utf8(tooltip_utf8);

    if (!ctx->add_or_update_icon()) {
        DestroyWindow(ctx->hwnd);
        delete ctx;
        return ZB_WIN_ERR_INTERNAL;
    }

    *out_handle = ctx;
    return ZB_WIN_OK;
#else
    (void)tooltip_utf8;
    (void)on_command;
    (void)user_ctx;
    (void)zb::win_tray::kCmdOpenUi;
    (void)zb::win_tray::kCmdDisconnect;
    (void)zb::win_tray::kCmdExit;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_tray_set_status(void* handle, uint8_t state, const char* tooltip_utf8) {
    if (handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_tray::WinTrayContext*>(handle);
    ctx->state = state;
    if (tooltip_utf8 != nullptr) {
        ctx->set_tooltip_utf8(tooltip_utf8);
    }
    return ctx->add_or_update_icon() ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
#else
    (void)state;
    (void)tooltip_utf8;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_tray_poll_events(void* handle) {
    if (handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_tray::WinTrayContext*>(handle);
    // Cache HWND before dispatching messages so reentrant destruction inside a
    // tray command callback can never cause a use-after-free on ctx.
    const HWND hwnd = ctx->hwnd;
    if (hwnd == nullptr || IsWindow(hwnd) == FALSE) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    MSG msg{};
    while (IsWindow(hwnd) != FALSE && PeekMessageW(&msg, hwnd, 0, 0, PM_REMOVE) != FALSE) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    return ZB_WIN_OK;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

void zb_win_tray_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_tray::WinTrayContext*>(handle);
    if (ctx->icon_added) {
        (void)Shell_NotifyIconW(NIM_DELETE, &ctx->nid);
        ctx->icon_added = false;
    }
    if (ctx->hwnd != nullptr) {
        (void)DestroyWindow(ctx->hwnd);
        ctx->hwnd = nullptr;
    }
    delete ctx;
#endif
}

} // extern "C"
