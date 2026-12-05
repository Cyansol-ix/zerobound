#include "zb_native_android.h"

#ifdef __ANDROID__

#include <aaudio/AAudio.h>
#include <android/log.h>
#include <atomic>
#include <cstring>
#include <ctime>
#include <memory>
#include <mutex>
#include <new>

namespace zb::android::av {
namespace {

constexpr const char* kAudioLogTag = "zb_av_audio";
constexpr size_t kDefaultRingCapacityFrames = 16384; // Power of two (~341 ms at 48 kHz)

/// Pre-allocated lock-free SPSC interleaved float PCM ring buffer.
/// Producer: zb_and_audio_write_pcm (audio/WSOLA thread)
/// Consumer: OnAudioDataCallback (AAudio real-time thread; zero locks, zero allocations)
struct PcmSpscRingBuffer {
    static constexpr size_t kMask = kDefaultRingCapacityFrames - 1U;

    uint32_t channels{2};
    std::unique_ptr<float[]> samples;

    alignas(64) std::atomic<uint64_t> read_frames{0};
    alignas(64) std::atomic<uint64_t> write_frames{0};

    bool init(uint16_t ch) noexcept {
        if (ch == 0U) {
            return false;
        }
        channels = ch;
        const size_t total_floats = kDefaultRingCapacityFrames * static_cast<size_t>(ch);
        samples.reset(new (std::nothrow) float[total_floats]{});
        if (!samples) {
            return false;
        }
        read_frames.store(0ULL, std::memory_order_release);
        write_frames.store(0ULL, std::memory_order_release);
        return true;
    }

    size_t write(const float* interleaved, size_t frame_count) noexcept {
        const uint64_t w = write_frames.load(std::memory_order_relaxed);
        const uint64_t r = read_frames.load(std::memory_order_acquire);
        const uint64_t used = (w >= r) ? (w - r) : 0ULL;
        const size_t free_frames =
            (used < kDefaultRingCapacityFrames)
                ? static_cast<size_t>(kDefaultRingCapacityFrames - used)
                : 0U;
        const size_t to_write = (frame_count < free_frames) ? frame_count : free_frames;
        if (to_write == 0U) {
            return 0U;
        }

        const size_t start_idx = static_cast<size_t>(w) & kMask;
        const size_t first_chunk =
            (to_write <= (kDefaultRingCapacityFrames - start_idx))
                ? to_write
                : (kDefaultRingCapacityFrames - start_idx);
        const size_t second_chunk = to_write - first_chunk;

        const size_t ch = channels;
        std::memcpy(&samples[start_idx * ch], interleaved, first_chunk * ch * sizeof(float));
        if (second_chunk > 0U) {
            std::memcpy(&samples[0], interleaved + first_chunk * ch,
                        second_chunk * ch * sizeof(float));
        }

        write_frames.store(w + to_write, std::memory_order_release);
        return to_write;
    }

    // Real-time safe: strictly non-blocking, zero allocations, zero syscalls.
    size_t read_rt(float* out_interleaved, size_t frame_count) noexcept {
        const uint64_t r = read_frames.load(std::memory_order_relaxed);
        const uint64_t w = write_frames.load(std::memory_order_acquire);
        const uint64_t available = (w >= r) ? (w - r) : 0ULL;
        const size_t to_read =
            (static_cast<uint64_t>(frame_count) < available)
                ? frame_count
                : static_cast<size_t>(available);

        const size_t ch = channels;
        if (to_read > 0U) {
            const size_t start_idx = static_cast<size_t>(r) & kMask;
            const size_t first_chunk =
                (to_read <= (kDefaultRingCapacityFrames - start_idx))
                    ? to_read
                    : (kDefaultRingCapacityFrames - start_idx);
            const size_t second_chunk = to_read - first_chunk;

            std::memcpy(out_interleaved, &samples[start_idx * ch],
                        first_chunk * ch * sizeof(float));
            if (second_chunk > 0U) {
                std::memcpy(out_interleaved + first_chunk * ch, &samples[0],
                            second_chunk * ch * sizeof(float));
            }
            read_frames.store(r + to_read, std::memory_order_release);
        }

        if (to_read < frame_count) {
            const size_t silence_floats = (frame_count - to_read) * ch;
            std::memset(out_interleaved + to_read * ch, 0, silence_floats * sizeof(float));
        }
        return to_read;
    }

    uint64_t queued_frames() const noexcept {
        const uint64_t w = write_frames.load(std::memory_order_acquire);
        const uint64_t r = read_frames.load(std::memory_order_acquire);
        return (w >= r) ? (w - r) : 0ULL;
    }
};

struct ZbAndroidAudioPlayer {
    uint32_t requested_sample_rate{48000};
    uint16_t requested_channels{2};
    uint32_t target_buffer_ms{5};

