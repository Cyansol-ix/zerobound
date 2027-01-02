#include "decoder_internal.hpp"

#ifdef __ANDROID__

#include <cerrno>
#include <chrono>
#include <cstring>
#include <linux/futex.h>
#include <new>
#include <sys/syscall.h>
#include <sys/system_properties.h>
#include <thread>
#include <unistd.h>

namespace zb::android::av {
namespace {

constexpr const char* kLogTag = "zb_av_codec";

// Matches AMEDIAFORMAT_KEY_LOW_LATENCY ("low-latency") introduced in API 30.
#if __ANDROID_API__ >= 30
constexpr const char* kKeyLowLatency = AMEDIAFORMAT_KEY_LOW_LATENCY;
#else
constexpr const char* kKeyLowLatency = "low-latency";
#endif

constexpr const char* kKeyOperatingRate = "operating-rate";
constexpr const char* kKeyPriority = "priority";
constexpr const char* kKeyColorStandard = "color-standard";
constexpr const char* kKeyColorTransfer = "color-transfer";
constexpr const char* kKeyColorRange = "color-range";
constexpr const char* kKeyCropLeft = "crop-left";
constexpr const char* kKeyCropRight = "crop-right";
constexpr const char* kKeyCropTop = "crop-top";
constexpr const char* kKeyCropBottom = "crop-bottom";
constexpr const char* kKeyCsd0 = "csd-0";
constexpr const char* kKeyCsd1 = "csd-1";
constexpr int32_t kMediaFormatColorStandardBt2020 = 6;
constexpr int32_t kMediaFormatColorTransferSt2084 = 6;
constexpr int32_t kMediaFormatColorRangeFull = 1;
constexpr uint32_t kMaxConsecutiveAndroidRecoveries = 3;
constexpr uint32_t kBufferFlagKeyFrame = 1U;
constexpr uint32_t kBufferFlagCodecConfig = 2U;

constexpr const char* kVendorQtiLowLatency = "vendor.qti-ext-dec-low-latency.enable";
constexpr const char* kVendorQtiPictureOrder = "vendor.qti-ext-dec-picture-order.enable";
constexpr const char* kVendorMtkWaitKeyframe = "vendor.mtk.ext.vdec.waitkeyframeforplay";
constexpr const char* kVendorMtkLowLatency = "vendor.mtk.vdec.low.latency";
constexpr const char* kVendorExynosLowLatency = "vendor.rtc-ext-dec-low-latency.enable";
constexpr const char* kVendorHisiLowLatency = "vendor.hisi-ext-dec-low-latency.enable";

enum class VendorKind {
    Unknown = 0,
    Qualcomm,
    MediaTek,
    ExynosOrTensor,
    HiSilicon,
};

struct ActiveSubmitGuard {
    std::atomic<uint32_t>& count;

    explicit ActiveSubmitGuard(std::atomic<uint32_t>& c) noexcept : count(c) {
        count.fetch_add(1U, std::memory_order_seq_cst);
    }

    ~ActiveSubmitGuard() {
        count.fetch_sub(1U, std::memory_order_acq_rel);
    }

