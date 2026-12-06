#ifndef ZB_BRIDGE_HEADER_H
#define ZB_BRIDGE_HEADER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct ZbFfiRuntimeHandle ZbFfiRuntimeHandle;

typedef struct ZbCInputPacket {
    uint8_t kind;
    uint8_t slot_or_button;
    uint8_t pressed;
    uint8_t modifiers;
    int32_t x_or_dx;
    int32_t y_or_dy;
    uint32_t code_or_buttons;
    uint16_t lt;
    uint16_t rt;
    int16_t rx;
    int16_t ry;
} ZbCInputPacket;

typedef struct ZbCSessionMetrics {
    uint64_t session_id;
    uint8_t link_badge;
    uint8_t reserved[3];
    float rtt_ms;
    float pipeline_latency_ms;
    float fps;
    uint32_t bitrate_kbps;
    float packet_loss_pct;
} ZbCSessionMetrics;

ZbFfiRuntimeHandle* zb_ffi_runtime_create(void);
void zb_ffi_runtime_destroy(ZbFfiRuntimeHandle* runtime_ptr);

int32_t zb_ffi_attach_native_window(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id,
    void* native_handle
);

int32_t zb_ffi_detach_native_window(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id
);

int32_t zb_push_input_packet(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id,
    const ZbCInputPacket* packet
);

int32_t zb_ffi_get_session_metrics(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id,
    ZbCSessionMetrics* out_metrics
);

int32_t zb_ffi_disconnect_host(
    ZbFfiRuntimeHandle* runtime_ptr,
    uint64_t session_id
);

#ifdef __cplusplus
}
#endif

#endif /* ZB_BRIDGE_HEADER_H */
