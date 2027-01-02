#include "zb_native_win.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <mutex>
#include <new>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#endif

namespace zb::win_sys {

constexpr uint32_t kNormCoordMax = 1'000'000u;
constexpr uint32_t kWinAbsMax = 65535u;
constexpr uint8_t kMaxMouseButtons = 5u;
constexpr uint8_t kMaxGamepadSlots = 4u;
constexpr size_t kMaxKeySlots = 512u; // [0..255] standard scancodes, [256..511] extended (0xE0)

struct KeyStateTracker {
    std::array<uint64_t, 8> key_bits{};
    std::array<uint16_t, kMaxKeySlots> key_order{};
    uint16_t key_count = 0;

    uint8_t mouse_mask = 0;
    std::array<uint8_t, kMaxMouseButtons> mouse_order{};
    uint8_t mouse_count = 0;

    static constexpr uint16_t kPauseEncodedSlot = 0x01FFu;
    static constexpr uint16_t kWinScancodePause = 0xE11Du;

    static constexpr uint16_t encode_key(uint16_t scancode, bool extended) noexcept {
        if (scancode == kWinScancodePause) {
            return kPauseEncodedSlot;
        }
        return static_cast<uint16_t>((scancode & 0x00FFu) | (extended ? 0x0100u : 0x0000u));
    }

    static constexpr uint16_t decode_scancode(uint16_t encoded) noexcept {
        if (encoded == kPauseEncodedSlot) {
            return kWinScancodePause;
        }
        return static_cast<uint16_t>(encoded & 0x00FFu);
    }

    static constexpr bool decode_extended(uint16_t encoded) noexcept {
        if (encoded == kPauseEncodedSlot) {
            return false;
        }
        return (encoded & 0x0100u) != 0;
    }

    void set_key(uint16_t scancode, bool extended, bool pressed) noexcept {
        const uint16_t encoded = encode_key(scancode, extended);
        const size_t word_idx = static_cast<size_t>(encoded >> 6u);
        const uint64_t bit = uint64_t{1} << (encoded & 63u);

        if (pressed) {
            if ((key_bits[word_idx] & bit) == 0) {
                key_bits[word_idx] |= bit;
                if (key_count < kMaxKeySlots) {
                    key_order[key_count++] = encoded;
                }
            }
        } else {
            if ((key_bits[word_idx] & bit) != 0) {
                key_bits[word_idx] &= ~bit;
                for (uint16_t i = 0; i < key_count; ++i) {
                    if (key_order[i] == encoded) {
                        for (uint16_t j = i; j + 1 < key_count; ++j) {
                            key_order[j] = key_order[j + 1];
                        }
                        --key_count;
                        break;
                    }
                }
            }
        }
    }

    void set_mouse_button(uint8_t button, bool pressed) noexcept {
        if (button >= kMaxMouseButtons) {
            return;
        }
        const uint8_t bit = static_cast<uint8_t>(1u << button);
        if (pressed) {
            if ((mouse_mask & bit) == 0) {
                mouse_mask |= bit;
                if (mouse_count < kMaxMouseButtons) {
                    mouse_order[mouse_count++] = button;
                }
            }
        } else {
            if ((mouse_mask & bit) != 0) {
                mouse_mask &= static_cast<uint8_t>(~bit);
                for (uint8_t i = 0; i < mouse_count; ++i) {
                    if (mouse_order[i] == button) {
                        for (uint8_t j = i; j + 1 < mouse_count; ++j) {
                            mouse_order[j] = mouse_order[j + 1];
                        }
                        --mouse_count;
                        break;
                    }
                }
            }
        }
    }