    ActiveSubmitGuard(const ActiveSubmitGuard&) = delete;
    ActiveSubmitGuard& operator=(const ActiveSubmitGuard&) = delete;
};

struct AnnexBAuInfo {
    const uint8_t* vps_nal{nullptr};
    size_t vps_nal_len{0};
    const uint8_t* sps_nal{nullptr};
    size_t sps_nal_len{0};
    const uint8_t* pps_nal{nullptr};
    size_t pps_nal_len{0};
    bool is_idr{false};
    bool has_vcl_slice{false};
};

inline size_t annexb_start_code_len(const uint8_t* buf, size_t len, size_t idx) noexcept {
    if (idx + 3U < len && buf[idx] == 0U && buf[idx + 1U] == 0U &&
        buf[idx + 2U] == 0U && buf[idx + 3U] == 1U) {
        return 4U;
    }
    if (idx + 2U < len && buf[idx] == 0U && buf[idx + 1U] == 0U && buf[idx + 2U] == 1U) {
        return 3U;
    }
    return 0U;
}

AnnexBAuInfo parse_annexb_au(uint8_t codec_type, const uint8_t* data, size_t len) noexcept {
    AnnexBAuInfo info{};
    if (data == nullptr || len < 4U) {
        return info;
    }
    if (codec_type == ZB_AND_CODEC_AV1) {
        // AV1 uses OBU framing rather than Annex-B start codes; pass through without Annex-B gating.
        info.is_idr = true;
        info.has_vcl_slice = true;
        return info;
    }

    size_t i = 0U;
    while (i + 3U < len) {
        const size_t sc = annexb_start_code_len(data, len, i);
        if (sc == 0U) {
            ++i;
            continue;
        }
        const size_t nal_start = i + sc;
        if (nal_start >= len) {
            break;
        }
        size_t next = nal_start + 1U;
        while (next + 2U < len && annexb_start_code_len(data, len, next) == 0U) {
            ++next;
        }
        const size_t nal_end =
            (next + 2U < len && annexb_start_code_len(data, len, next) > 0U) ? next : len;
        const size_t nal_len = nal_end - nal_start;
        if (nal_len > 0U) {
            const uint8_t b0 = data[nal_start];
            if (codec_type == ZB_AND_CODEC_HEVC) {
                const uint8_t nal_type = static_cast<uint8_t>((b0 >> 1U) & 0x3FU);
                if (nal_type == 32U) {
                    info.vps_nal = data + nal_start;
                    info.vps_nal_len = nal_len;
                } else if (nal_type == 33U) {
                    info.sps_nal = data + nal_start;
                    info.sps_nal_len = nal_len;
                } else if (nal_type == 34U) {
                    info.pps_nal = data + nal_start;
                    info.pps_nal_len = nal_len;
                } else if (nal_type >= 16U && nal_type <= 21U) {
                    info.is_idr = true;
                    info.has_vcl_slice = true;
                } else if (nal_type <= 15U) {
                    info.has_vcl_slice = true;
                }
            } else {
                const uint8_t nal_type = static_cast<uint8_t>(b0 & 0x1FU);
                if (nal_type == 7U) {
                    info.sps_nal = data + nal_start;
                    info.sps_nal_len = nal_len;
                } else if (nal_type == 8U) {
                    info.pps_nal = data + nal_start;
                    info.pps_nal_len = nal_len;
                } else if (nal_type == 5U) {
                    info.is_idr = true;
                    info.has_vcl_slice = true;
                } else if (nal_type >= 1U && nal_type <= 4U) {
                    info.has_vcl_slice = true;
                }
            }
        }
        i = nal_end;
    }
    return info;
}

bool store_cached_nal(uint8_t* dst, size_t dst_cap, size_t& dst_len,
                      const uint8_t* nal, size_t nal_len) noexcept {
    if (nal == nullptr || nal_len == 0U || (4U + nal_len) > dst_cap) {
        return false;
    }
    const size_t total = 4U + nal_len;
    const bool same = (dst_len == total) &&
                      (dst[0] == 0U && dst[1] == 0U && dst[2] == 0U && dst[3] == 1U) &&
                      (std::memcmp(dst + 4U, nal, nal_len) == 0);
    if (same) {
        return false;
    }
    dst[0] = 0U;
    dst[1] = 0U;
    dst[2] = 0U;
    dst[3] = 1U;
    std::memcpy(dst + 4U, nal, nal_len);
    dst_len = total;
    return true;
}

bool str_contains_icase(const char* haystack, const char* needle) noexcept {
    if (haystack == nullptr || needle == nullptr || *needle == '\0') {
        return false;
    }
    const size_t nlen = std::strlen(needle);
    for (const char* p = haystack; *p != '\0'; ++p) {
        size_t i = 0;
        while (i < nlen && p[i] != '\0') {
            char c1 = p[i];
            char c2 = needle[i];
            if (c1 >= 'A' && c1 <= 'Z') {
                c1 = static_cast<char>(c1 - 'A' + 'a');
            }
            if (c2 >= 'A' && c2 <= 'Z') {
                c2 = static_cast<char>(c2 - 'A' + 'a');
            }
            if (c1 != c2) {
                break;
            }
            ++i;
        }
        if (i == nlen) {
            return true;
        }
    }
    return false;
}

VendorKind detect_vendor(AMediaCodec* codec) noexcept {
    char* codec_name = nullptr;
    if (codec != nullptr && AMediaCodec_getName(codec, &codec_name) == AMEDIA_OK &&
        codec_name != nullptr) {
        VendorKind detected = VendorKind::Unknown;
        if (str_contains_icase(codec_name, "c2.qti.") ||
            str_contains_icase(codec_name, "OMX.qcom.")) {
            detected = VendorKind::Qualcomm;
        } else if (str_contains_icase(codec_name, "c2.mtk.") ||
                   str_contains_icase(codec_name, "OMX.MTK.")) {
            detected = VendorKind::MediaTek;
        } else if (str_contains_icase(codec_name, "c2.exynos.") ||
                   str_contains_icase(codec_name, "OMX.Exynos.") ||
                   str_contains_icase(codec_name, "c2.google.")) {
            detected = VendorKind::ExynosOrTensor;
        } else if (str_contains_icase(codec_name, "OMX.hisi.") ||
                   str_contains_icase(codec_name, "c2.hisi.")) {
            detected = VendorKind::HiSilicon;
        }
        AMediaCodec_releaseName(codec, codec_name);
        if (detected != VendorKind::Unknown) {
            return detected;
        }
    }

    char soc_mfg[PROP_VALUE_MAX] = {};
    if (__system_property_get("ro.soc.manufacturer", soc_mfg) > 0) {
        if (str_contains_icase(soc_mfg, "QTI") || str_contains_icase(soc_mfg, "Qualcomm")) {
            return VendorKind::Qualcomm;
        }
        if (str_contains_icase(soc_mfg, "Mediatek") || str_contains_icase(soc_mfg, "MTK")) {
            return VendorKind::MediaTek;
        }
        if (str_contains_icase(soc_mfg, "Samsung") || str_contains_icase(soc_mfg, "Exynos")) {
            return VendorKind::ExynosOrTensor;
        }
        if (str_contains_icase(soc_mfg, "HiSilicon")) {
            return VendorKind::HiSilicon;
        }
    }
    return VendorKind::Unknown;
}

const char* codec_to_mime(uint8_t codec) noexcept {
    switch (codec) {
    case ZB_AND_CODEC_H264:
        return "video/avc";
    case ZB_AND_CODEC_HEVC:
        return "video/hevc";
    case ZB_AND_CODEC_AV1:
        return "video/av01";
    default:
        return nullptr;
    }
}

void record_submit_stamp(ZbAndroidDecoder* dec, uint64_t pts_us, uint64_t frame_seq,
                         uint64_t submit_us) noexcept {
    const size_t cursor = dec->stamp_write_cursor.load(std::memory_order_relaxed);
    const size_t idx = cursor & (ZbAndroidDecoder::kStampRingCap - 1U);
    FrameStampSlot& slot = dec->stamp_slots[idx];

    const uint64_t seq = slot.seq_guard.load(std::memory_order_relaxed);
    slot.seq_guard.store(seq + 1U, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    slot.pts_us.store(pts_us, std::memory_order_relaxed);
    slot.frame_seq.store(frame_seq, std::memory_order_relaxed);
    slot.submit_us.store(submit_us, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    slot.seq_guard.store(seq + 2U, std::memory_order_relaxed);

    dec->stamp_write_cursor.store(cursor + 1U, std::memory_order_release);
}

bool lookup_submit_stamp(const ZbAndroidDecoder* dec, uint64_t pts_us, uint64_t& out_frame_seq,
                         uint64_t& out_submit_us) noexcept {
    const size_t cursor = dec->stamp_write_cursor.load(std::memory_order_acquire);
    const size_t max_scan =
        (cursor < ZbAndroidDecoder::kStampRingCap) ? cursor : ZbAndroidDecoder::kStampRingCap;
    for (size_t offset = 1; offset <= max_scan; ++offset) {
        const size_t idx = (cursor - offset) & (ZbAndroidDecoder::kStampRingCap - 1U);
        const FrameStampSlot& slot = dec->stamp_slots[idx];
        for (int attempt = 0; attempt < 3; ++attempt) {
            const uint64_t g1 = slot.seq_guard.load(std::memory_order_acquire);
            if ((g1 & 1ULL) != 0ULL) {
                continue;
            }
            const uint64_t p = slot.pts_us.load(std::memory_order_relaxed);
            const uint64_t f = slot.frame_seq.load(std::memory_order_relaxed);
            const uint64_t s = slot.submit_us.load(std::memory_order_relaxed);
            std::atomic_thread_fence(std::memory_order_acquire);
            const uint64_t g2 = slot.seq_guard.load(std::memory_order_acquire);
            if (g1 == g2) {
                if (p == pts_us && s != 0ULL) {
                    out_frame_seq = f;
                    out_submit_us = s;
                    return true;
                }
                break;
            }
        }
    }
    return false;
}

void publish_latest_snapshot(ZbAndroidDecoder* dec, uint64_t frame_seq, uint32_t decode_us,
                             uint32_t queue_depth) noexcept {
    LatestDecodeSnapshot& snap = dec->latest_snapshot;
    const uint64_t g = snap.seq_guard.load(std::memory_order_relaxed);
    snap.seq_guard.store(g + 1ULL, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    snap.frame_seq.store(frame_seq, std::memory_order_relaxed);
    snap.decode_us.store(decode_us, std::memory_order_relaxed);
    snap.queue_depth.store(queue_depth, std::memory_order_relaxed);
    std::atomic_thread_fence(std::memory_order_release);
    snap.seq_guard.store(g + 2ULL, std::memory_order_relaxed);
}

void read_latest_snapshot(const ZbAndroidDecoder* dec, uint64_t& out_frame_seq,
                          uint32_t& out_decode_us, uint32_t& out_queue_depth) noexcept {
    const LatestDecodeSnapshot& snap = dec->latest_snapshot;
    for (;;) {
        const uint64_t g1 = snap.seq_guard.load(std::memory_order_acquire);
        if ((g1 & 1ULL) != 0ULL) {
            continue;
        }
        const uint64_t f = snap.frame_seq.load(std::memory_order_relaxed);
        const uint32_t d = snap.decode_us.load(std::memory_order_relaxed);
        const uint32_t q = snap.queue_depth.load(std::memory_order_relaxed);
        std::atomic_thread_fence(std::memory_order_acquire);
        const uint64_t g2 = snap.seq_guard.load(std::memory_order_acquire);
        if (g1 == g2) {
            out_frame_seq = f;
            out_decode_us = d;
            out_queue_depth = q;
            return;
        }
    }
}

void on_async_input_available(AMediaCodec* /*codec*/, void* userdata, int32_t index) {
    auto* dec = static_cast<ZbAndroidDecoder*>(userdata);
    if (dec == nullptr || index < 0) {
        return;
    }
    if (dec->stopping.load(std::memory_order_acquire) ||
        dec->flushing.load(std::memory_order_acquire)) {
        return;
    }
    if (dec->input_free_indices.try_push(index)) {
        zb_and_decoder_wake_input_waiter(dec);
    }
}

void on_async_output_available(AMediaCodec* codec, void* userdata, int32_t index,
                               AMediaCodecBufferInfo* info) {
    auto* dec = static_cast<ZbAndroidDecoder*>(userdata);
    if (dec == nullptr || codec == nullptr || index < 0) {
        return;
    }
    if (dec->stopping.load(std::memory_order_acquire) ||
        dec->flushing.load(std::memory_order_acquire)) {
        AMediaCodec_releaseOutputBuffer(codec, static_cast<size_t>(index), false);
        return;
    }

    // Strict "Never Accumulate > 1 Frame" policy:
    // Swap the newly decoded output index into pending_render_idx. If a previous
    // unrendered frame index was still sitting there, immediately drop it (render=false).
    const int32_t stale_idx = dec->pending_render_idx.exchange(index, std::memory_order_acq_rel);
    if (stale_idx >= 0) {
        AMediaCodec_releaseOutputBuffer(codec, static_cast<size_t>(stale_idx), false);
        dec->dropped_stale_flag.store(true, std::memory_order_release);
    }

    const uint64_t now_us = monotonic_time_us();
    const uint64_t completed = dec->frames_completed.fetch_add(1ULL, std::memory_order_acq_rel) + 1ULL;
    const uint64_t submitted = dec->frames_submitted.load(std::memory_order_acquire);
    const uint32_t in_flight =
        (submitted >= completed) ? static_cast<uint32_t>(submitted - completed) : 0U;

    uint64_t frame_seq = 0;
    uint32_t decode_us = 0;
    if (info != nullptr && info->presentationTimeUs >= 0) {
        uint64_t submit_us = 0;
        if (lookup_submit_stamp(dec, static_cast<uint64_t>(info->presentationTimeUs), frame_seq,
                                submit_us)) {
            decode_us = (now_us > submit_us) ? static_cast<uint32_t>(now_us - submit_us) : 0U;
        }
    }

    // Immediately release the latest output buffer directly to ANativeWindow (depth <= 1).
    const int32_t render_idx = dec->pending_render_idx.exchange(-1, std::memory_order_acq_rel);
    if (render_idx >= 0) {
        const bool is_codec_cfg =
            (info != nullptr) && ((info->flags & kBufferFlagCodecConfig) != 0U);
        const bool has_payload = (info != nullptr && info->size > 0 && !is_codec_cfg);
        const bool can_render =
            has_payload && dec->surface_active.load(std::memory_order_acquire);
        AMediaCodec_releaseOutputBuffer(codec, static_cast<size_t>(render_idx), can_render);
    }

    publish_latest_snapshot(dec, frame_seq, decode_us, in_flight);
}

void on_async_format_changed(AMediaCodec* /*codec*/, void* userdata, AMediaFormat* format) {
    if (format == nullptr) {
        return;
    }
    int32_t w = 0;
    int32_t h = 0;
    int32_t crop_l = 0;
    int32_t crop_r = 0;
    int32_t crop_t = 0;
    int32_t crop_b = 0;
    int32_t color_std = 0;
    int32_t color_xfer = 0;
    int32_t color_range = 0;
    AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_WIDTH, &w);
    AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_HEIGHT, &h);
    if (AMediaFormat_getInt32(format, kKeyCropLeft, &crop_l) &&
        AMediaFormat_getInt32(format, kKeyCropRight, &crop_r) && crop_r >= crop_l) {
        w = crop_r - crop_l + 1;
    }
    if (AMediaFormat_getInt32(format, kKeyCropTop, &crop_t) &&
        AMediaFormat_getInt32(format, kKeyCropBottom, &crop_b) && crop_b >= crop_t) {
        h = crop_b - crop_t + 1;
    }
    const bool has_std = AMediaFormat_getInt32(format, kKeyColorStandard, &color_std);
    const bool has_xfer = AMediaFormat_getInt32(format, kKeyColorTransfer, &color_xfer);
    const bool has_rng = AMediaFormat_getInt32(format, kKeyColorRange, &color_range);

    auto* dec = static_cast<ZbAndroidDecoder*>(userdata);
    if (dec != nullptr) {
        if (w >= 64 && h >= 64) {
            dec->output_width.store(static_cast<uint32_t>(w), std::memory_order_release);
            dec->output_height.store(static_cast<uint32_t>(h), std::memory_order_release);
        }
        const bool is_hdr10 =
            has_std && has_xfer &&
            color_std == kMediaFormatColorStandardBt2020 &&
            color_xfer == kMediaFormatColorTransferSt2084;
        const bool is_full = has_rng && (color_range == kMediaFormatColorRangeFull);
        const bool prev_hdr10 = dec->is_hdr10_pq.exchange(is_hdr10, std::memory_order_acq_rel);
        const bool prev_full = dec->full_range.exchange(is_full, std::memory_order_acq_rel);
        if (prev_hdr10 != is_hdr10 || prev_full != is_full) {
            dec->dataspace_dirty.store(true, std::memory_order_release);
        }
    }

    __android_log_print(
        ANDROID_LOG_INFO, kLogTag,
        "Output format changed: %dx%d color_std=%d color_xfer=%d color_range=%d",
        w, h, color_std, color_xfer, color_range);
}

void on_async_error(AMediaCodec* /*codec*/, void* userdata, media_status_t error,
                    int32_t action_code, const char* detail) {
    auto* dec = static_cast<ZbAndroidDecoder*>(userdata);
    if (dec != nullptr) {
        dec->codec_error.store(static_cast<int32_t>(error), std::memory_order_release);
        dec->waiting_for_idr.store(true, std::memory_order_release);
        zb_and_decoder_wake_input_waiter(dec);
    }
    __android_log_print(ANDROID_LOG_ERROR, kLogTag,
                        "AMediaCodec async error=%d action=%d detail=%s",
                        static_cast<int>(error), action_code,
                        (detail != nullptr) ? detail : "(null)");
}

media_status_t register_async_callbacks(AMediaCodec* codec, ZbAndroidDecoder* dec) noexcept {
    AMediaCodecOnAsyncNotifyCallback cb{};
    cb.onAsyncInputAvailable = &on_async_input_available;
    cb.onAsyncOutputAvailable = &on_async_output_available;
    cb.onAsyncFormatChanged = &on_async_format_changed;
    cb.onAsyncError = &on_async_error;
    return AMediaCodec_setAsyncNotifyCallback(codec, cb, dec);
}

AMediaFormat* build_configure_format(const ZbAndroidDecoder* dec, int api_level, VendorKind vendor,
                                     bool include_std_low_latency, bool include_vendor_keys,
                                     bool include_rt_hints) noexcept {
    AMediaFormat* fmt = AMediaFormat_new();
    if (fmt == nullptr) {
        return nullptr;
    }
    const uint32_t cfg_w = (dec->output_width.load(std::memory_order_acquire) >= 64U)
                               ? dec->output_width.load(std::memory_order_acquire)
                               : dec->width;
    const uint32_t cfg_h = (dec->output_height.load(std::memory_order_acquire) >= 64U)
                               ? dec->output_height.load(std::memory_order_acquire)
                               : dec->height;
    AMediaFormat_setString(fmt, AMEDIAFORMAT_KEY_MIME, dec->mime_type);
    AMediaFormat_setInt32(fmt, AMEDIAFORMAT_KEY_WIDTH, static_cast<int32_t>(cfg_w));
    AMediaFormat_setInt32(fmt, AMEDIAFORMAT_KEY_HEIGHT, static_cast<int32_t>(cfg_h));

    // Attach cached Annex-B CSD buffers so hardware decoders initialize cleanly on first IDR
    // and survive surface recreation or resolution changes without black screens.
    if (dec->codec_type == ZB_AND_CODEC_H264) {
        if (dec->cached_sps_len > 0U) {
            AMediaFormat_setBuffer(fmt, kKeyCsd0, dec->cached_sps, dec->cached_sps_len);
        }
        if (dec->cached_pps_len > 0U) {
            AMediaFormat_setBuffer(fmt, kKeyCsd1, dec->cached_pps, dec->cached_pps_len);
        }
    } else if (dec->codec_type == ZB_AND_CODEC_HEVC &&
               (dec->cached_vps_len + dec->cached_sps_len + dec->cached_pps_len) > 0U) {
        uint8_t csd0[ZbAndroidDecoder::kMaxVpsBytes + ZbAndroidDecoder::kMaxSpsBytes +
                     ZbAndroidDecoder::kMaxPpsBytes];
        size_t pos = 0U;
        if (dec->cached_vps_len > 0U) {
            std::memcpy(csd0 + pos, dec->cached_vps, dec->cached_vps_len);
            pos += dec->cached_vps_len;
        }
        if (dec->cached_sps_len > 0U) {
            std::memcpy(csd0 + pos, dec->cached_sps, dec->cached_sps_len);
            pos += dec->cached_sps_len;
        }
        if (dec->cached_pps_len > 0U) {
            std::memcpy(csd0 + pos, dec->cached_pps, dec->cached_pps_len);
            pos += dec->cached_pps_len;
        }
        AMediaFormat_setBuffer(fmt, kKeyCsd0, csd0, pos);
    }

    if (include_rt_hints) {
        AMediaFormat_setInt32(fmt, kKeyOperatingRate, 240);
        AMediaFormat_setInt32(fmt, kKeyPriority, 0);
    }

    if (include_std_low_latency && api_level >= 30) {
        AMediaFormat_setInt32(fmt, kKeyLowLatency, 1);
    }

    if (include_vendor_keys) {
        switch (vendor) {
        case VendorKind::Qualcomm:
            AMediaFormat_setInt32(fmt, kVendorQtiLowLatency, 1);
            if (api_level < 30) {
                AMediaFormat_setInt32(fmt, kVendorQtiPictureOrder, 1);
            }
            break;
        case VendorKind::MediaTek:
            AMediaFormat_setInt32(fmt, kVendorMtkWaitKeyframe, 0);
            AMediaFormat_setInt32(fmt, kVendorMtkLowLatency, 1);
            break;
        case VendorKind::ExynosOrTensor:
            AMediaFormat_setInt32(fmt, kVendorExynosLowLatency, 1);
            break;
        case VendorKind::HiSilicon:
            AMediaFormat_setInt32(fmt, kVendorHisiLowLatency, 1);
            break;
        case VendorKind::Unknown:
            break;
        }
    }

    if (dec->is_hdr10_pq.load(std::memory_order_acquire)) {
        AMediaFormat_setInt32(fmt, kKeyColorStandard, kMediaFormatColorStandardBt2020);
        AMediaFormat_setInt32(fmt, kKeyColorTransfer, kMediaFormatColorTransferSt2084);
        AMediaFormat_setInt32(
            fmt, kKeyColorRange,
            dec->full_range.load(std::memory_order_acquire) ? kMediaFormatColorRangeFull : 2);
    }

    return fmt;
}

bool is_software_decoder_codec(AMediaCodec* codec) noexcept {
    if (codec == nullptr) {
        return true;
    }
    char* codec_name = nullptr;
    if (AMediaCodec_getName(codec, &codec_name) != AMEDIA_OK || codec_name == nullptr) {
        return false;
    }
    const bool is_sw =
        str_contains_icase(codec_name, "c2.android.") ||
        str_contains_icase(codec_name, "OMX.google.") ||
        str_contains_icase(codec_name, "c2.ffmpeg.") ||
        str_contains_icase(codec_name, "OMX.ffmpeg.");
    if (is_sw) {
        __android_log_print(
            ANDROID_LOG_ERROR, kLogTag,
            "Rejecting software Android decoder '%s' (hardware zero-copy decode required)",
            codec_name);
    }
    AMediaCodec_releaseName(codec, codec_name);
    return is_sw;
}

AMediaCodec* create_hardware_decoder_by_type(const char* mime_type) noexcept {
    if (mime_type == nullptr) {
        return nullptr;
    }
    AMediaCodec* codec = AMediaCodec_createDecoderByType(mime_type);
    if (codec == nullptr) {
        return nullptr;
    }
    if (is_software_decoder_codec(codec)) {
        AMediaCodec_delete(codec);
        return nullptr;
    }
    return codec;
}

} // namespace

bool zb_and_decoder_recreate_instance_locked(ZbAndroidDecoder* dec) noexcept {
    if (dec->codec != nullptr) {
        AMediaCodec_delete(dec->codec);
        dec->codec = nullptr;
    }
    dec->codec = create_hardware_decoder_by_type(dec->mime_type);
    if (dec->codec == nullptr) {
        return false;
    }
    if (register_async_callbacks(dec->codec, dec) != AMEDIA_OK) {
        AMediaCodec_delete(dec->codec);
        dec->codec = nullptr;
        return false;
    }
    return true;
}

void zb_and_decoder_wake_input_waiter(ZbAndroidDecoder* dec) noexcept {
    __atomic_fetch_add(&dec->input_futex, 1U, __ATOMIC_RELEASE);
    syscall(SYS_futex, &dec->input_futex, FUTEX_WAKE_PRIVATE, 1, nullptr, nullptr, 0);
}

void zb_and_decoder_quiesce_submits_locked(ZbAndroidDecoder* dec) noexcept {
    zb_and_decoder_wake_input_waiter(dec);
    while (dec->active_submits.load(std::memory_order_seq_cst) != 0U) {
        std::this_thread::yield();
    }
}

void zb_and_decoder_reset_queues_locked(ZbAndroidDecoder* dec) noexcept {
    dec->pending_render_idx.store(-1, std::memory_order_release);
    dec->input_free_indices.reset();
    dec->stashed_input_idx = -1;
    const uint32_t next_epoch = dec->flush_epoch.fetch_add(1U, std::memory_order_acq_rel) + 1U;
    dec->stashed_epoch = next_epoch;
    dec->stamp_write_cursor.store(0U, std::memory_order_release);
    dec->frames_submitted.store(0ULL, std::memory_order_release);
    dec->frames_completed.store(0ULL, std::memory_order_release);
    dec->codec_error.store(AMEDIA_OK, std::memory_order_release);
}

ZbAndroidStatus zb_and_decoder_configure_and_start_locked(ZbAndroidDecoder* dec) noexcept {
    if (dec == nullptr || dec->window == nullptr) {
        return ZB_AND_ERR_SURFACE_LOST;
    }
    if (dec->codec == nullptr && !zb_and_decoder_recreate_instance_locked(dec)) {
        return ZB_AND_ERR_CODEC_FAILED;
    }

    const int api_level = android_get_device_api_level();
    const VendorKind vendor = detect_vendor(dec->codec);

    struct ConfigAttempt {
        bool std_low_latency;
        bool vendor_keys;
        bool rt_hints;
    };
    const ConfigAttempt attempts[] = {
        {true, true, true},
        {true, false, true},
        {true, false, false},
        {false, false, true},
        {false, false, false},
    };

    zb_and_apply_surface_dataspace(
        dec->window,
        dec->is_hdr10_pq.load(std::memory_order_acquire),
        dec->full_range.load(std::memory_order_acquire));
    dec->dataspace_dirty.store(false, std::memory_order_release);

    media_status_t last_status = AMEDIA_ERROR_UNKNOWN;
    for (const ConfigAttempt& attempt : attempts) {
        AMediaFormat* fmt = build_configure_format(dec, api_level, vendor, attempt.std_low_latency,
                                                   attempt.vendor_keys, attempt.rt_hints);
        if (fmt == nullptr) {
            return ZB_AND_ERR_INTERNAL;
        }
        const media_status_t cfg_status =
            AMediaCodec_configure(dec->codec, fmt, dec->window, nullptr, 0);
        AMediaFormat_delete(fmt);

        if (cfg_status == AMEDIA_OK) {
            // Block concurrent submit_au via surface_active=false, reset queues, and clear
            // flushing=false BEFORE AMediaCodec_start() so newly dispatched input callbacks enqueue.
            dec->surface_active.store(false, std::memory_order_seq_cst);
            zb_and_decoder_reset_queues_locked(dec);
            dec->flushing.store(false, std::memory_order_seq_cst);

            const media_status_t start_st = AMediaCodec_start(dec->codec);
            if (start_st == AMEDIA_OK) {
                dec->configured = true;
                dec->waiting_for_idr.store(dec->codec_type != ZB_AND_CODEC_AV1,
                                           std::memory_order_release);
                dec->surface_active.store(true, std::memory_order_release);
                return ZB_AND_OK;
            }
            last_status = start_st;
            __android_log_print(
                ANDROID_LOG_WARN, kLogTag,
                "AMediaCodec_start failed (%d) with std_ll=%d vendor=%d rt=%d, retrying fallback",
                static_cast<int>(start_st), attempt.std_low_latency ? 1 : 0,
                attempt.vendor_keys ? 1 : 0, attempt.rt_hints ? 1 : 0);
        } else {
            last_status = cfg_status;
            __android_log_print(
                ANDROID_LOG_WARN, kLogTag,
                "AMediaCodec_configure failed (%d) with std_ll=%d vendor=%d rt=%d, retrying fallback",
                static_cast<int>(cfg_status), attempt.std_low_latency ? 1 : 0,
                attempt.vendor_keys ? 1 : 0, attempt.rt_hints ? 1 : 0);
        }

        // Reset codec instance to guarantee clean Uninitialized state before next fallback attempt.
        if (!zb_and_decoder_recreate_instance_locked(dec)) {
            dec->configured = false;
            dec->codec_error.store(static_cast<int32_t>(last_status), std::memory_order_release);
            return ZB_AND_ERR_CODEC_FAILED;
        }
    }

    dec->configured = false;
    dec->codec_error.store(static_cast<int32_t>(last_status), std::memory_order_release);
    return ZB_AND_ERR_CODEC_FAILED;
}

ZbAndroidStatus zb_and_decoder_hot_recover_locked(ZbAndroidDecoder* dec) noexcept {
    if (dec == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    if (dec->window == nullptr) {
        return ZB_AND_ERR_SURFACE_LOST;
    }
    const uint32_t attempts = dec->recovery_attempts.fetch_add(1U, std::memory_order_acq_rel);
    if (attempts >= kMaxConsecutiveAndroidRecoveries) {
        return ZB_AND_ERR_CODEC_FAILED;
    }

    dec->surface_active.store(false, std::memory_order_seq_cst);
    if (dec->codec != nullptr) {
        if (dec->configured) {
            AMediaCodec_stop(dec->codec);
            dec->configured = false;
        }
        AMediaCodec_delete(dec->codec);
        dec->codec = nullptr;
    }
    if (!zb_and_decoder_recreate_instance_locked(dec)) {
        dec->codec_error.store(static_cast<int32_t>(AMEDIA_ERROR_UNKNOWN), std::memory_order_release);
        dec->flushing.store(false, std::memory_order_release);
        return ZB_AND_ERR_CODEC_FAILED;
    }
    const ZbAndroidStatus cfg_st = zb_and_decoder_configure_and_start_locked(dec);
    if (cfg_st != ZB_AND_OK) {
        if (dec->codec_error.load(std::memory_order_acquire) == AMEDIA_OK) {
            dec->codec_error.store(static_cast<int32_t>(AMEDIA_ERROR_UNKNOWN), std::memory_order_release);
        }
        dec->flushing.store(false, std::memory_order_release);
    }
    return cfg_st;
}

} // namespace zb::android::av

extern "C" {

ZbAndroidStatus zb_and_decoder_create(
    uint8_t codec,
    uint32_t width,
    uint32_t height,
    void* a_native_window,
    void** out_handle
) {
    if (out_handle == nullptr || width == 0U || height == 0U) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    const char* mime = zb::android::av::codec_to_mime(codec);
    if (mime == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }

    auto* dec = new (std::nothrow) zb::android::av::ZbAndroidDecoder();
    if (dec == nullptr) {
        return ZB_AND_ERR_INTERNAL;
    }
    dec->codec_type = codec;
    dec->width = width;
    dec->height = height;
    dec->mime_type = mime;
    dec->waiting_for_idr.store(codec != ZB_AND_CODEC_AV1, std::memory_order_release);

    if (!zb::android::av::zb_and_decoder_recreate_instance_locked(dec)) {
        delete dec;
        return ZB_AND_ERR_CODEC_FAILED;
    }

    if (a_native_window != nullptr) {
        dec->window = static_cast<ANativeWindow*>(a_native_window);
        ANativeWindow_acquire(dec->window);

        ZbAndroidStatus st = ZB_AND_OK;
        {
            std::lock_guard<std::mutex> lock(dec->lifecycle_mu);
            st = zb::android::av::zb_and_decoder_configure_and_start_locked(dec);
        }
        if (st != ZB_AND_OK) {
            if (dec->codec != nullptr) {
                AMediaCodec_delete(dec->codec);
                dec->codec = nullptr;
            }
            if (dec->window != nullptr) {
                ANativeWindow_release(dec->window);
                dec->window = nullptr;
            }
            delete dec;
            return st;
        }
    }

    *out_handle = dec;
    return ZB_AND_OK;
}

ZbAndroidStatus zb_and_decoder_submit_au(
    void* handle,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t pts_us,
    uint64_t frame_seq,
    ZbAndroidDecodeMetrics* out_metrics
) {
    if (handle == nullptr || au_data == nullptr || au_len == 0U) {
        return ZB_AND_ERR_INVALID_ARG;
    }

    auto* dec = static_cast<zb::android::av::ZbAndroidDecoder*>(handle);

    // Parse Annex-B NALs (zero heap allocation) BEFORE surface/codec checks so VPS/SPS/PPS
    // are cached even if the Surface is temporarily detached during rotation or backgrounding.
    const zb::android::av::AnnexBAuInfo au_info =
        zb::android::av::parse_annexb_au(dec->codec_type, au_data, au_len);

    bool params_changed = false;
    if (au_info.vps_nal != nullptr || au_info.sps_nal != nullptr || au_info.pps_nal != nullptr) {
        std::lock_guard<std::mutex> lock(dec->lifecycle_mu);
        if (dec->stopping.load(std::memory_order_acquire)) {
            return ZB_AND_ERR_INTERNAL;
        }
        const bool had_prior_params = (dec->cached_sps_len > 0U && dec->cached_pps_len > 0U);
        const bool vps_chg = zb::android::av::store_cached_nal(
            dec->cached_vps, zb::android::av::ZbAndroidDecoder::kMaxVpsBytes, dec->cached_vps_len,
            au_info.vps_nal, au_info.vps_nal_len);
        const bool sps_chg = zb::android::av::store_cached_nal(
            dec->cached_sps, zb::android::av::ZbAndroidDecoder::kMaxSpsBytes, dec->cached_sps_len,
            au_info.sps_nal, au_info.sps_nal_len);
        const bool pps_chg = zb::android::av::store_cached_nal(
            dec->cached_pps, zb::android::av::ZbAndroidDecoder::kMaxPpsBytes, dec->cached_pps_len,
            au_info.pps_nal, au_info.pps_nal_len);
        // Reconfigure codec if parameter sets changed mid-stream (e.g. host resolution change)
        // OR if this is the first time SPS/PPS arrived after an earlier CSD-less start.
        params_changed = (vps_chg || sps_chg || pps_chg) &&
                         dec->configured && dec->window != nullptr &&
                         (had_prior_params || dec->frames_completed.load(std::memory_order_acquire) == 0ULL);
    }

    // Apply negotiated HDR10/BT.709 dataspace, parameter-set reconfigure, or hot-recover faulted
    // MediaCodec BEFORE incrementing active_submits so lifecycle_mu + quiesce can never deadlock.
    if (params_changed ||
        dec->dataspace_dirty.load(std::memory_order_acquire) ||
        dec->codec_error.load(std::memory_order_acquire) != AMEDIA_OK) {
        std::lock_guard<std::mutex> lock(dec->lifecycle_mu);
        if (dec->stopping.load(std::memory_order_acquire)) {
            return ZB_AND_ERR_INTERNAL;
        }
        if (dec->dataspace_dirty.exchange(false, std::memory_order_acq_rel) &&
            dec->window != nullptr) {
            zb::android::av::zb_and_apply_surface_dataspace(
                dec->window,
                dec->is_hdr10_pq.load(std::memory_order_acquire),
                dec->full_range.load(std::memory_order_acquire));
        }
        if (params_changed && dec->window != nullptr) {
            dec->flushing.store(true, std::memory_order_seq_cst);
            zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);
            dec->surface_active.store(false, std::memory_order_seq_cst);
            if (dec->codec != nullptr) {
                if (dec->configured) {
                    AMediaCodec_stop(dec->codec);
                    dec->configured = false;
                }
                AMediaCodec_delete(dec->codec);
                dec->codec = nullptr;
            }
            const ZbAndroidStatus re_st = zb::android::av::zb_and_decoder_configure_and_start_locked(dec);
            dec->flushing.store(false, std::memory_order_release);
            if (re_st != ZB_AND_OK) {
                return re_st;
            }
        }
        if (dec->codec_error.load(std::memory_order_acquire) != AMEDIA_OK) {
            dec->flushing.store(true, std::memory_order_seq_cst);
            zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);
            const ZbAndroidStatus rec_st = zb::android::av::zb_and_decoder_hot_recover_locked(dec);
            dec->flushing.store(false, std::memory_order_release);
            if (rec_st != ZB_AND_OK) {
                return rec_st;
            }
        }
    }

