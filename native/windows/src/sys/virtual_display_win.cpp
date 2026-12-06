#include "zb_native_win.h"

#if __has_include("zb_idd_ioctl.h")
#include "zb_idd_ioctl.h"
#elif __has_include("../../../../drivers/windows-idd/include/zb_idd_ioctl.h")
#include "../../../../drivers/windows-idd/include/zb_idd_ioctl.h"
#else
#error "zb_idd_ioctl.h not found"
#endif

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <setupapi.h>
#endif

namespace zb::win_sys {

constexpr uint32_t kTopologyBackupMagic = 0x5044425Au; // "ZBDP"
constexpr uint32_t kTopologyBackupVersion = 1u;

struct TopologyBackupHeader {
    uint32_t magic;
    uint32_t version;
    uint32_t path_count;
    uint32_t mode_count;
    uint32_t path_struct_size;
    uint32_t mode_struct_size;
    uint32_t payload_crc32;
    uint32_t reserved;
};
static_assert(sizeof(TopologyBackupHeader) == 32u, "TopologyBackupHeader must be 32 bytes");

// Standard IEEE 802.3 CRC32 for display_backup.bin integrity verification.
inline uint32_t topology_crc32(const uint8_t* data, size_t len) noexcept {
    uint32_t crc = 0xFFFFFFFFu;
    for (size_t i = 0; i < len; ++i) {
        crc ^= static_cast<uint32_t>(data[i]);
        for (int b = 0; b < 8; ++b) {
            const uint32_t mask = static_cast<uint32_t>(-(static_cast<int32_t>(crc & 1u)));
            crc = (crc >> 1u) ^ (0xEDB88320u & mask);
        }
    }
    return ~crc;
}

inline bool serialize_topology_blob(
    const uint8_t* paths_bytes,
    uint32_t path_count,
    uint32_t path_struct_size,
    const uint8_t* modes_bytes,
    uint32_t mode_count,
    uint32_t mode_struct_size,
    std::vector<uint8_t>& out_blob
) noexcept {
    if (path_struct_size == 0u || mode_struct_size == 0u) {
        return false;
    }
    const size_t paths_len = static_cast<size_t>(path_count) * path_struct_size;
    const size_t modes_len = static_cast<size_t>(mode_count) * mode_struct_size;
    if (paths_len > 4u * 1024u * 1024u || modes_len > 4u * 1024u * 1024u) {
        return false;
    }

    try {
        out_blob.resize(sizeof(TopologyBackupHeader) + paths_len + modes_len);
    } catch (...) {
        return false;
    }

    uint8_t* payload = out_blob.data() + sizeof(TopologyBackupHeader);
    if (paths_len > 0u && paths_bytes != nullptr) {
        std::memcpy(payload, paths_bytes, paths_len);
    }
    if (modes_len > 0u && modes_bytes != nullptr) {
        std::memcpy(payload + paths_len, modes_bytes, modes_len);
    }

    TopologyBackupHeader hdr{};
    hdr.magic = kTopologyBackupMagic;
    hdr.version = kTopologyBackupVersion;
    hdr.path_count = path_count;
    hdr.mode_count = mode_count;
    hdr.path_struct_size = path_struct_size;
    hdr.mode_struct_size = mode_struct_size;
    hdr.payload_crc32 = topology_crc32(payload, paths_len + modes_len);
    hdr.reserved = 0u;
    std::memcpy(out_blob.data(), &hdr, sizeof(hdr));
    return true;
}

inline bool validate_topology_blob(
    const uint8_t* blob,
    size_t blob_len,
    uint32_t expected_path_struct_size,
    uint32_t expected_mode_struct_size,
    TopologyBackupHeader& out_hdr
) noexcept {
    if (blob == nullptr || blob_len < sizeof(TopologyBackupHeader)) {
        return false;
    }
    std::memcpy(&out_hdr, blob, sizeof(out_hdr));
    if (out_hdr.magic != kTopologyBackupMagic || out_hdr.version != kTopologyBackupVersion) {
        return false;
    }
    if (out_hdr.path_struct_size != expected_path_struct_size ||
        out_hdr.mode_struct_size != expected_mode_struct_size) {
        return false;
    }
    const size_t payload_len =
        static_cast<size_t>(out_hdr.path_count) * out_hdr.path_struct_size +
        static_cast<size_t>(out_hdr.mode_count) * out_hdr.mode_struct_size;
    if (sizeof(TopologyBackupHeader) + payload_len != blob_len) {
        return false;
    }
    const uint32_t actual_crc = topology_crc32(blob + sizeof(TopologyBackupHeader), payload_len);
    return actual_crc == out_hdr.payload_crc32;
}

#ifdef _WIN32

struct VirtualDisplayRecord {
    uint32_t monitor_id = 0;
    uint32_t connector_index = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t fps = 0;
    LUID adapter_luid{};
};

struct DisplayTopologySnapshot {
    bool valid = false;
    std::vector<DISPLAYCONFIG_PATH_INFO> paths;
    std::vector<DISPLAYCONFIG_MODE_INFO> modes;