    void drain_reverse(
        std::array<uint16_t, kMaxKeySlots>& out_keys,
        uint16_t& out_key_count,
        std::array<uint8_t, kMaxMouseButtons>& out_buttons,
        uint8_t& out_button_count
    ) noexcept {
        out_key_count = 0;
        for (uint16_t i = key_count; i > 0; --i) {
            out_keys[out_key_count++] = key_order[i - 1];
        }
        // Defensive sweep of key_bits in case order array ever desynced.
        for (size_t w = 0; w < key_bits.size(); ++w) {
            uint64_t bits = key_bits[w];
            while (bits != 0) {
                const uint64_t lsb = bits & (~bits + 1u);
                unsigned bit_idx = 0;
                uint64_t probe = lsb;
                while ((probe >>= 1u) != 0) {
                    ++bit_idx;
                }
                const uint16_t encoded = static_cast<uint16_t>((w << 6u) | bit_idx);
                bool already_present = false;
                for (uint16_t k = 0; k < out_key_count; ++k) {
                    if (out_keys[k] == encoded) {
                        already_present = true;
                        break;
                    }
                }
                if (!already_present && out_key_count < kMaxKeySlots) {
                    out_keys[out_key_count++] = encoded;
                }
                bits &= (bits - 1u);
            }
            key_bits[w] = 0;
        }
        key_count = 0;

        out_button_count = 0;
        for (uint8_t i = mouse_count; i > 0; --i) {
            out_buttons[out_button_count++] = mouse_order[i - 1];
        }
        for (uint8_t b = 0; b < kMaxMouseButtons; ++b) {
            if ((mouse_mask & static_cast<uint8_t>(1u << b)) != 0) {
                bool already_present = false;
                for (uint8_t k = 0; k < out_button_count; ++k) {
                    if (out_buttons[k] == b) {
                        already_present = true;
                        break;
                    }
                }
                if (!already_present && out_button_count < kMaxMouseButtons) {
                    out_buttons[out_button_count++] = b;
                }
            }
        }
        mouse_mask = 0;
        mouse_count = 0;
    }
};

// Pure math helper converting normalized [0..=1_000_000] coordinates into
// Windows MOUSEEVENTF_VIRTUALDESK [0..=65535] coordinates using physical
// virtual screen dimensions (DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).
inline int32_t norm_to_win_virtualdesk(uint32_t norm_coord, int32_t virtual_span_px) noexcept {
    const uint32_t clamped = std::min(norm_coord, kNormCoordMax);
    if (virtual_span_px > 1) {
        const double max_px = static_cast<double>(virtual_span_px - 1);
        const double phys_offset = (static_cast<double>(clamped) / static_cast<double>(kNormCoordMax)) * max_px;
        const double scaled = (phys_offset * static_cast<double>(kWinAbsMax)) / max_px;
        const double rounded = std::floor(scaled + 0.5);
        return static_cast<int32_t>(std::clamp(rounded, 0.0, static_cast<double>(kWinAbsMax)));
    }
    const uint64_t scaled = (static_cast<uint64_t>(clamped) * kWinAbsMax + (kNormCoordMax / 2u)) / kNormCoordMax;
    return static_cast<int32_t>(std::min<uint64_t>(scaled, kWinAbsMax));
}

// ViGEm XUSB_REPORT binary ABI layout (12 bytes).
#pragma pack(push, 1)
struct XusbReport {
    uint16_t wButtons;
    uint8_t bLeftTrigger;
    uint8_t bRightTrigger;
    int16_t sThumbLX;
    int16_t sThumbLY;
    int16_t sThumbRX;
    int16_t sThumbRY;
};
#pragma pack(pop)
static_assert(sizeof(XusbReport) == 12, "XusbReport must match ViGEm XUSB_REPORT ABI (12 bytes)");

inline XusbReport build_xusb_report(
    uint32_t buttons,
    uint16_t lt,
    uint16_t rt,
    int16_t lx,
    int16_t ly,
    int16_t rx,
    int16_t ry
) noexcept {
    XusbReport report{};
    // Standard ZeroBound gamepad button bits [0..10, 12..15] map 1:1 to XUSB_BUTTON flags.
    report.wButtons = static_cast<uint16_t>(buttons & 0xF7FFu);
    report.bLeftTrigger = static_cast<uint8_t>(lt >> 8u);
    report.bRightTrigger = static_cast<uint8_t>(rt >> 8u);
    report.sThumbLX = lx;
    report.sThumbLY = ly;
    report.sThumbRX = rx;
    report.sThumbRY = ry;
    return report;
}

// Lock-free atomic rumble slot:
// bits [63..32]: monotonic sequence counter
// bits [31..24]: dirty flag (1 = unread update)
// bits [23..16]: led_number (0..3)
// bits [15..8] : small_motor (0..255)
// bits [7..0]  : large_motor (0..255)
struct AtomicRumbleState {
    std::atomic<uint64_t> packed{0};

