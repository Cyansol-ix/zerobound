#include "zb_idd_ioctl.h"
#include "edid_builder.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <mutex>

#if defined(_WIN32) && defined(ZB_IDD_BUILD_UMDF_DRIVER)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <wdf.h>
#include <IddCx.h>
#include <d3d11_2.h>
#include <dxgi1_5.h>
#include <wrl/client.h>
#include <thread>
#endif

namespace zb::idd {

struct VirtualMonitorSlot {
    bool active = false;
    uint32_t monitor_id = 0;
    uint32_t connector_index = 0;
    uint32_t flags = ZB_IDD_FLAG_NONE;
    uint32_t physical_width_mm = 0;
    uint32_t physical_height_mm = 0;
    uint32_t mode_count = 0;
    std::array<ZbIddDisplayMode, ZB_IDD_MAX_MODES_PER_MONITOR> modes{};
    uint32_t active_width = 0;
    uint32_t active_height = 0;
    uint32_t active_refresh_hz = 0;
    uint32_t dpi_scale_pct = 100;
    uint32_t edid_len = 0;
    std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES> edid{};
    std::atomic<uint64_t> swapchain_frame_count{0};
};

inline bool validate_display_mode(const ZbIddDisplayMode& mode) noexcept {
    if (mode.width < ZB_IDD_MIN_WIDTH || mode.width > ZB_IDD_MAX_WIDTH ||
        mode.height < ZB_IDD_MIN_HEIGHT || mode.height > ZB_IDD_MAX_HEIGHT ||
        mode.refresh_hz < ZB_IDD_MIN_REFRESH_HZ || mode.refresh_hz > ZB_IDD_MAX_REFRESH_HZ) {
        return false;
    }
    if ((mode.width & 1u) != 0u || (mode.height & 1u) != 0u) {
        return false; // Require even dimensions for YUV/NV12/P010 hardware encoder pipelines
    }
    if (mode.dpi_scale_pct != 0u && (mode.dpi_scale_pct < 100u || mode.dpi_scale_pct > 400u)) {
        return false;
    }
    return true;
}

class DriverCore {
public:
    DriverCore() noexcept = default;

    void set_adapter_luid(uint32_t low, int32_t high) noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        adapter_luid_low_ = low;
        adapter_luid_high_ = high;
    }