    void clear() noexcept {
        valid = false;
        paths.clear();
        modes.clear();
    }
};

class WinVirtualDisplayManager {
public:
    static WinVirtualDisplayManager& instance() noexcept {
        static WinVirtualDisplayManager mgr;
        return mgr;
    }

    ZbWinStatus snapshot_topology() noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        return snapshot_topology_locked(/*preserve_existing=*/true);
    }

    ZbWinStatus restore_topology() noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        return restore_topology_locked();
    }

    ZbWinStatus create_virtual_display(
        uint32_t width,
        uint32_t height,
        uint32_t fps,
        uint32_t flags,
        uint32_t* out_display_id
    ) noexcept {
        if (out_display_id == nullptr ||
            width < ZB_IDD_MIN_WIDTH || width > ZB_IDD_MAX_WIDTH ||
            height < ZB_IDD_MIN_HEIGHT || height > ZB_IDD_MAX_HEIGHT ||
            fps < ZB_IDD_MIN_REFRESH_HZ || fps > ZB_IDD_MAX_REFRESH_HZ ||
            (width & 1u) != 0u || (height & 1u) != 0u) {
            return ZB_WIN_ERR_INVALID_ARG;
        }
        *out_display_id = 0;

        std::lock_guard<std::mutex> lock(mutex_);

        // Snapshot physical display topology BEFORE injecting any virtual monitor
        // so session teardown or crash recovery can atomically roll back.
        (void)snapshot_topology_locked(/*preserve_existing=*/true);

        HANDLE idd = open_idd_device();
        if (idd == INVALID_HANDLE_VALUE) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }

        ZbIddAddMonitorRequest req{};
        req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
        req.connector_index = ZB_IDD_CONNECTOR_AUTO;
        req.flags = flags;
        req.mode_count = 1u;
        req.modes[0].width = width;
        req.modes[0].height = height;
        req.modes[0].refresh_hz = fps;
        req.modes[0].refresh_millihz = fps * 1000u;
        req.modes[0].dpi_scale_pct = ((flags & ZB_IDD_FLAG_HIDPI) != 0u) ? 200u : 100u;
        req.modes[0].mode_flags = flags;

        // Provide standard 60Hz fallback alongside high-refresh modes for OS compatibility.
        if (fps != 60u && req.mode_count < ZB_IDD_MAX_MODES_PER_MONITOR) {
            req.modes[req.mode_count] = req.modes[0];
            req.modes[req.mode_count].refresh_hz = 60u;
            req.modes[req.mode_count].refresh_millihz = 60000u;
            ++req.mode_count;
        }

        ZbIddAddMonitorResponse resp{};
        DWORD bytes_returned = 0;
        const BOOL ok = DeviceIoControl(
            idd,
            IOCTL_ZB_IDD_ADD_MONITOR,
            &req,
            static_cast<DWORD>(sizeof(req)),
            &resp,
            static_cast<DWORD>(sizeof(resp)),
            &bytes_returned,
            nullptr
        );
        CloseHandle(idd);

        if (!ok || bytes_returned < sizeof(resp) || resp.monitor_id == 0u) {
            return ZB_WIN_ERR_INTERNAL;
        }

        VirtualDisplayRecord rec{};
        rec.monitor_id = resp.monitor_id;
        rec.connector_index = resp.connector_index;
        rec.width = width;
        rec.height = height;
        rec.fps = fps;
        rec.adapter_luid.LowPart = resp.adapter_luid_low;
        rec.adapter_luid.HighPart = resp.adapter_luid_high;
        active_displays_.push_back(rec);

        *out_display_id = resp.monitor_id;
        return ZB_WIN_OK;
    }

    ZbWinStatus update_virtual_display_mode(
        uint32_t display_id,
        uint32_t width,
        uint32_t height,
        uint32_t fps,
        uint32_t dpi_scale_pct,
        bool hdr
    ) noexcept {
        if (display_id == 0u ||
            width < ZB_IDD_MIN_WIDTH || width > ZB_IDD_MAX_WIDTH ||
            height < ZB_IDD_MIN_HEIGHT || height > ZB_IDD_MAX_HEIGHT ||
            fps < ZB_IDD_MIN_REFRESH_HZ || fps > ZB_IDD_MAX_REFRESH_HZ ||
            (width & 1u) != 0u || (height & 1u) != 0u) {
            return ZB_WIN_ERR_INVALID_ARG;
        }

        std::lock_guard<std::mutex> lock(mutex_);
        HANDLE idd = open_idd_device();
        if (idd == INVALID_HANDLE_VALUE) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }

        const uint32_t flags = (hdr ? (ZB_IDD_FLAG_HDR10_PQ | ZB_IDD_FLAG_BT2020) : ZB_IDD_FLAG_NONE) |
                               (dpi_scale_pct >= 150u ? ZB_IDD_FLAG_HIDPI : ZB_IDD_FLAG_NONE);

        ZbIddUpdateModesRequest req{};
        req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
        req.monitor_id = display_id;
        req.flags = flags;
        req.mode_count = 1u;
        req.modes[0].width = width;
        req.modes[0].height = height;
        req.modes[0].refresh_hz = fps;
        req.modes[0].refresh_millihz = fps * 1000u;
        req.modes[0].dpi_scale_pct = dpi_scale_pct;
        req.modes[0].mode_flags = flags;

        DWORD bytes_returned = 0;
        const BOOL ok = DeviceIoControl(
            idd,
            IOCTL_ZB_IDD_UPDATE_MODES,
            &req,
            static_cast<DWORD>(sizeof(req)),
            nullptr,
            0,
            &bytes_returned,
            nullptr
        );
        CloseHandle(idd);
        if (!ok) {
            return ZB_WIN_ERR_INTERNAL;
        }

        for (auto& rec : active_displays_) {
            if (rec.monitor_id == display_id) {
                rec.width = width;
                rec.height = height;
                rec.fps = fps;
                break;
            }
        }
        return ZB_WIN_OK;
    }

    ZbWinStatus isolate_physical_outputs(uint32_t keep_virtual_display_id) noexcept {
        std::lock_guard<std::mutex> lock(mutex_);

        // Guarantee physical snapshot exists on disk & in RAM before turning off physical outputs.
        const ZbWinStatus snap_status = snapshot_topology_locked(/*preserve_existing=*/true);
        if (snap_status != ZB_WIN_OK) {
            return snap_status;
        }

        LUID target_luid{};
        bool found_virtual = false;
        for (const auto& rec : active_displays_) {
            if (rec.monitor_id == keep_virtual_display_id) {
                target_luid = rec.adapter_luid;
                found_virtual = true;
                break;
            }
        }
        if (!found_virtual || (target_luid.LowPart == 0u && target_luid.HighPart == 0)) {
            return ZB_WIN_ERR_INVALID_ARG;
        }

        // Bounded retry (up to 5 x 20 ms = 80 ms max sleep) so PnP/DWM has time
        // to surface a freshly arrived IDD monitor path in QueryDisplayConfig.
        constexpr int kMaxPathProbeAttempts = 5;
        std::vector<DISPLAYCONFIG_PATH_INFO> paths;
        std::vector<DISPLAYCONFIG_MODE_INFO> modes;
        bool activated_virtual = false;

        for (int attempt = 0; attempt < kMaxPathProbeAttempts; ++attempt) {
            UINT32 path_count = 0;
            UINT32 mode_count = 0;
            if (GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &path_count, &mode_count) != ERROR_SUCCESS ||
                path_count == 0u) {
                if (attempt + 1 < kMaxPathProbeAttempts) {
                    Sleep(20);
                }
                continue;
            }

            paths.assign(path_count, DISPLAYCONFIG_PATH_INFO{});
            modes.assign(mode_count, DISPLAYCONFIG_MODE_INFO{});
            if (QueryDisplayConfig(
                    QDC_ALL_PATHS,
                    &path_count,
                    paths.data(),
                    &mode_count,
                    modes.data(),
                    nullptr
                ) != ERROR_SUCCESS) {
                if (attempt + 1 < kMaxPathProbeAttempts) {
                    Sleep(20);
                }
                continue;
            }
            paths.resize(path_count);
            modes.resize(mode_count);

            activated_virtual = false;
            for (auto& path : paths) {
                const bool is_idd_adapter =
                    (path.targetInfo.adapterId.LowPart == target_luid.LowPart &&
                     path.targetInfo.adapterId.HighPart == target_luid.HighPart);
                if (is_idd_adapter && path.targetInfo.targetAvailable != FALSE && !activated_virtual) {
                    path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
                    activated_virtual = true;
                } else {
                    // Disable physical outputs so hardware monitors enter no-signal sleep.
                    path.flags &= ~DISPLAYCONFIG_PATH_ACTIVE;
                }
            }

            if (activated_virtual) {
                break;
            }
            if (attempt + 1 < kMaxPathProbeAttempts) {
                Sleep(20);
            }
        }

        if (!activated_virtual) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }

        const LONG res = SetDisplayConfig(
            static_cast<UINT32>(paths.size()),
            paths.data(),
            static_cast<UINT32>(modes.size()),
            modes.data(),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES
        );
        return (res == ERROR_SUCCESS) ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
    }

    ZbWinStatus destroy_virtual_display(uint32_t display_id) noexcept {
        if (display_id == 0u) {
            return ZB_WIN_ERR_INVALID_ARG;
        }

        std::lock_guard<std::mutex> lock(mutex_);
        ZbWinStatus remove_status = remove_monitor_ioctl(display_id);

        active_displays_.erase(
            std::remove_if(
                active_displays_.begin(),
                active_displays_.end(),
                [display_id](const VirtualDisplayRecord& r) noexcept {
                    return r.monitor_id == display_id;
                }
            ),
            active_displays_.end()
        );

        // When the final virtual display is torn down, atomically restore the
        // pre-session physical display topology & resolution snapshot.
        if (active_displays_.empty() && snapshot_.valid) {
            (void)restore_topology_locked();
        }
        return remove_status;
    }

    ZbWinStatus destroy_all_and_restore() noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        for (const auto& rec : active_displays_) {
            (void)remove_monitor_ioctl(rec.monitor_id);
        }
        active_displays_.clear();
        return restore_topology_locked();
    }

