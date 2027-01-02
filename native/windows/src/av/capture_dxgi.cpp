#include "zb_av_internal.h"

#ifdef _WIN32

#include <algorithm>
#include <array>
#include <cwchar>
#include <new>
#include <vector>

namespace {

using zb::win::av::ZbComPtr;
using zb::win::av::ZbComScope;
using zb::win::av::ZbHresultToStatus;
using zb::win::av::ZbPackLuid;
using zb::win::av::ZbQpcNowUs;

constexpr uint32_t kPoolSize = 2;
constexpr uint32_t kMaxMetaRects = 64;
constexpr uint32_t kMaxOutDirtyRects = 8;
constexpr uint32_t kDdaFailThresholdForWgc = 3;
constexpr uint32_t kMaxConsecutiveTdrRebuilds = 3;

// WinRT / WGC COM ABI declarations for dynamic LoadLibrary binding (no static runtimeobject.lib needed).
using ZbHstring = void*;
struct ZbHstringHeader {
    union {
        void* Reserved1;
        char Reserved2[24];
    } Reserved;
};

using PfnRoGetActivationFactory = HRESULT(WINAPI*)(ZbHstring, REFIID, void**);
using PfnWindowsCreateStringReference = HRESULT(WINAPI*)(PCWSTR, UINT32, ZbHstringHeader*, ZbHstring*);
using PfnCreateDirect3D11DeviceFromDXGIDevice = HRESULT(WINAPI*)(IDXGIDevice*, IUnknown**);

// IGraphicsCaptureItemInterop: {3628E81B-3CAC-4C60-B7F4-23CE0E0C3356}
constexpr GUID kIidIGraphicsCaptureItemInterop = {
    0x3628E81B, 0x3CAC, 0x4C60, {0xB7, 0xF4, 0x23, 0xCE, 0x0E, 0x0C, 0x33, 0x56}
};
// IGraphicsCaptureItem: {79C3F95B-31F7-4EC2-A464-632EF5D30760}
constexpr GUID kIidIGraphicsCaptureItem = {
    0x79C3F95B, 0x31F7, 0x4EC2, {0xA4, 0x64, 0x63, 0x2E, 0xF5, 0xD3, 0x07, 0x60}
};
// IDirect3D11CaptureFramePoolStatics2: {589B103F-6BBC-5DF5-A991-02E28B3B66D5}
constexpr GUID kIidIDirect3D11CaptureFramePoolStatics2 = {
    0x589B103F, 0x6BBC, 0x5DF5, {0xA9, 0x91, 0x02, 0xE2, 0x8B, 0x3B, 0x66, 0xD5}
};
// IDirect3DDxgiInterfaceAccess: {A9B3D012-3DF2-4EE3-B8D1-8695F457D3C1}
constexpr GUID kIidIDirect3DDxgiInterfaceAccess = {
    0xA9B3D012, 0x3DF2, 0x4EE3, {0xB8, 0xD1, 0x86, 0x95, 0xF4, 0x57, 0xD3, 0xC1}
};

struct DECLSPEC_UUID("3628E81B-3CAC-4C60-B7F4-23CE0E0C3356") ZbIGraphicsCaptureItemInterop : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE CreateForWindow(HWND window, REFIID riid, void** result) = 0;
    virtual HRESULT STDMETHODCALLTYPE CreateForMonitor(HMONITOR monitor, REFIID riid, void** result) = 0;
};

struct DECLSPEC_UUID("A9B3D012-3DF2-4EE3-B8D1-8695F457D3C1") ZbIDirect3DDxgiInterfaceAccess : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetInterface(REFIID iid, void** p) = 0;
};

struct ZbWgcSizeInt32 {
    int32_t Width;
    int32_t Height;
};

// Minimal IInspectable vtable offsets for IDirect3D11CaptureFramePoolStatics2, FramePool, Session, Frame.
struct ZbIInspectable : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetIids(ULONG*, IID**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetRuntimeClassName(ZbHstring*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetTrustLevel(int*) = 0;
};

struct ZbIDirect3D11CaptureFramePool : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE Recreate(IUnknown* device, int pixel_format, int32_t num_buffers, ZbWgcSizeInt32 size) = 0;
    virtual HRESULT STDMETHODCALLTYPE TryGetNextFrame(IUnknown** result) = 0;
    virtual HRESULT STDMETHODCALLTYPE add_FrameArrived(IUnknown* handler, int64_t* token) = 0;
    virtual HRESULT STDMETHODCALLTYPE remove_FrameArrived(int64_t token) = 0;
    virtual HRESULT STDMETHODCALLTYPE CreateCaptureSession(IUnknown* item, IUnknown** result) = 0;
    virtual HRESULT STDMETHODCALLTYPE get_DispatcherQueue(IUnknown** value) = 0;
};

struct ZbIDirect3D11CaptureFramePoolStatics2 : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE CreateFreeThreaded(
        IUnknown* device,
        int pixel_format,
        int32_t num_buffers,
        ZbWgcSizeInt32 size,
        ZbIDirect3D11CaptureFramePool** result
    ) = 0;
};

struct ZbIDirect3D11CaptureFrame : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE get_Surface(IUnknown** value) = 0;
    virtual HRESULT STDMETHODCALLTYPE get_SystemRelativeTime(int64_t* value) = 0;
    virtual HRESULT STDMETHODCALLTYPE get_ContentSize(ZbWgcSizeInt32* value) = 0;
};

struct ZbIGraphicsCaptureSession : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE StartCapture() = 0;
};

struct ZbIGraphicsCaptureSession2 : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE get_IsCursorCaptureEnabled(boolean* value) = 0;
    virtual HRESULT STDMETHODCALLTYPE put_IsCursorCaptureEnabled(boolean value) = 0;
};

struct ZbIGraphicsCaptureSession3 : ZbIInspectable {
    virtual HRESULT STDMETHODCALLTYPE get_IsBorderRequired(boolean* value) = 0;
    virtual HRESULT STDMETHODCALLTYPE put_IsBorderRequired(boolean value) = 0;
};