    zb::android::av::ActiveSubmitGuard submit_guard(dec->active_submits);

    if (dec->stopping.load(std::memory_order_acquire)) {
        return ZB_AND_ERR_INTERNAL;
    }
    if (!dec->surface_active.load(std::memory_order_acquire) || dec->codec == nullptr) {
        return ZB_AND_ERR_SURFACE_LOST;
    }
    if (dec->flushing.load(std::memory_order_acquire)) {
        return ZB_AND_ERR_TIMEOUT;
    }
    if (dec->codec_error.load(std::memory_order_acquire) != AMEDIA_OK) {
        return ZB_AND_ERR_CODEC_FAILED;
    }

    // Parameter-set-only AU (no VCL slice): already applied to CSD caches above.
    if (!au_info.has_vcl_slice) {
        return ZB_AND_OK;
    }

    // Gate initial post-start/post-reconfigure frames on an actual IDR/IRAP slice so P-frames
    // never stall or corrupt the hardware decoder.
    const bool waiting_idr = dec->waiting_for_idr.load(std::memory_order_acquire);
    if (waiting_idr && !au_info.is_idr) {
        return ZB_AND_OK;
    }

    const uint32_t current_epoch = dec->flush_epoch.load(std::memory_order_acquire);
    int32_t buf_idx = -1;
    if (dec->stashed_input_idx >= 0 && dec->stashed_epoch == current_epoch) {
        buf_idx = dec->stashed_input_idx;
        dec->stashed_input_idx = -1;
    } else if (!dec->input_free_indices.try_pop(buf_idx)) {
        // Allow slightly longer bounded wait for IDR keyframes right after codec start.
        const auto wait_ms = au_info.is_idr ? std::chrono::milliseconds(40)
                                            : std::chrono::milliseconds(8);
        const auto deadline = std::chrono::steady_clock::now() + wait_ms;
        for (;;) {
            if (dec->stopping.load(std::memory_order_acquire)) {
                return ZB_AND_ERR_INTERNAL;
            }
            if (!dec->surface_active.load(std::memory_order_acquire)) {
                return ZB_AND_ERR_SURFACE_LOST;
            }
            if (dec->flushing.load(std::memory_order_acquire)) {
                return ZB_AND_ERR_TIMEOUT;
            }
            if (dec->codec_error.load(std::memory_order_acquire) != AMEDIA_OK) {
                return ZB_AND_ERR_CODEC_FAILED;
            }
            const uint32_t futex_seq = __atomic_load_n(&dec->input_futex, __ATOMIC_ACQUIRE);
            if (dec->input_free_indices.try_pop(buf_idx)) {
                break;
            }
            const auto now = std::chrono::steady_clock::now();
            if (now >= deadline) {
                return ZB_AND_ERR_TIMEOUT;
            }
            const auto rem_ns =
                std::chrono::duration_cast<std::chrono::nanoseconds>(deadline - now).count();
            struct timespec ts {};
            ts.tv_sec = 0;
            ts.tv_nsec = static_cast<long>(rem_ns > 2000000LL ? 2000000LL : rem_ns);
            syscall(SYS_futex, &dec->input_futex, FUTEX_WAIT_PRIVATE, futex_seq, &ts, nullptr, 0);
        }
    }

