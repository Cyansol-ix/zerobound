#ifndef ZB_WIN_AV_INTERNAL_H
#define ZB_WIN_AV_INTERNAL_H

#include "zb_native_win.h"

#include <atomic>
#include <cstdint>
#include <cstring>

namespace zb::win::av {

constexpr uint8_t kPixFmtBgra8 = 0;
constexpr uint8_t kPixFmtRgba8 = 1;
constexpr uint8_t kPixFmtNv12 = 2;
constexpr uint8_t kPixFmtP010 = 3;
constexpr uint8_t kPixFmtRgb10A2 = 4;
constexpr uint8_t kPixFmtYuv444 = 5;

constexpr uint8_t kColorSpaceBt709Limited = 0;
constexpr uint8_t kColorSpaceBt709Full = 1;
constexpr uint8_t kColorSpaceBt2020Pq = 2;

}  // namespace zb::win::av

#ifdef _WIN32

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <objbase.h>
#include <propidl.h>
#include <d3d11.h>
#include <d3d11_1.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <dxgi1_3.h>
#include <dxgi1_4.h>
#include <dxgi1_5.h>
#include <dxgi1_6.h>
#include <unknwn.h>

namespace zb::win::av {

template <typename T>
class ZbComPtr {
public:
    ZbComPtr() noexcept = default;
    ~ZbComPtr() noexcept { Reset(); }

    ZbComPtr(const ZbComPtr&) = delete;
    ZbComPtr& operator=(const ZbComPtr&) = delete;

    ZbComPtr(ZbComPtr&& other) noexcept : ptr_(other.ptr_) {
        other.ptr_ = nullptr;
    }

    ZbComPtr& operator=(ZbComPtr&& other) noexcept {
        if (this != &other) {
            Reset();
            ptr_ = other.ptr_;
            other.ptr_ = nullptr;
        }
        return *this;
    }

    void Reset(T* p = nullptr) noexcept {
        if (ptr_ != nullptr) {
            ptr_->Release();
        }
        ptr_ = p;
    }

    T* Detach() noexcept {
        T* tmp = ptr_;
        ptr_ = nullptr;
        return tmp;
    }

    T* Get() const noexcept { return ptr_; }
    T* operator->() const noexcept { return ptr_; }
    explicit operator bool() const noexcept { return ptr_ != nullptr; }

    T** Put() noexcept {
        Reset();
        return &ptr_;
    }

    void** PutVoid() noexcept {
        Reset();
        return reinterpret_cast<void**>(&ptr_);
    }

private:
    T* ptr_ = nullptr;
};

inline uint64_t ZbQpcNowUs() noexcept {
    static LARGE_INTEGER s_freq = []() noexcept {
        LARGE_INTEGER f{};
        QueryPerformanceFrequency(&f);
        return f;
    }();
    LARGE_INTEGER now{};
    QueryPerformanceCounter(&now);
    if (s_freq.QuadPart <= 0) {
        return 0;
    }
    return static_cast<uint64_t>(
        (static_cast<long double>(now.QuadPart) * 1000000.0L) /
        static_cast<long double>(s_freq.QuadPart)
    );
}

inline ZbWinStatus ZbHresultToStatus(HRESULT hr) noexcept {
    if (SUCCEEDED(hr)) {
        return ZB_WIN_OK;
    }
    switch (hr) {
        case DXGI_ERROR_WAIT_TIMEOUT:
            return ZB_WIN_ERR_TIMEOUT;
        case DXGI_ERROR_ACCESS_LOST:
            return ZB_WIN_ERR_ACCESS_LOST;
        case DXGI_ERROR_DEVICE_REMOVED:
        case DXGI_ERROR_DEVICE_RESET:
        case DXGI_ERROR_DEVICE_HUNG:
            return ZB_WIN_ERR_DEVICE_LOST;
        case DXGI_ERROR_UNSUPPORTED:
        case E_NOTIMPL:
            return ZB_WIN_ERR_UNSUPPORTED;
        case E_OUTOFMEMORY:
            return ZB_WIN_ERR_OUT_OF_MEMORY;
        case E_INVALIDARG:
            return ZB_WIN_ERR_INVALID_ARG;
        default:
            return ZB_WIN_ERR_INTERNAL;
    }
}

inline uint64_t ZbPackLuid(LUID luid) noexcept {
    return (static_cast<uint64_t>(static_cast<uint32_t>(luid.HighPart)) << 32) |
           static_cast<uint64_t>(static_cast<uint32_t>(luid.LowPart));
}

struct ZbComScope {
    HRESULT hr = E_FAIL;
    bool initialized = false;

    explicit ZbComScope(DWORD coinit = COINIT_MULTITHREADED) noexcept {
        hr = CoInitializeEx(nullptr, coinit);
        initialized = (hr == S_OK || hr == S_FALSE);
    }

    ~ZbComScope() noexcept {
        if (initialized) {
            CoUninitialize();
        }
    }

    ZbComScope(const ZbComScope&) = delete;
    ZbComScope& operator=(const ZbComScope&) = delete;
};

}  // namespace zb::win::av

#endif  // _WIN32

#endif  // ZB_WIN_AV_INTERNAL_H