struct ZbWgcFallbackHooks {
    HMODULE combase_dll = nullptr;
    HMODULE d3d11_dll = nullptr;
    PfnRoGetActivationFactory ro_get_activation_factory = nullptr;
    PfnWindowsCreateStringReference win_create_string_ref = nullptr;
    PfnCreateDirect3D11DeviceFromDXGIDevice create_winrt_d3d11_device = nullptr;

    ZbComPtr<IUnknown> winrt_d3d_device;
    ZbComPtr<IUnknown> capture_item;
    ZbComPtr<ZbIDirect3D11CaptureFramePool> frame_pool;
    ZbComPtr<ZbIGraphicsCaptureSession> session;
    bool active = false;
    bool cursor_stripped = false;

    void Shutdown() noexcept {
        session.Reset();
        frame_pool.Reset();
        capture_item.Reset();
        winrt_d3d_device.Reset();
        active = false;
        cursor_stripped = false;
    }

    ~ZbWgcFallbackHooks() noexcept {
        Shutdown();
        if (combase_dll != nullptr) {
            FreeLibrary(combase_dll);
            combase_dll = nullptr;
        }
        if (d3d11_dll != nullptr) {
            FreeLibrary(d3d11_dll);
            d3d11_dll = nullptr;
        }
    }

    bool EnsureSymbolsLoaded() noexcept {
        if (ro_get_activation_factory != nullptr &&
            win_create_string_ref != nullptr &&
            create_winrt_d3d11_device != nullptr) {
            return true;
        }
        if (combase_dll == nullptr) {
            combase_dll = LoadLibraryW(L"combase.dll");
        }
        if (d3d11_dll == nullptr) {
            d3d11_dll = LoadLibraryW(L"d3d11.dll");
        }
        if (combase_dll == nullptr || d3d11_dll == nullptr) {
            return false;
        }
        ro_get_activation_factory = reinterpret_cast<PfnRoGetActivationFactory>(
            GetProcAddress(combase_dll, "RoGetActivationFactory"));
        win_create_string_ref = reinterpret_cast<PfnWindowsCreateStringReference>(
            GetProcAddress(combase_dll, "WindowsCreateStringReference"));
        create_winrt_d3d11_device = reinterpret_cast<PfnCreateDirect3D11DeviceFromDXGIDevice>(
            GetProcAddress(d3d11_dll, "CreateDirect3D11DeviceFromDXGIDevice"));
        return ro_get_activation_factory != nullptr &&
               win_create_string_ref != nullptr &&
               create_winrt_d3d11_device != nullptr;
    }

    bool InitForMonitor(
        ID3D11Device* d3d_device,
        HMONITOR monitor,
        uint32_t width,
        uint32_t height,
        bool is_hdr
    ) noexcept {
        Shutdown();
        if (d3d_device == nullptr || monitor == nullptr || width == 0 || height == 0) {
            return false;
        }
        if (!EnsureSymbolsLoaded()) {
            return false;
        }

        ZbComPtr<IDXGIDevice> dxgi_dev;
        if (FAILED(d3d_device->QueryInterface(IID_PPV_ARGS(dxgi_dev.Put())))) {
            return false;
        }
        if (FAILED(create_winrt_d3d11_device(dxgi_dev.Get(), winrt_d3d_device.Put()))) {
            return false;
        }

        // GraphicsCaptureItem activation factory -> IGraphicsCaptureItemInterop::CreateForMonitor
        static constexpr wchar_t kItemClass[] = L"Windows.Graphics.Capture.GraphicsCaptureItem";
        ZbHstringHeader item_hdr{};
        ZbHstring item_hs = nullptr;
        if (FAILED(win_create_string_ref(
                kItemClass,
                static_cast<UINT32>(sizeof(kItemClass) / sizeof(wchar_t) - 1),
                &item_hdr,
                &item_hs))) {
            return false;
        }
        ZbComPtr<ZbIGraphicsCaptureItemInterop> item_interop;
        if (FAILED(ro_get_activation_factory(
                item_hs,
                kIidIGraphicsCaptureItemInterop,
                item_interop.PutVoid()))) {
            return false;
        }
        if (FAILED(item_interop->CreateForMonitor(
                monitor,
                kIidIGraphicsCaptureItem,
                capture_item.PutVoid()))) {
            return false;
        }

        // Direct3D11CaptureFramePool::CreateFreeThreaded
        static constexpr wchar_t kPoolClass[] = L"Windows.Graphics.Capture.Direct3D11CaptureFramePool";
        ZbHstringHeader pool_hdr{};
        ZbHstring pool_hs = nullptr;
        if (FAILED(win_create_string_ref(
                kPoolClass,
                static_cast<UINT32>(sizeof(kPoolClass) / sizeof(wchar_t) - 1),
                &pool_hdr,
                &pool_hs))) {
            return false;
        }
        ZbComPtr<ZbIDirect3D11CaptureFramePoolStatics2> pool_statics;
        if (FAILED(ro_get_activation_factory(
                pool_hs,
                kIidIDirect3D11CaptureFramePoolStatics2,
                pool_statics.PutVoid()))) {
            return false;
        }

        // DirectXPixelFormat::B8G8R8A8UIntNormalized = 87; R10G10B10A2UIntNormalized = 24
        const int dx_pix_fmt = is_hdr ? 24 : 87;
        const ZbWgcSizeInt32 sz{static_cast<int32_t>(width), static_cast<int32_t>(height)};
        if (FAILED(pool_statics->CreateFreeThreaded(
                winrt_d3d_device.Get(),
                dx_pix_fmt,
                2,
                sz,
                frame_pool.Put()))) {
            return false;
        }

        ZbComPtr<IUnknown> sess_unk;
        if (FAILED(frame_pool->CreateCaptureSession(capture_item.Get(), sess_unk.Put()))) {
            return false;
        }

        // IID_IGraphicsCaptureSession: {814E42A9-F70F-4AD7-939B-FDDCC6EB880D}
        constexpr GUID kIidSession = {
            0x814E42A9, 0xF70F, 0x4AD7, {0x93, 0x9B, 0xFD, 0xDC, 0xC6, 0xEB, 0x88, 0x0D}
        };
        if (FAILED(sess_unk->QueryInterface(kIidSession, session.PutVoid()))) {
            return false;
        }

        // Strip hardware cursor (Win10 2004+ Session2) and yellow border (Win11 21H2+ Session3)
        constexpr GUID kIidSession2 = {
            0x2C39AE40, 0x7D2E, 0x5044, {0x80, 0x4E, 0x8B, 0x67, 0x99, 0xD4, 0xCF, 0x9E}
        };
        ZbComPtr<ZbIGraphicsCaptureSession2> sess2;
        if (SUCCEEDED(sess_unk->QueryInterface(kIidSession2, sess2.PutVoid()))) {
            if (SUCCEEDED(sess2->put_IsCursorCaptureEnabled(FALSE))) {
                cursor_stripped = true;
            }
        }
        constexpr GUID kIidSession3 = {
            0xF2CDD966, 0x22AE, 0x5EA1, {0x95, 0x96, 0x3A, 0x28, 0x93, 0x44, 0xC3, 0xBE}
        };
        ZbComPtr<ZbIGraphicsCaptureSession3> sess3;
        if (SUCCEEDED(sess_unk->QueryInterface(kIidSession3, sess3.PutVoid()))) {
            (void)sess3->put_IsBorderRequired(FALSE);
        }

        if (FAILED(session->StartCapture())) {
            Shutdown();
            return false;
        }
        active = true;
        return true;
    }