    size_t input_cap = 0;
    uint8_t* input_ptr =
        AMediaCodec_getInputBuffer(dec->codec, static_cast<size_t>(buf_idx), &input_cap);
    if (input_ptr == nullptr) {
        return ZB_AND_ERR_CODEC_FAILED;
    }

    // If an IDR arrives without inline parameter sets, prepend cached VPS/SPS/PPS in-place.
    size_t prefix_len = 0U;
    const bool need_prepend_params =
        au_info.is_idr && (au_info.sps_nal == nullptr) && (dec->cached_sps_len > 0U);
    if (need_prepend_params) {
        if (dec->codec_type == ZB_AND_CODEC_HEVC) {
            prefix_len = dec->cached_vps_len + dec->cached_sps_len + dec->cached_pps_len;
        } else if (dec->codec_type == ZB_AND_CODEC_H264) {
            prefix_len = dec->cached_sps_len + dec->cached_pps_len;
        }
    }
    const size_t total_len = prefix_len + au_len;
    if (total_len > input_cap) {
        // Keep index on consumer side so SPSC single-producer invariant holds.
        dec->stashed_input_idx = buf_idx;
        dec->stashed_epoch = current_epoch;
        return ZB_AND_ERR_INVALID_ARG;
    }

    size_t write_pos = 0U;
    if (need_prepend_params && prefix_len > 0U) {
        if (dec->codec_type == ZB_AND_CODEC_HEVC && dec->cached_vps_len > 0U) {
            std::memcpy(input_ptr + write_pos, dec->cached_vps, dec->cached_vps_len);
            write_pos += dec->cached_vps_len;
        }
        if (dec->cached_sps_len > 0U) {
            std::memcpy(input_ptr + write_pos, dec->cached_sps, dec->cached_sps_len);
            write_pos += dec->cached_sps_len;
        }
        if (dec->cached_pps_len > 0U) {
            std::memcpy(input_ptr + write_pos, dec->cached_pps, dec->cached_pps_len);
            write_pos += dec->cached_pps_len;
        }
    }
    std::memcpy(input_ptr + write_pos, au_data, au_len);