    void get_adapter_luid(uint32_t& out_low, int32_t& out_high) const noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        out_low = adapter_luid_low_;
        out_high = adapter_luid_high_;
    }

    bool add_monitor(
        const ZbIddAddMonitorRequest& req,
        ZbIddAddMonitorResponse& out_resp,
        uint32_t& out_slot_index
    ) noexcept {
        if (req.protocol_version != ZB_IDD_PROTOCOL_VERSION ||
            req.mode_count == 0u || req.mode_count > ZB_IDD_MAX_MODES_PER_MONITOR) {
            return false;
        }
        for (uint32_t i = 0; i < req.mode_count; ++i) {
            if (!validate_display_mode(req.modes[i])) {
                return false;
            }
        }

        std::lock_guard<std::mutex> lock(mutex_);
        uint32_t slot_idx = ZB_IDD_MAX_MONITORS;
        if (req.connector_index == ZB_IDD_CONNECTOR_AUTO) {
            for (uint32_t i = 0; i < ZB_IDD_MAX_MONITORS; ++i) {
                if (!slots_[i].active) {
                    slot_idx = i;
                    break;
                }
            }
        } else if (req.connector_index < ZB_IDD_MAX_MONITORS && !slots_[req.connector_index].active) {
            slot_idx = req.connector_index;
        }

        if (slot_idx >= ZB_IDD_MAX_MONITORS) {
            return false;
        }

        VirtualMonitorSlot& slot = slots_[slot_idx];
        std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES> edid_buf{};
        uint32_t edid_used = 0;

        if ((req.flags & ZB_IDD_FLAG_CUSTOM_EDID) != 0u &&
            (req.custom_edid_len == ZB_IDD_EDID_BASE_BYTES ||
             req.custom_edid_len == ZB_IDD_EDID_TOTAL_BYTES)) {
            if (edid_block_checksum_sum(req.custom_edid) != 0u) {
                return false;
            }
            if (req.custom_edid_len == ZB_IDD_EDID_TOTAL_BYTES &&
                edid_block_checksum_sum(req.custom_edid + ZB_IDD_EDID_BASE_BYTES) != 0u) {
                return false;
            }
            std::memcpy(edid_buf.data(), req.custom_edid, req.custom_edid_len);
            edid_used = req.custom_edid_len;
        } else {
            EdidBuildParams build_params{};
            build_params.connector_index = slot_idx;
            build_params.flags = req.flags;
            build_params.physical_width_mm = req.physical_width_mm;
            build_params.physical_height_mm = req.physical_height_mm;
            build_params.modes = req.modes;
            build_params.mode_count = req.mode_count;
            if (!build_edid_14_cta861(build_params, edid_buf)) {
                return false;
            }
            edid_used = ZB_IDD_EDID_TOTAL_BYTES;
        }

        const uint32_t assigned_id = next_monitor_id_++;
        slot.active = true;
        slot.monitor_id = assigned_id;
        slot.connector_index = slot_idx;
        slot.flags = req.flags;
        slot.physical_width_mm = req.physical_width_mm;
        slot.physical_height_mm = req.physical_height_mm;
        slot.mode_count = req.mode_count;
        for (uint32_t i = 0; i < req.mode_count; ++i) {
            slot.modes[i] = req.modes[i];
        }
        slot.active_width = req.modes[0].width;
        slot.active_height = req.modes[0].height;
        slot.active_refresh_hz = req.modes[0].refresh_hz;
        slot.dpi_scale_pct = (req.modes[0].dpi_scale_pct != 0u)
            ? req.modes[0].dpi_scale_pct
            : (((req.flags & ZB_IDD_FLAG_HIDPI) != 0u) ? 200u : 100u);
        slot.edid = edid_buf;
        slot.edid_len = edid_used;
        slot.swapchain_frame_count.store(0u, std::memory_order_release);

        out_resp.protocol_version = ZB_IDD_PROTOCOL_VERSION;
        out_resp.connector_index = slot_idx;
        out_resp.monitor_id = assigned_id;
        out_resp.edid_bytes_used = edid_used;
        out_resp.adapter_luid_low = adapter_luid_low_;
        out_resp.adapter_luid_high = adapter_luid_high_;
        out_slot_index = slot_idx;
        return true;
    }

    bool remove_monitor(uint32_t monitor_id, uint32_t& out_slot_index) noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        for (uint32_t i = 0; i < ZB_IDD_MAX_MONITORS; ++i) {
            if (slots_[i].active && slots_[i].monitor_id == monitor_id) {
                slots_[i].active = false;
                slots_[i].monitor_id = 0;
                slots_[i].mode_count = 0;
                slots_[i].edid_len = 0;
                slots_[i].swapchain_frame_count.store(0u, std::memory_order_release);
                out_slot_index = i;
                return true;
            }
        }
        return false;
    }

    bool update_modes(const ZbIddUpdateModesRequest& req, uint32_t& out_slot_index) noexcept {
        if (req.protocol_version != ZB_IDD_PROTOCOL_VERSION ||
            req.mode_count == 0u || req.mode_count > ZB_IDD_MAX_MODES_PER_MONITOR) {
            return false;
        }
        for (uint32_t i = 0; i < req.mode_count; ++i) {
            if (!validate_display_mode(req.modes[i])) {
                return false;
            }
        }

        std::lock_guard<std::mutex> lock(mutex_);
        for (uint32_t i = 0; i < ZB_IDD_MAX_MONITORS; ++i) {
            VirtualMonitorSlot& slot = slots_[i];
            if (slot.active && slot.monitor_id == req.monitor_id) {
                std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES> new_edid{};
                EdidBuildParams bp{};
                bp.connector_index = i;
                bp.flags = req.flags;
                bp.physical_width_mm = slot.physical_width_mm;
                bp.physical_height_mm = slot.physical_height_mm;
                bp.modes = req.modes;
                bp.mode_count = req.mode_count;
                if (!build_edid_14_cta861(bp, new_edid)) {
                    return false;
                }

                slot.flags = req.flags;
                slot.mode_count = req.mode_count;
                for (uint32_t m = 0; m < req.mode_count; ++m) {
                    slot.modes[m] = req.modes[m];
                }
                slot.active_width = req.modes[0].width;
                slot.active_height = req.modes[0].height;
                slot.active_refresh_hz = req.modes[0].refresh_hz;
                slot.dpi_scale_pct = (req.modes[0].dpi_scale_pct != 0u)
                    ? req.modes[0].dpi_scale_pct
                    : slot.dpi_scale_pct;
                slot.edid = new_edid;
                slot.edid_len = ZB_IDD_EDID_TOTAL_BYTES;
                out_slot_index = i;
                return true;
            }
        }
        return false;
    }

    void query_state(ZbIddQueryStateResponse& out_state) const noexcept {
        std::memset(&out_state, 0, sizeof(out_state));
        std::lock_guard<std::mutex> lock(mutex_);
        out_state.protocol_version = ZB_IDD_PROTOCOL_VERSION;
        out_state.driver_version_major = ZB_IDD_DRIVER_VERSION_MAJOR;
        out_state.driver_version_minor = ZB_IDD_DRIVER_VERSION_MINOR;
        out_state.max_monitors = ZB_IDD_MAX_MONITORS;
        out_state.adapter_luid_low = adapter_luid_low_;
        out_state.adapter_luid_high = adapter_luid_high_;

        uint32_t active_cnt = 0;
        for (uint32_t i = 0; i < ZB_IDD_MAX_MONITORS; ++i) {
            const VirtualMonitorSlot& slot = slots_[i];
            ZbIddMonitorInfo& dst = out_state.monitors[i];
            dst.monitor_id = slot.monitor_id;
            dst.connector_index = i;
            dst.active = slot.active ? 1u : 0u;
            dst.flags = slot.flags;
            dst.active_width = slot.active_width;
            dst.active_height = slot.active_height;
            dst.active_refresh_hz = slot.active_refresh_hz;
            dst.dpi_scale_pct = slot.dpi_scale_pct;
            dst.swapchain_frame_count = slot.swapchain_frame_count.load(std::memory_order_acquire);
            if (slot.active) {
                ++active_cnt;
            }
        }
        out_state.active_monitor_count = active_cnt;
    }

    bool copy_slot_edid(
        uint32_t slot_idx,
        std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES>& out_edid,
        uint32_t& out_len
    ) const noexcept {
        if (slot_idx >= ZB_IDD_MAX_MONITORS) {
            return false;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        if (!slots_[slot_idx].active) {
            return false;
        }
        out_edid = slots_[slot_idx].edid;
        out_len = slots_[slot_idx].edid_len;
        return true;
    }

    bool copy_slot_modes(
        uint32_t slot_idx,
        std::array<ZbIddDisplayMode, ZB_IDD_MAX_MODES_PER_MONITOR>& out_modes,
        uint32_t& out_count
    ) const noexcept {
        if (slot_idx >= ZB_IDD_MAX_MONITORS) {
            return false;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        if (!slots_[slot_idx].active) {
            return false;
        }
        out_modes = slots_[slot_idx].modes;
        out_count = slots_[slot_idx].mode_count;
        return true;
    }

    void record_committed_mode(uint32_t slot_idx, uint32_t w, uint32_t h, uint32_t hz) noexcept {
        if (slot_idx >= ZB_IDD_MAX_MONITORS) {
            return;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        if (slots_[slot_idx].active) {
            slots_[slot_idx].active_width = w;
            slots_[slot_idx].active_height = h;
            slots_[slot_idx].active_refresh_hz = hz;
        }
    }

    void note_swapchain_frame(uint32_t slot_idx) noexcept {
        if (slot_idx < ZB_IDD_MAX_MONITORS) {
            slots_[slot_idx].swapchain_frame_count.fetch_add(1u, std::memory_order_relaxed);
        }
    }

private:
    mutable std::mutex mutex_;
    std::array<VirtualMonitorSlot, ZB_IDD_MAX_MONITORS> slots_{};
    uint32_t next_monitor_id_ = 1001u;
    uint32_t adapter_luid_low_ = 0u;
    int32_t adapter_luid_high_ = 0;
};

#if defined(_WIN32) && defined(ZB_IDD_BUILD_UMDF_DRIVER)

using Microsoft::WRL::ComPtr;

// ----------------------------------------------------------------------------
// Zero-Copy DXGI SwapChain Processor (VRAM-resident, zero CPU pixel readback)
// ----------------------------------------------------------------------------
class SwapChainProcessor {
public:
    SwapChainProcessor(
        IDDCX_SWAPCHAIN swapchain,
        HANDLE available_event,
        LUID render_adapter_luid,
        DriverCore* core,
        uint32_t slot_index
    ) noexcept
        : swapchain_(swapchain),
          available_event_(available_event),
          render_adapter_luid_(render_adapter_luid),
          core_(core),
          slot_index_(slot_index) {}

    bool start() noexcept {
        if (stop_event_ != nullptr || worker_.joinable()) {
            return true;
        }
        stop_event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        if (stop_event_ == nullptr) {
            return false;
        }
        try {
            worker_ = std::thread([this]() noexcept { run_loop(); });
        } catch (...) {
            CloseHandle(stop_event_);
            stop_event_ = nullptr;
            return false;
        }
        return true;
    }

    ~SwapChainProcessor() noexcept {
        if (stop_event_ != nullptr) {
            SetEvent(stop_event_);
        }
        if (worker_.joinable()) {
            worker_.join();
        }
        if (stop_event_ != nullptr) {
            CloseHandle(stop_event_);
            stop_event_ = nullptr;
        }
    }

    SwapChainProcessor(const SwapChainProcessor&) = delete;
    SwapChainProcessor& operator=(const SwapChainProcessor&) = delete;

private:
    bool init_d3d11_device(ComPtr<IDXGIDevice>& out_dxgi_device) noexcept {
        ComPtr<IDXGIFactory5> factory;
        if (FAILED(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)))) {
            return false;
        }
        ComPtr<IDXGIAdapter1> adapter;
        if (FAILED(factory->EnumAdapterByLuid(render_adapter_luid_, IID_PPV_ARGS(&adapter)))) {
            if (FAILED(factory->EnumAdapters1(0, &adapter))) {
                return false;
            }
        }
        ComPtr<ID3D11Device> device;
        ComPtr<ID3D11DeviceContext> context;
        const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
        const HRESULT hr = D3D11CreateDevice(
            adapter.Get(),
            D3D_DRIVER_TYPE_UNKNOWN,
            nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            levels,
            static_cast<UINT>(std::size(levels)),
            D3D11_SDK_VERSION,
            &device,
            nullptr,
            &context
        );
        if (FAILED(hr) || !device) {
            return false;
        }
        return SUCCEEDED(device.As(&out_dxgi_device));
    }

    void run_loop() noexcept {
        ComPtr<IDXGIDevice> dxgi_device;
        if (!init_d3d11_device(dxgi_device)) {
            return;
        }

        IDARG_IN_SWAPCHAINSETDEVICE set_device{};
        set_device.pDevice = dxgi_device.Get();
        if (FAILED(IddCxSwapChainSetDevice(swapchain_, &set_device))) {
            return;
        }

        HANDLE wait_handles[2] = {available_event_, stop_event_};
        for (;;) {
            const DWORD wait_res = WaitForMultipleObjects(2, wait_handles, FALSE, 100);
            if (wait_res == WAIT_OBJECT_0 + 1 || wait_res == WAIT_FAILED) {
                break;
            }
            if (wait_res != WAIT_OBJECT_0) {
                continue;
            }

            // Strictly zero-copy: acquire DXGI VRAM surface directly and signal
            // frame completion immediately so DWM/DXGI Desktop Duplication consumes
            // the GPU surface without any staging texture or CPU readback.
            IDARG_OUT_RELEASEANDACQUIREBUFFER buffer_out{};
            const HRESULT acquire_hr = IddCxSwapChainReleaseAndAcquireBuffer(swapchain_, &buffer_out);
            if (acquire_hr == E_PENDING) {
                continue;
            }
            if (FAILED(acquire_hr)) {
                break;
            }

            if (core_ != nullptr) {
                core_->note_swapchain_frame(slot_index_);
            }

            if (buffer_out.MetaData.pSurface != nullptr) {
                buffer_out.MetaData.pSurface->Release();
            }

            const HRESULT finish_hr = IddCxSwapChainFinishedProcessingFrame(swapchain_);
            if (FAILED(finish_hr)) {
                break;
            }
        }
    }

    IDDCX_SWAPCHAIN swapchain_ = nullptr;
    HANDLE available_event_ = nullptr;
    HANDLE stop_event_ = nullptr;
    LUID render_adapter_luid_{};
    DriverCore* core_ = nullptr;
    uint32_t slot_index_ = 0;
    std::thread worker_;
};

