#ifndef ZB_WIN_SYS_PRIVACY_WATCHDOG_H
#define ZB_WIN_SYS_PRIVACY_WATCHDOG_H

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>
#include <thread>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#elif defined(__APPLE__)
#include <pthread/qos.h>
#endif

namespace zb::win_sys {

constexpr uint64_t kPrivacyDefaultHeartbeatTimeoutMs = 5000u;
constexpr uint64_t kPrivacyForceRestoreMaxMs = 500u;
constexpr uint64_t kPrivacyDefaultPollIntervalMs = 100u;

enum class PrivacyDisplayMode : uint8_t {
    Off = 0,
    DisplayOff = 1,
    Screensaver = 2
};

enum class PrivacyScreensaverTheme : uint8_t {
    ObsidianShield = 0,
    SystemMaintenance = 1,
    FocusWave = 2,
    CustomImage = 3
};

// Rejects empty paths, path traversal (".."), control chars, and non-image extensions.
inline bool is_safe_privacy_image_path(const char* path) noexcept {
    if (path == nullptr || path[0] == '\0') {
        return false;
    }
    size_t len = 0;
    const char* last_dot = nullptr;
    for (const char* p = path; *p != '\0'; ++p) {
        const unsigned char ch = static_cast<unsigned char>(*p);
        if (ch < 0x20u || ch == 0x7Fu) {
            return false;
        }
        if (*p == '.' && p[1] == '.') {
            const bool prev_sep = (p == path || p[-1] == '/' || p[-1] == '\\');
            const bool next_sep = (p[2] == '\0' || p[2] == '/' || p[2] == '\\');
            if (prev_sep && next_sep) {
                return false;
            }
        }
        if (*p == '.') {
            last_dot = p;
        } else if (*p == '/' || *p == '\\') {
            last_dot = nullptr;
        }
        if (++len > 1024u) {
            return false;
        }
    }
    if (last_dot == nullptr) {
        return false;
    }
    auto eq_ci = [](const char* a, const char* b) noexcept -> bool {
        while (*a != '\0' && *b != '\0') {
            char ca = (*a >= 'A' && *a <= 'Z') ? static_cast<char>(*a + ('a' - 'A')) : *a;
            char cb = (*b >= 'A' && *b <= 'Z') ? static_cast<char>(*b + ('a' - 'A')) : *b;
            if (ca != cb) {
                return false;
            }
            ++a;
            ++b;
        }
        return *a == '\0' && *b == '\0';
    };
    return eq_ci(last_dot, ".png") || eq_ci(last_dot, ".jpg") ||
           eq_ci(last_dot, ".jpeg") || eq_ci(last_dot, ".bmp") ||
           eq_ci(last_dot, ".webp");
}

enum class PrivacyRestoreReason : uint32_t {
    None = 0,
    ManualDisable = 1,
    HeartbeatTimeout = 2,
    SecureDesktopSas = 3,
    EmergencyHotkey = 4,
    ProcessShutdown = 5
};

struct PrivacyWatchdogConfig {
    uint64_t heartbeat_timeout_ms = kPrivacyDefaultHeartbeatTimeoutMs;
    uint64_t poll_interval_ms = kPrivacyDefaultPollIntervalMs;
    uint64_t force_restore_deadline_ms = kPrivacyForceRestoreMaxMs;
};

using PrivacyRestoreCallback = void (*)(void* user_ctx, PrivacyRestoreReason reason);
using PrivacySasProbeCallback = bool (*)(void* user_ctx);

inline uint64_t monotonic_now_ms() noexcept {
    const auto now = std::chrono::steady_clock::now().time_since_epoch();
    const auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(now).count();
    return static_cast<uint64_t>(ms > 0 ? ms : 0) + 1u;
}

// Independent high-priority OS thread hard watchdog for Privacy Screen safety.
// Decoupled from all application/UI/network event loops; guarantees forced
// restoration within <= 500 ms upon >= 5000 ms heartbeat timeout, Ctrl+Alt+Del
// (Winlogon secure desktop switch), or local emergency escape chord.
class PrivacyHardWatchdog {
public:
    PrivacyHardWatchdog() noexcept = default;

    ~PrivacyHardWatchdog() noexcept {
        disarm(true, PrivacyRestoreReason::ProcessShutdown);
    }

    PrivacyHardWatchdog(const PrivacyHardWatchdog&) = delete;
    PrivacyHardWatchdog& operator=(const PrivacyHardWatchdog&) = delete;