    HRESULT TryAcquireTexture(ZbComPtr<ID3D11Texture2D>& out_tex, uint32_t& out_w, uint32_t& out_h) noexcept {
        if (!active || !frame_pool) {
            return DXGI_ERROR_ACCESS_LOST;
        }
        ZbComPtr<IUnknown> frame_unk;
        HRESULT hr = frame_pool->TryGetNextFrame(frame_unk.Put());
        if (FAILED(hr)) {
            return hr;
        }
        if (!frame_unk) {
            return DXGI_ERROR_WAIT_TIMEOUT;
        }
        // IID_IDirect3D11CaptureFrame: {FA50C623-38DA-4B32-ACF3-FA9734AD800E}
        constexpr GUID kIidFrame = {
            0xFA50C623, 0x38DA, 0x4B32, {0xAC, 0xF3, 0xFA, 0x97, 0x34, 0xAD, 0x80, 0x0E}
        };
        ZbComPtr<ZbIDirect3D11CaptureFrame> frame;
        hr = frame_unk->QueryInterface(kIidFrame, frame.PutVoid());
        if (FAILED(hr)) {
            return hr;
        }
        ZbWgcSizeInt32 sz{};
        if (SUCCEEDED(frame->get_ContentSize(&sz))) {
            out_w = sz.Width > 0 ? static_cast<uint32_t>(sz.Width) : 0;
            out_h = sz.Height > 0 ? static_cast<uint32_t>(sz.Height) : 0;
        }
        ZbComPtr<IUnknown> surface_unk;
        hr = frame->get_Surface(surface_unk.Put());
        if (FAILED(hr) || !surface_unk) {
            return FAILED(hr) ? hr : E_FAIL;
        }
        ZbComPtr<ZbIDirect3DDxgiInterfaceAccess> access;
        hr = surface_unk->QueryInterface(kIidIDirect3DDxgiInterfaceAccess, access.PutVoid());
        if (FAILED(hr)) {
            return hr;
        }
        return access->GetInterface(__uuidof(ID3D11Texture2D), out_tex.PutVoid());
    }
};

struct ZbSharedPoolSlot {
    ZbComPtr<ID3D11Texture2D> texture;
    ZbComPtr<IDXGIKeyedMutex> keyed_mutex;
    HANDLE shared_nt_handle = nullptr;
    bool in_use = false;

    void Reset() noexcept {
        if (shared_nt_handle != nullptr) {
            CloseHandle(shared_nt_handle);
            shared_nt_handle = nullptr;
        }
        keyed_mutex.Reset();
        texture.Reset();
        in_use = false;
    }

    ~ZbSharedPoolSlot() noexcept { Reset(); }
};

uint8_t MapDxgiFormatToZb(DXGI_FORMAT fmt) noexcept {
    switch (fmt) {
        case DXGI_FORMAT_NV12:
            return zb::win::av::kPixFmtNv12;
        case DXGI_FORMAT_P010:
            return zb::win::av::kPixFmtP010;
        case DXGI_FORMAT_AYUV:
            return zb::win::av::kPixFmtYuv444;
        case DXGI_FORMAT_R8G8B8A8_UNORM:
            return zb::win::av::kPixFmtRgba8;
        case DXGI_FORMAT_R10G10B10A2_UNORM:
            return zb::win::av::kPixFmtRgb10A2;
        case DXGI_FORMAT_B8G8R8A8_UNORM:
        default:
            return zb::win::av::kPixFmtBgra8;
    }
}

struct ZbWinCaptureContext {
    ZbComScope com_scope{COINIT_MULTITHREADED};
    uint32_t display_id = 0;
    uint32_t target_fps = 60;

    ZbComPtr<IDXGIFactory1> factory;
    ZbComPtr<IDXGIAdapter1> adapter;
    ZbComPtr<IDXGIOutput1> output1;
    ZbComPtr<ID3D11Device> device;
    ZbComPtr<ID3D11DeviceContext> context;
    ZbComPtr<IDXGIOutputDuplication> duplication;