private:
    WinVirtualDisplayManager() noexcept = default;

    static std::wstring backup_file_path() {
        wchar_t buf[MAX_PATH]{};
        const DWORD len = GetEnvironmentVariableW(L"ProgramData", buf, MAX_PATH);
        std::wstring base = (len > 0u && len < MAX_PATH) ? std::wstring(buf, len) : L"C:\\ProgramData";
        return base + L"\\ZeroBound\\display_backup.bin";
    }

    static void ensure_backup_dir(const std::wstring& file_path) noexcept {
        const size_t slash = file_path.find_last_of(L'\\');
        if (slash != std::wstring::npos) {
            (void)CreateDirectoryW(file_path.substr(0, slash).c_str(), nullptr);
        }
    }

    static void persist_snapshot_to_disk(const DisplayTopologySnapshot& snap) noexcept {
        if (!snap.valid || snap.paths.empty()) {
            return;
        }
        std::vector<uint8_t> blob;
        if (!serialize_topology_blob(
                reinterpret_cast<const uint8_t*>(snap.paths.data()),
                static_cast<uint32_t>(snap.paths.size()),
                static_cast<uint32_t>(sizeof(DISPLAYCONFIG_PATH_INFO)),
                reinterpret_cast<const uint8_t*>(snap.modes.data()),
                static_cast<uint32_t>(snap.modes.size()),
                static_cast<uint32_t>(sizeof(DISPLAYCONFIG_MODE_INFO)),
                blob
            )) {
            return;
        }

        const std::wstring path = backup_file_path();
        ensure_backup_dir(path);
        const std::wstring tmp_path = path + L".tmp";

        HANDLE file = CreateFileW(
            tmp_path.c_str(),
            GENERIC_WRITE,
            0,
            nullptr,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH,
            nullptr
        );
        if (file == INVALID_HANDLE_VALUE) {
            return;
        }
        DWORD written = 0;
        const BOOL write_ok = WriteFile(
            file,
            blob.data(),
            static_cast<DWORD>(blob.size()),
            &written,
            nullptr
        );
        CloseHandle(file);
        if (write_ok && written == blob.size()) {
            (void)MoveFileExW(tmp_path.c_str(), path.c_str(), MOVEFILE_REPLACE_EXISTING);
        } else {
            (void)DeleteFileW(tmp_path.c_str());
        }
    }

    static bool load_snapshot_from_disk(DisplayTopologySnapshot& out_snap) noexcept {
        const std::wstring path = backup_file_path();
        HANDLE file = CreateFileW(
            path.c_str(),
            GENERIC_READ,
            FILE_SHARE_READ,
            nullptr,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            nullptr
        );
        if (file == INVALID_HANDLE_VALUE) {
            return false;
        }

        LARGE_INTEGER size_li{};
        if (!GetFileSizeEx(file, &size_li) || size_li.QuadPart <= 0 ||
            size_li.QuadPart > 8ll * 1024ll * 1024ll) {
            CloseHandle(file);
            return false;
        }

        std::vector<uint8_t> blob(static_cast<size_t>(size_li.QuadPart));
        DWORD read_bytes = 0;
        const BOOL ok = ReadFile(file, blob.data(), static_cast<DWORD>(blob.size()), &read_bytes, nullptr);
        CloseHandle(file);
        if (!ok || read_bytes != blob.size()) {
            return false;
        }

        TopologyBackupHeader hdr{};
        if (!validate_topology_blob(
                blob.data(),
                blob.size(),
                static_cast<uint32_t>(sizeof(DISPLAYCONFIG_PATH_INFO)),
                static_cast<uint32_t>(sizeof(DISPLAYCONFIG_MODE_INFO)),
                hdr
            )) {
            return false;
        }

        out_snap.paths.resize(hdr.path_count);
        out_snap.modes.resize(hdr.mode_count);
        const uint8_t* payload = blob.data() + sizeof(TopologyBackupHeader);
        const size_t paths_bytes = static_cast<size_t>(hdr.path_count) * sizeof(DISPLAYCONFIG_PATH_INFO);
        const size_t modes_bytes = static_cast<size_t>(hdr.mode_count) * sizeof(DISPLAYCONFIG_MODE_INFO);
        if (paths_bytes > 0u) {
            std::memcpy(out_snap.paths.data(), payload, paths_bytes);
        }
        if (modes_bytes > 0u) {
            std::memcpy(out_snap.modes.data(), payload + paths_bytes, modes_bytes);
        }
        out_snap.valid = !out_snap.paths.empty();
        return out_snap.valid;
    }

    static HANDLE open_idd_device() noexcept {
        struct DevInfoGuard {
            HDEVINFO handle = INVALID_HANDLE_VALUE;
            explicit DevInfoGuard(HDEVINFO h) noexcept : handle(h) {}
            ~DevInfoGuard() noexcept {
                if (handle != INVALID_HANDLE_VALUE) {
                    SetupDiDestroyDeviceInfoList(handle);
                }
            }
            DevInfoGuard(const DevInfoGuard&) = delete;
            DevInfoGuard& operator=(const DevInfoGuard&) = delete;
        };

        DevInfoGuard dev_info{SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_ZEROBOUND_IDD,
            nullptr,
            nullptr,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE
        )};
        if (dev_info.handle != INVALID_HANDLE_VALUE) {
            SP_DEVICE_INTERFACE_DATA iface_data{};
            iface_data.cbSize = sizeof(iface_data);
            if (SetupDiEnumDeviceInterfaces(
                    dev_info.handle,
                    nullptr,
                    &GUID_DEVINTERFACE_ZEROBOUND_IDD,
                    0,
                    &iface_data
                )) {
                DWORD req_size = 0;
                (void)SetupDiGetDeviceInterfaceDetailW(
                    dev_info.handle,
                    &iface_data,
                    nullptr,
                    0,
                    &req_size,
                    nullptr
                );
                if (req_size > sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W)) {
                    std::vector<uint8_t> detail_buf(req_size);
                    auto* detail = reinterpret_cast<SP_DEVICE_INTERFACE_DETAIL_DATA_W*>(detail_buf.data());
                    detail->cbSize = sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W);
                    if (SetupDiGetDeviceInterfaceDetailW(
                            dev_info.handle,
                            &iface_data,
                            detail,
                            req_size,
                            nullptr,
                            nullptr
                        )) {
                        HANDLE h = CreateFileW(
                            detail->DevicePath,
                            GENERIC_READ | GENERIC_WRITE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE,
                            nullptr,
                            OPEN_EXISTING,
                            FILE_ATTRIBUTE_NORMAL,
                            nullptr
                        );
                        if (h != INVALID_HANDLE_VALUE) {
                            return h; // DevInfoGuard destroys dev_info.handle exactly once.
                        }
                    }
                }
            }
        }

        // Fallback to symbolic link path if device interface enumeration is unavailable.
        return CreateFileW(
            ZB_IDD_SYMBOLIC_LINK_W,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            nullptr,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            nullptr
        );
    }

    static ZbWinStatus remove_monitor_ioctl(uint32_t display_id) noexcept {
        HANDLE idd = open_idd_device();
        if (idd == INVALID_HANDLE_VALUE) {
            return ZB_WIN_ERR_DRIVER_MISSING;
        }
        ZbIddRemoveMonitorRequest req{};
        req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
        req.monitor_id = display_id;
        DWORD bytes_returned = 0;
        const BOOL ok = DeviceIoControl(
            idd,
            IOCTL_ZB_IDD_REMOVE_MONITOR,
            &req,
            static_cast<DWORD>(sizeof(req)),
            nullptr,
            0,
            &bytes_returned,
            nullptr
        );
        CloseHandle(idd);
        return ok ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
    }

    ZbWinStatus snapshot_topology_locked(bool preserve_existing) noexcept {
        if (preserve_existing && snapshot_.valid) {
            return ZB_WIN_OK;
        }
        UINT32 path_count = 0;
        UINT32 mode_count = 0;
        if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &path_count, &mode_count) != ERROR_SUCCESS ||
            path_count == 0u) {
            return ZB_WIN_ERR_INTERNAL;
        }

        DisplayTopologySnapshot next{};
        next.paths.resize(path_count);
        next.modes.resize(mode_count);
        if (QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &path_count,
                next.paths.data(),
                &mode_count,
                next.modes.data(),
                nullptr
            ) != ERROR_SUCCESS) {
            return ZB_WIN_ERR_INTERNAL;
        }
        next.paths.resize(path_count);
        next.modes.resize(mode_count);
        next.valid = !next.paths.empty();
        snapshot_ = std::move(next);
        persist_snapshot_to_disk(snapshot_);
        return ZB_WIN_OK;
    }

    ZbWinStatus restore_topology_locked() noexcept {
        if (!snapshot_.valid) {
            (void)load_snapshot_from_disk(snapshot_);
        }

        LONG res = ERROR_GEN_FAILURE;
        if (snapshot_.valid && !snapshot_.paths.empty()) {
            res = SetDisplayConfig(
                static_cast<UINT32>(snapshot_.paths.size()),
                snapshot_.paths.data(),
                static_cast<UINT32>(snapshot_.modes.size()),
                snapshot_.modes.data(),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE
            );
        }

        // Anti-brick fallback: if physical hardware changed while away, force OS
        // extend topology so physical screens are guaranteed to light back up.
        if (res != ERROR_SUCCESS) {
            res = SetDisplayConfig(0, nullptr, 0, nullptr, SDC_APPLY | SDC_TOPOLOGY_EXTEND);
        }

        snapshot_.clear();
        (void)DeleteFileW(backup_file_path().c_str());
        return (res == ERROR_SUCCESS) ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
    }

    std::mutex mutex_;
    DisplayTopologySnapshot snapshot_{};
    std::vector<VirtualDisplayRecord> active_displays_;
};