    int32_t actual_sample_rate{48000};
    int32_t actual_channels{2};

    PcmSpscRingBuffer ring{};

    std::mutex stream_mu;
    AAudioStream* stream{nullptr};
    std::atomic<bool> stopping{false};
    std::atomic<bool> disconnected{false};
};

// Real-time AAudio callback: strictly lock-free, zero heap allocation, zero logging.
aaudio_data_callback_result_t on_audio_data(
    AAudioStream* /*stream*/,
    void* user_data,
    void* audio_data,
    int32_t num_frames
) {
    auto* player = static_cast<ZbAndroidAudioPlayer*>(user_data);
    if (player == nullptr || audio_data == nullptr || num_frames <= 0) {
        return AAUDIO_CALLBACK_RESULT_STOP;
    }
    if (player->stopping.load(std::memory_order_acquire)) {
        const size_t total =
            static_cast<size_t>(num_frames) * static_cast<size_t>(player->actual_channels);
        std::memset(audio_data, 0, total * sizeof(float));
        return AAUDIO_CALLBACK_RESULT_STOP;
    }

    player->ring.read_rt(static_cast<float*>(audio_data), static_cast<size_t>(num_frames));
    return AAUDIO_CALLBACK_RESULT_CONTINUE;
}

void on_audio_error(
    AAudioStream* /*stream*/,
    void* user_data,
    aaudio_result_t /*error*/
) {
    auto* player = static_cast<ZbAndroidAudioPlayer*>(user_data);
    if (player != nullptr && !player->stopping.load(std::memory_order_acquire)) {
        // Never close/reopen AAudioStream directly on the callback thread.
        player->disconnected.store(true, std::memory_order_release);
    }
}

aaudio_result_t open_configured_stream(
    ZbAndroidAudioPlayer* player,
    aaudio_performance_mode_t perf_mode,
    aaudio_sharing_mode_t sharing_mode,
    AAudioStream** out_stream
) noexcept {
    AAudioStreamBuilder* builder = nullptr;
    aaudio_result_t res = AAudio_createStreamBuilder(&builder);
    if (res != AAUDIO_OK || builder == nullptr) {
        return (res != AAUDIO_OK) ? res : AAUDIO_ERROR_NO_MEMORY;
    }

    AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT);
    AAudioStreamBuilder_setSampleRate(builder, static_cast<int32_t>(player->requested_sample_rate));
    AAudioStreamBuilder_setChannelCount(builder, static_cast<int32_t>(player->requested_channels));
    AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_FLOAT);
    AAudioStreamBuilder_setPerformanceMode(builder, perf_mode);
    AAudioStreamBuilder_setSharingMode(builder, sharing_mode);
    AAudioStreamBuilder_setUsage(builder, AAUDIO_USAGE_GAME);
    AAudioStreamBuilder_setContentType(builder, AAUDIO_CONTENT_TYPE_MUSIC);
    AAudioStreamBuilder_setDataCallback(builder, &on_audio_data, player);
    AAudioStreamBuilder_setErrorCallback(builder, &on_audio_error, player);

    res = AAudioStreamBuilder_openStream(builder, out_stream);
    AAudioStreamBuilder_delete(builder);
    return res;
}

bool configure_opened_stream(ZbAndroidAudioPlayer* player, AAudioStream* stream) noexcept {
    if (stream == nullptr) {
        return false;
    }
    const int32_t actual_rate = AAudioStream_getSampleRate(stream);
    const int32_t actual_ch = AAudioStream_getChannelCount(stream);
    if (actual_rate <= 0 || actual_ch != static_cast<int32_t>(player->requested_channels)) {
        __android_log_print(ANDROID_LOG_ERROR, kAudioLogTag,
                            "Unexpected AAudio format: rate=%d channels=%d", actual_rate,
                            actual_ch);
        return false;
    }
    player->actual_sample_rate = actual_rate;
    player->actual_channels = actual_ch;

    const int32_t burst = AAudioStream_getFramesPerBurst(stream);
    const int32_t cap = AAudioStream_getBufferCapacityInFrames(stream);
    if (burst > 0) {
        const int32_t target_frames = static_cast<int32_t>(
            (static_cast<uint64_t>(actual_rate) * player->target_buffer_ms) / 1000ULL);
        int32_t desired = (target_frames > burst * 2) ? target_frames : (burst * 2);
        if (cap > 0 && desired > cap) {
            desired = cap;
        }
        AAudioStream_setBufferSizeInFrames(stream, desired);
    }
    return true;
}