    HMONITOR monitor_handle = nullptr;
    uint64_t adapter_luid = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    DXGI_FORMAT pool_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    bool is_hdr = false;
    uint64_t frame_seq = 0;
    uint32_t next_slot = 0;
    uint32_t dda_failures = 0;
    uint32_t consecutive_tdr_rebuilds = 0;
    uint64_t total_accumulated_os_drops = 0;
    uint64_t last_present_qpc = 0;
    bool raw_frame_locked = false;
    bool secure_desktop_gdi_active = false;
    uint64_t last_dda_recovery_probe_us = 0;
    int32_t desktop_left = 0;
    int32_t desktop_top = 0;
    HDESK initial_desk = nullptr;
    HDESK owned_desk = nullptr;
    std::vector<uint8_t> secure_gdi_pixels;

    std::array<ZbSharedPoolSlot, kPoolSize> pool{};
    std::array<RECT, kMaxMetaRects> dirty_scratch{};
    std::array<DXGI_OUTDUPL_MOVE_RECT, kMaxMetaRects> move_scratch{};
    ZbWgcFallbackHooks wgc_hooks{};

    ~ZbWinCaptureContext() noexcept {
        ReleaseSecureGdiScratch();
        if (owned_desk != nullptr) {
            if (initial_desk != nullptr && GetThreadDesktop(GetCurrentThreadId()) == owned_desk) {
                (void)SetThreadDesktop(initial_desk);
            }
            CloseDesktop(owned_desk);
            owned_desk = nullptr;
        }
    }

    void ReleaseSecureGdiScratch() noexcept {
        secure_gdi_pixels.clear();
        secure_gdi_pixels.shrink_to_fit();
    }

    static bool IsActiveInputDesktopSecure() noexcept {
        HDESK hdesk = OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS);
        if (hdesk == nullptr) {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        wchar_t name[128]{};
        DWORD needed = 0;
        bool secure = false;
        if (GetUserObjectInformationW(hdesk, UOI_NAME, name, sizeof(name), &needed) && needed >= 2) {
            secure = (_wcsicmp(name, L"Default") != 0);
        }
        CloseDesktop(hdesk);
        return secure;
    }

    bool BindCaptureThreadToInputDesktop() noexcept {
        HDESK hdesk = OpenInputDesktop(
            0, FALSE, DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP);
        if (hdesk == nullptr) {
            return false;
        }
        HDESK cur = GetThreadDesktop(GetCurrentThreadId());
        if (initial_desk == nullptr && cur != nullptr) {
            initial_desk = cur;
        }
        wchar_t cur_name[128]{};
        wchar_t new_name[128]{};
        DWORD n1 = 0;
        DWORD n2 = 0;
        if (cur != nullptr &&
            GetUserObjectInformationW(cur, UOI_NAME, cur_name, sizeof(cur_name), &n1) &&
            GetUserObjectInformationW(hdesk, UOI_NAME, new_name, sizeof(new_name), &n2) &&
            _wcsicmp(cur_name, new_name) == 0) {
            CloseDesktop(hdesk);
            return true;
        }
        if (SetThreadDesktop(hdesk)) {
            if (owned_desk != nullptr) {
                CloseDesktop(owned_desk);
            }
            owned_desk = hdesk;
            return true;
        }
        CloseDesktop(hdesk);
        return false;
    }

    // AGENTS.md §1.3.1 secure-desktop exemption: temporary compatible capture strictly during
    // Winlogon / UAC secure desktop lifetime when hardware DDA is unavailable, immediately exited
    // when Default desktop returns and InitDuplication() succeeds.
    bool CaptureSecureDesktopGdiToPoolSlot(ZbSharedPoolSlot& slot, uint32_t w, uint32_t h) noexcept {
        if (!device || !context || !slot.texture || w < 64 || h < 64) {
            return false;
        }
        (void)BindCaptureThreadToInputDesktop();
        HDC hdc_scr = GetDC(nullptr);
        if (hdc_scr == nullptr) {
            return false;
        }
        HDC hdc_mem = CreateCompatibleDC(hdc_scr);
        HBITMAP hbm = CreateCompatibleBitmap(hdc_scr, static_cast<int>(w), static_cast<int>(h));
        if (hdc_mem == nullptr || hbm == nullptr) {
            if (hbm != nullptr) DeleteObject(hbm);
            if (hdc_mem != nullptr) DeleteDC(hdc_mem);
            ReleaseDC(nullptr, hdc_scr);
            return false;
        }
        HGDIOBJ old = SelectObject(hdc_mem, hbm);
        BitBlt(
            hdc_mem, 0, 0, static_cast<int>(w), static_cast<int>(h),
            hdc_scr, desktop_left, desktop_top, SRCCOPY | CAPTUREBLT);
        SelectObject(hdc_mem, old);

        const size_t needed = static_cast<size_t>(w) * static_cast<size_t>(h) * 4u;
        if (secure_gdi_pixels.size() < needed) {
            try {
                secure_gdi_pixels.resize(needed);
            } catch (...) {
                DeleteObject(hbm);
                DeleteDC(hdc_mem);
                ReleaseDC(nullptr, hdc_scr);
                return false;
            }
        }
        BITMAPINFO bmi{};
        bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        bmi.bmiHeader.biWidth = static_cast<LONG>(w);
        bmi.bmiHeader.biHeight = -static_cast<LONG>(h);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        const int lines = GetDIBits(hdc_mem, hbm, 0, h, secure_gdi_pixels.data(), &bmi, DIB_RGB_COLORS);
        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(nullptr, hdc_scr);
        if (lines <= 0) {
            return false;
        }
        context->UpdateSubresource(slot.texture.Get(), 0, nullptr, secure_gdi_pixels.data(), w * 4u, 0);
        return true;
    }

    bool IsDeviceLost() const noexcept {
        if (!device) {
            return true;
        }
        return FAILED(device->GetDeviceRemovedReason());
    }