struct MonitorContext {
    DriverCore* core = nullptr;
    uint32_t slot_index = 0;
    SwapChainProcessor* swapchain_processor = nullptr;
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext, get_monitor_context);

struct DeviceContext {
    WDFDEVICE wdf_device = nullptr;
    IDDCX_ADAPTER idd_adapter = nullptr;
    DriverCore* core = nullptr;
    std::array<IDDCX_MONITOR, ZB_IDD_MAX_MONITORS> idd_monitors{};
};
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext, get_device_context);

static void fill_signal_info(
    const ZbIddDisplayMode& mode,
    DISPLAYCONFIG_VIDEO_SIGNAL_INFO& out_signal
) noexcept {
    std::memset(&out_signal, 0, sizeof(out_signal));
    CvtTiming timing{};
    if (!compute_cvt_rbv2_timing(mode.width, mode.height, mode.refresh_hz, timing)) {
        return;
    }

    const uint32_t v_num = (mode.refresh_millihz != 0u) ? mode.refresh_millihz : mode.refresh_hz;
    const uint32_t v_den = (mode.refresh_millihz != 0u) ? 1000u : 1u;
    const uint32_t h_total = timing.h_active + timing.h_blank;
    const uint32_t v_total = timing.v_active + timing.v_blank;

    out_signal.pixelRate = timing.pixel_clock_hz;
    out_signal.hSyncFreq.Numerator = static_cast<UINT32>(
        (static_cast<uint64_t>(v_total) * v_num) / v_den
    );
    out_signal.hSyncFreq.Denominator = 1u;
    out_signal.vSyncFreq.Numerator = v_num;
    out_signal.vSyncFreq.Denominator = v_den;
    out_signal.activeSize.cx = mode.width;
    out_signal.activeSize.cy = mode.height;
    out_signal.totalSize.cx = h_total;
    out_signal.totalSize.cy = v_total;
    out_signal.AdditionalSignalInfo.vSyncFreqDivider = 0u;
    out_signal.AdditionalSignalInfo.videoStandard = 255u; // D3DKMDT_VSS_OTHER
    out_signal.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
}