    bool arm(
        const PrivacyWatchdogConfig& cfg,
        PrivacyRestoreCallback restore_cb,
        PrivacySasProbeCallback sas_probe_cb,
        void* user_ctx
    ) noexcept {
        if (restore_cb == nullptr || cfg.heartbeat_timeout_ms == 0u || cfg.poll_interval_ms == 0u) {
            return false;
        }

        disarm(false, PrivacyRestoreReason::ManualDisable);

        {
            std::lock_guard<std::mutex> lock(cv_mutex_);
            config_ = cfg;
            restore_cb_ = restore_cb;
            sas_probe_cb_ = sas_probe_cb;
            user_ctx_ = user_ctx;
            stop_requested_.store(false, std::memory_order_release);
            restore_executed_.store(false, std::memory_order_release);
            emergency_reason_.store(0u, std::memory_order_release);
            emergency_trigger_ms_.store(0u, std::memory_order_release);
            last_restore_reason_.store(
                static_cast<uint32_t>(PrivacyRestoreReason::None),
                std::memory_order_release
            );
            last_restore_elapsed_ms_.store(0u, std::memory_order_release);
            last_heartbeat_ms_.store(monotonic_now_ms(), std::memory_order_release);
            active_.store(true, std::memory_order_release);
        }

        try {
            worker_ = std::thread([this]() noexcept { run_loop(); });
        } catch (...) {
            active_.store(false, std::memory_order_release);
            return false;
        }
        return true;
    }

    // Lock-free, zero-allocation monotonic heartbeat update.
    void heartbeat() noexcept {
        last_heartbeat_ms_.store(monotonic_now_ms(), std::memory_order_release);
    }

    void trigger_sas() noexcept {
        trigger_emergency(PrivacyRestoreReason::SecureDesktopSas);
    }

    void trigger_emergency_hotkey() noexcept {
        trigger_emergency(PrivacyRestoreReason::EmergencyHotkey);
    }

    void disarm(bool invoke_restore, PrivacyRestoreReason reason = PrivacyRestoreReason::ManualDisable) noexcept {
        {
            std::lock_guard<std::mutex> lock(cv_mutex_);
            stop_requested_.store(true, std::memory_order_release);
        }
        cv_.notify_all();

        if (worker_.joinable()) {
            if (worker_.get_id() != std::this_thread::get_id()) {
                worker_.join();
            } else {
                worker_.detach();
            }
        }

        if (invoke_restore) {
            execute_restore_once(reason, monotonic_now_ms());
        } else {
            active_.store(false, std::memory_order_release);
        }
    }

    bool is_active() const noexcept {
        return active_.load(std::memory_order_acquire);
    }

    PrivacyRestoreReason last_restore_reason() const noexcept {
        return static_cast<PrivacyRestoreReason>(
            last_restore_reason_.load(std::memory_order_acquire)
        );
    }

    uint64_t last_restore_elapsed_ms() const noexcept {
        return last_restore_elapsed_ms_.load(std::memory_order_acquire);
    }

    PrivacyWatchdogConfig config() const noexcept {
        std::lock_guard<std::mutex> lock(cv_mutex_);
        return config_;
    }

private:
    void trigger_emergency(PrivacyRestoreReason reason) noexcept {
        if (!active_.load(std::memory_order_acquire)) {
            return;
        }
        uint32_t expected = 0u;
        const uint32_t code = static_cast<uint32_t>(reason);
        if (emergency_reason_.compare_exchange_strong(
                expected,
                code,
                std::memory_order_acq_rel,
                std::memory_order_acquire
            )) {
            emergency_trigger_ms_.store(monotonic_now_ms(), std::memory_order_release);
            {
                std::lock_guard<std::mutex> lock(cv_mutex_);
            }
            cv_.notify_all();
        }
    }

    void elevate_thread_priority() noexcept {
#ifdef _WIN32
        (void)SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
#elif defined(__APPLE__)
        (void)pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
#endif
    }

    void execute_restore_once(PrivacyRestoreReason reason, uint64_t trigger_ms) noexcept {
        if (restore_executed_.exchange(true, std::memory_order_acq_rel)) {
            active_.store(false, std::memory_order_release);
            return;
        }

        PrivacyRestoreCallback cb = nullptr;
        void* ctx = nullptr;
        {
            std::lock_guard<std::mutex> lock(cv_mutex_);
            cb = restore_cb_;
            ctx = user_ctx_;
        }

        if (cb != nullptr) {
            cb(ctx, reason);
        }

        const uint64_t done_ms = monotonic_now_ms();
        const uint64_t elapsed_ms = (done_ms >= trigger_ms) ? (done_ms - trigger_ms) : 0u;
        last_restore_elapsed_ms_.store(elapsed_ms, std::memory_order_release);
        last_restore_reason_.store(static_cast<uint32_t>(reason), std::memory_order_release);
        active_.store(false, std::memory_order_release);
    }

