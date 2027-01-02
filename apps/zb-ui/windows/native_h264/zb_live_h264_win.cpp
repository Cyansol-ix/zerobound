// ZeroBound Windows Live Hardware H.264 Engine (zb_live_h264.dll):
// 1. Host Capture & Encode: DXGI Desktop Duplication + GPU VideoProcessor NV12 + MF H.264 MFT.
// 2. Client Zero-Copy GPU Viewer: Dedicated C++ Winsock TCP thread + D3D11VA/DXVA2 Hardware
//    H.264 Decode (IMFDXGIDeviceManager) -> GPU ID3D11VideoProcessor (NV12 -> BGRA8) ->
//    IDXGISwapChain1 (FLIP_DISCARD | ALLOW_TEARING, MaximumFrameLatency = 1) on native child
//    HWND with sub-millisecond native Win32 mouse/wheel/keyboard forwarding.
// 3. Fallback RGBA decoder API preserved for compatibility.

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <windowsx.h>
#include <imm.h>
#include <shellapi.h>
#include <shlobj.h>
#include <shlguid.h>
#include <exdisp.h>
#include <oleauto.h>
#include <timeapi.h>
#include <setupapi.h>
#include <d3d11_1.h>
#include <d3dcompiler.h>
#include <dxgi1_5.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <codecapi.h>
#include <wmcodecdsp.h>
#include <wincodec.h>
#ifdef _MSC_VER
#pragma comment(lib, "windowscodecs.lib")
#endif
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <functiondiscoverykeys_devpkey.h>
#include <mmreg.h>
#include <avrt.h>
#include <wrl/client.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <utility>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {

struct ZbProcessPowerThrottlingState {
    ULONG Version;
    ULONG ControlMask;
    ULONG StateMask;
};

struct ThreadHiResTimer {
    HANDLE handle = nullptr;
    ThreadHiResTimer() {
        constexpr DWORD kHighResFlag = 0x00000002;  // CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
        handle = CreateWaitableTimerExW(nullptr, nullptr, kHighResFlag, TIMER_ALL_ACCESS);
        if (!handle) {
            handle = CreateWaitableTimerW(nullptr, TRUE, nullptr);
        }
    }
    ~ThreadHiResTimer() {
        if (handle) CloseHandle(handle);
    }
};

void SleepMicrosecondsHiRes(int64_t wait_us) {
    if (wait_us <= 0) return;
    LARGE_INTEGER freq{}, start{}, now{};
    QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&start);
    const int64_t target_ticks = start.QuadPart + (wait_us * freq.QuadPart) / 1000000LL;

    thread_local ThreadHiResTimer timer;
    if (wait_us >= 100 && timer.handle) {
        // Always yield CPU via kernel high-res waitable timer (0.5ms resolution) with ZERO
        // busy-spin for waits <= 1000us (covers HW MFT waits & idle ticks!).
        const int64_t sleep_us = (wait_us > 1000) ? (wait_us - 400) : wait_us;
        LARGE_INTEGER due{};
        due.QuadPart = -(sleep_us * 10LL);
        if (SetWaitableTimer(timer.handle, &due, 0, nullptr, nullptr, FALSE)) {
            WaitForSingleObject(timer.handle, 50);
        }
        if (wait_us <= 1000) return;
    }
    for (;;) {
        QueryPerformanceCounter(&now);
        if (now.QuadPart >= target_ticks) break;
        SwitchToThread();
    }
}

std::once_flag g_mf_once;
void EnsureMfStarted() {
    std::call_once(g_mf_once, []() {
        // Critical on Windows 11: windowless host processes (`zb-agent.exe`) have timeBeginPeriod(1)
        // ignored and throttled back to 15.625ms ticks (capping FPS at 32!) unless EcoQoS and
        // PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION are explicitly disabled.
        using SetProcessInfoFn = BOOL(WINAPI*)(HANDLE, int, LPVOID, DWORD);
        if (auto* fn = reinterpret_cast<SetProcessInfoFn>(
                GetProcAddress(GetModuleHandleW(L"kernel32.dll"), "SetProcessInformation"))) {
            ZbProcessPowerThrottlingState ppts{};
            ppts.Version = 1;
            ppts.ControlMask = 0x1u | 0x4u;  // EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION
            ppts.StateMask = 0;              // Disable both throttles!
            fn(GetCurrentProcess(), 4, &ppts, sizeof(ppts));
        }
        timeBeginPeriod(1);
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

std::once_flag g_wsa_once;
void EnsureWsaStarted() {
    std::call_once(g_wsa_once, []() {
        WSADATA wsa{};
        WSAStartup(MAKEWORD(2, 2), &wsa);
    });
}

UINT QueryWindowDpi(HWND hwnd) {
    using GetDpiForWindowFn = UINT(WINAPI*)(HWND);
    static GetDpiForWindowFn fn = reinterpret_cast<GetDpiForWindowFn>(
        GetProcAddress(GetModuleHandleW(L"user32.dll"), "GetDpiForWindow"));
    if (fn && hwnd) {
        UINT dpi = fn(hwnd);
        if (dpi >= 72 && dpi <= 480) return dpi;
    }
    return 96;
}

inline uint8_t ClampU8(int v) {
    return static_cast<uint8_t>(v < 0 ? 0 : (v > 255 ? 255 : v));
}

// Fast 2-pixel-at-a-time BT.709 NV12 -> RGBA8888 conversion (for fallback decoder API).
void ConvertNv12ToRgba(
    const uint8_t* nv12,
    uint32_t stride,
    uint32_t uv_offset,
    uint32_t w,
    uint32_t h,
    uint8_t* rgba) {
    const uint8_t* y_plane = nv12;
    const uint8_t* uv_plane = nv12 + uv_offset;
    for (uint32_t y = 0; y < h; ++y) {
        const uint8_t* y_row = y_plane + y * stride;
        const uint8_t* uv_row = uv_plane + (y >> 1) * stride;
        uint8_t* dst = rgba + y * w * 4;
        uint32_t x = 0;
        for (; x + 1 < w; x += 2) {
            const int U = static_cast<int>(uv_row[x]) - 128;
            const int V = static_cast<int>(uv_row[x + 1]) - 128;
            const int r_uv = 459 * V + 128;
            const int g_uv = -55 * U - 136 * V + 128;
            const int b_uv = 541 * U + 128;

            const int y0 = static_cast<int>(y_row[x]) - 16;
            const int c0 = (y0 < 0 ? 0 : y0) * 298;
            dst[0] = ClampU8((c0 + r_uv) >> 8);
            dst[1] = ClampU8((c0 + g_uv) >> 8);
            dst[2] = ClampU8((c0 + b_uv) >> 8);
            dst[3] = 255;

            const int y1 = static_cast<int>(y_row[x + 1]) - 16;
            const int c1 = (y1 < 0 ? 0 : y1) * 298;
            dst[4] = ClampU8((c1 + r_uv) >> 8);
            dst[5] = ClampU8((c1 + g_uv) >> 8);
            dst[6] = ClampU8((c1 + b_uv) >> 8);
            dst[7] = 255;
            dst += 8;
        }
        if (x < w) {
            const int U = static_cast<int>(uv_row[x & ~1u]) - 128;
            const int V = static_cast<int>(uv_row[(x & ~1u) + 1]) - 128;
            const int y0 = static_cast<int>(y_row[x]) - 16;
            const int c0 = (y0 < 0 ? 0 : y0) * 298;
            dst[0] = ClampU8((c0 + 459 * V + 128) >> 8);
            dst[1] = ClampU8((c0 - 55 * U - 136 * V + 128) >> 8);
            dst[2] = ClampU8((c0 + 541 * U + 128) >> 8);
            dst[3] = 255;
        }
    }
}

// Direct PS/2 Set-1 hardware scancode -> USB HID Usage Page 0x07 mapping.
// Works 100% identically even when Windows Chinese/Japanese IME turns WM_KEYDOWN into
// VK_PROCESSKEY (0xE5), guaranteeing A-Z, 0-9, Space, Enter, Backspace, punctuation, F1-F24,
// modifiers, navigation, and Numpad keys NEVER drop!
uint16_t WinScancodeToHid(uint8_t scan, bool extended) {
    if (extended) {
        switch (scan) {
            case 0x1C: return 0x58;  // Keypad Enter
            case 0x1D: return 0xE4;  // RCtrl
            case 0x35: return 0x54;  // Keypad /
            case 0x37: return 0x46;  // PrintScreen
            case 0x38: return 0xE6;  // RAlt
            case 0x45: return 0x53;  // NumLock
            case 0x47: return 0x4A;  // Home
            case 0x48: return 0x52;  // Up Arrow
            case 0x49: return 0x4B;  // PageUp
            case 0x4B: return 0x50;  // Left Arrow
            case 0x4D: return 0x4F;  // Right Arrow
            case 0x4F: return 0x4D;  // End
            case 0x50: return 0x51;  // Down Arrow
            case 0x51: return 0x4E;  // PageDown
            case 0x52: return 0x49;  // Insert
            case 0x53: return 0x4C;  // Delete
            case 0x5B: return 0xE3;  // LWin
            case 0x5C: return 0xE7;  // RWin
            case 0x5D: return 0x65;  // Menu / Apps
            default: return 0;
        }
    }
    switch (scan) {
        case 0x01: return 0x29;  // Escape
        case 0x02: return 0x1E;  // 1
        case 0x03: return 0x1F;  // 2
        case 0x04: return 0x20;  // 3
        case 0x05: return 0x21;  // 4
        case 0x06: return 0x22;  // 5
        case 0x07: return 0x23;  // 6
        case 0x08: return 0x24;  // 7
        case 0x09: return 0x25;  // 8
        case 0x0A: return 0x26;  // 9
        case 0x0B: return 0x27;  // 0
        case 0x0C: return 0x2D;  // -
        case 0x0D: return 0x2E;  // =
        case 0x0E: return 0x2A;  // Backspace
        case 0x0F: return 0x2B;  // Tab
        case 0x10: return 0x14;  // Q
        case 0x11: return 0x1A;  // W
        case 0x12: return 0x08;  // E
        case 0x13: return 0x15;  // R
        case 0x14: return 0x17;  // T
        case 0x15: return 0x1C;  // Y
        case 0x16: return 0x18;  // U
        case 0x17: return 0x0C;  // I
        case 0x18: return 0x12;  // O
        case 0x19: return 0x13;  // P
        case 0x1A: return 0x2F;  // [
        case 0x1B: return 0x30;  // ]
        case 0x1C: return 0x28;  // Enter
        case 0x1D: return 0xE0;  // LCtrl
        case 0x1E: return 0x04;  // A
        case 0x1F: return 0x16;  // S
        case 0x20: return 0x07;  // D
        case 0x21: return 0x09;  // F
        case 0x22: return 0x0A;  // G
        case 0x23: return 0x0B;  // H
        case 0x24: return 0x0D;  // J
        case 0x25: return 0x0E;  // K
        case 0x26: return 0x0F;  // L
        case 0x27: return 0x33;  // ;
        case 0x28: return 0x34;  // '
        case 0x29: return 0x35;  // `
        case 0x2A: return 0xE1;  // LShift
        case 0x2B: return 0x31;  // '\'
        case 0x2C: return 0x1D;  // Z
        case 0x2D: return 0x1B;  // X
        case 0x2E: return 0x06;  // C
        case 0x2F: return 0x19;  // V
        case 0x30: return 0x05;  // B
        case 0x31: return 0x11;  // N
        case 0x32: return 0x10;  // M
        case 0x33: return 0x36;  // ,
        case 0x34: return 0x37;  // .
        case 0x35: return 0x38;  // /
        case 0x36: return 0xE5;  // RShift
        case 0x37: return 0x55;  // Keypad *
        case 0x38: return 0xE2;  // LAlt
        case 0x39: return 0x2C;  // Space
        case 0x3A: return 0x39;  // CapsLock
        case 0x3B: return 0x3A;  // F1
        case 0x3C: return 0x3B;  // F2
        case 0x3D: return 0x3C;  // F3
        case 0x3E: return 0x3D;  // F4
        case 0x3F: return 0x3E;  // F5
        case 0x40: return 0x3F;  // F6
        case 0x41: return 0x40;  // F7
        case 0x42: return 0x41;  // F8
        case 0x43: return 0x42;  // F9
        case 0x44: return 0x43;  // F10
        case 0x45: return 0x48;  // Pause (non-extended 0x45)
        case 0x46: return 0x47;  // ScrollLock
        case 0x47: return 0x5F;  // Keypad 7
        case 0x48: return 0x60;  // Keypad 8
        case 0x49: return 0x61;  // Keypad 9
        case 0x4A: return 0x56;  // Keypad -
        case 0x4B: return 0x5C;  // Keypad 4
        case 0x4C: return 0x5D;  // Keypad 5
        case 0x4D: return 0x5E;  // Keypad 6
        case 0x4E: return 0x57;  // Keypad +
        case 0x4F: return 0x59;  // Keypad 1
        case 0x50: return 0x5A;  // Keypad 2
        case 0x51: return 0x5B;  // Keypad 3
        case 0x52: return 0x62;  // Keypad 0
        case 0x53: return 0x63;  // Keypad .
        case 0x56: return 0x64;  // Non-US '\'
        case 0x57: return 0x44;  // F11
        case 0x58: return 0x45;  // F12
        case 0x59: return 0x67;  // Keypad =
        case 0x64: return 0x68;  // F13
        case 0x65: return 0x69;  // F14
        case 0x66: return 0x6A;  // F15
        case 0x67: return 0x6B;  // F16
        case 0x68: return 0x6C;  // F17
        case 0x69: return 0x6D;  // F18
        case 0x6A: return 0x6E;  // F19
        case 0x6B: return 0x6F;  // F20
        case 0x6C: return 0x70;  // F21
        case 0x6D: return 0x71;  // F22
        case 0x6E: return 0x72;  // F23
        case 0x76: return 0x73;  // F24
        default: return 0;
    }
}

uint16_t WinVkToHid(WPARAM vk, LPARAM lparam) {
    const bool extended = ((lparam >> 24) & 1) != 0;
    const uint8_t scan = static_cast<uint8_t>((lparam >> 16) & 0xFF);
    // Prefer physical PS/2 Set-1 scancode first so Chinese/Japanese IME (VK_PROCESSKEY = 0xE5),
    // CapsLock/NumLock state, and international layouts never drop or mis-map physical keys!
    if (scan != 0) {
        if (vk == VK_PAUSE) return 0x48;
        if (vk == VK_NUMLOCK) return 0x53;
        if (vk == VK_SNAPSHOT) return 0x46;
        const uint16_t sc_hid = WinScancodeToHid(scan, extended);
        if (sc_hid != 0) return sc_hid;
    }
    if (vk == VK_SHIFT) {
        vk = MapVirtualKeyW(static_cast<UINT>(scan), MAPVK_VSC_TO_VK_EX);
    } else if (vk == VK_CONTROL) {
        vk = extended ? VK_RCONTROL : VK_LCONTROL;
    } else if (vk == VK_MENU) {
        vk = extended ? VK_RMENU : VK_LMENU;
    }

    if (vk >= 'A' && vk <= 'Z') return static_cast<uint16_t>(0x04 + (vk - 'A'));
    if (vk >= '1' && vk <= '9') return static_cast<uint16_t>(0x1E + (vk - '1'));
    if (vk >= VK_F1 && vk <= VK_F12) return static_cast<uint16_t>(0x3A + (vk - VK_F1));
    if (vk >= VK_F13 && vk <= VK_F24) return static_cast<uint16_t>(0x68 + (vk - VK_F13));
    if (vk >= VK_NUMPAD1 && vk <= VK_NUMPAD9) return static_cast<uint16_t>(0x59 + (vk - VK_NUMPAD1));
    switch (vk) {
        case '0': return 0x27;
        case VK_RETURN: return extended ? 0x58 : 0x28;  // Numpad Enter vs Main Return
        case VK_ESCAPE: return 0x29;
        case VK_BACK: return 0x2A;
        case VK_TAB: return 0x2B;
        case VK_SPACE: return 0x2C;
        case VK_OEM_MINUS: return 0x2D;
        case VK_OEM_PLUS: return 0x2E;
        case VK_OEM_4: return 0x2F;
        case VK_OEM_6: return 0x30;
        case VK_OEM_5: return 0x31;
        case VK_OEM_1: return 0x33;
        case VK_OEM_7: return 0x34;
        case VK_OEM_3: return 0x35;
        case VK_OEM_COMMA: return 0x36;
        case VK_OEM_PERIOD: return 0x37;
        case VK_OEM_2: return 0x38;
        case VK_CAPITAL: return 0x39;
        case VK_SNAPSHOT: return 0x46;
        case VK_SCROLL: return 0x47;
        case VK_PAUSE: return 0x48;
        case VK_INSERT: return 0x49;
        case VK_HOME: return 0x4A;
        case VK_PRIOR: return 0x4B;
        case VK_DELETE: return 0x4C;
        case VK_END: return 0x4D;
        case VK_NEXT: return 0x4E;
        case VK_RIGHT: return 0x4F;
        case VK_LEFT: return 0x50;
        case VK_DOWN: return 0x51;
        case VK_UP: return 0x52;
        case VK_NUMLOCK: return 0x53;
        case VK_DIVIDE: return 0x54;
        case VK_MULTIPLY: return 0x55;
        case VK_SUBTRACT: return 0x56;
        case VK_ADD: return 0x57;
        case VK_CLEAR: return 0x5D;      // Numpad 5 when NumLock is off
        case VK_NUMPAD0: return 0x62;
        case VK_DECIMAL: return 0x63;
        case VK_OEM_102: return 0x64;
        case VK_APPS: return 0x65;
        case VK_LCONTROL: return 0xE0;
        case VK_LSHIFT: return 0xE1;
        case VK_LMENU: return 0xE2;
        case VK_LWIN: return 0xE3;
        case VK_RCONTROL: return 0xE4;
        case VK_RSHIFT: return 0xE5;
        case VK_RMENU: return 0xE6;
        case VK_RWIN: return 0xE7;
        default: return 0;
    }
}

// ============================================================================
// Bit-Exact H.264 Annex-E SPS VUI Patcher (BT.709 Studio + LEFT Chroma + 0-Reorder)
// Guarantees macOS VideoToolbox & Windows D3D11VA decode Windows HW H.264 with
// identical BT.709 Studio color matrix (eliminating BT.601/709 color fringing on
// ClearType text) and zero DPB reorder frame lag!
// ============================================================================
struct H264SpsVuiPatcher {
    struct BitReader {
        const std::vector<uint8_t>& bytes;
        size_t bit_off = 0;
        bool overflow = false;
        explicit BitReader(const std::vector<uint8_t>& b) : bytes(b) {}

        uint32_t ReadBits(int count) {
            uint32_t val = 0;
            for (int i = 0; i < count; ++i) {
                const size_t byte_idx = bit_off >> 3;
                if (byte_idx >= bytes.size()) {
                    overflow = true;
                    return 0;
                }
                const int shift = 7 - static_cast<int>(bit_off & 7u);
                val = (val << 1) | static_cast<uint32_t>((bytes[byte_idx] >> shift) & 1u);
                ++bit_off;
            }
            return val;
        }

        uint32_t ReadUE() {
            int zeros = 0;
            while (!overflow && ReadBits(1) == 0) {
                ++zeros;
                if (zeros > 31) {
                    overflow = true;
                    return 0;
                }
            }
            if (overflow || zeros == 0) return 0;
            return ((1u << zeros) - 1u) + ReadBits(zeros);
        }

        int32_t ReadSE() {
            const uint32_t v = ReadUE();
            return (v & 1u) ? static_cast<int32_t>((v + 1u) >> 1) : -static_cast<int32_t>(v >> 1);
        }
    };

    struct BitWriter {
        std::vector<uint8_t> bits;
        void AppendBit(uint8_t b) { bits.push_back(b & 1u); }
        void AppendBits(uint32_t val, int count) {
            for (int i = count - 1; i >= 0; --i) {
                bits.push_back(static_cast<uint8_t>((val >> i) & 1u));
            }
        }
        void AppendUE(uint32_t val) {
            const uint32_t v = val + 1u;
            int bit_len = 0;
            for (uint32_t tmp = v; tmp > 0; tmp >>= 1) ++bit_len;
            for (int i = 0; i < bit_len - 1; ++i) bits.push_back(0);
            AppendBits(v, bit_len);
        }
        std::vector<uint8_t> FinishRbsp() {
            bits.push_back(1);  // rbsp_stop_one_bit
            while ((bits.size() & 7u) != 0) bits.push_back(0);
            std::vector<uint8_t> out(bits.size() >> 3, 0);
            for (size_t i = 0; i < out.size(); ++i) {
                uint8_t b = 0;
                for (size_t j = 0; j < 8; ++j) {
                    b = static_cast<uint8_t>((b << 1) | bits[(i << 3) + j]);
                }
                out[i] = b;
            }
            return out;
        }
    };

    static std::vector<uint8_t> PatchSpsNal(const uint8_t* raw, size_t len) {
        if (!raw || len < 5 || (raw[0] & 0x1F) != 7) {
            return raw ? std::vector<uint8_t>(raw, raw + len) : std::vector<uint8_t>();
        }
        // 1. Remove emulation-prevention 0x00 0x00 0x03 bytes from RBSP
        std::vector<uint8_t> rbsp;
        rbsp.reserve(len);
        for (size_t i = 1; i < len;) {
            if (i + 2 < len && raw[i] == 0 && raw[i + 1] == 0 && raw[i + 2] == 3) {
                rbsp.push_back(0);
                rbsp.push_back(0);
                i += 3;
            } else {
                rbsp.push_back(raw[i]);
                ++i;
            }
        }

        // 2. Parse SPS fields up to `vui_parameters_present_flag`
        BitReader r(rbsp);
        const uint32_t profile_idc = r.ReadBits(8);
        (void)r.ReadBits(8);  // constraint_set_flags
        (void)r.ReadBits(8);  // level_idc
        (void)r.ReadUE();     // seq_parameter_set_id

        const bool is_high =
            profile_idc == 100 || profile_idc == 110 || profile_idc == 122 || profile_idc == 244 ||
            profile_idc == 44 || profile_idc == 83 || profile_idc == 86 || profile_idc == 118 ||
            profile_idc == 128 || profile_idc == 138 || profile_idc == 139 || profile_idc == 134;
        if (is_high) {
            const uint32_t chroma_fmt = r.ReadUE();
            if (chroma_fmt == 3) (void)r.ReadBits(1);
            (void)r.ReadUE();      // bit_depth_luma_minus8
            (void)r.ReadUE();      // bit_depth_chroma_minus8
            (void)r.ReadBits(1);   // qpprime_y_zero_transform_bypass_flag
            if (r.ReadBits(1) == 1) {  // seq_scaling_matrix_present_flag
                const int count = (chroma_fmt == 3) ? 12 : 8;
                for (int idx = 0; idx < count; ++idx) {
                    if (r.ReadBits(1) == 1) {
                        const int sz = (idx < 6) ? 16 : 64;
                        int32_t last_scale = 8;
                        int32_t next_scale = 8;
                        for (int k = 0; k < sz; ++k) {
                            if (next_scale != 0) {
                                next_scale = (last_scale + r.ReadSE() + 256) % 256;
                            }
                            last_scale = (next_scale == 0) ? last_scale : next_scale;
                        }
                    }
                }
            }
        }

        (void)r.ReadUE();  // log2_max_frame_num_minus4
        const uint32_t poc_type = r.ReadUE();
        if (poc_type == 0) {
            (void)r.ReadUE();
        } else if (poc_type == 1) {
            (void)r.ReadBits(1);
            (void)r.ReadSE();
            (void)r.ReadSE();
            const uint32_t cycle = r.ReadUE();
            if (cycle > 255u) {
                r.overflow = true;
                return std::vector<uint8_t>(raw, raw + len);
            }
            for (uint32_t k = 0; k < cycle; ++k) {
                (void)r.ReadSE();
            }
        }
        const uint32_t max_num_ref_frames = r.ReadUE();
        (void)r.ReadBits(1);  // gaps_in_frame_num_value_allowed_flag
        (void)r.ReadUE();     // pic_width_in_mbs_minus1
        (void)r.ReadUE();     // pic_height_in_map_units_minus1
        if (r.ReadBits(1) == 0) {
            (void)r.ReadBits(1);  // mb_adaptive_frame_field_flag
        }
        (void)r.ReadBits(1);  // direct_8x8_inference_flag
        if (r.ReadBits(1) == 1) {  // frame_cropping_flag
            (void)r.ReadUE();
            (void)r.ReadUE();
            (void)r.ReadUE();
            (void)r.ReadUE();
        }

        const size_t vui_bit_pos = r.bit_off;
        if (r.overflow || vui_bit_pos <= 24 || vui_bit_pos >= rbsp.size() * 8) {
            return std::vector<uint8_t>(raw, raw + len);
        }

        // Locate original RBSP trailing stop-one-bit so existing timing/HRD/bitstream_restriction
        // VUI fields (referenced by NVENC/QSV/AMF SEI NALUs) can be preserved bit-for-bit verbatim.
        size_t stop_bit_pos = rbsp.size() * 8;
        while (stop_bit_pos > vui_bit_pos) {
            --stop_bit_pos;
            if (((rbsp[stop_bit_pos >> 3] >> (7 - (stop_bit_pos & 7u))) & 1u) != 0) {
                break;
            }
        }
        if (stop_bit_pos <= vui_bit_pos) {
            return std::vector<uint8_t>(raw, raw + len);
        }

        auto append_rbsp_range = [&](BitWriter& w, size_t start_bit, size_t end_bit) {
            for (size_t b = start_bit; b < end_bit; ++b) {
                w.AppendBit(static_cast<uint8_t>((rbsp[b >> 3] >> (7 - (b & 7u))) & 1u));
            }
        };

        // 3. Copy pre-VUI bits verbatim and inject BT.709 Studio + H.264 LEFT chroma siting
        // while preserving all encoder-generated aspect_ratio, timing_info, HRD, pic_struct,
        // and bitstream_restriction bits verbatim (100% H.264 Annex-E spec-compliant!).
        BitWriter w;
        w.bits.reserve(stop_bit_pos + 128);
        append_rbsp_range(w, 0, vui_bit_pos);
        w.AppendBit(1);  // vui_parameters_present_flag = 1

        auto append_zero_reorder_restriction = [&](BitWriter& bw) {
            // H.264 Annex E bitstream_restriction_flag = 1 with max_num_reorder_frames = 0
            // prevents macOS VideoToolbox & D3D11VA from buffering multi-frame reorder queues!
            bw.AppendBit(1);                                          // bitstream_restriction_flag = 1
            bw.AppendBit(1);                                          // motion_vectors_over_pic_boundaries_flag = 1
            bw.AppendUE(0);                                           // max_bytes_per_pic_denom = 0
            bw.AppendUE(0);                                           // max_bits_per_mb_denom = 0
            bw.AppendUE(16);                                          // log2_max_mv_length_horizontal = 16
            bw.AppendUE(16);                                          // log2_max_mv_length_vertical = 16
            bw.AppendUE(0);                                           // max_num_reorder_frames = 0
            bw.AppendUE(std::max<uint32_t>(1u, max_num_ref_frames));  // max_dec_frame_buffering
        };

        auto skip_hrd_params = [&](BitReader& br) {
            const uint32_t cpb_cnt_m1 = br.ReadUE();
            (void)br.ReadBits(4);  // bit_rate_scale
            (void)br.ReadBits(4);  // cpb_size_scale
            if (cpb_cnt_m1 > 31u) {
                br.overflow = true;
                return;
            }
            for (uint32_t k = 0; k <= cpb_cnt_m1; ++k) {
                (void)br.ReadUE();      // bit_rate_value_minus1
                (void)br.ReadUE();      // cpb_size_value_minus1
                (void)br.ReadBits(1);   // cbr_flag
            }
            (void)br.ReadBits(5);  // initial_cpb_removal_delay_length_minus1
            (void)br.ReadBits(5);  // cpb_removal_delay_length_minus1
            (void)br.ReadBits(5);  // dpb_output_delay_length_minus1
            (void)br.ReadBits(5);  // time_offset_length
        };

        const uint32_t orig_vui_present = r.ReadBits(1);
        if (orig_vui_present == 0) {
            w.AppendBit(0);            // aspect_ratio_info_present_flag = 0
            w.AppendBit(0);            // overscan_info_present_flag = 0
            w.AppendBit(1);            // video_signal_type_present_flag = 1
            w.AppendBits(5, 3);        // video_format = 5 (Unspecified)
            w.AppendBit(0);            // video_full_range_flag = 0 (Studio 16..235)
            w.AppendBit(1);            // colour_description_present_flag = 1
            w.AppendBits(1, 8);        // colour_primaries = 1 (BT.709)
            w.AppendBits(1, 8);        // transfer_characteristics = 1 (BT.709)
            w.AppendBits(1, 8);        // matrix_coefficients = 1 (BT.709)
            w.AppendBit(1);            // chroma_loc_info_present_flag = 1
            w.AppendUE(0);             // chroma_sample_loc_type_top_field = 0 (H.264 LEFT)
            w.AppendUE(0);             // chroma_sample_loc_type_bottom_field = 0 (H.264 LEFT)
            w.AppendBit(0);            // timing_info_present_flag = 0
            w.AppendBit(0);            // nal_hrd_parameters_present_flag = 0
            w.AppendBit(0);            // vcl_hrd_parameters_present_flag = 0
            w.AppendBit(0);            // pic_struct_present_flag = 0
            append_zero_reorder_restriction(w);
        } else {
            // Preserve aspect_ratio_info
            const size_t ar_start = r.bit_off;
            if (r.ReadBits(1) == 1) {
                const uint32_t ar_idc = r.ReadBits(8);
                if (ar_idc == 255u) {
                    (void)r.ReadBits(16);
                    (void)r.ReadBits(16);
                }
            }
            const size_t ar_end = r.bit_off;

            // Preserve overscan_info
            const size_t ov_start = r.bit_off;
            if (r.ReadBits(1) == 1) {
                (void)r.ReadBits(1);
            }
            const size_t ov_end = r.bit_off;

            // Replace video_signal_type with exact BT.709 Studio
            if (r.ReadBits(1) == 1) {
                (void)r.ReadBits(3);  // video_format
                (void)r.ReadBits(1);  // video_full_range_flag
                if (r.ReadBits(1) == 1) {
                    (void)r.ReadBits(8);
                    (void)r.ReadBits(8);
                    (void)r.ReadBits(8);
                }
            }

            // Replace chroma_loc_info with exact H.264 LEFT (0, 0)
            if (r.ReadBits(1) == 1) {
                (void)r.ReadUE();
                (void)r.ReadUE();
            }

            const size_t tail_start = r.bit_off;
            if (r.overflow || tail_start > stop_bit_pos) {
                return std::vector<uint8_t>(raw, raw + len);
            }

            // Parse timing_info, HRD, and pic_struct so we can preserve them verbatim and
            // rewrite `bitstream_restriction_flag` to force `max_num_reorder_frames = 0`.
            if (r.ReadBits(1) == 1) {  // timing_info_present_flag
                (void)r.ReadBits(32);  // num_units_in_tick
                (void)r.ReadBits(32);  // time_scale
                (void)r.ReadBits(1);   // fixed_frame_rate_flag
            }
            const uint32_t nal_hrd = r.ReadBits(1);
            if (nal_hrd == 1) skip_hrd_params(r);
            const uint32_t vcl_hrd = r.ReadBits(1);
            if (vcl_hrd == 1) skip_hrd_params(r);
            if (nal_hrd == 1 || vcl_hrd == 1) {
                (void)r.ReadBits(1);   // low_delay_hrd_flag
            }
            (void)r.ReadBits(1);       // pic_struct_present_flag
            const size_t bs_rest_pos = r.bit_off;
            if (r.ReadBits(1) == 1) {  // old bitstream_restriction_flag
                (void)r.ReadBits(1);
                (void)r.ReadUE();
                (void)r.ReadUE();
                (void)r.ReadUE();
                (void)r.ReadUE();
                (void)r.ReadUE();
                (void)r.ReadUE();
            }
            const bool parsed_cleanly = (!r.overflow && bs_rest_pos <= stop_bit_pos && r.bit_off == stop_bit_pos);

            append_rbsp_range(w, ar_start, ar_end);
            append_rbsp_range(w, ov_start, ov_end);
            w.AppendBit(1);            // video_signal_type_present_flag = 1
            w.AppendBits(5, 3);        // video_format = 5 (Unspecified)
            w.AppendBit(0);            // video_full_range_flag = 0 (Studio 16..235)
            w.AppendBit(1);            // colour_description_present_flag = 1
            w.AppendBits(1, 8);        // colour_primaries = 1 (BT.709)
            w.AppendBits(1, 8);        // transfer_characteristics = 1 (BT.709)
            w.AppendBits(1, 8);        // matrix_coefficients = 1 (BT.709)
            w.AppendBit(1);            // chroma_loc_info_present_flag = 1
            w.AppendUE(0);             // chroma_sample_loc_type_top_field = 0 (H.264 LEFT)
            w.AppendUE(0);             // chroma_sample_loc_type_bottom_field = 0 (H.264 LEFT)
            if (parsed_cleanly) {
                append_rbsp_range(w, tail_start, bs_rest_pos);
                append_zero_reorder_restriction(w);
            } else {
                append_rbsp_range(w, tail_start, stop_bit_pos);
            }
        }

        const std::vector<uint8_t> new_rbsp = w.FinishRbsp();
        std::vector<uint8_t> escaped;
        escaped.reserve(new_rbsp.size() + 8);
        escaped.push_back(raw[0]);
        int zero_run = 0;
        for (uint8_t b : new_rbsp) {
            if (zero_run >= 2 && b <= 3) {
                escaped.push_back(3);
                zero_run = 0;
            }
            escaped.push_back(b);
            zero_run = (b == 0) ? (zero_run + 1) : 0;
        }
        return escaped;
    }

    static std::vector<uint8_t> RewriteAnnexBSps(const uint8_t* ptr, size_t len) {
        std::vector<uint8_t> out;
        out.reserve(len + 32);
        size_t i = 0;
        while (i < len) {
            size_t sc = 0;
            if (i + 2 < len && ptr[i] == 0 && ptr[i + 1] == 0) {
                if (ptr[i + 2] == 1) sc = 3;
                else if (i + 3 < len && ptr[i + 2] == 0 && ptr[i + 3] == 1) sc = 4;
            }
            if (sc > 0 && i + sc < len) {
                size_t nal_start = i + sc;
                size_t j = nal_start + 1;
                while (j + 2 < len) {
                    if (ptr[j] == 0 && ptr[j + 1] == 0 &&
                        (ptr[j + 2] == 1 || (j + 3 < len && ptr[j + 2] == 0 && ptr[j + 3] == 1))) {
                        break;
                    }
                    ++j;
                }
                if (j + 2 >= len) j = len;
                out.insert(out.end(), ptr + i, ptr + i + sc);
                if ((ptr[nal_start] & 0x1F) == 7) {
                    auto patched = PatchSpsNal(ptr + nal_start, j - nal_start);
                    out.insert(out.end(), patched.begin(), patched.end());
                } else {
                    out.insert(out.end(), ptr + nal_start, ptr + j);
                }
                i = j;
            } else {
                out.push_back(ptr[i]);
                ++i;
            }
        }
        return out;
    }
};

// ============================================================================
// Zero-Copy GPU BGRA8 -> NV12 ClearType-Safe BT.709 Studio HLSL Shader
// Eliminates Windows ClearType rainbow/color fringing on text edges via an
// exact H.264 LEFT-sited [0.25, 0.50, 0.25] x [0.50, 0.50] chroma anti-alias
// low-pass kernel while preserving 1:1 full-resolution luma sharpness.
// ============================================================================
struct ZbGpuClearTextNv12Shader {
    static constexpr int kRingSize = 4;
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps_y;
    ComPtr<ID3D11PixelShader> ps_uv;
    ComPtr<ID3D11Buffer> cb_dim;
    ComPtr<ID3D11SamplerState> lin_samp;
    ComPtr<ID3D11RasterizerState> rast;
    ComPtr<ID3D11ShaderResourceView> src_srv;
    ComPtr<ID3D11RenderTargetView> y_rtv[kRingSize];
    ComPtr<ID3D11RenderTargetView> uv_rtv[kRingSize];
    uint32_t src_w = 0;
    uint32_t src_h = 0;
    uint32_t enc_w = 0;
    uint32_t enc_h = 0;
    bool ready = false;

    static bool CompileHlsl(
        const char* src,
        const char* entry,
        const char* profile,
        ComPtr<ID3DBlob>& out_blob) {
        using D3DCompileFn = HRESULT(WINAPI*)(
            LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO*, ID3DInclude*,
            LPCSTR, LPCSTR, UINT, UINT, ID3DBlob**, ID3DBlob**);
        static D3DCompileFn fn = []() -> D3DCompileFn {
            HMODULE mod = LoadLibraryW(L"d3dcompiler_47.dll");
            if (!mod) return nullptr;
            return reinterpret_cast<D3DCompileFn>(GetProcAddress(mod, "D3DCompile"));
        }();
        if (!fn) return false;
        ComPtr<ID3DBlob> err;
        return SUCCEEDED(fn(
            src, std::strlen(src), nullptr, nullptr, nullptr,
            entry, profile, D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &out_blob, &err)) && out_blob != nullptr;
    }

    bool Init(
        ID3D11Device* device,
        ID3D11Texture2D* bgra_tex,
        const ComPtr<ID3D11Texture2D> (&nv12_ring)[kRingSize],
        uint32_t sw,
        uint32_t sh,
        uint32_t ew,
        uint32_t eh) {
        ready = false;
        if (!device || !bgra_tex || sw < 16 || sh < 16 || ew < 16 || eh < 16) return false;
        UINT fmt_sup = 0;
        if (FAILED(device->CheckFormatSupport(DXGI_FORMAT_NV12, &fmt_sup)) ||
            (fmt_sup & D3D11_FORMAT_SUPPORT_RENDER_TARGET) == 0) {
            return false;
        }
        for (int i = 0; i < kRingSize; ++i) {
            if (!nv12_ring[i]) return false;
        }

        static constexpr const char* kHlsl = R"(
Texture2D<float4> srcTex : register(t0);
SamplerState linSamp : register(s0);
cbuffer DimBuf : register(b0) {
    float4 dim; // (srcW, srcH, encW, encH)
};
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};
VSOut VS_Full(uint id : SV_VertexID) {
    VSOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}
float PS_Y(VSOut inp) : SV_Target {
    float3 rgb;
    if (abs(dim.x - dim.z) < 0.5 && abs(dim.y - dim.w) < 0.5) {
        int2 p = clamp(int2(inp.pos.xy), int2(0, 0), int2(int(dim.x) - 1, int(dim.y) - 1));
        rgb = srcTex.Load(int3(p, 0)).rgb;
    } else {
        rgb = srcTex.SampleLevel(linSamp, inp.uv, 0).rgb;
    }
    float y = (16.0 + 219.0 * dot(rgb, float3(0.2126, 0.7152, 0.0722))) / 255.0;
    return saturate(y);
}
float2 PS_UV(VSOut inp) : SV_Target {
    float3 rgb;
    if (abs(dim.x - dim.z) < 0.5 && abs(dim.y - dim.w) < 0.5) {
        int2 c = int2(inp.pos.xy);
        int maxX = int(dim.x) - 1;
        int maxY = int(dim.y) - 1;
        int x0 = clamp(c.x * 2 - 1, 0, maxX);
        int x1 = clamp(c.x * 2,     0, maxX);
        int x2 = clamp(c.x * 2 + 1, 0, maxX);
        int y0 = clamp(c.y * 2,     0, maxY);
        int y1 = clamp(c.y * 2 + 1, 0, maxY);
        float3 r0 = 0.25 * srcTex.Load(int3(x0, y0, 0)).rgb
                  + 0.50 * srcTex.Load(int3(x1, y0, 0)).rgb
                  + 0.25 * srcTex.Load(int3(x2, y0, 0)).rgb;
        float3 r1 = 0.25 * srcTex.Load(int3(x0, y1, 0)).rgb
                  + 0.50 * srcTex.Load(int3(x1, y1, 0)).rgb
                  + 0.25 * srcTex.Load(int3(x2, y1, 0)).rgb;
        rgb = 0.5 * (r0 + r1);
    } else {
        float2 c = floor(inp.pos.xy);
        float invW = 1.0 / max(dim.z, 1.0);
        float invH = 1.0 / max(dim.w, 1.0);
        float u0 = saturate((c.x * 2.0 - 0.5) * invW);
        float u1 = saturate((c.x * 2.0 + 0.5) * invW);
        float u2 = saturate((c.x * 2.0 + 1.5) * invW);
        float v0 = saturate((c.y * 2.0 + 0.5) * invH);
        float v1 = saturate((c.y * 2.0 + 1.5) * invH);
        float3 r0 = 0.25 * srcTex.SampleLevel(linSamp, float2(u0, v0), 0).rgb
                  + 0.50 * srcTex.SampleLevel(linSamp, float2(u1, v0), 0).rgb
                  + 0.25 * srcTex.SampleLevel(linSamp, float2(u2, v0), 0).rgb;
        float3 r1 = 0.25 * srcTex.SampleLevel(linSamp, float2(u0, v1), 0).rgb
                  + 0.50 * srcTex.SampleLevel(linSamp, float2(u1, v1), 0).rgb
                  + 0.25 * srcTex.SampleLevel(linSamp, float2(u2, v1), 0).rgb;
        rgb = 0.5 * (r0 + r1);
    }
    float cb = (128.0 + 224.0 * dot(rgb, float3(-0.1145721, -0.3854279, 0.5))) / 255.0;
    float cr = (128.0 + 224.0 * dot(rgb, float3(0.5, -0.4541529, -0.0458471))) / 255.0;
    return saturate(float2(cb, cr));
}
)";

        ComPtr<ID3DBlob> vs_blob, psy_blob, psuv_blob;
        if (!CompileHlsl(kHlsl, "VS_Full", "vs_5_0", vs_blob) ||
            !CompileHlsl(kHlsl, "PS_Y", "ps_5_0", psy_blob) ||
            !CompileHlsl(kHlsl, "PS_UV", "ps_5_0", psuv_blob)) {
            return false;
        }
        if (FAILED(device->CreateVertexShader(vs_blob->GetBufferPointer(), vs_blob->GetBufferSize(), nullptr, &vs)) ||
            FAILED(device->CreatePixelShader(psy_blob->GetBufferPointer(), psy_blob->GetBufferSize(), nullptr, &ps_y)) ||
            FAILED(device->CreatePixelShader(psuv_blob->GetBufferPointer(), psuv_blob->GetBufferSize(), nullptr, &ps_uv))) {
            return false;
        }

        D3D11_SHADER_RESOURCE_VIEW_DESC srvd{};
        srvd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        srvd.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
        srvd.Texture2D.MipLevels = 1;
        if (FAILED(device->CreateShaderResourceView(bgra_tex, &srvd, &src_srv))) return false;

        for (int i = 0; i < kRingSize; ++i) {
            D3D11_RENDER_TARGET_VIEW_DESC y_rtvd{};
            y_rtvd.Format = DXGI_FORMAT_R8_UNORM;
            y_rtvd.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            y_rtvd.Texture2D.MipSlice = 0;
            if (FAILED(device->CreateRenderTargetView(nv12_ring[i].Get(), &y_rtvd, &y_rtv[i]))) return false;

            D3D11_RENDER_TARGET_VIEW_DESC uv_rtvd{};
            uv_rtvd.Format = DXGI_FORMAT_R8G8_UNORM;
            uv_rtvd.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
            uv_rtvd.Texture2D.MipSlice = 0;
            if (FAILED(device->CreateRenderTargetView(nv12_ring[i].Get(), &uv_rtvd, &uv_rtv[i]))) return false;
        }

        float dim_init[4] = {
            static_cast<float>(sw), static_cast<float>(sh),
            static_cast<float>(ew), static_cast<float>(eh)};
        D3D11_BUFFER_DESC cbd{};
        cbd.ByteWidth = 16;
        cbd.Usage = D3D11_USAGE_IMMUTABLE;
        cbd.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        D3D11_SUBRESOURCE_DATA init_data{};
        init_data.pSysMem = dim_init;
        if (FAILED(device->CreateBuffer(&cbd, &init_data, &cb_dim))) return false;

        D3D11_SAMPLER_DESC sd{};
        sd.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
        sd.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
        sd.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
        sd.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sd.ComparisonFunc = D3D11_COMPARISON_NEVER;
        sd.MaxLOD = D3D11_FLOAT32_MAX;
        if (FAILED(device->CreateSamplerState(&sd, &lin_samp))) return false;

        D3D11_RASTERIZER_DESC rd{};
        rd.FillMode = D3D11_FILL_SOLID;
        rd.CullMode = D3D11_CULL_NONE;
        rd.DepthClipEnable = FALSE;
        if (FAILED(device->CreateRasterizerState(&rd, &rast))) return false;

        src_w = sw;
        src_h = sh;
        enc_w = ew;
        enc_h = eh;
        ready = true;
        return true;
    }

    bool Run(ID3D11DeviceContext* ctx, int slot) const {
        if (!ready || !ctx || slot < 0 || slot >= kRingSize) return false;
        ctx->IASetInputLayout(nullptr);
        ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx->RSSetState(rast.Get());
        ctx->OMSetBlendState(nullptr, nullptr, 0xFFFFFFFFu);
        ctx->OMSetDepthStencilState(nullptr, 0);
        ctx->VSSetShader(vs.Get(), nullptr, 0);

        ID3D11ShaderResourceView* srvs[1] = {src_srv.Get()};
        ID3D11SamplerState* samps[1] = {lin_samp.Get()};
        ID3D11Buffer* cbs[1] = {cb_dim.Get()};
        ctx->PSSetShaderResources(0, 1, srvs);
        ctx->PSSetSamplers(0, 1, samps);
        ctx->PSSetConstantBuffers(0, 1, cbs);

        // Pass 1: Full-resolution 1:1 BT.709 Studio Y plane
        D3D11_VIEWPORT vp_y{0.0f, 0.0f, static_cast<float>(enc_w), static_cast<float>(enc_h), 0.0f, 1.0f};
        ID3D11RenderTargetView* rtv_y[1] = {y_rtv[slot].Get()};
        ctx->RSSetViewports(1, &vp_y);
        ctx->OMSetRenderTargets(1, rtv_y, nullptr);
        ctx->PSSetShader(ps_y.Get(), nullptr, 0);
        ctx->Draw(3, 0);

        // Pass 2: H.264 LEFT-sited [0.25, 0.50, 0.25] x [0.50, 0.50] ClearType-safe UV plane
        D3D11_VIEWPORT vp_uv{0.0f, 0.0f, static_cast<float>(enc_w / 2), static_cast<float>(enc_h / 2), 0.0f, 1.0f};
        ID3D11RenderTargetView* rtv_uv[1] = {uv_rtv[slot].Get()};
        ctx->RSSetViewports(1, &vp_uv);
        ctx->OMSetRenderTargets(1, rtv_uv, nullptr);
        ctx->PSSetShader(ps_uv.Get(), nullptr, 0);
        ctx->Draw(3, 0);

        // Unbind RTV/SRV and flush 3D command buffer BEFORE submitting this NV12 slot to the
        // async hardware Video Encode engine (eliminates 3D-vs-Video engine flickering race!).
        ID3D11RenderTargetView* null_rtv[1] = {nullptr};
        ID3D11ShaderResourceView* null_srv[1] = {nullptr};
        ctx->OMSetRenderTargets(1, null_rtv, nullptr);
        ctx->PSSetShaderResources(0, 1, null_srv);
        ctx->Flush();
        return true;
    }
};

struct FindMainHwndCtx {
    DWORD pid = 0;
    HWND found = nullptr;
};

BOOL CALLBACK EnumProcessMainWindowProc(HWND hwnd, LPARAM lparam) {
    auto* ctx = reinterpret_cast<FindMainHwndCtx*>(lparam);
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    if (pid != ctx->pid) return TRUE;
    if (GetWindow(hwnd, GW_OWNER) != nullptr) return TRUE;
    wchar_t cls[64]{};
    GetClassNameW(hwnd, cls, 64);
    if (wcscmp(cls, L"FLUTTER_RUNNER_WIN32_WINDOW") == 0) {
        ctx->found = hwnd;
        return FALSE;
    }
    if (!IsWindowVisible(hwnd)) return TRUE;
    RECT rc{};
    if (!GetClientRect(hwnd, &rc) || (rc.right - rc.left) < 100 || (rc.bottom - rc.top) < 100) {
        return TRUE;
    }
    ctx->found = hwnd;
    return FALSE;
}

BOOL CALLBACK EnsureChildClipSiblingsProc(HWND child, LPARAM /*lp*/) {
    LONG_PTR style = GetWindowLongPtrW(child, GWL_STYLE);
    if ((style & WS_CLIPSIBLINGS) == 0) {
        SetWindowLongPtrW(child, GWL_STYLE, style | WS_CLIPSIBLINGS);
    }
    return TRUE;
}

HWND FindCurrentProcessMainHwnd() {
    FindMainHwndCtx ctx{};
    ctx.pid = GetCurrentProcessId();
    EnumWindows(EnumProcessMainWindowProc, reinterpret_cast<LPARAM>(&ctx));
    return ctx.found;
}

// ============================================================================
// Independent Per-Role Window Geometry Persistence (Main App vs Viewer Window)
// Saves `%APPDATA%\ZeroBound\window_state_main.json` and
// `%APPDATA%\ZeroBound\window_state_viewer.json` separately with atomic replace.
// ============================================================================
struct ZbWindowStateManager {
    static constexpr const wchar_t* kPropName = L"ZB_WIN_STATE_MGR_PTR";
    static constexpr UINT kMsgTrayIcon = WM_APP + 77;
    static constexpr UINT kTrayIconId = 1001;
    static constexpr UINT kTrayCmdShow = 40001;
    static constexpr UINT kTrayCmdExit = 40002;

    HWND hwnd = nullptr;
    WNDPROC orig_proc = nullptr;
    UINT taskbar_created_msg = 0;
    bool is_viewer = false;
    bool initialized = false;
    bool ready_to_save = false;
    bool in_fullscreen = false;
    bool pending_restore_fullscreen = false;
    bool was_maximized = false;
    bool close_to_tray = true;
    bool tray_added = false;
    bool allow_real_close = false;
    RECT normal_rc{0, 0, 0, 0};

    static std::wstring GetStateDir() {
        wchar_t buf[MAX_PATH * 2]{};
        const DWORD cap = static_cast<DWORD>(sizeof(buf) / sizeof(buf[0]));
        DWORD n = GetEnvironmentVariableW(L"APPDATA", buf, cap);
        if (n == 0 || n >= cap) {
            n = GetEnvironmentVariableW(L"LOCALAPPDATA", buf, cap);
        }
        if (n == 0 || n >= cap) return L"";
        std::wstring dir(buf, n);
        if (!dir.empty() && dir.back() != L'\\' && dir.back() != L'/') dir.push_back(L'\\');
        dir += L"ZeroBound";
        return dir;
    }

    std::wstring GetStateFilePath() const {
        std::wstring dir = GetStateDir();
        if (dir.empty()) return L"";
        return dir + (is_viewer ? L"\\window_state_viewer.json" : L"\\window_state_main.json");
    }

    static bool ParseIntField(const std::string& s, const char* key, int& out_val) {
        std::string pat = std::string("\"") + key + "\"";
        size_t pos = s.find(pat);
        if (pos == std::string::npos) return false;
        pos = s.find(':', pos + pat.size());
        if (pos == std::string::npos) return false;
        ++pos;
        while (pos < s.size() && (s[pos] == ' ' || s[pos] == '\t')) ++pos;
        if (pos >= s.size()) return false;
        char* end_ptr = nullptr;
        long v = std::strtol(s.c_str() + pos, &end_ptr, 10);
        if (end_ptr == s.c_str() + pos) return false;
        out_val = static_cast<int>(v);
        return true;
    }

    void CaptureCurrentNormalRect() {
        if (!hwnd || !IsWindow(hwnd) || in_fullscreen) return;
        WINDOWPLACEMENT wp{};
        wp.length = sizeof(WINDOWPLACEMENT);
        if (!GetWindowPlacement(hwnd, &wp)) return;
        if (wp.showCmd == SW_SHOWMINIMIZED) return;
        was_maximized = (wp.showCmd == SW_SHOWMAXIMIZED);
        if (was_maximized) {
            // WINDOWPLACEMENT.rcNormalPosition is in workspace coords; convert to screen coords
            HMONITOR mon = MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST);
            MONITORINFO mi{sizeof(MONITORINFO)};
            if (GetMonitorInfoW(mon, &mi)) {
                const int ox = mi.rcWork.left - mi.rcMonitor.left;
                const int oy = mi.rcWork.top - mi.rcMonitor.top;
                RECT scr{
                    wp.rcNormalPosition.left + ox,
                    wp.rcNormalPosition.top + oy,
                    wp.rcNormalPosition.right + ox,
                    wp.rcNormalPosition.bottom + oy
                };
                if ((scr.right - scr.left) >= 320 && (scr.bottom - scr.top) >= 240) {
                    normal_rc = scr;
                }
            }
        } else {
            RECT wr{};
            if (GetWindowRect(hwnd, &wr) && (wr.right - wr.left) >= 320 && (wr.bottom - wr.top) >= 240) {
                normal_rc = wr;
            }
        }
    }

    void SaveNow() {
        if (!initialized || !ready_to_save || !hwnd || !IsWindow(hwnd)) return;
        CaptureCurrentNormalRect();
        const int w = normal_rc.right - normal_rc.left;
        const int h = normal_rc.bottom - normal_rc.top;
        if (w < 320 || h < 240) return;

        std::wstring dir = GetStateDir();
        std::wstring dst = GetStateFilePath();
        if (dir.empty() || dst.empty()) return;
        CreateDirectoryW(dir.c_str(), nullptr);

        char json[256]{};
        int len = std::snprintf(
            json, sizeof(json),
            "{\"x\":%d,\"y\":%d,\"w\":%d,\"h\":%d,\"maximized\":%d,\"fullscreen\":%d}",
            static_cast<int>(normal_rc.left),
            static_cast<int>(normal_rc.top),
            w, h,
            was_maximized ? 1 : 0,
            (in_fullscreen || pending_restore_fullscreen) ? 1 : 0);
        if (len <= 0 || len >= static_cast<int>(sizeof(json))) return;

        std::wstring tmp = dst + L".tmp." + std::to_wstring(GetCurrentProcessId()) +
                           L"." + std::to_wstring(GetTickCount64());
        HANDLE hf = CreateFileW(tmp.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (hf == INVALID_HANDLE_VALUE) return;
        DWORD written = 0;
        BOOL ok = WriteFile(hf, json, static_cast<DWORD>(len), &written, nullptr) &&
                  (written == static_cast<DWORD>(len));
        CloseHandle(hf);
        if (ok) {
            if (!MoveFileExW(tmp.c_str(), dst.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
                DeleteFileW(tmp.c_str());
            }
        } else {
            DeleteFileW(tmp.c_str());
        }
    }

    void EnsureTrayIcon() {
        if (is_viewer || !hwnd || !IsWindow(hwnd) || tray_added) return;
        NOTIFYICONDATAW nid{};
        nid.cbSize = sizeof(nid);
        nid.hWnd = hwnd;
        nid.uID = kTrayIconId;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = kMsgTrayIcon;
        HINSTANCE hinst = GetModuleHandleW(nullptr);
        const int sm_cx = GetSystemMetrics(SM_CXSMICON);
        const int sm_cy = GetSystemMetrics(SM_CYSMICON);
        HICON hicon = static_cast<HICON>(LoadImageW(
            hinst, MAKEINTRESOURCEW(101), IMAGE_ICON, sm_cx, sm_cy, LR_DEFAULTCOLOR | LR_SHARED));
        if (!hicon) {
            hicon = LoadIconW(nullptr, MAKEINTRESOURCEW(32512));
        }
        nid.hIcon = hicon;
        wcsncpy_s(nid.szTip, L"ZeroBound（零界远程）", _TRUNCATE);
        if (Shell_NotifyIconW(NIM_ADD, &nid)) {
            tray_added = true;
        }
    }

    void RemoveTrayIcon() {
        if (!tray_added || !hwnd) return;
        NOTIFYICONDATAW nid{};
        nid.cbSize = sizeof(nid);
        nid.hWnd = hwnd;
        nid.uID = kTrayIconId;
        Shell_NotifyIconW(NIM_DELETE, &nid);
        tray_added = false;
    }

    void RestoreFromTray() {
        if (!hwnd || !IsWindow(hwnd)) return;
        ShowWindow(hwnd, IsIconic(hwnd) ? SW_RESTORE : SW_SHOW);
        SetForegroundWindow(hwnd);
    }

    void ConfigureTray(bool hide_on_close, bool start_hidden) {
        close_to_tray = hide_on_close;
        if (is_viewer || !hwnd || !IsWindow(hwnd)) return;
        if (close_to_tray) {
            EnsureTrayIcon();
            if (start_hidden) {
                ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            RemoveTrayIcon();
            if (!IsWindowVisible(hwnd)) {
                RestoreFromTray();
            }
        }
    }

    void NotifyFullscreen(bool enable) {
        if (!initialized) return;
        pending_restore_fullscreen = false;
        if (enable && !in_fullscreen) {
            CaptureCurrentNormalRect();
        }
        in_fullscreen = enable;
        SaveNow();
    }

    static LRESULT CALLBACK SubclassProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto* self = reinterpret_cast<ZbWindowStateManager*>(GetPropW(hwnd, kPropName));
        WNDPROC orig = self ? self->orig_proc : nullptr;
        if (self) {
            if (self->taskbar_created_msg != 0 && msg == self->taskbar_created_msg) {
                if (!self->is_viewer && self->close_to_tray) {
                    self->tray_added = false;
                    self->EnsureTrayIcon();
                }
            } else if (msg == kMsgTrayIcon) {
                const UINT ev = LOWORD(lp);
                if (ev == WM_LBUTTONDBLCLK || ev == WM_LBUTTONUP) {
                    self->RestoreFromTray();
                    return 0;
                }
                if (ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU) {
                    HMENU menu = CreatePopupMenu();
                    if (menu) {
                        AppendMenuW(menu, MF_STRING, kTrayCmdShow, L"打开 ZeroBound");
                        AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
                        AppendMenuW(menu, MF_STRING, kTrayCmdExit, L"退出 ZeroBound");
                        SetForegroundWindow(hwnd);
                        POINT pt{};
                        GetCursorPos(&pt);
                        UINT cmd = TrackPopupMenuEx(
                            menu, TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                            pt.x, pt.y, hwnd, nullptr);
                        DestroyMenu(menu);
                        PostMessageW(hwnd, WM_NULL, 0, 0);
                        if (cmd == kTrayCmdShow) {
                            self->RestoreFromTray();
                        } else if (cmd == kTrayCmdExit) {
                            self->allow_real_close = true;
                            self->SaveNow();
                            self->RemoveTrayIcon();
                            SetThreadExecutionState(ES_CONTINUOUS);
                            PostMessageW(hwnd, WM_CLOSE, 0, 0);
                        }
                    }
                    return 0;
                }
            } else if (msg == WM_CLOSE) {
                self->SaveNow();
                if (!self->is_viewer && self->close_to_tray && !self->allow_real_close) {
                    self->EnsureTrayIcon();
                    ShowWindow(hwnd, SW_HIDE);
                    return 0;
                }
                self->RemoveTrayIcon();
                SetThreadExecutionState(ES_CONTINUOUS);
            } else if (msg == WM_DESTROY) {
                self->SaveNow();
                self->RemoveTrayIcon();
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
        LRESULT res = orig ? CallWindowProcW(orig, hwnd, msg, wp, lp) : DefWindowProcW(hwnd, msg, wp, lp);
        if (self) {
            if (msg == WM_EXITSIZEMOVE) {
                if (!self->in_fullscreen) {
                    self->pending_restore_fullscreen = false;
                    self->SaveNow();
                }
            } else if (msg == WM_SIZE && (wp == SIZE_MAXIMIZED || wp == SIZE_RESTORED)) {
                if (!self->in_fullscreen && !self->pending_restore_fullscreen) {
                    self->SaveNow();
                }
            } else if (msg == WM_NCDESTROY) {
                self->RemoveTrayIcon();
                SetThreadExecutionState(ES_CONTINUOUS);
                RemovePropW(hwnd, kPropName);
                self->hwnd = nullptr;
                self->orig_proc = nullptr;
                self->initialized = false;
                self->ready_to_save = false;
                self->in_fullscreen = false;
                self->pending_restore_fullscreen = false;
                self->allow_real_close = false;
            }
        }
        return res;
    }

    static void ApplyModernWindowFrame(HWND target) {
        if (!target || !IsWindow(target)) return;

        // Explicitly bind crisp 16x16 (ICON_SMALL) & 32x32 (ICON_BIG) ZeroBound icons from
        // `IDI_APP_ICON` (101) so Task Manager, Taskbar, and Titlebar never fall back to a
        // cached or generic icon, and refresh the Windows Shell icon cache once per process.
        HINSTANCE hinst = GetModuleHandleW(nullptr);
        const int big_cx = GetSystemMetrics(SM_CXICON);
        const int big_cy = GetSystemMetrics(SM_CYICON);
        const int sm_cx = GetSystemMetrics(SM_CXSMICON);
        const int sm_cy = GetSystemMetrics(SM_CYSMICON);
        HICON hbig = static_cast<HICON>(LoadImageW(
            hinst, MAKEINTRESOURCEW(101), IMAGE_ICON, big_cx, big_cy, LR_DEFAULTCOLOR | LR_SHARED));
        HICON hsm = static_cast<HICON>(LoadImageW(
            hinst, MAKEINTRESOURCEW(101), IMAGE_ICON, sm_cx, sm_cy, LR_DEFAULTCOLOR | LR_SHARED));
        if (hbig) {
            SendMessageW(target, WM_SETICON, ICON_BIG, reinterpret_cast<LPARAM>(hbig));
            SetClassLongPtrW(target, GCLP_HICON, reinterpret_cast<LONG_PTR>(hbig));
        }
        if (hsm) {
            SendMessageW(target, WM_SETICON, ICON_SMALL, reinterpret_cast<LPARAM>(hsm));
            SetClassLongPtrW(target, GCLP_HICONSM, reinterpret_cast<LONG_PTR>(hsm));
        }

        HMODULE dwm = LoadLibraryW(L"dwmapi.dll");
        if (!dwm) return;
        using DwmSetWindowAttributeFn = HRESULT(WINAPI*)(HWND, DWORD, LPCVOID, DWORD);
        auto fn = reinterpret_cast<DwmSetWindowAttributeFn>(
            GetProcAddress(dwm, "DwmSetWindowAttribute"));
        if (fn) {
            // Windows 11 DWM seamless light titlebar (eliminates grey caption contrast)
            const COLORREF caption_white = RGB(255, 255, 255);
            const COLORREF text_slate = RGB(15, 23, 42);
            const COLORREF border_subtle = RGB(226, 232, 240);
            fn(target, 35 /* DWMWA_CAPTION_COLOR */, &caption_white, sizeof(caption_white));
            fn(target, 36 /* DWMWA_TEXT_COLOR */, &text_slate, sizeof(text_slate));
            fn(target, 34 /* DWMWA_BORDER_COLOR */, &border_subtle, sizeof(border_subtle));
        }
        FreeLibrary(dwm);
    }

    int32_t InitForCurrentProcess(bool viewer_mode) {
        if (initialized && hwnd && IsWindow(hwnd)) {
            return (in_fullscreen || pending_restore_fullscreen) ? 1 : 0;
        }
        is_viewer = viewer_mode;
        HWND target = nullptr;
        for (int attempt = 0; attempt < 20 && !target; ++attempt) {
            target = FindCurrentProcessMainHwnd();
            if (!target) Sleep(20);
        }
        if (!target) return 0;

        hwnd = target;
        ready_to_save = false;
        in_fullscreen = false;
        pending_restore_fullscreen = false;
        was_maximized = false;

        int sx = 0, sy = 0, sw = 0, sh = 0, smax = 0, sfs = 0;
        bool has_saved = false;
        std::wstring path = GetStateFilePath();
        if (!path.empty()) {
            HANDLE hf = CreateFileW(path.c_str(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                    nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
            if (hf != INVALID_HANDLE_VALUE) {
                char buf[512]{};
                DWORD read_bytes = 0;
                if (ReadFile(hf, buf, sizeof(buf) - 1, &read_bytes, nullptr) && read_bytes > 0) {
                    std::string text(buf, read_bytes);
                    if (ParseIntField(text, "x", sx) &&
                        ParseIntField(text, "y", sy) &&
                        ParseIntField(text, "w", sw) &&
                        ParseIntField(text, "h", sh) &&
                        sw >= 320 && sh >= 240) {
                        ParseIntField(text, "maximized", smax);
                        ParseIntField(text, "fullscreen", sfs);
                        has_saved = true;
                    }
                }
                CloseHandle(hf);
            }
        }

        const UINT dpi = QueryWindowDpi(hwnd);
        const int min_w = static_cast<int>(std::lround((is_viewer ? 640 : 860) * (dpi / 96.0)));
        const int min_h = static_cast<int>(std::lround((is_viewer ? 420 : 580) * (dpi / 96.0)));

        if (has_saved) {
            RECT probe{sx, sy, sx + sw, sy + sh};
            HMONITOR mon = MonitorFromRect(&probe, MONITOR_DEFAULTTONEAREST);
            MONITORINFO mi{sizeof(MONITORINFO)};
            if (GetMonitorInfoW(mon, &mi)) {
                const int work_w = std::max(320, static_cast<int>(mi.rcWork.right - mi.rcWork.left));
                const int work_h = std::max(240, static_cast<int>(mi.rcWork.bottom - mi.rcWork.top));
                const int eff_min_w = std::min(min_w, work_w);
                const int eff_min_h = std::min(min_h, work_h);
                sw = std::clamp(sw, eff_min_w, work_w);
                sh = std::clamp(sh, eff_min_h, work_h);
                RECT inter{};
                if (!IntersectRect(&inter, &probe, &mi.rcWork) ||
                    (inter.right - inter.left) < 80 || (inter.bottom - inter.top) < 80) {
                    sx = mi.rcWork.left + (work_w - sw) / 2;
                    sy = mi.rcWork.top + (work_h - sh) / 2;
                } else {
                    const int max_x = std::max(static_cast<int>(mi.rcWork.left), static_cast<int>(mi.rcWork.right - sw));
                    const int max_y = std::max(static_cast<int>(mi.rcWork.top), static_cast<int>(mi.rcWork.bottom - sh));
                    sx = std::clamp(sx, static_cast<int>(mi.rcWork.left), max_x);
                    sy = std::clamp(sy, static_cast<int>(mi.rcWork.top), max_y);
                }
            }
            normal_rc = RECT{sx, sy, sx + sw, sy + sh};
            was_maximized = (smax != 0);
            SetWindowPos(hwnd, nullptr, sx, sy, sw, sh, SWP_NOZORDER | SWP_NOACTIVATE);
            if (was_maximized && sfs == 0) {
                ShowWindow(hwnd, SW_MAXIMIZE);
            }
        } else {
            // Apply clean default size for first launch (1060x700 main, 1280x760 viewer)
            int dw = static_cast<int>(std::lround((is_viewer ? 1280 : 1060) * (dpi / 96.0)));
            int dh = static_cast<int>(std::lround((is_viewer ? 760 : 700) * (dpi / 96.0)));
            HMONITOR mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            MONITORINFO mi{sizeof(MONITORINFO)};
            if (GetMonitorInfoW(mon, &mi)) {
                const int work_w = std::max(320, static_cast<int>(mi.rcWork.right - mi.rcWork.left));
                const int work_h = std::max(240, static_cast<int>(mi.rcWork.bottom - mi.rcWork.top));
                const int eff_min_w = std::min(min_w, work_w);
                const int eff_min_h = std::min(min_h, work_h);
                dw = std::clamp(dw, eff_min_w, work_w);
                dh = std::clamp(dh, eff_min_h, work_h);
                const int dx = mi.rcWork.left + (work_w - dw) / 2;
                const int dy = mi.rcWork.top + (work_h - dh) / 2;
                normal_rc = RECT{dx, dy, dx + dw, dy + dh};
                SetWindowPos(hwnd, nullptr, dx, dy, dw, dh, SWP_NOZORDER | SWP_NOACTIVATE);
            } else {
                GetWindowRect(hwnd, &normal_rc);
            }
        }

        ApplyModernWindowFrame(hwnd);
        taskbar_created_msg = RegisterWindowMessageW(L"TaskbarCreated");
        SetPropW(hwnd, kPropName, this);
        orig_proc = reinterpret_cast<WNDPROC>(
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, reinterpret_cast<LONG_PTR>(SubclassProc)));
        initialized = true;
        ready_to_save = true;
        in_fullscreen = false;
        allow_real_close = false;
        pending_restore_fullscreen = (is_viewer && sfs != 0);
        return pending_restore_fullscreen ? 1 : 0;
    }
};

ZbWindowStateManager g_win_state_mgr;

// ============================================================================
// Native Windows Shell COM Helper (Active Explorer Folder & Selected Files)
// Zero popups, zero clipboard mutation, works on both File Explorer & Desktop.
// ============================================================================
struct ZbWinShellHelper {
    struct ScopedCom {
        bool should_uninit = false;
        ScopedCom() {
            HRESULT hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
            should_uninit = SUCCEEDED(hr);
        }
        ~ScopedCom() {
            if (should_uninit) CoUninitialize();
        }
    };

    static std::string WideToUtf8(const std::wstring& ws) {
        if (ws.empty()) return std::string();
        int needed = WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), nullptr, 0, nullptr, nullptr);
        if (needed <= 0) return std::string();
        std::string out(static_cast<size_t>(needed), '\0');
        WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), out.data(), needed, nullptr, nullptr);
        return out;
    }

    static bool IsExplorerClass(HWND h) {
        if (!h || !IsWindow(h)) return false;
        wchar_t cls[64]{};
        if (GetClassNameW(h, cls, 64) <= 0) return false;
        return wcscmp(cls, L"CabinetWClass") == 0 || wcscmp(cls, L"ExploreWClass") == 0;
    }

    static bool IsExistingDirectory(const std::wstring& p) {
        if (p.empty()) return false;
        DWORD attrs = GetFileAttributesW(p.c_str());
        return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    }

    static bool QueryFolderViewFromDisp(IDispatch* disp, ComPtr<IFolderView>& out_fv) {
        if (!disp) return false;
        ComPtr<IServiceProvider> sp;
        if (FAILED(disp->QueryInterface(IID_PPV_ARGS(&sp))) || !sp) return false;
        ComPtr<IShellBrowser> sb;
        if (FAILED(sp->QueryService(SID_STopLevelBrowser, IID_PPV_ARGS(&sb))) || !sb) return false;
        ComPtr<IShellView> sv;
        if (FAILED(sb->QueryActiveShellView(&sv)) || !sv) return false;
        return SUCCEEDED(sv.As(&out_fv)) && out_fv != nullptr;
    }

    static std::wstring FolderPathFromView(IFolderView* fv) {
        if (!fv) return L"";
        ComPtr<IPersistFolder2> pf2;
        if (FAILED(fv->GetFolder(IID_PPV_ARGS(&pf2))) || !pf2) return L"";
        LPITEMIDLIST pidl = nullptr;
        if (FAILED(pf2->GetCurFolder(&pidl)) || !pidl) return L"";
        wchar_t buf[MAX_PATH * 2]{};
        std::wstring result;
        if (SHGetPathFromIDListW(pidl, buf) && buf[0] != L'\0') {
            result = buf;
        }
        CoTaskMemFree(pidl);
        return IsExistingDirectory(result) ? result : L"";
    }

    static std::vector<std::wstring> SelectedFilesFromView(IFolderView* fv) {
        std::vector<std::wstring> items_out;
        if (!fv) return items_out;
        ComPtr<IShellItemArray> items;
        if (FAILED(fv->Items(SVGIO_SELECTION, IID_PPV_ARGS(&items))) || !items) return items_out;
        DWORD count = 0;
        if (FAILED(items->GetCount(&count)) || count == 0) return items_out;
        const DWORD cap = std::min<DWORD>(count, 64);
        for (DWORD i = 0; i < cap; ++i) {
            ComPtr<IShellItem> item;
            if (FAILED(items->GetItemAt(i, &item)) || !item) continue;
            PWSTR wpath = nullptr;
            if (SUCCEEDED(item->GetDisplayName(SIGDN_FILESYSPATH, &wpath)) && wpath) {
                std::wstring p(wpath);
                CoTaskMemFree(wpath);
                DWORD attrs = GetFileAttributesW(p.c_str());
                // Include BOTH regular files AND directories, strictly skipping symlinks/junctions
                if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0) {
                    items_out.push_back(std::move(p));
                }
            }
        }
        return items_out;
    }

    static HWND FindActiveWin11TabHwnd(HWND explorer_root) {
        HWND tab = nullptr;
        while ((tab = FindWindowExW(explorer_root, tab, L"ShellTabWindowClass", nullptr)) != nullptr) {
            if (IsWindowVisible(tab)) {
                return tab;
            }
        }
        return nullptr;
    }

    static bool FindExplorerViewForHwnd(IShellWindows* sw, HWND target_root, ComPtr<IFolderView>& out_fv) {
        if (!sw || !IsExplorerClass(target_root)) return false;
        long count = 0;
        if (FAILED(sw->get_Count(&count)) || count <= 0) return false;
        // On Windows 11 tabbed Explorer, multiple IShellWindows entries share the same CabinetWClass
        // top-level HWND; match IShellBrowser::GetWindow() against the visible ShellTabWindowClass!
        HWND active_tab = FindActiveWin11TabHwnd(target_root);
        ComPtr<IFolderView> fallback_fv;
        for (long i = 0; i < count; ++i) {
            VARIANT idx{};
            idx.vt = VT_I4;
            idx.lVal = i;
            ComPtr<IDispatch> disp;
            if (FAILED(sw->Item(idx, &disp)) || !disp) continue;
            ComPtr<IWebBrowserApp> wb;
            if (FAILED(disp.As(&wb)) || !wb) continue;
            SHANDLE_PTR raw_hwnd = 0;
            if (FAILED(wb->get_HWND(&raw_hwnd))) continue;
            if (reinterpret_cast<HWND>(raw_hwnd) != target_root) continue;

            ComPtr<IServiceProvider> sp;
            if (FAILED(disp->QueryInterface(IID_PPV_ARGS(&sp))) || !sp) continue;
            ComPtr<IShellBrowser> sb;
            if (FAILED(sp->QueryService(SID_STopLevelBrowser, IID_PPV_ARGS(&sb))) || !sb) continue;
            ComPtr<IShellView> sv;
            if (FAILED(sb->QueryActiveShellView(&sv)) || !sv) continue;
            ComPtr<IFolderView> fv;
            if (FAILED(sv.As(&fv)) || !fv) continue;

            if (active_tab) {
                HWND sb_hwnd = nullptr;
                if (SUCCEEDED(sb->GetWindow(&sb_hwnd)) && sb_hwnd == active_tab) {
                    out_fv = fv;
                    return true;
                }
            }
            if (!fallback_fv) {
                fallback_fv = fv;
            }
        }
        if (fallback_fv) {
            out_fv = fallback_fv;
            return true;
        }
        return false;
    }

    static std::wstring GetExplorerDirForHwnd(HWND target_root) {
        if (!IsExplorerClass(target_root)) return L"";
        ScopedCom com;
        ComPtr<IShellWindows> sw;
        if (FAILED(CoCreateInstance(CLSID_ShellWindows, nullptr, CLSCTX_LOCAL_SERVER, IID_PPV_ARGS(&sw))) || !sw) {
            return L"";
        }
        ComPtr<IFolderView> fv;
        if (FindExplorerViewForHwnd(sw.Get(), target_root, fv)) {
            return FolderPathFromView(fv.Get());
        }
        return L"";
    }

    static BOOL CALLBACK FindTopVisibleExplorerProc(HWND hwnd, LPARAM lparam) {
        if (!IsWindowVisible(hwnd) || IsIconic(hwnd)) return TRUE;
        if (!IsExplorerClass(hwnd)) return TRUE;
        *reinterpret_cast<HWND*>(lparam) = hwnd;
        return FALSE;
    }

    static std::wstring GetMostRecentVisibleExplorerDir() {
        HWND top_explorer = nullptr;
        EnumWindows(FindTopVisibleExplorerProc, reinterpret_cast<LPARAM>(&top_explorer));
        if (!top_explorer) return L"";
        return GetExplorerDirForHwnd(top_explorer);
    }

    static std::wstring GetActiveOrCursorExplorerDir() {
        HWND fg = GetForegroundWindow();
        std::wstring d = GetExplorerDirForHwnd(fg);
        if (!d.empty()) return d;
        POINT pt{};
        if (GetCursorPos(&pt)) {
            HWND under = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            if (under && under != fg) {
                d = GetExplorerDirForHwnd(under);
                if (!d.empty()) return d;
            }
        }
        // If foreground is our own ZeroBound window, check topmost visible Explorer window.
        DWORD fg_pid = 0;
        if (fg) GetWindowThreadProcessId(fg, &fg_pid);
        if (fg_pid == GetCurrentProcessId()) {
            d = GetMostRecentVisibleExplorerDir();
            if (!d.empty()) return d;
        }
        return L"";
    }

    static std::vector<std::wstring> GetSelectedFilesFromActiveShell() {
        ScopedCom com;
        ComPtr<IShellWindows> sw;
        if (FAILED(CoCreateInstance(CLSID_ShellWindows, nullptr, CLSCTX_LOCAL_SERVER, IID_PPV_ARGS(&sw))) || !sw) {
            return {};
        }

        // 1. Check foreground Explorer window first
        HWND fg = GetForegroundWindow();
        ComPtr<IFolderView> fv;
        if (FindExplorerViewForHwnd(sw.Get(), fg, fv)) {
            auto files = SelectedFilesFromView(fv.Get());
            if (!files.empty()) return files;
        }

        // 2. Check Explorer window directly under cursor
        POINT pt{};
        if (GetCursorPos(&pt)) {
            HWND under = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            if (under && under != fg && FindExplorerViewForHwnd(sw.Get(), under, fv)) {
                auto files = SelectedFilesFromView(fv.Get());
                if (!files.empty()) return files;
            }
        }

        // 3. Fall back to Windows Desktop shell view selection (`SWC_DESKTOP`)
        VARIANT v_empty{};
        VariantInit(&v_empty);
        long desk_hwnd = 0;
        ComPtr<IDispatch> desk_disp;
        if (SUCCEEDED(sw->FindWindowSW(&v_empty, &v_empty, SWC_DESKTOP, &desk_hwnd, SWFO_NEEDDISPATCH, &desk_disp)) &&
            desk_disp) {
            ComPtr<IFolderView> desk_fv;
            if (QueryFolderViewFromDisp(desk_disp.Get(), desk_fv)) {
                return SelectedFilesFromView(desk_fv.Get());
            }
        }
        return {};
    }

    static std::wstring DefaultLocalSaveDir() {
        wchar_t buf[MAX_PATH * 2]{};
        const DWORD cap = static_cast<DWORD>(sizeof(buf) / sizeof(buf[0]));
        DWORD n = GetEnvironmentVariableW(L"USERPROFILE", buf, cap);
        if (n == 0 || n >= cap) return L"";
        std::wstring base(buf, n);
        if (!base.empty() && base.back() != L'\\' && base.back() != L'/') base.push_back(L'\\');
        std::wstring desktop = base + L"Desktop";
        if (IsExistingDirectory(desktop)) return desktop;
        std::wstring dl = base + L"Downloads\\ZeroBound";
        CreateDirectoryW((base + L"Downloads").c_str(), nullptr);
        CreateDirectoryW(dl.c_str(), nullptr);
        return IsExistingDirectory(dl) ? dl : L"";
    }
};

}  // namespace

// ============================================================================
// ============================================================================
// 0. Windows 超级屏 (Virtual Display / Super Screen) Manager
//    Tier 1: Parsec WHQL-signed VDD (Root\Parsec\VDA) hot-plug + 100ms watchdog
//    Tier 2: Existing Virtual Display adapter (MttVDD / ZeroBoundIdd / UU / IddCx)
//    Tier 3: Native / GPU DSR / VSR volatile display mode switch
//    Guaranteed automatic unplug & original topology rollback on session exit.
// ============================================================================

struct ZbSuperScreenManager {
    static constexpr DWORD kIoctlAdd = 0x0022E004;
    static constexpr DWORD kIoctlRemove = 0x0022A008;
    static constexpr DWORD kIoctlUpdate = 0x0022A00C;

    static GUID ParsecVddGuid() {
        return GUID{0x00b41627, 0x04c4, 0x429e, {0xa2, 0x6e, 0x02, 0x65, 0xcf, 0x50, 0xc8, 0xfa}};
    }

    static HANDLE OpenParsecVddHandle() {
        GUID guid = ParsecVddGuid();
        HDEVINFO dev_info = SetupDiGetClassDevsW(
            &guid, nullptr, nullptr, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if (dev_info == INVALID_HANDLE_VALUE) return INVALID_HANDLE_VALUE;

        SP_DEVICE_INTERFACE_DATA if_data{};
        if_data.cbSize = sizeof(if_data);
        HANDLE h = INVALID_HANDLE_VALUE;
        if (SetupDiEnumDeviceInterfaces(dev_info, nullptr, &guid, 0, &if_data)) {
            DWORD req_size = 0;
            SetupDiGetDeviceInterfaceDetailW(dev_info, &if_data, nullptr, 0, &req_size, nullptr);
            if (req_size > 0) {
                std::vector<uint8_t> buf(req_size);
                auto* detail = reinterpret_cast<PSP_DEVICE_INTERFACE_DETAIL_DATA_W>(buf.data());
                detail->cbSize = sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W);
                if (SetupDiGetDeviceInterfaceDetailW(dev_info, &if_data, detail, req_size, nullptr, nullptr)) {
                    h = CreateFileW(
                        detail->DevicePath,
                        GENERIC_READ | GENERIC_WRITE,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        nullptr,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED | FILE_FLAG_WRITE_THROUGH,
                        nullptr);
                }
            }
        }
        SetupDiDestroyDeviceInfoList(dev_info);
        return h;
    }

    static bool SendVddIoctl(HANDLE h, DWORD code, const uint8_t* in_buf, DWORD in_len, uint8_t* out_buf, DWORD out_len) {
        if (h == INVALID_HANDLE_VALUE) return false;
        OVERLAPPED ov{};
        ov.hEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!ov.hEvent) return false;
        DWORD br = 0;
        BOOL ok = DeviceIoControl(h, code, const_cast<uint8_t*>(in_buf), in_len, out_buf, out_len, &br, &ov);
        if (!ok && GetLastError() == ERROR_IO_PENDING) {
            ok = GetOverlappedResultEx(h, &ov, &br, 3000, FALSE);
            if (!ok) CancelIoEx(h, &ov);
        }
        CloseHandle(ov.hEvent);
        return ok != FALSE;
    }

    static bool IsVirtualDisplayDeviceString(const std::wstring& s) {
        std::wstring low = s;
        for (auto& ch : low) ch = static_cast<wchar_t>(towlower(ch));
        return low.find(L"parsec") != std::wstring::npos ||
               low.find(L"virtual display") != std::wstring::npos ||
               low.find(L"iddsample") != std::wstring::npos ||
               low.find(L"zerobound") != std::wstring::npos ||
               low.find(L"mttvdd") != std::wstring::npos ||
               low.find(L"indirect display") != std::wstring::npos;
    }

    static bool FindExistingVirtualDisplayName(std::wstring& out_dev_name) {
        DISPLAY_DEVICEW dd{};
        dd.cb = sizeof(dd);
        for (DWORD idx = 0; EnumDisplayDevicesW(nullptr, idx, &dd, 0); ++idx) {
            if ((dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) &&
                IsVirtualDisplayDeviceString(dd.DeviceString)) {
                out_dev_name = dd.DeviceName;
                return true;
            }
            dd.cb = sizeof(dd);
        }
        return false;
    }

    static bool IsDriverAvailable() {
        HANDLE h = OpenParsecVddHandle();
        if (h != INVALID_HANDLE_VALUE) {
            CloseHandle(h);
            return true;
        }
        std::wstring existing;
        return FindExistingVirtualDisplayName(existing);
    }

    static bool ApplyDisplayMode(const std::wstring& dev_name, uint32_t w, uint32_t h, uint32_t fps, bool persistent_reg) {
        DEVMODEW best{};
        bool found_exact = false;
        DEVMODEW dm{};
        dm.dmSize = sizeof(dm);
        for (DWORD m = 0; EnumDisplaySettingsExW(dev_name.c_str(), m, &dm, 0); ++m) {
            if (dm.dmPelsWidth == w && dm.dmPelsHeight == h && dm.dmBitsPerPel == 32) {
                if (!found_exact ||
                    std::abs(static_cast<int>(dm.dmDisplayFrequency) - static_cast<int>(fps)) <
                        std::abs(static_cast<int>(best.dmDisplayFrequency) - static_cast<int>(fps))) {
                    best = dm;
                    found_exact = true;
                }
            }
            dm.dmSize = sizeof(dm);
        }
        if (!found_exact) {
            // Try direct mode request on virtual display drivers that synthesize custom resolutions
            ZeroMemory(&best, sizeof(best));
            best.dmSize = sizeof(best);
            best.dmPelsWidth = w;
            best.dmPelsHeight = h;
            best.dmBitsPerPel = 32;
            best.dmDisplayFrequency = std::clamp(fps, 30u, 240u);
            best.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
        } else {
            best.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
        }
        DWORD flags = persistent_reg ? CDS_UPDATEREGISTRY : 0;
        LONG rc = ChangeDisplaySettingsExW(dev_name.c_str(), &best, nullptr, flags, nullptr);
        if (rc != DISP_CHANGE_SUCCESSFUL) {
            // Retry without forcing refresh rate (some monitors expose 2K/4K only at 60Hz)
            best.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
            rc = ChangeDisplaySettingsExW(dev_name.c_str(), &best, nullptr, flags, nullptr);
        }
        return rc == DISP_CHANGE_SUCCESSFUL;
    }

    HANDLE vdd_handle = INVALID_HANDLE_VALUE;
    int vdd_display_index = -1;
    std::atomic<bool> vdd_hb_stop{false};
    std::thread vdd_hb_thread;

    bool saved_orig_mode = false;
    std::wstring orig_dev_name;
    DEVMODEW orig_dev_mode{};
    bool changed_primary_mode = false;

    std::wstring active_dev_name;
    bool super_screen_active = false;

    void SavePrimarySnapshotIfNeeded() {
        if (saved_orig_mode) return;
        DISPLAY_DEVICEW dd{};
        dd.cb = sizeof(dd);
        for (DWORD idx = 0; EnumDisplayDevicesW(nullptr, idx, &dd, 0); ++idx) {
            if (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) {
                DEVMODEW cur{};
                cur.dmSize = sizeof(cur);
                if (EnumDisplaySettingsExW(dd.DeviceName, ENUM_CURRENT_SETTINGS, &cur, 0)) {
                    orig_dev_name = dd.DeviceName;
                    orig_dev_mode = cur;
                    saved_orig_mode = true;
                }
                break;
            }
            dd.cb = sizeof(dd);
        }
    }

    bool Activate(uint32_t want_w, uint32_t want_h, uint32_t want_fps) {
        SavePrimarySnapshotIfNeeded();
        if (want_w < 640 || want_h < 480) return false;

        // Tier 1: Hot-plug Parsec WHQL-signed virtual display if installed
        if (vdd_handle == INVALID_HANDLE_VALUE) {
            HANDLE h = OpenParsecVddHandle();
            if (h != INVALID_HANDLE_VALUE) {
                uint8_t in_buf[32]{};
                uint8_t out_buf[4]{};
                if (SendVddIoctl(h, kIoctlAdd, in_buf, sizeof(in_buf), out_buf, sizeof(out_buf))) {
                    int idx = 0;
                    std::memcpy(&idx, out_buf, 4);
                    vdd_handle = h;
                    vdd_display_index = idx;
                    vdd_hb_stop.store(false, std::memory_order_release);
                    vdd_hb_thread = std::thread([this]() {
                        uint8_t hb[32]{};
                        while (!vdd_hb_stop.load(std::memory_order_acquire)) {
                            SendVddIoctl(vdd_handle, kIoctlUpdate, hb, sizeof(hb), nullptr, 0);
                            Sleep(100);
                        }
                    });
                    // Wait up to 1.5s for Windows DWM to enumerate the new virtual monitor
                    std::wstring vdd_dev;
                    for (int w_try = 0; w_try < 30; ++w_try) {
                        if (FindExistingVirtualDisplayName(vdd_dev)) break;
                        Sleep(50);
                    }
                    if (!vdd_dev.empty()) {
                        ApplyDisplayMode(vdd_dev, want_w, want_h, want_fps, false);
                        active_dev_name = vdd_dev;
                        super_screen_active = true;
                        return true;
                    }
                } else {
                    CloseHandle(h);
                }
            }
        } else if (!active_dev_name.empty()) {
            // Already hot-plugged: just switch virtual display resolution live!
            ApplyDisplayMode(active_dev_name, want_w, want_h, want_fps, false);
            super_screen_active = true;
            return true;
        }

        // Tier 2: Reuse any already-attached Virtual Display Adapter (MttVDD / ZeroBoundIdd / UU)
        std::wstring existing_vdd;
        if (FindExistingVirtualDisplayName(existing_vdd)) {
            if (ApplyDisplayMode(existing_vdd, want_w, want_h, want_fps, false)) {
                active_dev_name = existing_vdd;
                super_screen_active = true;
                return true;
            }
        }

        // Tier 3: Native / GPU DSR / VSR mode switch on primary display (volatile, auto-restored!)
        if (saved_orig_mode && !orig_dev_name.empty()) {
            if (ApplyDisplayMode(orig_dev_name, want_w, want_h, want_fps, false)) {
                changed_primary_mode = true;
                active_dev_name = orig_dev_name;
                super_screen_active = true;
                return true;
            }
        }
        return false;
    }

    void Restore() {
        super_screen_active = false;
        active_dev_name.clear();

        if (vdd_handle != INVALID_HANDLE_VALUE) {
            vdd_hb_stop.store(true, std::memory_order_release);
            if (vdd_hb_thread.joinable()) {
                vdd_hb_thread.join();
            }
            if (vdd_display_index >= 0) {
                uint8_t in_buf[32]{};
                in_buf[0] = static_cast<uint8_t>((vdd_display_index >> 8) & 0xFF);
                in_buf[1] = static_cast<uint8_t>(vdd_display_index & 0xFF);
                SendVddIoctl(vdd_handle, kIoctlRemove, in_buf, sizeof(in_buf), nullptr, 0);
                vdd_display_index = -1;
            }
            CloseHandle(vdd_handle);
            vdd_handle = INVALID_HANDLE_VALUE;
        }

        if (changed_primary_mode && saved_orig_mode && !orig_dev_name.empty()) {
            orig_dev_mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
            ChangeDisplaySettingsExW(orig_dev_name.c_str(), &orig_dev_mode, nullptr, 0, nullptr);
            changed_primary_mode = false;
        }
    }

    ~ZbSuperScreenManager() {
        Restore();
    }
};

// ============================================================================
// Secure-Desktop (Winlogon / UAC) Dedicated Windowless GDI Helper
// ============================================================================
// Per AGENTS.md §1.3.1 exemption: ONLY engaged temporarily when DXGI Desktop Duplication is
// unavailable during Windows Winlogon / UAC secure desktop lifetime, running on a clean
// windowless thread (no COM/D3D/GDI hooks so `SetThreadDesktop` never fails with ERROR_BUSY),
// and immediately exited to restore zero-copy DXGI DDA upon returning to `Default` desktop.
struct ZbSecureDesktopGdiHelper {
    std::thread worker;
    std::mutex mu;
    std::condition_variable cv_req;
    std::condition_variable cv_done;
    bool stop = false;
    bool req_pending = false;
    bool req_ok = false;
    int32_t req_x = 0;
    int32_t req_y = 0;
    uint32_t req_w = 0;
    uint32_t req_h = 0;
    std::vector<uint8_t> req_pixels;
    HDESK owned_desk = nullptr;

    static bool IsActiveInputDesktopSecure() {
        HDESK hdesk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
        if (!hdesk) {
            // If even DESKTOP_READOBJECTS is denied (e.g. non-SYSTEM on UAC), treat as secure.
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        wchar_t name[128]{};
        DWORD needed = 0;
        bool is_secure = false;
        if (GetUserObjectInformationW(hdesk, UOI_NAME, name, sizeof(name), &needed) && needed >= 2) {
            is_secure = (_wcsicmp(name, L"Default") != 0);
        }
        CloseDesktop(hdesk);
        return is_secure;
    }

    bool AttachWorkerToInputDesktop() {
        HDESK hdesk = OpenInputDesktop(
            0, FALSE, DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP);
        if (!hdesk) {
            hdesk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
        }
        if (!hdesk) return false;
        HDESK cur = GetThreadDesktop(GetCurrentThreadId());
        wchar_t cur_name[128]{};
        wchar_t new_name[128]{};
        DWORD n1 = 0, n2 = 0;
        if (cur &&
            GetUserObjectInformationW(cur, UOI_NAME, cur_name, sizeof(cur_name), &n1) &&
            GetUserObjectInformationW(hdesk, UOI_NAME, new_name, sizeof(new_name), &n2) &&
            _wcsicmp(cur_name, new_name) == 0) {
            CloseDesktop(hdesk);
            return true;
        }
        if (SetThreadDesktop(hdesk)) {
            if (owned_desk) CloseDesktop(owned_desk);
            owned_desk = hdesk;
            return true;
        }
        CloseDesktop(hdesk);
        return false;
    }

    void EnsureStarted() {
        if (worker.joinable()) return;
        stop = false;
        worker = std::thread([this]() {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
            HDESK worker_initial_desk = GetThreadDesktop(GetCurrentThreadId());
            for (;;) {
                int32_t cx = 0, cy = 0;
                uint32_t cw = 0, ch = 0;
                {
                    std::unique_lock<std::mutex> lk(mu);
                    cv_req.wait(lk, [this]() { return stop || req_pending; });
                    if (stop) break;
                    cx = req_x;
                    cy = req_y;
                    cw = req_w;
                    ch = req_h;
                }
                bool ok = false;
                if (AttachWorkerToInputDesktop() && cw >= 64 && ch >= 64) {
                    HDC hdc_scr = GetDC(nullptr);
                    if (hdc_scr) {
                        HDC hdc_mem = CreateCompatibleDC(hdc_scr);
                        HBITMAP hbm = CreateCompatibleBitmap(hdc_scr, static_cast<int>(cw), static_cast<int>(ch));
                        if (hdc_mem && hbm) {
                            HGDIOBJ old = SelectObject(hdc_mem, hbm);
                            // SRCCOPY | CAPTUREBLT captures WS_EX_LAYERED UAC dimmers & system popups.
                            BitBlt(
                                hdc_mem, 0, 0, static_cast<int>(cw), static_cast<int>(ch),
                                hdc_scr, cx, cy, SRCCOPY | CAPTUREBLT);
                            SelectObject(hdc_mem, old);

                            try {
                                std::vector<uint8_t> tmp(static_cast<size_t>(cw) * ch * 4u);
                                BITMAPINFO bmi{};
                                bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
                                bmi.bmiHeader.biWidth = static_cast<LONG>(cw);
                                bmi.bmiHeader.biHeight = -static_cast<LONG>(ch);
                                bmi.bmiHeader.biPlanes = 1;
                                bmi.bmiHeader.biBitCount = 32;
                                bmi.bmiHeader.biCompression = BI_RGB;
                                if (GetDIBits(hdc_mem, hbm, 0, ch, tmp.data(), &bmi, DIB_RGB_COLORS) > 0) {
                                    std::lock_guard<std::mutex> lk(mu);
                                    req_pixels.swap(tmp);
                                    ok = true;
                                }
                            } catch (...) {
                                ok = false;
                            }
                        }
                        if (hbm) DeleteObject(hbm);
                        if (hdc_mem) DeleteDC(hdc_mem);
                        ReleaseDC(nullptr, hdc_scr);
                    }
                }
                {
                    std::lock_guard<std::mutex> lk(mu);
                    req_ok = ok;
                    req_pending = false;
                }
                cv_done.notify_one();
            }
            if (owned_desk) {
                if (worker_initial_desk && GetThreadDesktop(GetCurrentThreadId()) == owned_desk) {
                    (void)SetThreadDesktop(worker_initial_desk);
                }
                CloseDesktop(owned_desk);
                owned_desk = nullptr;
            }
        });
    }

    bool CaptureBgra(int32_t cx, int32_t cy, uint32_t cw, uint32_t ch, std::vector<uint8_t>& out) {
        EnsureStarted();
        std::unique_lock<std::mutex> lk(mu);
        req_x = cx;
        req_y = cy;
        req_w = cw;
        req_h = ch;
        req_ok = false;
        req_pending = true;
        cv_req.notify_one();
        cv_done.wait(lk, [this]() { return !req_pending || stop; });
        if (!req_ok || req_pixels.size() < static_cast<size_t>(cw) * ch * 4u) return false;
        out.swap(req_pixels);
        return true;
    }

    void Shutdown() {
        {
            std::lock_guard<std::mutex> lk(mu);
            stop = true;
            req_pending = false;
        }
        cv_req.notify_all();
        cv_done.notify_all();
        if (worker.joinable()) {
            worker.join();
        }
        req_pixels.clear();
        req_pixels.shrink_to_fit();
    }

    ~ZbSecureDesktopGdiHelper() {
        Shutdown();
    }
};

// ============================================================================
// 1. Windows Host: DXGI Desktop Duplication + GPU VideoProcessor NV12 + MF H.264
// ============================================================================

struct ZbWinH264Enc {
    ZbSuperScreenManager super_screen;
    ZbSecureDesktopGdiHelper secure_gdi;
    bool secure_desktop_fallback_active = false;
    std::chrono::steady_clock::time_point last_dda_probe{};
    std::chrono::steady_clock::time_point last_secure_gdi_frame{};
    std::vector<uint8_t> secure_gdi_scratch;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> ctx;
    ComPtr<IDXGIOutputDuplication> dup;
    ComPtr<ID3D11VideoDevice> video_dev;
    ComPtr<ID3D11VideoContext> video_ctx;
    ComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ComPtr<ID3D11VideoProcessor> vp;
    static constexpr int kNv12RingSize = ZbGpuClearTextNv12Shader::kRingSize;
    ComPtr<ID3D11Texture2D> bgra_copy;
    ComPtr<ID3D11Texture2D> nv12_tex[kNv12RingSize];
    ComPtr<ID3D11Texture2D> nv12_staging;
    ComPtr<ID3D11VideoProcessorOutputView> vp_out_view[kNv12RingSize];
    int nv12_slot = 0;
    ZbGpuClearTextNv12Shader clear_text_shader;
    ComPtr<IMFDXGIDeviceManager> dxgi_mgr;
    UINT reset_token = 0;

    ComPtr<IMFTransform> mft;
    ComPtr<IMFMediaEventGenerator> event_gen;
    ComPtr<ICodecAPI> codec_api;
    bool is_async_hw = false;
    bool use_dxgi_input = false;
    bool has_captured_frame = false;
    bool deferred_force_idr = false;
    int pending_need_input = 0;
    int frames_in_flight = 0;

    int32_t cap_left = 0;
    int32_t cap_top = 0;
    uint32_t src_w = 0;
    uint32_t src_h = 0;
    uint32_t enc_w = 0;
    uint32_t enc_h = 0;
    uint32_t fps = 60;
    uint32_t bitrate_bps = 18000000;
    int64_t frame_index = 0;

    std::vector<uint8_t> cached_sps_pps;
    std::deque<std::vector<uint8_t>> pending_outputs;
    std::vector<uint8_t> scratch_out_buf;

    bool InitD3DAndDup(uint32_t target_max_w, uint32_t target_max_h, bool want_super_screen) {
        // Auto-activate Super Screen when explicitly requested OR when client wants a resolution
        // larger than the physical primary display (UU Remote behavior!).
        const uint32_t phys_w = static_cast<uint32_t>(std::max(640, GetSystemMetrics(SM_CXSCREEN)));
        const uint32_t eff_h = target_max_h >= 480
            ? target_max_h
            : std::max(480u, (target_max_w * 9u) / 16u);
        if (want_super_screen || target_max_w > phys_w) {
            super_screen.Activate(target_max_w, eff_h, fps);
            Sleep(150);  // Allow DWM to settle DXGI output topology
        }

        // Enumerate all DXGI adapters & outputs so we bind the exact adapter hosting the
        // Super Screen (or primary display if Super Screen is not active).
        ComPtr<IDXGIFactory1> factory1;
        ComPtr<IDXGIAdapter1> chosen_adapter;
        ComPtr<IDXGIOutput> chosen_output;
        if (SUCCEEDED(CreateDXGIFactory1(IID_PPV_ARGS(&factory1)))) {
            for (UINT ai = 0;; ++ai) {
                ComPtr<IDXGIAdapter1> ad;
                if (FAILED(factory1->EnumAdapters1(ai, &ad))) break;
                for (UINT oi = 0;; ++oi) {
                    ComPtr<IDXGIOutput> out;
                    if (FAILED(ad->EnumOutputs(oi, &out))) break;
                    DXGI_OUTPUT_DESC od{};
                    if (SUCCEEDED(out->GetDesc(&od)) && od.AttachedToDesktop) {
                        if (!super_screen.active_dev_name.empty()) {
                            if (wcscmp(od.DeviceName, super_screen.active_dev_name.c_str()) == 0) {
                                chosen_adapter = ad;
                                chosen_output = out;
                                break;
                            }
                        } else if (!chosen_output) {
                            chosen_adapter = ad;
                            chosen_output = out;
                        }
                    }
                }
                if (chosen_output && !super_screen.active_dev_name.empty()) break;
            }
        }

        UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
        D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0;
        HRESULT hr = D3D11CreateDevice(
            chosen_adapter.Get(),
            chosen_adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE,
            nullptr, flags, levels, 2, D3D11_SDK_VERSION, &device, &fl, &ctx);
        if (FAILED(hr)) {
            hr = D3D11CreateDevice(
                nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags,
                levels, 2, D3D11_SDK_VERSION, &device, &fl, &ctx);
            if (FAILED(hr)) return false;
        }

        ComPtr<ID3D10Multithread> mt;
        if (SUCCEEDED(device.As(&mt))) {
            mt->SetMultithreadProtected(TRUE);
        }

        if (!RecreateDuplication()) {
            // Strictly per AGENTS.md §1.3.1 exemption: ONLY engage temporary secure-desktop
            // compatible capture if the active input desktop is genuinely Winlogon / UAC.
            // Never degrade normal Default desktop initialization to CPU GDI.
            if (!ZbSecureDesktopGdiHelper::IsActiveInputDesktopSecure()) {
                return false;
            }
            cap_left = 0;
            cap_top = 0;
            src_w = static_cast<uint32_t>(std::max(640, GetSystemMetrics(SM_CXSCREEN)));
            src_h = static_cast<uint32_t>(std::max(480, GetSystemMetrics(SM_CYSCREEN)));
            secure_desktop_fallback_active = true;
            last_dda_probe = std::chrono::steady_clock::now();
        }

        uint32_t cap_w = std::clamp(target_max_w, 640u, 3840u);
        if (src_w > cap_w) {
            enc_w = cap_w & ~1u;
            enc_h = std::max(2u, static_cast<uint32_t>((uint64_t(src_h) * enc_w) / src_w)) & ~1u;
        } else {
            enc_w = src_w & ~1u;
            enc_h = src_h & ~1u;
        }

        if (FAILED(device.As(&video_dev)) || FAILED(ctx.As(&video_ctx))) return false;

        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = src_w;
        desc.InputHeight = src_h;
        desc.OutputWidth = enc_w;
        desc.OutputHeight = enc_h;
        desc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_QUALITY;
        if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) {
            desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
            if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) return false;
        }
        if (FAILED(video_dev->CreateVideoProcessor(vp_enum.Get(), 0, &vp))) return false;

        D3D11_TEXTURE2D_DESC bgra_desc{};
        bgra_desc.Width = src_w;
        bgra_desc.Height = src_h;
        bgra_desc.MipLevels = 1;
        bgra_desc.ArraySize = 1;
        bgra_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        bgra_desc.SampleDesc.Count = 1;
        bgra_desc.Usage = D3D11_USAGE_DEFAULT;
        bgra_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&bgra_desc, nullptr, &bgra_copy))) return false;

        D3D11_TEXTURE2D_DESC nv12_desc{};
        nv12_desc.Width = enc_w;
        nv12_desc.Height = enc_h;
        nv12_desc.MipLevels = 1;
        nv12_desc.ArraySize = 1;
        nv12_desc.Format = DXGI_FORMAT_NV12;
        nv12_desc.SampleDesc.Count = 1;
        nv12_desc.Usage = D3D11_USAGE_DEFAULT;
        nv12_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov_desc{};
        ov_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        ov_desc.Texture2D.MipSlice = 0;
        for (int i = 0; i < kNv12RingSize; ++i) {
            if (FAILED(device->CreateTexture2D(&nv12_desc, nullptr, &nv12_tex[i]))) return false;
            if (FAILED(video_dev->CreateVideoProcessorOutputView(
                    nv12_tex[i].Get(), vp_enum.Get(), &ov_desc, &vp_out_view[i]))) {
                return false;
            }
        }
        nv12_slot = 0;

        // Prefer our exact GPU HLSL ClearType-safe BT.709 Studio shader directly into the 4-slot
        // nv12_tex ring (zero CPU readback, zero async HW encoder overwrite race).
        clear_text_shader.Init(device.Get(), bgra_copy.Get(), nv12_tex, src_w, src_h, enc_w, enc_h);

        D3D11_TEXTURE2D_DESC stg_desc = nv12_desc;
        stg_desc.Usage = D3D11_USAGE_STAGING;
        stg_desc.BindFlags = 0;
        stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (FAILED(device->CreateTexture2D(&stg_desc, nullptr, &nv12_staging))) return false;

        if (SUCCEEDED(MFCreateDXGIDeviceManager(&reset_token, &dxgi_mgr))) {
            dxgi_mgr->ResetDevice(device.Get(), reset_token);
        }
        return true;
    }

    bool RebuildInputSurfacesIfSrcChanged(uint32_t new_w, uint32_t new_h) {
        if (bgra_copy && new_w == src_w && new_h == src_h) {
            return true;
        }
        src_w = new_w;
        src_h = new_h;
        if (!device || enc_w == 0 || enc_h == 0) {
            return true;
        }
        D3D11_TEXTURE2D_DESC bgra_desc{};
        bgra_desc.Width = src_w;
        bgra_desc.Height = src_h;
        bgra_desc.MipLevels = 1;
        bgra_desc.ArraySize = 1;
        bgra_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        bgra_desc.SampleDesc.Count = 1;
        bgra_desc.Usage = D3D11_USAGE_DEFAULT;
        bgra_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        ComPtr<ID3D11Texture2D> new_bgra;
        if (FAILED(device->CreateTexture2D(&bgra_desc, nullptr, &new_bgra))) {
            return false;
        }
        bgra_copy = new_bgra;
        if (video_dev && video_ctx) {
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
            desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
            desc.InputWidth = src_w;
            desc.InputHeight = src_h;
            desc.OutputWidth = enc_w;
            desc.OutputHeight = enc_h;
            desc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_QUALITY;
            ComPtr<ID3D11VideoProcessorEnumerator> new_enum;
            if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &new_enum))) {
                desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
                (void)video_dev->CreateVideoProcessorEnumerator(&desc, &new_enum);
            }
            if (new_enum) {
                ComPtr<ID3D11VideoProcessor> new_vp;
                if (SUCCEEDED(video_dev->CreateVideoProcessor(new_enum.Get(), 0, &new_vp))) {
                    vp_enum = new_enum;
                    vp = new_vp;
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov_desc{};
                    ov_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
                    ov_desc.Texture2D.MipSlice = 0;
                    for (int i = 0; i < kNv12RingSize; ++i) {
                        if (nv12_tex[i]) {
                            vp_out_view[i].Reset();
                            (void)video_dev->CreateVideoProcessorOutputView(
                                nv12_tex[i].Get(), vp_enum.Get(), &ov_desc, &vp_out_view[i]);
                        }
                    }
                }
            }
        }
        clear_text_shader.Init(device.Get(), bgra_copy.Get(), nv12_tex, src_w, src_h, enc_w, enc_h);
        return true;
    }

    bool RecreateDuplication() {
        dup.Reset();
        if (!device) return false;
        ComPtr<IDXGIDevice> dxgi_dev;
        if (FAILED(device.As(&dxgi_dev))) return false;
        ComPtr<IDXGIAdapter> adapter;
        if (FAILED(dxgi_dev->GetAdapter(&adapter))) return false;

        // Refresh adapter outputs via a current IDXGIFactory1 if topology changed across desktop switch.
        ComPtr<IDXGIFactory1> parent_factory;
        if (SUCCEEDED(adapter->GetParent(IID_PPV_ARGS(&parent_factory))) && !parent_factory->IsCurrent()) {
            DXGI_ADAPTER_DESC cur_desc{};
            if (SUCCEEDED(adapter->GetDesc(&cur_desc))) {
                ComPtr<IDXGIFactory1> fresh_factory;
                if (SUCCEEDED(CreateDXGIFactory1(IID_PPV_ARGS(&fresh_factory)))) {
                    for (UINT ai = 0;; ++ai) {
                        ComPtr<IDXGIAdapter1> cand;
                        if (FAILED(fresh_factory->EnumAdapters1(ai, &cand))) break;
                        DXGI_ADAPTER_DESC1 d1{};
                        if (SUCCEEDED(cand->GetDesc1(&d1)) &&
                            d1.AdapterLuid.LowPart == cur_desc.AdapterLuid.LowPart &&
                            d1.AdapterLuid.HighPart == cur_desc.AdapterLuid.HighPart) {
                            adapter = cand;
                            break;
                        }
                    }
                }
            }
        }

        ComPtr<IDXGIOutput> matched_output;
        ComPtr<IDXGIOutput> first_output;
        for (UINT oi = 0;; ++oi) {
            ComPtr<IDXGIOutput> out;
            if (FAILED(adapter->EnumOutputs(oi, &out))) break;
            DXGI_OUTPUT_DESC od{};
            if (SUCCEEDED(out->GetDesc(&od)) && od.AttachedToDesktop) {
                if (!first_output) first_output = out;
                if (!super_screen.active_dev_name.empty() &&
                    wcscmp(od.DeviceName, super_screen.active_dev_name.c_str()) == 0) {
                    matched_output = out;
                    break;
                }
            }
        }
        ComPtr<IDXGIOutput> target = matched_output ? matched_output : first_output;
        if (!target) return false;
        ComPtr<IDXGIOutput1> output1;
        if (FAILED(target.As(&output1))) return false;
        DXGI_OUTPUT_DESC odesc{};
        target->GetDesc(&odesc);
        const uint32_t next_w =
            static_cast<uint32_t>(odesc.DesktopCoordinates.right - odesc.DesktopCoordinates.left);
        const uint32_t next_h =
            static_cast<uint32_t>(odesc.DesktopCoordinates.bottom - odesc.DesktopCoordinates.top);
        if (next_w < 64 || next_h < 64) return false;
        if (FAILED(output1->DuplicateOutput(device.Get(), &dup)) || !dup) {
            return false;
        }
        cap_left = odesc.DesktopCoordinates.left;
        cap_top = odesc.DesktopCoordinates.top;
        if (!RebuildInputSurfacesIfSrcChanged(next_w, next_h)) {
            dup.Reset();
            return false;
        }
        return true;
    }

    bool CaptureInitialGdiFrame() {
        HDC hdc_scr = GetDC(nullptr);
        if (!hdc_scr) return false;
        HDC hdc_mem = CreateCompatibleDC(hdc_scr);
        HBITMAP hbm = CreateCompatibleBitmap(hdc_scr, static_cast<int>(src_w), static_cast<int>(src_h));
        if (!hdc_mem || !hbm) {
            if (hbm) DeleteObject(hbm);
            if (hdc_mem) DeleteDC(hdc_mem);
            ReleaseDC(nullptr, hdc_scr);
            return false;
        }
        HGDIOBJ old = SelectObject(hdc_mem, hbm);
        // CAPTUREBLT ensures layered windows & system flyouts appear on first frame.
        BitBlt(hdc_mem, 0, 0, static_cast<int>(src_w), static_cast<int>(src_h), hdc_scr, cap_left, cap_top, SRCCOPY | CAPTUREBLT);
        SelectObject(hdc_mem, old);

        std::vector<uint8_t> pixels(static_cast<size_t>(src_w) * src_h * 4);
        BITMAPINFO bmi{};
        bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        bmi.bmiHeader.biWidth = static_cast<LONG>(src_w);
        bmi.bmiHeader.biHeight = -static_cast<LONG>(src_h);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        const int lines = GetDIBits(hdc_mem, hbm, 0, src_h, pixels.data(), &bmi, DIB_RGB_COLORS);

        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(nullptr, hdc_scr);

        if (lines <= 0) return false;
        ctx->UpdateSubresource(bgra_copy.Get(), 0, nullptr, pixels.data(), src_w * 4, 0);
        has_captured_frame = true;
        return true;
    }

    void ApplyLowLatencyCodecApi(ComPtr<ICodecAPI>& api, bool async_hw) {
        if (!api) return;
        VARIANT v{};
        v.vt = VT_BOOL;
        v.boolVal = VARIANT_TRUE;
        api->SetValue(&CODECAPI_AVLowLatencyMode, &v);

        v.vt = VT_UI4;
        v.ulVal = 0;
        api->SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &v);

        // Higher quality-vs-speed + tighter MaxQP keeps ClearType desktop text chroma razor-sharp
        // with zero mosquito color ringing while staying < 2ms on HW NVENC/AMF/QSV.
        v.vt = VT_UI4;
        v.ulVal = async_hw ? 50 : 0;
        api->SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &v);

        // Peak-Constrained VBR (2x burst ceiling + MaxQP cap) prevents CBR VBV buffer dumps
        // that cause periodic "sudden brief blur" on keyframes or rapid desktop scrolling!
        v.vt = VT_UI4;
        v.ulVal = eAVEncCommonRateControlMode_PeakConstrainedVBR;
        if (FAILED(api->SetValue(&CODECAPI_AVEncCommonRateControlMode, &v))) {
            v.ulVal = eAVEncCommonRateControlMode_CBR;
            api->SetValue(&CODECAPI_AVEncCommonRateControlMode, &v);
        }

        v.vt = VT_UI4;
        v.ulVal = bitrate_bps;
        api->SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v);

        // Tight 1.25x peak ceiling + ~2-frame CPB suppresses Wi-Fi 6 micro-bursts & VBV pumping
        // while allowing 4K@144Hz (up to 120 Mbps avg / 150 Mbps peak) & 1080p@240Hz throughput.
        const uint32_t max_bps = std::min<uint32_t>((bitrate_bps / 4u) * 5u, 150000000u);
        v.vt = VT_UI4;
        v.ulVal = max_bps;
        api->SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v);

        const uint32_t fps_clamped = std::max(15u, fps);
        v.vt = VT_UI4;
        v.ulVal = std::max<uint32_t>(bitrate_bps / (fps_clamped * 4u), 131072u);
        api->SetValue(&CODECAPI_AVEncCommonBufferSize, &v);

        v.vt = VT_UI4;
        v.ulVal = 10;
        api->SetValue(&CODECAPI_AVEncVideoMinQP, &v);

        v.vt = VT_UI4;
        v.ulVal = (bitrate_bps >= 45000000u) ? 18u : ((bitrate_bps >= 30000000u) ? 22u : 26u);
        api->SetValue(&CODECAPI_AVEncVideoMaxQP, &v);

        v.vt = VT_UI4;
        v.ulVal = fps_clamped * 300u;  // 5-minute GOP eliminates periodic giant IDR stutter!
        api->SetValue(&CODECAPI_AVEncMPVGOPSize, &v);

        // Best-effort Gradual Intra-Refresh on supporting HW encoders (NVENC/AMF/QSV MFT).
        static constexpr GUID kGradualIntraRefreshGuid = {
            0x8F347DEE, 0xCB0D, 0x49BA, {0xB4, 0x62, 0xDB, 0x69, 0x27, 0xEE, 0x21, 0x01}
        };
        v.vt = VT_UI4;
        v.ulVal = 10u;
        api->SetValue(&kGradualIntraRefreshGuid, &v);

        if (!async_hw) {
            v.vt = VT_UI4;
            v.ulVal = 4;  // Cap CPU fallback threads <= 4 per AGENTS.md §4.1
            api->SetValue(&CODECAPI_AVEncNumWorkerThreads, &v);
        }
    }

    bool TrySetEncoderOutputType(ComPtr<IMFTransform>& candidate, uint32_t profile, bool with_bt709) {
        ComPtr<IMFMediaType> out_type;
        if (FAILED(MFCreateMediaType(&out_type))) return false;
        out_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        out_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        out_type->SetUINT32(MF_MT_AVG_BITRATE, bitrate_bps);
        out_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        out_type->SetUINT32(MF_MT_MPEG2_PROFILE, profile);
        if (with_bt709) {
            out_type->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709);
            out_type->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709);
            out_type->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709);
            out_type->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
        }
        MFSetAttributeSize(out_type.Get(), MF_MT_FRAME_SIZE, enc_w, enc_h);
        MFSetAttributeRatio(out_type.Get(), MF_MT_FRAME_RATE, fps, 1);
        MFSetAttributeRatio(out_type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        return SUCCEEDED(candidate->SetOutputType(0, out_type.Get(), 0));
    }

    bool TrySetEncoderInputType(ComPtr<IMFTransform>& candidate, bool with_bt709) {
        ComPtr<IMFMediaType> in_type;
        if (FAILED(MFCreateMediaType(&in_type))) return false;
        in_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        in_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
        in_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        if (with_bt709) {
            in_type->SetUINT32(MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709);
            in_type->SetUINT32(MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709);
            in_type->SetUINT32(MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709);
            in_type->SetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235);
        }
        MFSetAttributeSize(in_type.Get(), MF_MT_FRAME_SIZE, enc_w, enc_h);
        MFSetAttributeRatio(in_type.Get(), MF_MT_FRAME_RATE, fps, 1);
        MFSetAttributeRatio(in_type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        return SUCCEEDED(candidate->SetInputType(0, in_type.Get(), 0));
    }

    bool ConfigureMft(ComPtr<IMFTransform> candidate, bool async_hw) {
        bool accepted_dxgi = false;
        if (async_hw) {
            ComPtr<IMFAttributes> attrs;
            if (FAILED(candidate->GetAttributes(&attrs))) return false;
            attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
            if (dxgi_mgr) {
                HRESULT hr_mgr = candidate->ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    reinterpret_cast<ULONG_PTR>(dxgi_mgr.Get()));
                accepted_dxgi = SUCCEEDED(hr_mgr);
            }
        }

        ComPtr<ICodecAPI> api;
        candidate.As(&api);
        ApplyLowLatencyCodecApi(api, async_hw);

        // Resilient negotiation: many NVENC/AMF/QSV HW MFTs reject MF color attributes on
        // SetOutputType/SetInputType even though our GPU VideoProcessor already emits accurate
        // Studio-Range BT.709 NV12. Fall back cleanly so HW MFT NEVER downgrades to CPU SW!
        bool out_ok =
            TrySetEncoderOutputType(candidate, eAVEncH264VProfile_High, true) ||
            TrySetEncoderOutputType(candidate, eAVEncH264VProfile_Main, true) ||
            TrySetEncoderOutputType(candidate, eAVEncH264VProfile_High, false) ||
            TrySetEncoderOutputType(candidate, eAVEncH264VProfile_Main, false) ||
            TrySetEncoderOutputType(candidate, eAVEncH264VProfile_Base, false);
        if (!out_ok) return false;

        bool in_ok =
            TrySetEncoderInputType(candidate, true) ||
            TrySetEncoderInputType(candidate, false);
        if (!in_ok) {
            for (DWORD i = 0;; ++i) {
                ComPtr<IMFMediaType> avail;
                if (FAILED(candidate->GetInputAvailableType(0, i, &avail))) break;
                GUID sub{};
                if (SUCCEEDED(avail->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                    MFSetAttributeSize(avail.Get(), MF_MT_FRAME_SIZE, enc_w, enc_h);
                    MFSetAttributeRatio(avail.Get(), MF_MT_FRAME_RATE, fps, 1);
                    if (SUCCEEDED(candidate->SetInputType(0, avail.Get(), 0))) {
                        in_ok = true;
                        break;
                    }
                }
            }
        }
        if (!in_ok) return false;

        // Re-apply low-latency ICodecAPI after SetInputType (required by Intel QSV / NVENC MFT).
        ApplyLowLatencyCodecApi(api, async_hw);

        if (FAILED(candidate->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0))) return false;
        if (FAILED(candidate->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) return false;

        ComPtr<IMFMediaType> actual_out;
        if (SUCCEEDED(candidate->GetOutputCurrentType(0, &actual_out))) {
            UINT32 hdr_len = 0;
            if (SUCCEEDED(actual_out->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &hdr_len)) && hdr_len > 0 && hdr_len <= 1024) {
                std::vector<uint8_t> raw_hdr(hdr_len);
                if (SUCCEEDED(actual_out->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, raw_hdr.data(), hdr_len, nullptr))) {
                    cached_sps_pps = H264SpsVuiPatcher::RewriteAnnexBSps(raw_hdr.data(), raw_hdr.size());
                }
            }
        }

        if (async_hw) {
            if (FAILED(candidate.As(&event_gen))) return false;
        }
        mft = candidate;
        codec_api = api;
        is_async_hw = async_hw;
        use_dxgi_input = accepted_dxgi;
        pending_need_input = 0;
        frames_in_flight = 0;
        return true;
    }

    bool InitEncoder() {
        MFT_REGISTER_TYPE_INFO out_info = {MFMediaType_Video, MFVideoFormat_H264};
        {
            IMFActivate** activates = nullptr;
            UINT32 count = 0;
            if (SUCCEEDED(MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    nullptr, &out_info, &activates, &count))) {
                for (UINT32 i = 0; i < count; ++i) {
                    ComPtr<IMFTransform> cand;
                    if (SUCCEEDED(activates[i]->ActivateObject(IID_PPV_ARGS(&cand)))) {
                        if (ConfigureMft(cand, true)) {
                            for (UINT32 j = 0; j < count; ++j) activates[j]->Release();
                            CoTaskMemFree(activates);
                            return true;
                        }
                    }
                }
                for (UINT32 j = 0; j < count; ++j) activates[j]->Release();
                CoTaskMemFree(activates);
            }
        }
        {
            ComPtr<IMFTransform> sw_mft;
            if (SUCCEEDED(CoCreateInstance(
                    CLSID_CMSH264EncoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                    IID_PPV_ARGS(&sw_mft)))) {
                if (ConfigureMft(sw_mft, false)) return true;
            }
        }
        return false;
    }

    bool ConvertBgraToNv12OnGpu(int slot) {
        if (clear_text_shader.ready && clear_text_shader.Run(ctx.Get(), slot)) {
            return true;
        }
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv_desc{};
        iv_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        iv_desc.Texture2D.MipSlice = 0;
        ComPtr<ID3D11VideoProcessorInputView> in_view;
        if (FAILED(video_dev->CreateVideoProcessorInputView(
                bgra_copy.Get(), vp_enum.Get(), &iv_desc, &in_view))) {
            return false;
        }
        RECT src_rc = {0, 0, static_cast<LONG>(src_w), static_cast<LONG>(src_h)};
        RECT dst_rc = {0, 0, static_cast<LONG>(enc_w), static_cast<LONG>(enc_h)};
        video_ctx->VideoProcessorSetStreamAutoProcessingMode(vp.Get(), 0, FALSE);
        video_ctx->VideoProcessorSetStreamSourceRect(vp.Get(), 0, TRUE, &src_rc);
        video_ctx->VideoProcessorSetStreamDestRect(vp.Get(), 0, TRUE, &dst_rc);
        video_ctx->VideoProcessorSetOutputTargetRect(vp.Get(), TRUE, &dst_rc);

        // Accurate sRGB Full-Range (0..255) -> BT.709 Studio-Range (16..235) conversion
        // prevents blown-out / overexposed highlights on macOS VideoToolbox.
        ComPtr<ID3D11VideoContext1> vctx1;
        if (SUCCEEDED(video_ctx.As(&vctx1))) {
            vctx1->VideoProcessorSetStreamColorSpace1(vp.Get(), 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vctx1->VideoProcessorSetOutputColorSpace1(vp.Get(), DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        } else {
            D3D11_VIDEO_PROCESSOR_COLOR_SPACE in_cs{};
            in_cs.Usage = 0;
            in_cs.RGB_Range = 0;  // Full 0..255
            in_cs.YCbCr_Matrix = 1;  // BT.709
            in_cs.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
            video_ctx->VideoProcessorSetStreamColorSpace(vp.Get(), 0, &in_cs);

            D3D11_VIDEO_PROCESSOR_COLOR_SPACE out_cs{};
            out_cs.Usage = 0;
            out_cs.RGB_Range = 1;
            out_cs.YCbCr_Matrix = 1;  // BT.709
            out_cs.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
            video_ctx->VideoProcessorSetOutputColorSpace(vp.Get(), &out_cs);
        }

        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = in_view.Get();
        return SUCCEEDED(video_ctx->VideoProcessorBlt(vp.Get(), vp_out_view[slot].Get(), 0, 1, &stream));
    }

    ComPtr<IMFSample> BuildInputSample(int slot) {
        ComPtr<IMFSample> sample;
        if (FAILED(MFCreateSample(&sample))) return nullptr;
        const int64_t dur = 10000000LL / std::max<uint32_t>(15, fps);
        sample->SetSampleTime(frame_index * dur);
        sample->SetSampleDuration(dur);
        frame_index++;

        if (is_async_hw && use_dxgi_input && dxgi_mgr) {
            ComPtr<IMFMediaBuffer> dxgi_buf;
            if (SUCCEEDED(MFCreateDXGISurfaceBuffer(
                    __uuidof(ID3D11Texture2D), nv12_tex[slot].Get(), 0, FALSE, &dxgi_buf))) {
                ComPtr<IMF2DBuffer> buf2d;
                if (SUCCEEDED(dxgi_buf.As(&buf2d))) {
                    DWORD len = 0;
                    buf2d->GetContiguousLength(&len);
                    dxgi_buf->SetCurrentLength(len);
                }
                sample->AddBuffer(dxgi_buf.Get());
                return sample;
            }
        }

        ctx->CopyResource(nv12_staging.Get(), nv12_tex[slot].Get());
        D3D11_MAPPED_SUBRESOURCE mapped{};
        if (FAILED(ctx->Map(nv12_staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return nullptr;

        const uint32_t out_bytes = enc_w * enc_h * 3 / 2;
        ComPtr<IMFMediaBuffer> mem_buf;
        if (FAILED(MFCreateMemoryBuffer(out_bytes, &mem_buf))) {
            ctx->Unmap(nv12_staging.Get(), 0);
            return nullptr;
        }
        BYTE* dst = nullptr;
        if (SUCCEEDED(mem_buf->Lock(&dst, nullptr, nullptr))) {
            const uint8_t* src = static_cast<const uint8_t*>(mapped.pData);
            for (uint32_t y = 0; y < enc_h; ++y) {
                std::memcpy(dst + y * enc_w, src + y * mapped.RowPitch, enc_w);
            }
            const uint8_t* src_uv = src + enc_h * mapped.RowPitch;
            uint8_t* dst_uv = dst + enc_w * enc_h;
            for (uint32_t y = 0; y < enc_h / 2; ++y) {
                std::memcpy(dst_uv + y * enc_w, src_uv + y * mapped.RowPitch, enc_w);
            }
            mem_buf->Unlock();
            mem_buf->SetCurrentLength(out_bytes);
        }
        ctx->Unmap(nv12_staging.Get(), 0);
        sample->AddBuffer(mem_buf.Get());
        return sample;
    }

    void CacheSpsPpsFromBuffer(const uint8_t* ptr, DWORD len) {
        if (!cached_sps_pps.empty() || len < 8) return;
        std::vector<uint8_t> extracted;
        DWORD i = 0;
        while (i + 3 < len) {
            DWORD sc = 0;
            if (ptr[i] == 0 && ptr[i + 1] == 0) {
                if (ptr[i + 2] == 1) sc = 3;
                else if (i + 3 < len && ptr[i + 2] == 0 && ptr[i + 3] == 1) sc = 4;
            }
            if (sc > 0 && i + sc < len) {
                const DWORD nal_start = i;
                const uint8_t nal_type = ptr[i + sc] & 0x1F;
                DWORD j = i + sc + 1;
                while (j + 2 < len) {
                    if (ptr[j] == 0 && ptr[j + 1] == 0 &&
                        (ptr[j + 2] == 1 || (j + 3 < len && ptr[j + 2] == 0 && ptr[j + 3] == 1))) {
                        break;
                    }
                    ++j;
                }
                if (j + 2 >= len) j = len;
                if (nal_type == 7) {
                    extracted.insert(extracted.end(), ptr + nal_start, ptr + nal_start + sc);
                    auto patched = H264SpsVuiPatcher::PatchSpsNal(ptr + nal_start + sc, j - (nal_start + sc));
                    extracted.insert(extracted.end(), patched.begin(), patched.end());
                } else if (nal_type == 8) {
                    extracted.insert(extracted.end(), ptr + nal_start, ptr + j);
                }
                i = j;
            } else {
                ++i;
            }
        }
        if (!extracted.empty() && extracted.size() <= 1024) {
            cached_sps_pps = std::move(extracted);
        }
    }

    int32_t DrainOutputSample(uint8_t* out_buf, uint32_t out_cap) {
        MFT_OUTPUT_STREAM_INFO osi{};
        mft->GetOutputStreamInfo(0, &osi);
        MFT_OUTPUT_DATA_BUFFER odb{};
        ComPtr<IMFSample> alloc_sample;
        if (!(osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
            MFCreateSample(&alloc_sample);
            ComPtr<IMFMediaBuffer> mb;
            MFCreateMemoryBuffer(std::max<DWORD>(osi.cbSize, 1024 * 1024), &mb);
            alloc_sample->AddBuffer(mb.Get());
            odb.pSample = alloc_sample.Get();
        }
        DWORD status = 0;
        HRESULT hr = mft->ProcessOutput(0, 1, &odb, &status);
        if (odb.pEvents) odb.pEvents->Release();
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
            ComPtr<IMFMediaType> new_mt;
            if (SUCCEEDED(mft->GetOutputAvailableType(0, 0, &new_mt))) {
                mft->SetOutputType(0, new_mt.Get(), 0);
            }
            return 0;
        }
        if (FAILED(hr) || !odb.pSample) return 0;

        ComPtr<IMFMediaBuffer> flat;
        int32_t written = 0;
        if (SUCCEEDED(odb.pSample->ConvertToContiguousBuffer(&flat))) {
            BYTE* ptr = nullptr;
            DWORD len = 0;
            if (SUCCEEDED(flat->Lock(&ptr, nullptr, &len)) && len > 0) {
                bool has_sps = false;
                bool has_idr = false;
                for (DWORD i = 0; i + 4 < len; ++i) {
                    if (ptr[i] == 0 && ptr[i + 1] == 0) {
                        DWORD sc = (ptr[i + 2] == 1) ? 3 : ((ptr[i + 2] == 0 && ptr[i + 3] == 1) ? 4 : 0);
                        if (sc > 0 && i + sc < len) {
                            uint8_t t = ptr[i + sc] & 0x1F;
                            if (t == 7) has_sps = true;
                            if (t == 5) has_idr = true;
                            i += sc;
                        }
                    }
                }
                std::vector<uint8_t> patched_au;
                const uint8_t* emit_ptr = ptr;
                size_t emit_len = static_cast<size_t>(len);
                if (has_sps) {
                    patched_au = H264SpsVuiPatcher::RewriteAnnexBSps(ptr, len);
                    emit_ptr = patched_au.data();
                    emit_len = patched_au.size();
                    CacheSpsPpsFromBuffer(emit_ptr, static_cast<DWORD>(emit_len));
                }
                const bool need_prepend = has_idr && !has_sps && !cached_sps_pps.empty();
                const size_t total = emit_len + (need_prepend ? cached_sps_pps.size() : 0);
                if (total <= out_cap) {
                    size_t off = 0;
                    if (need_prepend) {
                        std::memcpy(out_buf, cached_sps_pps.data(), cached_sps_pps.size());
                        off = cached_sps_pps.size();
                    }
                    std::memcpy(out_buf + off, emit_ptr, emit_len);
                    written = static_cast<int32_t>(total);
                }
                flat->Unlock();
            }
        }
        if (osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) {
            odb.pSample->Release();
        }
        return written;
    }

    void PumpAsyncEventsNonBlocking() {
        if (scratch_out_buf.size() < 4 * 1024 * 1024) {
            scratch_out_buf.resize(4 * 1024 * 1024);
        }
        for (int i = 0; i < 16; ++i) {
            ComPtr<IMFMediaEvent> evt;
            HRESULT hr = event_gen->GetEvent(MF_EVENT_FLAG_NO_WAIT, &evt);
            if (FAILED(hr) || !evt) break;
            MediaEventType met = MEUnknown;
            evt->GetType(&met);
            if (met == METransformNeedInput) {
                pending_need_input++;
            } else if (met == METransformHaveOutput) {
                if (frames_in_flight > 0) frames_in_flight--;
                int32_t n = DrainOutputSample(scratch_out_buf.data(), static_cast<uint32_t>(scratch_out_buf.size()));
                if (n > 0) {
                    // Preserve EVERY encoded H.264 AU in strict FIFO order (never overwrite an unread P-frame!)
                    if (pending_outputs.size() < 8) {
                        pending_outputs.emplace_back(scratch_out_buf.begin(), scratch_out_buf.begin() + n);
                    }
                }
            }
        }
    }

    int32_t PopPendingOutput(uint8_t* out_buf, uint32_t out_cap) {
        if (pending_outputs.empty()) return 0;
        std::vector<uint8_t> front = std::move(pending_outputs.front());
        pending_outputs.pop_front();
        if (front.size() > out_cap) return 0;
        std::memcpy(out_buf, front.data(), front.size());
        return static_cast<int32_t>(front.size());
    }

    int32_t Step(uint32_t timeout_ms, bool force_idr, uint8_t* out_buf, uint32_t out_cap) {
        if (force_idr) {
            deferred_force_idr = true;
        }
        if (is_async_hw && event_gen) {
            PumpAsyncEventsNonBlocking();
            if (!pending_outputs.empty()) {
                return PopPendingOutput(out_buf, out_cap);
            }
        }

        // Handle Winlogon / UAC secure desktop strictly per AGENTS.md §1.3.1 exemption:
        // temporarily capture via dedicated windowless GDI+CAPTUREBLT thread ONLY while the
        // active desktop is a secure desktop, immediately restoring zero-copy DXGI DDA and
        // reclaiming worker/scratch memory as soon as Default desktop returns!
        auto release_secure_fallback = [this]() {
            secure_desktop_fallback_active = false;
            secure_gdi.Shutdown();
            secure_gdi_scratch.clear();
            secure_gdi_scratch.shrink_to_fit();
        };

        bool captured_via_secure_gdi = false;
        if (secure_desktop_fallback_active || !dup) {
            const auto now = std::chrono::steady_clock::now();
            const bool due_probe =
                (now - last_dda_probe >= std::chrono::milliseconds(150));
            if (due_probe) {
                last_dda_probe = now;
                const bool is_secure = ZbSecureDesktopGdiHelper::IsActiveInputDesktopSecure();
                if (!is_secure) {
                    if (RecreateDuplication()) {
                        release_secure_fallback();
                        deferred_force_idr = true;
                    } else {
                        // Normal Default desktop transient DDA rebuild failure: never degrade to GDI.
                        if (secure_desktop_fallback_active) {
                            release_secure_fallback();
                        }
                        return 0;
                    }
                } else {
                    secure_desktop_fallback_active = true;
                }
            }
            if (!dup) {
                if (!secure_desktop_fallback_active) {
                    return 0;
                }
                // Pace temporary secure-desktop compatible capture (~30 fps) to keep CPU minimal.
                if (has_captured_frame &&
                    (now - last_secure_gdi_frame < std::chrono::milliseconds(30)) &&
                    !deferred_force_idr) {
                    return 0;
                }
                if (secure_gdi.CaptureBgra(cap_left, cap_top, src_w, src_h, secure_gdi_scratch) &&
                    bgra_copy) {
                    ctx->UpdateSubresource(
                        bgra_copy.Get(), 0, nullptr, secure_gdi_scratch.data(), src_w * 4u, 0);
                    has_captured_frame = true;
                    last_secure_gdi_frame = now;
                    captured_via_secure_gdi = true;
                } else {
                    return 0;
                }
            }
        }

        if (!captured_via_secure_gdi) {
            ComPtr<IDXGIResource> res;
            DXGI_OUTDUPL_FRAME_INFO info{};
            HRESULT hr = dup->AcquireNextFrame(timeout_ms, &info, &res);
            if (hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET) {
                dup.Reset();
                return -1;
            }
            if (hr == DXGI_ERROR_ACCESS_LOST || hr == E_ACCESSDENIED) {
                dup.Reset();
                last_dda_probe = std::chrono::steady_clock::now();
                const bool is_secure = ZbSecureDesktopGdiHelper::IsActiveInputDesktopSecure();
                if (!is_secure) {
                    if (RecreateDuplication()) {
                        release_secure_fallback();
                        deferred_force_idr = true;
                    } else if (secure_desktop_fallback_active) {
                        release_secure_fallback();
                    }
                    return 0;
                }
                // Entered UAC / Winlogon secure desktop: immediately engage temporary compatible capture.
                secure_desktop_fallback_active = true;
                deferred_force_idr = true;
                if (secure_gdi.CaptureBgra(cap_left, cap_top, src_w, src_h, secure_gdi_scratch) &&
                    bgra_copy) {
                    ctx->UpdateSubresource(
                        bgra_copy.Get(), 0, nullptr, secure_gdi_scratch.data(), src_w * 4u, 0);
                    has_captured_frame = true;
                    last_secure_gdi_frame = std::chrono::steady_clock::now();
                } else {
                    return 0;
                }
            } else if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
                if (!has_captured_frame) {
                    if (!CaptureInitialGdiFrame()) return 0;
                } else if (!deferred_force_idr && frames_in_flight == 0) {
                    return 0;
                }
            } else if (SUCCEEDED(hr) && res) {
                // Skip cursor-only acquisitions (LastPresentTime == 0) once we already have a frame
                // so empty DWM surfaces never inject spurious frames.
                if (info.LastPresentTime.QuadPart == 0 && has_captured_frame) {
                    dup->ReleaseFrame();
                    if (!deferred_force_idr && frames_in_flight == 0) {
                        return 0;
                    }
                } else {
                    ComPtr<ID3D11Texture2D> desktop_tex;
                    if (SUCCEEDED(res.As(&desktop_tex))) {
                        ctx->CopyResource(bgra_copy.Get(), desktop_tex.Get());
                        has_captured_frame = true;
                    }
                    dup->ReleaseFrame();
                }
            } else {
                return 0;
            }
        }

        if (!has_captured_frame) return 0;
        const int slot = nv12_slot;
        nv12_slot = (nv12_slot + 1) % kNv12RingSize;
        if (!ConvertBgraToNv12OnGpu(slot)) return -1;

        if (deferred_force_idr) {
            deferred_force_idr = false;
            if (codec_api) {
                VARIANT v{};
                v.vt = VT_UI4;
                v.ulVal = 1;
                codec_api->SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
            }
        }

        ComPtr<IMFSample> in_sample = BuildInputSample(slot);
        if (!in_sample) return 0;

        if (is_async_hw && event_gen) {
            PumpAsyncEventsNonBlocking();
            // Kernel high-res timer wait (zero busy-spin!) so HW MFT accepts every captured frame cleanly.
            if (pending_need_input == 0) {
                const auto wait_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(5);
                while (pending_need_input == 0 && std::chrono::steady_clock::now() < wait_deadline) {
                    SleepMicrosecondsHiRes(500);
                    PumpAsyncEventsNonBlocking();
                }
            }
            if (pending_need_input > 0) {
                HRESULT pin_hr = mft->ProcessInput(0, in_sample.Get(), 0);
                if (SUCCEEDED(pin_hr)) {
                    pending_need_input--;
                    frames_in_flight++;
                }
            }
            if (!pending_outputs.empty()) {
                return PopPendingOutput(out_buf, out_cap);
            }
            // Wait up to 6ms via kernel hi-res timer for HW encode completion (NVENC/QSV/AMF
            // finishes in 1-2.5ms) so every captured frame emits immediately with zero FPS halving!
            const auto out_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(6);
            while (std::chrono::steady_clock::now() < out_deadline) {
                PumpAsyncEventsNonBlocking();
                if (!pending_outputs.empty()) {
                    return PopPendingOutput(out_buf, out_cap);
                }
                SleepMicrosecondsHiRes(500);
            }
            PumpAsyncEventsNonBlocking();
            return PopPendingOutput(out_buf, out_cap);
        }

        HRESULT hr = mft->ProcessInput(0, in_sample.Get(), 0);
        if (FAILED(hr) && hr != MF_E_NOTACCEPTING) return 0;
        return DrainOutputSample(out_buf, out_cap);
    }
};

// ============================================================================
// 2. Windows Client: Fallback MediaFoundation H.264 Decoder -> RGBA8888
// ============================================================================

struct ZbWinH264Dec {
    ComPtr<IMFTransform> mft;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t stride = 0;
    int64_t pts = 0;

    bool Init() {
        if (FAILED(CoCreateInstance(
                CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                IID_PPV_ARGS(&mft)))) {
            return false;
        }
        ComPtr<IMFAttributes> attrs;
        if (SUCCEEDED(mft->GetAttributes(&attrs))) {
            attrs->SetUINT32(CODECAPI_AVLowLatencyMode, TRUE);
        }
        ComPtr<IMFMediaType> in_type;
        if (FAILED(MFCreateMediaType(&in_type))) return false;
        in_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        in_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        if (FAILED(mft->SetInputType(0, in_type.Get(), 0))) return false;

        SelectNv12Output();
        mft->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        mft->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        return true;
    }

    bool SelectNv12Output() {
        for (DWORD i = 0;; ++i) {
            ComPtr<IMFMediaType> mt;
            if (FAILED(mft->GetOutputAvailableType(0, i, &mt))) break;
            GUID sub{};
            if (SUCCEEDED(mt->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                if (SUCCEEDED(mft->SetOutputType(0, mt.Get(), 0))) {
                    UINT32 w = 0, h = 0;
                    if (SUCCEEDED(MFGetAttributeSize(mt.Get(), MF_MT_FRAME_SIZE, &w, &h)) && w > 0 && h > 0) {
                        width = w;
                        height = h;
                    }
                    UINT32 st = 0;
                    if (SUCCEEDED(mt->GetUINT32(MF_MT_DEFAULT_STRIDE, &st)) && st != 0) {
                        int32_t signed_st = static_cast<int32_t>(st);
                        stride = static_cast<uint32_t>(signed_st < 0 ? -signed_st : signed_st);
                    } else {
                        stride = width;
                    }
                    return true;
                }
            }
        }
        return false;
    }

    int32_t Decode(
        const uint8_t* annex_b,
        uint32_t len,
        uint8_t* out_rgba,
        uint32_t out_cap,
        uint32_t* out_w,
        uint32_t* out_h) {
        if (!mft || !annex_b || len == 0) return -1;

        ComPtr<IMFSample> in_sample;
        ComPtr<IMFMediaBuffer> in_buf;
        if (FAILED(MFCreateSample(&in_sample)) || FAILED(MFCreateMemoryBuffer(len, &in_buf))) {
            return -1;
        }
        BYTE* dst = nullptr;
        if (SUCCEEDED(in_buf->Lock(&dst, nullptr, nullptr))) {
            std::memcpy(dst, annex_b, len);
            in_buf->Unlock();
            in_buf->SetCurrentLength(len);
        }
        in_sample->AddBuffer(in_buf.Get());
        in_sample->SetSampleTime(pts);
        pts += 166667;

        HRESULT hr = mft->ProcessInput(0, in_sample.Get(), 0);
        if (FAILED(hr) && hr != MF_E_NOTACCEPTING) return 0;

        int32_t produced = 0;
        for (int attempt = 0; attempt < 4; ++attempt) {
            MFT_OUTPUT_STREAM_INFO osi{};
            mft->GetOutputStreamInfo(0, &osi);
            MFT_OUTPUT_DATA_BUFFER odb{};
            ComPtr<IMFSample> out_sample;
            if (!(osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
                MFCreateSample(&out_sample);
                ComPtr<IMFMediaBuffer> ob;
                MFCreateMemoryBuffer(std::max<DWORD>(osi.cbSize, 4096 * 2160 * 3 / 2), &ob);
                out_sample->AddBuffer(ob.Get());
                odb.pSample = out_sample.Get();
            }
            DWORD status = 0;
            hr = mft->ProcessOutput(0, 1, &odb, &status);
            if (odb.pEvents) odb.pEvents->Release();
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                SelectNv12Output();
                continue;
            }
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) break;
            if (FAILED(hr) || !odb.pSample) break;

            ComPtr<IMFMediaBuffer> flat;
            if (SUCCEEDED(odb.pSample->ConvertToContiguousBuffer(&flat)) && width > 0 && height > 0) {
                BYTE* nv12_ptr = nullptr;
                DWORD nv12_len = 0;
                const uint32_t need_rgba = width * height * 4;
                if (need_rgba <= out_cap && SUCCEEDED(flat->Lock(&nv12_ptr, nullptr, &nv12_len))) {
                    const uint32_t row_stride = std::max(stride, width);
                    const uint32_t uv_off = row_stride * height;
                    if (nv12_len >= uv_off + row_stride * (height / 2)) {
                        ConvertNv12ToRgba(nv12_ptr, row_stride, uv_off, width, height, out_rgba);
                        *out_w = width;
                        *out_h = height;
                        produced = 1;
                    }
                    flat->Unlock();
                }
            }
            if (osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) {
                odb.pSample->Release();
            }
            if (produced) break;
        }
        return produced;
    }
};

// ============================================================================
// 2B. Windows Clipboard Sync Helper (UTF-8 Text + WIC PNG <-> CF_DIB, <= 32 MiB)
// ============================================================================

struct ZbWinClipboardHelper {
    static constexpr uint8_t kKindText = 1;
    static constexpr uint8_t kKindPng = 2;
    static constexpr size_t kMaxBytes = 32ULL * 1024ULL * 1024ULL;

    static uint64_t HashPayload(uint8_t kind, const uint8_t* data, size_t len) {
        uint64_t h = 0xcbf29ce484222325ULL;
        h ^= static_cast<uint64_t>(kind);
        h *= 0x00000100000001b3ULL;
        for (size_t i = 0; i < len; ++i) {
            h ^= static_cast<uint64_t>(data[i]);
            h *= 0x00000100000001b3ULL;
        }
        return h;
    }

    static UINT PngClipboardFormat() {
        static UINT fmt = RegisterClipboardFormatW(L"PNG");
        return fmt;
    }

    static uint32_t GetSeq() {
        return static_cast<uint32_t>(GetClipboardSequenceNumber());
    }

    static bool OpenClipboardRetry() {
        for (int i = 0; i < 6; ++i) {
            if (OpenClipboard(nullptr)) return true;
            Sleep(10);
        }
        return false;
    }

    static uint32_t ExtractMaskedChannel(uint32_t px, uint32_t mask) {
        if (mask == 0) return 0;
        unsigned long shift = 0;
        uint32_t m = mask;
        while ((m & 1u) == 0u && shift < 32) {
            m >>= 1u;
            ++shift;
        }
        uint32_t val = (px & mask) >> shift;
        if (m == 0xFFu) return val;
        if (m == 0u) return 0;
        return std::min<uint32_t>(255u, (val * 255u + (m / 2u)) / m);
    }

    static bool EncodeBgraToPng(
        const uint8_t* bgra,
        uint32_t w,
        uint32_t h,
        uint32_t stride,
        std::vector<uint8_t>& out_png) {
        if (!bgra || w == 0 || h == 0 || w > 16384 || h > 16384 ||
            static_cast<uint64_t>(w) * static_cast<uint64_t>(h) > 64000000ULL) {
            return false;
        }
        HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
        bool ok = false;
        {
            ComPtr<IWICImagingFactory> fac;
            ComPtr<IStream> stm;
            ComPtr<IWICBitmapEncoder> enc;
            ComPtr<IWICBitmapFrameEncode> frame;
            if (SUCCEEDED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&fac))) &&
                SUCCEEDED(CreateStreamOnHGlobal(nullptr, TRUE, &stm)) &&
                SUCCEEDED(fac->CreateEncoder(GUID_ContainerFormatPng, nullptr, &enc)) &&
                SUCCEEDED(enc->Initialize(stm.Get(), WICBitmapEncoderNoCache)) &&
                SUCCEEDED(enc->CreateNewFrame(&frame, nullptr)) &&
                SUCCEEDED(frame->Initialize(nullptr)) &&
                SUCCEEDED(frame->SetSize(w, h))) {
                WICPixelFormatGUID fmt = GUID_WICPixelFormat32bppBGRA;
                if (SUCCEEDED(frame->SetPixelFormat(&fmt)) &&
                    fmt == GUID_WICPixelFormat32bppBGRA &&
                    SUCCEEDED(frame->WritePixels(h, stride, stride * h, const_cast<BYTE*>(bgra))) &&
                    SUCCEEDED(frame->Commit()) &&
                    SUCCEEDED(enc->Commit())) {
                    STATSTG st{};
                    HGLOBAL hglob = nullptr;
                    if (SUCCEEDED(stm->Stat(&st, STATFLAG_NONAME)) &&
                        SUCCEEDED(GetHGlobalFromStream(stm.Get(), &hglob)) &&
                        hglob) {
                        const SIZE_T glob_sz = GlobalSize(hglob);
                        const size_t png_sz = static_cast<size_t>(
                            std::min<uint64_t>(st.cbSize.QuadPart, static_cast<uint64_t>(glob_sz)));
                        if (png_sz > 0 && png_sz <= kMaxBytes) {
                            void* ptr = GlobalLock(hglob);
                            if (ptr) {
                                out_png.assign(
                                    static_cast<const uint8_t*>(ptr),
                                    static_cast<const uint8_t*>(ptr) + png_sz);
                                GlobalUnlock(hglob);
                                ok = true;
                            }
                        }
                    }
                }
            }
        }
        if (need_uninit) CoUninitialize();
        return ok;
    }

    static bool DecodePngToBgra(
        const uint8_t* png,
        size_t len,
        uint32_t& out_w,
        uint32_t& out_h,
        std::vector<uint8_t>& out_bgra) {
        if (!png || len < 8 || len > kMaxBytes) return false;
        HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
        bool ok = false;
        {
            ComPtr<IWICImagingFactory> fac;
            ComPtr<IWICStream> wstm;
            ComPtr<IWICBitmapDecoder> dec;
            ComPtr<IWICBitmapFrameDecode> frame;
            ComPtr<IWICFormatConverter> conv;
            UINT w = 0, h = 0;
            if (SUCCEEDED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&fac))) &&
                SUCCEEDED(fac->CreateStream(&wstm)) &&
                SUCCEEDED(wstm->InitializeFromMemory(const_cast<BYTE*>(png), static_cast<DWORD>(len))) &&
                SUCCEEDED(fac->CreateDecoderFromStream(wstm.Get(), nullptr, WICDecodeMetadataCacheOnDemand, &dec)) &&
                SUCCEEDED(dec->GetFrame(0, &frame)) &&
                SUCCEEDED(frame->GetSize(&w, &h)) &&
                w > 0 && h > 0 && w <= 16384 && h <= 16384 &&
                static_cast<uint64_t>(w) * static_cast<uint64_t>(h) <= 64000000ULL &&
                SUCCEEDED(fac->CreateFormatConverter(&conv)) &&
                SUCCEEDED(conv->Initialize(
                    frame.Get(), GUID_WICPixelFormat32bppBGRA,
                    WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeMedianCut))) {
                const uint32_t stride = w * 4u;
                out_bgra.resize(static_cast<size_t>(stride) * h);
                if (SUCCEEDED(conv->CopyPixels(
                        nullptr, stride, static_cast<UINT>(out_bgra.size()), out_bgra.data()))) {
                    out_w = w;
                    out_h = h;
                    ok = true;
                }
            }
        }
        if (need_uninit) CoUninitialize();
        return ok;
    }

    static bool DibToPng(const uint8_t* dib, size_t dib_len, std::vector<uint8_t>& out_png) {
        if (!dib || dib_len < sizeof(BITMAPINFOHEADER)) return false;
        BITMAPINFOHEADER bih{};
        std::memcpy(&bih, dib, sizeof(BITMAPINFOHEADER));
        if (bih.biSize < sizeof(BITMAPINFOHEADER) || bih.biSize > dib_len) return false;
        if (bih.biWidth <= 0 || bih.biHeight == 0) return false;
        const uint32_t w = static_cast<uint32_t>(bih.biWidth);
        const bool top_down = (bih.biHeight < 0);
        const uint32_t h = static_cast<uint32_t>(top_down ? -static_cast<int64_t>(bih.biHeight) : bih.biHeight);
        if (w > 16384 || h > 16384 || static_cast<uint64_t>(w) * static_cast<uint64_t>(h) > 64000000ULL) {
            return false;
        }
        if (bih.biBitCount != 24 && bih.biBitCount != 32) return false;
        if (bih.biCompression != BI_RGB && bih.biCompression != BI_BITFIELDS) return false;

        size_t pix_off = bih.biSize;
        uint32_t r_mask = 0x00FF0000u, g_mask = 0x0000FF00u, b_mask = 0x000000FFu, a_mask = 0xFF000000u;
        if (bih.biCompression == BI_BITFIELDS) {
            if (bih.biSize == sizeof(BITMAPINFOHEADER)) {
                if (pix_off + 12 > dib_len) return false;
                std::memcpy(&r_mask, dib + pix_off, 4);
                std::memcpy(&g_mask, dib + pix_off + 4, 4);
                std::memcpy(&b_mask, dib + pix_off + 8, 4);
                a_mask = 0;
                pix_off += 12;
            } else if (bih.biSize >= sizeof(BITMAPV4HEADER)) {
                BITMAPV4HEADER v4{};
                std::memcpy(&v4, dib, sizeof(BITMAPV4HEADER));
                r_mask = v4.bV4RedMask;
                g_mask = v4.bV4GreenMask;
                b_mask = v4.bV4BlueMask;
                a_mask = v4.bV4AlphaMask;
            }
        }
        if (bih.biClrUsed > 0) {
            pix_off += static_cast<size_t>(bih.biClrUsed) * 4u;
        }
        const size_t src_stride = (bih.biBitCount == 32)
            ? static_cast<size_t>(w) * 4u
            : ((static_cast<size_t>(w) * 3u + 3u) & ~static_cast<size_t>(3u));
        // Windows PrintScreen / CF_BITMAP->CF_DIBV5 synthesis can emit 3 redundant mask DWORDs
        // immediately after BITMAPV5HEADER when biCompression == BI_BITFIELDS; skip them if present.
        if (bih.biCompression == BI_BITFIELDS &&
            bih.biSize >= sizeof(BITMAPV4HEADER) &&
            pix_off + 12u <= dib_len &&
            src_stride * h <= dib_len - (pix_off + 12u)) {
            uint32_t m0 = 0, m1 = 0, m2 = 0;
            std::memcpy(&m0, dib + pix_off, 4);
            std::memcpy(&m1, dib + pix_off + 4, 4);
            std::memcpy(&m2, dib + pix_off + 8, 4);
            if (m0 == r_mask && m1 == g_mask && m2 == b_mask) {
                pix_off += 12u;
            }
        }
        if (pix_off >= dib_len || src_stride * h > dib_len - pix_off) return false;

        const uint8_t* pixels = dib + pix_off;
        std::vector<uint8_t> bgra(static_cast<size_t>(w) * h * 4u);
        bool any_nonzero_alpha = false;
        for (uint32_t y = 0; y < h; ++y) {
            const uint32_t src_y = top_down ? y : (h - 1u - y);
            const uint8_t* src_row = pixels + static_cast<size_t>(src_y) * src_stride;
            uint8_t* dst_row = bgra.data() + static_cast<size_t>(y) * w * 4u;
            if (bih.biBitCount == 24) {
                for (uint32_t x = 0; x < w; ++x) {
                    dst_row[x * 4 + 0] = src_row[x * 3 + 0];
                    dst_row[x * 4 + 1] = src_row[x * 3 + 1];
                    dst_row[x * 4 + 2] = src_row[x * 3 + 2];
                    dst_row[x * 4 + 3] = 255;
                }
                any_nonzero_alpha = true;
            } else if (bih.biCompression == BI_RGB) {
                std::memcpy(dst_row, src_row, static_cast<size_t>(w) * 4u);
                for (uint32_t x = 0; x < w; ++x) {
                    if (dst_row[x * 4 + 3] != 0) any_nonzero_alpha = true;
                }
            } else {
                for (uint32_t x = 0; x < w; ++x) {
                    uint32_t px = 0;
                    std::memcpy(&px, src_row + x * 4, 4);
                    dst_row[x * 4 + 0] = static_cast<uint8_t>(ExtractMaskedChannel(px, b_mask));
                    dst_row[x * 4 + 1] = static_cast<uint8_t>(ExtractMaskedChannel(px, g_mask));
                    dst_row[x * 4 + 2] = static_cast<uint8_t>(ExtractMaskedChannel(px, r_mask));
                    uint8_t a = a_mask ? static_cast<uint8_t>(ExtractMaskedChannel(px, a_mask)) : 255;
                    dst_row[x * 4 + 3] = a;
                    if (a != 0) any_nonzero_alpha = true;
                }
            }
        }
        // Windows GDI 32bpp screenshots leave rgbReserved = 0; normalize to opaque so macOS never renders invisible PNGs.
        if (!any_nonzero_alpha) {
            for (size_t i = 3; i < bgra.size(); i += 4) {
                bgra[i] = 255;
            }
        }
        return EncodeBgraToPng(bgra.data(), w, h, w * 4u, out_png);
    }

    static bool Read(uint8_t& out_kind, std::vector<uint8_t>& out_data) {
        out_kind = 0;
        out_data.clear();
        if (!OpenClipboardRetry()) return false;

        // Never treat Windows Explorer file copies (CF_HDROP) as clipboard images/text.
        if (IsClipboardFormatAvailable(CF_HDROP)) {
            CloseClipboard();
            return false;
        }

        const UINT png_fmt = PngClipboardFormat();
        std::vector<uint8_t> raw_dib;
        std::wstring raw_text;
        bool got_png = false;

        if (png_fmt != 0 && IsClipboardFormatAvailable(png_fmt)) {
            HANDLE h = GetClipboardData(png_fmt);
            if (h) {
                const SIZE_T sz = GlobalSize(h);
                if (sz > 8 && sz <= kMaxBytes) {
                    const void* p = GlobalLock(h);
                    if (p) {
                        out_data.assign(static_cast<const uint8_t*>(p), static_cast<const uint8_t*>(p) + sz);
                        GlobalUnlock(h);
                        out_kind = kKindPng;
                        got_png = true;
                    }
                }
            }
        }
        if (!got_png && (IsClipboardFormatAvailable(CF_DIBV5) || IsClipboardFormatAvailable(CF_DIB))) {
            UINT fmt = IsClipboardFormatAvailable(CF_DIBV5) ? CF_DIBV5 : CF_DIB;
            HANDLE h = GetClipboardData(fmt);
            if (h) {
                const SIZE_T sz = GlobalSize(h);
                if (sz >= sizeof(BITMAPINFOHEADER) && sz <= 128ULL * 1024ULL * 1024ULL) {
                    const void* p = GlobalLock(h);
                    if (p) {
                        raw_dib.assign(static_cast<const uint8_t*>(p), static_cast<const uint8_t*>(p) + sz);
                        GlobalUnlock(h);
                    }
                }
            }
        }
        if (!got_png && raw_dib.empty() && IsClipboardFormatAvailable(CF_UNICODETEXT)) {
            HANDLE h = GetClipboardData(CF_UNICODETEXT);
            if (h) {
                const SIZE_T sz = GlobalSize(h);
                if (sz >= sizeof(wchar_t) && sz <= kMaxBytes) {
                    const auto* ws = static_cast<const wchar_t*>(GlobalLock(h));
                    if (ws) {
                        const size_t max_chars = sz / sizeof(wchar_t);
                        const size_t len = wcsnlen(ws, max_chars);
                        if (len > 0) {
                            raw_text.assign(ws, len);
                        }
                        GlobalUnlock(h);
                    }
                }
            }
        }
        CloseClipboard();

        if (got_png) return true;
        if (!raw_dib.empty()) {
            if (DibToPng(raw_dib.data(), raw_dib.size(), out_data) && !out_data.empty() && out_data.size() <= kMaxBytes) {
                out_kind = kKindPng;
                return true;
            }
            return false;
        }
        if (!raw_text.empty()) {
            int needed = WideCharToMultiByte(
                CP_UTF8, 0, raw_text.data(), static_cast<int>(raw_text.size()),
                nullptr, 0, nullptr, nullptr);
            if (needed > 0 && static_cast<size_t>(needed) <= kMaxBytes) {
                out_data.resize(static_cast<size_t>(needed));
                WideCharToMultiByte(
                    CP_UTF8, 0, raw_text.data(), static_cast<int>(raw_text.size()),
                    reinterpret_cast<char*>(out_data.data()), needed, nullptr, nullptr);
                out_kind = kKindText;
                return true;
            }
        }
        return false;
    }

    static bool Write(uint8_t kind, const uint8_t* data, size_t len) {
        if (!data || len == 0 || len > kMaxBytes) return false;
        if (kind == kKindText) {
            int wlen = MultiByteToWideChar(
                CP_UTF8, 0, reinterpret_cast<const char*>(data), static_cast<int>(len), nullptr, 0);
            if (wlen <= 0) return false;
            HGLOBAL hmem = GlobalAlloc(GMEM_MOVEABLE, static_cast<size_t>(wlen + 1) * sizeof(wchar_t));
            if (!hmem) return false;
            auto* dst = static_cast<wchar_t*>(GlobalLock(hmem));
            if (!dst) {
                GlobalFree(hmem);
                return false;
            }
            MultiByteToWideChar(
                CP_UTF8, 0, reinterpret_cast<const char*>(data), static_cast<int>(len), dst, wlen);
            dst[wlen] = L'\0';
            GlobalUnlock(hmem);

            if (!OpenClipboardRetry()) {
                GlobalFree(hmem);
                return false;
            }
            EmptyClipboard();
            if (!SetClipboardData(CF_UNICODETEXT, hmem)) {
                GlobalFree(hmem);
                CloseClipboard();
                return false;
            }
            CloseClipboard();
            return true;
        }
        if (kind == kKindPng) {
            uint32_t w = 0, h = 0;
            std::vector<uint8_t> bgra;
            if (!DecodePngToBgra(data, len, w, h, bgra)) return false;

            const size_t pix_bytes = static_cast<size_t>(w) * h * 4u;
            HGLOBAL hdib = GlobalAlloc(GMEM_MOVEABLE, sizeof(BITMAPINFOHEADER) + pix_bytes);
            if (!hdib) return false;
            auto* dib_ptr = static_cast<uint8_t*>(GlobalLock(hdib));
            if (!dib_ptr) {
                GlobalFree(hdib);
                return false;
            }
            BITMAPINFOHEADER bih{};
            bih.biSize = sizeof(BITMAPINFOHEADER);
            bih.biWidth = static_cast<LONG>(w);
            bih.biHeight = static_cast<LONG>(h);  // bottom-up standard CF_DIB
            bih.biPlanes = 1;
            bih.biBitCount = 32;
            bih.biCompression = BI_RGB;
            bih.biSizeImage = static_cast<DWORD>(pix_bytes);
            std::memcpy(dib_ptr, &bih, sizeof(BITMAPINFOHEADER));
            uint8_t* dst_pix = dib_ptr + sizeof(BITMAPINFOHEADER);
            const size_t row_bytes = static_cast<size_t>(w) * 4u;
            for (uint32_t y = 0; y < h; ++y) {
                const uint8_t* src_row = bgra.data() + static_cast<size_t>(h - 1u - y) * row_bytes;
                uint8_t* dst_row = dst_pix + static_cast<size_t>(y) * row_bytes;
                std::memcpy(dst_row, src_row, row_bytes);
            }
            GlobalUnlock(hdib);

            HGLOBAL hpng = nullptr;
            const UINT png_fmt = PngClipboardFormat();
            if (png_fmt != 0) {
                hpng = GlobalAlloc(GMEM_MOVEABLE, len);
                if (hpng) {
                    void* p = GlobalLock(hpng);
                    if (p) {
                        std::memcpy(p, data, len);
                        GlobalUnlock(hpng);
                    } else {
                        GlobalFree(hpng);
                        hpng = nullptr;
                    }
                }
            }

            if (!OpenClipboardRetry()) {
                GlobalFree(hdib);
                if (hpng) GlobalFree(hpng);
                return false;
            }
            EmptyClipboard();
            bool ok = (SetClipboardData(CF_DIB, hdib) != nullptr);
            if (!ok) GlobalFree(hdib);
            if (hpng) {
                if (SetClipboardData(png_fmt, hpng) != nullptr) {
                    ok = true;
                } else {
                    GlobalFree(hpng);
                }
            }
            CloseClipboard();
            return ok;
        }
        return false;
    }
};

// ============================================================================
// 2C. Windows WASAPI Bidirectional Low-Latency Audio Engine (48kHz PCM16)
//   - Host Loopback: Process-Excluding Loopback on Win10 21H2+/Win11 (zero
//     mic-to-speaker echo!) with fallback to standard WASAPI Loopback +
//     silent keep-alive + IMMNotificationClient hot-swap + DTX silence gate.
//   - Host Mic Sink & Client Audio Player: WASAPI event-driven render with
//     automatic Virtual Audio Cable (VB-Cable/VoiceMeeter/ZeroBound) discovery
//     and <= 60 ms jitter catch-up.
//   - Client Mic Capture: WASAPI eCapture (48kHz mono PCM16, 10ms frames, DTX),
//     created strictly on user toggle and destroyed immediately when muted.
// ============================================================================

namespace {

static constexpr DWORD kZbAudClntAutoConvertPcm = 0x80000000u;
static constexpr DWORD kZbAudClntSrcDefaultQuality = 0x08000000u;
static constexpr GUID kZbSubformatIeeeFloat = {
    0x00000003u, 0x0000u, 0x0010u, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
static constexpr PROPERTYKEY kZbPkeyDeviceFriendlyName = {
    {0xa45c254e, 0xdf1c, 0x4efd, {0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0}},
    14
};

enum ZbAudioClientActivationType : DWORD {
    kZbActivationTypeDefault = 0,
    kZbActivationTypeProcessLoopback = 1,
};

enum ZbProcessLoopbackMode : DWORD {
    kZbProcessLoopbackIncludeTree = 0,
    kZbProcessLoopbackExcludeTree = 1,
};

struct ZbAudioClientProcessLoopbackParams {
    DWORD TargetProcessId;
    ZbProcessLoopbackMode ProcessLoopbackMode;
};

struct ZbAudioClientActivationParams {
    ZbAudioClientActivationType ActivationType;
    union {
        ZbAudioClientProcessLoopbackParams ProcessLoopbackParams;
    };
};

class ZbActivateAudioHandler final
    : public IActivateAudioInterfaceCompletionHandler,
      public IAgileObject {
public:
    HANDLE done_ev = nullptr;
    ZbActivateAudioHandler() {
        done_ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    }
    ~ZbActivateAudioHandler() {
        if (done_ev) CloseHandle(done_ev);
    }
    ULONG STDMETHODCALLTYPE AddRef() override {
        return static_cast<ULONG>(ref_.fetch_add(1, std::memory_order_relaxed) + 1);
    }
    ULONG STDMETHODCALLTYPE Release() override {
        const long c = ref_.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (c == 0) {
            delete this;
            return 0;
        }
        return static_cast<ULONG>(c);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IActivateAudioInterfaceCompletionHandler)) {
            *ppv = static_cast<IActivateAudioInterfaceCompletionHandler*>(this);
            AddRef();
            return S_OK;
        }
        if (riid == __uuidof(IAgileObject)) {
            *ppv = static_cast<IAgileObject*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE ActivateCompleted(IActivateAudioInterfaceAsyncOperation*) override {
        if (done_ev) SetEvent(done_ev);
        return S_OK;
    }

private:
    std::atomic<long> ref_{1};
};

class ZbEndpointHotSwapClient final : public IMMNotificationClient {
public:
    ZbEndpointHotSwapClient(EDataFlow watch_flow, std::atomic<uint32_t>& gen, HANDLE reinit_ev) noexcept
        : watch_flow_(watch_flow), gen_(gen), reinit_ev_(reinit_ev) {}

    ULONG STDMETHODCALLTYPE AddRef() override {
        return static_cast<ULONG>(ref_.fetch_add(1, std::memory_order_relaxed) + 1);
    }
    ULONG STDMETHODCALLTYPE Release() override {
        const long c = ref_.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (c == 0) {
            delete this;
            return 0;
        }
        return static_cast<ULONG>(c);
    }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (!ppv) return E_POINTER;
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMMNotificationClient)) {
            *ppv = static_cast<IMMNotificationClient*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }
    HRESULT STDMETHODCALLTYPE OnDeviceStateChanged(LPCWSTR, DWORD dwNewState) override {
        if (dwNewState != DEVICE_STATE_ACTIVE) Trigger();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE OnDeviceAdded(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE OnDeviceRemoved(LPCWSTR) override {
        Trigger();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE OnDefaultDeviceChanged(EDataFlow flow, ERole role, LPCWSTR) override {
        if (flow == watch_flow_ && role == eConsole) Trigger();
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE OnPropertyValueChanged(LPCWSTR, const PROPERTYKEY) override { return S_OK; }

private:
    void Trigger() noexcept {
        gen_.fetch_add(1, std::memory_order_release);
        if (reinit_ev_) SetEvent(reinit_ev_);
    }
    std::atomic<long> ref_{1};
    EDataFlow watch_flow_;
    std::atomic<uint32_t>& gen_;
    HANDLE reinit_ev_;
};

static WAVEFORMATEX MakePcm16Format(uint32_t rate, uint16_t channels) {
    WAVEFORMATEX wfx{};
    wfx.wFormatTag = WAVE_FORMAT_PCM;
    wfx.nChannels = channels;
    wfx.nSamplesPerSec = rate;
    wfx.wBitsPerSample = 16;
    wfx.nBlockAlign = static_cast<WORD>(channels * 2);
    wfx.nAvgBytesPerSec = rate * wfx.nBlockAlign;
    wfx.cbSize = 0;
    return wfx;
}

static std::string GetMmDeviceFriendlyNameUtf8(IMMDevice* dev) {
    if (!dev) return "";
    ComPtr<IPropertyStore> ps;
    if (FAILED(dev->OpenPropertyStore(STGM_READ, &ps)) || !ps) return "";
    PROPVARIANT pv{};
    PropVariantInit(&pv);
    std::string out;
    if (SUCCEEDED(ps->GetValue(kZbPkeyDeviceFriendlyName, &pv))) {
        if (pv.vt == VT_LPWSTR && pv.pwszVal) {
            int needed = WideCharToMultiByte(CP_UTF8, 0, pv.pwszVal, -1, nullptr, 0, nullptr, nullptr);
            if (needed > 1) {
                out.resize(static_cast<size_t>(needed - 1));
                WideCharToMultiByte(CP_UTF8, 0, pv.pwszVal, -1, out.data(), needed - 1, nullptr, nullptr);
            }
        }
    }
    PropVariantClear(&pv);
    return out;
}

static bool IsVirtualAudioCableName(const std::string& utf8_name) {
    std::string low = utf8_name;
    for (char& c : low) {
        if (c >= 'A' && c <= 'Z') c = static_cast<char>(c - 'A' + 'a');
    }
    return low.find("cable input") != std::string::npos ||
           low.find("vb-audio") != std::string::npos ||
           low.find("virtual audio cable") != std::string::npos ||
           low.find("voicemeeter input") != std::string::npos ||
           low.find("voicemeeter aux input") != std::string::npos ||
           low.find("voicemeeter vaio") != std::string::npos ||
           low.find("steam streaming") != std::string::npos ||
           low.find("zerobound") != std::string::npos;
}

static bool SelectRenderEndpoint(
    IMMDeviceEnumerator* enumerator,
    bool prefer_virtual_cable,
    bool allow_speaker_fallback,
    ComPtr<IMMDevice>& out_dev,
    std::string& out_route_tag) {
    out_dev.Reset();
    out_route_tag = "none:";
    if (!enumerator) return false;
    if (prefer_virtual_cable) {
        ComPtr<IMMDeviceCollection> col;
        if (SUCCEEDED(enumerator->EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE, &col)) && col) {
            UINT count = 0;
            if (SUCCEEDED(col->GetCount(&count))) {
                for (UINT i = 0; i < count; ++i) {
                    ComPtr<IMMDevice> dev;
                    if (SUCCEEDED(col->Item(i, &dev)) && dev) {
                        std::string name = GetMmDeviceFriendlyNameUtf8(dev.Get());
                        if (IsVirtualAudioCableName(name)) {
                            out_dev = dev;
                            out_route_tag = "virtual:" + name;
                            return true;
                        }
                    }
                }
            }
        }
        if (!allow_speaker_fallback) {
            out_route_tag = "none:";
            return false;
        }
    }
    if (SUCCEEDED(enumerator->GetDefaultAudioEndpoint(eRender, eConsole, &out_dev)) && out_dev) {
        std::string name = GetMmDeviceFriendlyNameUtf8(out_dev.Get());
        out_route_tag = "speaker:" + name;
        return true;
    }
    return false;
}

static std::string ProbeWindowsMicRouteTag() {
    HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
    std::string tag = "none:";
    {
        ComPtr<IMMDeviceEnumerator> en;
        if (SUCCEEDED(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&en))) && en) {
            ComPtr<IMMDevice> dev;
            SelectRenderEndpoint(en.Get(), true, false, dev, tag);
        }
    }
    if (need_uninit) CoUninitialize();
    return tag;
}

// Low-latency fixed-capacity PCM16 stereo ring buffer (enforces <= 65 ms catch-up).
struct ZbPcm16Ring {
    static constexpr size_t kCapSamples = 16384;    // ~170ms @ 48kHz stereo
    static constexpr size_t kMaxLatencySamples = 6240;  // 65ms stereo
    static constexpr size_t kTrimTargetSamples = 1920;  // 20ms stereo

    std::mutex mu;
    int16_t buf[kCapSamples]{};
    size_t r_pos = 0;
    size_t w_pos = 0;
    size_t count = 0;

    void Clear() {
        std::lock_guard<std::mutex> lk(mu);
        r_pos = 0;
        w_pos = 0;
        count = 0;
    }

    void PushPcm16(uint8_t channels, const int16_t* samples, size_t sample_count) {
        if (!samples || sample_count == 0) return;
        std::lock_guard<std::mutex> lk(mu);
        if (channels == 1) {
            for (size_t i = 0; i < sample_count; ++i) {
                const int16_t s = samples[i];
                if (count + 2 > kCapSamples) {
                    r_pos = (r_pos + 2) % kCapSamples;
                    count -= 2;
                }
                buf[w_pos] = s;
                w_pos = (w_pos + 1) % kCapSamples;
                buf[w_pos] = s;
                w_pos = (w_pos + 1) % kCapSamples;
                count += 2;
            }
        } else {
            const size_t aligned = sample_count & ~size_t(1);
            for (size_t i = 0; i < aligned; ++i) {
                if (count >= kCapSamples) {
                    r_pos = (r_pos + 2) % kCapSamples;
                    count -= 2;
                }
                buf[w_pos] = samples[i];
                w_pos = (w_pos + 1) % kCapSamples;
                count += 1;
            }
        }
        // Catch-up guard: never accumulate > 65ms audio lag (AGENTS.md §2.2)
        if (count > kMaxLatencySamples) {
            const size_t drop = (count - kTrimTargetSamples) & ~size_t(1);
            r_pos = (r_pos + drop) % kCapSamples;
            count -= drop;
        }
    }

    size_t PopStereo(int16_t* dst, size_t stereo_samples) {
        std::lock_guard<std::mutex> lk(mu);
        const size_t want = stereo_samples & ~size_t(1);
        const size_t avail = std::min(want, count & ~size_t(1));
        for (size_t i = 0; i < avail; ++i) {
            dst[i] = buf[r_pos];
            r_pos = (r_pos + 1) % kCapSamples;
        }
        count -= avail;
        return avail;
    }
};

struct ZbWasapiPcmPlayer {
    bool prefer_virtual_cable = false;
    std::string route_tag;
    std::atomic<bool> stop_flag{false};
    std::atomic<bool> muted{false};
    std::atomic<bool> audio_started{false};
    std::atomic<uint32_t> dev_gen{1};
    HANDLE stop_ev = nullptr;
    HANDLE data_ev = nullptr;
    HANDLE reinit_ev = nullptr;
    ZbPcm16Ring ring;
    std::thread render_thread;

    explicit ZbWasapiPcmPlayer(bool prefer_vcam_cable) : prefer_virtual_cable(prefer_vcam_cable) {
        stop_ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        data_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        reinit_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        route_tag = prefer_vcam_cable ? ProbeWindowsMicRouteTag() : "speaker:";
        render_thread = std::thread([this]() { RenderLoop(); });
    }

    ~ZbWasapiPcmPlayer() {
        stop_flag.store(true, std::memory_order_release);
        if (stop_ev) SetEvent(stop_ev);
        if (render_thread.joinable()) render_thread.join();
        if (stop_ev) CloseHandle(stop_ev);
        if (data_ev) CloseHandle(data_ev);
        if (reinit_ev) CloseHandle(reinit_ev);
    }

    void SetMuted(bool m) {
        muted.store(m, std::memory_order_release);
        if (m) ring.Clear();
    }

    void PushBytes(uint8_t channels, const uint8_t* data, size_t bytes) {
        if (muted.load(std::memory_order_relaxed) || !data || bytes < 2) return;
        ring.PushPcm16(channels, reinterpret_cast<const int16_t*>(data), bytes / 2);
    }

    void RenderLoop() {
        const HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
        DWORD task_idx = 0;
        HANDLE avrt = AvSetMmThreadCharacteristicsW(L"Pro Audio", &task_idx);

        ComPtr<IMMDeviceEnumerator> en;
        CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&en));
        ComPtr<ZbEndpointHotSwapClient> notif;
        if (en) {
            // Monitor render device hot-swap even for virtual cable mode so installing/enabling
            // VB-Cable mid-session automatically transitions playback to the virtual mic sink.
            notif.Attach(new ZbEndpointHotSwapClient(eRender, dev_gen, reinit_ev));
            en->RegisterEndpointNotificationCallback(notif.Get());
        }

        auto is_ieee_float = [](const WAVEFORMATEX* fmt) -> bool {
            if (!fmt) return false;
            if (fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT) return true;
            if (fmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE && fmt->cbSize >= 22) {
                const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(fmt);
                return IsEqualGUID(ext->SubFormat, kZbSubformatIeeeFloat) != 0;
            }
            return false;
        };

        std::vector<int16_t> pop_stereo_scratch;
        while (!stop_flag.load(std::memory_order_acquire)) {
            if (!en) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            const uint32_t gen = dev_gen.load(std::memory_order_acquire);
            ComPtr<IMMDevice> dev;
            std::string chosen_tag;
            // For host microphone uplink (`prefer_virtual_cable == true`), strictly forbid
            // falling back to physical speakers so control-side voice only enters virtual mic input.
            const bool allow_speaker_fallback = !prefer_virtual_cable;
            if (!SelectRenderEndpoint(en.Get(), prefer_virtual_cable, allow_speaker_fallback, dev, chosen_tag) || !dev) {
                HANDLE wh[2] = {stop_ev, reinit_ev};
                WaitForMultipleObjects(2, wh, FALSE, 250);
                continue;
            }

            ComPtr<IAudioClient> client;
            if (FAILED(dev->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, reinterpret_cast<void**>(client.GetAddressOf()))) || !client) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }

            bool native_mix_fallback = false;
            uint32_t out_rate = 48000;
            uint16_t out_ch = 2;
            bool out_float32 = false;

            WAVEFORMATEX wfx = MakePcm16Format(48000, 2);
            const DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | kZbAudClntAutoConvertPcm | kZbAudClntSrcDefaultQuality;
            HRESULT hr_init = client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200000 /* 20ms */, 0, &wfx, nullptr);
            if (FAILED(hr_init)) {
                // Fallback to the endpoint's native MixFormat (e.g. virtual cables / Bluetooth
                // audio devices that reject AUTOCONVERTPCM) with software format/rate conversion.
                WAVEFORMATEX* mix_fmt = nullptr;
                if (SUCCEEDED(client->GetMixFormat(&mix_fmt)) && mix_fmt) {
                    out_rate = std::max<uint32_t>(8000u, mix_fmt->nSamplesPerSec);
                    out_ch = std::max<uint16_t>(1u, mix_fmt->nChannels);
                    out_float32 = is_ieee_float(mix_fmt);
                    hr_init = client->Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        200000,
                        0,
                        mix_fmt,
                        nullptr);
                    CoTaskMemFree(mix_fmt);
                    if (SUCCEEDED(hr_init)) {
                        native_mix_fallback = true;
                    }
                }
            }
            if (FAILED(hr_init)) {
                WaitForSingleObject(stop_ev, 250);
                continue;
            }
            if (FAILED(client->SetEventHandle(data_ev))) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            UINT32 buf_frames = 0;
            client->GetBufferSize(&buf_frames);
            ComPtr<IAudioRenderClient> rc;
            if (FAILED(client->GetService(IID_PPV_ARGS(&rc))) || !rc || buf_frames == 0) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            BYTE* pre = nullptr;
            if (SUCCEEDED(rc->GetBuffer(buf_frames, &pre))) {
                rc->ReleaseBuffer(buf_frames, AUDCLNT_BUFFERFLAGS_SILENT);
            }
            if (FAILED(client->Start())) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            audio_started.store(true, std::memory_order_release);

            HANDLE wh[3] = {stop_ev, reinit_ev, data_ev};
            while (!stop_flag.load(std::memory_order_acquire) &&
                   dev_gen.load(std::memory_order_acquire) == gen) {
                DWORD wr = WaitForMultipleObjects(3, wh, FALSE, 200);
                if (wr == WAIT_OBJECT_0 || wr == WAIT_OBJECT_0 + 1) break;
                UINT32 padding = 0;
                if (FAILED(client->GetCurrentPadding(&padding))) break;
                const UINT32 avail = (buf_frames > padding) ? (buf_frames - padding) : 0;
                if (avail == 0) continue;
                BYTE* ptr = nullptr;
                HRESULT ghr = rc->GetBuffer(avail, &ptr);
                if (ghr == AUDCLNT_E_DEVICE_INVALIDATED) break;
                if (FAILED(ghr) || !ptr) continue;

                if (muted.load(std::memory_order_relaxed)) {
                    rc->ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT);
                    continue;
                }
                if (!native_mix_fallback) {
                    const size_t want_samples = static_cast<size_t>(avail) * 2u;
                    auto* dst = reinterpret_cast<int16_t*>(ptr);
                    const size_t got = ring.PopStereo(dst, want_samples);
                    if (got == 0) {
                        rc->ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT);
                    } else {
                        if (got < want_samples) {
                            std::memset(dst + got, 0, (want_samples - got) * sizeof(int16_t));
                        }
                        rc->ReleaseBuffer(avail, 0);
                    }
                } else {
                    const size_t src_frames = std::max<size_t>(
                        1u,
                        static_cast<size_t>((static_cast<uint64_t>(avail) * 48000ULL + out_rate / 2u) / out_rate));
                    pop_stereo_scratch.resize(src_frames * 2u);
                    const size_t got_samples = ring.PopStereo(pop_stereo_scratch.data(), src_frames * 2u);
                    if (got_samples == 0) {
                        rc->ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT);
                    } else {
                        const size_t got_frames = std::max<size_t>(1u, got_samples / 2u);
                        if (got_samples < pop_stereo_scratch.size()) {
                            std::memset(
                                pop_stereo_scratch.data() + got_samples,
                                0,
                                (pop_stereo_scratch.size() - got_samples) * sizeof(int16_t));
                        }
                        if (out_float32) {
                            auto* dst_f = reinterpret_cast<float*>(ptr);
                            for (UINT32 f = 0; f < avail; ++f) {
                                const double pos = (static_cast<double>(f) * static_cast<double>(got_frames)) /
                                                   static_cast<double>(avail);
                                const size_t i0 = std::min<size_t>(static_cast<size_t>(pos), got_frames - 1u);
                                const size_t i1 = std::min<size_t>(i0 + 1u, got_frames - 1u);
                                const float frac = static_cast<float>(pos - static_cast<double>(i0));
                                const float l = ((1.0f - frac) * pop_stereo_scratch[i0 * 2u] +
                                                 frac * pop_stereo_scratch[i1 * 2u]) / 32768.0f;
                                const float r = ((1.0f - frac) * pop_stereo_scratch[i0 * 2u + 1u] +
                                                 frac * pop_stereo_scratch[i1 * 2u + 1u]) / 32768.0f;
                                if (out_ch == 1) {
                                    dst_f[f] = 0.5f * (l + r);
                                } else {
                                    dst_f[static_cast<size_t>(f) * out_ch] = l;
                                    dst_f[static_cast<size_t>(f) * out_ch + 1u] = r;
                                    for (uint16_t c = 2; c < out_ch; ++c) {
                                        dst_f[static_cast<size_t>(f) * out_ch + c] = 0.0f;
                                    }
                                }
                            }
                        } else {
                            auto* dst_i = reinterpret_cast<int16_t*>(ptr);
                            for (UINT32 f = 0; f < avail; ++f) {
                                const size_t idx = std::min<size_t>(
                                    static_cast<size_t>((static_cast<uint64_t>(f) * got_frames) / avail),
                                    got_frames - 1u);
                                const int16_t l = pop_stereo_scratch[idx * 2u];
                                const int16_t r = pop_stereo_scratch[idx * 2u + 1u];
                                if (out_ch == 1) {
                                    dst_i[f] = static_cast<int16_t>((static_cast<int32_t>(l) + r) / 2);
                                } else {
                                    dst_i[static_cast<size_t>(f) * out_ch] = l;
                                    dst_i[static_cast<size_t>(f) * out_ch + 1u] = r;
                                    for (uint16_t c = 2; c < out_ch; ++c) {
                                        dst_i[static_cast<size_t>(f) * out_ch + c] = 0;
                                    }
                                }
                            }
                        }
                        rc->ReleaseBuffer(avail, 0);
                    }
                }
            }
            audio_started.store(false, std::memory_order_release);
            client->Stop();
        }

        if (en && notif) en->UnregisterEndpointNotificationCallback(notif.Get());
        notif.Reset();
        en.Reset();
        if (avrt) AvRevertMmThreadCharacteristics(avrt);
        if (need_uninit) CoUninitialize();
    }
};

struct ZbWasapiLoopbackCapture {
    static constexpr size_t kFrameBytes = 480 * 2 * 2;  // 10ms @ 48kHz stereo PCM16 = 1920 B

    std::atomic<bool> stop_flag{false};
    std::atomic<uint32_t> dev_gen{1};
    HANDLE stop_ev = nullptr;
    HANDLE data_ev = nullptr;
    HANDLE reinit_ev = nullptr;
    std::mutex q_mu;
    std::condition_variable q_cv;
    std::deque<std::vector<uint8_t>> out_chunks;
    std::thread cap_thread;

    ZbWasapiLoopbackCapture() {
        stop_ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        data_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        reinit_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        cap_thread = std::thread([this]() { CaptureLoop(); });
    }

    ~ZbWasapiLoopbackCapture() {
        stop_flag.store(true, std::memory_order_release);
        if (stop_ev) SetEvent(stop_ev);
        q_cv.notify_all();
        if (cap_thread.joinable()) cap_thread.join();
        if (stop_ev) CloseHandle(stop_ev);
        if (data_ev) CloseHandle(data_ev);
        if (reinit_ev) CloseHandle(reinit_ev);
    }

    int32_t ReadFrame(uint8_t* out_buf, uint32_t cap_bytes, uint32_t timeout_ms) {
        std::unique_lock<std::mutex> lk(q_mu);
        if (out_chunks.empty()) {
            q_cv.wait_for(lk, std::chrono::milliseconds(timeout_ms), [this]() {
                return stop_flag.load(std::memory_order_acquire) || !out_chunks.empty();
            });
        }
        if (stop_flag.load(std::memory_order_acquire) || out_chunks.empty()) return 0;
        std::vector<uint8_t> front = std::move(out_chunks.front());
        out_chunks.pop_front();
        lk.unlock();
        if (front.size() > cap_bytes) return 0;
        std::memcpy(out_buf, front.data(), front.size());
        return static_cast<int32_t>(front.size());
    }

    static bool TryActivateProcessExcludingLoopback(ComPtr<IAudioClient>& out_client) {
        using ActivateAsyncFn = HRESULT(WINAPI*)(
            LPCWSTR, REFIID, PROPVARIANT*,
            IActivateAudioInterfaceCompletionHandler*,
            IActivateAudioInterfaceAsyncOperation**);
        static ActivateAsyncFn fn = []() -> ActivateAsyncFn {
            HMODULE mod = LoadLibraryW(L"mmdevapi.dll");
            if (!mod) return nullptr;
            return reinterpret_cast<ActivateAsyncFn>(GetProcAddress(mod, "ActivateAudioInterfaceAsync"));
        }();
        if (!fn) return false;

        ZbAudioClientActivationParams params{};
        params.ActivationType = kZbActivationTypeProcessLoopback;
        params.ProcessLoopbackParams.TargetProcessId = GetCurrentProcessId();
        params.ProcessLoopbackParams.ProcessLoopbackMode = kZbProcessLoopbackExcludeTree;

        PROPVARIANT pv{};
        pv.vt = VT_BLOB;
        pv.blob.cbSize = sizeof(params);
        pv.blob.pBlobData = reinterpret_cast<BYTE*>(&params);

        ComPtr<ZbActivateAudioHandler> handler;
        handler.Attach(new ZbActivateAudioHandler());
        ComPtr<IActivateAudioInterfaceAsyncOperation> op;
        HRESULT hr = fn(L"VAD\\Process_Loopback", __uuidof(IAudioClient), &pv, handler.Get(), &op);
        if (FAILED(hr) || !op) return false;
        if (WaitForSingleObject(handler->done_ev, 2000) != WAIT_OBJECT_0) return false;

        HRESULT act_hr = E_FAIL;
        ComPtr<IUnknown> unk;
        if (FAILED(op->GetActivateResult(&act_hr, &unk)) || FAILED(act_hr) || !unk) return false;
        return SUCCEEDED(unk.As(&out_client)) && out_client != nullptr;
    }

    void EmitAccumulatedChunks(std::vector<uint8_t>& accum, int& silent_streak) {
        while (accum.size() >= kFrameBytes) {
            const auto* s = reinterpret_cast<const int16_t*>(accum.data());
            int peak = 0;
            for (size_t i = 0; i < kFrameBytes / 2; ++i) {
                int v = std::abs(static_cast<int>(s[i]));
                if (v > peak) peak = v;
            }
            if (peak < 16) {
                silent_streak++;
            } else {
                silent_streak = 0;
            }
            // DTX silence suppression: after 300ms pure silence, send 0 bytes/sec!
            if (silent_streak <= 30) {
                std::vector<uint8_t> pkt(accum.begin(), accum.begin() + kFrameBytes);
                {
                    std::lock_guard<std::mutex> lk(q_mu);
                    if (out_chunks.size() >= 8) out_chunks.pop_front();
                    out_chunks.push_back(std::move(pkt));
                }
                q_cv.notify_one();
            }
            accum.erase(accum.begin(), accum.begin() + kFrameBytes);
        }
    }

    void CaptureLoop() {
        const HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
        DWORD task_idx = 0;
        HANDLE avrt = AvSetMmThreadCharacteristicsW(L"Pro Audio", &task_idx);

        ComPtr<IMMDeviceEnumerator> en;
        CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&en));
        ComPtr<ZbEndpointHotSwapClient> notif;
        if (en) {
            notif.Attach(new ZbEndpointHotSwapClient(eRender, dev_gen, reinit_ev));
            en->RegisterEndpointNotificationCallback(notif.Get());
        }

        std::vector<uint8_t> accum;
        accum.reserve(kFrameBytes * 4);
        int silent_streak = 31;

        while (!stop_flag.load(std::memory_order_acquire)) {
            const uint32_t gen = dev_gen.load(std::memory_order_acquire);
            ComPtr<IAudioClient> client;
            bool is_proc_loopback = TryActivateProcessExcludingLoopback(client);
            if (!is_proc_loopback) {
                if (!en) {
                    WaitForSingleObject(stop_ev, 200);
                    continue;
                }
                ComPtr<IMMDevice> dev;
                if (FAILED(en->GetDefaultAudioEndpoint(eRender, eConsole, &dev)) || !dev ||
                    FAILED(dev->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, reinterpret_cast<void**>(client.GetAddressOf()))) ||
                    !client) {
                    HANDLE wh[2] = {stop_ev, reinit_ev};
                    WaitForMultipleObjects(2, wh, FALSE, 250);
                    continue;
                }
            }

            WAVEFORMATEX wfx = MakePcm16Format(48000, 2);
            const DWORD flags = AUDCLNT_STREAMFLAGS_LOOPBACK |
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK |
                                kZbAudClntAutoConvertPcm |
                                kZbAudClntSrcDefaultQuality;
            if (FAILED(client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200000 /* 20ms */, 0, &wfx, nullptr))) {
                if (is_proc_loopback) {
                    // Retry once with standard default endpoint loopback if process-loopback rejected format
                    client.Reset();
                    ComPtr<IMMDevice> dev;
                    if (!en || FAILED(en->GetDefaultAudioEndpoint(eRender, eConsole, &dev)) || !dev ||
                        FAILED(dev->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, reinterpret_cast<void**>(client.GetAddressOf()))) ||
                        !client ||
                        FAILED(client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200000, 0, &wfx, nullptr))) {
                        WaitForSingleObject(stop_ev, 250);
                        continue;
                    }
                    is_proc_loopback = false;
                } else {
                    WaitForSingleObject(stop_ev, 250);
                    continue;
                }
            }
            if (FAILED(client->SetEventHandle(data_ev))) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            ComPtr<IAudioCaptureClient> cap;
            if (FAILED(client->GetService(IID_PPV_ARGS(&cap))) || !cap) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            if (FAILED(client->Start())) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }

            accum.clear();
            HANDLE wh[3] = {stop_ev, reinit_ev, data_ev};
            while (!stop_flag.load(std::memory_order_acquire) &&
                   (is_proc_loopback || dev_gen.load(std::memory_order_acquire) == gen)) {
                DWORD wr = WaitForMultipleObjects(3, wh, FALSE, 50);
                if (wr == WAIT_OBJECT_0) break;
                if (!is_proc_loopback && wr == WAIT_OBJECT_0 + 1) break;

                UINT32 pkt_frames = 0;
                while (SUCCEEDED(cap->GetNextPacketSize(&pkt_frames)) && pkt_frames > 0) {
                    BYTE* data = nullptr;
                    UINT32 num_frames = 0;
                    DWORD buf_flags = 0;
                    HRESULT ghr = cap->GetBuffer(&data, &num_frames, &buf_flags, nullptr, nullptr);
                    if (ghr == AUDCLNT_E_DEVICE_INVALIDATED) {
                        pkt_frames = 0;
                        dev_gen.fetch_add(1, std::memory_order_release);
                        break;
                    }
                    if (FAILED(ghr)) break;
                    const size_t bytes = static_cast<size_t>(num_frames) * 4u;
                    if (bytes > 0) {
                        if ((buf_flags & AUDCLNT_BUFFERFLAGS_SILENT) || !data) {
                            accum.insert(accum.end(), bytes, 0);
                        } else {
                            accum.insert(accum.end(), data, data + bytes);
                        }
                        EmitAccumulatedChunks(accum, silent_streak);
                    }
                    cap->ReleaseBuffer(num_frames);
                }
            }
            client->Stop();
        }

        if (en && notif) en->UnregisterEndpointNotificationCallback(notif.Get());
        notif.Reset();
        en.Reset();
        if (avrt) AvRevertMmThreadCharacteristics(avrt);
        if (need_uninit) CoUninitialize();
    }
};

struct ZbWasapiMicCapture {
    static constexpr size_t kFrameBytes = 480 * 1 * 2;  // 10ms @ 48kHz mono PCM16 = 960 B

    std::function<void(const uint8_t*, size_t)> on_chunk;
    std::function<void(const std::string&)> on_error;
    std::atomic<bool> stop_flag{false};
    std::atomic<bool> loop_exited{false};
    std::atomic<uint32_t> dev_gen{1};
    HANDLE stop_ev = nullptr;
    HANDLE data_ev = nullptr;
    HANDLE reinit_ev = nullptr;
    std::thread cap_thread;

    ZbWasapiMicCapture(
        std::function<void(const uint8_t*, size_t)> cb,
        std::function<void(const std::string&)> err_cb = {})
        : on_chunk(std::move(cb)), on_error(std::move(err_cb)) {
        stop_ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        data_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        reinit_ev = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        cap_thread = std::thread([this]() { CaptureLoop(); });
    }

    ~ZbWasapiMicCapture() {
        stop_flag.store(true, std::memory_order_release);
        if (stop_ev) SetEvent(stop_ev);
        if (cap_thread.joinable()) cap_thread.join();
        if (stop_ev) CloseHandle(stop_ev);
        if (data_ev) CloseHandle(data_ev);
        if (reinit_ev) CloseHandle(reinit_ev);
    }

    void CaptureLoop() {
        const HRESULT hr_co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        const bool need_uninit = (hr_co == S_OK || hr_co == S_FALSE);
        DWORD task_idx = 0;
        HANDLE avrt = AvSetMmThreadCharacteristicsW(L"Pro Audio", &task_idx);

        ComPtr<IMMDeviceEnumerator> en;
        CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&en));
        ComPtr<ZbEndpointHotSwapClient> notif;
        if (en) {
            notif.Attach(new ZbEndpointHotSwapClient(eCapture, dev_gen, reinit_ev));
            en->RegisterEndpointNotificationCallback(notif.Get());
        }

        std::vector<uint8_t> accum;
        accum.reserve(kFrameBytes * 4);
        int silent_streak = 31;

        while (!stop_flag.load(std::memory_order_acquire)) {
            if (!en) {
                WaitForSingleObject(stop_ev, 250);
                continue;
            }
            const uint32_t gen = dev_gen.load(std::memory_order_acquire);
            ComPtr<IMMDevice> dev;
            HRESULT hr_ep = en->GetDefaultAudioEndpoint(eCapture, eConsole, &dev);
            if (FAILED(hr_ep) || !dev) {
                if (on_error) {
                    on_error("未检测到可用的本机麦克风输入设备");
                    on_error = nullptr;
                }
                break;
            }
            ComPtr<IAudioClient> client;
            HRESULT hr_act = dev->Activate(
                __uuidof(IAudioClient), CLSCTX_ALL, nullptr,
                reinterpret_cast<void**>(client.GetAddressOf()));
            if (FAILED(hr_act) || !client) {
                if (hr_act == E_ACCESSDENIED) {
                    if (on_error) {
                        on_error("Windows 未授予麦克风权限，请在「系统设置 → 隐私和安全性 → 麦克风」中允许桌面应用访问");
                        on_error = nullptr;
                    }
                    break;
                }
                WaitForSingleObject(stop_ev, 250);
                continue;
            }

            bool native_mix_fallback = false;
            uint32_t cap_rate = 48000;
            uint16_t cap_ch = 1;
            uint16_t cap_bits = 16;
            bool cap_float32 = false;

            WAVEFORMATEX wfx = MakePcm16Format(48000, 1);
            const DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | kZbAudClntAutoConvertPcm | kZbAudClntSrcDefaultQuality;
            HRESULT hr_init = client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200000, 0, &wfx, nullptr);
            if (FAILED(hr_init) && hr_init != E_ACCESSDENIED) {
                // Fallback to the microphone's native MixFormat (fixes Bluetooth HFP 16kHz and
                // multi-channel USB microphones where AUTOCONVERTPCM rejects 48kHz mono PCM16).
                WAVEFORMATEX* mix_fmt = nullptr;
                if (SUCCEEDED(client->GetMixFormat(&mix_fmt)) && mix_fmt) {
                    cap_rate = std::max<uint32_t>(8000u, mix_fmt->nSamplesPerSec);
                    cap_ch = std::max<uint16_t>(1u, mix_fmt->nChannels);
                    cap_bits = mix_fmt->wBitsPerSample;
                    cap_float32 = (mix_fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT);
                    if (mix_fmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix_fmt->cbSize >= 22) {
                        const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(mix_fmt);
                        cap_float32 = IsEqualGUID(ext->SubFormat, kZbSubformatIeeeFloat) != 0;
                    }
                    hr_init = client->Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        200000,
                        0,
                        mix_fmt,
                        nullptr);
                    CoTaskMemFree(mix_fmt);
                    if (SUCCEEDED(hr_init)) {
                        native_mix_fallback = true;
                    }
                }
            }
            if (FAILED(hr_init)) {
                if (hr_init == E_ACCESSDENIED) {
                    if (on_error) {
                        on_error("Windows 未授予麦克风权限，请在「系统设置 → 隐私和安全性 → 麦克风」中允许桌面应用访问");
                        on_error = nullptr;
                    }
                    break;
                }
                WaitForSingleObject(stop_ev, 250);
                continue;
            }
            if (FAILED(client->SetEventHandle(data_ev))) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            ComPtr<IAudioCaptureClient> cap;
            if (FAILED(client->GetService(IID_PPV_ARGS(&cap))) || !cap) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }
            if (FAILED(client->Start())) {
                WaitForSingleObject(stop_ev, 200);
                continue;
            }

            accum.clear();
            std::vector<float> mono_src_f32;
            HANDLE wh[3] = {stop_ev, reinit_ev, data_ev};
            while (!stop_flag.load(std::memory_order_acquire) &&
                   dev_gen.load(std::memory_order_acquire) == gen) {
                DWORD wr = WaitForMultipleObjects(3, wh, FALSE, 50);
                if (wr == WAIT_OBJECT_0 || wr == WAIT_OBJECT_0 + 1) break;

                UINT32 pkt_frames = 0;
                while (SUCCEEDED(cap->GetNextPacketSize(&pkt_frames)) && pkt_frames > 0) {
                    BYTE* data = nullptr;
                    UINT32 num_frames = 0;
                    DWORD buf_flags = 0;
                    HRESULT ghr = cap->GetBuffer(&data, &num_frames, &buf_flags, nullptr, nullptr);
                    if (ghr == AUDCLNT_E_DEVICE_INVALIDATED) {
                        dev_gen.fetch_add(1, std::memory_order_release);
                        break;
                    }
                    if (FAILED(ghr)) break;
                    if (num_frames > 0) {
                        if (!native_mix_fallback) {
                            const size_t bytes = static_cast<size_t>(num_frames) * 2u;
                            if ((buf_flags & AUDCLNT_BUFFERFLAGS_SILENT) || !data) {
                                accum.insert(accum.end(), bytes, 0);
                            } else {
                                accum.insert(accum.end(), data, data + bytes);
                            }
                        } else {
                            // Downmix native channels -> mono f32, then linear-resample to 48kHz PCM16.
                            mono_src_f32.resize(num_frames);
                            if ((buf_flags & AUDCLNT_BUFFERFLAGS_SILENT) || !data) {
                                std::fill(mono_src_f32.begin(), mono_src_f32.end(), 0.0f);
                            } else if (cap_float32 && cap_bits == 32) {
                                const auto* fptr = reinterpret_cast<const float*>(data);
                                const float inv_ch = 1.0f / static_cast<float>(cap_ch);
                                for (UINT32 i = 0; i < num_frames; ++i) {
                                    float acc = 0.0f;
                                    for (uint16_t c = 0; c < cap_ch; ++c) {
                                        acc += fptr[static_cast<size_t>(i) * cap_ch + c];
                                    }
                                    mono_src_f32[i] = acc * inv_ch;
                                }
                            } else if (cap_bits == 16) {
                                const auto* iptr = reinterpret_cast<const int16_t*>(data);
                                const float inv_ch = 1.0f / (static_cast<float>(cap_ch) * 32768.0f);
                                for (UINT32 i = 0; i < num_frames; ++i) {
                                    float acc = 0.0f;
                                    for (uint16_t c = 0; c < cap_ch; ++c) {
                                        acc += static_cast<float>(iptr[static_cast<size_t>(i) * cap_ch + c]);
                                    }
                                    mono_src_f32[i] = acc * inv_ch;
                                }
                            } else {
                                std::fill(mono_src_f32.begin(), mono_src_f32.end(), 0.0f);
                            }

                            const size_t dst_frames = std::max<size_t>(
                                1u,
                                static_cast<size_t>((static_cast<uint64_t>(num_frames) * 48000ULL + cap_rate / 2u) / cap_rate));
                            const size_t prev_sz = accum.size();
                            accum.resize(prev_sz + dst_frames * 2u);
                            auto* dst_i16 = reinterpret_cast<int16_t*>(accum.data() + prev_sz);
                            for (size_t df = 0; df < dst_frames; ++df) {
                                const double pos = (static_cast<double>(df) * static_cast<double>(num_frames)) /
                                                   static_cast<double>(dst_frames);
                                const size_t i0 = std::min<size_t>(static_cast<size_t>(pos), num_frames - 1u);
                                const size_t i1 = std::min<size_t>(i0 + 1u, num_frames - 1u);
                                const float frac = static_cast<float>(pos - static_cast<double>(i0));
                                const float sample = std::clamp(
                                    (1.0f - frac) * mono_src_f32[i0] + frac * mono_src_f32[i1],
                                    -1.0f, 1.0f);
                                dst_i16[df] = static_cast<int16_t>(std::lround(sample * 32767.0f));
                            }
                        }

                        while (accum.size() >= kFrameBytes) {
                            const auto* s = reinterpret_cast<const int16_t*>(accum.data());
                            int peak = 0;
                            for (size_t i = 0; i < kFrameBytes / 2; ++i) {
                                int v = std::abs(static_cast<int>(s[i]));
                                if (v > peak) peak = v;
                            }
                            if (peak < 24) silent_streak++;
                            else silent_streak = 0;
                            if (silent_streak <= 30 && on_chunk) {
                                on_chunk(accum.data(), kFrameBytes);
                            }
                            accum.erase(accum.begin(), accum.begin() + kFrameBytes);
                        }
                    }
                    cap->ReleaseBuffer(num_frames);
                }
            }
            client->Stop();
        }

        if (en && notif) en->UnregisterEndpointNotificationCallback(notif.Get());
        notif.Reset();
        en.Reset();
        if (avrt) AvRevertMmThreadCharacteristics(avrt);
        if (need_uninit) CoUninitialize();
        loop_exited.store(true, std::memory_order_release);
    }
};

}  // namespace

// ============================================================================
// 3. Windows Zero-Copy Native GPU Client Viewer (D3D11VA + IDXGISwapChain1)
// ============================================================================

struct ZbWinNativeViewer {
    // Lifecycle state: 0=connecting, 1=streaming, 2=error/closed, 3=perm_missing
    std::atomic<int32_t> state{0};
    std::atomic<bool> stop_flag{false};
    std::atomic<bool> fill_viewport{false};
    std::atomic<bool> need_resize{false};
    std::atomic<bool> need_repaint{false};
    std::atomic<bool> view_only{false};
    std::atomic<bool> user_clicked_video{false};
    std::atomic<bool> top_edge_hovered{false};
    std::atomic<bool> is_fullscreen{false};
    std::atomic<bool> stats_hud_visible{true};

    // Live metrics polled lock-free by Dart UI every 80ms
    std::atomic<uint32_t> remote_w{1920};
    std::atomic<uint32_t> remote_h{1080};
    std::atomic<uint32_t> fps_x10{0};
    std::atomic<uint32_t> bitrate_kbps{0};
    std::atomic<uint32_t> rtt_x10{10};
    // Real cross-network P2P badge (0=LAN, 1=IPv6 P2P, 2=NAT P2P, 3=Relay) & P2P RTT override
    std::atomic<int32_t> link_badge{0};
    std::atomic<uint32_t> ext_rtt_x10{0};
    // 0=init, 1=D3D11VA zero-copy GPU, 2=GPU NV12 upload
    std::atomic<uint32_t> decode_mode{0};
    std::atomic<uint32_t> decode_ms_x10{0};
    std::chrono::steady_clock::time_point session_start_tp = std::chrono::steady_clock::now();

    // Window handles (created on Flutter's UI thread)
    HWND parent_hwnd = nullptr;
    HWND video_hwnd = nullptr;
    HWND stats_hwnd = nullptr;
    HWND transfer_hwnd = nullptr;
    WNDPROC orig_parent_proc = nullptr;
    int32_t top_inset_dip = 34;
    bool popover_open = false;
    int32_t popover_w_dip = 0;
    int32_t popover_h_dip = 0;
    LONG saved_style = 0;
    LONG saved_ex_style = 0;
    WINDOWPLACEMENT saved_placement{sizeof(WINDOWPLACEMENT)};
    int last_stats_w = 0;
    int last_stats_h = 0;
    int last_transfer_w = 0;
    int last_transfer_h = 0;

    // Network config
    std::string host;
    uint16_t port = 47990;
    std::string pin = "000000";
    int32_t init_w = 0;
    int32_t init_fps = 60;
    int32_t init_quality = 78;

    std::mutex err_mu;
    std::string last_error;

    // Socket & non-blocking coalescing input queue (never stalls Win32 UI thread!)
    struct PendingInputPkt {
        uint8_t kind = 0;
        int32_t a = 0;
        int32_t b = 0;
    };
    std::mutex send_mu;
    SOCKET sock = INVALID_SOCKET;
    std::atomic<SOCKET> active_sock{INVALID_SOCKET};
    std::mutex input_q_mu;
    std::condition_variable input_q_cv;
    bool has_pending_move = false;
    int32_t pending_move_x = 0;
    int32_t pending_move_y = 0;
    std::deque<PendingInputPkt> input_queue;
    int32_t last_sent_ux = -1;
    int32_t last_sent_uy = -1;
    std::mutex held_input_mu;
    std::set<uint16_t> pressed_keys;
    std::set<int32_t> pressed_btns;
    std::thread input_worker;

    // Bidirectional System Audio (0x07) & Microphone (0x08) state
    std::atomic<bool> remote_audio_enabled{false};
    std::atomic<bool> mic_enabled{false};
    std::atomic<bool> host_audio_capable{false};
    std::atomic<uint64_t> connected_tick_ms{0};
    std::atomic<uint32_t> mic_out_seq{0};
    std::mutex audio_mu;
    std::unique_ptr<ZbWasapiPcmPlayer> audio_player;
    std::unique_ptr<ZbWasapiMicCapture> mic_capturer;
    std::deque<std::string> audio_status_queue;

    // V014-B4: VRR / ALLOW_TEARING toggle & Host Privacy Mode state for Win32 native menu
    std::atomic<bool> vrr_low_latency_on{true};
    std::atomic<uint8_t> privacy_mode_state{0};
    std::atomic<uint8_t> privacy_style_state{0};
    std::atomic<uint8_t> privacy_restore_reason{0};
    std::atomic<bool> privacy_status_dirty{false};

    // Cross-device bidirectional drag-and-drop file transfer (0x04)
    struct TransferUiState {
        uint64_t version = 0;
        uint32_t transfer_id = 0;
        std::string name_utf8;
        std::string saved_path_utf8;
        std::string error_utf8;
        uint64_t total_bytes = 0;
        uint64_t sent_bytes = 0;
        bool is_upload = true;
        bool active = false;
        bool completed = false;
        bool ok = true;
        std::chrono::steady_clock::time_point hide_after_tp{};
    };
    struct IncomingDownloadFile {
        uint32_t transfer_id = 0;
        std::string sanitized_name_utf8;
        std::wstring dest_dir;
        std::wstring tmp_path;
        uint64_t total_bytes = 0;
        uint64_t received_bytes = 0;
        HANDLE file_handle = INVALID_HANDLE_VALUE;
        std::chrono::steady_clock::time_point last_ui_tp{};
    };
    std::mutex file_q_mu;
    std::condition_variable file_q_cv;
    std::deque<std::wstring> file_queue;
    bool pull_req_pending = false;
    std::mutex pull_dest_mu;
    std::wstring pull_dest_dir;
    IncomingDownloadFile active_download;
    bool lmb_drag_started = false;
    POINT lmb_down_pt{0, 0};
    std::mutex transfer_mu;
    TransferUiState transfer_state;
    uint32_t next_transfer_id = 1;
    std::thread file_worker;

    // Bidirectional text & image clipboard sync (0x06, <= 32 MiB, anti-loop)
    std::mutex clip_mu;
    std::condition_variable clip_cv;
    std::atomic<uint32_t> clip_last_os_seq{0};
    std::atomic<uint32_t> clip_last_remote_seq{0};
    std::atomic<uint64_t> clip_last_synced_hash{0};
    std::atomic<uint32_t> clip_out_seq{0};
    std::thread clip_worker;

    // D3D11 + DXGI SwapChain + D3D11VA MFT (owned strictly by worker thread)
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> ctx;
    ComPtr<ID3D11VideoDevice> video_dev;
    ComPtr<ID3D11VideoContext> video_ctx;
    ComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ComPtr<ID3D11VideoProcessor> vp;
    ComPtr<IDXGISwapChain1> swap_chain;
    ComPtr<ID3D11VideoProcessorOutputView> sc_out_view;
    ComPtr<ID3D11Texture2D> upload_nv12;
    ComPtr<ID3D11Texture2D> last_frame_nv12;
    uint32_t last_frame_w = 0;
    uint32_t last_frame_h = 0;
    ComPtr<IMFDXGIDeviceManager> dxgi_mgr;
    UINT reset_token = 0;
    bool allow_tearing = false;
    bool frame_latency_waitable = false;
    HANDLE frame_latency_event = nullptr;

    ComPtr<IMFTransform> dec_mft;
    bool dxva_active = false;
    uint32_t dec_w = 0;
    uint32_t dec_h = 0;
    uint32_t dec_coded_w = 0;
    uint32_t dec_coded_h = 0;
    uint32_t dec_stride = 0;
    uint32_t vp_src_w = 0;
    uint32_t vp_src_h = 0;
    uint32_t sc_w = 0;
    uint32_t sc_h = 0;
    int64_t dec_pts = 0;

    struct RxFrame {
        uint8_t ftype = 0;
        std::vector<uint8_t> data;
    };
    std::mutex rx_mu;
    std::condition_variable rx_cv;
    std::condition_variable rx_space_cv;
    std::deque<RxFrame> rx_queue;
    bool rx_eof = false;
    std::thread recv_worker;
    std::thread worker;

    static constexpr const wchar_t* kVideoWndClass = L"ZeroBoundNativeVideoChildWnd";
    static constexpr const wchar_t* kStatsHudClass = L"ZeroBoundStatsOverlayHud";
    static constexpr const wchar_t* kTransferHudClass = L"ZeroBoundTransferOverlayHud";
    static constexpr const wchar_t* kParentProp = L"ZB_NATIVE_VIEWER_PTR";
    static constexpr UINT kMsgRefreshStats = WM_APP + 11;
    static constexpr UINT kMsgRefreshTransfer = WM_APP + 12;

    static std::string WideToUtf8(const std::wstring& ws) {
        if (ws.empty()) return std::string();
        int needed = WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), nullptr, 0, nullptr, nullptr);
        if (needed <= 0) return std::string();
        std::string out(static_cast<size_t>(needed), '\0');
        WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), out.data(), needed, nullptr, nullptr);
        return out;
    }

    static std::wstring Utf8ToWide(const std::string& s) {
        if (s.empty()) return std::wstring();
        int needed = MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
        if (needed <= 0) return std::wstring();
        std::wstring out(static_cast<size_t>(needed), L'\0');
        MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), out.data(), needed);
        return out;
    }

    static std::string JsonEscape(const std::string& s) {
        std::string out;
        out.reserve(s.size() + 8);
        for (unsigned char c : s) {
            if (c == '"') out += "\\\"";
            else if (c == '\\') out += "\\\\";
            else if (c == '\n') out += "\\n";
            else if (c == '\r') out += "\\r";
            else if (c == '\t') out += "\\t";
            else if (c >= 0x20) out.push_back(static_cast<char>(c));
        }
        return out;
    }

    static std::string ExtractJsonStringField(const std::string& json, const char* key) {
        std::string pat = std::string("\"") + key + "\"";
        size_t pos = json.find(pat);
        if (pos == std::string::npos) return "";
        pos = json.find(':', pos + pat.size());
        if (pos == std::string::npos) return "";
        ++pos;
        while (pos < json.size() && (json[pos] == ' ' || json[pos] == '\t')) ++pos;
        if (pos >= json.size() || json[pos] != '"') return "";
        ++pos;
        std::string out;
        while (pos < json.size()) {
            char c = json[pos++];
            if (c == '"') break;
            if (c == '\\' && pos < json.size()) {
                out.push_back(json[pos++]);
            } else {
                out.push_back(c);
            }
        }
        return out;
    }

    static bool ExtractJsonBoolField(const std::string& json, const char* key, bool fallback) {
        std::string pat = std::string("\"") + key + "\"";
        size_t pos = json.find(pat);
        if (pos == std::string::npos) return fallback;
        pos = json.find(':', pos + pat.size());
        if (pos == std::string::npos) return fallback;
        ++pos;
        while (pos < json.size() && (json[pos] == ' ' || json[pos] == '\t')) ++pos;
        if (json.compare(pos, 4, "true") == 0) return true;
        if (json.compare(pos, 5, "false") == 0) return false;
        return fallback;
    }

    static void EnableUipiDragDrop(HWND h) {
        if (!h) return;
        // Critical: zb_ui.exe runs elevated (requireAdministrator), so Windows UIPI blocks
        // WM_DROPFILES from non-elevated File Explorer unless explicitly allowlisted!
        ChangeWindowMessageFilterEx(h, WM_DROPFILES, MSGFLT_ALLOW, nullptr);
        ChangeWindowMessageFilterEx(h, WM_COPYDATA, MSGFLT_ALLOW, nullptr);
        ChangeWindowMessageFilterEx(h, 0x0049 /* WM_COPYGLOBALDATA */, MSGFLT_ALLOW, nullptr);
        DragAcceptFiles(h, TRUE);
    }

    void EnqueueDroppedFiles(const std::vector<std::wstring>& paths) {
        if (paths.empty() || state.load(std::memory_order_acquire) != 1) return;
        {
            std::lock_guard<std::mutex> lk(file_q_mu);
            for (const auto& p : paths) {
                if (!p.empty()) file_queue.push_back(p);
            }
        }
        file_q_cv.notify_one();
    }

    void HandleDropFilesMessage(HDROP hdrop) {
        if (!hdrop) return;
        const UINT count = DragQueryFileW(hdrop, 0xFFFFFFFFu, nullptr, 0);
        std::vector<std::wstring> paths;
        paths.reserve(std::min<UINT>(count, 64));
        for (UINT i = 0; i < count && i < 64; ++i) {
            const UINT len = DragQueryFileW(hdrop, i, nullptr, 0);
            if (len > 0 && len < 32768) {
                std::wstring buf(len + 1, L'\0');
                if (DragQueryFileW(hdrop, i, buf.data(), len + 1) > 0) {
                    buf.resize(wcslen(buf.c_str()));
                    paths.push_back(std::move(buf));
                }
            }
        }
        DragFinish(hdrop);
        EnqueueDroppedFiles(paths);
    }

    void NotifyTransferHudRefresh() {
        if (transfer_hwnd) {
            PostMessageW(transfer_hwnd, kMsgRefreshTransfer, 0, 0);
        }
    }

    bool SendFileFrame(uint8_t sub_kind, uint32_t transfer_id, const uint8_t* data, uint32_t len) {
        uint8_t hdr[10]{};
        hdr[0] = 0x04;
        hdr[1] = sub_kind;
        std::memcpy(hdr + 2, &transfer_id, 4);
        std::memcpy(hdr + 6, &len, 4);
        std::lock_guard<std::mutex> lk(send_mu);
        if (!SendPacketRawLocked(hdr, 10)) return false;
        if (len > 0 && data) {
            return SendPacketRawLocked(data, static_cast<int>(len));
        }
        return true;
    }

    bool SendClipboardFrame(uint8_t clip_kind, uint32_t seq, const uint8_t* data, uint32_t len) {
        if (!data || len == 0 || len > ZbWinClipboardHelper::kMaxBytes) return false;
        uint8_t hdr[10]{};
        hdr[0] = 0x06;
        hdr[1] = clip_kind;
        std::memcpy(hdr + 2, &seq, 4);
        std::memcpy(hdr + 6, &len, 4);
        std::lock_guard<std::mutex> lk(send_mu);
        if (!SendPacketRawLocked(hdr, 10)) return false;
        return SendPacketRawLocked(data, static_cast<int>(len));
    }

    void HandleIncomingClipboardFrame(const uint8_t* data, size_t len) {
        if (!data || len < 6) return;
        const uint8_t clip_kind = data[0];
        if (clip_kind != ZbWinClipboardHelper::kKindText && clip_kind != ZbWinClipboardHelper::kKindPng) {
            return;
        }
        uint32_t remote_seq = 0;
        std::memcpy(&remote_seq, data + 1, 4);
        const uint8_t* payload = data + 5;
        const size_t payload_len = len - 5;
        if (payload_len == 0 || payload_len > ZbWinClipboardHelper::kMaxBytes) return;
        const uint64_t h = ZbWinClipboardHelper::HashPayload(clip_kind, payload, payload_len);
        const uint32_t prev_seq = clip_last_remote_seq.load(std::memory_order_acquire);
        if ((remote_seq != 0 && remote_seq == prev_seq) ||
            clip_last_synced_hash.load(std::memory_order_acquire) == h) {
            return;
        }
        if (remote_seq != 0) {
            clip_last_remote_seq.store(remote_seq, std::memory_order_release);
        }
        clip_last_synced_hash.store(h, std::memory_order_release);
        if (ZbWinClipboardHelper::Write(clip_kind, payload, payload_len)) {
            clip_last_os_seq.store(ZbWinClipboardHelper::GetSeq(), std::memory_order_release);
        }
    }

    void ClipboardWorkerLoop() {
        clip_last_os_seq.store(ZbWinClipboardHelper::GetSeq(), std::memory_order_release);
        std::vector<uint8_t> buf;
        while (!stop_flag.load(std::memory_order_acquire)) {
            {
                std::unique_lock<std::mutex> lk(clip_mu);
                clip_cv.wait_for(lk, std::chrono::milliseconds(200), [this]() {
                    return stop_flag.load(std::memory_order_acquire);
                });
            }
            if (stop_flag.load(std::memory_order_acquire)) break;
            if (state.load(std::memory_order_acquire) != 1) continue;
            if (view_only.load(std::memory_order_relaxed)) {
                // Track sequence while in view-only mode without mutating remote host clipboard.
                clip_last_os_seq.store(ZbWinClipboardHelper::GetSeq(), std::memory_order_release);
                continue;
            }
            const uint32_t cur_seq = ZbWinClipboardHelper::GetSeq();
            if (cur_seq == 0 || cur_seq == clip_last_os_seq.load(std::memory_order_acquire)) {
                continue;
            }
            clip_last_os_seq.store(cur_seq, std::memory_order_release);
            uint8_t kind = 0;
            if (ZbWinClipboardHelper::Read(kind, buf) && !buf.empty()) {
                const uint64_t h = ZbWinClipboardHelper::HashPayload(kind, buf.data(), buf.size());
                if (h != clip_last_synced_hash.load(std::memory_order_acquire)) {
                    clip_last_synced_hash.store(h, std::memory_order_release);
                    const uint32_t out_seq = clip_out_seq.fetch_add(1, std::memory_order_relaxed) + 1;
                    SendClipboardFrame(kind, out_seq, buf.data(), static_cast<uint32_t>(buf.size()));
                }
            }
            if (buf.capacity() > 1024u * 1024u) {
                std::vector<uint8_t>().swap(buf);
            }
        }
    }

    void RequestPullFromRemote(bool use_cursor_window) {
        if (state.load(std::memory_order_acquire) != 1) return;
        std::wstring dir;
        if (use_cursor_window) {
            POINT pt{};
            if (GetCursorPos(&pt)) {
                HWND under = GetAncestor(WindowFromPoint(pt), GA_ROOT);
                if (under && under != parent_hwnd) {
                    dir = ZbWinShellHelper::GetExplorerDirForHwnd(under);
                }
            }
        } else {
            dir = ZbWinShellHelper::GetMostRecentVisibleExplorerDir();
        }
        if (dir.empty()) {
            dir = ZbWinShellHelper::DefaultLocalSaveDir();
        }
        {
            std::lock_guard<std::mutex> lk(pull_dest_mu);
            pull_dest_dir = dir;
        }
        {
            std::lock_guard<std::mutex> lk(file_q_mu);
            pull_req_pending = true;
        }
        file_q_cv.notify_one();
    }

    static bool IsWindowsReservedDeviceName(const std::string& name) {
        size_t dot = name.find('.');
        std::string stem = (dot == std::string::npos) ? name : name.substr(0, dot);
        while (!stem.empty() && stem.back() == ' ') stem.pop_back();
        std::string up;
        up.reserve(stem.size());
        for (unsigned char c : stem) {
            up.push_back(static_cast<char>((c >= 'a' && c <= 'z') ? (c - 'a' + 'A') : c));
        }
        return up == "CON" || up == "PRN" || up == "AUX" || up == "NUL" ||
               (up.size() == 4 && (up.rfind("COM", 0) == 0 || up.rfind("LPT", 0) == 0) &&
                up[3] >= '1' && up[3] <= '9');
    }

    static std::string SanitizeTransferFilenameUtf8(const std::string& raw) {
        size_t start = 0;
        while (start < raw.size() && (raw[start] == ' ' || raw[start] == '\t' || raw[start] == '\r' || raw[start] == '\n')) ++start;
        size_t end = raw.size();
        while (end > start && (raw[end - 1] == ' ' || raw[end - 1] == '\t' || raw[end - 1] == '\r' || raw[end - 1] == '\n')) --end;
        std::string s = raw.substr(start, end - start);
        if (s.empty() || s.size() > 512) return "";
        if (s[0] == '/' || s[0] == '\\') return "";
        if (s.size() >= 2 && ((s[0] >= 'A' && s[0] <= 'Z') || (s[0] >= 'a' && s[0] <= 'z')) && s[1] == ':') return "";
        if (s.find('/') != std::string::npos || s.find('\\') != std::string::npos) return "";
        if (s == "." || s == "..") return "";

        std::string clean;
        clean.reserve(s.size());
        for (unsigned char c : s) {
            if (c < 0x20 || c == 0x7F) continue;
            if (c == '<' || c == '>' || c == ':' || c == '"' || c == '/' || c == '\\' || c == '|' || c == '?' || c == '*') {
                clean.push_back('_');
            } else {
                clean.push_back(static_cast<char>(c));
            }
        }
        while (!clean.empty() && (clean.back() == '.' || clean.back() == ' ')) clean.pop_back();
        if (clean.empty() || clean == "." || clean == "..") return "";
        if (IsWindowsReservedDeviceName(clean)) {
            clean = "_" + clean;
        }
        if (clean.size() > 200) {
            size_t cut = 200;
            while (cut > 0 && (static_cast<unsigned char>(clean[cut]) & 0xC0) == 0x80) --cut;
            clean.resize(cut);
        }
        while (!clean.empty() && (clean.back() == '.' || clean.back() == ' ')) clean.pop_back();
        if (clean.empty() || clean == "." || clean == "..") return "";
        return clean;
    }

    static bool SanitizeTransferRelPathUtf8(const std::string& raw, std::vector<std::string>& out_segs) {
        out_segs.clear();
        size_t start = 0;
        while (start < raw.size() && (raw[start] == ' ' || raw[start] == '\t' || raw[start] == '\r' || raw[start] == '\n')) ++start;
        size_t end = raw.size();
        while (end > start && (raw[end - 1] == ' ' || raw[end - 1] == '\t' || raw[end - 1] == '\r' || raw[end - 1] == '\n')) --end;
        std::string s = raw.substr(start, end - start);
        if (s.empty() || s.size() > 480) return false;
        if (s[0] == '/' || s[0] == '\\') return false;
        if (s.size() >= 2 && ((s[0] >= 'A' && s[0] <= 'Z') || (s[0] >= 'a' && s[0] <= 'z')) && s[1] == ':') return false;

        size_t pos = 0;
        while (pos <= s.size()) {
            size_t next = s.find_first_of("/\\", pos);
            std::string seg = (next == std::string::npos) ? s.substr(pos) : s.substr(pos, next - pos);
            if (seg.empty() || seg == "." || seg == "..") return false;
            std::string clean = SanitizeTransferFilenameUtf8(seg);
            if (clean.empty()) return false;
            out_segs.push_back(std::move(clean));
            if (out_segs.size() > 16) return false;
            if (next == std::string::npos) break;
            pos = next + 1;
        }
        return !out_segs.empty();
    }

    static std::wstring EnsureSafeSubdirW(const std::wstring& base_dir, const std::vector<std::string>& segs, size_t count) {
        std::wstring cur = base_dir;
        while (!cur.empty() && (cur.back() == L'\\' || cur.back() == L'/')) cur.pop_back();
        for (size_t i = 0; i < count; ++i) {
            cur.push_back(L'\\');
            cur += Utf8ToWide(segs[i]);
            DWORD attrs = GetFileAttributesW(cur.c_str());
            if (attrs == INVALID_FILE_ATTRIBUTES) {
                if (!CreateDirectoryW(cur.c_str(), nullptr)) {
                    attrs = GetFileAttributesW(cur.c_str());
                    if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 ||
                        (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
                        return L"";
                    }
                }
            } else if ((attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
                return L"";
            }
        }
        return cur;
    }

    static std::string JoinRelSegs(const std::vector<std::string>& segs) {
        std::string joined;
        for (size_t i = 0; i < segs.size(); ++i) {
            if (i > 0) joined.push_back('/');
            joined += segs[i];
        }
        return joined;
    }

    struct WinUploadEntry {
        std::wstring local_path;
        std::string rel_path_utf8;
        bool is_dir = false;
    };

    static void CollectWinUploadDir(
        const std::wstring& dir_w,
        const std::string& rel_prefix,
        size_t depth,
        std::vector<WinUploadEntry>& out) {
        if (out.size() >= 2000 || depth > 16) return;
        std::wstring pattern = dir_w;
        if (!pattern.empty() && pattern.back() != L'\\' && pattern.back() != L'/') pattern.push_back(L'\\');
        pattern += L"*";
        WIN32_FIND_DATAW fd{};
        HANDLE hfind = FindFirstFileW(pattern.c_str(), &fd);
        if (hfind == INVALID_HANDLE_VALUE) {
            out.push_back(WinUploadEntry{dir_w, rel_prefix, true});
            return;
        }
        bool added_child = false;
        do {
            if (out.size() >= 2000) break;
            if (wcscmp(fd.cFileName, L".") == 0 || wcscmp(fd.cFileName, L"..") == 0) continue;
            if ((fd.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0) continue;
            std::wstring child_w = dir_w;
            if (!child_w.empty() && child_w.back() != L'\\' && child_w.back() != L'/') child_w.push_back(L'\\');
            child_w += fd.cFileName;
            std::string child_rel = rel_prefix + "/" + WideToUtf8(fd.cFileName);
            if (child_rel.size() > 480) continue;
            if ((fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0) {
                added_child = true;
                CollectWinUploadDir(child_w, child_rel, depth + 1, out);
            } else {
                added_child = true;
                out.push_back(WinUploadEntry{child_w, child_rel, false});
            }
        } while (FindNextFileW(hfind, &fd));
        FindClose(hfind);
        if (!added_child && out.size() < 2000) {
            out.push_back(WinUploadEntry{dir_w, rel_prefix, true});
        }
    }

    static std::wstring AllocateUniqueDestPathW(const std::wstring& dir, const std::wstring& filename) {
        std::wstring base_dir = dir;
        if (!base_dir.empty() && base_dir.back() != L'\\' && base_dir.back() != L'/') base_dir.push_back(L'\\');
        std::wstring direct = base_dir + filename;
        if (GetFileAttributesW(direct.c_str()) == INVALID_FILE_ATTRIBUTES) return direct;
        size_t dot = filename.rfind(L'.');
        std::wstring stem = filename;
        std::wstring ext;
        if (dot != std::wstring::npos && dot > 0 && filename.size() - dot <= 21) {
            stem = filename.substr(0, dot);
            ext = filename.substr(dot);
        }
        for (int idx = 1; idx <= 999; ++idx) {
            std::wstring cand = base_dir + stem + L" (" + std::to_wstring(idx) + L")" + ext;
            if (GetFileAttributesW(cand.c_str()) == INVALID_FILE_ATTRIBUTES) return cand;
        }
        return base_dir + std::to_wstring(GetTickCount64()) + L"_" + filename;
    }

    static std::string DirDisplayLabelUtf8(const std::wstring& dir) {
        std::wstring d = dir;
        while (!d.empty() && (d.back() == L'\\' || d.back() == L'/')) d.pop_back();
        size_t sl = d.find_last_of(L"\\/");
        std::wstring leaf = (sl == std::wstring::npos) ? d : d.substr(sl + 1);
        if (_wcsicmp(leaf.c_str(), L"Desktop") == 0) return "桌面";
        if (leaf.empty()) return "桌面";
        return WideToUtf8(leaf);
    }

    void CleanupActiveDownload() {
        if (active_download.file_handle != INVALID_HANDLE_VALUE) {
            CloseHandle(active_download.file_handle);
            active_download.file_handle = INVALID_HANDLE_VALUE;
        }
        if (!active_download.tmp_path.empty()) {
            DeleteFileW(active_download.tmp_path.c_str());
            active_download.tmp_path.clear();
        }
        active_download.transfer_id = 0;
        active_download.total_bytes = 0;
        active_download.received_bytes = 0;
    }

    void HandleIncomingDownloadFrame(const uint8_t* data, size_t len) {
        if (!data || len < 1) return;
        constexpr uint64_t kMaxFileBytes = 4ULL * 1024ULL * 1024ULL * 1024ULL;
        const uint8_t tag = data[0];

        if (tag == 5) {
            // HOST_PULL_EMPTY: show subtle notice
            std::string msg = (len > 1) ? std::string(reinterpret_cast<const char*>(data + 1), len - 1) : "远端未选中可传输的文件";
            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                transfer_state.version++;
                transfer_state.transfer_id = 0;
                transfer_state.name_utf8 = "拉取远端文件";
                transfer_state.saved_path_utf8.clear();
                transfer_state.error_utf8 = msg;
                transfer_state.total_bytes = 0;
                transfer_state.sent_bytes = 0;
                transfer_state.is_upload = false;
                transfer_state.active = true;
                transfer_state.completed = true;
                transfer_state.ok = false;
                transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(3);
            }
            NotifyTransferHudRefresh();
            return;
        }
        if (len < 5) return;
        uint32_t tid = 0;
        std::memcpy(&tid, data + 1, 4);

        if (tag == 6) {
            // HOST_FILE_MKDIR: [0x06][tid:u32][utf8_relpath]
            if (len < 6 || len > 490) return;
            std::string raw_rel(reinterpret_cast<const char*>(data + 5), len - 5);
            std::vector<std::string> segs;
            if (!SanitizeTransferRelPathUtf8(raw_rel, segs)) return;
            std::wstring base_dir;
            {
                std::lock_guard<std::mutex> lk(pull_dest_mu);
                base_dir = pull_dest_dir;
            }
            if (!ZbWinShellHelper::IsExistingDirectory(base_dir)) {
                base_dir = ZbWinShellHelper::DefaultLocalSaveDir();
            }
            if (base_dir.empty()) return;
            if (EnsureSafeSubdirW(base_dir, segs, segs.size()).empty()) return;
            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                transfer_state.version++;
                transfer_state.transfer_id = tid;
                transfer_state.name_utf8 = JoinRelSegs(segs);
                transfer_state.saved_path_utf8 = DirDisplayLabelUtf8(base_dir) + "/" + segs.front();
                transfer_state.error_utf8.clear();
                transfer_state.total_bytes = 0;
                transfer_state.sent_bytes = 0;
                transfer_state.is_upload = false;
                transfer_state.active = true;
                transfer_state.completed = true;
                transfer_state.ok = true;
                transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
            }
            NotifyTransferHudRefresh();
            return;
        }

        if (tag == 1) {
            // HOST_FILE_START: [0x01][tid:u32][total:u64][utf8_relpath]
            CleanupActiveDownload();
            if (len < 14 || len > 525) return;
            uint64_t total_size = 0;
            std::memcpy(&total_size, data + 5, 8);
            if (total_size > kMaxFileBytes) return;
            std::string raw_name(reinterpret_cast<const char*>(data + 13), len - 13);
            std::vector<std::string> segs;
            if (!SanitizeTransferRelPathUtf8(raw_name, segs)) return;
            std::string sanitized = segs.back();
            std::string rel_display = JoinRelSegs(segs);

            std::wstring base_dir;
            {
                std::lock_guard<std::mutex> lk(pull_dest_mu);
                base_dir = pull_dest_dir;
            }
            if (!ZbWinShellHelper::IsExistingDirectory(base_dir)) {
                base_dir = ZbWinShellHelper::DefaultLocalSaveDir();
            }
            if (base_dir.empty()) return;
            std::wstring dest_dir = segs.size() > 1
                ? EnsureSafeSubdirW(base_dir, segs, segs.size() - 1)
                : base_dir;
            if (dest_dir.empty()) return;

            std::wstring base = dest_dir;
            if (base.back() != L'\\' && base.back() != L'/') base.push_back(L'\\');
            std::wstring tmp_path = base + L".zb_dl_" + std::to_wstring(GetCurrentProcessId()) +
                                    L"_" + std::to_wstring(tid) + L"_" + std::to_wstring(GetTickCount64()) + L".zbpart";
            HANDLE hf = CreateFileW(
                tmp_path.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr);
            if (hf == INVALID_HANDLE_VALUE) return;

            active_download.transfer_id = tid;
            active_download.sanitized_name_utf8 = sanitized;
            active_download.dest_dir = dest_dir;
            active_download.tmp_path = tmp_path;
            active_download.total_bytes = total_size;
            active_download.received_bytes = 0;
            active_download.file_handle = hf;
            active_download.last_ui_tp = std::chrono::steady_clock::now();

            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                transfer_state.version++;
                transfer_state.transfer_id = tid;
                transfer_state.name_utf8 = rel_display;
                transfer_state.saved_path_utf8.clear();
                transfer_state.error_utf8.clear();
                transfer_state.total_bytes = total_size;
                transfer_state.sent_bytes = 0;
                transfer_state.is_upload = false;
                transfer_state.active = true;
                transfer_state.completed = false;
                transfer_state.ok = true;
            }
            NotifyTransferHudRefresh();
        } else if (tag == 2) {
            // HOST_FILE_CHUNK: [0x02][tid:u32][raw_bytes]
            if (active_download.transfer_id != tid || active_download.file_handle == INVALID_HANDLE_VALUE) return;
            const size_t chunk_len = len - 5;
            if (chunk_len > 65536 || active_download.received_bytes + chunk_len > active_download.total_bytes) {
                CleanupActiveDownload();
                {
                    std::lock_guard<std::mutex> lk(transfer_mu);
                    transfer_state.version++;
                    transfer_state.is_upload = false;
                    transfer_state.active = true;
                    transfer_state.completed = true;
                    transfer_state.ok = false;
                    transfer_state.error_utf8 = "拉取文件大小异常";
                    transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                }
                NotifyTransferHudRefresh();
                return;
            }
            if (chunk_len > 0) {
                DWORD written = 0;
                if (!WriteFile(active_download.file_handle, data + 5, static_cast<DWORD>(chunk_len), &written, nullptr) ||
                    written != static_cast<DWORD>(chunk_len)) {
                    CleanupActiveDownload();
                    {
                        std::lock_guard<std::mutex> lk(transfer_mu);
                        transfer_state.version++;
                        transfer_state.is_upload = false;
                        transfer_state.active = true;
                        transfer_state.completed = true;
                        transfer_state.ok = false;
                        transfer_state.error_utf8 = "写入本地文件失败";
                        transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                    }
                    NotifyTransferHudRefresh();
                    return;
                }
                active_download.received_bytes += chunk_len;
            }
            auto now = std::chrono::steady_clock::now();
            if (std::chrono::duration_cast<std::chrono::milliseconds>(now - active_download.last_ui_tp).count() >= 80 ||
                active_download.received_bytes >= active_download.total_bytes) {
                active_download.last_ui_tp = now;
                {
                    std::lock_guard<std::mutex> lk(transfer_mu);
                    if (transfer_state.transfer_id == tid && !transfer_state.is_upload) {
                        transfer_state.version++;
                        transfer_state.sent_bytes = active_download.received_bytes;
                    }
                }
                NotifyTransferHudRefresh();
            }
        } else if (tag == 3) {
            // HOST_FILE_FINISH: [0x03][tid:u32]
            if (active_download.transfer_id != tid || active_download.file_handle == INVALID_HANDLE_VALUE) return;
            const bool size_ok = (active_download.received_bytes == active_download.total_bytes);
            FlushFileBuffers(active_download.file_handle);
            CloseHandle(active_download.file_handle);
            active_download.file_handle = INVALID_HANDLE_VALUE;

            bool moved = false;
            std::string saved_display;
            if (size_ok) {
                std::wstring dst = AllocateUniqueDestPathW(
                    active_download.dest_dir, Utf8ToWide(active_download.sanitized_name_utf8));
                if (MoveFileW(active_download.tmp_path.c_str(), dst.c_str())) {
                    active_download.tmp_path.clear();
                    moved = true;
                    size_t sl = dst.find_last_of(L"\\/");
                    std::wstring leaf = (sl == std::wstring::npos) ? dst : dst.substr(sl + 1);
                    saved_display = DirDisplayLabelUtf8(active_download.dest_dir) + "/" + WideToUtf8(leaf);
                }
            }
            if (!moved) {
                DeleteFileW(active_download.tmp_path.c_str());
                active_download.tmp_path.clear();
            }
            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                transfer_state.version++;
                transfer_state.is_upload = false;
                transfer_state.active = true;
                transfer_state.completed = true;
                transfer_state.ok = moved;
                if (moved) {
                    transfer_state.sent_bytes = transfer_state.total_bytes;
                    transfer_state.saved_path_utf8 = saved_display;
                    transfer_state.error_utf8.clear();
                } else {
                    transfer_state.error_utf8 = "保存拉取文件失败";
                }
                transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
            }
            active_download.transfer_id = 0;
            NotifyTransferHudRefresh();
        } else if (tag == 4) {
            CleanupActiveDownload();
            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                transfer_state.version++;
                transfer_state.is_upload = false;
                transfer_state.active = true;
                transfer_state.completed = true;
                transfer_state.ok = false;
                transfer_state.error_utf8 = "远端文件传输中断";
                transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
            }
            NotifyTransferHudRefresh();
        }
    }

    void FileWorkerLoop() {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        constexpr uint64_t kMaxFileBytes = 4ULL * 1024ULL * 1024ULL * 1024ULL;
        std::vector<uint8_t> chunk_buf(65536);

        while (!stop_flag.load(std::memory_order_acquire)) {
            std::wstring path;
            bool do_pull = false;
            {
                std::unique_lock<std::mutex> lk(file_q_mu);
                file_q_cv.wait(lk, [this]() {
                    return stop_flag.load(std::memory_order_acquire) || pull_req_pending || !file_queue.empty();
                });
                if (stop_flag.load(std::memory_order_acquire)) break;
                if (pull_req_pending) {
                    pull_req_pending = false;
                    do_pull = true;
                } else {
                    path = std::move(file_queue.front());
                    file_queue.pop_front();
                }
            }
            if (do_pull) {
                SendFileFrame(5, 0, nullptr, 0);
                continue;
            }

            size_t slash = path.find_last_of(L"\\/");
            std::wstring base_w = (slash == std::wstring::npos) ? path : path.substr(slash + 1);
            std::string base_utf8 = WideToUtf8(base_w);

            DWORD attrs = GetFileAttributesW(path.c_str());
            if (attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0) continue;

            std::vector<WinUploadEntry> batch;
            if ((attrs & FILE_ATTRIBUTE_DIRECTORY) != 0) {
                if (!base_utf8.empty() && base_utf8.size() <= 480) {
                    CollectWinUploadDir(path, base_utf8, 1, batch);
                }
            } else {
                batch.push_back(WinUploadEntry{path, base_utf8, false});
            }

            for (const auto& entry : batch) {
                if (stop_flag.load(std::memory_order_acquire)) break;
                const std::string& name_utf8 = entry.rel_path_utf8;
                if (name_utf8.empty() || name_utf8.size() > 480) continue;

                if (entry.is_dir) {
                    uint32_t tid = 1;
                    {
                        std::lock_guard<std::mutex> lk(transfer_mu);
                        tid = next_transfer_id++;
                        if (next_transfer_id == 0) next_transfer_id = 1;
                        transfer_state.version++;
                        transfer_state.transfer_id = tid;
                        transfer_state.name_utf8 = name_utf8;
                        transfer_state.saved_path_utf8.clear();
                        transfer_state.error_utf8.clear();
                        transfer_state.total_bytes = 0;
                        transfer_state.sent_bytes = 0;
                        transfer_state.is_upload = true;
                        transfer_state.active = true;
                        transfer_state.completed = false;
                        transfer_state.ok = true;
                    }
                    NotifyTransferHudRefresh();
                    if (!SendFileFrame(
                            6, tid,
                            reinterpret_cast<const uint8_t*>(name_utf8.data()),
                            static_cast<uint32_t>(name_utf8.size()))) {
                        {
                            std::lock_guard<std::mutex> lk(transfer_mu);
                            transfer_state.version++;
                            transfer_state.is_upload = true;
                            transfer_state.active = true;
                            transfer_state.completed = true;
                            transfer_state.ok = false;
                            transfer_state.error_utf8 = "创建远端文件夹失败";
                            transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                        }
                        NotifyTransferHudRefresh();
                        break;
                    }
                    continue;
                }

                HANDLE hf = CreateFileW(
                    entry.local_path.c_str(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
                    nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, nullptr);
                if (hf == INVALID_HANDLE_VALUE) continue;

                LARGE_INTEGER fsize{};
                if (!GetFileSizeEx(hf, &fsize) || fsize.QuadPart < 0 ||
                    static_cast<uint64_t>(fsize.QuadPart) > kMaxFileBytes) {
                    CloseHandle(hf);
                    {
                        std::lock_guard<std::mutex> lk(transfer_mu);
                        transfer_state.version++;
                        transfer_state.transfer_id = 0;
                        transfer_state.name_utf8 = name_utf8;
                        transfer_state.saved_path_utf8.clear();
                        transfer_state.error_utf8 = "文件超过 4 GB 限制或文件名无效";
                        transfer_state.total_bytes = 0;
                        transfer_state.sent_bytes = 0;
                        transfer_state.is_upload = true;
                        transfer_state.active = true;
                        transfer_state.completed = true;
                        transfer_state.ok = false;
                        transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                    }
                    NotifyTransferHudRefresh();
                    continue;
                }

                const uint64_t total_size = static_cast<uint64_t>(fsize.QuadPart);
                uint32_t tid = 1;
                {
                    std::lock_guard<std::mutex> lk(transfer_mu);
                    tid = next_transfer_id++;
                    if (next_transfer_id == 0) next_transfer_id = 1;
                    transfer_state.version++;
                    transfer_state.transfer_id = tid;
                    transfer_state.name_utf8 = name_utf8;
                    transfer_state.saved_path_utf8.clear();
                    transfer_state.error_utf8.clear();
                    transfer_state.total_bytes = total_size;
                    transfer_state.sent_bytes = 0;
                    transfer_state.is_upload = true;
                    transfer_state.active = true;
                    transfer_state.completed = false;
                    transfer_state.ok = true;
                }
                NotifyTransferHudRefresh();

                std::vector<uint8_t> start_payload(8 + name_utf8.size());
                std::memcpy(start_payload.data(), &total_size, 8);
                std::memcpy(start_payload.data() + 8, name_utf8.data(), name_utf8.size());

                bool failed = !SendFileFrame(1, tid, start_payload.data(), static_cast<uint32_t>(start_payload.size()));
                uint64_t sent = 0;
                auto last_ui_tp = std::chrono::steady_clock::now();

                while (!failed && !stop_flag.load(std::memory_order_acquire)) {
                    DWORD got = 0;
                    if (!ReadFile(hf, chunk_buf.data(), static_cast<DWORD>(chunk_buf.size()), &got, nullptr)) {
                        failed = true;
                        break;
                    }
                    if (got == 0) break;
                    if (!SendFileFrame(2, tid, chunk_buf.data(), static_cast<uint32_t>(got))) {
                        failed = true;
                        break;
                    }
                    sent += got;
                    auto now = std::chrono::steady_clock::now();
                    if (std::chrono::duration_cast<std::chrono::milliseconds>(now - last_ui_tp).count() >= 80 ||
                        sent >= total_size) {
                        last_ui_tp = now;
                        {
                            std::lock_guard<std::mutex> lk(transfer_mu);
                            if (transfer_state.transfer_id == tid && transfer_state.is_upload) {
                                transfer_state.version++;
                                transfer_state.sent_bytes = sent;
                            }
                        }
                        NotifyTransferHudRefresh();
                    }
                    // Gentle 1ms pacing so 0x03 real-time input never stalls behind large files.
                    Sleep(1);
                }
                CloseHandle(hf);

                if (failed || stop_flag.load(std::memory_order_acquire)) {
                    if (!stop_flag.load(std::memory_order_acquire)) {
                        SendFileFrame(4, tid, nullptr, 0);
                    }
                    {
                        std::lock_guard<std::mutex> lk(transfer_mu);
                        transfer_state.version++;
                        transfer_state.is_upload = true;
                        transfer_state.active = true;
                        transfer_state.completed = true;
                        transfer_state.ok = false;
                        transfer_state.error_utf8 = "文件传输中断";
                        transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                    }
                    NotifyTransferHudRefresh();
                    break;
                }

                if (!SendFileFrame(3, tid, nullptr, 0)) {
                    std::lock_guard<std::mutex> lk(transfer_mu);
                    transfer_state.version++;
                    transfer_state.is_upload = true;
                    transfer_state.active = true;
                    transfer_state.completed = true;
                    transfer_state.ok = false;
                    transfer_state.error_utf8 = "发送完成确认失败";
                    transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
                    NotifyTransferHudRefresh();
                    break;
                }
            }
        }
    }

    static uint32_t ExtractJsonU32Field(const std::string& json, const char* key) {
        std::string pat = std::string("\"") + key + "\"";
        size_t pos = json.find(pat);
        if (pos == std::string::npos) return 0;
        pos = json.find(':', pos + pat.size());
        if (pos == std::string::npos) return 0;
        ++pos;
        while (pos < json.size() && (json[pos] == ' ' || json[pos] == '\t')) ++pos;
        if (pos >= json.size() || json[pos] < '0' || json[pos] > '9') return 0;
        return static_cast<uint32_t>(std::strtoul(json.c_str() + pos, nullptr, 10));
    }

    void HandleFileAckFrame(const uint8_t* data, size_t len) {
        std::string json(reinterpret_cast<const char*>(data), len);
        const uint32_t ack_tid = ExtractJsonU32Field(json, "transferId");
        const bool ok = ExtractJsonBoolField(json, "ok", false);
        const std::string saved = ExtractJsonStringField(json, "savedPath");
        const std::string err = ExtractJsonStringField(json, "error");
        {
            std::lock_guard<std::mutex> lk(transfer_mu);
            // Ignore late upload ACK if a download or newer upload is actively streaming.
            if (!transfer_state.completed &&
                (!transfer_state.is_upload ||
                 (ack_tid != 0 && transfer_state.transfer_id != 0 && ack_tid != transfer_state.transfer_id))) {
                return;
            }
            transfer_state.version++;
            transfer_state.is_upload = true;
            transfer_state.active = true;
            transfer_state.completed = true;
            transfer_state.ok = ok;
            if (ok) {
                transfer_state.sent_bytes = transfer_state.total_bytes;
                transfer_state.saved_path_utf8 = saved;
                transfer_state.error_utf8.clear();
            } else {
                transfer_state.error_utf8 = err.empty() ? "远端保存文件失败" : err;
            }
            transfer_state.hide_after_tp = std::chrono::steady_clock::now() + std::chrono::seconds(4);
        }
        NotifyTransferHudRefresh();
    }

    std::string GetTransferStatusJson() {
        bool expired = false;
        std::string out;
        {
            std::lock_guard<std::mutex> lk(transfer_mu);
            if (!transfer_state.active) return "";
            if (transfer_state.completed && std::chrono::steady_clock::now() >= transfer_state.hide_after_tp) {
                transfer_state.active = false;
                expired = true;
            } else {
                char buf[1024]{};
                int n = std::snprintf(
                    buf, sizeof(buf),
                    "{\"version\":%llu,\"transferId\":%u,\"name\":\"%s\",\"totalBytes\":%llu,\"sentBytes\":%llu,\"isUpload\":%s,\"completed\":%s,\"ok\":%s,\"savedPath\":\"%s\",\"error\":\"%s\"}",
                    static_cast<unsigned long long>(transfer_state.version),
                    transfer_state.transfer_id,
                    JsonEscape(transfer_state.name_utf8).c_str(),
                    static_cast<unsigned long long>(transfer_state.total_bytes),
                    static_cast<unsigned long long>(transfer_state.sent_bytes),
                    transfer_state.is_upload ? "true" : "false",
                    transfer_state.completed ? "true" : "false",
                    transfer_state.ok ? "true" : "false",
                    JsonEscape(transfer_state.saved_path_utf8).c_str(),
                    JsonEscape(transfer_state.error_utf8).c_str());
                if (n > 0) {
                    out.assign(buf, static_cast<size_t>(std::min<int>(n, static_cast<int>(sizeof(buf) - 1))));
                }
            }
        }
        if (expired) {
            NotifyTransferHudRefresh();
            return "";
        }
        return out;
    }

    void SetError(const std::string& msg, int32_t st = 2) {
        {
            std::lock_guard<std::mutex> lk(err_mu);
            last_error = msg;
        }
        state.store(st, std::memory_order_release);
    }

    int DipToPx(int dip) const {
        UINT dpi = QueryWindowDpi(parent_hwnd);
        return static_cast<int>(std::lround(dip * (dpi / 96.0)));
    }

    int TopBarPx() const {
        return std::max(0, DipToPx(top_inset_dip));
    }

    void UpdateFloatingOverlays() {
        if (!parent_hwnd) return;
        RECT prc{};
        GetClientRect(parent_hwnd, &prc);
        const int cw = std::max(1, static_cast<int>(prc.right - prc.left));
        const int ch = std::max(1, static_cast<int>(prc.bottom - prc.top));
        const bool minimized = IsIconic(parent_hwnd) != FALSE;

        // Bottom-right dark translucent monospace stats HUD (owned WS_POPUP with SWP_NOZORDER
        // so it stays cleanly above parent_hwnd without stealing global foreground Z-order!).
        if (stats_hwnd) {
            const bool show_hud = !minimized &&
                                  stats_hud_visible.load(std::memory_order_relaxed) &&
                                  state.load(std::memory_order_relaxed) == 1;
            if (show_hud) {
                const int hw = DipToPx(148);
                const int hh = DipToPx(106);
                const int margin = DipToPx(10);
                POINT br{std::max(0, cw - hw - margin), std::max(0, ch - hh - margin)};
                ClientToScreen(parent_hwnd, &br);
                SetWindowPos(
                    stats_hwnd, nullptr, br.x, br.y, hw, hh,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                if (hw != last_stats_w || hh != last_stats_h) {
                    HRGN rgn = CreateRoundRectRgn(0, 0, hw + 1, hh + 1, DipToPx(6), DipToPx(6));
                    if (rgn && !SetWindowRgn(stats_hwnd, rgn, TRUE)) {
                        DeleteObject(rgn);
                    }
                    last_stats_w = hw;
                    last_stats_h = hh;
                }
                InvalidateRect(stats_hwnd, nullptr, FALSE);
            } else {
                ShowWindow(stats_hwnd, SW_HIDE);
            }
        }

        // Bottom-center dark translucent drag-and-drop file transfer toast
        if (transfer_hwnd) {
            bool show_tr = false;
            {
                std::lock_guard<std::mutex> lk(transfer_mu);
                if (transfer_state.active) {
                    if (transfer_state.completed &&
                        std::chrono::steady_clock::now() >= transfer_state.hide_after_tp) {
                        transfer_state.active = false;
                    } else {
                        show_tr = true;
                    }
                }
            }
            if (!minimized && show_tr && state.load(std::memory_order_relaxed) == 1) {
                const int tw = DipToPx(340);
                const int th = DipToPx(44);
                const int margin = DipToPx(16);
                POINT pt{std::max(0, (cw - tw) / 2), std::max(0, ch - th - margin)};
                ClientToScreen(parent_hwnd, &pt);
                SetWindowPos(
                    transfer_hwnd, nullptr, pt.x, pt.y, tw, th,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                if (tw != last_transfer_w || th != last_transfer_h) {
                    HRGN rgn = CreateRoundRectRgn(0, 0, tw + 1, th + 1, DipToPx(10), DipToPx(10));
                    if (rgn && !SetWindowRgn(transfer_hwnd, rgn, TRUE)) {
                        DeleteObject(rgn);
                    }
                    last_transfer_w = tw;
                    last_transfer_h = th;
                }
                InvalidateRect(transfer_hwnd, nullptr, FALSE);
            } else {
                ShowWindow(transfer_hwnd, SW_HIDE);
            }
        }
    }

    void RequestRepaint(bool resize) {
        {
            std::lock_guard<std::mutex> lk(rx_mu);
            if (resize) {
                need_resize.store(true, std::memory_order_release);
            }
            need_repaint.store(true, std::memory_order_release);
        }
        rx_cv.notify_one();
    }

    void UpdateVideoRectAndRegion() {
        if (!parent_hwnd || !video_hwnd) return;
        RECT prc{};
        GetClientRect(parent_hwnd, &prc);
        const int top_px = TopBarPx();
        const int w = std::max(1, static_cast<int>(prc.right - prc.left));
        const int h = std::max(1, static_cast<int>(prc.bottom - prc.top) - top_px);
        SetWindowPos(
            video_hwnd, HWND_TOP, 0, top_px, w, h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW);
        SetWindowRgn(video_hwnd, nullptr, TRUE);
        RequestRepaint(true);
        UpdateFloatingOverlays();
    }

    void SetTopInset(int32_t inset_dip) {
        const int32_t clamped = std::max(0, inset_dip);
        if (top_inset_dip == clamped) {
            UpdateFloatingOverlays();
            return;
        }
        top_inset_dip = clamped;
        UpdateVideoRectAndRegion();
    }

    void SetFullscreen(bool enable, bool persist = true) {
        if (!parent_hwnd) return;
        const bool cur = is_fullscreen.load(std::memory_order_relaxed);
        if (cur == enable) return;
        if (enable) {
            saved_style = GetWindowLongW(parent_hwnd, GWL_STYLE);
            saved_ex_style = GetWindowLongW(parent_hwnd, GWL_EXSTYLE);
            saved_placement.length = sizeof(WINDOWPLACEMENT);
            GetWindowPlacement(parent_hwnd, &saved_placement);
            MONITORINFO mi{sizeof(MONITORINFO)};
            HMONITOR mon = MonitorFromWindow(parent_hwnd, MONITOR_DEFAULTTONEAREST);
            if (GetMonitorInfoW(mon, &mi)) {
                if (persist) {
                    g_win_state_mgr.NotifyFullscreen(true);
                }
                SetWindowLongW(
                    parent_hwnd,
                    GWL_STYLE,
                    (saved_style & ~(WS_OVERLAPPEDWINDOW | WS_MAXIMIZE | WS_MINIMIZE)) | WS_POPUP);
                SetWindowPos(
                    parent_hwnd, HWND_TOP,
                    mi.rcMonitor.left, mi.rcMonitor.top,
                    mi.rcMonitor.right - mi.rcMonitor.left,
                    mi.rcMonitor.bottom - mi.rcMonitor.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW);
                is_fullscreen.store(true, std::memory_order_release);
                UpdateVideoRectAndRegion();
            }
        } else {
            if (saved_style != 0) {
                SetWindowLongW(parent_hwnd, GWL_STYLE, saved_style);
                SetWindowLongW(parent_hwnd, GWL_EXSTYLE, saved_ex_style);
                SetWindowPlacement(parent_hwnd, &saved_placement);
                SetWindowPos(
                    parent_hwnd, nullptr, 0, 0, 0, 0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
            }
            is_fullscreen.store(false, std::memory_order_release);
            if (persist) {
                g_win_state_mgr.NotifyFullscreen(false);
            }
            UpdateVideoRectAndRegion();
        }
    }

    void SetStatsHudVisible(bool visible) {
        stats_hud_visible.store(visible, std::memory_order_relaxed);
        UpdateFloatingOverlays();
    }

    void SetLinkInfo(int32_t badge, uint32_t rtt_x10_val) {
        link_badge.store(std::clamp(badge, 0, 3), std::memory_order_relaxed);
        if (rtt_x10_val > 0) {
            ext_rtt_x10.store(rtt_x10_val, std::memory_order_relaxed);
        }
        if (stats_hwnd && stats_hud_visible.load(std::memory_order_relaxed)) {
            PostMessageW(stats_hwnd, kMsgRefreshStats, 0, 0);
        }
    }

    void SetViewOnly(bool enable) {
        view_only.store(enable, std::memory_order_release);
        if (enable) {
            lmb_drag_started = false;
            if (video_hwnd && GetCapture() == video_hwnd) {
                ReleaseCapture();
            }
            ReleaseAllHeld();
            if (mic_enabled.load(std::memory_order_relaxed)) {
                SetAudioConfig(remote_audio_enabled.load(std::memory_order_relaxed), false);
            }
        }
        if (stats_hwnd && stats_hud_visible.load(std::memory_order_relaxed)) {
            PostMessageW(stats_hwnd, kMsgRefreshStats, 0, 0);
        }
    }

    bool SendMicAudioFrame(uint8_t channels, uint32_t seq, const uint8_t* data, uint32_t len) {
        if (!data || len == 0 || len > 16384u) return false;
        uint8_t hdr[10]{};
        hdr[0] = 0x08;
        hdr[1] = static_cast<uint8_t>(((channels & 0x0Fu) << 4) | 0x01u);  // PCM16
        std::memcpy(hdr + 2, &seq, 4);
        std::memcpy(hdr + 6, &len, 4);
        std::lock_guard<std::mutex> lk(send_mu);
        if (!SendPacketRawLocked(hdr, 10)) return false;
        return SendPacketRawLocked(data, static_cast<int>(len));
    }

    void PushAudioStatusJsonLocked(std::string json) {
        if (audio_status_queue.size() >= 8) {
            audio_status_queue.pop_front();
        }
        audio_status_queue.push_back(std::move(json));
    }

    void HandleIncomingAudioDownFrame(const uint8_t* data, size_t len) {
        if (!data || len < 8) return;
        const uint8_t flags_codec = data[0];
        if (flags_codec == 0x80) {
            std::string json(reinterpret_cast<const char*>(data + 8), len - 8);
            const bool no_mic_route = (json.find("\"micRoute\":\"none\"") != std::string::npos);
            const bool audio_off = (json.find("\"audioSupported\":false") != std::string::npos);
            if (!(no_mic_route && audio_off)) {
                host_audio_capable.store(true, std::memory_order_release);
            }
            std::lock_guard<std::mutex> lk(audio_mu);
            PushAudioStatusJsonLocked(std::move(json));
            return;
        }
        if (flags_codec != 0x01 || !remote_audio_enabled.load(std::memory_order_acquire)) return;
        host_audio_capable.store(true, std::memory_order_release);
        const uint8_t channels = std::clamp<uint8_t>(data[1], 1, 2);
        const uint8_t* pcm = data + 8;
        const size_t pcm_bytes = len - 8;
        if (pcm_bytes < 2) return;
        std::lock_guard<std::mutex> lk(audio_mu);
        if (!remote_audio_enabled.load(std::memory_order_acquire) || stop_flag.load(std::memory_order_acquire)) {
            return;
        }
        if (!audio_player) {
            audio_player = std::make_unique<ZbWasapiPcmPlayer>(false);
        }
        if (audio_player) {
            audio_player->PushBytes(channels, pcm, pcm_bytes);
        }
    }

    void SetAudioConfig(bool want_remote_audio, bool want_mic) {
        bool eff_mic = want_mic && !view_only.load(std::memory_order_relaxed);
        const uint64_t conn_ms = connected_tick_ms.load(std::memory_order_acquire);
        if (eff_mic && !host_audio_capable.load(std::memory_order_acquire) &&
            conn_ms > 0 && (GetTickCount64() - conn_ms) > 1500ULL) {
            eff_mic = false;
            std::lock_guard<std::mutex> lk(audio_mu);
            PushAudioStatusJsonLocked(
                "{\"micPermissionDenied\":true,\"error\":\"被控端版本较旧或未启用音频接收，暂不支持麦克风传音\"}");
        }
        remote_audio_enabled.store(want_remote_audio, std::memory_order_release);
        mic_enabled.store(eff_mic, std::memory_order_release);
        std::unique_ptr<ZbWasapiPcmPlayer> old_player;
        std::unique_ptr<ZbWasapiMicCapture> old_mic;
        {
            std::lock_guard<std::mutex> lk(audio_mu);
            if (!want_remote_audio) {
                old_player = std::move(audio_player);
            } else if (audio_player) {
                audio_player->SetMuted(false);
            }
            if (eff_mic && !stop_flag.load(std::memory_order_acquire)) {
                if (mic_capturer && mic_capturer->loop_exited.load(std::memory_order_acquire)) {
                    old_mic = std::move(mic_capturer);
                }
                if (!mic_capturer) {
                    mic_capturer = std::make_unique<ZbWasapiMicCapture>(
                        [this](const uint8_t* pcm, size_t len) {
                            if (stop_flag.load(std::memory_order_acquire) ||
                                !mic_enabled.load(std::memory_order_relaxed) ||
                                !host_audio_capable.load(std::memory_order_acquire) ||
                                view_only.load(std::memory_order_relaxed) ||
                                state.load(std::memory_order_acquire) != 1) {
                                return;
                            }
                            const uint32_t seq = mic_out_seq.fetch_add(1, std::memory_order_relaxed) + 1;
                            SendMicAudioFrame(1, seq, pcm, static_cast<uint32_t>(len));
                        },
                        [this](const std::string& err_msg) {
                            if (stop_flag.load(std::memory_order_acquire)) return;
                            mic_enabled.store(false, std::memory_order_release);
                            {
                                std::lock_guard<std::mutex> lk2(audio_mu);
                                PushAudioStatusJsonLocked(
                                    "{\"micPermissionDenied\":true,\"error\":\"" + err_msg + "\"}");
                            }
                            if (state.load(std::memory_order_acquire) == 1) {
                                SendInput(9, remote_audio_enabled.load(std::memory_order_relaxed) ? 1 : 0, 0);
                            }
                        });
                }
            } else {
                old_mic = std::move(mic_capturer);
            }
        }
        old_player.reset();
        old_mic.reset();
        if (state.load(std::memory_order_acquire) == 1) {
            SendInput(9, want_remote_audio ? 1 : 0, eff_mic ? 1 : 0);
        }
    }

    std::string TakeAudioStatusJson() {
        std::lock_guard<std::mutex> lk(audio_mu);
        if (audio_status_queue.empty()) return {};
        std::string out = std::move(audio_status_queue.front());
        audio_status_queue.pop_front();
        return out;
    }

    /// Displays a crisp native Windows 11 cascading popup menu directly below the "控制中心"
    /// button with ZERO black cutout blocks while 120 FPS video keeps rendering live behind it.
    int32_t OpenNativeControlMenu(
        int32_t cur_w,
        int32_t cur_h,
        int32_t rem_w,
        int32_t rem_h,
        int32_t cur_fps,
        int32_t cur_q,
        bool fill_mode,
        bool super_screen_on,
        bool fullscreen_on,
        bool auto_hide_top_on,
        bool stats_hud_on,
        bool follow_host_res) {
        if (!parent_hwnd) return 0;

        HMENU root = CreatePopupMenu();
        HMENU sub_super = CreatePopupMenu();
        HMENU sub_res = CreatePopupMenu();
        HMENU sub_qual = CreatePopupMenu();
        HMENU sub_scale = CreatePopupMenu();
        HMENU sub_audio = CreatePopupMenu();
        HMENU sub_tools = CreatePopupMenu();

        // 1. 超级屏 (虚拟显示器)
        AppendMenuW(sub_super, MF_STRING | (super_screen_on && cur_w == 2560 && cur_h == 1440 ? MF_CHECKED : 0),
                    501, L"开启 2K 超级屏 (2560 × 1440)");
        AppendMenuW(sub_super, MF_STRING | (super_screen_on && cur_w == 3840 && cur_h == 2160 ? MF_CHECKED : 0),
                    502, L"开启 4K 超级屏 (3840 × 2160)");
        AppendMenuW(sub_super, MF_STRING | (super_screen_on && cur_w == 3440 && cur_h == 1440 ? MF_CHECKED : 0),
                    503, L"开启 2K 带鱼超级屏 (3440 × 1440)");
        AppendMenuW(sub_super, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_super, MF_STRING | (!super_screen_on ? MF_CHECKED : 0),
                    500, L"关闭超级屏（恢复被控物理屏）");

        // 2. 分辨率
        std::wstring follow_lbl = L"跟随被控端 (" + std::to_wstring(rem_w) + L" × " + std::to_wstring(rem_h) + L")";
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && follow_host_res ? MF_CHECKED : 0), 100, follow_lbl.c_str());
        AppendMenuW(sub_res, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && !follow_host_res && cur_w == 1280 ? MF_CHECKED : 0), 101, L"极速高帧 (1280 × 720)");
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && !follow_host_res && cur_w == 1600 ? MF_CHECKED : 0), 102, L"流畅均衡 (1600 × 900)");
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && !follow_host_res && cur_w == 1920 ? MF_CHECKED : 0), 103, L"1080p 清晰 (1920 × 1080)");
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && !follow_host_res && cur_w == 2560 ? MF_CHECKED : 0), 104, L"2K 清晰 (2560 × 1440 · 超物理屏自动开超级屏)");
        AppendMenuW(sub_res, MF_STRING | (!super_screen_on && !follow_host_res && cur_w == 3840 ? MF_CHECKED : 0), 105, L"4K 原生 (3840 × 2160 · 超物理屏自动开超级屏)");

        // 3. 画质与帧率（显示实际目标码率 Mbps，与被控端 quality_to_bitrate_bps 对齐）
        const int32_t eff_w = (!super_screen_on && follow_host_res && rem_w > 0) ? rem_w : cur_w;
        const int32_t eff_h = (!super_screen_on && follow_host_res && rem_h > 0) ? rem_h : cur_h;
        auto calc_mbps = [&](int32_t q) -> int32_t {
            const bool is_4k = (eff_w >= 3840 || eff_h >= 2160);
            const bool is_ultra_fps = (cur_fps >= 200);
            const bool is_high_fps = (cur_fps >= 120);
            int32_t base_mbps = 32;
            if (is_4k && is_high_fps) base_mbps = 110;
            else if (is_4k) base_mbps = 68;
            else if (is_ultra_fps) base_mbps = 65;
            else if (is_high_fps) base_mbps = 50;
            const int32_t scale_pct = (q >= 90) ? 110 : (q >= 80) ? 90 : (q >= 65) ? 65 : 42;
            int32_t mbps = (base_mbps * scale_pct + 50) / 100;
            if (mbps < 8) mbps = 8;
            if (mbps > 120) mbps = 120;
            return mbps;
        };
        const std::wstring q95_lbl = L"原画清晰 (" + std::to_wstring(calc_mbps(95)) + L" Mbps)";
        const std::wstring q85_lbl = L"超清清晰 (" + std::to_wstring(calc_mbps(85)) + L" Mbps)";
        const std::wstring q72_lbl = L"高清均衡 (" + std::to_wstring(calc_mbps(72)) + L" Mbps)";
        const std::wstring q55_lbl = L"流畅省流 (" + std::to_wstring(calc_mbps(55)) + L" Mbps)";
        AppendMenuW(sub_qual, MF_STRING | (cur_q >= 90 ? MF_CHECKED : 0), 201, q95_lbl.c_str());
        AppendMenuW(sub_qual, MF_STRING | (cur_q >= 80 && cur_q < 90 ? MF_CHECKED : 0), 202, q85_lbl.c_str());
        AppendMenuW(sub_qual, MF_STRING | (cur_q >= 65 && cur_q < 80 ? MF_CHECKED : 0), 203, q72_lbl.c_str());
        AppendMenuW(sub_qual, MF_STRING | (cur_q < 65 ? MF_CHECKED : 0), 204, q55_lbl.c_str());
        AppendMenuW(sub_qual, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 240 ? MF_CHECKED : 0), 216, L"240 帧（极限高刷 · 1080p）");
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 144 ? MF_CHECKED : 0), 215, L"144 帧（电竞高刷 · 支持 4K）");
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 120 ? MF_CHECKED : 0), 211, L"120 帧（推荐 · 零抖动）");
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 90 ? MF_CHECKED : 0), 212, L"90 帧");
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 60 ? MF_CHECKED : 0), 213, L"60 帧");
        AppendMenuW(sub_qual, MF_STRING | (cur_fps == 30 ? MF_CHECKED : 0), 214, L"30 帧");

        // 4. 窗口与显示
        const bool vrr_on = vrr_low_latency_on.load(std::memory_order_relaxed);
        AppendMenuW(sub_scale, MF_STRING | (!fill_mode ? MF_CHECKED : 0), 301, L"适应窗口（保持比例，无裁剪）");
        AppendMenuW(sub_scale, MF_STRING | (fill_mode ? MF_CHECKED : 0), 302, L"铺满窗口（消除黑边）");
        AppendMenuW(sub_scale, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_scale, MF_STRING | (vrr_on ? MF_CHECKED : 0), 313, L"VRR / 低延迟直出 (ALLOW_TEARING)");
        AppendMenuW(sub_scale, MF_STRING | (auto_hide_top_on ? MF_CHECKED : 0), 311, L"自动上移隐藏顶部栏");
        AppendMenuW(sub_scale, MF_STRING | (stats_hud_on ? MF_CHECKED : 0), 312, L"显示右下角性能浮窗");

        // 4A. 被控端防窥模式 (V014-B4)
        HMENU sub_privacy = CreatePopupMenu();
        const uint8_t pmode = privacy_mode_state.load(std::memory_order_relaxed);
        const bool is_vo = view_only.load(std::memory_order_relaxed);
        AppendMenuW(sub_privacy, MF_STRING | (pmode == 0 ? MF_CHECKED : 0) | (is_vo ? MF_GRAYED : 0), 800, L"不启用");
        AppendMenuW(sub_privacy, MF_STRING | (pmode == 1 ? MF_CHECKED : 0) | (is_vo ? MF_GRAYED : 0), 801, L"关闭显示屏（熄灭物理屏）");
        AppendMenuW(sub_privacy, MF_STRING | (pmode == 2 ? MF_CHECKED : 0) | (is_vo ? MF_GRAYED : 0), 802, L"隐私屏保（被控端全屏遮罩）");
        AppendMenuW(sub_privacy, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_privacy, MF_STRING | (is_vo ? MF_GRAYED : 0), 803, L"设置隐私屏保...");

        // 4B. 声音与麦克风
        const bool aud_on = remote_audio_enabled.load(std::memory_order_relaxed);
        const bool mic_on = mic_enabled.load(std::memory_order_relaxed);
        AppendMenuW(sub_audio, MF_STRING | (aud_on ? MF_CHECKED : 0), 701, L"接收被控端声音");
        AppendMenuW(sub_audio, MF_STRING | (mic_on ? MF_CHECKED : 0) | (is_vo ? MF_GRAYED : 0),
                    702, L"开启本机麦克风传音");

        // 5. 快捷操作
        AppendMenuW(sub_tools, MF_STRING, 403, L"拉取远端选中文件到本机");
        AppendMenuW(sub_tools, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(sub_tools, MF_STRING, 401, L"发送 Ctrl+Alt+Del (UAC)");
        AppendMenuW(sub_tools, MF_STRING, 402, L"一键释放卡键");

        std::wstring res_title = L"分辨率 (" + std::to_wstring(cur_w) + L"×" + std::to_wstring(cur_h) + L")";
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_super),
                    super_screen_on ? L"超级屏 (虚拟显示器 · 已开启)" : L"超级屏 (虚拟显示器)");
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_res), res_title.c_str());
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_qual), L"画质与帧率");
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_scale), L"窗口与画面");
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_privacy),
                    pmode == 1 ? L"被控端防窥模式（已关闭显示屏）"
                    : (pmode == 2 ? L"被控端防窥模式（隐私屏保中）" : L"被控端防窥模式"));
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_audio), L"声音与麦克风");
        AppendMenuW(root, MF_POPUP, reinterpret_cast<UINT_PTR>(sub_tools), L"快捷操作");
        AppendMenuW(root, MF_SEPARATOR, 0, nullptr);
        AppendMenuW(
            root,
            MF_STRING | (view_only.load(std::memory_order_relaxed) ? MF_CHECKED : 0),
            404,
            L"纯观看模式（禁止键鼠操作）");
        AppendMenuW(root, MF_STRING, 310, fullscreen_on ? L"退出全屏" : L"进入全屏");
        AppendMenuW(root, MF_STRING, 600, L"退出远控");

        RECT prc{};
        GetClientRect(parent_hwnd, &prc);
        POINT pt{};
        pt.x = std::max<LONG>(10, prc.right - DipToPx(12));
        pt.y = top_inset_dip == 0 ? DipToPx(38) : TopBarPx();
        ClientToScreen(parent_hwnd, &pt);

        SetForegroundWindow(parent_hwnd);
        int32_t cmd = static_cast<int32_t>(TrackPopupMenuEx(
            root,
            TPM_RIGHTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x, pt.y, parent_hwnd, nullptr));

        DestroyMenu(root);
        if (video_hwnd && cmd != 600) {
            SetFocus(video_hwnd);
        }
        return cmd;
    }

    void ComputeNormCursor(int client_x, int client_y, int32_t& out_u16_x, int32_t& out_u16_y) const {
        RECT rc{};
        GetClientRect(video_hwnd, &rc);
        const double vw = std::max(1.0, static_cast<double>(rc.right - rc.left));
        const double vh = std::max(1.0, static_cast<double>(rc.bottom - rc.top));
        double nx = 0.0;
        double ny = 0.0;
        if (fill_viewport.load(std::memory_order_relaxed)) {
            nx = std::clamp(client_x / vw, 0.0, 1.0);
            ny = std::clamp(client_y / vh, 0.0, 1.0);
        } else {
            const double sw = std::max(1.0, static_cast<double>(remote_w.load(std::memory_order_relaxed)));
            const double sh = std::max(1.0, static_cast<double>(remote_h.load(std::memory_order_relaxed)));
            const double scale = std::min(vw / sw, vh / sh);
            const double dw = std::max(1.0, sw * scale);
            const double dh = std::max(1.0, sh * scale);
            const double ox = (vw - dw) * 0.5;
            const double oy = (vh - dh) * 0.5;
            nx = std::clamp((client_x - ox) / dw, 0.0, 1.0);
            ny = std::clamp((client_y - oy) / dh, 0.0, 1.0);
        }
        out_u16_x = std::clamp(static_cast<int32_t>(std::lround(nx * 65535.0)), 0, 65535);
        out_u16_y = std::clamp(static_cast<int32_t>(std::lround(ny * 65535.0)), 0, 65535);
    }

    bool SendPacketRawLocked(const uint8_t* buf, int len) {
        if (sock == INVALID_SOCKET) return false;
        int off = 0;
        while (off < len) {
            int n = ::send(sock, reinterpret_cast<const char*>(buf + off), len - off, 0);
            if (n <= 0) return false;
            off += n;
        }
        return true;
    }

    void InputWorkerLoop() {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        while (!stop_flag.load(std::memory_order_acquire)) {
            std::vector<PendingInputPkt> batch;
            {
                std::unique_lock<std::mutex> lk(input_q_mu);
                input_q_cv.wait(lk, [this]() {
                    return stop_flag.load(std::memory_order_acquire) ||
                           has_pending_move || !input_queue.empty();
                });
                if (stop_flag.load(std::memory_order_acquire)) break;
                // Strictly preserve FIFO order: pre-click/pre-release moves were already flushed
                // into `input_queue` ahead of button/key events, so any remaining `has_pending_move`
                // occurred AFTER queued events and MUST be dispatched AFTER them!
                while (!input_queue.empty()) {
                    batch.push_back(input_queue.front());
                    input_queue.pop_front();
                }
                if (has_pending_move) {
                    batch.push_back(PendingInputPkt{1, pending_move_x, pending_move_y});
                    has_pending_move = false;
                }
            }
            if (!batch.empty()) {
                std::vector<uint8_t> wire(batch.size() * 10);
                for (size_t i = 0; i < batch.size(); ++i) {
                    uint8_t* p = wire.data() + i * 10;
                    p[0] = 0x03;
                    p[1] = batch[i].kind;
                    std::memcpy(p + 2, &batch[i].a, 4);
                    std::memcpy(p + 6, &batch[i].b, 4);
                }
                std::lock_guard<std::mutex> lk(send_mu);
                SendPacketRawLocked(wire.data(), static_cast<int>(wire.size()));
            }
        }
    }

    void SendInput(uint8_t kind, int32_t a, int32_t b) {
        if (kind == 5 && b >= 15) {
            init_fps = std::clamp(b, 15, 240);
        } else if (kind == 8 && (b & 0xFFFF) >= 15) {
            init_fps = std::clamp(b & 0xFFFF, 15, 240);
        } else if (kind == 13) {
            privacy_mode_state.store(static_cast<uint8_t>(a & 0xFF), std::memory_order_relaxed);
            privacy_style_state.store(static_cast<uint8_t>((a >> 8) & 0xFF), std::memory_order_relaxed);
        }
        {
            std::lock_guard<std::mutex> lk(input_q_mu);
            if (kind == 1) {
                // Coalesce rapid mouse moves to only the freshest coordinate (zero move backlog!)
                has_pending_move = true;
                pending_move_x = a;
                pending_move_y = b;
            } else {
                // Flush any pending mouse move BEFORE button/wheel/key so click lands at exact spot!
                if (has_pending_move) {
                    input_queue.push_back(PendingInputPkt{1, pending_move_x, pending_move_y});
                    has_pending_move = false;
                }
                input_queue.push_back(PendingInputPkt{kind, a, b});
            }
        }
        input_q_cv.notify_one();
    }

    void SendMouseMoveFromPoint(int x, int y, bool immediate) {
        if (state.load(std::memory_order_relaxed) != 1) return;
        int32_t ux = 0, uy = 0;
        ComputeNormCursor(x, y, ux, uy);
        // Never drop trailing resting cursor positions over cascading submenus! InputWorkerLoop
        // coalesces bursts losslessly via `has_pending_move`, so only skip exact duplicate coords.
        if (!immediate && ux == last_sent_ux && uy == last_sent_uy) return;
        last_sent_ux = ux;
        last_sent_uy = uy;
        SendInput(1, ux, uy);
    }

    void ReleaseAllHeld() {
        std::vector<uint16_t> keys;
        std::vector<int32_t> btns;
        {
            std::lock_guard<std::mutex> lk(held_input_mu);
            keys.assign(pressed_keys.begin(), pressed_keys.end());
            btns.assign(pressed_btns.begin(), pressed_btns.end());
            pressed_keys.clear();
            pressed_btns.clear();
        }
        // Enqueue via non-blocking input_worker so WM_KILLFOCUS on the UI thread NEVER stalls on send_mu.
        for (uint16_t k : keys) {
            SendInput(4, static_cast<int32_t>(k), 0);
        }
        for (int32_t btn : btns) {
            SendInput(2, btn, 0);
        }
    }

    static LRESULT CALLBACK VideoWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto* self = reinterpret_cast<ZbWinNativeViewer*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (!self) return DefWindowProcW(hwnd, msg, wp, lp);

        switch (msg) {
            case WM_ERASEBKGND:
                return 1;
            case WM_PAINT: {
                PAINTSTRUCT ps{};
                BeginPaint(hwnd, &ps);
                EndPaint(hwnd, &ps);
                self->RequestRepaint(false);
                return 0;
            }
            case WM_MOUSEACTIVATE:
                SetFocus(hwnd);
                return MA_ACTIVATE;
            case WM_SETCURSOR:
                if (LOWORD(lp) == HTCLIENT) {
                    SetCursor(LoadCursorW(nullptr, MAKEINTRESOURCEW(32512)));
                    return TRUE;
                }
                break;
            case WM_MOUSEMOVE: {
                const int mx = GET_X_LPARAM(lp);
                const int my = GET_Y_LPARAM(lp);
                if (self->top_inset_dip == 0 && my <= self->DipToPx(6)) {
                    self->top_edge_hovered.store(true, std::memory_order_relaxed);
                }
                if (self->view_only.load(std::memory_order_relaxed)) {
                    return 0;
                }
                self->SendMouseMoveFromPoint(mx, my, false);
                return 0;
            }
            case WM_LBUTTONDOWN:
            case WM_RBUTTONDOWN:
            case WM_MBUTTONDOWN:
            case WM_XBUTTONDOWN: {
                self->user_clicked_video.store(true, std::memory_order_relaxed);
                SetFocus(hwnd);
                if (self->view_only.load(std::memory_order_relaxed)) {
                    return 0;
                }
                SetCapture(hwnd);
                int32_t btn = 0;
                if (msg == WM_LBUTTONDOWN) btn = 0;
                else if (msg == WM_RBUTTONDOWN) btn = 1;
                else if (msg == WM_MBUTTONDOWN) btn = 2;
                else btn = (GET_XBUTTON_WPARAM(wp) == XBUTTON1) ? 3 : 4;
                if (msg == WM_LBUTTONDOWN) {
                    self->lmb_drag_started = true;
                    self->lmb_down_pt = POINT{GET_X_LPARAM(lp), GET_Y_LPARAM(lp)};
                }
                self->SendMouseMoveFromPoint(GET_X_LPARAM(lp), GET_Y_LPARAM(lp), true);
                {
                    std::lock_guard<std::mutex> lk(self->held_input_mu);
                    self->pressed_btns.insert(btn);
                }
                self->SendInput(2, btn, 1);
                return (msg == WM_XBUTTONDOWN) ? TRUE : 0;
            }
            case WM_LBUTTONUP:
            case WM_RBUTTONUP:
            case WM_MBUTTONUP:
            case WM_XBUTTONUP: {
                if (self->view_only.load(std::memory_order_relaxed)) {
                    self->lmb_drag_started = false;
                    if (GetCapture() == hwnd) {
                        ReleaseCapture();
                    }
                    return (msg == WM_XBUTTONUP) ? TRUE : 0;
                }
                int32_t btn = 0;
                if (msg == WM_LBUTTONUP) btn = 0;
                else if (msg == WM_RBUTTONUP) btn = 1;
                else if (msg == WM_MBUTTONUP) btn = 2;
                else btn = (GET_XBUTTON_WPARAM(wp) == XBUTTON1) ? 3 : 4;
                const int ux = GET_X_LPARAM(lp);
                const int uy = GET_Y_LPARAM(lp);
                bool trigger_pull = false;
                if (msg == WM_LBUTTONUP && self->lmb_drag_started) {
                    self->lmb_drag_started = false;
                    RECT vrc{};
                    GetClientRect(hwnd, &vrc);
                    const int vw = vrc.right - vrc.left;
                    const int vh = vrc.bottom - vrc.top;
                    const int dx = ux - self->lmb_down_pt.x;
                    const int dy = uy - self->lmb_down_pt.y;
                    const bool dropped_outside = (ux < -8 || uy < -8 || ux > vw + 8 || uy > vh + 8);
                    if (dropped_outside && (dx * dx + dy * dy) >= 24 * 24) {
                        trigger_pull = true;
                    }
                }
                if (trigger_pull) {
                    // Cancel remote Explorer/Finder drag BEFORE releasing LMB so the remote file
                    // is never moved/dropped on the remote desktop and remains selected for pull!
                    self->SendInput(4, 0x29, 1);
                    self->SendInput(4, 0x29, 0);
                } else {
                    self->SendMouseMoveFromPoint(ux, uy, true);
                }
                bool should_release_capture = false;
                {
                    std::lock_guard<std::mutex> lk(self->held_input_mu);
                    self->pressed_btns.erase(btn);
                    should_release_capture = self->pressed_btns.empty();
                }
                if (should_release_capture && GetCapture() == hwnd) {
                    ReleaseCapture();
                }
                self->SendInput(2, btn, 0);
                if (trigger_pull) {
                    self->RequestPullFromRemote(true);
                }
                return (msg == WM_XBUTTONUP) ? TRUE : 0;
            }
            case WM_CAPTURECHANGED: {
                if (reinterpret_cast<HWND>(lp) != hwnd) {
                    self->lmb_drag_started = false;
                    std::vector<int32_t> btns;
                    {
                        std::lock_guard<std::mutex> lk(self->held_input_mu);
                        btns.assign(self->pressed_btns.begin(), self->pressed_btns.end());
                        self->pressed_btns.clear();
                    }
                    for (int32_t b : btns) {
                        self->SendInput(2, b, 0);
                    }
                }
                return 0;
            }
            case WM_GETDLGCODE:
                return DLGC_WANTALLKEYS;
            case WM_CHAR:
            case WM_SYSCHAR:
            case WM_DEADCHAR:
            case WM_SYSDEADCHAR:
                return 0;
            case WM_MOUSEWHEEL: {
                if (self->view_only.load(std::memory_order_relaxed)) return 0;
                const int32_t delta = GET_WHEEL_DELTA_WPARAM(wp);
                const int32_t steps = (delta > 0) ? std::max(1, delta / 120) : std::min(-1, delta / 120);
                self->SendInput(3, 0, steps);
                return 0;
            }
            case WM_MOUSEHWHEEL: {
                if (self->view_only.load(std::memory_order_relaxed)) return 0;
                const int32_t delta = GET_WHEEL_DELTA_WPARAM(wp);
                const int32_t steps = (delta > 0) ? std::max(1, delta / 120) : std::min(-1, delta / 120);
                self->SendInput(3, steps, 0);
                return 0;
            }
            case WM_KEYDOWN:
            case WM_SYSKEYDOWN: {
                if (self->view_only.load(std::memory_order_relaxed)) return 0;
                const uint16_t hid = WinVkToHid(wp, lp);
                if (hid != 0) {
                    {
                        std::lock_guard<std::mutex> lk(self->held_input_mu);
                        self->pressed_keys.insert(hid);
                    }
                    self->SendInput(4, hid, 1);
                    return 0;
                }
                break;
            }
            case WM_KEYUP:
            case WM_SYSKEYUP: {
                if (self->view_only.load(std::memory_order_relaxed)) return 0;
                const uint16_t hid = WinVkToHid(wp, lp);
                if (hid != 0) {
                    {
                        std::lock_guard<std::mutex> lk(self->held_input_mu);
                        self->pressed_keys.erase(hid);
                    }
                    self->SendInput(4, hid, 0);
                    return 0;
                }
                break;
            }
            case WM_KILLFOCUS:
                self->lmb_drag_started = false;
                self->ReleaseAllHeld();
                return 0;
            case WM_DROPFILES:
                if (self->view_only.load(std::memory_order_relaxed)) {
                    DragFinish(reinterpret_cast<HDROP>(wp));
                    return 0;
                }
                self->HandleDropFilesMessage(reinterpret_cast<HDROP>(wp));
                return 0;
            default:
                break;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    static LRESULT CALLBACK TransferHudWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto* self = reinterpret_cast<ZbWinNativeViewer*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (!self) return DefWindowProcW(hwnd, msg, wp, lp);
        switch (msg) {
            case WM_ERASEBKGND:
                return 1;
            case kMsgRefreshTransfer:
                self->UpdateFloatingOverlays();
                return 0;
            case WM_PAINT: {
                PAINTSTRUCT ps{};
                HDC hdc = BeginPaint(hwnd, &ps);
                RECT rc{};
                GetClientRect(hwnd, &rc);
                HBRUSH bg = CreateSolidBrush(RGB(22, 29, 41));
                FillRect(hdc, &rc, bg);
                DeleteObject(bg);

                std::wstring line;
                double pct = 0.0;
                bool done = false;
                bool ok = true;
                {
                    std::lock_guard<std::mutex> lk(self->transfer_mu);
                    done = self->transfer_state.completed;
                    ok = self->transfer_state.ok;
                    if (self->transfer_state.total_bytes > 0) {
                        pct = std::clamp(
                            static_cast<double>(self->transfer_state.sent_bytes) /
                                static_cast<double>(self->transfer_state.total_bytes),
                            0.0, 1.0);
                    } else if (done && ok) {
                        pct = 1.0;
                    }
                    if (!done) {
                        line = (self->transfer_state.is_upload ? L"正在传输 " : L"正在拉取 ") +
                               Utf8ToWide(self->transfer_state.name_utf8) +
                               L"  " + std::to_wstring(static_cast<int>(std::lround(pct * 100.0))) + L"%";
                    } else if (ok) {
                        std::string dst = self->transfer_state.saved_path_utf8.empty()
                            ? self->transfer_state.name_utf8
                            : self->transfer_state.saved_path_utf8;
                        line = (self->transfer_state.is_upload ? L"✓ 已保存至远端：" : L"✓ 已保存至本机：") +
                               Utf8ToWide(dst);
                    } else {
                        line = L"✕ " + Utf8ToWide(self->transfer_state.error_utf8);
                    }
                }

                const int font_h = -self->DipToPx(12);
                HFONT font = CreateFontW(
                    font_h, 0, 0, 0, FW_SEMIBOLD, FALSE, FALSE, FALSE,
                    DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY, DEFAULT_PITCH | FF_SWISS, L"Microsoft YaHei UI");
                HGDIOBJ old_font = SelectObject(hdc, font);
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, !done ? RGB(236, 242, 248) : (ok ? RGB(134, 239, 172) : RGB(252, 165, 165)));
                RECT trc = rc;
                const int pad = self->DipToPx(12);
                trc.left += pad;
                trc.right -= pad;
                trc.top += self->DipToPx(7);
                trc.bottom = rc.bottom - self->DipToPx(12);
                DrawTextW(hdc, line.c_str(), -1, &trc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(hdc, old_font);
                DeleteObject(font);

                // Slim bottom progress bar
                RECT bar_bg{pad, rc.bottom - self->DipToPx(8), rc.right - pad, rc.bottom - self->DipToPx(5)};
                HBRUSH br_track = CreateSolidBrush(RGB(51, 65, 85));
                FillRect(hdc, &bar_bg, br_track);
                DeleteObject(br_track);
                RECT bar_fg = bar_bg;
                bar_fg.right = bar_bg.left + static_cast<LONG>(std::lround((bar_bg.right - bar_bg.left) * pct));
                HBRUSH br_fill = CreateSolidBrush(!done ? RGB(37, 99, 235) : (ok ? RGB(34, 197, 94) : RGB(239, 68, 68)));
                FillRect(hdc, &bar_fg, br_fill);
                DeleteObject(br_fill);

                EndPaint(hwnd, &ps);
                return 0;
            }
            default:
                break;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    static LRESULT CALLBACK StatsHudWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto* self = reinterpret_cast<ZbWinNativeViewer*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (!self) return DefWindowProcW(hwnd, msg, wp, lp);
        switch (msg) {
            case WM_ERASEBKGND:
                return 1;
            case kMsgRefreshStats:
                InvalidateRect(hwnd, nullptr, FALSE);
                return 0;
            case WM_PAINT: {
                PAINTSTRUCT ps{};
                HDC hdc = BeginPaint(hwnd, &ps);
                RECT rc{};
                GetClientRect(hwnd, &rc);
                HBRUSH bg = CreateSolidBrush(RGB(30, 35, 44));
                FillRect(hdc, &rc, bg);
                DeleteObject(bg);

                const auto elapsed_s = std::chrono::duration_cast<std::chrono::seconds>(
                    std::chrono::steady_clock::now() - self->session_start_tp).count();
                const int hh = static_cast<int>((elapsed_s / 3600) % 100);
                const int mm = static_cast<int>((elapsed_s / 60) % 60);
                const int ss = static_cast<int>(elapsed_s % 60);
                const double fps = self->fps_x10.load(std::memory_order_relaxed) / 10.0;
                const double mbps = self->bitrate_kbps.load(std::memory_order_relaxed) / 1000.0;
                const uint32_t ext_rtt = self->ext_rtt_x10.load(std::memory_order_relaxed);
                const double rtt = (ext_rtt > 0 ? ext_rtt : self->rtt_x10.load(std::memory_order_relaxed)) / 10.0;
                const double dec = self->decode_ms_x10.load(std::memory_order_relaxed) / 10.0;
                const uint32_t rh = self->remote_h.load(std::memory_order_relaxed);
                const uint32_t dm = self->decode_mode.load(std::memory_order_relaxed);
                const int32_t badge = self->link_badge.load(std::memory_order_relaxed);
                const bool vo = self->view_only.load(std::memory_order_relaxed);
                const wchar_t* badge_str = L"LAN 直连";
                if (badge == 1) badge_str = L"IPv6 P2P";
                else if (badge == 2) badge_str = L"NAT 打洞 P2P";
                else if (badge == 3) badge_str = L"Relay 兜底";

                wchar_t lines[256]{};
                swprintf_s(
                    lines,
                    L"%02d:%02d:%02d%s\n%s\n%.0f fps\n%.1f Mbps\n%.1f ms / %.1fms\n%uP · %s",
                    hh, mm, ss,
                    vo ? L" · 纯观看" : L"",
                    badge_str,
                    fps, mbps, rtt, dec,
                    rh > 0 ? rh : 1080u,
                    dm == 1 ? L"D3D11VA" : L"GPU");

                const int font_h = -self->DipToPx(11);
                HFONT font = CreateFontW(
                    font_h, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE,
                    DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY, FIXED_PITCH | FF_MODERN, L"Consolas");
                HGDIOBJ old_font = SelectObject(hdc, font);
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, RGB(236, 242, 248));
                RECT trc = rc;
                const int pad = self->DipToPx(7);
                trc.left += pad;
                trc.top += pad - 1;
                trc.right -= pad;
                trc.bottom -= pad;
                DrawTextW(hdc, lines, -1, &trc, DT_LEFT | DT_TOP | DT_NOPREFIX);
                SelectObject(hdc, old_font);
                DeleteObject(font);
                EndPaint(hwnd, &ps);
                return 0;
            }
            default:
                break;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    static LRESULT CALLBACK ParentSubclassProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        auto* self = reinterpret_cast<ZbWinNativeViewer*>(GetPropW(hwnd, kParentProp));
        if (self && msg == WM_DROPFILES) {
            if (self->view_only.load(std::memory_order_relaxed)) {
                DragFinish(reinterpret_cast<HDROP>(wp));
                return 0;
            }
            self->HandleDropFilesMessage(reinterpret_cast<HDROP>(wp));
            return 0;
        }
        WNDPROC orig = self ? self->orig_parent_proc : nullptr;
        LRESULT res = orig ? CallWindowProcW(orig, hwnd, msg, wp, lp) : DefWindowProcW(hwnd, msg, wp, lp);
        if (self) {
            if (msg == WM_SIZE || msg == WM_DPICHANGED || msg == WM_EXITSIZEMOVE) {
                self->UpdateVideoRectAndRegion();
            } else if (msg == WM_MOVE) {
                self->UpdateFloatingOverlays();
            } else if (msg == WM_ACTIVATE && LOWORD(wp) == WA_INACTIVE) {
                self->ReleaseAllHeld();
            }
        }
        return res;
    }

    bool AttachToParentWindow() {
        for (int attempt = 0; attempt < 20 && !parent_hwnd; ++attempt) {
            parent_hwnd = FindCurrentProcessMainHwnd();
            if (!parent_hwnd) Sleep(25);
        }
        if (!parent_hwnd) return false;

        WNDCLASSEXW wc{};
        wc.cbSize = sizeof(wc);
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = VideoWndProc;
        wc.hInstance = GetModuleHandleW(nullptr);
        wc.hCursor = LoadCursorW(nullptr, MAKEINTRESOURCEW(32512));
        wc.hbrBackground = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
        wc.lpszClassName = kVideoWndClass;
        RegisterClassExW(&wc);

        WNDCLASSEXW swc{};
        swc.cbSize = sizeof(swc);
        swc.style = CS_HREDRAW | CS_VREDRAW;
        swc.lpfnWndProc = StatsHudWndProc;
        swc.hInstance = GetModuleHandleW(nullptr);
        swc.lpszClassName = kStatsHudClass;
        RegisterClassExW(&swc);

        WNDCLASSEXW twc{};
        twc.cbSize = sizeof(twc);
        twc.style = CS_HREDRAW | CS_VREDRAW;
        twc.lpfnWndProc = TransferHudWndProc;
        twc.hInstance = GetModuleHandleW(nullptr);
        twc.lpszClassName = kTransferHudClass;
        RegisterClassExW(&twc);

        RECT prc{};
        GetClientRect(parent_hwnd, &prc);
        const int top_px = TopBarPx();
        const int w = std::max(1, static_cast<int>(prc.right - prc.left));
        const int h = std::max(1, static_cast<int>(prc.bottom - prc.top) - top_px);

        video_hwnd = CreateWindowExW(
            0, kVideoWndClass, L"",
            WS_CHILD | WS_CLIPSIBLINGS,
            0, top_px, w, h,
            parent_hwnd, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (!video_hwnd) return false;
        // Disable local Windows IME on the remote desktop canvas so Chinese/Japanese IME NEVER
        // turns letter/space/enter keys into VK_PROCESSKEY (0xE5); remote host handles IME natively.
        ImmAssociateContext(video_hwnd, nullptr);

        stats_hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            kStatsHudClass, L"",
            WS_POPUP,
            0, 0, 122, 106,
            parent_hwnd, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (stats_hwnd) {
            SetWindowLongPtrW(stats_hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
            SetLayeredWindowAttributes(stats_hwnd, 0, 198, LWA_ALPHA);
        }

        transfer_hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            kTransferHudClass, L"",
            WS_POPUP,
            0, 0, 340, 44,
            parent_hwnd, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (transfer_hwnd) {
            SetWindowLongPtrW(transfer_hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
            SetLayeredWindowAttributes(transfer_hwnd, 0, 232, LWA_ALPHA);
        }

        EnumChildWindows(parent_hwnd, EnsureChildClipSiblingsProc, 0);
        SetWindowLongPtrW(video_hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(this));
        SetPropW(parent_hwnd, kParentProp, this);
        orig_parent_proc = reinterpret_cast<WNDPROC>(
            SetWindowLongPtrW(parent_hwnd, GWLP_WNDPROC, reinterpret_cast<LONG_PTR>(ParentSubclassProc)));
        EnableUipiDragDrop(parent_hwnd);
        EnableUipiDragDrop(video_hwnd);
        return true;
    }

    void ShowVideoChild() {
        if (!video_hwnd) return;
        session_start_tp = std::chrono::steady_clock::now();
        UpdateVideoRectAndRegion();
        ShowWindow(video_hwnd, SW_SHOWNOACTIVATE);
        SetFocus(video_hwnd);
    }

    void DetachFromParentWindow() {
        if (is_fullscreen.load(std::memory_order_relaxed)) {
            // Do NOT overwrite saved fullscreen preference during shutdown teardown!
            SetFullscreen(false, false);
        }
        if (parent_hwnd && orig_parent_proc) {
            if (GetWindowLongPtrW(parent_hwnd, GWLP_WNDPROC) == reinterpret_cast<LONG_PTR>(ParentSubclassProc)) {
                SetWindowLongPtrW(parent_hwnd, GWLP_WNDPROC, reinterpret_cast<LONG_PTR>(orig_parent_proc));
            }
            RemovePropW(parent_hwnd, kParentProp);
            orig_parent_proc = nullptr;
        }
        if (transfer_hwnd) {
            SetWindowLongPtrW(transfer_hwnd, GWLP_USERDATA, 0);
            DestroyWindow(transfer_hwnd);
            transfer_hwnd = nullptr;
        }
        if (stats_hwnd) {
            SetWindowLongPtrW(stats_hwnd, GWLP_USERDATA, 0);
            DestroyWindow(stats_hwnd);
            stats_hwnd = nullptr;
        }
        if (video_hwnd) {
            SetWindowLongPtrW(video_hwnd, GWLP_USERDATA, 0);
            DestroyWindow(video_hwnd);
            video_hwnd = nullptr;
        }
    }

    // --- D3D11 + DXGI SwapChain + D3D11VA Hardware H.264 Decoder (Worker Thread) ---

    bool InitD3DAndSwapChain() {
        UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
        D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0;
        if (FAILED(D3D11CreateDevice(
                nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags,
                levels, 2, D3D11_SDK_VERSION, &device, &fl, &ctx))) {
            return false;
        }
        ComPtr<ID3D10Multithread> mt;
        if (SUCCEEDED(device.As(&mt))) {
            mt->SetMultithreadProtected(TRUE);
        }
        if (FAILED(device.As(&video_dev)) || FAILED(ctx.As(&video_ctx))) return false;

        ComPtr<IDXGIDevice> dxgi_dev;
        ComPtr<IDXGIAdapter> adapter;
        ComPtr<IDXGIFactory2> factory2;
        if (FAILED(device.As(&dxgi_dev)) ||
            FAILED(dxgi_dev->GetAdapter(&adapter)) ||
            FAILED(adapter->GetParent(IID_PPV_ARGS(&factory2)))) {
            return false;
        }

        ComPtr<IDXGIFactory5> factory5;
        if (SUCCEEDED(factory2.As(&factory5))) {
            BOOL tearing = FALSE;
            if (SUCCEEDED(factory5->CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING, &tearing, sizeof(tearing)))) {
                allow_tearing = (tearing == TRUE);
            }
        }

        RECT rc{};
        GetClientRect(video_hwnd, &rc);
        sc_w = std::max<uint32_t>(2, static_cast<uint32_t>(rc.right - rc.left));
        sc_h = std::max<uint32_t>(2, static_cast<uint32_t>(rc.bottom - rc.top));

        DXGI_SWAP_CHAIN_DESC1 scd{};
        scd.Width = sc_w;
        scd.Height = sc_h;
        scd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        scd.SampleDesc.Count = 1;
        scd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        // Triple-buffered FLIP_DISCARD unlocks >60 FPS (100/120/144 FPS) even on 60Hz DWM without
        // blocking Present(0, ...) while always presenting the freshest frame!
        scd.BufferCount = 3;
        scd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
        scd.Scaling = DXGI_SCALING_STRETCH;
        scd.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
        scd.Flags = (allow_tearing ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0) |
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
        frame_latency_waitable = true;

        if (FAILED(factory2->CreateSwapChainForHwnd(
                device.Get(), video_hwnd, &scd, nullptr, nullptr, &swap_chain))) {
            frame_latency_waitable = false;
            scd.Flags = allow_tearing ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0;
            if (FAILED(factory2->CreateSwapChainForHwnd(
                    device.Get(), video_hwnd, &scd, nullptr, nullptr, &swap_chain))) {
                scd.Flags = 0;
                allow_tearing = false;
                if (FAILED(factory2->CreateSwapChainForHwnd(
                        device.Get(), video_hwnd, &scd, nullptr, nullptr, &swap_chain))) {
                    return false;
                }
            }
        }
        factory2->MakeWindowAssociation(video_hwnd, DXGI_MWA_NO_ALT_ENTER);

        ComPtr<IDXGISwapChain2> sc2;
        if (SUCCEEDED(swap_chain.As(&sc2))) {
            // MaximumFrameLatency = 1 per AGENTS.md §1.3.2 & §4.2 (zero present queue lag).
            sc2->SetMaximumFrameLatency(1);
            if (frame_latency_waitable) {
                frame_latency_event = sc2->GetFrameLatencyWaitableObject();
            }
        }

        if (SUCCEEDED(MFCreateDXGIDeviceManager(&reset_token, &dxgi_mgr))) {
            dxgi_mgr->ResetDevice(device.Get(), reset_token);
        }
        return true;
    }

    bool EnsureVideoProcessor(uint32_t src_w, uint32_t src_h) {
        if (vp && vp_enum && sc_out_view && vp_src_w == src_w && vp_src_h == src_h) {
            return true;
        }
        sc_out_view.Reset();
        vp.Reset();
        vp_enum.Reset();

        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = src_w;
        desc.InputHeight = src_h;
        desc.OutputWidth = sc_w;
        desc.OutputHeight = sc_h;
        desc.Usage = D3D11_VIDEO_USAGE_OPTIMAL_QUALITY;
        if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) {
            desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
            if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) return false;
        }
        if (FAILED(video_dev->CreateVideoProcessor(vp_enum.Get(), 0, &vp))) return false;

        D3D11_VIDEO_COLOR bg{};
        bg.RGBA = {0.0f, 0.0f, 0.0f, 1.0f};
        video_ctx->VideoProcessorSetOutputBackgroundColor(vp.Get(), FALSE, &bg);

        ComPtr<ID3D11Texture2D> backbuf;
        if (FAILED(swap_chain->GetBuffer(0, IID_PPV_ARGS(&backbuf)))) return false;
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ovd{};
        ovd.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        ovd.Texture2D.MipSlice = 0;
        if (FAILED(video_dev->CreateVideoProcessorOutputView(
                backbuf.Get(), vp_enum.Get(), &ovd, &sc_out_view))) {
            return false;
        }

        vp_src_w = src_w;
        vp_src_h = src_h;
        return true;
    }

    void ResizeSwapChainIfNeeded() {
        if (!need_resize.exchange(false, std::memory_order_acq_rel)) return;
        if (!video_hwnd || !swap_chain) return;
        RECT rc{};
        GetClientRect(video_hwnd, &rc);
        uint32_t nw = std::max<uint32_t>(2, static_cast<uint32_t>(rc.right - rc.left));
        uint32_t nh = std::max<uint32_t>(2, static_cast<uint32_t>(rc.bottom - rc.top));
        if (nw == sc_w && nh == sc_h) return;

        sc_out_view.Reset();
        vp.Reset();
        vp_enum.Reset();
        vp_src_w = 0;
        vp_src_h = 0;
        ctx->Flush();

        UINT flags = (allow_tearing ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0) |
                     (frame_latency_waitable ? DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT : 0);
        if (FAILED(swap_chain->ResizeBuffers(3, nw, nh, DXGI_FORMAT_B8G8R8A8_UNORM, flags))) {
            allow_tearing = false;
            UINT fallback_flags =
                frame_latency_waitable ? DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT : 0;
            swap_chain->ResizeBuffers(3, nw, nh, DXGI_FORMAT_B8G8R8A8_UNORM, fallback_flags);
        }
        sc_w = nw;
        sc_h = nh;
    }

    bool InitHardwareDecoder(uint32_t init_w_hint, uint32_t init_h_hint, uint32_t init_fps_hint) {
        if (FAILED(CoCreateInstance(
                CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                IID_PPV_ARGS(&dec_mft)))) {
            return false;
        }
        ComPtr<IMFAttributes> attrs;
        if (SUCCEEDED(dec_mft->GetAttributes(&attrs))) {
            // Set BOTH MF_LOW_LATENCY and CODECAPI_AVLowLatencyMode so MFT flushes 0-delay output!
            attrs->SetUINT32(MF_LOW_LATENCY, TRUE);
            attrs->SetUINT32(CODECAPI_AVLowLatencyMode, TRUE);
            UINT32 d3d11_aware = 0;
            if (dxgi_mgr &&
                SUCCEEDED(attrs->GetUINT32(MF_SA_D3D11_AWARE, &d3d11_aware)) &&
                d3d11_aware != 0) {
                HRESULT hr_mgr = dec_mft->ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    reinterpret_cast<ULONG_PTR>(dxgi_mgr.Get()));
                dxva_active = SUCCEEDED(hr_mgr);
            }
        }
        ComPtr<ICodecAPI> dec_api;
        if (SUCCEEDED(dec_mft.As(&dec_api))) {
            VARIANT v{};
            v.vt = VT_BOOL;
            v.boolVal = VARIANT_TRUE;
            dec_api->SetValue(&CODECAPI_AVLowLatencyMode, &v);
        }

        ComPtr<IMFMediaType> in_type;
        if (FAILED(MFCreateMediaType(&in_type))) return false;
        in_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        in_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        in_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        if (init_w_hint > 0 && init_h_hint > 0) {
            MFSetAttributeSize(in_type.Get(), MF_MT_FRAME_SIZE, init_w_hint, init_h_hint);
            dec_w = init_w_hint;
            dec_h = init_h_hint;
            dec_coded_w = init_w_hint;
            dec_coded_h = init_h_hint;
            dec_stride = init_w_hint;
        }
        MFSetAttributeRatio(in_type.Get(), MF_MT_FRAME_RATE, std::max(15u, init_fps_hint), 1);
        if (FAILED(dec_mft->SetInputType(0, in_type.Get(), 0))) return false;

        SelectDecoderNv12Output();
        dec_mft->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        dec_mft->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        return true;
    }

    bool SelectDecoderNv12Output() {
        for (DWORD i = 0;; ++i) {
            ComPtr<IMFMediaType> mt;
            if (FAILED(dec_mft->GetOutputAvailableType(0, i, &mt))) break;
            GUID sub{};
            if (SUCCEEDED(mt->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                if (SUCCEEDED(dec_mft->SetOutputType(0, mt.Get(), 0))) {
                    UINT32 coded_w = 0, coded_h = 0;
                    if (SUCCEEDED(MFGetAttributeSize(mt.Get(), MF_MT_FRAME_SIZE, &coded_w, &coded_h)) &&
                        coded_w > 0 && coded_h > 0) {
                        dec_coded_w = coded_w;
                        dec_coded_h = coded_h;
                        UINT32 disp_w = coded_w;
                        UINT32 disp_h = coded_h;
                        MFVideoArea aperture{};
                        UINT32 ap_size = 0;
                        if (SUCCEEDED(mt->GetBlob(
                                MF_MT_MINIMUM_DISPLAY_APERTURE,
                                reinterpret_cast<UINT8*>(&aperture),
                                sizeof(aperture),
                                &ap_size)) &&
                            ap_size == sizeof(aperture) &&
                            aperture.Area.cx > 0 &&
                            aperture.Area.cy > 0) {
                            disp_w = std::min<UINT32>(coded_w, static_cast<UINT32>(aperture.Area.cx));
                            disp_h = std::min<UINT32>(coded_h, static_cast<UINT32>(aperture.Area.cy));
                        }
                        dec_w = disp_w;
                        dec_h = disp_h;
                        remote_w.store(disp_w, std::memory_order_relaxed);
                        remote_h.store(disp_h, std::memory_order_relaxed);
                    }
                    UINT32 st = 0;
                    if (SUCCEEDED(mt->GetUINT32(MF_MT_DEFAULT_STRIDE, &st)) && st != 0) {
                        int32_t signed_st = static_cast<int32_t>(st);
                        dec_stride = static_cast<uint32_t>(signed_st < 0 ? -signed_st : signed_st);
                    } else {
                        dec_stride = dec_coded_w > 0 ? dec_coded_w : dec_w;
                    }
                    return true;
                }
            }
        }
        return false;
    }

    void CacheLastFrameGpu(ID3D11Texture2D* tex, UINT subresource_idx, uint32_t disp_w, uint32_t disp_h) {
        if (!tex || !device || !ctx || tex == last_frame_nv12.Get()) return;
        D3D11_TEXTURE2D_DESC td{};
        tex->GetDesc(&td);
        if (td.Format != DXGI_FORMAT_NV12 || td.Width < 2 || td.Height < 2) return;
        bool need_alloc = !last_frame_nv12;
        if (last_frame_nv12) {
            D3D11_TEXTURE2D_DESC existing{};
            last_frame_nv12->GetDesc(&existing);
            if (existing.Width != td.Width || existing.Height != td.Height) {
                last_frame_nv12.Reset();
                need_alloc = true;
            }
        }
        if (need_alloc) {
            D3D11_TEXTURE2D_DESC nd{};
            nd.Width = td.Width;
            nd.Height = td.Height;
            nd.MipLevels = 1;
            nd.ArraySize = 1;
            nd.Format = DXGI_FORMAT_NV12;
            nd.SampleDesc.Count = 1;
            nd.Usage = D3D11_USAGE_DEFAULT;
            nd.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            if (FAILED(device->CreateTexture2D(&nd, nullptr, &last_frame_nv12))) {
                return;
            }
        }
        // Pure GPU-to-GPU VRAM copy (zero CPU readback!) so window resize & WM_PAINT can
        // immediately re-present at any aspect ratio even on a 0fps static remote desktop.
        ctx->CopySubresourceRegion(last_frame_nv12.Get(), 0, 0, 0, 0, tex, subresource_idx, nullptr);
        last_frame_w = disp_w;
        last_frame_h = disp_h;
    }

    bool PresentNv12Texture(ID3D11Texture2D* tex, UINT subresource_idx, uint32_t w, uint32_t h) {
        ResizeSwapChainIfNeeded();
        if (tex != last_frame_nv12.Get()) {
            CacheLastFrameGpu(tex, subresource_idx, w, h);
        }
        D3D11_TEXTURE2D_DESC td{};
        tex->GetDesc(&td);
        const uint32_t tex_w = std::max(w, td.Width);
        const uint32_t tex_h = std::max(h, td.Height);
        if (!EnsureVideoProcessor(tex_w, tex_h)) return false;

        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC ivd{};
        ivd.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        ivd.Texture2D.MipSlice = 0;
        ivd.Texture2D.ArraySlice = subresource_idx;
        ComPtr<ID3D11VideoProcessorInputView> in_view;
        if (FAILED(video_dev->CreateVideoProcessorInputView(
                tex, vp_enum.Get(), &ivd, &in_view))) {
            return false;
        }

        const uint32_t crop_w = std::min(w, td.Width);
        const uint32_t crop_h = std::min(h, td.Height);
        RECT src_rc = {0, 0, static_cast<LONG>(crop_w), static_cast<LONG>(crop_h)};
        RECT out_rc = {0, 0, static_cast<LONG>(sc_w), static_cast<LONG>(sc_h)};
        RECT dst_rc = out_rc;
        if (!fill_viewport.load(std::memory_order_relaxed)) {
            const double scale = std::min(double(sc_w) / double(crop_w), double(sc_h) / double(crop_h));
            const LONG dw = std::max<LONG>(2, static_cast<LONG>(std::lround(crop_w * scale)));
            const LONG dh = std::max<LONG>(2, static_cast<LONG>(std::lround(crop_h * scale)));
            const LONG ox = (static_cast<LONG>(sc_w) - dw) / 2;
            const LONG oy = (static_cast<LONG>(sc_h) - dh) / 2;
            dst_rc = {ox, oy, ox + dw, oy + dh};
        }

        // Disable GPU video post-processing (movie noise/edge filters) so desktop UI text stays razor-sharp!
        video_ctx->VideoProcessorSetStreamAutoProcessingMode(vp.Get(), 0, FALSE);
        video_ctx->VideoProcessorSetStreamSourceRect(vp.Get(), 0, TRUE, &src_rc);
        video_ctx->VideoProcessorSetStreamDestRect(vp.Get(), 0, TRUE, &dst_rc);
        video_ctx->VideoProcessorSetOutputTargetRect(vp.Get(), TRUE, &out_rc);

        // Accurate BT.709 Studio-Range (16..235) NV12 -> Full-Range (0..255) sRGB BGRA
        ComPtr<ID3D11VideoContext1> vctx1;
        if (SUCCEEDED(video_ctx.As(&vctx1))) {
            vctx1->VideoProcessorSetStreamColorSpace1(vp.Get(), 0, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            vctx1->VideoProcessorSetOutputColorSpace1(vp.Get(), DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        }

        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = in_view.Get();
        if (SUCCEEDED(video_ctx->VideoProcessorBlt(vp.Get(), sc_out_view.Get(), 0, 1, &stream))) {
            if (frame_latency_event) {
                WaitForSingleObjectEx(frame_latency_event, 8, TRUE);
            }
            const bool use_tearing = allow_tearing && vrr_low_latency_on.load(std::memory_order_relaxed);
            HRESULT phr = swap_chain->Present(0, use_tearing ? DXGI_PRESENT_ALLOW_TEARING : 0);
            if (FAILED(phr) && allow_tearing) {
                allow_tearing = false;
                phr = swap_chain->Present(0, 0);
            }
            return SUCCEEDED(phr);
        }
        return false;
    }

    void EnsureUploadNv12Texture(uint32_t w, uint32_t h) {
        if (upload_nv12) {
            D3D11_TEXTURE2D_DESC existing{};
            upload_nv12->GetDesc(&existing);
            if (existing.Width == w && existing.Height == h) return;
            upload_nv12.Reset();
        }
        D3D11_TEXTURE2D_DESC td{};
        td.Width = w;
        td.Height = h;
        td.MipLevels = 1;
        td.ArraySize = 1;
        td.Format = DXGI_FORMAT_NV12;
        td.SampleDesc.Count = 1;
        td.Usage = D3D11_USAGE_DEFAULT;
        td.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        device->CreateTexture2D(&td, nullptr, &upload_nv12);
    }

    void PresentDecodedSample(IMFSample* sample) {
        if (!sample || dec_w == 0 || dec_h == 0) return;

        // Fast zero-copy path: D3D11VA hardware decoder directly returns an ID3D11Texture2D!
        ComPtr<IMFMediaBuffer> buf0;
        if (SUCCEEDED(sample->GetBufferByIndex(0, &buf0))) {
            ComPtr<IMFDXGIBuffer> dxgi_buf;
            if (SUCCEEDED(buf0.As(&dxgi_buf))) {
                ComPtr<ID3D11Texture2D> gpu_tex;
                UINT sub_idx = 0;
                if (SUCCEEDED(dxgi_buf->GetResource(IID_PPV_ARGS(&gpu_tex))) &&
                    SUCCEEDED(dxgi_buf->GetSubresourceIndex(&sub_idx))) {
                    if (PresentNv12Texture(gpu_tex.Get(), sub_idx, dec_w, dec_h)) {
                        decode_mode.store(1, std::memory_order_relaxed);
                        return;
                    }
                    // GPU-to-GPU VRAM copy fallback if decoder texture array lacks VP input support
                    D3D11_TEXTURE2D_DESC td{};
                    gpu_tex->GetDesc(&td);
                    EnsureUploadNv12Texture(td.Width, td.Height);
                    if (upload_nv12) {
                        ctx->CopySubresourceRegion(upload_nv12.Get(), 0, 0, 0, 0, gpu_tex.Get(), sub_idx, nullptr);
                        if (PresentNv12Texture(upload_nv12.Get(), 0, dec_w, dec_h)) {
                            decode_mode.store(1, std::memory_order_relaxed);
                            return;
                        }
                    }
                }
            }
        }

        // Fallback GPU-upload path (zero CPU RGB math!): copy compact NV12 -> GPU NV12 texture -> VideoProcessor
        ComPtr<IMFMediaBuffer> flat;
        if (FAILED(sample->ConvertToContiguousBuffer(&flat))) return;
        BYTE* nv12_ptr = nullptr;
        DWORD nv12_len = 0;
        if (FAILED(flat->Lock(&nv12_ptr, nullptr, &nv12_len)) || !nv12_ptr) return;

        // Fallback GPU-upload path (zero CPU RGB math!): allocate NV12 texture at full coded
        // dimensions (MF places UV plane at `row_stride * dec_coded_h`), then crop to `(dec_w, dec_h)`.
        const uint32_t coded_w = std::max(dec_coded_w, dec_w);
        const uint32_t coded_h = std::max(dec_coded_h, dec_h);
        const uint32_t row_stride = std::max(dec_stride, coded_w);
        if (nv12_len >= row_stride * coded_h + row_stride * (coded_h / 2)) {
            EnsureUploadNv12Texture(coded_w, coded_h);
            if (upload_nv12) {
                ctx->UpdateSubresource(upload_nv12.Get(), 0, nullptr, nv12_ptr, row_stride, 0);
                if (PresentNv12Texture(upload_nv12.Get(), 0, dec_w, dec_h)) {
                    decode_mode.store(2, std::memory_order_relaxed);
                }
            }
        }
        flat->Unlock();
    }

    bool DecodeAndPresentAnnexB(const uint8_t* data, uint32_t len) {
        if (!dec_mft || !data || len == 0) return false;
        const auto t0 = std::chrono::steady_clock::now();

        bool is_idr = false;
        for (uint32_t i = 0; i + 4 < len; ++i) {
            if (data[i] == 0 && data[i + 1] == 0) {
                uint32_t sc = (data[i + 2] == 1) ? 3 : ((data[i + 2] == 0 && data[i + 3] == 1) ? 4 : 0);
                if (sc > 0 && i + sc < len) {
                    if ((data[i + sc] & 0x1F) == 5) {
                        is_idr = true;
                        break;
                    }
                    i += sc;
                }
            }
        }

        ComPtr<IMFSample> in_sample;
        ComPtr<IMFMediaBuffer> in_buf;
        if (FAILED(MFCreateSample(&in_sample)) || FAILED(MFCreateMemoryBuffer(len, &in_buf))) {
            return false;
        }
        BYTE* dst = nullptr;
        if (SUCCEEDED(in_buf->Lock(&dst, nullptr, nullptr))) {
            std::memcpy(dst, data, len);
            in_buf->Unlock();
            in_buf->SetCurrentLength(len);
        }
        in_sample->AddBuffer(in_buf.Get());
        const int64_t frame_dur = 10000000LL / std::max<int32_t>(15, init_fps);
        in_sample->SetSampleTime(dec_pts);
        in_sample->SetSampleDuration(frame_dur);
        dec_pts += frame_dur;
        if (is_idr) {
            in_sample->SetUINT32(MFSampleExtension_CleanPoint, TRUE);
        }

        HRESULT hr = dec_mft->ProcessInput(0, in_sample.Get(), 0);
        if (FAILED(hr) && hr != MF_E_NOTACCEPTING) return false;

        bool presented = false;
        for (int attempt = 0; attempt < 4; ++attempt) {
            MFT_OUTPUT_STREAM_INFO osi{};
            dec_mft->GetOutputStreamInfo(0, &osi);
            MFT_OUTPUT_DATA_BUFFER odb{};
            ComPtr<IMFSample> alloc_sample;
            if (!(osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
                MFCreateSample(&alloc_sample);
                ComPtr<IMFMediaBuffer> ob;
                MFCreateMemoryBuffer(std::max<DWORD>(osi.cbSize, 4096 * 2160 * 3 / 2), &ob);
                alloc_sample->AddBuffer(ob.Get());
                odb.pSample = alloc_sample.Get();
            }
            DWORD status = 0;
            hr = dec_mft->ProcessOutput(0, 1, &odb, &status);
            if (odb.pEvents) odb.pEvents->Release();
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                SelectDecoderNv12Output();
                continue;
            }
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) break;
            if (FAILED(hr) || !odb.pSample) break;

            PresentDecodedSample(odb.pSample);
            presented = true;
            const double dec_ms = std::chrono::duration<double, std::milli>(
                std::chrono::steady_clock::now() - t0).count();
            decode_ms_x10.store(
                static_cast<uint32_t>(std::lround(std::clamp(dec_ms, 0.1, 999.0) * 10.0)),
                std::memory_order_relaxed);

            if (osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) {
                odb.pSample->Release();
            }
        }
        return presented;
    }

    SOCKET ConnectTcp(int timeout_sec) {
        addrinfo hints{};
        hints.ai_family = AF_UNSPEC;
        hints.ai_socktype = SOCK_STREAM;
        hints.ai_protocol = IPPROTO_TCP;
        addrinfo* res = nullptr;
        std::string port_str = std::to_string(port);
        if (getaddrinfo(host.c_str(), port_str.c_str(), &hints, &res) != 0 || !res) {
            return INVALID_SOCKET;
        }
        SOCKET s = ::socket(res->ai_family, res->ai_socktype, res->ai_protocol);
        if (s == INVALID_SOCKET) {
            freeaddrinfo(res);
            return INVALID_SOCKET;
        }

        u_long nb = 1;
        ioctlsocket(s, FIONBIO, &nb);
        int rc = ::connect(s, res->ai_addr, static_cast<int>(res->ai_addrlen));
        freeaddrinfo(res);

        if (rc == SOCKET_ERROR) {
            int err = WSAGetLastError();
            if (err != WSAEWOULDBLOCK && err != WSAEINPROGRESS) {
                closesocket(s);
                return INVALID_SOCKET;
            }
            fd_set wfds{};
            FD_ZERO(&wfds);
            FD_SET(s, &wfds);
            timeval tv{};
            tv.tv_sec = timeout_sec;
            if (select(0, nullptr, &wfds, nullptr, &tv) <= 0) {
                closesocket(s);
                return INVALID_SOCKET;
            }
            int so_err = 0;
            int so_len = sizeof(so_err);
            getsockopt(s, SOL_SOCKET, SO_ERROR, reinterpret_cast<char*>(&so_err), &so_len);
            if (so_err != 0) {
                closesocket(s);
                return INVALID_SOCKET;
            }
        }

        nb = 0;
        ioctlsocket(s, FIONBIO, &nb);
        BOOL nodelay = TRUE;
        setsockopt(s, IPPROTO_TCP, TCP_NODELAY, reinterpret_cast<const char*>(&nodelay), sizeof(nodelay));
        int rcv_buf = 2 * 1024 * 1024;
        setsockopt(s, SOL_SOCKET, SO_RCVBUF, reinterpret_cast<const char*>(&rcv_buf), sizeof(rcv_buf));
        DWORD hs_timeout_ms = 4000;
        setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&hs_timeout_ms), sizeof(hs_timeout_ms));
        return s;
    }

    static bool RecvExact(SOCKET s, uint8_t* dst, int count) {
        int off = 0;
        while (off < count) {
            int n = ::recv(s, reinterpret_cast<char*>(dst + off), count - off, 0);
            if (n <= 0) return false;
            off += n;
        }
        return true;
    }

    void WorkerLoop() {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        EnsureMfStarted();
        EnsureWsaStarted();

        if (!InitD3DAndSwapChain()) {
            SetError("初始化 Windows D3D11 渲染器失败");
            CoUninitialize();
            return;
        }

        const auto t0 = std::chrono::steady_clock::now();
        SOCKET s = ConnectTcp(4);
        if (s == INVALID_SOCKET) {
            SetError("连接远端主机 " + host + ":" + std::to_string(port) + " 失败（请检查 IP 与防火墙）");
            CoUninitialize();
            return;
        }
        {
            std::lock_guard<std::mutex> lk(send_mu);
            sock = s;
            active_sock.store(s, std::memory_order_release);
        }

        std::string pin6 = (pin.size() == 6) ? pin : "000000";
        uint8_t hello[10] = {'Z', 'B', 'H', '2'};
        std::memcpy(hello + 4, pin6.data(), 6);
        {
            std::lock_guard<std::mutex> lk(send_mu);
            if (!SendPacketRawLocked(hello, 10)) {
                SetError("握手发送失败");
                active_sock.store(INVALID_SOCKET, std::memory_order_release);
                closesocket(s);
                sock = INVALID_SOCKET;
                CoUninitialize();
                return;
            }
        }

        uint8_t reply[8]{};
        if (!RecvExact(s, reply, 8)) {
            SetError("远端主机未响应握手");
            std::lock_guard<std::mutex> lk(send_mu);
            active_sock.store(INVALID_SOCKET, std::memory_order_release);
            closesocket(s);
            sock = INVALID_SOCKET;
            CoUninitialize();
            return;
        }
        if (reply[0] == 'Z' && reply[1] == 'B' && reply[2] == 'P' && reply[3] == 'M') {
            SetError("Mac 被控端尚未完成「录屏与系统录音」授权（请在 Mac 端 ZeroBound 主界面点击授权后重启）", 3);
            std::lock_guard<std::mutex> lk(send_mu);
            active_sock.store(INVALID_SOCKET, std::memory_order_release);
            closesocket(s);
            sock = INVALID_SOCKET;
            CoUninitialize();
            return;
        }
        if (reply[0] != 'Z' || reply[1] != 'B' || reply[2] != 'O' || reply[3] != 'K') {
            SetError("配对密码错误或被控端拒绝连接");
            std::lock_guard<std::mutex> lk(send_mu);
            active_sock.store(INVALID_SOCKET, std::memory_order_release);
            closesocket(s);
            sock = INVALID_SOCKET;
            CoUninitialize();
            return;
        }

        const double rtt = std::max(0.4, std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count());
        rtt_x10.store(static_cast<uint32_t>(std::lround(rtt * 10.0)), std::memory_order_relaxed);
        uint16_t rw = 1920, rh = 1080;
        std::memcpy(&rw, reply + 4, 2);
        std::memcpy(&rh, reply + 6, 2);
        const uint32_t host_w = rw > 0 ? rw : 1920;
        const uint32_t host_h = rh > 0 ? rh : 1080;
        remote_w.store(host_w, std::memory_order_relaxed);
        remote_h.store(host_h, std::memory_order_relaxed);

        // Initialize D3D11VA hardware decoder AFTER handshake with exact host resolution & FPS!
        if (!InitHardwareDecoder(host_w, host_h, static_cast<uint32_t>(std::max(15, init_fps)))) {
            SetError("初始化 Windows D3D11VA 硬件解码器失败");
            std::lock_guard<std::mutex> lk(send_mu);
            active_sock.store(INVALID_SOCKET, std::memory_order_release);
            closesocket(s);
            sock = INVALID_SOCKET;
            CoUninitialize();
            return;
        }

        // Clear recv timeout after handshake so static 0fps screens never time out.
        DWORD zero_to = 0;
        setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&zero_to), sizeof(zero_to));

        const int32_t eff_w = (init_w > 0) ? init_w : static_cast<int32_t>(rw);
        SendInput(5, eff_w, init_fps);
        SendInput(6, init_quality, 0);
        SendInput(7, 0, 0);  // Request immediate IDR keyframe
        // Probe audio capability without starting playback until Dart applies persisted ViewerPrefs.
        SendInput(9, remote_audio_enabled.load(std::memory_order_acquire) ? 1 : 0,
                  (mic_enabled.load(std::memory_order_acquire) && !view_only.load(std::memory_order_relaxed)) ? 1 : 0);
        connected_tick_ms.store(GetTickCount64(), std::memory_order_release);

        state.store(1, std::memory_order_release);

        // Decouple Winsock TCP recv onto its own high-priority thread so network I/O and
        // D3D11VA hardware decode/present overlap in parallel with zero mutual blocking!
        if (!stop_flag.load(std::memory_order_acquire)) {
            {
                std::lock_guard<std::mutex> lk(rx_mu);
                rx_queue.clear();
                rx_eof = false;
            }
            recv_worker = std::thread([this, s]() {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                uint8_t hdr[13]{};
                while (!stop_flag.load(std::memory_order_acquire)) {
                    if (!RecvExact(s, hdr, 13)) break;
                    const uint8_t ftype = hdr[0];
                    uint32_t flen = 0;
                    std::memcpy(&flen, hdr + 1, 4);
                    const uint32_t max_flen = (ftype == 0x06) ? (33u * 1024u * 1024u) : (16u * 1024u * 1024u);
                    if (flen == 0 || flen > max_flen) break;
                    RxFrame frame;
                    frame.ftype = ftype;
                    frame.data.resize(flen);
                    if (!RecvExact(s, frame.data.data(), static_cast<int>(flen))) break;
                    // Dispatch real-time host audio (0x07) immediately off the video queue so
                    // sound playback stays sub-20ms even during heavy 4K frame bursts!
                    if (ftype == 0x07) {
                        HandleIncomingAudioDownFrame(frame.data.data(), frame.data.size());
                        continue;
                    }
                    if (ftype == 0x0A && frame.data.size() >= 4) {
                        privacy_mode_state.store(frame.data[0], std::memory_order_release);
                        privacy_style_state.store(frame.data[1], std::memory_order_release);
                        privacy_restore_reason.store(frame.data[3], std::memory_order_release);
                        privacy_status_dirty.store(true, std::memory_order_release);
                        continue;
                    }
                    {
                        std::unique_lock<std::mutex> lk(rx_mu);
                        rx_space_cv.wait(lk, [this]() {
                            return stop_flag.load(std::memory_order_acquire) || rx_eof || rx_queue.size() < 3;
                        });
                        if (stop_flag.load(std::memory_order_acquire) || rx_eof) break;
                        rx_queue.push_back(std::move(frame));
                    }
                    rx_cv.notify_one();
                }
                {
                    std::lock_guard<std::mutex> lk(rx_mu);
                    rx_eof = true;
                }
                rx_cv.notify_all();
            });
        }

        auto win_start = std::chrono::steady_clock::now();
        uint32_t frames_in_win = 0;
        uint64_t bytes_in_win = 0;

        while (!stop_flag.load(std::memory_order_acquire)) {
            RxFrame frame;
            bool has_frame = false;
            {
                std::unique_lock<std::mutex> lk(rx_mu);
                rx_cv.wait(lk, [this]() {
                    return stop_flag.load(std::memory_order_acquire) ||
                           rx_eof ||
                           !rx_queue.empty() ||
                           need_resize.load(std::memory_order_acquire) ||
                           need_repaint.load(std::memory_order_acquire);
                });
                if (stop_flag.load(std::memory_order_acquire)) break;
                if (!rx_queue.empty()) {
                    frame = std::move(rx_queue.front());
                    rx_queue.pop_front();
                    has_frame = true;
                } else if (rx_eof) {
                    break;
                }
            }
            if (!has_frame) {
                need_repaint.store(false, std::memory_order_release);
                if (last_frame_nv12 && last_frame_w > 0 && last_frame_h > 0) {
                    PresentNv12Texture(last_frame_nv12.Get(), 0, last_frame_w, last_frame_h);
                } else {
                    ResizeSwapChainIfNeeded();
                }
                continue;
            }
            rx_space_cv.notify_one();

            if (frame.ftype == 0x04) {
                if (!frame.data.empty() && frame.data[0] == '{') {
                    HandleFileAckFrame(frame.data.data(), frame.data.size());
                } else {
                    HandleIncomingDownloadFrame(frame.data.data(), frame.data.size());
                }
                continue;
            }
            if (frame.ftype == 0x06) {
                HandleIncomingClipboardFrame(frame.data.data(), frame.data.size());
                continue;
            }
            if (frame.ftype == 0x02) {
                if (DecodeAndPresentAnnexB(frame.data.data(), static_cast<uint32_t>(frame.data.size()))) {
                    frames_in_win++;
                }
            }
            bytes_in_win += (13 + frame.data.size());

            const auto now = std::chrono::steady_clock::now();
            const double dt = std::chrono::duration<double>(now - win_start).count();
            if (dt >= 0.5) {
                const uint32_t fx10 = static_cast<uint32_t>(std::lround((frames_in_win / dt) * 10.0));
                const uint32_t kbps = static_cast<uint32_t>(std::lround((bytes_in_win * 8.0) / (dt * 1000.0)));
                fps_x10.store(fx10, std::memory_order_relaxed);
                bitrate_kbps.store(kbps, std::memory_order_relaxed);
                if (stats_hwnd && stats_hud_visible.load(std::memory_order_relaxed)) {
                    PostMessageW(stats_hwnd, kMsgRefreshStats, 0, 0);
                }
                NotifyTransferHudRefresh();
                frames_in_win = 0;
                bytes_in_win = 0;
                win_start = now;
            }
        }

        if (!stop_flag.load(std::memory_order_acquire)) {
            SetError("远端连接已断开");
        }
        // Unblock recv_worker cleanly without risking lock contention on send_mu; defer final
        // closesocket() to Shutdown() (after file_worker & input_worker have also exited!) or
        // close cleanly here only if Shutdown() is not running.
        {
            std::lock_guard<std::mutex> lk(rx_mu);
            rx_eof = true;
        }
        rx_space_cv.notify_all();
        SOCKET s_shut = active_sock.load(std::memory_order_acquire);
        if (s_shut != INVALID_SOCKET) {
            shutdown(s_shut, SD_BOTH);
        }
        if (recv_worker.joinable()) {
            recv_worker.join();
        }
        CleanupActiveDownload();
        dec_mft.Reset();
        sc_out_view.Reset();
        vp.Reset();
        vp_enum.Reset();
        last_frame_nv12.Reset();
        upload_nv12.Reset();
        if (frame_latency_event) {
            CloseHandle(frame_latency_event);
            frame_latency_event = nullptr;
        }
        swap_chain.Reset();
        video_ctx.Reset();
        video_dev.Reset();
        ctx.Reset();
        device.Reset();
        dxgi_mgr.Reset();
        CoUninitialize();
    }

    void Shutdown() {
        {
            std::lock_guard<std::mutex> lk1(input_q_mu);
            std::lock_guard<std::mutex> lk2(rx_mu);
            std::lock_guard<std::mutex> lk3(file_q_mu);
            std::lock_guard<std::mutex> lk4(clip_mu);
            stop_flag.store(true, std::memory_order_release);
            rx_eof = true;
        }
        input_q_cv.notify_all();
        file_q_cv.notify_all();
        clip_cv.notify_all();
        rx_cv.notify_all();
        rx_space_cv.notify_all();
        // Immediately shutdown(SD_BOTH) via lock-free atomic socket handle BEFORE joining any
        // worker so a stalled 64 KiB file upload in ::send() never deadlocks Shutdown()!
        SOCKET s_shut = active_sock.load(std::memory_order_acquire);
        if (s_shut != INVALID_SOCKET) {
            shutdown(s_shut, SD_BOTH);
        }
        if (input_worker.joinable()) {
            input_worker.join();
        }
        if (file_worker.joinable()) {
            file_worker.join();
        }
        if (clip_worker.joinable()) {
            clip_worker.join();
        }
        if (worker.joinable()) {
            worker.join();
        }
        if (recv_worker.joinable()) {
            recv_worker.join();
        }
        {
            std::unique_ptr<ZbWasapiMicCapture> old_mic;
            std::unique_ptr<ZbWasapiPcmPlayer> old_player;
            {
                std::lock_guard<std::mutex> lk(audio_mu);
                old_mic = std::move(mic_capturer);
                old_player = std::move(audio_player);
            }
            old_mic.reset();
            old_player.reset();
        }
        {
            std::lock_guard<std::mutex> lk(held_input_mu);
            pressed_keys.clear();
            pressed_btns.clear();
        }
        {
            std::lock_guard<std::mutex> lk(send_mu);
            active_sock.store(INVALID_SOCKET, std::memory_order_release);
            if (sock != INVALID_SOCKET) {
                closesocket(sock);
                sock = INVALID_SOCKET;
            }
        }
        DetachFromParentWindow();
    }
};

// ============================================================================
// Exported C ABI
// ============================================================================

extern "C" {

__declspec(dllexport) int32_t zb_win_super_screen_available() {
    return ZbSuperScreenManager::IsDriverAvailable() ? 1 : 0;
}

__declspec(dllexport) ZbWinH264Enc* zb_win_h264_enc_create_ex(
    uint32_t target_max_w,
    uint32_t target_max_h,
    uint32_t target_fps,
    uint32_t bitrate_bps,
    int32_t enable_super_screen) {
    EnsureMfStarted();
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    auto* enc = new ZbWinH264Enc();
    enc->fps = std::clamp(target_fps, 15u, 240u);
    enc->bitrate_bps = std::clamp(bitrate_bps, 2000000u, 120000000u);
    if (!enc->InitD3DAndDup(target_max_w, target_max_h, enable_super_screen != 0) || !enc->InitEncoder()) {
        delete enc;
        return nullptr;
    }
    return enc;
}

__declspec(dllexport) ZbWinH264Enc* zb_win_h264_enc_create(
    uint32_t target_max_w, uint32_t target_fps, uint32_t bitrate_bps) {
    return zb_win_h264_enc_create_ex(target_max_w, 0, target_fps, bitrate_bps, 0);
}

__declspec(dllexport) void zb_win_h264_enc_get_capture_rect(
    ZbWinH264Enc* enc, int32_t* out_x, int32_t* out_y, uint32_t* out_w, uint32_t* out_h) {
    if (!enc) return;
    if (out_x) *out_x = enc->cap_left;
    if (out_y) *out_y = enc->cap_top;
    if (out_w) *out_w = enc->src_w;
    if (out_h) *out_h = enc->src_h;
}

__declspec(dllexport) int32_t zb_win_h264_enc_step(
    ZbWinH264Enc* enc,
    uint32_t timeout_ms,
    int32_t force_idr,
    uint8_t* out_buf,
    uint32_t out_cap) {
    if (!enc || !out_buf || out_cap == 0) return -1;
    return enc->Step(timeout_ms, force_idr != 0, out_buf, out_cap);
}

__declspec(dllexport) void zb_win_h264_enc_set_bitrate(ZbWinH264Enc* enc, uint32_t bitrate_bps) {
    if (!enc) return;
    enc->bitrate_bps = std::clamp(bitrate_bps, 2000000u, 120000000u);
    if (enc->codec_api) {
        VARIANT v{};
        v.vt = VT_UI4;
        v.ulVal = enc->bitrate_bps;
        enc->codec_api->SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v);
        v.ulVal = std::min<uint32_t>((enc->bitrate_bps / 4u) * 5u, 150000000u);
        enc->codec_api->SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v);
        const uint32_t fps_clamped = std::max(15u, enc->fps);
        v.ulVal = std::max<uint32_t>(enc->bitrate_bps / (fps_clamped * 4u), 131072u);
        enc->codec_api->SetValue(&CODECAPI_AVEncCommonBufferSize, &v);
        v.ulVal = (enc->bitrate_bps >= 45000000u) ? 18u : ((enc->bitrate_bps >= 30000000u) ? 22u : 26u);
        enc->codec_api->SetValue(&CODECAPI_AVEncVideoMaxQP, &v);
        // Never force a giant IDR on live bitrate change (causes 120Hz stutter spikes).
    }
}

__declspec(dllexport) void zb_win_h264_enc_pace_us(int64_t wait_us) {
    SleepMicrosecondsHiRes(wait_us);
}

__declspec(dllexport) void zb_win_h264_enc_destroy(ZbWinH264Enc* enc) {
    delete enc;
}

__declspec(dllexport) ZbWinH264Dec* zb_win_h264_dec_create() {
    EnsureMfStarted();
    auto* dec = new ZbWinH264Dec();
    if (!dec->Init()) {
        delete dec;
        return nullptr;
    }
    return dec;
}

__declspec(dllexport) int32_t zb_win_h264_dec_decode(
    ZbWinH264Dec* dec,
    const uint8_t* annex_b,
    uint32_t len,
    uint8_t* out_rgba,
    uint32_t out_cap,
    uint32_t* out_w,
    uint32_t* out_h) {
    if (!dec || !out_w || !out_h) return -1;
    return dec->Decode(annex_b, len, out_rgba, out_cap, out_w, out_h);
}

__declspec(dllexport) void zb_win_h264_dec_destroy(ZbWinH264Dec* dec) {
    delete dec;
}

// --- Zero-Copy Native GPU Viewer C ABI ---

__declspec(dllexport) ZbWinNativeViewer* zb_win_viewer_create(
    const char* host,
    uint16_t port,
    const char* pin,
    int32_t target_w,
    int32_t fps,
    int32_t quality,
    int32_t fill_viewport,
    int32_t top_inset_dip) {
    if (!host || !host[0]) return nullptr;
    auto* v = new ZbWinNativeViewer();
    v->host = host;
    v->port = port;
    v->pin = (pin && pin[0]) ? std::string(pin) : "000000";
    v->init_w = target_w;
    v->init_fps = std::clamp(fps, 15, 240);
    v->init_quality = std::clamp(quality, 35, 95);
    v->fill_viewport.store(fill_viewport != 0, std::memory_order_relaxed);
    v->top_inset_dip = std::max(0, top_inset_dip);

    if (!v->AttachToParentWindow()) {
        delete v;
        return nullptr;
    }
    v->input_worker = std::thread([v]() { v->InputWorkerLoop(); });
    v->file_worker = std::thread([v]() { v->FileWorkerLoop(); });
    v->clip_worker = std::thread([v]() { v->ClipboardWorkerLoop(); });
    v->worker = std::thread([v]() { v->WorkerLoop(); });
    return v;
}

__declspec(dllexport) int32_t zb_win_viewer_open_menu(
    ZbWinNativeViewer* v,
    int32_t cur_w,
    int32_t cur_h,
    int32_t rem_w,
    int32_t rem_h,
    int32_t cur_fps,
    int32_t cur_q,
    int32_t fill_mode,
    int32_t super_screen_on,
    int32_t fullscreen_on,
    int32_t auto_hide_top_on,
    int32_t stats_hud_on,
    int32_t follow_host_res) {
    if (!v) return 0;
    return v->OpenNativeControlMenu(
        cur_w, cur_h, rem_w, rem_h, cur_fps, cur_q,
        fill_mode != 0, super_screen_on != 0,
        fullscreen_on != 0, auto_hide_top_on != 0, stats_hud_on != 0,
        follow_host_res != 0);
}

__declspec(dllexport) void zb_win_viewer_set_top_inset(ZbWinNativeViewer* v, int32_t top_inset_dip) {
    if (!v) return;
    v->SetTopInset(top_inset_dip);
}

__declspec(dllexport) void zb_win_viewer_set_fullscreen(ZbWinNativeViewer* v, int32_t fullscreen) {
    if (!v) return;
    v->SetFullscreen(fullscreen != 0);
}

__declspec(dllexport) void zb_win_viewer_set_stats_hud(ZbWinNativeViewer* v, int32_t visible) {
    if (!v) return;
    v->SetStatsHudVisible(visible != 0);
}

__declspec(dllexport) void zb_win_viewer_poll_ui_events(
    ZbWinNativeViewer* v,
    int32_t* out_top_edge,
    int32_t* out_corner_clicked,
    int32_t* out_is_fullscreen) {
    if (!v) return;
    if (out_top_edge) {
        *out_top_edge = v->top_edge_hovered.exchange(false, std::memory_order_relaxed) ? 1 : 0;
    }
    if (out_corner_clicked) {
        *out_corner_clicked = 0;
    }
    if (out_is_fullscreen) {
        *out_is_fullscreen = v->is_fullscreen.load(std::memory_order_relaxed) ? 1 : 0;
    }
}

__declspec(dllexport) void zb_win_viewer_show(ZbWinNativeViewer* v) {
    if (!v) return;
    v->ShowVideoChild();
}

__declspec(dllexport) void zb_win_viewer_send_input(
    ZbWinNativeViewer* v, uint8_t kind, int32_t a, int32_t b) {
    if (!v) return;
    v->SendInput(kind, a, b);
}

__declspec(dllexport) void zb_win_viewer_set_fill(ZbWinNativeViewer* v, int32_t fill) {
    if (!v) return;
    v->fill_viewport.store(fill != 0, std::memory_order_relaxed);
    v->RequestRepaint(false);
}

__declspec(dllexport) void zb_win_viewer_set_link_info(
    ZbWinNativeViewer* v, int32_t link_badge, uint32_t rtt_x10) {
    if (!v) return;
    v->SetLinkInfo(link_badge, rtt_x10);
}

__declspec(dllexport) void zb_win_viewer_set_view_only(ZbWinNativeViewer* v, int32_t enabled) {
    if (!v) return;
    v->SetViewOnly(enabled != 0);
}

__declspec(dllexport) void zb_win_viewer_set_popover_hole(
    ZbWinNativeViewer* v, int32_t open, int32_t w_dip, int32_t h_dip) {
    if (!v) return;
    v->popover_open = (open != 0);
    v->popover_w_dip = std::max(0, w_dip);
    v->popover_h_dip = std::max(0, h_dip);
    v->UpdateVideoRectAndRegion();
}

__declspec(dllexport) void zb_win_viewer_release_all(ZbWinNativeViewer* v) {
    if (!v) return;
    v->ReleaseAllHeld();
}

__declspec(dllexport) int32_t zb_win_viewer_poll(
    ZbWinNativeViewer* v,
    uint32_t* out_fps_x10,
    uint32_t* out_kbps,
    uint32_t* out_rtt_x10,
    uint32_t* out_w,
    uint32_t* out_h,
    int32_t* out_video_clicked,
    uint32_t* out_decode_mode,
    uint32_t* out_decode_ms_x10) {
    if (!v) return 2;
    if (out_fps_x10) *out_fps_x10 = v->fps_x10.load(std::memory_order_relaxed);
    if (out_kbps) *out_kbps = v->bitrate_kbps.load(std::memory_order_relaxed);
    if (out_rtt_x10) *out_rtt_x10 = v->rtt_x10.load(std::memory_order_relaxed);
    if (out_w) *out_w = v->remote_w.load(std::memory_order_relaxed);
    if (out_h) *out_h = v->remote_h.load(std::memory_order_relaxed);
    if (out_video_clicked) {
        *out_video_clicked = v->user_clicked_video.exchange(false, std::memory_order_relaxed) ? 1 : 0;
    }
    if (out_decode_mode) *out_decode_mode = v->decode_mode.load(std::memory_order_relaxed);
    if (out_decode_ms_x10) *out_decode_ms_x10 = v->decode_ms_x10.load(std::memory_order_relaxed);
    return v->state.load(std::memory_order_acquire);
}

__declspec(dllexport) int32_t zb_win_viewer_get_error(
    ZbWinNativeViewer* v, char* out_buf, uint32_t cap) {
    if (!v || !out_buf || cap == 0) return 0;
    std::lock_guard<std::mutex> lk(v->err_mu);
    const size_t n = std::min<size_t>(v->last_error.size(), cap - 1);
    std::memcpy(out_buf, v->last_error.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) int32_t zb_win_viewer_poll_transfer(
    ZbWinNativeViewer* v, char* out_buf, uint32_t cap) {
    if (!v || !out_buf || cap == 0) return 0;
    std::string json = v->GetTransferStatusJson();
    if (json.empty()) {
        out_buf[0] = '\0';
        return 0;
    }
    const size_t n = std::min<size_t>(json.size(), cap - 1);
    std::memcpy(out_buf, json.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) int32_t zb_win_viewer_send_file(
    ZbWinNativeViewer* v, const char* utf8_path) {
    if (!v || !utf8_path || !utf8_path[0]) return 0;
    std::wstring wp = ZbWinNativeViewer::Utf8ToWide(std::string(utf8_path));
    if (wp.empty()) return 0;
    v->EnqueueDroppedFiles({wp});
    return 1;
}

__declspec(dllexport) void zb_win_viewer_pull_files(ZbWinNativeViewer* v) {
    if (!v) return;
    v->RequestPullFromRemote(false);
}

__declspec(dllexport) int32_t zb_win_shell_get_active_dir(char* out_buf, uint32_t cap) {
    if (!out_buf || cap == 0) return 0;
    std::wstring dir = ZbWinShellHelper::GetActiveOrCursorExplorerDir();
    if (dir.empty()) {
        out_buf[0] = '\0';
        return 0;
    }
    std::string utf8 = ZbWinShellHelper::WideToUtf8(dir);
    const size_t n = std::min<size_t>(utf8.size(), cap - 1);
    std::memcpy(out_buf, utf8.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) int32_t zb_win_shell_get_selected_files(char* out_buf, uint32_t cap) {
    if (!out_buf || cap == 0) return 0;
    auto files = ZbWinShellHelper::GetSelectedFilesFromActiveShell();
    if (files.empty()) {
        out_buf[0] = '\0';
        return 0;
    }
    std::string joined;
    for (size_t i = 0; i < files.size(); ++i) {
        if (i > 0) joined.push_back('\n');
        joined += ZbWinShellHelper::WideToUtf8(files[i]);
    }
    const size_t n = std::min<size_t>(joined.size(), cap - 1);
    std::memcpy(out_buf, joined.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) uint32_t zb_win_clipboard_seq() {
    return ZbWinClipboardHelper::GetSeq();
}

__declspec(dllexport) int32_t zb_win_clipboard_read(
    uint8_t* out_kind, uint8_t* out_buf, uint32_t cap) {
    if (!out_kind || !out_buf || cap == 0) return -1;
    uint8_t kind = 0;
    std::vector<uint8_t> data;
    if (!ZbWinClipboardHelper::Read(kind, data) || data.empty()) {
        *out_kind = 0;
        return 0;
    }
    if (data.size() > ZbWinClipboardHelper::kMaxBytes) {
        *out_kind = 0;
        return 0;
    }
    if (data.size() > cap) {
        *out_kind = kind;
        return -static_cast<int32_t>(data.size());
    }
    *out_kind = kind;
    std::memcpy(out_buf, data.data(), data.size());
    return static_cast<int32_t>(data.size());
}

__declspec(dllexport) int32_t zb_win_clipboard_write(
    uint8_t kind, const uint8_t* data, uint32_t len) {
    return ZbWinClipboardHelper::Write(kind, data, len) ? 1 : 0;
}

__declspec(dllexport) int32_t zb_win_window_state_init(int32_t is_viewer) {
    return g_win_state_mgr.InitForCurrentProcess(is_viewer != 0);
}

__declspec(dllexport) void zb_win_window_state_save() {
    g_win_state_mgr.SaveNow();
}

__declspec(dllexport) int32_t zb_win_set_autostart(int32_t enabled) {
    HKEY hkey = nullptr;
    if (RegOpenKeyExW(
            HKEY_CURRENT_USER,
            L"Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            0,
            KEY_SET_VALUE,
            &hkey) != ERROR_SUCCESS) {
        return 0;
    }
    LSTATUS st = ERROR_SUCCESS;
    if (enabled != 0) {
        wchar_t exe_path[MAX_PATH * 2]{};
        DWORD n = GetModuleFileNameW(nullptr, exe_path, static_cast<DWORD>(sizeof(exe_path) / sizeof(exe_path[0])));
        if (n == 0 || n >= static_cast<DWORD>(sizeof(exe_path) / sizeof(exe_path[0]))) {
            RegCloseKey(hkey);
            return 0;
        }
        std::wstring cmd = L"\"";
        cmd.append(exe_path, n);
        cmd += L"\" --autostart";
        const DWORD bytes = static_cast<DWORD>((cmd.size() + 1) * sizeof(wchar_t));
        st = RegSetValueExW(
            hkey, L"ZeroBound", 0, REG_SZ,
            reinterpret_cast<const BYTE*>(cmd.c_str()), bytes);
    } else {
        st = RegDeleteValueW(hkey, L"ZeroBound");
        if (st == ERROR_FILE_NOT_FOUND) st = ERROR_SUCCESS;
    }
    RegCloseKey(hkey);
    return st == ERROR_SUCCESS ? 1 : 0;
}

__declspec(dllexport) int32_t zb_win_set_prevent_sleep(int32_t enabled) {
    EXECUTION_STATE flags = enabled != 0
        ? (ES_CONTINUOUS | ES_SYSTEM_REQUIRED)
        : ES_CONTINUOUS;
    return SetThreadExecutionState(flags) != 0 ? 1 : 0;
}

__declspec(dllexport) void zb_win_tray_configure(int32_t close_to_tray, int32_t start_hidden) {
    g_win_state_mgr.ConfigureTray(close_to_tray != 0, start_hidden != 0);
}

__declspec(dllexport) void zb_win_viewer_set_audio_config(
    ZbWinNativeViewer* v, int32_t remote_audio_on, int32_t mic_on) {
    if (!v) return;
    v->SetAudioConfig(remote_audio_on != 0, mic_on != 0);
}

__declspec(dllexport) int32_t zb_win_viewer_poll_audio_status(
    ZbWinNativeViewer* v, char* out_buf, uint32_t cap) {
    if (!v || !out_buf || cap == 0) return 0;
    std::string json = v->TakeAudioStatusJson();
    if (json.empty()) {
        out_buf[0] = '\0';
        return 0;
    }
    const size_t n = std::min<size_t>(json.size(), cap - 1);
    std::memcpy(out_buf, json.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) void* zb_win_audio_cap_create() {
    return new (std::nothrow) ZbWasapiLoopbackCapture();
}

__declspec(dllexport) int32_t zb_win_audio_cap_read(
    void* cap, uint8_t* out_buf, uint32_t cap_bytes, uint32_t timeout_ms) {
    if (!cap || !out_buf || cap_bytes == 0) return -1;
    return static_cast<ZbWasapiLoopbackCapture*>(cap)->ReadFrame(out_buf, cap_bytes, timeout_ms);
}

__declspec(dllexport) void zb_win_audio_cap_destroy(void* cap) {
    delete static_cast<ZbWasapiLoopbackCapture*>(cap);
}

__declspec(dllexport) int32_t zb_win_mic_probe_route(char* out_buf, uint32_t cap) {
    if (!out_buf || cap == 0) return 0;
    std::string tag = ProbeWindowsMicRouteTag();
    const size_t n = std::min<size_t>(tag.size(), cap - 1);
    std::memcpy(out_buf, tag.data(), n);
    out_buf[n] = '\0';
    return static_cast<int32_t>(n);
}

__declspec(dllexport) void* zb_win_mic_sink_create(char* out_route_buf, uint32_t route_cap) {
    auto* sink = new (std::nothrow) ZbWasapiPcmPlayer(true);
    if (sink && out_route_buf && route_cap > 0) {
        const size_t n = std::min<size_t>(sink->route_tag.size(), route_cap - 1);
        std::memcpy(out_route_buf, sink->route_tag.data(), n);
        out_route_buf[n] = '\0';
    }
    return sink;
}

__declspec(dllexport) int32_t zb_win_mic_sink_write(
    void* sink, uint8_t channels, const uint8_t* pcm16, uint32_t bytes) {
    if (!sink || !pcm16 || bytes == 0) return -1;
    static_cast<ZbWasapiPcmPlayer*>(sink)->PushBytes(channels, pcm16, bytes);
    return static_cast<int32_t>(bytes);
}

__declspec(dllexport) void zb_win_mic_sink_destroy(void* sink) {
    delete static_cast<ZbWasapiPcmPlayer*>(sink);
}

__declspec(dllexport) void zb_win_viewer_destroy(ZbWinNativeViewer* v) {
    if (!v) return;
    v->Shutdown();
    delete v;
}

// --- V014-B4: Windows Native Viewer Extras (VRR, Privacy Menu, Config, Ping, Image Picker) ---

__declspec(dllexport) void zb_win_viewer_set_menu_extras(
    ZbWinNativeViewer* v, int32_t vrr_low_latency, int32_t privacy_mode) {
    if (!v) return;
    v->vrr_low_latency_on.store(vrr_low_latency != 0, std::memory_order_relaxed);
    v->privacy_mode_state.store(static_cast<uint8_t>(std::clamp(privacy_mode, 0, 2)), std::memory_order_relaxed);
}

__declspec(dllexport) int32_t zb_win_viewer_send_ping(ZbWinNativeViewer* v) {
    if (!v) return 0;
    uint8_t pkt[10]{};
    pkt[0] = 0x05;
    std::lock_guard<std::mutex> lk(v->send_mu);
    return v->SendPacketRawLocked(pkt, 10) ? 1 : 0;
}

__declspec(dllexport) int32_t zb_win_viewer_send_privacy_config(
    ZbWinNativeViewer* v, const uint8_t* payload, uint32_t len) {
    if (!v || !payload || len == 0 || len > (2u * 1024u * 1024u + 512u)) return 0;
    uint8_t hdr[10]{};
    hdr[0] = 0x09;
    std::memcpy(hdr + 6, &len, 4);
    std::lock_guard<std::mutex> lk(v->send_mu);
    if (!v->SendPacketRawLocked(hdr, 10)) return 0;
    return v->SendPacketRawLocked(payload, static_cast<int>(len)) ? 1 : 0;
}

__declspec(dllexport) int32_t zb_win_viewer_poll_privacy_status(
    ZbWinNativeViewer* v, int32_t* out_mode, int32_t* out_style, int32_t* out_reason) {
    if (!v) return 0;
    if (!v->privacy_status_dirty.exchange(false, std::memory_order_acq_rel)) {
        return 0;
    }
    if (out_mode) *out_mode = v->privacy_mode_state.load(std::memory_order_acquire);
    if (out_style) *out_style = v->privacy_style_state.load(std::memory_order_acquire);
    if (out_reason) *out_reason = v->privacy_restore_reason.load(std::memory_order_acquire);
    return 1;
}

__declspec(dllexport) int32_t zb_win_pick_image_file(char* out_utf8, uint32_t cap) {
    if (!out_utf8 || cap == 0) return 0;
    out_utf8[0] = '\0';
    struct ZbOpenFileNameW {
        DWORD lStructSize;
        HWND hwndOwner;
        HINSTANCE hInstance;
        LPCWSTR lpstrFilter;
        LPWSTR lpstrCustomFilter;
        DWORD nMaxCustFilter;
        DWORD nFilterIndex;
        LPWSTR lpstrFile;
        DWORD nMaxFile;
        LPWSTR lpstrFileTitle;
        DWORD nMaxFileTitle;
        LPCWSTR lpstrInitialDir;
        LPCWSTR lpstrTitle;
        DWORD Flags;
        WORD nFileOffset;
        WORD nFileExtension;
        LPCWSTR lpstrDefExt;
        LPARAM lCustData;
        void* lpfnHook;
        LPCWSTR lpTemplateName;
        void* pvReserved;
        DWORD dwReserved;
        DWORD FlagsEx;
    };
    using PfnGetOpenFileNameW = BOOL(WINAPI*)(ZbOpenFileNameW*);
    HMODULE comdlg = LoadLibraryW(L"comdlg32.dll");
    if (!comdlg) return 0;
    auto fn = reinterpret_cast<PfnGetOpenFileNameW>(GetProcAddress(comdlg, "GetOpenFileNameW"));
    if (!fn) {
        FreeLibrary(comdlg);
        return 0;
    }
    wchar_t file_buf[1024]{};
    ZbOpenFileNameW ofn{};
    ofn.lStructSize = sizeof(ofn);
    ofn.hwndOwner = GetActiveWindow();
    ofn.lpstrFilter = L"Images (*.png;*.jpg;*.jpeg;*.bmp;*.webp)\0*.png;*.jpg;*.jpeg;*.bmp;*.webp\0All Files\0*.*\0";
    ofn.lpstrFile = file_buf;
    ofn.nMaxFile = 1024;
    ofn.lpstrTitle = L"\u9009\u62e9\u9690\u79c1\u5c4f\u4fdd\u56fe\u7247";
    ofn.Flags = 0x00080000u | 0x00001000u | 0x00000800u | 0x00000008u; // EXPLORER|FILEMUSTEXIST|PATHMUSTEXIST|NOCHANGEDIR
    BOOL ok = fn(&ofn);
    FreeLibrary(comdlg);
    if (!ok || file_buf[0] == L'\0') return 0;
    int n = WideCharToMultiByte(CP_UTF8, 0, file_buf, -1, out_utf8, static_cast<int>(cap), nullptr, nullptr);
    return (n > 1) ? (n - 1) : 0;
}

}  // extern "C"

// --- V014-B4: Windows Host Live Privacy Mode + 5000ms Hard Watchdog (loaded lazily by zb-agent) ---

namespace {

class ZbWinLivePrivacyController {
public:
    static ZbWinLivePrivacyController& Instance() {
        static ZbWinLivePrivacyController inst;
        return inst;
    }

    int32_t Apply(
        uint8_t mode,
        uint8_t style_id,
        bool block_local,
        const char* image_path_utf8,
        const char* caption_utf8) {
        if (mode == 0) {
            return Disable();
        }
        if (mode > 2 || style_id > 3) return -1;
        std::lock_guard<std::mutex> lk(ctrl_mu_);
        {
            std::lock_guard<std::mutex> vlk(visual_mu_);
            style_ = style_id;
            caption_ = (caption_utf8 && caption_utf8[0]) ? std::string(caption_utf8) : std::string();
            if (image_path_utf8 && image_path_utf8[0] && IsSafeImagePath(image_path_utf8)) {
                image_path_ = image_path_utf8;
            } else if (style_id != 3) {
                image_path_.clear();
            }
            ReloadBitmapLocked();
        }

        const bool same_mode = active_.load(std::memory_order_acquire) &&
                               mode_.load(std::memory_order_acquire) == mode;
        block_local_input_.store(block_local, std::memory_order_release);
        last_hb_ms_.store(GetTickCount64(), std::memory_order_release);
        if (same_mode) {
            InvalidateCurtains();
            return 0;
        }

        TeardownLocked();
        mode_.store(mode, std::memory_order_release);
        stop_flag_.store(false, std::memory_order_release);
        active_.store(true, std::memory_order_release);

        if (!StartUiThreadLocked()) {
            TeardownLocked();
            return -2;
        }
        if (mode == 1) {
            DimPhysicalMonitors();
        }
        wd_thread_ = std::thread([this]() { RunWatchdogLoop(); });
        return 0;
    }

    int32_t Disable() {
        std::lock_guard<std::mutex> lk(ctrl_mu_);
        TeardownLocked();
        return 0;
    }

    void Heartbeat() {
        last_hb_ms_.store(GetTickCount64(), std::memory_order_release);
    }

    bool IsActive() const {
        return active_.load(std::memory_order_acquire);
    }

    void TriggerEmergencyExit() {
        if (!active_.load(std::memory_order_acquire)) return;
        emergency_flag_.store(true, std::memory_order_release);
    }

private:
    ZbWinLivePrivacyController() = default;
    ~ZbWinLivePrivacyController() {
        std::lock_guard<std::mutex> lk(ctrl_mu_);
        TeardownLocked();
        std::lock_guard<std::mutex> vlk(visual_mu_);
        if (custom_bm_) {
            DeleteObject(custom_bm_);
            custom_bm_ = nullptr;
        }
    }

    static bool IsSafeImagePath(const char* p) {
        if (!p || !p[0]) return false;
        size_t len = 0;
        const char* last_dot = nullptr;
        for (const char* s = p; *s; ++s) {
            if (static_cast<unsigned char>(*s) < 0x20u) return false;
            if (*s == '.' && s[1] == '.') return false;
            if (*s == '.') last_dot = s;
            if (*s == '/' || *s == '\\') last_dot = nullptr;
            if (++len > 1024) return false;
        }
        if (!last_dot) return false;
        return _stricmp(last_dot, ".png") == 0 ||
               _stricmp(last_dot, ".jpg") == 0 ||
               _stricmp(last_dot, ".jpeg") == 0 ||
               _stricmp(last_dot, ".bmp") == 0 ||
               _stricmp(last_dot, ".webp") == 0;
    }

    static std::wstring Utf8ToWide(const std::string& s) {
        if (s.empty()) return {};
        int n = MultiByteToWideChar(CP_UTF8, 0, s.c_str(), static_cast<int>(s.size()), nullptr, 0);
        if (n <= 0) return {};
        std::wstring w(static_cast<size_t>(n), L'\0');
        MultiByteToWideChar(CP_UTF8, 0, s.c_str(), static_cast<int>(s.size()), w.data(), n);
        return w;
    }

    static bool IsSecureDesktopActive() {
        HDESK desk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
        if (!desk) return true;
        wchar_t buf[128]{};
        DWORD needed = 0;
        bool secure = true;
        if (GetUserObjectInformationW(desk, UOI_NAME, buf, sizeof(buf), &needed)) {
            secure = (_wcsicmp(buf, L"Default") != 0);
        }
        CloseDesktop(desk);
        return secure;
    }

    void ReloadBitmapLocked() {
        if (custom_bm_) {
            DeleteObject(custom_bm_);
            custom_bm_ = nullptr;
            bm_w_ = 0;
            bm_h_ = 0;
        }
        if (style_ != 3 || image_path_.empty()) return;
        std::wstring wpath = Utf8ToWide(image_path_);
        if (wpath.empty()) return;
        WIN32_FILE_ATTRIBUTE_DATA fad{};
        if (!GetFileAttributesExW(wpath.c_str(), GetFileExInfoStandard, &fad)) return;
        uint64_t sz = (static_cast<uint64_t>(fad.nFileSizeHigh) << 32) | fad.nFileSizeLow;
        if (sz == 0 || sz > 8u * 1024u * 1024u) return;

        HRESULT co_hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
        {
            ComPtr<IWICImagingFactory> fac;
            ComPtr<IWICBitmapDecoder> dec;
            ComPtr<IWICBitmapFrameDecode> frm;
            ComPtr<IWICFormatConverter> conv;
            if (SUCCEEDED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&fac))) &&
                SUCCEEDED(fac->CreateDecoderFromFilename(wpath.c_str(), nullptr, GENERIC_READ, WICDecodeMetadataCacheOnLoad, &dec)) &&
                SUCCEEDED(dec->GetFrame(0, &frm)) &&
                SUCCEEDED(fac->CreateFormatConverter(&conv))) {
                UINT iw = 0, ih = 0;
                if (SUCCEEDED(frm->GetSize(&iw, &ih)) && iw > 0 && ih > 0 && iw <= 7680 && ih <= 4320 &&
                    SUCCEEDED(conv->Initialize(frm.Get(), GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeCustom))) {
                    BITMAPINFO bmi{};
                    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
                    bmi.bmiHeader.biWidth = static_cast<LONG>(iw);
                    bmi.bmiHeader.biHeight = -static_cast<LONG>(ih);
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = BI_RGB;
                    void* bits = nullptr;
                    HBITMAP hbm = CreateDIBSection(nullptr, &bmi, DIB_RGB_COLORS, &bits, nullptr, 0);
                    if (hbm && bits && SUCCEEDED(conv->CopyPixels(nullptr, iw * 4u, iw * ih * 4u, static_cast<BYTE*>(bits)))) {
                        custom_bm_ = hbm;
                        bm_w_ = static_cast<int>(iw);
                        bm_h_ = static_cast<int>(ih);
                    } else if (hbm) {
                        DeleteObject(hbm);
                    }
                }
            }
        }
        if (SUCCEEDED(co_hr)) CoUninitialize();
    }

    void PaintCurtain(HWND hwnd, HDC hdc) {
        RECT rc{};
        GetClientRect(hwnd, &rc);
        int w = rc.right - rc.left;
        int h = rc.bottom - rc.top;
        if (mode_.load(std::memory_order_acquire) != 2) {
            FillRect(hdc, &rc, static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH)));
            return;
        }
        std::lock_guard<std::mutex> vlk(visual_mu_);
        COLORREF bg = (style_ == 1) ? RGB(15, 23, 42) : ((style_ == 2) ? RGB(12, 19, 32) : RGB(10, 14, 24));
        HBRUSH br = CreateSolidBrush(bg);
        FillRect(hdc, &rc, br);
        DeleteObject(br);

        bool drew_img = false;
        if (style_ == 3 && custom_bm_ && bm_w_ > 0 && bm_h_ > 0 && w > 0 && h > 0) {
            HDC mdc = CreateCompatibleDC(hdc);
            if (mdc) {
                HGDIOBJ old = SelectObject(mdc, custom_bm_);
                SetStretchBltMode(hdc, HALFTONE);
                double sx = static_cast<double>(w) / bm_w_;
                double sy = static_cast<double>(h) / bm_h_;
                double sc = (sx > sy) ? sx : sy;
                int dw = static_cast<int>(bm_w_ * sc);
                int dh = static_cast<int>(bm_h_ * sc);
                StretchBlt(hdc, (w - dw) / 2, (h - dh) / 2, dw, dh, mdc, 0, 0, bm_w_, bm_h_, SRCCOPY);
                SelectObject(mdc, old);
                DeleteDC(mdc);
                drew_img = true;
            }
        }
        SetBkMode(hdc, TRANSPARENT);
        if (!drew_img) {
            HFONT tf = CreateFontW(-34, 0, 0, 0, FW_SEMIBOLD, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
                                   OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH | FF_SWISS, L"Microsoft YaHei UI");
            HGDIOBJ oldf = SelectObject(hdc, tf);
            SetTextColor(hdc, RGB(241, 245, 249));
            std::wstring wcap = Utf8ToWide(caption_);
            const wchar_t* def_title = (style_ == 1)
                ? L"\u7cfb\u7edf\u6b63\u5728\u6267\u884c\u8fdc\u7a0b\u7ef4\u62a4\uff0c\u8bf7\u52ff\u5173\u95ed\u7535\u6e90"
                : ((style_ == 2) ? L"\u4e13\u6ce8\u9690\u79c1\u5c4f\u4fdd\u5df2\u5f00\u542f" : L"ZeroBound \u9690\u79c1\u9632\u7aa5\u4fdd\u62a4\u4e2d");
            RECT tr{w / 8, h / 2 - 36, w - w / 8, h / 2 + 36};
            DrawTextW(hdc, wcap.empty() ? def_title : wcap.c_str(), -1, &tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            SelectObject(hdc, oldf);
            DeleteObject(tf);
        }
        HFONT hf = CreateFontW(-16, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
                               OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH | FF_SWISS, L"Microsoft YaHei UI");
        HGDIOBJ oldh = SelectObject(hdc, hf);
        SetTextColor(hdc, RGB(148, 163, 184));
        RECT hr{0, h - 56, w, h - 18};
        DrawTextW(hdc, L"\u6309 Ctrl+Alt+P \u6216 Ctrl+Alt+Del \u53ef\u7acb\u5373\u9000\u51fa\u9632\u7aa5\u6a21\u5f0f", -1, &hr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(hdc, oldh);
        DeleteObject(hf);
    }

    static LRESULT CALLBACK CurtainProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
        if (msg == WM_ERASEBKGND) return 1;
        if (msg == WM_PAINT) {
            PAINTSTRUCT ps{};
            HDC hdc = BeginPaint(hwnd, &ps);
            Instance().PaintCurtain(hwnd, hdc);
            EndPaint(hwnd, &ps);
            return 0;
        }
        return DefWindowProcW(hwnd, msg, wp, lp);
    }

    static LRESULT CALLBACK KbHookProc(int code, WPARAM wp, LPARAM lp) {
        if (code == HC_ACTION && lp != 0) {
            const auto* kb = reinterpret_cast<const KBDLLHOOKSTRUCT*>(lp);
            if ((kb->flags & LLKHF_INJECTED) != 0) {
                return CallNextHookEx(nullptr, code, wp, lp);
            }
            const bool down = (wp == WM_KEYDOWN || wp == WM_SYSKEYDOWN);
            auto& self = Instance();
            if (kb->vkCode == VK_CONTROL || kb->vkCode == VK_LCONTROL || kb->vkCode == VK_RCONTROL) self.ctrl_down_ = down;
            else if (kb->vkCode == VK_MENU || kb->vkCode == VK_LMENU || kb->vkCode == VK_RMENU) self.alt_down_ = down;
            else if (kb->vkCode == VK_SHIFT || kb->vkCode == VK_LSHIFT || kb->vkCode == VK_RSHIFT) self.shift_down_ = down;
            else if (down && ((kb->vkCode == 'P' && self.ctrl_down_ && self.alt_down_) ||
                              (kb->vkCode == VK_ESCAPE && self.ctrl_down_ && self.alt_down_ && self.shift_down_) ||
                              (kb->vkCode == VK_DELETE && self.ctrl_down_ && self.alt_down_))) {
                self.TriggerEmergencyExit();
                return CallNextHookEx(nullptr, code, wp, lp);
            }
            if (self.block_local_input_.load(std::memory_order_acquire)) {
                return 1;
            }
        }
        return CallNextHookEx(nullptr, code, wp, lp);
    }

    static LRESULT CALLBACK MsHookProc(int code, WPARAM wp, LPARAM lp) {
        if (code == HC_ACTION && lp != 0) {
            const auto* ms = reinterpret_cast<const MSLLHOOKSTRUCT*>(lp);
            if ((ms->flags & LLMHF_INJECTED) != 0) {
                return CallNextHookEx(nullptr, code, wp, lp);
            }
            if (Instance().block_local_input_.load(std::memory_order_acquire)) {
                return 1;
            }
        }
        return CallNextHookEx(nullptr, code, wp, lp);
    }

    static BOOL CALLBACK EnumMonCreate(HMONITOR, HDC, LPRECT rc, LPARAM lp) {
        auto* list = reinterpret_cast<std::vector<HWND>*>(lp);
        if (!rc || !list) return TRUE;
        int w = rc->right - rc->left;
        int h = rc->bottom - rc->top;
        if (w <= 0 || h <= 0) return TRUE;
        HWND hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            L"ZeroBoundLivePrivacyCurtain",
            L"ZeroBoundPrivacy",
            WS_POPUP,
            rc->left, rc->top, w, h,
            nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
        if (hwnd) {
            SetWindowDisplayAffinity(hwnd, 0x00000011u); // WDA_EXCLUDEFROMCAPTURE
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(hwnd, HWND_TOPMOST, rc->left, rc->top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            list->push_back(hwnd);
        }
        return TRUE;
    }

    bool StartUiThreadLocked() {
        ui_stop_ev_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (!ui_stop_ev_) return false;
        ctrl_down_ = alt_down_ = shift_down_ = false;
        HANDLE ev = ui_stop_ev_;
        ui_thread_ = std::thread([this, ev]() {
            WNDCLASSEXW wc{};
            wc.cbSize = sizeof(wc);
            wc.lpfnWndProc = &CurtainProc;
            wc.hInstance = GetModuleHandleW(nullptr);
            wc.hbrBackground = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
            wc.lpszClassName = L"ZeroBoundLivePrivacyCurtain";
            RegisterClassExW(&wc);

            std::vector<HWND> wins;
            EnumDisplayMonitors(nullptr, nullptr, &EnumMonCreate, reinterpret_cast<LPARAM>(&wins));
            {
                std::lock_guard<std::mutex> hlk(hwnds_mu_);
                hwnds_ = wins;
            }
            HHOOK kb = SetWindowsHookExW(WH_KEYBOARD_LL, &KbHookProc, GetModuleHandleW(nullptr), 0);
            HHOOK ms = SetWindowsHookExW(WH_MOUSE_LL, &MsHookProc, GetModuleHandleW(nullptr), 0);

            for (;;) {
                if (WaitForSingleObject(ev, 0) == WAIT_OBJECT_0) break;
                MSG msg{};
                while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
                    if (msg.message == WM_QUIT) break;
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if (MsgWaitForMultipleObjects(1, &ev, FALSE, 50, QS_ALLINPUT) == WAIT_OBJECT_0) break;
            }
            if (kb) UnhookWindowsHookEx(kb);
            if (ms) UnhookWindowsHookEx(ms);
            {
                std::lock_guard<std::mutex> hlk(hwnds_mu_);
                hwnds_.clear();
            }
            for (HWND hw : wins) {
                if (IsWindow(hw)) DestroyWindow(hw);
            }
        });
        return true;
    }

    void InvalidateCurtains() {
        std::lock_guard<std::mutex> hlk(hwnds_mu_);
        for (HWND hw : hwnds_) {
            if (IsWindow(hw)) InvalidateRect(hw, nullptr, TRUE);
        }
    }

    void DimPhysicalMonitors() {
        // Best-effort DXVA2 DDC/CI brightness dimming to min for DisplayOff mode.
        using PfnCnt = BOOL(WINAPI*)(HMONITOR, LPDWORD);
        struct PhysMon { HANDLE h; wchar_t desc[128]; };
        using PfnGet = BOOL(WINAPI*)(HMONITOR, DWORD, PhysMon*);
        using PfnDes = BOOL(WINAPI*)(DWORD, PhysMon*);
        using PfnGetB = BOOL(WINAPI*)(HANDLE, LPDWORD, LPDWORD, LPDWORD);
        using PfnSetB = BOOL(WINAPI*)(HANDLE, DWORD);

        std::lock_guard<std::mutex> blk(bright_mu_);
        if (!dxva2_mod_) dxva2_mod_ = LoadLibraryW(L"dxva2.dll");
        if (!dxva2_mod_) return;
        auto fn_cnt = reinterpret_cast<PfnCnt>(GetProcAddress(dxva2_mod_, "GetNumberOfPhysicalMonitorsFromHMONITOR"));
        auto fn_get = reinterpret_cast<PfnGet>(GetProcAddress(dxva2_mod_, "GetPhysicalMonitorsFromHMONITOR"));
        auto fn_des = reinterpret_cast<PfnDes>(GetProcAddress(dxva2_mod_, "DestroyPhysicalMonitors"));
        auto fn_gb = reinterpret_cast<PfnGetB>(GetProcAddress(dxva2_mod_, "GetMonitorBrightness"));
        auto fn_sb = reinterpret_cast<PfnSetB>(GetProcAddress(dxva2_mod_, "SetMonitorBrightness"));
        if (!fn_cnt || !fn_get || !fn_des || !fn_gb || !fn_sb) return;
        struct DimCtx {
            ZbWinLivePrivacyController* self;
            PfnCnt fn_cnt; PfnGet fn_get; PfnDes fn_des; PfnGetB fn_gb; PfnSetB fn_sb;
        } ctx{this, fn_cnt, fn_get, fn_des, fn_gb, fn_sb};
        EnumDisplayMonitors(nullptr, nullptr, &ZbWinLivePrivacyController::EnumMonDim, reinterpret_cast<LPARAM>(&ctx));
    }

    static BOOL CALLBACK EnumMonDim(HMONITOR hm, HDC, LPRECT, LPARAM lp) {
        struct PhysMon { HANDLE h; wchar_t desc[128]; };
        using PfnCnt = BOOL(WINAPI*)(HMONITOR, LPDWORD);
        using PfnGet = BOOL(WINAPI*)(HMONITOR, DWORD, PhysMon*);
        using PfnDes = BOOL(WINAPI*)(DWORD, PhysMon*);
        using PfnGetB = BOOL(WINAPI*)(HANDLE, LPDWORD, LPDWORD, LPDWORD);
        using PfnSetB = BOOL(WINAPI*)(HANDLE, DWORD);
        struct DimCtx {
            ZbWinLivePrivacyController* self;
            PfnCnt fn_cnt; PfnGet fn_get; PfnDes fn_des; PfnGetB fn_gb; PfnSetB fn_sb;
        };
        auto* c = reinterpret_cast<DimCtx*>(lp);
        DWORD n = 0;
        if (!c->fn_cnt(hm, &n) || n == 0) return TRUE;
        std::vector<PhysMon> pm(n);
        if (!c->fn_get(hm, n, pm.data())) return TRUE;
        for (DWORD i = 0; i < n; ++i) {
            DWORD mn = 0, cur = 0, mx = 0;
            if (c->fn_gb(pm[i].h, &mn, &cur, &mx) && c->fn_sb(pm[i].h, mn)) {
                c->self->dimmed_.push_back({pm[i].h, cur});
            } else {
                c->fn_des(1, &pm[i]);
            }
        }
        return TRUE;
    }

    void RestorePhysicalMonitors() {
        struct PhysMon { HANDLE h; wchar_t desc[128]; };
        using PfnDes = BOOL(WINAPI*)(DWORD, PhysMon*);
        using PfnSetB = BOOL(WINAPI*)(HANDLE, DWORD);
        std::lock_guard<std::mutex> blk(bright_mu_);
        if (dxva2_mod_) {
            auto fn_des = reinterpret_cast<PfnDes>(GetProcAddress(dxva2_mod_, "DestroyPhysicalMonitors"));
            auto fn_sb = reinterpret_cast<PfnSetB>(GetProcAddress(dxva2_mod_, "SetMonitorBrightness"));
            for (const auto& item : dimmed_) {
                if (fn_sb) fn_sb(item.first, item.second);
                if (fn_des) {
                    PhysMon pm{};
                    pm.h = item.first;
                    fn_des(1, &pm);
                }
            }
            dimmed_.clear();
            FreeLibrary(dxva2_mod_);
            dxva2_mod_ = nullptr;
        }
    }

    void RunWatchdogLoop() {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        while (!stop_flag_.load(std::memory_order_acquire)) {
            Sleep(100);
            if (stop_flag_.load(std::memory_order_acquire)) break;
            const uint64_t now = GetTickCount64();
            const uint64_t last = last_hb_ms_.load(std::memory_order_acquire);
            const bool timed_out = (now >= last && (now - last) >= 5000ULL);
            if (emergency_flag_.exchange(false, std::memory_order_acq_rel) ||
                timed_out ||
                IsSecureDesktopActive()) {
                TeardownImmediateFromWatchdog();
                break;
            }
        }
    }

    void TeardownImmediateFromWatchdog() {
        block_local_input_.store(false, std::memory_order_release);
        active_.store(false, std::memory_order_release);
        mode_.store(0, std::memory_order_release);
        if (ui_stop_ev_) SetEvent(ui_stop_ev_);
        RestorePhysicalMonitors();
    }

    void TeardownLocked() {
        stop_flag_.store(true, std::memory_order_release);
        block_local_input_.store(false, std::memory_order_release);
        active_.store(false, std::memory_order_release);
        mode_.store(0, std::memory_order_release);
        emergency_flag_.store(false, std::memory_order_release);
        if (wd_thread_.joinable()) {
            if (wd_thread_.get_id() != std::this_thread::get_id()) wd_thread_.join();
            else wd_thread_.detach();
        }
        if (ui_stop_ev_) SetEvent(ui_stop_ev_);
        if (ui_thread_.joinable()) {
            if (ui_thread_.get_id() != std::this_thread::get_id()) ui_thread_.join();
            else ui_thread_.detach();
        }
        if (ui_stop_ev_) {
            CloseHandle(ui_stop_ev_);
            ui_stop_ev_ = nullptr;
        }
        RestorePhysicalMonitors();
    }

    std::mutex ctrl_mu_;
    std::mutex visual_mu_;
    std::mutex hwnds_mu_;
    std::mutex bright_mu_;
    std::atomic<bool> active_{false};
    std::atomic<bool> stop_flag_{false};
    std::atomic<bool> emergency_flag_{false};
    std::atomic<bool> block_local_input_{true};
    std::atomic<uint8_t> mode_{0};
    std::atomic<uint64_t> last_hb_ms_{0};
    uint8_t style_ = 0;
    std::string caption_;
    std::string image_path_;
    HBITMAP custom_bm_ = nullptr;
    int bm_w_ = 0;
    int bm_h_ = 0;
    bool ctrl_down_ = false;
    bool alt_down_ = false;
    bool shift_down_ = false;
    HANDLE ui_stop_ev_ = nullptr;
    std::thread ui_thread_;
    std::thread wd_thread_;
    std::vector<HWND> hwnds_;
    HMODULE dxva2_mod_ = nullptr;
    std::vector<std::pair<HANDLE, DWORD>> dimmed_;
};

}  // namespace

extern "C" {

__declspec(dllexport) int32_t zb_win_live_privacy_apply(
    uint8_t mode,
    uint8_t style_id,
    uint8_t block_local_input,
    const char* image_path_utf8,
    const char* caption_utf8) {
    return ZbWinLivePrivacyController::Instance().Apply(
        mode, style_id, block_local_input != 0, image_path_utf8, caption_utf8);
}

__declspec(dllexport) int32_t zb_win_live_privacy_disable() {
    return ZbWinLivePrivacyController::Instance().Disable();
}

__declspec(dllexport) void zb_win_live_privacy_heartbeat() {
    ZbWinLivePrivacyController::Instance().Heartbeat();
}

__declspec(dllexport) int32_t zb_win_live_privacy_is_active() {
    return ZbWinLivePrivacyController::Instance().IsActive() ? 1 : 0;
}

__declspec(dllexport) int32_t zb_win_live_privacy_recover_backup() {
    // Ensure no orphaned display blanking state remains on startup.
    ZbWinLivePrivacyController::Instance().Disable();
    return 0;
}

}  // extern "C"