    const uint64_t submit_us = zb::android::av::monotonic_time_us();
    zb::android::av::record_submit_stamp(dec, pts_us, frame_seq, submit_us);
    const uint64_t submitted =
        dec->frames_submitted.fetch_add(1ULL, std::memory_order_acq_rel) + 1ULL;

    const uint32_t q_flags = au_info.is_idr ? zb::android::av::kBufferFlagKeyFrame : 0U;
    const media_status_t q_status = AMediaCodec_queueInputBuffer(
        dec->codec, static_cast<size_t>(buf_idx), 0, total_len, pts_us, q_flags);
    if (q_status != AMEDIA_OK) {
        dec->frames_submitted.fetch_sub(1ULL, std::memory_order_acq_rel);
        dec->codec_error.store(static_cast<int32_t>(q_status), std::memory_order_release);
        dec->waiting_for_idr.store(true, std::memory_order_release);
        return ZB_AND_ERR_CODEC_FAILED;
    }
    if (au_info.is_idr) {
        dec->waiting_for_idr.store(false, std::memory_order_release);
    }
    dec->recovery_attempts.store(0U, std::memory_order_release);

    if (out_metrics != nullptr) {
        uint64_t out_seq = 0;
        uint32_t out_dec_us = 0;
        uint32_t out_depth = 0;
        zb::android::av::read_latest_snapshot(dec, out_seq, out_dec_us, out_depth);

        const uint64_t completed = dec->frames_completed.load(std::memory_order_acquire);
        const uint32_t live_depth =
            (submitted >= completed) ? static_cast<uint32_t>(submitted - completed) : out_depth;

        out_metrics->frame_seq = (out_seq != 0ULL) ? out_seq : frame_seq;
        out_metrics->decode_us = out_dec_us;
        out_metrics->queue_depth = live_depth;
        out_metrics->dropped_stale =
            dec->dropped_stale_flag.exchange(false, std::memory_order_acq_rel);
    }