#endif // _WIN32

} // namespace zb::win_sys

extern "C" {

ZbWinStatus zb_win_virtual_display_create(
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t* out_display_id
) {
    if (out_display_id == nullptr ||
        width < ZB_IDD_MIN_WIDTH || width > ZB_IDD_MAX_WIDTH ||
        height < ZB_IDD_MIN_HEIGHT || height > ZB_IDD_MAX_HEIGHT ||
        fps < ZB_IDD_MIN_REFRESH_HZ || fps > ZB_IDD_MAX_REFRESH_HZ) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_display_id = 0;

#ifdef _WIN32
    const uint32_t flags = (width >= 3840u) ? ZB_IDD_FLAG_HIDPI : ZB_IDD_FLAG_NONE;
    return zb::win_sys::WinVirtualDisplayManager::instance().create_virtual_display(
        width,
        height,
        fps,
        flags,
        out_display_id
    );
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_destroy(uint32_t display_id) {
    if (display_id == 0u) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().destroy_virtual_display(display_id);
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_update_mode(
    uint32_t display_id,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t dpi_scale_pct,
    bool hdr
) {
    if (display_id == 0u ||
        width < ZB_IDD_MIN_WIDTH || width > ZB_IDD_MAX_WIDTH ||
        height < ZB_IDD_MIN_HEIGHT || height > ZB_IDD_MAX_HEIGHT ||
        fps < ZB_IDD_MIN_REFRESH_HZ || fps > ZB_IDD_MAX_REFRESH_HZ) {
        return ZB_WIN_ERR_INVALID_ARG;
    }

#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().update_virtual_display_mode(
        display_id,
        width,
        height,
        fps,
        dpi_scale_pct,
        hdr
    );
#else
    (void)dpi_scale_pct;
    (void)hdr;
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_snapshot_topology(void) {
#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().snapshot_topology();
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_restore_topology(void) {
#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().restore_topology();
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_isolate_physical_outputs(uint32_t keep_virtual_display_id) {
    if (keep_virtual_display_id == 0u) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().isolate_physical_outputs(
        keep_virtual_display_id
    );
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

ZbWinStatus zb_win_virtual_display_destroy_all(void) {
#ifdef _WIN32
    return zb::win_sys::WinVirtualDisplayManager::instance().destroy_all_and_restore();
#else
    return ZB_WIN_ERR_UNSUPPORTED;
#endif
}

// Cross-platform verification helper for topology backup serialization integrity.
bool zb_win_topology_backup_verify_roundtrip(
    const uint8_t* paths_bytes,
    uint32_t path_count,
    uint32_t path_struct_size,
    const uint8_t* modes_bytes,
    uint32_t mode_count,
    uint32_t mode_struct_size
) {
    std::vector<uint8_t> blob;
    if (!zb::win_sys::serialize_topology_blob(
            paths_bytes,
            path_count,
            path_struct_size,
            modes_bytes,
            mode_count,
            mode_struct_size,
            blob
        )) {
        return false;
    }
    zb::win_sys::TopologyBackupHeader parsed{};
    if (!zb::win_sys::validate_topology_blob(
            blob.data(),
            blob.size(),
            path_struct_size,
            mode_struct_size,
            parsed
        )) {
        return false;
    }
    // Flip a payload byte and verify CRC32 detects corruption.
    if (blob.size() > sizeof(zb::win_sys::TopologyBackupHeader)) {
        blob[sizeof(zb::win_sys::TopologyBackupHeader)] ^= 0xFFu;
        if (zb::win_sys::validate_topology_blob(
                blob.data(),
                blob.size(),
                path_struct_size,
                mode_struct_size,
                parsed
            )) {
            return false;
        }
    }
    return parsed.path_count == path_count && parsed.mode_count == mode_count;
}

} // extern "C"
