#ifndef ZB_ANDROID_AV_DECODER_INTERNAL_HPP
#define ZB_ANDROID_AV_DECODER_INTERNAL_HPP

#include "zb_native_android.h"

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>

#ifdef __ANDROID__
#include <android/api-level.h>
#include <android/log.h>
#include <android/native_window.h>
#include <ctime>
#include <media/NdkMediaCodec.h>
#include <media/NdkMediaError.h>
#include <media/NdkMediaFormat.h>
#include <mutex>
#endif

namespace zb::android::av {

/// Lock-free single-producer / single-consumer ring buffer with cache-line separated
/// head and tail indices. Zero heap allocation after construction.
template <typename T, size_t Capacity>
class SpscRingBuffer {
    static_assert(Capacity >= 2 && (Capacity & (Capacity - 1)) == 0,
                  "SpscRingBuffer Capacity must be a power of two >= 2");

public:
    bool try_push(const T& item) noexcept {
        const size_t tail = tail_.load(std::memory_order_relaxed);
        const size_t next = (tail + 1) & kMask;
        if (next == head_.load(std::memory_order_acquire)) {
            return false;
        }
        storage_[tail] = item;
        tail_.store(next, std::memory_order_release);
        return true;
    }

    bool try_pop(T& out_item) noexcept {
        const size_t head = head_.load(std::memory_order_relaxed);
        if (head == tail_.load(std::memory_order_acquire)) {
            return false;
        }
        out_item = storage_[head];
        head_.store((head + 1) & kMask, std::memory_order_release);
        return true;
    }

    void reset() noexcept {
        head_.store(0, std::memory_order_release);
        tail_.store(0, std::memory_order_release);
    }

private:
    static constexpr size_t kMask = Capacity - 1;

    alignas(64) std::atomic<size_t> head_{0};
    alignas(64) std::atomic<size_t> tail_{0};
    T storage_[Capacity]{};
};

#ifdef __ANDROID__

inline uint64_t monotonic_time_us() noexcept {
    struct timespec ts {};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1000000ULL +
           static_cast<uint64_t>(ts.tv_nsec) / 1000ULL;
}

struct FrameStampSlot {
    std::atomic<uint64_t> seq_guard{0};
    std::atomic<uint64_t> pts_us{0};
    std::atomic<uint64_t> frame_seq{0};
    std::atomic<uint64_t> submit_us{0};
};

struct LatestDecodeSnapshot {
    std::atomic<uint64_t> seq_guard{0};
    std::atomic<uint64_t> frame_seq{0};
    std::atomic<uint32_t> decode_us{0};
    std::atomic<uint32_t> queue_depth{0};
};

struct ZbAndroidDecoder {
    static constexpr size_t kInputQueueCap = 64;
    static constexpr size_t kStampRingCap = 64;
    static constexpr size_t kMaxVpsBytes = 256;
    static constexpr size_t kMaxSpsBytes = 512;
    static constexpr size_t kMaxPpsBytes = 256;

    uint8_t codec_type{0};
    uint32_t width{0};
    uint32_t height{0};
    const char* mime_type{nullptr};

    std::mutex lifecycle_mu;
    AMediaCodec* codec{nullptr};
    ANativeWindow* window{nullptr};
    bool configured{false};

    std::atomic<bool> surface_active{false};
    std::atomic<bool> flushing{false};
    std::atomic<bool> stopping{false};
    std::atomic<uint32_t> active_submits{0};
    std::atomic<int32_t> codec_error{AMEDIA_OK};
    std::atomic<bool> is_hdr10_pq{false};
    std::atomic<bool> full_range{false};
    std::atomic<bool> dataspace_dirty{false};
    std::atomic<uint32_t> recovery_attempts{0};
    std::atomic<bool> waiting_for_idr{true};
    std::atomic<uint32_t> output_width{0};
    std::atomic<uint32_t> output_height{0};
    float target_fps{0.0f};

    // Fixed-capacity inline Annex-B parameter set caches (zero heap allocation on hot path).
    // Protected by lifecycle_mu during configure/reconfigure; updated on submit thread.
    uint8_t cached_vps[kMaxVpsBytes]{};
    size_t cached_vps_len{0};
    uint8_t cached_sps[kMaxSpsBytes]{};
    size_t cached_sps_len{0};
    uint8_t cached_pps[kMaxPpsBytes]{};
    size_t cached_pps_len{0};

    // Consumer-owned stash if an input buffer index could not be used immediately.
    int32_t stashed_input_idx{-1};
    uint32_t stashed_epoch{0};
    std::atomic<uint32_t> flush_epoch{0};

    // Futex notification word incremented when OnAsyncInputAvailable pushes an index.
    uint32_t input_futex{0};

    // Async callback <-> submit_au lock-free input index ring.
    SpscRingBuffer<int32_t, kInputQueueCap> input_free_indices;

    // Never accumulate > 1 output frame: holds at most one pending output buffer index.
    std::atomic<int32_t> pending_render_idx{-1};
    std::atomic<bool> dropped_stale_flag{false};

    std::atomic<uint64_t> frames_submitted{0};
    std::atomic<uint64_t> frames_completed{0};

    std::atomic<size_t> stamp_write_cursor{0};
    FrameStampSlot stamp_slots[kStampRingCap]{};

    LatestDecodeSnapshot latest_snapshot{};
};

/// Wakes any submit_au call waiting for an input buffer.
void zb_and_decoder_wake_input_waiter(ZbAndroidDecoder* dec) noexcept;

/// Waits until all in-flight submit_au calls exit after flushing/stopping is set (must hold lifecycle_mu).
void zb_and_decoder_quiesce_submits_locked(ZbAndroidDecoder* dec) noexcept;

/// Recreates dec->codec cleanly in Uninitialized state with async callbacks (must hold lifecycle_mu).
bool zb_and_decoder_recreate_instance_locked(ZbAndroidDecoder* dec) noexcept;

/// Configures and starts dec->codec using dec->window (must be held under lifecycle_mu).
ZbAndroidStatus zb_and_decoder_configure_and_start_locked(ZbAndroidDecoder* dec) noexcept;

/// Resets lock-free input/output queues during flush/reconfigure (must be held under lifecycle_mu).
void zb_and_decoder_reset_queues_locked(ZbAndroidDecoder* dec) noexcept;

/// Negotiates HDR10 (ADATASPACE_BT2020_PQ) or SDR (ADATASPACE_BT709) on ANativeWindow.
void zb_and_apply_surface_dataspace(ANativeWindow* window, bool is_hdr10_pq, bool full_range) noexcept;

/// Tears down a faulted AMediaCodec instance and rebuilds it cleanly (must hold lifecycle_mu, 0 active submits).
ZbAndroidStatus zb_and_decoder_hot_recover_locked(ZbAndroidDecoder* dec) noexcept;

#endif // __ANDROID__

} // namespace zb::android::av

#endif // ZB_ANDROID_AV_DECODER_INTERNAL_HPP
