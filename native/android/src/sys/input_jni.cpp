#include "zb_native_android.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <mutex>

#ifdef __ANDROID__
#include <jni.h>
#endif

namespace zb::and_sys {

constexpr uint8_t kMaxGamepadSlots = 4u;
constexpr int64_t kRumblePulseDurationMs = 25;
constexpr int32_t kWifiModeFullLowLatency = 4; // WifiManager.WIFI_MODE_FULL_LOW_LATENCY (API 29+)

// Converts Android MotionEvent stick axis [-1.0, 1.0] to XInput signed 16-bit [-32768, 32767].
// When invert_y is true (AXIS_Y / AXIS_RZ), up (-1.0 in Android) maps to +32767 (XInput up-positive).
inline int16_t normalize_stick_axis(float raw_axis, bool invert_y) noexcept {
    if (!std::isfinite(raw_axis)) {
        return 0;
    }
    float v = std::clamp(raw_axis, -1.0f, 1.0f);
    if (invert_y) {
        v = -v;
    }
    if (v >= 0.0f) {
        return static_cast<int16_t>(std::clamp(std::lround(static_cast<double>(v) * 32767.0), 0L, 32767L));
    }
    return static_cast<int16_t>(std::clamp(std::lround(static_cast<double>(v) * 32768.0), -32768L, 0L));
}

// Converts Android trigger axis [0.0, 1.0] to 16-bit linear trigger [0, 65535].
inline uint16_t normalize_trigger_axis(float raw_axis) noexcept {
    if (!std::isfinite(raw_axis)) {
        return 0u;
    }
    const float v = std::clamp(raw_axis, 0.0f, 1.0f);
    return static_cast<uint16_t>(std::clamp(std::lround(static_cast<double>(v) * 65535.0), 0L, 65535L));
}

// Computes VibrationEffect amplitude [1..=255] from 16-bit (large_motor, small_motor),
// or 0 when both motors are stopped (signaling cancel()).
inline int32_t compute_weighted_amplitude(uint16_t large_motor, uint16_t small_motor) noexcept {
    if (large_motor == 0u && small_motor == 0u) {
        return 0;
    }
    const double large8 = static_cast<double>(large_motor >> 8u);
    const double small8 = static_cast<double>(small_motor >> 8u);
    const double weighted = large8 * 0.7 + small8 * 0.3;
    return static_cast<int32_t>(std::clamp(std::lround(weighted), 1L, 255L));
}

inline int32_t motor_u16_to_amplitude(uint16_t motor) noexcept {
    if (motor == 0u) {
        return 0;
    }
    return std::max<int32_t>(1, static_cast<int32_t>(motor >> 8u));
}

#ifdef __ANDROID__

struct JniGlobalState {
    std::atomic<JavaVM*> vm{nullptr};
    std::atomic<int32_t> sdk_int{29};
    std::mutex mutex;
    jobject app_context = nullptr;
    jobject wifi_lock = nullptr;
    bool wifi_lock_held = false;
    std::array<std::atomic<int32_t>, kMaxGamepadSlots> slot_device_ids{};

    JniGlobalState() noexcept {
        for (auto& id : slot_device_ids) {
            id.store(-1, std::memory_order_relaxed);
        }
    }
};

static JniGlobalState& global_state() noexcept {
    static JniGlobalState state;
    return state;
}

class ScopedJniEnv {
public:
    ScopedJniEnv() noexcept {
        JavaVM* vm = global_state().vm.load(std::memory_order_acquire);
        if (vm == nullptr) {
            return;
        }
        const jint status = vm->GetEnv(reinterpret_cast<void**>(&env_), JNI_VERSION_1_6);
        if (status == JNI_OK) {
            return;
        }
        if (status == JNI_EDETACHED) {
            if (vm->AttachCurrentThread(&env_, nullptr) == JNI_OK) {
                attached_ = true;
            } else {
                env_ = nullptr;
            }
        }
    }

    ~ScopedJniEnv() noexcept {
        if (attached_) {
            JavaVM* vm = global_state().vm.load(std::memory_order_acquire);
            if (vm != nullptr) {
                vm->DetachCurrentThread();
            }
        }
    }

    ScopedJniEnv(const ScopedJniEnv&) = delete;
    ScopedJniEnv& operator=(const ScopedJniEnv&) = delete;

