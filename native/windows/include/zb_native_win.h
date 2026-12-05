#ifndef ZB_NATIVE_WIN_H
#define ZB_NATIVE_WIN_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum ZbWinStatus {
    ZB_WIN_OK = 0,
    ZB_WIN_ERR_INVALID_ARG = -1,
    ZB_WIN_ERR_DEVICE_LOST = -2,
    ZB_WIN_ERR_ACCESS_LOST = -3,
    ZB_WIN_ERR_TIMEOUT = -4,
    ZB_WIN_ERR_ENCODER_UNAVAILABLE = -5,
    ZB_WIN_ERR_DECODER_UNAVAILABLE = -6,
    ZB_WIN_ERR_OUT_OF_MEMORY = -7,
    ZB_WIN_ERR_DRIVER_MISSING = -8,
    ZB_WIN_ERR_UNSUPPORTED = -9,
    ZB_WIN_ERR_INTERNAL = -10
} ZbWinStatus;

typedef enum ZbWinCodecType {
    ZB_WIN_CODEC_H264 = 1,
    ZB_WIN_CODEC_HEVC = 2,
    ZB_WIN_CODEC_AV1 = 3
} ZbWinCodecType;

typedef enum ZbWinBackend {
    ZB_WIN_BACKEND_NVENC = 1,
    ZB_WIN_BACKEND_AMF = 2,
    ZB_WIN_BACKEND_INTEL_VPL = 3,
    ZB_WIN_BACKEND_MEDIA_FOUNDATION = 4,
    ZB_WIN_BACKEND_D3D11VA = 5,
    ZB_WIN_BACKEND_SOFTWARE = 255
} ZbWinBackend;

typedef struct ZbWinRect {
    int32_t x;
    int32_t y;
    int32_t width;
    int32_t height;
} ZbWinRect;

typedef struct ZbWinCapturedFrame {
    void* d3d11_texture;
    void* shared_nt_handle;
    uint32_t subresource_index;
    uint64_t keyed_mutex_key;
    uint64_t adapter_luid;
    uint32_t width;
    uint32_t height;
    uint8_t pixel_format;
    uint8_t color_space;
    uint8_t is_hdr;
    uint8_t cursor_included;
    uint64_t capture_start_us;
    uint64_t capture_done_us;
    uint64_t frame_seq;
    uint32_t dirty_rect_count;
    ZbWinRect dirty_rects[8];
} ZbWinCapturedFrame;

typedef struct ZbWinEncoderConfig {
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_kbps;
    uint32_t max_bitrate_kbps;
    uint16_t slice_count;
    uint16_t intra_refresh_frames;
    uint8_t codec;
    uint8_t pixel_format;
    uint8_t enable_ltr;
    uint8_t enable_10bit;
    uint8_t zero_reorder_delay;
} ZbWinEncoderConfig;

typedef void (*ZbWinEncodedSliceCallback)(
    void* user_ctx,
    uint64_t frame_id,
    uint16_t slice_idx,
    uint16_t total_slices,
    bool is_idr,
    bool is_gdr,
    const uint8_t* data,
    size_t len,
    uint64_t encode_done_us
);

/* --- AV Subsystem (native/windows/src/av/) --- */

ZbWinStatus zb_win_capture_create(uint32_t display_id, uint32_t target_fps, void** out_handle);
ZbWinStatus zb_win_capture_acquire(void* handle, uint32_t timeout_ms, ZbWinCapturedFrame* out_frame);
void zb_win_capture_release_frame(void* handle, const ZbWinCapturedFrame* frame);
void zb_win_capture_destroy(void* handle);

ZbWinStatus zb_win_encoder_create(
    const ZbWinEncoderConfig* config,
    ZbWinBackend* out_backend,
    void** out_handle
);
ZbWinStatus zb_win_encoder_encode(
    void* handle,
    const ZbWinCapturedFrame* frame,
    bool force_idr,
    int16_t mark_ltr_slot,
    ZbWinEncodedSliceCallback cb,
    void* user_ctx
);
ZbWinStatus zb_win_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps, uint32_t max_kbps);
ZbWinStatus zb_win_encoder_reconfigure(void* handle, const ZbWinEncoderConfig* config);
void zb_win_encoder_destroy(void* handle);

ZbWinStatus zb_win_renderer_create(void* hwnd, uint32_t width, uint32_t height, void** out_handle);
ZbWinStatus zb_win_renderer_decode_and_present(
    void* handle,
    uint8_t codec,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t frame_seq,
    bool allow_tearing
);
ZbWinStatus zb_win_renderer_resize(void* handle, uint32_t width, uint32_t height);
void zb_win_renderer_destroy(void* handle);

ZbWinStatus zb_win_wasapi_capture_create(uint32_t sample_rate, uint16_t channels, void** out_handle);
ZbWinStatus zb_win_wasapi_capture_read(void* handle, float* out_pcm, size_t max_frames, size_t* out_frames);
void zb_win_wasapi_capture_destroy(void* handle);

/* --- SYS Subsystem (native/windows/src/sys/) --- */

ZbWinStatus zb_win_input_create(void** out_handle);
ZbWinStatus zb_win_input_send_mouse_abs(void* handle, uint32_t norm_x, uint32_t norm_y);
ZbWinStatus zb_win_input_send_mouse_rel(void* handle, int16_t dx, int16_t dy);
ZbWinStatus zb_win_input_send_mouse_button(void* handle, uint8_t button, bool pressed);
ZbWinStatus zb_win_input_send_key(void* handle, uint16_t scancode, bool extended, bool pressed);
ZbWinStatus zb_win_input_release_all(void* handle);
ZbWinStatus zb_win_vigem_ensure(void* handle, uint8_t slot_index);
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
);
ZbWinStatus zb_win_vigem_remove(void* handle, uint8_t slot_index);
void zb_win_input_destroy(void* handle);

ZbWinStatus zb_win_privacy_enable(bool prefer_idd_blackout);
ZbWinStatus zb_win_privacy_disable(void);
ZbWinStatus zb_win_virtual_display_create(uint32_t width, uint32_t height, uint32_t fps, uint32_t* out_display_id);
ZbWinStatus zb_win_virtual_display_destroy(uint32_t display_id);
ZbWinStatus zb_win_session0_send_sas(void);

#ifdef __cplusplus
}
#endif

#endif /* ZB_NATIVE_WIN_H */