    void store_from_callback(uint8_t large_motor, uint8_t small_motor, uint8_t led_number) noexcept {
        const uint64_t prev = packed.load(std::memory_order_relaxed);
        const uint64_t next_seq = ((prev >> 32u) + 1u) & 0xFFFFFFFFull;
        const uint64_t payload =
            (next_seq << 32u) |
            (uint64_t{1} << 24u) |
            (static_cast<uint64_t>(led_number) << 16u) |
            (static_cast<uint64_t>(small_motor) << 8u) |
            static_cast<uint64_t>(large_motor);
        packed.store(payload, std::memory_order_release);
    }

    bool poll_and_clear(uint16_t* out_large, uint16_t* out_small, uint8_t* out_led) noexcept {
        uint64_t cur = packed.load(std::memory_order_acquire);
        while ((cur & (uint64_t{1} << 24u)) != 0) {
            const uint64_t cleared = cur & ~(uint64_t{1} << 24u);
            if (packed.compare_exchange_weak(
                    cur,
                    cleared,
                    std::memory_order_acq_rel,
                    std::memory_order_acquire
                )) {
                const uint8_t large8 = static_cast<uint8_t>(cur & 0xFFu);
                const uint8_t small8 = static_cast<uint8_t>((cur >> 8u) & 0xFFu);
                const uint8_t led = static_cast<uint8_t>((cur >> 16u) & 0xFFu);
                if (out_large != nullptr) {
                    *out_large = static_cast<uint16_t>(static_cast<uint32_t>(large8) * 257u);
                }
                if (out_small != nullptr) {
                    *out_small = static_cast<uint16_t>(static_cast<uint32_t>(small8) * 257u);
                }
                if (out_led != nullptr) {
                    *out_led = led;
                }
                return true;
            }
        }
        return false;
    }