    JNIEnv* get() const noexcept { return env_; }

private:
    JNIEnv* env_ = nullptr;
    bool attached_ = false;
};

static bool clear_exception_if_any(JNIEnv* env) noexcept {
    if (env != nullptr && env->ExceptionCheck() == JNI_TRUE) {
        env->ExceptionClear();
        return true;
    }
    return false;
}

static jobject create_oneshot_effect(JNIEnv* env, int64_t duration_ms, int32_t amplitude) noexcept {
    jclass effect_cls = env->FindClass("android/os/VibrationEffect");
    if (clear_exception_if_any(env) || effect_cls == nullptr) {
        return nullptr;
    }
    jmethodID create_oneshot = env->GetStaticMethodID(
        effect_cls,
        "createOneShot",
        "(JI)Landroid/os/VibrationEffect;"
    );
    if (clear_exception_if_any(env) || create_oneshot == nullptr) {
        env->DeleteLocalRef(effect_cls);
        return nullptr;
    }
    jobject effect = env->CallStaticObjectMethod(
        effect_cls,
        create_oneshot,
        static_cast<jlong>(duration_ms),
        static_cast<jint>(amplitude)
    );
    env->DeleteLocalRef(effect_cls);
    if (clear_exception_if_any(env)) {
        if (effect != nullptr) {
            env->DeleteLocalRef(effect);
        }
        return nullptr;
    }
    return effect;
}

static ZbAndroidStatus vibrate_single_vibrator(
    JNIEnv* env,
    jobject vibrator,
    int32_t amplitude
) noexcept {
    if (vibrator == nullptr) {
        return ZB_AND_ERR_UNSUPPORTED;
    }
    jclass vib_cls = env->GetObjectClass(vibrator);
    if (clear_exception_if_any(env) || vib_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    jmethodID has_vib_mid = env->GetMethodID(vib_cls, "hasVibrator", "()Z");
    if (!clear_exception_if_any(env) && has_vib_mid != nullptr) {
        const jboolean has_vib = env->CallBooleanMethod(vibrator, has_vib_mid);
        if (clear_exception_if_any(env)) {
            env->DeleteLocalRef(vib_cls);
            return ZB_AND_ERR_INTERNAL;
        }
        if (has_vib == JNI_FALSE) {
            env->DeleteLocalRef(vib_cls);
            return ZB_AND_ERR_UNSUPPORTED;
        }
    }

    if (amplitude <= 0) {
        jmethodID cancel_mid = env->GetMethodID(vib_cls, "cancel", "()V");
        if (clear_exception_if_any(env) || cancel_mid == nullptr) {
            env->DeleteLocalRef(vib_cls);
            return ZB_AND_ERR_INTERNAL;
        }
        env->CallVoidMethod(vibrator, cancel_mid);
        const bool threw = clear_exception_if_any(env);
        env->DeleteLocalRef(vib_cls);
        return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
    }

    jobject effect = create_oneshot_effect(env, kRumblePulseDurationMs, amplitude);
    if (effect == nullptr) {
        env->DeleteLocalRef(vib_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    jmethodID vibrate_mid = env->GetMethodID(vib_cls, "vibrate", "(Landroid/os/VibrationEffect;)V");
    if (clear_exception_if_any(env) || vibrate_mid == nullptr) {
        env->DeleteLocalRef(effect);
        env->DeleteLocalRef(vib_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    env->CallVoidMethod(vibrator, vibrate_mid, effect);
    const bool threw = clear_exception_if_any(env);
    env->DeleteLocalRef(effect);
    env->DeleteLocalRef(vib_cls);
    return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
}

// API 31+ VibratorManager dual-motor (parallel) or single-motor vibration.
static ZbAndroidStatus vibrate_manager_api31(
    JNIEnv* env,
    jobject vib_mgr,
    uint16_t large_motor,
    uint16_t small_motor,
    int32_t weighted_amp
) noexcept {
    jclass mgr_cls = env->GetObjectClass(vib_mgr);
    if (clear_exception_if_any(env) || mgr_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    jmethodID get_ids_mid = env->GetMethodID(mgr_cls, "getVibratorIds", "()[I");
    if (clear_exception_if_any(env) || get_ids_mid == nullptr) {
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    auto ids_arr = static_cast<jintArray>(env->CallObjectMethod(vib_mgr, get_ids_mid));
    if (clear_exception_if_any(env) || ids_arr == nullptr) {
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_UNSUPPORTED;
    }

    const jsize id_count = env->GetArrayLength(ids_arr);
    if (id_count <= 0) {
        env->DeleteLocalRef(ids_arr);
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_UNSUPPORTED;
    }

    if (weighted_amp <= 0) {
        jmethodID cancel_mid = env->GetMethodID(mgr_cls, "cancel", "()V");
        env->DeleteLocalRef(ids_arr);
        if (clear_exception_if_any(env) || cancel_mid == nullptr) {
            env->DeleteLocalRef(mgr_cls);
            return ZB_AND_ERR_INTERNAL;
        }
        env->CallVoidMethod(vib_mgr, cancel_mid);
        const bool threw = clear_exception_if_any(env);
        env->DeleteLocalRef(mgr_cls);
        return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
    }

    jclass combined_cls = env->FindClass("android/os/CombinedVibration");
    if (clear_exception_if_any(env) || combined_cls == nullptr) {
        env->DeleteLocalRef(ids_arr);
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    jobject combined_vib = nullptr;
    if (id_count >= 2) {
        jint motor_ids[2] = {0, 0};
        env->GetIntArrayRegion(ids_arr, 0, 2, motor_ids);
        if (!clear_exception_if_any(env)) {
            jmethodID start_parallel_mid = env->GetStaticMethodID(
                combined_cls,
                "startParallel",
                "()Landroid/os/CombinedVibration$ParallelCombination;"
            );
            if (!clear_exception_if_any(env) && start_parallel_mid != nullptr) {
                jobject builder = env->CallStaticObjectMethod(combined_cls, start_parallel_mid);
                if (clear_exception_if_any(env)) {
                    if (builder != nullptr) {
                        env->DeleteLocalRef(builder);
                        builder = nullptr;
                    }
                }
                if (builder != nullptr) {
                    jclass builder_cls = env->GetObjectClass(builder);
                    if (clear_exception_if_any(env)) {
                        if (builder_cls != nullptr) {
                            env->DeleteLocalRef(builder_cls);
                            builder_cls = nullptr;
                        }
                    }
                    if (builder_cls != nullptr) {
                        jmethodID add_mid = env->GetMethodID(
                            builder_cls,
                            "addVibrator",
                            "(ILandroid/os/VibrationEffect;)Landroid/os/CombinedVibration$ParallelCombination;"
                        );
                        if (clear_exception_if_any(env)) {
                            add_mid = nullptr;
                        }
                        jmethodID combine_mid = nullptr;
                        if (add_mid != nullptr) {
                            combine_mid = env->GetMethodID(
                                builder_cls,
                                "combine",
                                "()Landroid/os/CombinedVibration;"
                            );
                            if (clear_exception_if_any(env)) {
                                combine_mid = nullptr;
                            }
                        }
                        if (add_mid != nullptr && combine_mid != nullptr) {
                            const int32_t large_amp = motor_u16_to_amplitude(large_motor);
                            const int32_t small_amp = motor_u16_to_amplitude(small_motor);
                            bool add_ok = true;
                            if (large_amp > 0) {
                                jobject eff_l = create_oneshot_effect(env, kRumblePulseDurationMs, large_amp);
                                if (eff_l != nullptr) {
                                    jobject ret = env->CallObjectMethod(builder, add_mid, motor_ids[0], eff_l);
                                    if (clear_exception_if_any(env)) {
                                        add_ok = false;
                                    }
                                    if (ret != nullptr) {
                                        env->DeleteLocalRef(ret);
                                    }
                                    env->DeleteLocalRef(eff_l);
                                }
                            }
                            if (add_ok && small_amp > 0) {
                                jobject eff_s = create_oneshot_effect(env, kRumblePulseDurationMs, small_amp);
                                if (eff_s != nullptr) {
                                    jobject ret = env->CallObjectMethod(builder, add_mid, motor_ids[1], eff_s);
                                    if (clear_exception_if_any(env)) {
                                        add_ok = false;
                                    }
                                    if (ret != nullptr) {
                                        env->DeleteLocalRef(ret);
                                    }
                                    env->DeleteLocalRef(eff_s);
                                }
                            }
                            if (add_ok) {
                                combined_vib = env->CallObjectMethod(builder, combine_mid);
                                if (clear_exception_if_any(env)) {
                                    if (combined_vib != nullptr) {
                                        env->DeleteLocalRef(combined_vib);
                                        combined_vib = nullptr;
                                    }
                                }
                            }
                        }
                        env->DeleteLocalRef(builder_cls);
                    }
                    env->DeleteLocalRef(builder);
                }
            }
        }
    }

    if (combined_vib == nullptr) {
        jobject effect = create_oneshot_effect(env, kRumblePulseDurationMs, weighted_amp);
        if (effect != nullptr) {
            jmethodID create_parallel_mid = env->GetStaticMethodID(
                combined_cls,
                "createParallel",
                "(Landroid/os/VibrationEffect;)Landroid/os/CombinedVibration;"
            );
            if (!clear_exception_if_any(env) && create_parallel_mid != nullptr) {
                combined_vib = env->CallStaticObjectMethod(combined_cls, create_parallel_mid, effect);
                if (clear_exception_if_any(env)) {
                    if (combined_vib != nullptr) {
                        env->DeleteLocalRef(combined_vib);
                        combined_vib = nullptr;
                    }
                }
            }
            env->DeleteLocalRef(effect);
        }
    }

    env->DeleteLocalRef(combined_cls);
    env->DeleteLocalRef(ids_arr);

    if (combined_vib == nullptr) {
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    jmethodID vibrate_mid = env->GetMethodID(mgr_cls, "vibrate", "(Landroid/os/CombinedVibration;)V");
    if (clear_exception_if_any(env) || vibrate_mid == nullptr) {
        env->DeleteLocalRef(combined_vib);
        env->DeleteLocalRef(mgr_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    env->CallVoidMethod(vib_mgr, vibrate_mid, combined_vib);
    const bool threw = clear_exception_if_any(env);
    env->DeleteLocalRef(combined_vib);
    env->DeleteLocalRef(mgr_cls);
    return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
}

static ZbAndroidStatus vibrate_input_device(
    JNIEnv* env,
    int32_t device_id,
    uint16_t large_motor,
    uint16_t small_motor,
    int32_t weighted_amp
) noexcept {
    if (device_id < 0) {
        return ZB_AND_ERR_UNSUPPORTED;
    }
    jclass input_dev_cls = env->FindClass("android/view/InputDevice");
    if (clear_exception_if_any(env) || input_dev_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }
    jmethodID get_dev_mid = env->GetStaticMethodID(
        input_dev_cls,
        "getDevice",
        "(I)Landroid/view/InputDevice;"
    );
    if (clear_exception_if_any(env) || get_dev_mid == nullptr) {
        env->DeleteLocalRef(input_dev_cls);
        return ZB_AND_ERR_INTERNAL;
    }
    jobject input_dev = env->CallStaticObjectMethod(
        input_dev_cls,
        get_dev_mid,
        static_cast<jint>(device_id)
    );
    if (clear_exception_if_any(env) || input_dev == nullptr) {
        env->DeleteLocalRef(input_dev_cls);
        return ZB_AND_ERR_UNSUPPORTED;
    }

    const int32_t sdk = global_state().sdk_int.load(std::memory_order_acquire);
    ZbAndroidStatus result = ZB_AND_ERR_UNSUPPORTED;

    if (sdk >= 31) {
        jmethodID get_vmgr_mid = env->GetMethodID(
            input_dev_cls,
            "getVibratorManager",
            "()Landroid/os/VibratorManager;"
        );
        if (!clear_exception_if_any(env) && get_vmgr_mid != nullptr) {
            jobject vib_mgr = env->CallObjectMethod(input_dev, get_vmgr_mid);
            if (!clear_exception_if_any(env) && vib_mgr != nullptr) {
                result = vibrate_manager_api31(env, vib_mgr, large_motor, small_motor, weighted_amp);
                env->DeleteLocalRef(vib_mgr);
            }
        }
    }

    if (result == ZB_AND_ERR_UNSUPPORTED) {
        jmethodID get_vib_mid = env->GetMethodID(input_dev_cls, "getVibrator", "()Landroid/os/Vibrator;");
        if (!clear_exception_if_any(env) && get_vib_mid != nullptr) {
            jobject vib = env->CallObjectMethod(input_dev, get_vib_mid);
            if (!clear_exception_if_any(env) && vib != nullptr) {
                result = vibrate_single_vibrator(env, vib, weighted_amp);
                env->DeleteLocalRef(vib);
            }
        }
    }

    env->DeleteLocalRef(input_dev);
    env->DeleteLocalRef(input_dev_cls);
    return result;
}

static ZbAndroidStatus vibrate_system_haptics(
    JNIEnv* env,
    jobject app_context,
    int32_t weighted_amp
) noexcept {
    if (app_context == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    jclass ctx_cls = env->GetObjectClass(app_context);
    if (clear_exception_if_any(env) || ctx_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }
    jmethodID get_svc_mid = env->GetMethodID(
        ctx_cls,
        "getSystemService",
        "(Ljava/lang/String;)Ljava/lang/Object;"
    );
    if (clear_exception_if_any(env) || get_svc_mid == nullptr) {
        env->DeleteLocalRef(ctx_cls);
        return ZB_AND_ERR_INTERNAL;
    }

    const int32_t sdk = global_state().sdk_int.load(std::memory_order_acquire);
    jobject vibrator = nullptr;

    if (sdk >= 31) {
        jstring svc_name = env->NewStringUTF("vibrator_manager");
        jobject vib_mgr = (!clear_exception_if_any(env) && svc_name != nullptr)
            ? env->CallObjectMethod(app_context, get_svc_mid, svc_name)
            : nullptr;
        if (svc_name != nullptr) {
            env->DeleteLocalRef(svc_name);
        }
        if (clear_exception_if_any(env)) {
            if (vib_mgr != nullptr) {
                env->DeleteLocalRef(vib_mgr);
                vib_mgr = nullptr;
            }
        }
        if (vib_mgr != nullptr) {
            jclass mgr_cls = env->GetObjectClass(vib_mgr);
            if (clear_exception_if_any(env)) {
                if (mgr_cls != nullptr) {
                    env->DeleteLocalRef(mgr_cls);
                    mgr_cls = nullptr;
                }
            }
            if (mgr_cls != nullptr) {
                jmethodID get_def_mid = env->GetMethodID(
                    mgr_cls,
                    "getDefaultVibrator",
                    "()Landroid/os/Vibrator;"
                );
                if (!clear_exception_if_any(env) && get_def_mid != nullptr) {
                    vibrator = env->CallObjectMethod(vib_mgr, get_def_mid);
                    if (clear_exception_if_any(env)) {
                        if (vibrator != nullptr) {
                            env->DeleteLocalRef(vibrator);
                            vibrator = nullptr;
                        }
                    }
                }
                env->DeleteLocalRef(mgr_cls);
            }
            env->DeleteLocalRef(vib_mgr);
        }
    }

    if (vibrator == nullptr) {
        jstring svc_name = env->NewStringUTF("vibrator");
        vibrator = (!clear_exception_if_any(env) && svc_name != nullptr)
            ? env->CallObjectMethod(app_context, get_svc_mid, svc_name)
            : nullptr;
        if (svc_name != nullptr) {
            env->DeleteLocalRef(svc_name);
        }
        if (clear_exception_if_any(env)) {
            if (vibrator != nullptr) {
                env->DeleteLocalRef(vibrator);
                vibrator = nullptr;
            }
        }
    }

    env->DeleteLocalRef(ctx_cls);

    if (vibrator == nullptr) {
        return ZB_AND_ERR_UNSUPPORTED;
    }

    const ZbAndroidStatus status = vibrate_single_vibrator(env, vibrator, weighted_amp);
    env->DeleteLocalRef(vibrator);
    return status;
}

#endif // __ANDROID__

} // namespace zb::and_sys

extern "C" {

#ifdef __ANDROID__

jint JNI_OnLoad(JavaVM* vm, void* /*reserved*/) {
    if (vm == nullptr) {
        return JNI_ERR;
    }
    auto& state = zb::and_sys::global_state();
    state.vm.store(vm, std::memory_order_release);

    JNIEnv* env = nullptr;
    if (vm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6) == JNI_OK && env != nullptr) {
        jclass ver_cls = env->FindClass("android/os/Build$VERSION");
        if (!zb::and_sys::clear_exception_if_any(env) && ver_cls != nullptr) {
            jfieldID sdk_fid = env->GetStaticFieldID(ver_cls, "SDK_INT", "I");
            if (!zb::and_sys::clear_exception_if_any(env) && sdk_fid != nullptr) {
                const jint sdk = env->GetStaticIntField(ver_cls, sdk_fid);
                if (!zb::and_sys::clear_exception_if_any(env) && sdk > 0) {
                    state.sdk_int.store(static_cast<int32_t>(sdk), std::memory_order_release);
                }
            }
            env->DeleteLocalRef(ver_cls);
        }
    }
    return JNI_VERSION_1_6;
}

void JNI_OnUnload(JavaVM* vm, void* /*reserved*/) {
    auto& state = zb::and_sys::global_state();
    JNIEnv* env = nullptr;
    if (vm != nullptr && vm->GetEnv(reinterpret_cast<void**>(&env), JNI_VERSION_1_6) == JNI_OK && env != nullptr) {
        std::lock_guard<std::mutex> lock(state.mutex);
        if (state.wifi_lock != nullptr) {
            if (state.wifi_lock_held) {
                jclass lock_cls = env->GetObjectClass(state.wifi_lock);
                if (zb::and_sys::clear_exception_if_any(env)) {
                    if (lock_cls != nullptr) {
                        env->DeleteLocalRef(lock_cls);
                        lock_cls = nullptr;
                    }
                }
                if (lock_cls != nullptr) {
                    jmethodID rel_mid = env->GetMethodID(lock_cls, "release", "()V");
                    if (!zb::and_sys::clear_exception_if_any(env) && rel_mid != nullptr) {
                        env->CallVoidMethod(state.wifi_lock, rel_mid);
                        (void)zb::and_sys::clear_exception_if_any(env);
                    }
                    env->DeleteLocalRef(lock_cls);
                }
                state.wifi_lock_held = false;
            }
            env->DeleteGlobalRef(state.wifi_lock);
            state.wifi_lock = nullptr;
        }
        if (state.app_context != nullptr) {
            env->DeleteGlobalRef(state.app_context);
            state.app_context = nullptr;
        }
    }
    state.vm.store(nullptr, std::memory_order_release);
}

// Registers the Android Application Context (global ref) for WifiLock & system haptics.
ZbAndroidStatus zb_and_sys_set_app_context(void* context_ref) {
    zb::and_sys::ScopedJniEnv scoped_env;
    JNIEnv* env = scoped_env.get();
    if (env == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    auto& state = zb::and_sys::global_state();
    std::lock_guard<std::mutex> lock(state.mutex);
    if (state.app_context != nullptr) {
        env->DeleteGlobalRef(state.app_context);
        state.app_context = nullptr;
    }
    if (context_ref == nullptr) {
        return ZB_AND_OK;
    }

    auto local_ctx = static_cast<jobject>(context_ref);
    jclass ctx_cls = env->GetObjectClass(local_ctx);
    jobject app_ctx_local = nullptr;
    if (!zb::and_sys::clear_exception_if_any(env) && ctx_cls != nullptr) {
        jmethodID get_app_mid = env->GetMethodID(
            ctx_cls,
            "getApplicationContext",
            "()Landroid/content/Context;"
        );
        if (!zb::and_sys::clear_exception_if_any(env) && get_app_mid != nullptr) {
            app_ctx_local = env->CallObjectMethod(local_ctx, get_app_mid);
            if (zb::and_sys::clear_exception_if_any(env)) {
                app_ctx_local = nullptr;
            }
        }
        env->DeleteLocalRef(ctx_cls);
    }

    jobject target = (app_ctx_local != nullptr) ? app_ctx_local : local_ctx;
    state.app_context = env->NewGlobalRef(target);
    if (app_ctx_local != nullptr) {
        env->DeleteLocalRef(app_ctx_local);
    }
    return (state.app_context != nullptr) ? ZB_AND_OK : ZB_AND_ERR_INTERNAL;
}

// Binds an Android InputDevice ID to a ZeroBound gamepad slot (pass -1 to unbind).
ZbAndroidStatus zb_and_sys_bind_gamepad_device(uint8_t slot_index, int32_t input_device_id) {
    if (slot_index >= zb::and_sys::kMaxGamepadSlots) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    zb::and_sys::global_state().slot_device_ids[slot_index].store(
        input_device_id,
        std::memory_order_release
    );
    return ZB_AND_OK;
}

#endif // __ANDROID__

// Native MotionEvent axis normalization helpers (inverts Android AXIS_Y / AXIS_RZ
// from down-positive to XInput/ViGEm up-positive [-32768..32767]).
int16_t zb_and_normalize_stick_axis(float raw_axis, bool invert_y) {
    return zb::and_sys::normalize_stick_axis(raw_axis, invert_y);
}

uint16_t zb_and_normalize_trigger_axis(float raw_axis) {
    return zb::and_sys::normalize_trigger_axis(raw_axis);
}

void zb_and_normalize_motion_axes(
    float axis_x,
    float axis_y,
    float axis_z,
    float axis_rz,
    float axis_ltrigger,
    float axis_rtrigger,
    int16_t* out_lx,
    int16_t* out_ly,
    int16_t* out_rx,
    int16_t* out_ry,
    uint16_t* out_lt,
    uint16_t* out_rt
) {
    if (out_lx != nullptr) {
        *out_lx = zb::and_sys::normalize_stick_axis(axis_x, false);
    }
    if (out_ly != nullptr) {
        *out_ly = zb::and_sys::normalize_stick_axis(axis_y, true);
    }
    if (out_rx != nullptr) {
        *out_rx = zb::and_sys::normalize_stick_axis(axis_z, false);
    }
    if (out_ry != nullptr) {
        *out_ry = zb::and_sys::normalize_stick_axis(axis_rz, true);
    }
    if (out_lt != nullptr) {
        *out_lt = zb::and_sys::normalize_trigger_axis(axis_ltrigger);
    }
    if (out_rt != nullptr) {
        *out_rt = zb::and_sys::normalize_trigger_axis(axis_rtrigger);
    }
}

ZbAndroidStatus zb_and_input_set_pointer_capture(void* surface_view_ref, bool enabled) {
    if (surface_view_ref == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }

#ifdef __ANDROID__
    zb::and_sys::ScopedJniEnv scoped_env;
    JNIEnv* env = scoped_env.get();
    if (env == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    auto view = static_cast<jobject>(surface_view_ref);
    jclass view_cls = env->GetObjectClass(view);
    if (zb::and_sys::clear_exception_if_any(env) || view_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    const char* method_name = enabled ? "requestPointerCapture" : "releasePointerCapture";
    jmethodID mid = env->GetMethodID(view_cls, method_name, "()V");
    if (zb::and_sys::clear_exception_if_any(env) || mid == nullptr) {
        env->DeleteLocalRef(view_cls);
        return ZB_AND_ERR_UNSUPPORTED;
    }

    env->CallVoidMethod(view, mid);
    const bool threw = zb::and_sys::clear_exception_if_any(env);
    env->DeleteLocalRef(view_cls);
    return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
#else
    (void)enabled;
    return ZB_AND_ERR_UNSUPPORTED;
#endif
}

ZbAndroidStatus zb_and_rumble_vibrate(uint8_t slot_index, uint16_t large_motor, uint16_t small_motor) {
    if (slot_index >= zb::and_sys::kMaxGamepadSlots) {
        return ZB_AND_ERR_INVALID_ARG;
    }

    const int32_t weighted_amp = zb::and_sys::compute_weighted_amplitude(large_motor, small_motor);

#ifdef __ANDROID__
    zb::and_sys::ScopedJniEnv scoped_env;
    JNIEnv* env = scoped_env.get();
    if (env == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    auto& state = zb::and_sys::global_state();
    const int32_t device_id = state.slot_device_ids[slot_index].load(std::memory_order_acquire);
    if (device_id >= 0) {
        const ZbAndroidStatus dev_status = zb::and_sys::vibrate_input_device(
            env,
            device_id,
            large_motor,
            small_motor,
            weighted_amp
        );
        if (dev_status != ZB_AND_ERR_UNSUPPORTED) {
            return dev_status;
        }
    }

    jobject app_ctx_local = nullptr;
    {
        std::lock_guard<std::mutex> lock(state.mutex);
        if (state.app_context != nullptr) {
            app_ctx_local = env->NewLocalRef(state.app_context);
        }
    }
    if (app_ctx_local == nullptr) {
        return ZB_AND_ERR_UNSUPPORTED;
    }

    const ZbAndroidStatus sys_status = zb::and_sys::vibrate_system_haptics(
        env,
        app_ctx_local,
        weighted_amp
    );
    env->DeleteLocalRef(app_ctx_local);
    return sys_status;
#else
    (void)weighted_amp;
    (void)zb::and_sys::motor_u16_to_amplitude(large_motor);
    return ZB_AND_ERR_UNSUPPORTED;
#endif
}

ZbAndroidStatus zb_and_wifi_low_latency_lock(bool acquire) {
#ifdef __ANDROID__
    zb::and_sys::ScopedJniEnv scoped_env;
    JNIEnv* env = scoped_env.get();
    if (env == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    auto& state = zb::and_sys::global_state();
    std::lock_guard<std::mutex> lock(state.mutex);

    if (state.wifi_lock == nullptr) {
        if (!acquire) {
            return ZB_AND_OK;
        }
        if (state.app_context == nullptr) {
            return ZB_AND_ERR_INVALID_ARG;
        }

        jclass ctx_cls = env->GetObjectClass(state.app_context);
        if (zb::and_sys::clear_exception_if_any(env) || ctx_cls == nullptr) {
            return ZB_AND_ERR_INTERNAL;
        }
        jmethodID get_svc_mid = env->GetMethodID(
            ctx_cls,
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;"
        );
        env->DeleteLocalRef(ctx_cls);
        if (zb::and_sys::clear_exception_if_any(env) || get_svc_mid == nullptr) {
            return ZB_AND_ERR_INTERNAL;
        }

        jstring wifi_svc_str = env->NewStringUTF("wifi");
        jobject wifi_mgr = (!zb::and_sys::clear_exception_if_any(env) && wifi_svc_str != nullptr)
            ? env->CallObjectMethod(state.app_context, get_svc_mid, wifi_svc_str)
            : nullptr;
        if (wifi_svc_str != nullptr) {
            env->DeleteLocalRef(wifi_svc_str);
        }
        if (zb::and_sys::clear_exception_if_any(env) || wifi_mgr == nullptr) {
            if (wifi_mgr != nullptr) {
                env->DeleteLocalRef(wifi_mgr);
            }
            return ZB_AND_ERR_UNSUPPORTED;
        }

        jclass wifi_mgr_cls = env->GetObjectClass(wifi_mgr);
        if (zb::and_sys::clear_exception_if_any(env) || wifi_mgr_cls == nullptr) {
            if (wifi_mgr_cls != nullptr) {
                env->DeleteLocalRef(wifi_mgr_cls);
            }
            env->DeleteLocalRef(wifi_mgr);
            return ZB_AND_ERR_INTERNAL;
        }
        jmethodID create_lock_mid = env->GetMethodID(
            wifi_mgr_cls,
            "createWifiLock",
            "(ILjava/lang/String;)Landroid/net/wifi/WifiManager$WifiLock;"
        );
        env->DeleteLocalRef(wifi_mgr_cls);
        if (zb::and_sys::clear_exception_if_any(env) || create_lock_mid == nullptr) {
            env->DeleteLocalRef(wifi_mgr);
            return ZB_AND_ERR_UNSUPPORTED;
        }

        jstring lock_tag = env->NewStringUTF("ZeroBoundStream");
        jobject local_lock = (!zb::and_sys::clear_exception_if_any(env) && lock_tag != nullptr)
            ? env->CallObjectMethod(
                  wifi_mgr,
                  create_lock_mid,
                  static_cast<jint>(zb::and_sys::kWifiModeFullLowLatency),
                  lock_tag
              )
            : nullptr;
        if (lock_tag != nullptr) {
            env->DeleteLocalRef(lock_tag);
        }
        env->DeleteLocalRef(wifi_mgr);
        if (zb::and_sys::clear_exception_if_any(env) || local_lock == nullptr) {
            if (local_lock != nullptr) {
                env->DeleteLocalRef(local_lock);
            }
            return ZB_AND_ERR_INTERNAL;
        }

        jclass lock_cls = env->GetObjectClass(local_lock);
        if (!zb::and_sys::clear_exception_if_any(env) && lock_cls != nullptr) {
            jmethodID set_ref_mid = env->GetMethodID(lock_cls, "setReferenceCounted", "(Z)V");
            if (!zb::and_sys::clear_exception_if_any(env) && set_ref_mid != nullptr) {
                env->CallVoidMethod(local_lock, set_ref_mid, JNI_FALSE);
                (void)zb::and_sys::clear_exception_if_any(env);
            }
            env->DeleteLocalRef(lock_cls);
        }

        state.wifi_lock = env->NewGlobalRef(local_lock);
        env->DeleteLocalRef(local_lock);
        if (state.wifi_lock == nullptr) {
            return ZB_AND_ERR_INTERNAL;
        }
    }

    jclass lock_cls = env->GetObjectClass(state.wifi_lock);
    if (zb::and_sys::clear_exception_if_any(env) || lock_cls == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }

    if (acquire && !state.wifi_lock_held) {
        jmethodID acq_mid = env->GetMethodID(lock_cls, "acquire", "()V");
        if (zb::and_sys::clear_exception_if_any(env) || acq_mid == nullptr) {
            env->DeleteLocalRef(lock_cls);
            return ZB_AND_ERR_INTERNAL;
        }
        env->CallVoidMethod(state.wifi_lock, acq_mid);
        const bool threw = zb::and_sys::clear_exception_if_any(env);
        env->DeleteLocalRef(lock_cls);
        if (threw) {
            return ZB_AND_ERR_INTERNAL;
        }
        state.wifi_lock_held = true;
        return ZB_AND_OK;
    }

    if (!acquire && state.wifi_lock_held) {
        jmethodID rel_mid = env->GetMethodID(lock_cls, "release", "()V");
        if (zb::and_sys::clear_exception_if_any(env) || rel_mid == nullptr) {
            env->DeleteLocalRef(lock_cls);
            return ZB_AND_ERR_INTERNAL;
        }
        env->CallVoidMethod(state.wifi_lock, rel_mid);
        const bool threw = zb::and_sys::clear_exception_if_any(env);
        env->DeleteLocalRef(lock_cls);
        if (threw) {
            return ZB_AND_ERR_INTERNAL;
        }
        state.wifi_lock_held = false;
        return ZB_AND_OK;
    }

    env->DeleteLocalRef(lock_cls);
    return ZB_AND_OK;
#else
    (void)acquire;
    (void)zb::and_sys::kRumblePulseDurationMs;
    (void)zb::and_sys::kWifiModeFullLowLatency;
    return ZB_AND_ERR_UNSUPPORTED;
#endif
}

// Decodes UTF-8 committed IME text into Unicode scalar code points (zero heap allocation).
// Rejects overlong sequences and UTF-16 surrogates per RFC 3629; returns number of code points written.
size_t zb_and_utf8_to_codepoints(
    const uint8_t* utf8,
    size_t utf8_len,
    uint32_t* out_codepoints,
    size_t max_codepoints
) {
    if (utf8 == nullptr || utf8_len == 0U || out_codepoints == nullptr || max_codepoints == 0U) {
        return 0U;
    }
    size_t i = 0U;
    size_t written = 0U;
    while (i < utf8_len && written < max_codepoints) {
        const uint8_t b0 = utf8[i];
        uint32_t cp = 0U;
        size_t adv = 1U;
        if (b0 < 0x80U) {
            cp = b0;
        } else if ((b0 & 0xE0U) == 0xC0U && (i + 1U) < utf8_len) {
            const uint8_t b1 = utf8[i + 1U];
            if ((b1 & 0xC0U) != 0x80U) {
                ++i;
                continue;
            }
            cp = (static_cast<uint32_t>(b0 & 0x1FU) << 6U) | static_cast<uint32_t>(b1 & 0x3FU);
            if (cp < 0x80U) {
                i += 2U;
                continue;
            }
            adv = 2U;
        } else if ((b0 & 0xF0U) == 0xE0U && (i + 2U) < utf8_len) {
            const uint8_t b1 = utf8[i + 1U];
            const uint8_t b2 = utf8[i + 2U];
            if ((b1 & 0xC0U) != 0x80U || (b2 & 0xC0U) != 0x80U) {
                ++i;
                continue;
            }
            cp = (static_cast<uint32_t>(b0 & 0x0FU) << 12U) |
                 (static_cast<uint32_t>(b1 & 0x3FU) << 6U) |
                 static_cast<uint32_t>(b2 & 0x3FU);
            if (cp < 0x800U || (cp >= 0xD800U && cp <= 0xDFFFU)) {
                i += 3U;
                continue;
            }
            adv = 3U;
        } else if ((b0 & 0xF8U) == 0xF0U && (i + 3U) < utf8_len) {
            const uint8_t b1 = utf8[i + 1U];
            const uint8_t b2 = utf8[i + 2U];
            const uint8_t b3 = utf8[i + 3U];
            if ((b1 & 0xC0U) != 0x80U || (b2 & 0xC0U) != 0x80U || (b3 & 0xC0U) != 0x80U) {
                ++i;
                continue;
            }
            cp = (static_cast<uint32_t>(b0 & 0x07U) << 18U) |
                 (static_cast<uint32_t>(b1 & 0x3FU) << 12U) |
                 (static_cast<uint32_t>(b2 & 0x3FU) << 6U) |
                 static_cast<uint32_t>(b3 & 0x3FU);
            if (cp < 0x10000U || cp > 0x10FFFFU) {
                i += 4U;
                continue;
            }
            adv = 4U;
        } else {
            ++i;
            continue;
        }
        out_codepoints[written++] = cp;
        i += adv;
    }
    return written;
}

// Requests Android InputMethodManager to show or hide the soft keyboard for a native IME proxy View.
ZbAndroidStatus zb_and_sys_request_soft_input(void* view_ref, bool show) {
    if (view_ref == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }
#ifdef __ANDROID__
    zb::and_sys::ScopedJniEnv scoped_env;
    JNIEnv* env = scoped_env.get();
    if (env == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }
    jobject app_ctx_local = nullptr;
    {
        auto& state = zb::and_sys::global_state();
        std::lock_guard<std::mutex> lock(state.mutex);
        if (state.app_context != nullptr) {
            app_ctx_local = env->NewLocalRef(state.app_context);
        }
    }
    if (app_ctx_local == nullptr) {
        return ZB_AND_ERR_UNSUPPORTED;
    }

    jclass ctx_cls = env->GetObjectClass(app_ctx_local);
    if (zb::and_sys::clear_exception_if_any(env) || ctx_cls == nullptr) {
        env->DeleteLocalRef(app_ctx_local);
        return ZB_AND_ERR_INTERNAL;
    }
    jmethodID get_svc_mid = env->GetMethodID(
        ctx_cls,
        "getSystemService",
        "(Ljava/lang/String;)Ljava/lang/Object;"
    );
    env->DeleteLocalRef(ctx_cls);
    if (zb::and_sys::clear_exception_if_any(env) || get_svc_mid == nullptr) {
        env->DeleteLocalRef(app_ctx_local);
        return ZB_AND_ERR_INTERNAL;
    }

    jstring svc_name = env->NewStringUTF("input_method");
    jobject imm = (!zb::and_sys::clear_exception_if_any(env) && svc_name != nullptr)
        ? env->CallObjectMethod(app_ctx_local, get_svc_mid, svc_name)
        : nullptr;
    if (svc_name != nullptr) {
        env->DeleteLocalRef(svc_name);
    }
    env->DeleteLocalRef(app_ctx_local);
    if (zb::and_sys::clear_exception_if_any(env) || imm == nullptr) {
        if (imm != nullptr) {
            env->DeleteLocalRef(imm);
        }
        return ZB_AND_ERR_UNSUPPORTED;
    }

    jclass imm_cls = env->GetObjectClass(imm);
    if (zb::and_sys::clear_exception_if_any(env) || imm_cls == nullptr) {
        env->DeleteLocalRef(imm);
        return ZB_AND_ERR_INTERNAL;
    }

    auto view = static_cast<jobject>(view_ref);
    bool threw = false;
    if (show) {
        jmethodID show_mid = env->GetMethodID(imm_cls, "showSoftInput", "(Landroid/view/View;I)Z");
        if (!zb::and_sys::clear_exception_if_any(env) && show_mid != nullptr) {
            (void)env->CallBooleanMethod(imm, show_mid, view, static_cast<jint>(1));
            threw = zb::and_sys::clear_exception_if_any(env);
        }
    } else {
        jclass view_cls = env->GetObjectClass(view);
        if (!zb::and_sys::clear_exception_if_any(env) && view_cls != nullptr) {
            jmethodID token_mid = env->GetMethodID(view_cls, "getWindowToken", "()Landroid/os/IBinder;");
            jobject token = (!zb::and_sys::clear_exception_if_any(env) && token_mid != nullptr)
                ? env->CallObjectMethod(view, token_mid)
                : nullptr;
            (void)zb::and_sys::clear_exception_if_any(env);
            if (token != nullptr) {
                jmethodID hide_mid = env->GetMethodID(
                    imm_cls,
                    "hideSoftInputFromWindow",
                    "(Landroid/os/IBinder;I)Z"
                );
                if (!zb::and_sys::clear_exception_if_any(env) && hide_mid != nullptr) {
                    (void)env->CallBooleanMethod(imm, hide_mid, token, static_cast<jint>(0));
                    threw = zb::and_sys::clear_exception_if_any(env);
                }
                env->DeleteLocalRef(token);
            }
            env->DeleteLocalRef(view_cls);
        }
    }

    env->DeleteLocalRef(imm_cls);
    env->DeleteLocalRef(imm);
    return threw ? ZB_AND_ERR_INTERNAL : ZB_AND_OK;
#else
    (void)show;
    return ZB_AND_ERR_UNSUPPORTED;
#endif
}

} // extern "C"