ZbAndroidStatus open_and_start_stream_locked(ZbAndroidAudioPlayer* player) noexcept {
    if (player->stream != nullptr) {
        AAudioStream_requestStop(player->stream);
        AAudioStream_close(player->stream);
        player->stream = nullptr;
    }

    AAudioStream* stream = nullptr;
    // First attempt: Low-Latency + Exclusive sharing mode.
    aaudio_result_t res = open_configured_stream(
        player, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, AAUDIO_SHARING_MODE_EXCLUSIVE, &stream);

    if (res != AAUDIO_OK || stream == nullptr) {
        __android_log_print(
            ANDROID_LOG_INFO, kAudioLogTag,
            "AAudio EXCLUSIVE rejected (%d); falling back to AAUDIO_SHARING_MODE_SHARED",
            static_cast<int>(res));
        res = open_configured_stream(
            player, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, AAUDIO_SHARING_MODE_SHARED, &stream);
    }

    if (res != AAUDIO_OK || stream == nullptr) {
        __android_log_print(
            ANDROID_LOG_WARN, kAudioLogTag,
            "AAudio LOW_LATENCY+SHARED rejected (%d); falling back to PERFORMANCE_MODE_NONE",
            static_cast<int>(res));
        res = open_configured_stream(
            player, AAUDIO_PERFORMANCE_MODE_NONE, AAUDIO_SHARING_MODE_SHARED, &stream);
    }

    if (res != AAUDIO_OK || stream == nullptr) {
        return ZB_AND_ERR_AUDIO_FAILED;
    }

    if (!configure_opened_stream(player, stream)) {
        AAudioStream_close(stream);
        return ZB_AND_ERR_AUDIO_FAILED;
    }

    res = AAudioStream_requestStart(stream);
    if (res != AAUDIO_OK) {
        // If EXCLUSIVE failed on start, retry with SHARED.
        const aaudio_sharing_mode_t mode = AAudioStream_getSharingMode(stream);
        AAudioStream_close(stream);
        stream = nullptr;
        if (mode == AAUDIO_SHARING_MODE_EXCLUSIVE) {
            res = open_configured_stream(
                player, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, AAUDIO_SHARING_MODE_SHARED, &stream);
            if (res == AAUDIO_OK && stream != nullptr) {
                if (!configure_opened_stream(player, stream)) {
                    AAudioStream_close(stream);
                    return ZB_AND_ERR_AUDIO_FAILED;
                }
                res = AAudioStream_requestStart(stream);
            }
        }
        if (res != AAUDIO_OK || stream == nullptr) {
            if (stream != nullptr) {
                AAudioStream_close(stream);
            }
            return ZB_AND_ERR_AUDIO_FAILED;
        }
    }

    player->stream = stream;
    player->disconnected.store(false, std::memory_order_release);

    __android_log_print(
        ANDROID_LOG_INFO, kAudioLogTag,
        "AAudio started: rate=%d ch=%d sharing=%s perf=%d burst=%d buf=%d",
        player->actual_sample_rate, player->actual_channels,
        (AAudioStream_getSharingMode(stream) == AAUDIO_SHARING_MODE_EXCLUSIVE) ? "EXCLUSIVE"
                                                                                : "SHARED",
        static_cast<int>(AAudioStream_getPerformanceMode(stream)),
        AAudioStream_getFramesPerBurst(stream), AAudioStream_getBufferSizeInFrames(stream));

    return ZB_AND_OK;
}

} // namespace
} // namespace zb::android::av