    void reset() noexcept {
        packed.store(0, std::memory_order_release);
    }
};

#ifdef _WIN32

using PVigemClient = void*;
using PVigemTarget = void*;
using VigemError = uint32_t;

constexpr VigemError kVigemErrorNone = 0x20000000u;
constexpr VigemError kVigemErrorBusNotFound = 0xE0000001u;
constexpr VigemError kVigemErrorNoFreeSlot = 0xE0000002u;
constexpr VigemError kVigemErrorBusVersionMismatch = 0xE0000008u;
constexpr VigemError kVigemErrorBusAlreadyConnected = 0xE0000012u;

using PfnVigemX360Notification = void(CALLBACK*)(
    PVigemClient client,
    PVigemTarget target,
    uint8_t large_motor,
    uint8_t small_motor,
    uint8_t led_number,
    void* user_data
);

using PfnVigemAlloc = PVigemClient(__cdecl*)();
using PfnVigemFree = void(__cdecl*)(PVigemClient);
using PfnVigemConnect = VigemError(__cdecl*)(PVigemClient);
using PfnVigemDisconnect = void(__cdecl*)(PVigemClient);
using PfnVigemTargetX360Alloc = PVigemTarget(__cdecl*)();
using PfnVigemTargetFree = void(__cdecl*)(PVigemTarget);
using PfnVigemTargetAdd = VigemError(__cdecl*)(PVigemClient, PVigemTarget);
using PfnVigemTargetRemove = VigemError(__cdecl*)(PVigemClient, PVigemTarget);
using PfnVigemTargetX360Update = VigemError(__cdecl*)(PVigemClient, PVigemTarget, XusbReport);
using PfnVigemTargetX360RegisterNotification = VigemError(__cdecl*)(
    PVigemClient,
    PVigemTarget,
    PfnVigemX360Notification,
    void*
);
using PfnVigemTargetX360UnregisterNotification = void(__cdecl*)(PVigemTarget);

using PfnSetThreadDpiAwarenessContext = DPI_AWARENESS_CONTEXT(WINAPI*)(DPI_AWARENESS_CONTEXT);

class ScopedPerMonitorV2Dpi {
public:
    ScopedPerMonitorV2Dpi() noexcept : fn_(resolve_fn()) {
        if (fn_ != nullptr) {
            prev_ = fn_(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    ~ScopedPerMonitorV2Dpi() noexcept {
        if (fn_ != nullptr && prev_ != nullptr) {
            fn_(prev_);
        }
    }

    ScopedPerMonitorV2Dpi(const ScopedPerMonitorV2Dpi&) = delete;
    ScopedPerMonitorV2Dpi& operator=(const ScopedPerMonitorV2Dpi&) = delete;

private:
    static PfnSetThreadDpiAwarenessContext resolve_fn() noexcept {
        static const PfnSetThreadDpiAwarenessContext cached = []() noexcept -> PfnSetThreadDpiAwarenessContext {
            HMODULE user32 = GetModuleHandleW(L"user32.dll");
            if (user32 == nullptr) {
                return nullptr;
            }
            return reinterpret_cast<PfnSetThreadDpiAwarenessContext>(
                GetProcAddress(user32, "SetThreadDpiAwarenessContext")
            );
        }();
        return cached;
    }

    PfnSetThreadDpiAwarenessContext fn_ = nullptr;
    DPI_AWARENESS_CONTEXT prev_ = nullptr;
};

struct VigemApi {
    HMODULE dll = nullptr;
    PfnVigemAlloc alloc = nullptr;
    PfnVigemFree free_client = nullptr;
    PfnVigemConnect connect = nullptr;
    PfnVigemDisconnect disconnect = nullptr;
    PfnVigemTargetX360Alloc target_x360_alloc = nullptr;
    PfnVigemTargetFree target_free = nullptr;
    PfnVigemTargetAdd target_add = nullptr;
    PfnVigemTargetRemove target_remove = nullptr;
    PfnVigemTargetX360Update target_x360_update = nullptr;
    PfnVigemTargetX360RegisterNotification target_x360_register_notification = nullptr;
    PfnVigemTargetX360UnregisterNotification target_x360_unregister_notification = nullptr;

    bool load() noexcept {
        if (dll != nullptr) {
            return true;
        }
        HMODULE mod = LoadLibraryW(L"ViGEmClient.dll");
        if (mod == nullptr) {
            return false;
        }

        auto load_sym = [mod](const char* name) noexcept -> FARPROC {
            return GetProcAddress(mod, name);
        };

        alloc = reinterpret_cast<PfnVigemAlloc>(load_sym("vigem_alloc"));
        free_client = reinterpret_cast<PfnVigemFree>(load_sym("vigem_free"));
        connect = reinterpret_cast<PfnVigemConnect>(load_sym("vigem_connect"));
        disconnect = reinterpret_cast<PfnVigemDisconnect>(load_sym("vigem_disconnect"));
        target_x360_alloc = reinterpret_cast<PfnVigemTargetX360Alloc>(load_sym("vigem_target_x360_alloc"));
        target_free = reinterpret_cast<PfnVigemTargetFree>(load_sym("vigem_target_free"));
        target_add = reinterpret_cast<PfnVigemTargetAdd>(load_sym("vigem_target_add"));
        target_remove = reinterpret_cast<PfnVigemTargetRemove>(load_sym("vigem_target_remove"));
        target_x360_update = reinterpret_cast<PfnVigemTargetX360Update>(load_sym("vigem_target_x360_update"));
        target_x360_register_notification = reinterpret_cast<PfnVigemTargetX360RegisterNotification>(
            load_sym("vigem_target_x360_register_notification")
        );
        target_x360_unregister_notification = reinterpret_cast<PfnVigemTargetX360UnregisterNotification>(
            load_sym("vigem_target_x360_unregister_notification")
        );

        if (alloc == nullptr || free_client == nullptr || connect == nullptr ||
            disconnect == nullptr || target_x360_alloc == nullptr || target_free == nullptr ||
            target_add == nullptr || target_remove == nullptr || target_x360_update == nullptr) {
            FreeLibrary(mod);
            reset_pointers();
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
        reset_pointers();
    }

private:
    void reset_pointers() noexcept {
        alloc = nullptr;
        free_client = nullptr;
        connect = nullptr;
        disconnect = nullptr;
        target_x360_alloc = nullptr;
        target_free = nullptr;
        target_add = nullptr;
        target_remove = nullptr;
        target_x360_update = nullptr;
        target_x360_register_notification = nullptr;
        target_x360_unregister_notification = nullptr;
    }
};

struct VigemSlot {
    PVigemTarget target = nullptr;
    bool notification_registered = false;
    AtomicRumbleState rumble{};
};

// ViGEm driver pool callback: strictly lock-free & zero allocation.
static void CALLBACK on_x360_rumble_notification(
    PVigemClient /*client*/,
    PVigemTarget /*target*/,
    uint8_t large_motor,
    uint8_t small_motor,
    uint8_t led_number,
    void* user_data
) noexcept {
    if (user_data == nullptr) {
        return;
    }
    auto* slot = static_cast<VigemSlot*>(user_data);
    slot->rumble.store_from_callback(large_motor, small_motor, led_number);
}

struct WinInputContext {
    std::mutex state_mutex;
    KeyStateTracker tracker{};

    std::mutex vigem_mutex;
    VigemApi vigem_api{};
    PVigemClient vigem_client = nullptr;
    bool vigem_connected = false;
    std::array<VigemSlot, kMaxGamepadSlots> vigem_slots{};

    ZbWinStatus ensure_vigem_client_locked() noexcept {
        if (vigem_connected && vigem_client != nullptr) {
            return ZB_WIN_OK;
        }
        if (!vigem_api.load()) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }
        if (vigem_client == nullptr) {
            vigem_client = vigem_api.alloc();
            if (vigem_client == nullptr) {
                return ZB_WIN_ERR_OUT_OF_MEMORY;
            }
        }
        const VigemError err = vigem_api.connect(vigem_client);
        if (err == kVigemErrorNone || err == kVigemErrorBusAlreadyConnected) {
            vigem_connected = true;
            return ZB_WIN_OK;
        }
        vigem_api.free_client(vigem_client);
        vigem_client = nullptr;
        vigem_connected = false;
        if (err == kVigemErrorBusNotFound) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }
        if (err == kVigemErrorBusVersionMismatch) {
            return ZB_WIN_ERR_UNSUPPORTED;
        }
        return ZB_WIN_ERR_INTERNAL;
    }

    void remove_slot_locked(uint8_t slot_index) noexcept {
        if (slot_index >= kMaxGamepadSlots) {
            return;
        }
        VigemSlot& slot = vigem_slots[slot_index];
        if (slot.target == nullptr) {
            slot.rumble.reset();
            return;
        }
        if (slot.notification_registered && vigem_api.target_x360_unregister_notification != nullptr) {
            vigem_api.target_x360_unregister_notification(slot.target);
            slot.notification_registered = false;
        }
        if (vigem_connected && vigem_client != nullptr && vigem_api.target_remove != nullptr) {
            vigem_api.target_remove(vigem_client, slot.target);
        }
        if (vigem_api.target_free != nullptr) {
            vigem_api.target_free(slot.target);
        }
        slot.target = nullptr;
        slot.rumble.reset();
    }

    void teardown_all_vigem() noexcept {
        std::lock_guard<std::mutex> lock(vigem_mutex);
        for (uint8_t i = 0; i < kMaxGamepadSlots; ++i) {
            remove_slot_locked(i);
        }
        if (vigem_client != nullptr) {
            if (vigem_connected && vigem_api.disconnect != nullptr) {
                vigem_api.disconnect(vigem_client);
            }
            if (vigem_api.free_client != nullptr) {
                vigem_api.free_client(vigem_client);
            }
            vigem_client = nullptr;
            vigem_connected = false;
        }
        vigem_api.unload();
    }
};

static bool fill_mouse_button_input(uint8_t button, bool pressed, INPUT& out_input) noexcept {
    std::memset(&out_input, 0, sizeof(out_input));
    out_input.type = INPUT_MOUSE;
    switch (button) {
        case 0: // Left
            out_input.mi.dwFlags = pressed ? MOUSEEVENTF_LEFTDOWN : MOUSEEVENTF_LEFTUP;
            return true;
        case 1: // Right
            out_input.mi.dwFlags = pressed ? MOUSEEVENTF_RIGHTDOWN : MOUSEEVENTF_RIGHTUP;
            return true;
        case 2: // Middle
            out_input.mi.dwFlags = pressed ? MOUSEEVENTF_MIDDLEDOWN : MOUSEEVENTF_MIDDLEUP;
            return true;
        case 3: // X1
            out_input.mi.dwFlags = pressed ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            out_input.mi.mouseData = XBUTTON1;
            return true;
        case 4: // X2
            out_input.mi.dwFlags = pressed ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            out_input.mi.mouseData = XBUTTON2;
            return true;
        default:
            return false;
    }
}

static void fill_key_input(uint16_t scancode, bool extended, bool pressed, INPUT& out_input) noexcept {
    std::memset(&out_input, 0, sizeof(out_input));
    out_input.type = INPUT_KEYBOARD;
    // Pause/Break (`0xE11D`) cannot be emitted with a single 8-bit `KEYEVENTF_SCANCODE`
    // because truncating `0xE11D & 0xFF` produces `0x1D` (Left Control). Dispatch via `VK_PAUSE`.
    if (scancode == KeyStateTracker::kWinScancodePause) {
        out_input.ki.wVk = VK_PAUSE;
        out_input.ki.wScan = 0x45u;
        out_input.ki.dwFlags = pressed ? 0u : KEYEVENTF_KEYUP;
        return;
    }
    out_input.ki.wVk = 0;
    out_input.ki.wScan = static_cast<WORD>(scancode & 0x00FFu);
    DWORD flags = KEYEVENTF_SCANCODE;
    if (extended) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if (!pressed) {
        flags |= KEYEVENTF_KEYUP;
    }
    out_input.ki.dwFlags = flags;
}

#endif // _WIN32

} // namespace zb::win_sys

extern "C" {

ZbWinStatus zb_win_input_create(void** out_handle) {
    if (out_handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

#ifdef _WIN32
    // Ensure process/thread DPI awareness is Per-Monitor V2 so virtual screen
    // metrics reflect exact unscaled physical pixels across heterogenous DPI displays.
    zb::win_sys::ScopedPerMonitorV2Dpi dpi_probe;
    auto* ctx = new (std::nothrow) zb::win_sys::WinInputContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }
    *out_handle = ctx;
    return ZB_WIN_OK;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_input_send_mouse_abs(void* handle, uint32_t norm_x, uint32_t norm_y) {
    if (handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    zb::win_sys::ScopedPerMonitorV2Dpi dpi_guard;
    const int32_t v_width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    const int32_t v_height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    const int32_t win_x = zb::win_sys::norm_to_win_virtualdesk(norm_x, v_width);
    const int32_t win_y = zb::win_sys::norm_to_win_virtualdesk(norm_y, v_height);

    INPUT inp{};
    inp.type = INPUT_MOUSE;
    inp.mi.dx = static_cast<LONG>(win_x);
    inp.mi.dy = static_cast<LONG>(win_y);
    inp.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    if (SendInput(1, &inp, sizeof(INPUT)) != 1) {
        return ZB_WIN_ERR_ACCESS_LOST;
    }
    return ZB_WIN_OK;
#else
    (void)zb::win_sys::norm_to_win_virtualdesk(norm_x, 1920);
    (void)zb::win_sys::norm_to_win_virtualdesk(norm_y, 1080);
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_input_send_mouse_rel(void* handle, int16_t dx, int16_t dy) {
    if (handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    if (dx == 0 && dy == 0) {
        return ZB_WIN_OK;
    }

    INPUT inp{};
    inp.type = INPUT_MOUSE;
    inp.mi.dx = static_cast<LONG>(dx);
    inp.mi.dy = static_cast<LONG>(dy);
    // Relative movement strictly omits MOUSEEVENTF_ABSOLUTE so games read raw deltas.
    inp.mi.dwFlags = MOUSEEVENTF_MOVE;

    if (SendInput(1, &inp, sizeof(INPUT)) != 1) {
        return ZB_WIN_ERR_ACCESS_LOST;
    }
    return ZB_WIN_OK;
#else
    (void)dx;
    (void)dy;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_input_send_mouse_button(void* handle, uint8_t button, bool pressed) {
    if (handle == nullptr || button >= zb::win_sys::kMaxMouseButtons) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    INPUT inp{};
    if (!zb::win_sys::fill_mouse_button_input(button, pressed, inp)) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

    {
        std::lock_guard<std::mutex> lock(ctx->state_mutex);
        ctx->tracker.set_mouse_button(button, pressed);
    }

    if (SendInput(1, &inp, sizeof(INPUT)) != 1) {
        return ZB_WIN_ERR_ACCESS_LOST;
    }
    return ZB_WIN_OK;
#else
    (void)pressed;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_input_send_key(void* handle, uint16_t scancode, bool extended, bool pressed) {
    if (handle == nullptr || (scancode & 0x00FFu) == 0u) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    INPUT inp{};
    zb::win_sys::fill_key_input(scancode, extended, pressed, inp);

    {
        std::lock_guard<std::mutex> lock(ctx->state_mutex);
        ctx->tracker.set_key(scancode, extended, pressed);
    }

    if (SendInput(1, &inp, sizeof(INPUT)) != 1) {
        return ZB_WIN_ERR_ACCESS_LOST;
    }
    return ZB_WIN_OK;
#else
    (void)extended;
    (void)pressed;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_input_release_all(void* handle) {
    if (handle == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    std::array<uint16_t, zb::win_sys::kMaxKeySlots> keys_to_release{};
    uint16_t key_count = 0;
    std::array<uint8_t, zb::win_sys::kMaxMouseButtons> buttons_to_release{};
    uint8_t button_count = 0;

    {
        std::lock_guard<std::mutex> lock(ctx->state_mutex);
        ctx->tracker.drain_reverse(keys_to_release, key_count, buttons_to_release, button_count);
    }

    // Flush in fixed 64-entry stack chunks: zero heap allocation on watchdog release path.
    constexpr size_t kChunkSize = 64u;
    std::array<INPUT, kChunkSize> batch{};
    size_t batch_len = 0;
    ZbWinStatus status = ZB_WIN_OK;

    auto flush_batch = [&]() noexcept {
        if (batch_len == 0) {
            return;
        }
        const UINT sent = SendInput(static_cast<UINT>(batch_len), batch.data(), sizeof(INPUT));
        if (sent != static_cast<UINT>(batch_len)) {
            status = ZB_WIN_ERR_ACCESS_LOST;
        }
        batch_len = 0;
    };

    for (uint16_t i = 0; i < key_count; ++i) {
        const uint16_t encoded = keys_to_release[i];
        zb::win_sys::fill_key_input(
            zb::win_sys::KeyStateTracker::decode_scancode(encoded),
            zb::win_sys::KeyStateTracker::decode_extended(encoded),
            false,
            batch[batch_len++]
        );
        if (batch_len == kChunkSize) {
            flush_batch();
        }
    }

    for (uint8_t i = 0; i < button_count; ++i) {
        if (zb::win_sys::fill_mouse_button_input(buttons_to_release[i], false, batch[batch_len])) {
            ++batch_len;
            if (batch_len == kChunkSize) {
                flush_batch();
            }
        }
    }

    flush_batch();
    return status;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_vigem_ensure(void* handle, uint8_t slot_index) {
    if (handle == nullptr || slot_index >= zb::win_sys::kMaxGamepadSlots) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->vigem_mutex);

    const ZbWinStatus client_status = ctx->ensure_vigem_client_locked();
    if (client_status != ZB_WIN_OK) {
        return client_status;
    }

    zb::win_sys::VigemSlot& slot = ctx->vigem_slots[slot_index];
    if (slot.target != nullptr) {
        return ZB_WIN_OK;
    }

    zb::win_sys::PVigemTarget target = ctx->vigem_api.target_x360_alloc();
    if (target == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }

    const zb::win_sys::VigemError add_err = ctx->vigem_api.target_add(ctx->vigem_client, target);
    if (add_err != zb::win_sys::kVigemErrorNone) {
        ctx->vigem_api.target_free(target);
        if (add_err == zb::win_sys::kVigemErrorBusNotFound) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }
        if (add_err == zb::win_sys::kVigemErrorNoFreeSlot) {
            return ZB_WIN_ERR_OUT_OF_MEMORY;
        }
        return ZB_WIN_ERR_INTERNAL;
    }

    slot.target = target;
    slot.rumble.reset();
    slot.notification_registered = false;

    if (ctx->vigem_api.target_x360_register_notification != nullptr &&
        ctx->vigem_api.target_x360_unregister_notification != nullptr) {
        const zb::win_sys::VigemError notif_err = ctx->vigem_api.target_x360_register_notification(
            ctx->vigem_client,
            target,
            &zb::win_sys::on_x360_rumble_notification,
            &slot
        );
        if (notif_err == zb::win_sys::kVigemErrorNone) {
            slot.notification_registered = true;
        }
    }

    return ZB_WIN_OK;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_vigem_report(
    void* handle,
    uint8_t slot_index,
    uint32_t buttons,
    uint16_t lt,
    uint16_t rt,
    int16_t lx,
    int16_t ly,
    int16_t rx,
    int16_t ry
) {
    if (handle == nullptr || slot_index >= zb::win_sys::kMaxGamepadSlots) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

    const zb::win_sys::XusbReport report = zb::win_sys::build_xusb_report(
        buttons, lt, rt, lx, ly, rx, ry
    );

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->vigem_mutex);

    if (!ctx->vigem_connected || ctx->vigem_client == nullptr) {
        return ZB_WIN_ERR_DRIVER_MISSING;
    }

    zb::win_sys::VigemSlot& slot = ctx->vigem_slots[slot_index];
    if (slot.target == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

    const zb::win_sys::VigemError err =
        ctx->vigem_api.target_x360_update(ctx->vigem_client, slot.target, report);
    if (err != zb::win_sys::kVigemErrorNone) {
        return ZB_WIN_ERR_INTERNAL;
    }
    return ZB_WIN_OK;
#else
    (void)report;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_vigem_remove(void* handle, uint8_t slot_index) {
    if (handle == nullptr || slot_index >= zb::win_sys::kMaxGamepadSlots) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->vigem_mutex);
    ctx->remove_slot_locked(slot_index);
    return ZB_WIN_OK;
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

// Lock-free rumble poll helper for outbound Channel 0x03 GamepadRumble forwarding.
bool zb_win_vigem_poll_rumble(
    void* handle,
    uint8_t slot_index,
    uint16_t* out_large_motor,
    uint16_t* out_small_motor,
    uint8_t* out_led
) {
    if (handle == nullptr || slot_index >= zb::win_sys::kMaxGamepadSlots) {
        return false;
    }

#ifdef _WIN32
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    return ctx->vigem_slots[slot_index].rumble.poll_and_clear(
        out_large_motor,
        out_small_motor,
        out_led
    );
#else
    (void)out_large_motor;
    (void)out_small_motor;
    (void)out_led;
    return false;
#endif
}

void zb_win_input_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }

#ifdef _WIN32
    // Guarantee zero stuck keys and zero ghost virtual gamepads on teardown.
    (void)zb_win_input_release_all(handle);
    auto* ctx = static_cast<zb::win_sys::WinInputContext*>(handle);
    ctx->teardown_all_vigem();
    delete ctx;
#endif
}

} // extern "C"