    return ZB_AND_OK;
}

ZbAndroidStatus zb_and_decoder_flush(void* handle) {
    if (handle == nullptr) {
        return ZB_AND_ERR_INVALID_ARG;
    }
    auto* dec = static_cast<zb::android::av::ZbAndroidDecoder*>(handle);
    std::lock_guard<std::mutex> lock(dec->lifecycle_mu);

    dec->surface_active.store(false, std::memory_order_seq_cst);
    dec->flushing.store(true, std::memory_order_seq_cst);
    dec->waiting_for_idr.store(dec->codec_type != ZB_AND_CODEC_AV1, std::memory_order_release);
    zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);

    if (dec->codec == nullptr || !dec->configured) {
        zb::android::av::zb_and_decoder_reset_queues_locked(dec);
        dec->flushing.store(false, std::memory_order_release);
        return ZB_AND_OK;
    }

    dec->pending_render_idx.store(-1, std::memory_order_release);

    if (dec->codec_error.load(std::memory_order_acquire) != AMEDIA_OK) {
        const ZbAndroidStatus rec_st = zb::android::av::zb_and_decoder_hot_recover_locked(dec);
        dec->flushing.store(false, std::memory_order_release);
        return rec_st;
    }

    const media_status_t flush_st = AMediaCodec_flush(dec->codec);
    zb::android::av::zb_and_decoder_reset_queues_locked(dec);