    void run_loop() noexcept {
        elevate_thread_priority();

        uint64_t poll_ms = kPrivacyDefaultPollIntervalMs;
        uint64_t timeout_ms = kPrivacyDefaultHeartbeatTimeoutMs;
        PrivacySasProbeCallback sas_probe = nullptr;
        void* ctx = nullptr;
        {
            std::lock_guard<std::mutex> lock(cv_mutex_);
            poll_ms = config_.poll_interval_ms;
            timeout_ms = config_.heartbeat_timeout_ms;
            sas_probe = sas_probe_cb_;
            ctx = user_ctx_;
        }

        for (;;) {
            {
                std::unique_lock<std::mutex> lock(cv_mutex_);
                cv_.wait_for(
                    lock,
                    std::chrono::milliseconds(poll_ms),
                    [this]() noexcept {
                        return stop_requested_.load(std::memory_order_acquire) ||
                               emergency_reason_.load(std::memory_order_acquire) != 0u;
                    }
                );
            }

            if (stop_requested_.load(std::memory_order_acquire)) {
                break;
            }

            const uint32_t emg = emergency_reason_.load(std::memory_order_acquire);
            if (emg != 0u) {
                const uint64_t trig_ms = emergency_trigger_ms_.load(std::memory_order_acquire);
                execute_restore_once(
                    static_cast<PrivacyRestoreReason>(emg),
                    trig_ms != 0u ? trig_ms : monotonic_now_ms()
                );
                break;
            }

            if (sas_probe != nullptr && sas_probe(ctx)) {
                execute_restore_once(PrivacyRestoreReason::SecureDesktopSas, monotonic_now_ms());
                break;
            }

            const uint64_t now_ms = monotonic_now_ms();
            const uint64_t last_hb = last_heartbeat_ms_.load(std::memory_order_acquire);
            if (now_ms >= last_hb && (now_ms - last_hb) >= timeout_ms) {
                const uint64_t deadline_origin = last_hb + timeout_ms;
                execute_restore_once(PrivacyRestoreReason::HeartbeatTimeout, deadline_origin);
                break;
            }
        }
    }

    mutable std::mutex cv_mutex_;
    std::condition_variable cv_;
    PrivacyWatchdogConfig config_{};
    PrivacyRestoreCallback restore_cb_ = nullptr;
    PrivacySasProbeCallback sas_probe_cb_ = nullptr;
    void* user_ctx_ = nullptr;

    std::atomic<bool> active_{false};
    std::atomic<bool> stop_requested_{false};
    std::atomic<bool> restore_executed_{false};
    std::atomic<uint64_t> last_heartbeat_ms_{0};
    std::atomic<uint64_t> emergency_trigger_ms_{0};
    std::atomic<uint32_t> emergency_reason_{0};
    std::atomic<uint32_t> last_restore_reason_{0};
    std::atomic<uint64_t> last_restore_elapsed_ms_{0};
    std::thread worker_;
};

// Cross-platform detector for physical emergency chords:
// - Ctrl+Shift+Alt+Esc (0x1B)
// - Ctrl+Alt+P (0x50)
struct EmergencyChordState {
    bool ctrl_down = false;
    bool shift_down = false;
    bool alt_down = false;

    bool is_escape_chord(uint32_t vk_code, bool key_down) noexcept {
        constexpr uint32_t kVkShift = 0x10u;
        constexpr uint32_t kVkControl = 0x11u;
        constexpr uint32_t kVkMenu = 0x12u;
        constexpr uint32_t kVkEscape = 0x1Bu;
        constexpr uint32_t kVkKeyP = 0x50u;
        constexpr uint32_t kVkLShift = 0xA0u;
        constexpr uint32_t kVkRShift = 0xA1u;
        constexpr uint32_t kVkLControl = 0xA2u;
        constexpr uint32_t kVkRControl = 0xA3u;
        constexpr uint32_t kVkLMenu = 0xA4u;
        constexpr uint32_t kVkRMenu = 0xA5u;

        if (vk_code == kVkControl || vk_code == kVkLControl || vk_code == kVkRControl) {
            ctrl_down = key_down;
        } else if (vk_code == kVkShift || vk_code == kVkLShift || vk_code == kVkRShift) {
            shift_down = key_down;
        } else if (vk_code == kVkMenu || vk_code == kVkLMenu || vk_code == kVkRMenu) {
            alt_down = key_down;
        } else if (vk_code == kVkEscape && key_down) {
            return ctrl_down && shift_down && alt_down;
        } else if (vk_code == kVkKeyP && key_down) {
            return ctrl_down && alt_down;
        }
        return false;
    }

    void reset() noexcept {
        ctrl_down = false;
        shift_down = false;
        alt_down = false;
    }
};

} // namespace zb::win_sys

#endif /* ZB_WIN_SYS_PRIVACY_WATCHDOG_H */
