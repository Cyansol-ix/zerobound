#include "decoder_internal.hpp"

#ifdef __ANDROID__

#include <cmath>
#include <dlfcn.h>
#include <mutex>

namespace zb::android::av {
namespace {

constexpr const char* kSurfaceLogTag = "zb_av_surface";

#if __ANDROID_API__ >= 30
constexpr int8_t kFrameRateCompatFixedSource = ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_FIXED_SOURCE;
#else
// Matches ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_FIXED_SOURCE (API 30+).
constexpr int8_t kFrameRateCompatFixedSource = 1;
#endif

using SetFrameRateFn = int32_t (*)(ANativeWindow*, float, int8_t);

SetFrameRateFn resolve_set_frame_rate_fn() noexcept {
    static std::once_flag once;
    static SetFrameRateFn fn = nullptr;
    std::call_once(once, []() {
        if (android_get_device_api_level() < 30) {
            return;
        }
        void* sym = dlsym(RTLD_DEFAULT, "ANativeWindow_setFrameRate");
        if (sym == nullptr) {
            void* lib = dlopen("libandroid.so", RTLD_NOLOAD | RTLD_LAZY);
            if (lib == nullptr) {
                lib = dlopen("libandroid.so", RTLD_NOW | RTLD_LOCAL);
            }
            if (lib != nullptr) {
                sym = dlsym(lib, "ANativeWindow_setFrameRate");
            }
        }
        fn = reinterpret_cast<SetFrameRateFn>(sym);
    });
    return fn;
}

void apply_surface_frame_rate(ANativeWindow* window, float target_fps) noexcept {
    if (window == nullptr || target_fps <= 0.0f) {
        return;
    }
    const SetFrameRateFn set_frame_rate = resolve_set_frame_rate_fn();
    if (set_frame_rate == nullptr) {
        return;
    }
    const int32_t rc = set_frame_rate(window, target_fps, kFrameRateCompatFixedSource);
    if (rc != 0) {
        __android_log_print(ANDROID_LOG_WARN, kSurfaceLogTag,
                            "ANativeWindow_setFrameRate(%.2f) returned %d", target_fps, rc);
    }
}

} // namespace
} // namespace zb::android::av

extern "C" {

ZbAndroidStatus zb_and_decoder_set_surface(void* handle, void* a_native_window, float target_fps) {
    if (handle == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    if (!std::isfinite(target_fps) || target_fps < 0.0f) {
        return ZB_AND_ERR_INVALID_ARG;
    }

    auto* dec = static_cast<zb::android::av::ZbAndroidDecoder*>(handle);
    std::lock_guard<std::mutex> lock(dec->lifecycle_mu);

    auto* new_win = static_cast<ANativeWindow*>(a_native_window);

    // Surface detached / destroyed: quiesce submit_au, stop codec cleanly, release window.
    if (new_win == nullptr) {
        dec->surface_active.store(false, std::memory_order_seq_cst);
        dec->flushing.store(true, std::memory_order_seq_cst);
        zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);

        if (dec->codec != nullptr && dec->configured) {
            dec->pending_render_idx.store(-1, std::memory_order_release);
            AMediaCodec_stop(dec->codec);
            dec->configured = false;
            zb::android::av::zb_and_decoder_reset_queues_locked(dec);
        }
        if (dec->window != nullptr) {
            ANativeWindow_release(dec->window);
            dec->window = nullptr;
        }
        dec->flushing.store(false, std::memory_order_release);
        return ZB_AND_OK;
    }

    // Acquire strong reference before manipulating or swapping surface.
    ANativeWindow_acquire(new_win);
    zb::android::av::apply_surface_frame_rate(new_win, target_fps);

    // Same surface re-applied (e.g. dynamic target_fps update).
    if (new_win == dec->window) {
        ANativeWindow_release(new_win);
        if (!dec->configured) {
            return zb::android::av::zb_and_decoder_configure_and_start_locked(dec);
        }
        return ZB_AND_OK;
    }

    dec->flushing.store(true, std::memory_order_seq_cst);
    zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);

    // Hot surface swap on running AMediaCodec.
    if (dec->codec != nullptr && dec->configured) {
        const media_status_t swap_st = AMediaCodec_setOutputSurface(dec->codec, new_win);
        if (swap_st == AMEDIA_OK) {
            if (dec->window != nullptr) {
                ANativeWindow_release(dec->window);
            }
            dec->window = new_win;
            dec->surface_active.store(true, std::memory_order_release);
            dec->flushing.store(false, std::memory_order_release);
            return ZB_AND_OK;
        }

        __android_log_print(ANDROID_LOG_WARN, zb::android::av::kSurfaceLogTag,
                            "AMediaCodec_setOutputSurface failed (%d); reconfiguring with new surface",
                            static_cast<int>(swap_st));
        dec->surface_active.store(false, std::memory_order_seq_cst);
        AMediaCodec_stop(dec->codec);
        dec->configured = false;
        zb::android::av::zb_and_decoder_reset_queues_locked(dec);
    }

    if (dec->window != nullptr) {
        ANativeWindow_release(dec->window);
    }
    dec->window = new_win;

    const ZbAndroidStatus cfg_st = zb::android::av::zb_and_decoder_configure_and_start_locked(dec);
    dec->flushing.store(false, std::memory_order_release);
    return cfg_st;
}

} // extern "C"

#else // !__ANDROID__

extern "C" {

ZbAndroidStatus zb_and_decoder_set_surface(void* handle, void* a_native_window, float target_fps) {
    (void)handle;
    (void)a_native_window;
    (void)target_fps;
    return ZB_AND_ERR_UNSUPPORTED;
}

} // extern "C"

#endif // __ANDROID__