    media_status_t start_st = AMEDIA_OK;
    if (flush_st == AMEDIA_OK) {
        // Clear flushing BEFORE AMediaCodec_start() while surface_active=false blocks submit_au,
        // so fresh async input buffers delivered immediately on start() are not dropped.
        dec->flushing.store(false, std::memory_order_seq_cst);
        start_st = AMediaCodec_start(dec->codec);
    }

    if (flush_st != AMEDIA_OK || start_st != AMEDIA_OK) {
        dec->flushing.store(true, std::memory_order_seq_cst);
        const media_status_t err_code = (flush_st != AMEDIA_OK) ? flush_st : start_st;
        dec->codec_error.store(static_cast<int32_t>(err_code), std::memory_order_release);
        const ZbAndroidStatus rec_st = zb::android::av::zb_and_decoder_hot_recover_locked(dec);
        dec->flushing.store(false, std::memory_order_release);
        return rec_st;
    }

    dec->surface_active.store(dec->window != nullptr, std::memory_order_release);
    return ZB_AND_OK;
}

void zb_and_decoder_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* dec = static_cast<zb::android::av::ZbAndroidDecoder*>(handle);
    dec->stopping.store(true, std::memory_order_seq_cst);
    dec->surface_active.store(false, std::memory_order_seq_cst);

    {
        std::lock_guard<std::mutex> lock(dec->lifecycle_mu);
        zb::android::av::zb_and_decoder_quiesce_submits_locked(dec);
        if (dec->codec != nullptr) {
            if (dec->configured) {
                AMediaCodec_stop(dec->codec);
                dec->configured = false;
            }
            AMediaCodec_delete(dec->codec);
            dec->codec = nullptr;
        }
        if (dec->window != nullptr) {
            ANativeWindow_release(dec->window);
            dec->window = nullptr;
        }
    }

    delete dec;
}

} // extern "C"

#else // !__ANDROID__

extern "C" {

ZbAndroidStatus zb_and_decoder_create(
    uint8_t codec,
    uint32_t width,
    uint32_t height,
    void* a_native_window,
    void** out_handle
) {
    (void)codec;
    (void)width;
    (void)height;
    (void)a_native_window;
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_AND_ERR_UNSUPPORTED;
}

ZbAndroidStatus zb_and_decoder_submit_au(
    void* handle,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t pts_us,
    uint64_t frame_seq,
    ZbAndroidDecodeMetrics* out_metrics
) {
    (void)handle;
    (void)au_data;
    (void)au_len;
    (void)pts_us;
    (void)frame_seq;
    (void)out_metrics;
    return ZB_AND_ERR_UNSUPPORTED;
}

ZbAndroidStatus zb_and_decoder_flush(void* handle) {
    (void)handle;
    return ZB_AND_ERR_UNSUPPORTED;
}

void zb_and_decoder_destroy(void* handle) {
    (void)handle;
}

} // extern "C"

#endif // __ANDROID__