    void RefreshOutputColorSpace() noexcept {
        if (!output1) {
            return;
        }
        ZbComPtr<IDXGIOutput6> output6;
        if (SUCCEEDED(output1->QueryInterface(IID_PPV_ARGS(output6.Put())))) {
            DXGI_OUTPUT_DESC1 desc1{};
            if (SUCCEEDED(output6->GetDesc1(&desc1))) {
                is_hdr = (desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
            }
        }
    }

    void ShutdownDeviceResources() noexcept {
        if (raw_frame_locked && duplication) {
            (void)duplication->ReleaseFrame();
            raw_frame_locked = false;
        }
        duplication.Reset();
        wgc_hooks.Shutdown();
        ReleasePool();
        context.Reset();
        device.Reset();
        output1.Reset();
        adapter.Reset();
        factory.Reset();
    }

    HRESULT RecoverFromDeviceLost() noexcept {
        if (consecutive_tdr_rebuilds >= kMaxConsecutiveTdrRebuilds) {
            return DXGI_ERROR_DEVICE_REMOVED;
        }
        ++consecutive_tdr_rebuilds;
        ShutdownDeviceResources();
        HRESULT hr = InitDeviceAndOutput();
        if (FAILED(hr)) {
            return hr;
        }
        hr = InitDuplication();
        if (FAILED(hr)) {
            if (!wgc_hooks.InitForMonitor(device.Get(), monitor_handle, width, height, is_hdr)) {
                return hr;
            }
        }
        return S_OK;
    }

    void ReleasePool() noexcept {
        for (auto& slot : pool) {
            slot.Reset();
        }
    }

    HRESULT EnsurePool(uint32_t w, uint32_t h, DXGI_FORMAT fmt) noexcept {
        if (w == 0 || h == 0) {
            return E_INVALIDARG;
        }
        if (pool[0].texture && width == w && height == h && pool_format == fmt) {
            return S_OK;
        }
        ReleasePool();

        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = w;
        desc.Height = h;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = fmt;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;

        for (uint32_t i = 0; i < kPoolSize; ++i) {
            HRESULT hr = device->CreateTexture2D(&desc, nullptr, pool[i].texture.Put());
            if (FAILED(hr)) {
                // Retry without keyed mutex if driver rejects keyed mutex on this format
                desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
                hr = device->CreateTexture2D(&desc, nullptr, pool[i].texture.Put());
                if (FAILED(hr)) {
                    ReleasePool();
                    return hr;
                }
            }
            (void)pool[i].texture->QueryInterface(IID_PPV_ARGS(pool[i].keyed_mutex.Put()));

            ZbComPtr<IDXGIResource1> dxgi_res;
            if (SUCCEEDED(pool[i].texture->QueryInterface(IID_PPV_ARGS(dxgi_res.Put())))) {
                (void)dxgi_res->CreateSharedHandle(
                    nullptr,
                    DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE,
                    nullptr,
                    &pool[i].shared_nt_handle);
            }
            pool[i].in_use = false;
        }

        width = w;
        height = h;
        pool_format = fmt;
        return S_OK;
    }

    HRESULT InitDeviceAndOutput() noexcept {
        HRESULT hr = CreateDXGIFactory1(IID_PPV_ARGS(factory.Put()));
        if (FAILED(hr)) {
            return hr;
        }

        uint32_t current_idx = 0;
        ZbComPtr<IDXGIAdapter1> candidate_adapter;
        for (UINT a = 0; factory->EnumAdapters1(a, candidate_adapter.Put()) != DXGI_ERROR_NOT_FOUND; ++a) {
            ZbComPtr<IDXGIOutput> candidate_output;
            for (UINT o = 0; candidate_adapter->EnumOutputs(o, candidate_output.Put()) != DXGI_ERROR_NOT_FOUND; ++o) {
                if (current_idx == display_id) {
                    adapter = std::move(candidate_adapter);
                    hr = candidate_output->QueryInterface(IID_PPV_ARGS(output1.Put()));
                    if (FAILED(hr)) {
                        return hr;
                    }
                    DXGI_ADAPTER_DESC1 adesc{};
                    if (SUCCEEDED(adapter->GetDesc1(&adesc))) {
                        adapter_luid = ZbPackLuid(adesc.AdapterLuid);
                    }
                    DXGI_OUTPUT_DESC odesc{};
                    if (SUCCEEDED(candidate_output->GetDesc(&odesc))) {
                        monitor_handle = odesc.Monitor;
                        desktop_left = odesc.DesktopCoordinates.left;
                        desktop_top = odesc.DesktopCoordinates.top;
                        width = static_cast<uint32_t>(odesc.DesktopCoordinates.right - odesc.DesktopCoordinates.left);
                        height = static_cast<uint32_t>(odesc.DesktopCoordinates.bottom - odesc.DesktopCoordinates.top);
                    }
                    ZbComPtr<IDXGIOutput6> output6;
                    if (SUCCEEDED(candidate_output->QueryInterface(IID_PPV_ARGS(output6.Put())))) {
                        DXGI_OUTPUT_DESC1 desc1{};
                        if (SUCCEEDED(output6->GetDesc1(&desc1))) {
                            is_hdr = (desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                        }
                    }
                    goto found_output;
                }
                ++current_idx;
                candidate_output.Reset();
            }
            candidate_adapter.Reset();
        }
        return DXGI_ERROR_NOT_FOUND;

    found_output:
        static constexpr D3D_FEATURE_LEVEL kLevels[] = {
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
        };
        D3D_FEATURE_LEVEL chosen = D3D_FEATURE_LEVEL_11_0;
        hr = D3D11CreateDevice(
            adapter.Get(),
            D3D_DRIVER_TYPE_UNKNOWN,
            nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            kLevels,
            static_cast<UINT>(sizeof(kLevels) / sizeof(kLevels[0])),
            D3D11_SDK_VERSION,
            device.Put(),
            &chosen,
            context.Put());
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<ID3D11Multithread> mt;
        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(mt.Put())))) {
            mt->SetMultithreadProtected(TRUE);
        }
        return S_OK;
    }

    HRESULT InitDuplication() noexcept {
        if (raw_frame_locked && duplication) {
            (void)duplication->ReleaseFrame();
            raw_frame_locked = false;
        }
        duplication.Reset();
        if (!output1 || !device) {
            return E_FAIL;
        }

        // Prefer IDXGIOutput5::DuplicateOutput1 so HDR (R16G16B16A16F / R10G10B10A2) is captured cleanly.
        ZbComPtr<IDXGIOutput5> output5;
        if (SUCCEEDED(output1->QueryInterface(IID_PPV_ARGS(output5.Put())))) {
            static constexpr DXGI_FORMAT kFormats[] = {
                DXGI_FORMAT_R10G10B10A2_UNORM,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            };
            const UINT fmt_count = is_hdr ? 2u : 1u;
            const DXGI_FORMAT* fmt_ptr = is_hdr ? kFormats : &kFormats[1];
            HRESULT hr5 = output5->DuplicateOutput1(device.Get(), 0, fmt_count, fmt_ptr, duplication.Put());
            if (SUCCEEDED(hr5)) {
                return S_OK;
            }
        }
        return output1->DuplicateOutput(device.Get(), duplication.Put());
    }
};

}  // namespace

