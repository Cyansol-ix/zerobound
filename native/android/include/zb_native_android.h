#ifndef ZB_NATIVE_ANDROID_H
#define ZB_NATIVE_ANDROID_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum ZbAndroidStatus {
    ZB_AND_OK = 0,
    ZB_AND_ERR_INVALID_ARG = -1,
    ZB_AND_ERR_SURFACE_LOST = -2,
    ZB_AND_ERR_CODEC_FAILED = -3,
    ZB_AND_ERR_AUDIO_FAILED = -4,
    ZB_AND_ERR_TIMEOUT = -5,
    ZB_AND_ERR_UNSUPPORTED = -6,
    ZB_AND_ERR_INTERNAL = -7
} ZbAndroidStatus;

typedef enum ZbAndroidCodec {
    ZB_AND_CODEC_H264 = 1,
    ZB_AND_CODEC_HEVC = 2,
    ZB_AND_CODEC_AV1 = 3
} ZbAndroidCodec;

typedef struct ZbAndroidDecodeMetrics {
    uint64_t frame_seq;
    uint32_t decode_us;
    uint32_t queue_depth;
    bool dropped_stale;
} ZbAndroidDecodeMetrics;

/* --- AV Subsystem (native/android/src/av/) --- */

ZbAndroidStatus zb_and_decoder_create(
    uint8_t codec,
    uint32_t width,
    uint32_t height,
    void* a_native_window,
    void** out_handle
);
ZbAndroidStatus zb_and_decoder_set_surface(void* handle, void* a_native_window, float target_fps);
ZbAndroidStatus zb_and_decoder_submit_au(
    void* handle,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t pts_us,
    uint64_t frame_seq,
    ZbAndroidDecodeMetrics* out_metrics
);
ZbAndroidStatus zb_and_decoder_flush(void* handle);
void zb_and_decoder_destroy(void* handle);

ZbAndroidStatus zb_and_audio_create(
    uint32_t sample_rate,
    uint16_t channels,
    uint32_t target_buffer_ms,
    void** out_handle
);
ZbAndroidStatus zb_and_audio_write_pcm(void* handle, const float* interleaved_pcm, size_t frame_count, size_t* out_written);
float zb_and_audio_get_latency_ms(void* handle);
void zb_and_audio_destroy(void* handle);

/* --- SYS Subsystem (native/android/src/sys/) --- */

ZbAndroidStatus zb_and_input_set_pointer_capture(void* surface_view_ref, bool enabled);
ZbAndroidStatus zb_and_rumble_vibrate(uint8_t slot_index, uint16_t large_motor, uint16_t small_motor);
ZbAndroidStatus zb_and_wifi_low_latency_lock(bool acquire);

#ifdef __cplusplus
}
#endif

#endif /* ZB_NATIVE_ANDROID_H */