extern "C" {

ZbAndroidStatus zb_and_audio_create(
    uint32_t sample_rate,
    uint16_t channels,
    uint32_t target_buffer_ms,
    void** out_handle
) {
    if (out_handle == nullptr || sample_rate < 8000U || sample_rate > 192000U ||
        channels == 0U || channels > 8U) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* player = new (std::nothrow) zb::android::av::ZbAndroidAudioPlayer();
    if (player == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }
    player->requested_sample_rate = sample_rate;
    player->requested_channels = channels;
    player->target_buffer_ms = target_buffer_ms;

    if (!player->ring.init(channels)) {
        delete player;
        return ZB_AND_ERR_INTERNAL;
    }

    ZbAndroidStatus st = ZB_AND_OK;
    {
        std::lock_guard<std::mutex> lock(player->stream_mu);
        st = zb::android::av::open_and_start_stream_locked(player);
    }
    if (st != ZB_AND_OK) {
        delete player;
        return st;
    }

    *out_handle = player;
    return ZB_AND_OK;
}

ZbAndroidStatus zb_and_audio_write_pcm(
    void* handle,
    const float* interleaved_pcm,
    size_t frame_count,
    size_t* out_written
) {
    if (handle == nullptr || (frame_count > 0U && interleaved_pcm == nullptr)) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    if (out_written != nullptr) {
        *out_written = 0U;
    }

    auto* player = static_cast<zb::android::av::ZbAndroidAudioPlayer*>(handle);
    if (player->stopping.load(std::memory_order_acquire)) {
        return ZB_AND_ERR_AUDIO_FAILED;
    }

    if (player->disconnected.exchange(false, std::memory_order_acq_rel)) {
        std::lock_guard<std::mutex> lock(player->stream_mu);
        if (!player->stopping.load(std::memory_order_acquire)) {
            const ZbAndroidStatus st = zb::android::av::open_and_start_stream_locked(player);
            if (st != ZB_AND_OK) {
                player->disconnected.store(true, std::memory_order_release);
                return st;
            }
        }
    }

    if (frame_count == 0U) {
        return ZB_AND_OK;
    }

    const size_t written = player->ring.write(interleaved_pcm, frame_count);
    if (out_written != nullptr) {
        *out_written = written;
    }
    return ZB_AND_OK;
}

float zb_and_audio_get_latency_ms(void* handle) {
    if (handle == nullptr) {
        return 0.0f;
    }
    auto* player = static_cast<zb::android::av::ZbAndroidAudioPlayer*>(handle);
    std::lock_guard<std::mutex> lock(player->stream_mu);

    const int32_t rate =
        (player->actual_sample_rate > 0) ? player->actual_sample_rate : 48000;
    const double ring_ms =
        (static_cast<double>(player->ring.queued_frames()) * 1000.0) /
        static_cast<double>(rate);

    double hw_ms = 0.0;
    if (player->stream != nullptr) {
        int64_t frame_pos = 0;
        int64_t time_ns = 0;
        if (AAudioStream_getTimestamp(player->stream, CLOCK_MONOTONIC, &frame_pos, &time_ns) ==
            AAUDIO_OK) {
            struct timespec ts {};
            clock_gettime(CLOCK_MONOTONIC, &ts);
            const int64_t now_ns =
                static_cast<int64_t>(ts.tv_sec) * 1000000000LL + ts.tv_nsec;
            const int64_t written = AAudioStream_getFramesWritten(player->stream);
            const double delta_frames = static_cast<double>(written - frame_pos);
            const double elapsed_ms = static_cast<double>(now_ns - time_ns) / 1000000.0;
            const double raw =
                (delta_frames * 1000.0) / static_cast<double>(rate) - elapsed_ms;
            hw_ms = (raw > 0.0) ? raw : 0.0;
        } else {
            const int32_t buf_frames = AAudioStream_getBufferSizeInFrames(player->stream);
            if (buf_frames > 0) {
                hw_ms = (static_cast<double>(buf_frames) * 1000.0) / static_cast<double>(rate);
            }
        }
    }

    return static_cast<float>(ring_ms + hw_ms);
}

void zb_and_audio_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* player = static_cast<zb::android::av::ZbAndroidAudioPlayer*>(handle);
    player->stopping.store(true, std::memory_order_release);

    {
        std::lock_guard<std::mutex> lock(player->stream_mu);
        if (player->stream != nullptr) {
            AAudioStream_requestStop(player->stream);
            AAudioStream_close(player->stream);
            player->stream = nullptr;
        }
    }

    delete player;
}

} // extern "C"

#else // !__ANDROID__

extern "C" {

ZbAndroidStatus zb_and_audio_create(
    uint32_t sample_rate,
    uint16_t channels,
    uint32_t target_buffer_ms,
    void** out_handle
) {
    (void)sample_rate;
    (void)channels;
    (void)target_buffer_ms;
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_AND_ERR_UNSUPPORTED;
}

ZbAndroidStatus zb_and_audio_write_pcm(
    void* handle,
    const float* interleaved_pcm,
    size_t frame_count,
    size_t* out_written
) {
    (void)handle;
    (void)interleaved_pcm;
    if (out_written != nullptr) {
        *out_written = 0U;
    }
    (void)frame_count;
    return ZB_AND_ERR_UNSUPPORTED;
}

float zb_and_audio_get_latency_ms(void* handle) {
    (void)handle;
    return 0.0f;
}

void zb_and_audio_destroy(void* handle) {
    (void)handle;
}

} // extern "C"

#endif // __ANDROID__