static void evt_monitor_cleanup(WDFOBJECT object) noexcept {
    MonitorContext* mctx = get_monitor_context(object);
    if (mctx != nullptr && mctx->swapchain_processor != nullptr) {
        delete mctx->swapchain_processor;
        mctx->swapchain_processor = nullptr;
    }
}

static NTSTATUS create_idd_monitor_for_slot(
    DeviceContext* dev_ctx,
    uint32_t slot_idx,
    LUID* out_adapter_luid
) noexcept {
    if (dev_ctx == nullptr || dev_ctx->idd_adapter == nullptr || dev_ctx->core == nullptr) {
        return STATUS_INVALID_DEVICE_STATE;
    }

    std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES> edid{};
    uint32_t edid_len = 0;
    if (!dev_ctx->core->copy_slot_edid(slot_idx, edid, edid_len)) {
        return STATUS_NOT_FOUND;
    }

    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, MonitorContext);
    attrs.EvtCleanupCallback = evt_monitor_cleanup;

    IDDCX_MONITOR_INFO mon_info{};
    mon_info.Size = sizeof(mon_info);
    mon_info.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL;
    mon_info.ConnectorIndex = slot_idx;
    mon_info.MonitorDescription.Size = sizeof(mon_info.MonitorDescription);
    mon_info.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    mon_info.MonitorDescription.DataSize = edid_len;
    mon_info.MonitorDescription.pData = edid.data();
    CoCreateGuid(&mon_info.MonitorContainerId);

    IDARG_IN_MONITORCREATE mon_create{};
    mon_create.ObjectAttributes = &attrs;
    mon_create.pMonitorInfo = &mon_info;

    IDARG_OUT_MONITORCREATE mon_out{};
    NTSTATUS status = IddCxMonitorCreate(dev_ctx->idd_adapter, &mon_create, &mon_out);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    MonitorContext* mctx = get_monitor_context(mon_out.MonitorObject);
    mctx->core = dev_ctx->core;
    mctx->slot_index = slot_idx;
    mctx->swapchain_processor = nullptr;

    IDARG_OUT_MONITORARRIVAL arrival_out{};
    status = IddCxMonitorArrival(mon_out.MonitorObject, &arrival_out);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(mon_out.MonitorObject);
        return status;
    }

    dev_ctx->idd_monitors[slot_idx] = mon_out.MonitorObject;
    dev_ctx->core->set_adapter_luid(
        arrival_out.OsAdapterLuid.LowPart,
        arrival_out.OsAdapterLuid.HighPart
    );
    if (out_adapter_luid != nullptr) {
        *out_adapter_luid = arrival_out.OsAdapterLuid;
    }
    return STATUS_SUCCESS;
}