extern "C" {

ZbWinStatus zb_win_capture_create(uint32_t display_id, uint32_t target_fps, void** out_handle) {
    if (out_handle == nullptr || target_fps == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* ctx = new (std::nothrow) ZbWinCaptureContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }
    ctx->display_id = display_id;
    ctx->target_fps = target_fps;

    HRESULT hr = ctx->InitDeviceAndOutput();
    if (FAILED(hr)) {
        delete ctx;
        return ZbHresultToStatus(hr);
    }

    hr = ctx->InitDuplication();
    if (FAILED(hr)) {
        // Engage WGC fallback, or temporary secure-desktop compatible capture when starting on
        // Winlogon/UAC (AGENTS.md §1.3.1 exemption; auto-restores zero-copy DDA on Default return).
        if (!ctx->wgc_hooks.InitForMonitor(
                ctx->device.Get(),
                ctx->monitor_handle,
                ctx->width,
                ctx->height,
                ctx->is_hdr)) {
            if (ZbWinCaptureContext::IsActiveInputDesktopSecure()) {
                ctx->secure_desktop_gdi_active = true;
                ctx->last_dda_recovery_probe_us = ZbQpcNowUs();
            } else {
                delete ctx;
                return ZbHresultToStatus(hr);
            }
        }
    }

    *out_handle = ctx;
    return ZB_WIN_OK;
}

ZbWinStatus zb_win_capture_acquire(void* handle, uint32_t timeout_ms, ZbWinCapturedFrame* out_frame) {
    if (handle == nullptr || out_frame == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    std::memset(out_frame, 0, sizeof(*out_frame));

    auto* ctx = static_cast<ZbWinCaptureContext*>(handle);
    if (ctx->IsDeviceLost()) {
        HRESULT rec_hr = ctx->RecoverFromDeviceLost();
        if (FAILED(rec_hr)) {
            return ZbHresultToStatus(rec_hr);
        }
        return ZB_WIN_ERR_DEVICE_LOST;
    }
    const uint64_t start_us = ZbQpcNowUs();

    ZbComPtr<ID3D11Texture2D> src_tex;
    uint32_t src_w = ctx->width;
    uint32_t src_h = ctx->height;
    DXGI_FORMAT src_fmt = ctx->pool_format;
    uint32_t dirty_count = 0;
    bool cursor_included = false;
    bool used_secure_gdi = false;

    // Periodically probe returning to zero-copy DXGI DDA whenever WGC or secure-desktop fallback
    // is active, rebinding back to Default desktop and immediately reclaiming scratch memory.
    if ((ctx->wgc_hooks.active || ctx->secure_desktop_gdi_active) &&
        (start_us - ctx->last_dda_recovery_probe_us >= 250000ULL)) {
        ctx->last_dda_recovery_probe_us = start_us;
        if (!ZbWinCaptureContext::IsActiveInputDesktopSecure()) {
            (void)ctx->BindCaptureThreadToInputDesktop();
            if (SUCCEEDED(ctx->InitDuplication())) {
                ctx->wgc_hooks.Shutdown();
                ctx->secure_desktop_gdi_active = false;
                ctx->ReleaseSecureGdiScratch();
                ctx->dda_failures = 0;
            }
        }
    }

    if (ctx->secure_desktop_gdi_active) {
        src_w = ctx->width;
        src_h = ctx->height;
        src_fmt = DXGI_FORMAT_B8G8R8A8_UNORM;
        cursor_included = true;
        out_frame->dirty_rects[0] = ZbWinRect{0, 0, static_cast<int32_t>(src_w), static_cast<int32_t>(src_h)};
        dirty_count = 1;
        used_secure_gdi = true;
    } else if (ctx->wgc_hooks.active) {
        HRESULT wgc_hr = ctx->wgc_hooks.TryAcquireTexture(src_tex, src_w, src_h);
        if (FAILED(wgc_hr)) {
            if (ZbWinCaptureContext::IsActiveInputDesktopSecure()) {
                ctx->wgc_hooks.Shutdown();
                ctx->secure_desktop_gdi_active = true;
                ctx->last_dda_recovery_probe_us = start_us;
                return ZB_WIN_ERR_TIMEOUT;
            }
            if (wgc_hr == DXGI_ERROR_WAIT_TIMEOUT) {
                return ZB_WIN_ERR_TIMEOUT;
            }
            return ZbHresultToStatus(wgc_hr);
        }
        D3D11_TEXTURE2D_DESC tdesc{};
        src_tex->GetDesc(&tdesc);
        src_w = tdesc.Width;
        src_h = tdesc.Height;
        src_fmt = tdesc.Format;
        cursor_included = !ctx->wgc_hooks.cursor_stripped;
        // WGC captures whole frame delta without dirty rect metadata; mark full frame as dirty.
        out_frame->dirty_rects[0] = ZbWinRect{0, 0, static_cast<int32_t>(src_w), static_cast<int32_t>(src_h)};
        dirty_count = 1;
    } else {
        if (!ctx->duplication) {
            HRESULT init_hr = ctx->InitDuplication();
            if (FAILED(init_hr)) {
                if (ZbWinCaptureContext::IsActiveInputDesktopSecure()) {
                    ctx->secure_desktop_gdi_active = true;
                    ctx->last_dda_recovery_probe_us = start_us;
                    return ZB_WIN_ERR_TIMEOUT;
                }
                ++ctx->dda_failures;
                if (ctx->dda_failures >= kDdaFailThresholdForWgc) {
                    (void)ctx->wgc_hooks.InitForMonitor(
                        ctx->device.Get(),
                        ctx->monitor_handle,
                        ctx->width,
                        ctx->height,
                        ctx->is_hdr);
                }
                return ZbHresultToStatus(init_hr);
            }
        }

        DXGI_OUTDUPL_FRAME_INFO frame_info{};
        ZbComPtr<IDXGIResource> desktop_res;
        // For ultra-high-refresh streaming (200-240 Hz), clamp active polling wait to <= 3 ms
        // (preserving >= 50 ms power-saving timeouts requested during Idle0Fps).
        uint32_t effective_timeout_ms = timeout_ms;
        if (ctx->target_fps >= 200u && effective_timeout_ms > 3u && effective_timeout_ms < 50u) {
            effective_timeout_ms = 3u;
        }
        HRESULT hr = ctx->duplication->AcquireNextFrame(effective_timeout_ms, &frame_info, desktop_res.Put());
        if (FAILED(hr)) {
            if (hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET ||
                hr == DXGI_ERROR_DEVICE_HUNG || ctx->IsDeviceLost()) {
                (void)ctx->RecoverFromDeviceLost();
                return ZB_WIN_ERR_DEVICE_LOST;
            }
            if (hr == DXGI_ERROR_ACCESS_LOST || hr == E_ACCESSDENIED) {
                ctx->duplication.Reset();
                ctx->RefreshOutputColorSpace();
                if (ZbWinCaptureContext::IsActiveInputDesktopSecure()) {
                    ctx->secure_desktop_gdi_active = true;
                    ctx->last_dda_recovery_probe_us = start_us;
                    return ZB_WIN_ERR_TIMEOUT;
                }
                ++ctx->dda_failures;
                if (ctx->dda_failures >= kDdaFailThresholdForWgc) {
                    (void)ctx->wgc_hooks.InitForMonitor(
                        ctx->device.Get(),
                        ctx->monitor_handle,
                        ctx->width,
                        ctx->height,
                        ctx->is_hdr);
                }
            }
            return ZbHresultToStatus(hr);
        }
        ctx->raw_frame_locked = true;
        ctx->dda_failures = 0;
        ctx->consecutive_tdr_rebuilds = 0;

        // If LastPresentTime == 0, desktop image did not update (cursor-only update).
        // Release immediately and report timeout so caller triggers 0fps/cursor-only handling.
        if (frame_info.LastPresentTime.QuadPart == 0) {
            (void)ctx->duplication->ReleaseFrame();
            ctx->raw_frame_locked = false;
            return ZB_WIN_ERR_TIMEOUT;
        }
        if (frame_info.AccumulatedFrames > 1u) {
            ctx->total_accumulated_os_drops += static_cast<uint64_t>(frame_info.AccumulatedFrames - 1u);
        }
        ctx->last_present_qpc = static_cast<uint64_t>(frame_info.LastPresentTime.QuadPart);

        bool dirty_overflow = false;
        if (frame_info.TotalMetadataBufferSize > 0) {
            UINT dirty_bytes = 0;
            HRESULT dhr = ctx->duplication->GetFrameDirtyRects(
                static_cast<UINT>(ctx->dirty_scratch.size() * sizeof(RECT)),
                ctx->dirty_scratch.data(),
                &dirty_bytes);
            if (dhr == DXGI_ERROR_MORE_DATA) {
                dirty_overflow = true;
            } else if (SUCCEEDED(dhr) && dirty_bytes >= sizeof(RECT)) {
                const uint32_t total = static_cast<uint32_t>(dirty_bytes / sizeof(RECT));
                dirty_count = std::min(total, kMaxOutDirtyRects);
                for (uint32_t i = 0; i < dirty_count; ++i) {
                    const RECT& r = ctx->dirty_scratch[i];
                    out_frame->dirty_rects[i] = ZbWinRect{
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                    };
                }
            } else {
                UINT move_bytes = 0;
                HRESULT mhr = ctx->duplication->GetFrameMoveRects(
                    static_cast<UINT>(ctx->move_scratch.size() * sizeof(DXGI_OUTDUPL_MOVE_RECT)),
                    ctx->move_scratch.data(),
                    &move_bytes);
                if (mhr == DXGI_ERROR_MORE_DATA) {
                    dirty_overflow = true;
                } else if (SUCCEEDED(mhr) && move_bytes >= sizeof(DXGI_OUTDUPL_MOVE_RECT)) {
                    const uint32_t total = static_cast<uint32_t>(move_bytes / sizeof(DXGI_OUTDUPL_MOVE_RECT));
                    dirty_count = std::min(total, kMaxOutDirtyRects);
                    for (uint32_t i = 0; i < dirty_count; ++i) {
                        const RECT& r = ctx->move_scratch[i].DestinationRect;
                        out_frame->dirty_rects[i] = ZbWinRect{
                            r.left,
                            r.top,
                            r.right - r.left,
                            r.bottom - r.top,
                        };
                    }
                }
            }
        }

        hr = desktop_res->QueryInterface(IID_PPV_ARGS(src_tex.Put()));
        if (FAILED(hr) || !src_tex) {
            (void)ctx->duplication->ReleaseFrame();
            ctx->raw_frame_locked = false;
            return ZbHresultToStatus(FAILED(hr) ? hr : E_FAIL);
        }

        D3D11_TEXTURE2D_DESC tdesc{};
        src_tex->GetDesc(&tdesc);
        src_w = tdesc.Width;
        src_h = tdesc.Height;
        src_fmt = tdesc.Format;
        cursor_included = false;
        if (dirty_overflow && dirty_count == 0) {
            out_frame->dirty_rects[0] = ZbWinRect{0, 0, static_cast<int32_t>(src_w), static_cast<int32_t>(src_h)};
            dirty_count = 1;
        }
    }

    HRESULT pool_hr = ctx->EnsurePool(src_w, src_h, src_fmt);
    if (FAILED(pool_hr)) {
        if (ctx->raw_frame_locked && ctx->duplication) {
            (void)ctx->duplication->ReleaseFrame();
            ctx->raw_frame_locked = false;
        }
        return ZbHresultToStatus(pool_hr);
    }

    // Select a free slot in the 2-texture GPU ring pool.
    uint32_t chosen_idx = ctx->next_slot % kPoolSize;
    if (ctx->pool[chosen_idx].in_use) {
        chosen_idx = (chosen_idx + 1) % kPoolSize;
    }
    ctx->next_slot = (chosen_idx + 1) % kPoolSize;
    ZbSharedPoolSlot& slot = ctx->pool[chosen_idx];

    bool km_acquired = false;
    if (slot.keyed_mutex) {
        HRESULT km_hr = slot.keyed_mutex->AcquireSync(0, 16);
        if (km_hr != S_OK) {
            if (ctx->raw_frame_locked && ctx->duplication) {
                (void)ctx->duplication->ReleaseFrame();
                ctx->raw_frame_locked = false;
            }
            return ZB_WIN_ERR_TIMEOUT;
        }
        km_acquired = true;
    }
    if (used_secure_gdi) {
        if (!ctx->CaptureSecureDesktopGdiToPoolSlot(slot, src_w, src_h)) {
            if (km_acquired) {
                (void)slot.keyed_mutex->ReleaseSync(0);
            }
            return ZB_WIN_ERR_TIMEOUT;
        }
    } else {
        // Pure GPU-to-GPU copy (zero CPU readback), then immediately release DWM frame lock.
        ctx->context->CopyResource(slot.texture.Get(), src_tex.Get());
    }
    if (km_acquired) {
        (void)slot.keyed_mutex->ReleaseSync(1);
    }

    if (ctx->raw_frame_locked && ctx->duplication) {
        (void)ctx->duplication->ReleaseFrame();
        ctx->raw_frame_locked = false;
    }

    slot.in_use = true;
    slot.texture->AddRef();

    out_frame->d3d11_texture = slot.texture.Get();
    out_frame->shared_nt_handle = slot.shared_nt_handle;
    out_frame->subresource_index = 0;
    out_frame->keyed_mutex_key = slot.keyed_mutex ? 1ULL : 0ULL;
    out_frame->adapter_luid = ctx->adapter_luid;
    out_frame->width = src_w;
    out_frame->height = src_h;
    const bool frame_is_hdr = !used_secure_gdi && ctx->is_hdr;
    out_frame->pixel_format = MapDxgiFormatToZb(src_fmt);
    out_frame->color_space = frame_is_hdr ? zb::win::av::kColorSpaceBt2020Pq : zb::win::av::kColorSpaceBt709Full;
    out_frame->is_hdr = frame_is_hdr ? 1 : 0;
    out_frame->cursor_included = cursor_included ? 1 : 0;
    out_frame->capture_start_us = start_us;
    out_frame->capture_done_us = ZbQpcNowUs();
    out_frame->frame_seq = ++ctx->frame_seq;
    out_frame->dirty_rect_count = dirty_count;

    return ZB_WIN_OK;
}

void zb_win_capture_release_frame(void* handle, const ZbWinCapturedFrame* frame) {
    if (handle == nullptr || frame == nullptr) {
        return;
    }
    auto* ctx = static_cast<ZbWinCaptureContext*>(handle);
    if (frame->d3d11_texture != nullptr) {
        auto* tex = static_cast<ID3D11Texture2D*>(frame->d3d11_texture);
        for (auto& slot : ctx->pool) {
            if (slot.texture.Get() == tex) {
                if (slot.keyed_mutex) {
                    // Reset keyed mutex back to key 0 if consumer has not already consumed key 1.
                    if (slot.keyed_mutex->AcquireSync(1, 0) == S_OK) {
                        (void)slot.keyed_mutex->ReleaseSync(0);
                    }
                }
                slot.in_use = false;
                break;
            }
        }
        tex->Release();
    }
    if (ctx->raw_frame_locked && ctx->duplication) {
        (void)ctx->duplication->ReleaseFrame();
        ctx->raw_frame_locked = false;
    }
}

void zb_win_capture_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* ctx = static_cast<ZbWinCaptureContext*>(handle);
    ctx->ShutdownDeviceResources();
    delete ctx;
}

}  // extern "C"

#else  // !_WIN32

extern "C" {

ZbWinStatus zb_win_capture_create(uint32_t display_id, uint32_t target_fps, void** out_handle) {
    (void)display_id;
    (void)target_fps;
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_capture_acquire(void* handle, uint32_t timeout_ms, ZbWinCapturedFrame* out_frame) {
    (void)handle;
    (void)timeout_ms;
    (void)out_frame;
    return ZB_WIN_ERR_UNSUPPORTED;
}

void zb_win_capture_release_frame(void* handle, const ZbWinCapturedFrame* frame) {
    (void)handle;
    (void)frame;
}

void zb_win_capture_destroy(void* handle) {
    (void)handle;
}

}  // extern "C"

#endif  // _WIN32
