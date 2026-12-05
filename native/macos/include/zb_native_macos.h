#ifndef ZB_NATIVE_MACOS_H
#define ZB_NATIVE_MACOS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum ZbMacStatus {
    ZB_MAC_OK = 0,
    ZB_MAC_ERR_INVALID_ARG = -1,
    ZB_MAC_ERR_TCC_DENIED = -2,
    ZB_MAC_ERR_TIMEOUT = -3,
    ZB_MAC_ERR_DISPLAY_LOST = -4,
    ZB_MAC_ERR_ENCODER_UNAVAILABLE = -5,
    ZB_MAC_ERR_DECODER_UNAVAILABLE = -6,
    ZB_MAC_ERR_OUT_OF_MEMORY = -7,
    ZB_MAC_ERR_UNSUPPORTED = -8,
    ZB_MAC_ERR_INTERNAL = -9
} ZbMacStatus;

typedef struct ZbMacDirtyRect {
    int32_t x;
    int32_t y;
    int32_t width;
    int32_t height;
} ZbMacDirtyRect;

typedef struct ZbMacCapturedFrame {
    void* cv_pixel_buffer;
    void* io_surface;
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
    ZbMacDirtyRect dirty_rects[8];
} ZbMacCapturedFrame;

typedef struct ZbMacEncoderConfig {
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
} ZbMacEncoderConfig;

typedef void (*ZbMacEncodedPacketCallback)(
    void* user_ctx,
    uint64_t frame_id,
    bool is_idr,
    const uint8_t* data,
    size_t len,
    uint64_t encode_done_us
);

typedef void (*ZbMacAudioPcmCallback)(
    void* user_ctx,
    const float* interleaved_pcm,
    size_t frame_count,
    uint64_t capture_ts_us
);

/* --- AV Subsystem (native/macos/src/av/) --- */

ZbMacStatus zb_mac_sck_create(
    uint32_t display_id,
    uint32_t target_fps,
    bool capture_audio,
    ZbMacAudioPcmCallback audio_cb,
    void* audio_ctx,
    void** out_handle
);
ZbMacStatus zb_mac_sck_acquire_frame(void* handle, uint32_t timeout_ms, ZbMacCapturedFrame* out_frame);
void zb_mac_sck_release_frame(void* handle, const ZbMacCapturedFrame* frame);
void zb_mac_sck_destroy(void* handle);

ZbMacStatus zb_mac_vt_encoder_create(const ZbMacEncoderConfig* config, void** out_handle);
ZbMacStatus zb_mac_vt_encoder_encode(
    void* handle,
    const ZbMacCapturedFrame* frame,
    bool force_idr,
    ZbMacEncodedPacketCallback cb,
    void* user_ctx
);
ZbMacStatus zb_mac_vt_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps);
void zb_mac_vt_encoder_destroy(void* handle);

ZbMacStatus zb_mac_vt_decoder_create(uint8_t codec, uint32_t width, uint32_t height, void** out_handle);
ZbMacStatus zb_mac_vt_decoder_decode(
    void* handle,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t frame_seq,
    void** out_cv_pixel_buffer
);
void zb_mac_vt_decoder_destroy(void* handle);

ZbMacStatus zb_mac_metal_renderer_create(void* ca_metal_layer, uint32_t width, uint32_t height, void** out_handle);
ZbMacStatus zb_mac_metal_renderer_present(void* handle, void* cv_pixel_buffer);
ZbMacStatus zb_mac_metal_renderer_resize(void* handle, uint32_t width, uint32_t height);
void zb_mac_metal_renderer_destroy(void* handle);

/* --- SYS Subsystem (native/macos/src/sys/) --- */

bool zb_mac_tcc_has_screen_recording(void);
bool zb_mac_tcc_request_screen_recording(void);
bool zb_mac_tcc_has_accessibility(void);
ZbMacStatus zb_mac_tcc_open_privacy_pane(uint8_t pane_kind);

ZbMacStatus zb_mac_input_create(void** out_handle);
ZbMacStatus zb_mac_input_move_abs(void* handle, double logical_x, double logical_y);
ZbMacStatus zb_mac_input_move_rel(void* handle, int16_t dx, int16_t dy);
ZbMacStatus zb_mac_input_mouse_button(void* handle, uint8_t button, bool pressed);
ZbMacStatus zb_mac_input_key(void* handle, uint16_t cg_keycode, bool pressed);
ZbMacStatus zb_mac_input_release_all(void* handle);
void zb_mac_input_destroy(void* handle);

ZbMacStatus zb_mac_virtual_display_create(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    bool hidpi,
    uint32_t* out_display_id
);
ZbMacStatus zb_mac_virtual_display_destroy(uint32_t display_id);
ZbMacStatus zb_mac_privacy_set_enabled(bool enabled);

#ifdef __cplusplus
}
#endif

#endif /* ZB_NATIVE_MACOS_H */