static NTSTATUS evt_adapter_init_finished(
    IDDCX_ADAPTER adapter,
    const IDARG_IN_ADAPTER_INIT_FINISHED* args
) noexcept {
    (void)adapter;
    return args->AdapterInitStatus;
}

static NTSTATUS evt_adapter_commit_modes(
    IDDCX_ADAPTER adapter,
    const IDARG_IN_COMMITMODES* args
) noexcept {
    (void)adapter;
    if (args == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    for (UINT i = 0; i < args->PathCount; ++i) {
        const IDDCX_PATH& path = args->pPaths[i];
        if ((path.Flags & IDDCX_PATH_FLAGS_ACTIVE) != 0 && path.MonitorObject != nullptr) {
            MonitorContext* mctx = get_monitor_context(path.MonitorObject);
            if (mctx != nullptr && mctx->core != nullptr) {
                const auto& sig = path.TargetVideoSignalInfo;
                const uint32_t hz = (sig.vSyncFreq.Denominator != 0u)
                    ? (sig.vSyncFreq.Numerator / sig.vSyncFreq.Denominator)
                    : 60u;
                mctx->core->record_committed_mode(
                    mctx->slot_index,
                    sig.activeSize.cx,
                    sig.activeSize.cy,
                    hz
                );
            }
        }
    }
    return STATUS_SUCCESS;
}

static NTSTATUS evt_monitor_get_default_description_modes(
    IDDCX_MONITOR monitor,
    const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* in_args,
    IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* out_args
) noexcept {
    MonitorContext* mctx = get_monitor_context(monitor);
    if (mctx == nullptr || mctx->core == nullptr || in_args == nullptr || out_args == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }

    std::array<ZbIddDisplayMode, ZB_IDD_MAX_MODES_PER_MONITOR> modes{};
    uint32_t count = 0;
    if (!mctx->core->copy_slot_modes(mctx->slot_index, modes, count)) {
        out_args->DefaultMonitorModeBufferOutputCount = 0;
        out_args->PreferredMonitorModeIdx = NO_PREFERRED_MODE;
        return STATUS_SUCCESS;
    }

    out_args->DefaultMonitorModeBufferOutputCount = count;
    out_args->PreferredMonitorModeIdx = (count > 0u) ? 0u : NO_PREFERRED_MODE;

    if (in_args->DefaultMonitorModeBufferInputCount < count) {
        return (in_args->DefaultMonitorModeBufferInputCount == 0u)
            ? STATUS_SUCCESS
            : STATUS_BUFFER_TOO_SMALL;
    }

    for (uint32_t i = 0; i < count; ++i) {
        IDDCX_MONITOR_MODE& dst = in_args->pDefaultMonitorModes[i];
        dst.Size = sizeof(dst);
        dst.Origin = IDDCX_MONITOR_MODE_ORIGIN_DRIVER;
        fill_signal_info(modes[i], dst.MonitorVideoSignalInfo);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS evt_monitor_query_target_modes(
    IDDCX_MONITOR monitor,
    const IDARG_IN_QUERYTARGETMODES* in_args,
    IDARG_OUT_QUERYTARGETMODES* out_args
) noexcept {
    MonitorContext* mctx = get_monitor_context(monitor);
    if (mctx == nullptr || mctx->core == nullptr || in_args == nullptr || out_args == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }

    std::array<ZbIddDisplayMode, ZB_IDD_MAX_MODES_PER_MONITOR> modes{};
    uint32_t count = 0;
    if (!mctx->core->copy_slot_modes(mctx->slot_index, modes, count)) {
        out_args->TargetModeBufferOutputCount = 0;
        return STATUS_SUCCESS;
    }

    out_args->TargetModeBufferOutputCount = count;
    if (in_args->TargetModeBufferInputCount < count) {
        return (in_args->TargetModeBufferInputCount == 0u)
            ? STATUS_SUCCESS
            : STATUS_BUFFER_TOO_SMALL;
    }

    for (uint32_t i = 0; i < count; ++i) {
        IDDCX_TARGET_MODE& dst = in_args->pTargetModes[i];
        dst.Size = sizeof(dst);
        dst.TargetVideoSignalInfo.targetVideoSignalInfo.totalSize.cx = 0;
        fill_signal_info(modes[i], dst.TargetVideoSignalInfo.targetVideoSignalInfo);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS evt_monitor_assign_swapchain(
    IDDCX_MONITOR monitor,
    const IDARG_IN_SETSWAPCHAIN* in_args
) noexcept {
    MonitorContext* mctx = get_monitor_context(monitor);
    if (mctx == nullptr || in_args == nullptr) {
        return STATUS_INVALID_PARAMETER;
    }
    if (mctx->swapchain_processor != nullptr) {
        delete mctx->swapchain_processor;
        mctx->swapchain_processor = nullptr;
    }
    auto* proc = new (std::nothrow) SwapChainProcessor(
        in_args->hSwapChain,
        in_args->hNextSurfaceAvailable,
        in_args->RenderAdapterLuid,
        mctx->core,
        mctx->slot_index
    );
    if (proc == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    if (!proc->start()) {
        delete proc;
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    mctx->swapchain_processor = proc;
    return STATUS_SUCCESS;
}

static NTSTATUS evt_monitor_unassign_swapchain(IDDCX_MONITOR monitor) noexcept {
    MonitorContext* mctx = get_monitor_context(monitor);
    if (mctx != nullptr && mctx->swapchain_processor != nullptr) {
        delete mctx->swapchain_processor;
        mctx->swapchain_processor = nullptr;
    }
    return STATUS_SUCCESS;
}

static void evt_io_device_control(
    WDFQUEUE queue,
    WDFREQUEST request,
    size_t output_len,
    size_t input_len,
    ULONG ioctl_code
) noexcept {
    WDFDEVICE device = WdfIoQueueGetDevice(queue);
    DeviceContext* dev_ctx = get_device_context(device);
    if (dev_ctx == nullptr || dev_ctx->core == nullptr) {
        WdfRequestComplete(request, STATUS_INVALID_DEVICE_STATE);
        return;
    }

    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;
    size_t bytes_returned = 0;

    switch (ioctl_code) {
        case IOCTL_ZB_IDD_ADD_MONITOR: {
            void* in_buf = nullptr;
            void* out_buf = nullptr;
            if (input_len < sizeof(ZbIddAddMonitorRequest) ||
                output_len < sizeof(ZbIddAddMonitorResponse)) {
                status = STATUS_BUFFER_TOO_SMALL;
                break;
            }
            status = WdfRequestRetrieveInputBuffer(request, sizeof(ZbIddAddMonitorRequest), &in_buf, nullptr);
            if (!NT_SUCCESS(status)) {
                break;
            }
            status = WdfRequestRetrieveOutputBuffer(request, sizeof(ZbIddAddMonitorResponse), &out_buf, nullptr);
            if (!NT_SUCCESS(status)) {
                break;
            }

            const auto* req = static_cast<const ZbIddAddMonitorRequest*>(in_buf);
            auto* resp = static_cast<ZbIddAddMonitorResponse*>(out_buf);
            uint32_t slot_idx = 0;
            if (!dev_ctx->core->add_monitor(*req, *resp, slot_idx)) {
                status = STATUS_INVALID_PARAMETER;
                break;
            }

            LUID arrival_luid{};
            status = create_idd_monitor_for_slot(dev_ctx, slot_idx, &arrival_luid);
            if (!NT_SUCCESS(status)) {
                uint32_t rollback_slot = 0;
                (void)dev_ctx->core->remove_monitor(resp->monitor_id, rollback_slot);
                break;
            }
            // Populate real OS-assigned Adapter LUID from IddCxMonitorArrival into IOCTL response.
            resp->adapter_luid_low = arrival_luid.LowPart;
            resp->adapter_luid_high = arrival_luid.HighPart;
            bytes_returned = sizeof(ZbIddAddMonitorResponse);
            break;
        }

        case IOCTL_ZB_IDD_REMOVE_MONITOR: {
            void* in_buf = nullptr;
            if (input_len < sizeof(ZbIddRemoveMonitorRequest)) {
                status = STATUS_BUFFER_TOO_SMALL;
                break;
            }
            status = WdfRequestRetrieveInputBuffer(request, sizeof(ZbIddRemoveMonitorRequest), &in_buf, nullptr);
            if (!NT_SUCCESS(status)) {
                break;
            }
            const auto* req = static_cast<const ZbIddRemoveMonitorRequest*>(in_buf);
            if (req->protocol_version != ZB_IDD_PROTOCOL_VERSION) {
                status = STATUS_INVALID_PARAMETER;
                break;
            }
            uint32_t slot_idx = 0;
            if (!dev_ctx->core->remove_monitor(req->monitor_id, slot_idx)) {
                status = STATUS_NOT_FOUND;
                break;
            }
            if (dev_ctx->idd_monitors[slot_idx] != nullptr) {
                (void)IddCxMonitorDeparture(dev_ctx->idd_monitors[slot_idx]);
                dev_ctx->idd_monitors[slot_idx] = nullptr;
            }
            status = STATUS_SUCCESS;
            break;
        }

        case IOCTL_ZB_IDD_UPDATE_MODES: {
            void* in_buf = nullptr;
            if (input_len < sizeof(ZbIddUpdateModesRequest)) {
                status = STATUS_BUFFER_TOO_SMALL;
                break;
            }
            status = WdfRequestRetrieveInputBuffer(request, sizeof(ZbIddUpdateModesRequest), &in_buf, nullptr);
            if (!NT_SUCCESS(status)) {
                break;
            }
            const auto* req = static_cast<const ZbIddUpdateModesRequest*>(in_buf);
            uint32_t slot_idx = 0;
            if (!dev_ctx->core->update_modes(*req, slot_idx)) {
                status = STATUS_INVALID_PARAMETER;
                break;
            }
            if (dev_ctx->idd_monitors[slot_idx] != nullptr) {
                std::array<ZbIddDisplayMode, ZB_IDD_MAX_MODES_PER_MONITOR> modes{};
                uint32_t count = 0;
                if (dev_ctx->core->copy_slot_modes(slot_idx, modes, count)) {
                    std::array<IDDCX_TARGET_MODE, ZB_IDD_MAX_MODES_PER_MONITOR> idd_modes{};
                    for (uint32_t i = 0; i < count; ++i) {
                        idd_modes[i].Size = sizeof(IDDCX_TARGET_MODE);
                        fill_signal_info(modes[i], idd_modes[i].TargetVideoSignalInfo.targetVideoSignalInfo);
                    }
                    IDARG_IN_UPDATEMODES update_in{};
                    update_in.Reason = IDDCX_UPDATE_MODES_REASON_CONFIGURATION_CHANGED;
                    update_in.TargetModeCount = count;
                    update_in.pTargetModes = idd_modes.data();
                    status = IddCxMonitorUpdateModes(dev_ctx->idd_monitors[slot_idx], &update_in);
                }
            } else {
                status = STATUS_SUCCESS;
            }
            break;
        }

        case IOCTL_ZB_IDD_QUERY_STATE: {
            void* out_buf = nullptr;
            if (output_len < sizeof(ZbIddQueryStateResponse)) {
                status = STATUS_BUFFER_TOO_SMALL;
                break;
            }
            status = WdfRequestRetrieveOutputBuffer(request, sizeof(ZbIddQueryStateResponse), &out_buf, nullptr);
            if (!NT_SUCCESS(status)) {
                break;
            }
            dev_ctx->core->query_state(*static_cast<ZbIddQueryStateResponse*>(out_buf));
            bytes_returned = sizeof(ZbIddQueryStateResponse);
            status = STATUS_SUCCESS;
            break;
        }

        default:
            status = STATUS_INVALID_DEVICE_REQUEST;
            break;
    }

    WdfRequestCompleteWithInformation(request, status, bytes_returned);
}

static NTSTATUS evt_device_d0_entry(WDFDEVICE device, WDF_POWER_DEVICE_STATE prev_state) noexcept {
    (void)prev_state;
    DeviceContext* dev_ctx = get_device_context(device);
    if (dev_ctx == nullptr) {
        return STATUS_INVALID_DEVICE_STATE;
    }
    if (dev_ctx->idd_adapter != nullptr) {
        return STATUS_SUCCESS;
    }

    IDDCX_ADAPTER_CAPS adapter_caps{};
    adapter_caps.Size = sizeof(adapter_caps);
    adapter_caps.MaxMonitorsSupported = ZB_IDD_MAX_MONITORS;
    adapter_caps.EndPointDiagnostics.Size = sizeof(adapter_caps.EndPointDiagnostics);
    adapter_caps.EndPointDiagnostics.TransmissionType = IDDCX_TRANSMISSION_TYPE_OTHER;
    adapter_caps.EndPointDiagnostics.TransportType = IDDCX_TRANSPORT_TYPE_OTHER;
    adapter_caps.EndPointDiagnostics.pEndPointFriendlyName = L"ZeroBound Virtual Display Adapter";
    adapter_caps.EndPointDiagnostics.pEndPointManufacturerName = L"ZeroBound";
    adapter_caps.EndPointDiagnostics.pEndPointModelName = L"ZeroBound IDD v1";
    adapter_caps.EndPointDiagnostics.FirmwareVersion.Size = sizeof(IDDCX_ENDPOINT_VERSION);
    adapter_caps.EndPointDiagnostics.FirmwareVersion.MajorVer = ZB_IDD_DRIVER_VERSION_MAJOR;
    adapter_caps.EndPointDiagnostics.FirmwareVersion.MinorVer = ZB_IDD_DRIVER_VERSION_MINOR;
    adapter_caps.EndPointDiagnostics.HardwareVersion = adapter_caps.EndPointDiagnostics.FirmwareVersion;

    IDARG_IN_ADAPTER_INIT adapter_init{};
    adapter_init.WdfDevice = device;
    adapter_init.pCaps = &adapter_caps;
    adapter_init.ObjectAttributes = WDF_NO_OBJECT_ATTRIBUTES;

    IDARG_OUT_ADAPTER_INIT adapter_out{};
    const NTSTATUS status = IddCxAdapterInitAsync(&adapter_init, &adapter_out);
    if (NT_SUCCESS(status)) {
        dev_ctx->idd_adapter = adapter_out.AdapterObject;
    }
    return status;
}

static void evt_device_cleanup(WDFOBJECT object) noexcept {
    DeviceContext* dev_ctx = get_device_context(object);
    if (dev_ctx != nullptr) {
        for (auto& mon : dev_ctx->idd_monitors) {
            if (mon != nullptr) {
                (void)IddCxMonitorDeparture(mon);
                mon = nullptr;
            }
        }
        delete dev_ctx->core;
        dev_ctx->core = nullptr;
    }
}

static NTSTATUS evt_device_add(WDFDRIVER driver, PWDFDEVICE_INIT device_init) noexcept {
    (void)driver;
    WDF_PNPPOWER_EVENT_CALLBACKS pnp_callbacks;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnp_callbacks);
    pnp_callbacks.EvtDeviceD0Entry = evt_device_d0_entry;
    WdfDeviceInitSetPnpPowerEventCallbacks(device_init, &pnp_callbacks);

    IDDCX_CLIENT_CONFIG idd_config;
    IDDCX_CLIENT_CONFIG_INIT(&idd_config);
    idd_config.EvtIddCxAdapterInitFinished = evt_adapter_init_finished;
    idd_config.EvtIddCxAdapterCommitModes = evt_adapter_commit_modes;
    idd_config.EvtIddCxMonitorGetDefaultDescriptionModes = evt_monitor_get_default_description_modes;
    idd_config.EvtIddCxMonitorQueryTargetModes = evt_monitor_query_target_modes;
    idd_config.EvtIddCxMonitorAssignSwapChain = evt_monitor_assign_swapchain;
    idd_config.EvtIddCxMonitorUnassignSwapChain = evt_monitor_unassign_swapchain;

    NTSTATUS status = IddCxDeviceInitConfig(device_init, &idd_config);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, DeviceContext);
    attrs.EvtCleanupCallback = evt_device_cleanup;

    WDFDEVICE device = nullptr;
    status = WdfDeviceCreate(&device_init, &attrs, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    DeviceContext* dev_ctx = get_device_context(device);
    dev_ctx->wdf_device = device;
    dev_ctx->core = new (std::nothrow) DriverCore();
    if (dev_ctx->core == nullptr) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    status = IddCxDeviceInitialize(device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = WdfDeviceCreateDeviceInterface(device, &GUID_DEVINTERFACE_ZEROBOUND_IDD, nullptr);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_IO_QUEUE_CONFIG queue_cfg;
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queue_cfg, WdfIoQueueDispatchSequential);
    queue_cfg.EvtIoDeviceControl = evt_io_device_control;

    WDFQUEUE queue = nullptr;
    return WdfIoQueueCreate(device, &queue_cfg, WDF_NO_OBJECT_ATTRIBUTES, &queue);
}

extern "C" NTSTATUS DriverEntry(
    PDRIVER_OBJECT driver_object,
    PUNICODE_STRING registry_path
) noexcept {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, evt_device_add);
    return WdfDriverCreate(
        driver_object,
        registry_path,
        WDF_NO_OBJECT_ATTRIBUTES,
        &config,
        WDF_NO_HANDLE
    );
}

#endif // defined(_WIN32) && defined(ZB_IDD_BUILD_UMDF_DRIVER)

// Cross-platform C testability bridge for host-side IOCTL validation & state verification.
extern "C" bool zb_idd_core_self_dispatch_ioctl(
    uint32_t ioctl_code,
    const void* in_buf,
    size_t in_len,
    void* out_buf,
    size_t out_len,
    size_t* out_written
) {
    static DriverCore g_host_core{};
    if (out_written != nullptr) {
        *out_written = 0;
    }

    switch (ioctl_code) {
        case IOCTL_ZB_IDD_ADD_MONITOR: {
            if (in_buf == nullptr || out_buf == nullptr ||
                in_len < sizeof(ZbIddAddMonitorRequest) ||
                out_len < sizeof(ZbIddAddMonitorResponse)) {
                return false;
            }
            uint32_t slot_idx = 0;
            const bool ok = g_host_core.add_monitor(
                *static_cast<const ZbIddAddMonitorRequest*>(in_buf),
                *static_cast<ZbIddAddMonitorResponse*>(out_buf),
                slot_idx
            );
            if (ok && out_written != nullptr) {
                *out_written = sizeof(ZbIddAddMonitorResponse);
            }
            return ok;
        }
        case IOCTL_ZB_IDD_REMOVE_MONITOR: {
            if (in_buf == nullptr || in_len < sizeof(ZbIddRemoveMonitorRequest)) {
                return false;
            }
            const auto* req = static_cast<const ZbIddRemoveMonitorRequest*>(in_buf);
            if (req->protocol_version != ZB_IDD_PROTOCOL_VERSION) {
                return false;
            }
            uint32_t slot_idx = 0;
            return g_host_core.remove_monitor(req->monitor_id, slot_idx);
        }
        case IOCTL_ZB_IDD_UPDATE_MODES: {
            if (in_buf == nullptr || in_len < sizeof(ZbIddUpdateModesRequest)) {
                return false;
            }
            uint32_t slot_idx = 0;
            return g_host_core.update_modes(
                *static_cast<const ZbIddUpdateModesRequest*>(in_buf),
                slot_idx
            );
        }
        case IOCTL_ZB_IDD_QUERY_STATE: {
            if (out_buf == nullptr || out_len < sizeof(ZbIddQueryStateResponse)) {
                return false;
            }
            g_host_core.query_state(*static_cast<ZbIddQueryStateResponse*>(out_buf));
            if (out_written != nullptr) {
                *out_written = sizeof(ZbIddQueryStateResponse);
            }
            return true;
        }
        default:
            return false;
    }
}

} // namespace zb::idd
