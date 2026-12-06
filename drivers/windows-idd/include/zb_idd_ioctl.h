#ifndef ZB_IDD_IOCTL_H
#define ZB_IDD_IOCTL_H

#include <stdint.h>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <winioctl.h>
#include <guiddef.h>
#else
#ifndef ZB_IDD_CTL_CODE
#define ZB_IDD_CTL_CODE(DeviceType, Function, Method, Access) \
    (((uint32_t)(DeviceType) << 16u) | ((uint32_t)(Access) << 14u) | \
     ((uint32_t)(Function) << 2u) | (uint32_t)(Method))
#endif
#ifndef METHOD_BUFFERED
#define METHOD_BUFFERED 0u
#endif
#ifndef FILE_ANY_ACCESS
#define FILE_ANY_ACCESS 0u
#endif
#ifndef FILE_READ_ACCESS
#define FILE_READ_ACCESS 0x0001u
#endif
#ifndef FILE_WRITE_ACCESS
#define FILE_WRITE_ACCESS 0x0002u
#endif
typedef struct ZbIddGuid {
    uint32_t Data1;
    uint16_t Data2;
    uint16_t Data3;
    uint8_t Data4[8];
} ZbIddGuid;
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* ============================================================================
 * ZeroBound UMDF 2.x Indirect Display Driver (ZeroBoundIdd) IOCTL Contract
 * ============================================================================ */

#define ZB_IDD_PROTOCOL_VERSION       1u
#define ZB_IDD_DRIVER_VERSION_MAJOR   1u
#define ZB_IDD_DRIVER_VERSION_MINOR   0u

#define ZB_IDD_MAX_MONITORS           4u
#define ZB_IDD_MAX_MODES_PER_MONITOR  16u
#define ZB_IDD_EDID_BASE_BYTES        128u
#define ZB_IDD_EDID_EXT_BYTES         128u
#define ZB_IDD_EDID_TOTAL_BYTES       256u
#define ZB_IDD_CONNECTOR_AUTO         0xFFFFFFFFu

#define ZB_IDD_MIN_WIDTH              320u
#define ZB_IDD_MAX_WIDTH              7680u
#define ZB_IDD_MIN_HEIGHT             240u
#define ZB_IDD_MAX_HEIGHT             4320u
#define ZB_IDD_MIN_REFRESH_HZ         24u
#define ZB_IDD_MAX_REFRESH_HZ         240u

#define ZB_IDD_HARDWARE_ID_W          L"Root\\ZeroBoundIdd"
#define ZB_IDD_SYMBOLIC_LINK_W        L"\\\\.\\ZeroBoundIdd"

/* Device Interface GUID: {9B4E2B14-6A8F-4E91-8C22-3D51A7F042B9} */
#ifdef _WIN32
static const GUID GUID_DEVINTERFACE_ZEROBOUND_IDD = {
    0x9b4e2b14u,
    0x6a8fu,
    0x4e91u,
    {0x8cu, 0x22u, 0x3du, 0x51u, 0xa7u, 0xf0u, 0x42u, 0xb9u}
};
#else
static const ZbIddGuid GUID_DEVINTERFACE_ZEROBOUND_IDD = {
    0x9b4e2b14u,
    0x6a8fu,
    0x4e91u,
    {0x8cu, 0x22u, 0x3du, 0x51u, 0xa7u, 0xf0u, 0x42u, 0xb9u}
};
#endif

#define FILE_DEVICE_ZEROBOUND_IDD     0x8000u

#ifdef _WIN32
#define IOCTL_ZB_IDD_ADD_MONITOR \
    CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x801u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_REMOVE_MONITOR \
    CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x802u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_UPDATE_MODES \
    CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x803u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_QUERY_STATE \
    CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x804u, METHOD_BUFFERED, FILE_READ_ACCESS)
#else
#define IOCTL_ZB_IDD_ADD_MONITOR \
    ZB_IDD_CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x801u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_REMOVE_MONITOR \
    ZB_IDD_CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x802u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_UPDATE_MODES \
    ZB_IDD_CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x803u, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
#define IOCTL_ZB_IDD_QUERY_STATE \
    ZB_IDD_CTL_CODE(FILE_DEVICE_ZEROBOUND_IDD, 0x804u, METHOD_BUFFERED, FILE_READ_ACCESS)
#endif

typedef enum ZbIddMonitorFlags {
    ZB_IDD_FLAG_NONE          = 0u,
    ZB_IDD_FLAG_HIDPI         = (1u << 0u), /* 2x Retina / HiDPI scaling hint */
    ZB_IDD_FLAG_HDR10_PQ      = (1u << 1u), /* SMPTE ST 2084 PQ 10-bit HDR */
    ZB_IDD_FLAG_BT2020        = (1u << 2u), /* Wide color gamut BT.2020 */
    ZB_IDD_FLAG_CUSTOM_EDID   = (1u << 3u), /* Caller supplied raw 128/256B EDID */
    ZB_IDD_FLAG_PRIVACY_ONLY  = (1u << 4u)  /* Virtual screen spawned for privacy blackout */
} ZbIddMonitorFlags;

typedef struct ZbIddDisplayMode {
    uint32_t width;           /* Pixels, e.g. 1920, 3840, 3440, 2400 */
    uint32_t height;          /* Pixels, e.g. 1080, 2160, 1440, 1080 */
    uint32_t refresh_hz;      /* Integer Hz, 24..240 */
    uint32_t refresh_millihz; /* Optional exact mHz (0 = refresh_hz * 1000) */
    uint32_t dpi_scale_pct;   /* Preferred DPI scale (100..300; 0 = auto) */
    uint32_t mode_flags;      /* Bitmask of ZbIddMonitorFlags */
} ZbIddDisplayMode;

typedef struct ZbIddAddMonitorRequest {
    uint32_t protocol_version;
    uint32_t connector_index; /* 0..3 or ZB_IDD_CONNECTOR_AUTO */
    uint32_t flags;           /* Bitmask of ZbIddMonitorFlags */
    uint32_t physical_width_mm;
    uint32_t physical_height_mm;
    uint32_t mode_count;
    ZbIddDisplayMode modes[ZB_IDD_MAX_MODES_PER_MONITOR];
    uint32_t custom_edid_len; /* 0 = driver generates EDID 1.4 + CTA-861 */
    uint8_t custom_edid[ZB_IDD_EDID_TOTAL_BYTES];
} ZbIddAddMonitorRequest;

typedef struct ZbIddAddMonitorResponse {
    uint32_t protocol_version;
    uint32_t connector_index;
    uint32_t monitor_id;
    uint32_t edid_bytes_used;
    uint32_t adapter_luid_low;
    int32_t adapter_luid_high;
} ZbIddAddMonitorResponse;

typedef struct ZbIddRemoveMonitorRequest {
    uint32_t protocol_version;
    uint32_t monitor_id;
} ZbIddRemoveMonitorRequest;

typedef struct ZbIddUpdateModesRequest {
    uint32_t protocol_version;
    uint32_t monitor_id;
    uint32_t flags;
    uint32_t mode_count;
    ZbIddDisplayMode modes[ZB_IDD_MAX_MODES_PER_MONITOR];
} ZbIddUpdateModesRequest;

typedef struct ZbIddMonitorInfo {
    uint32_t monitor_id;
    uint32_t connector_index;
    uint32_t active;
    uint32_t flags;
    uint32_t active_width;
    uint32_t active_height;
    uint32_t active_refresh_hz;
    uint32_t dpi_scale_pct;
    uint64_t swapchain_frame_count;
} ZbIddMonitorInfo;

typedef struct ZbIddQueryStateResponse {
    uint32_t protocol_version;
    uint32_t driver_version_major;
    uint32_t driver_version_minor;
    uint32_t active_monitor_count;
    uint32_t max_monitors;
    uint32_t adapter_luid_low;
    int32_t adapter_luid_high;
    ZbIddMonitorInfo monitors[ZB_IDD_MAX_MONITORS];
} ZbIddQueryStateResponse;

#ifdef __cplusplus
}
#endif

#endif /* ZB_IDD_IOCTL_H */
