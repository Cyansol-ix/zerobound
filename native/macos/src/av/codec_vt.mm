#import <CoreFoundation/CoreFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <ctime>
#include <memory>
#include <mutex>
#include <new>
#include <vector>

#include "zb_native_macos.h"

namespace {

constexpr uint8_t kCodecH264 = 1;
constexpr uint8_t kCodecHevc = 2;
constexpr uint8_t kCodecAv1 = 3;

inline uint64_t monotonic_us() noexcept {
    return static_cast<uint64_t>(clock_gettime_nsec_np(CLOCK_UPTIME_RAW)) / 1000ULL;
}

inline OSType map_pixel_format_to_cv(uint8_t pixel_format) noexcept {
    switch (pixel_format) {
        case 0: // PixelFormat::Bgra8Unorm
            return kCVPixelFormatType_32BGRA;
        case 1: // PixelFormat::Rgba8Unorm
            return kCVPixelFormatType_32RGBA;
        case 2: // PixelFormat::Nv12
            return kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        case 3: // PixelFormat::P010
            return kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        case 4: // PixelFormat::Rgb10A2
            return kCVPixelFormatType_ARGB2101010LEPacked;
        case 5: // PixelFormat::Yuv444
            return kCVPixelFormatType_444YpCbCr8;
        default:
            return kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    }
}

inline void append_start_code(std::vector<uint8_t>& out) {
    static constexpr uint8_t kStartCode[4] = {0x00, 0x00, 0x00, 0x01};
    out.insert(out.end(), kStartCode, kStartCode + 4);
}

inline void append_be32(std::vector<uint8_t>& out, uint32_t v) {
    const uint8_t be[4] = {
        static_cast<uint8_t>((v >> 24) & 0xFF),
        static_cast<uint8_t>((v >> 16) & 0xFF),
        static_cast<uint8_t>((v >> 8) & 0xFF),
        static_cast<uint8_t>(v & 0xFF),
    };
    out.insert(out.end(), be, be + 4);
}

struct EncodeCallContext {
    std::mutex call_mutex;
    std::condition_variable call_cv;
    std::atomic<bool> cancelled{false};
    bool done = false;
    ZbMacStatus status = ZB_MAC_OK;
    uint8_t codec = 0;
    uint64_t seq = 0;
    ZbMacEncodedPacketCallback cb = nullptr;
    void* user_ctx = nullptr;
    std::vector<uint8_t> annexb_buf;
    std::vector<uint8_t> noncontig_scratch;

    EncodeCallContext() {
        annexb_buf.reserve(1024 * 1024);
        noncontig_scratch.reserve(1024 * 1024);
    }
};

constexpr uint32_t kMaxConsecutiveVtResets = 3;

struct ZbVtEncoderState {
    VTCompressionSessionRef session = nullptr;
    ZbMacEncoderConfig config{};
    uint8_t codec = 0;
    uint32_t fps = 60;
    uint32_t bitrate_kbps = 0;
    uint32_t max_bitrate_kbps = 0;
    bool force_next_idr = false;
    uint32_t consecutive_hot_resets = 0;

    std::mutex mutex;
    std::shared_ptr<EncodeCallContext> active_call;
};

ZbMacStatus apply_encoder_bitrate(
    VTCompressionSessionRef session,
    uint32_t bitrate_kbps,
    uint32_t max_bitrate_kbps
);

inline bool is_recoverable_vt_session_error(OSStatus st) noexcept {
    return st == kVTInvalidSessionErr ||
           st == kVTVideoEncoderMalfunctionErr ||
           st == kVTVideoDecoderMalfunctionErr;
}

ZbMacStatus create_configured_vt_encoder_session(
    const ZbMacEncoderConfig& cfg,
    VTCompressionSessionRef* out_session
) {
    if (out_session == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_session = nullptr;

    CMVideoCodecType cm_codec = 0;
    if (cfg.codec == kCodecHevc) {
        cm_codec = kCMVideoCodecType_HEVC;
    } else if (cfg.codec == kCodecH264) {
        cm_codec = kCMVideoCodecType_H264;
    } else if (cfg.codec == kCodecAv1) {
        return ZB_MAC_ERR_UNSUPPORTED;
    } else {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    NSDictionary* encoder_spec = @{
        (__bridge NSString*)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder : @YES,
        (__bridge NSString*)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder : @YES,
    };

    const OSType cv_pix_fmt = map_pixel_format_to_cv(cfg.pixel_format);
    NSDictionary* src_attrs = @{
        (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey : @(cv_pix_fmt),
        (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey : @{},
        (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey : @YES,
    };

    VTCompressionSessionRef session = nullptr;
    const OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        static_cast<int32_t>(cfg.width),
        static_cast<int32_t>(cfg.height),
        cm_codec,
        (__bridge CFDictionaryRef)encoder_spec,
        (__bridge CFDictionaryRef)src_attrs,
        kCFAllocatorDefault,
        nullptr,
        nullptr,
        &session);
    if (st != noErr || session == nullptr) {
        return ZB_MAC_ERR_ENCODER_UNAVAILABLE;
    }

    // Strict low-latency settings: real-time, 0 B-frames, 0 frame delay.
    VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxFrameDelayCount, (__bridge CFNumberRef)@0);
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFNumberRef)@(cfg.fps));
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_AllowTemporalCompression, kCFBooleanTrue);
    // Disable periodic IDR bursts (both frame-count and duration limits); IDR is issued
    // strictly on startup, geometry reset, or explicit force_idr recovery.
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@36000);
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, (__bridge CFNumberRef)@0);

    CFStringRef profile_level = nullptr;
    if (cfg.codec == kCodecH264) {
        profile_level = kVTProfileLevel_H264_High_AutoLevel;
    } else if (cfg.codec == kCodecHevc) {
        profile_level = (cfg.enable_10bit || cfg.pixel_format == 3)
                            ? kVTProfileLevel_HEVC_Main10_AutoLevel
                            : kVTProfileLevel_HEVC_Main_AutoLevel;
    }
    if (profile_level != nullptr) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, profile_level);
    }

    if (apply_encoder_bitrate(session, cfg.bitrate_kbps, cfg.max_bitrate_kbps) != ZB_MAC_OK) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return ZB_MAC_ERR_INTERNAL;
    }

    if (VTCompressionSessionPrepareToEncodeFrames(session) != noErr) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return ZB_MAC_ERR_ENCODER_UNAVAILABLE;
    }

    *out_session = session;
    return ZB_MAC_OK;
}

ZbMacStatus hot_reset_encoder_session_locked(ZbVtEncoderState* st, const ZbMacEncoderConfig& new_cfg) {
    if (st->active_call != nullptr) {
        std::shared_ptr<EncodeCallContext> old_call = std::move(st->active_call);
        {
            std::lock_guard<std::mutex> call_lock(old_call->call_mutex);
            old_call->cancelled.store(true, std::memory_order_release);
            old_call->cb = nullptr;
            old_call->user_ctx = nullptr;
        }
    }
    if (st->session != nullptr) {
        VTCompressionSessionInvalidate(st->session);
        CFRelease(st->session);
        st->session = nullptr;
    }
    VTCompressionSessionRef rebuilt = nullptr;
    const ZbMacStatus rc = create_configured_vt_encoder_session(new_cfg, &rebuilt);
    if (rc != ZB_MAC_OK) {
        return rc;
    }
    st->session = rebuilt;
    st->config = new_cfg;
    st->codec = new_cfg.codec;
    st->fps = new_cfg.fps;
    st->bitrate_kbps = new_cfg.bitrate_kbps;
    st->max_bitrate_kbps = new_cfg.max_bitrate_kbps;
    st->force_next_idr = true;
    return ZB_MAC_OK;
}

ZbMacStatus apply_encoder_bitrate(
    VTCompressionSessionRef session,
    uint32_t bitrate_kbps,
    uint32_t max_bitrate_kbps
) {
    if (session == nullptr || bitrate_kbps == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    const uint64_t avg_bps = static_cast<uint64_t>(bitrate_kbps) * 1000ULL;
    const uint32_t effective_max_kbps =
        (max_bitrate_kbps >= bitrate_kbps) ? max_bitrate_kbps : (bitrate_kbps + bitrate_kbps / 4);
    const uint64_t max_bps = static_cast<uint64_t>(effective_max_kbps) * 1000ULL;
    // 250ms hard rate limit window to suppress Wi-Fi 6 micro-bursts.
    const double max_bytes_per_quarter_sec = static_cast<double>(max_bps) / 8.0 * 0.25;

    NSNumber* avg_num = @(avg_bps);
    OSStatus st = VTSessionSetProperty(
        session, kVTCompressionPropertyKey_AverageBitRate, (__bridge CFNumberRef)avg_num);
    if (st != noErr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    NSArray* limits = @[@(max_bytes_per_quarter_sec), @(0.25)];
    VTSessionSetProperty(
        session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);
    return ZB_MAC_OK;
}

bool convert_sample_buffer_to_annexb(
    CMSampleBufferRef sample_buffer,
    uint8_t codec,
    std::vector<uint8_t>& out_buf,
    std::vector<uint8_t>& noncontig_scratch,
    bool* out_is_idr
) {
    out_buf.clear();
    *out_is_idr = false;

    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
    bool is_sync = true;
    if (attachments != nullptr && CFArrayGetCount(attachments) > 0) {
        auto* dict = static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(attachments, 0));
        CFBooleanRef not_sync = nullptr;
        if (dict != nullptr &&
            CFDictionaryGetValueIfPresent(
                dict, kCMSampleAttachmentKey_NotSync, reinterpret_cast<const void**>(&not_sync))) {
            is_sync = !CFBooleanGetValue(not_sync);
        }
    }
    *out_is_idr = is_sync;

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sample_buffer);
    if (fmt == nullptr) {
        return false;
    }

    int nal_header_len = 4;
    if (codec == kCodecH264) {
        size_t param_count = 0;
        OSStatus st = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            fmt, 0, nullptr, nullptr, &param_count, &nal_header_len);
        if (st != noErr) {
            return false;
        }
        if (is_sync) {
            for (size_t i = 0; i < param_count; ++i) {
                const uint8_t* param_ptr = nullptr;
                size_t param_size = 0;
                if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt, i, &param_ptr, &param_size, nullptr, nullptr) == noErr &&
                    param_ptr != nullptr && param_size > 0) {
                    append_start_code(out_buf);
                    out_buf.insert(out_buf.end(), param_ptr, param_ptr + param_size);
                }
            }
        }
    } else if (codec == kCodecHevc) {
        size_t param_count = 0;
        OSStatus st = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            fmt, 0, nullptr, nullptr, &param_count, &nal_header_len);
        if (st != noErr) {
            return false;
        }
        if (is_sync) {
            for (size_t i = 0; i < param_count; ++i) {
                const uint8_t* param_ptr = nullptr;
                size_t param_size = 0;
                if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        fmt, i, &param_ptr, &param_size, nullptr, nullptr) == noErr &&
                    param_ptr != nullptr && param_size > 0) {
                    append_start_code(out_buf);
                    out_buf.insert(out_buf.end(), param_ptr, param_ptr + param_size);
                }
            }
        }
    } else {
        return false;
    }

    if (nal_header_len <= 0 || nal_header_len > 4) {
        return false;
    }

    CMBlockBufferRef block_buf = CMSampleBufferGetDataBuffer(sample_buffer);
    if (block_buf == nullptr) {
        return false;
    }

    const size_t total_len = CMBlockBufferGetDataLength(block_buf);
    if (total_len == 0) {
        return true;
    }

    char* data_ptr = nullptr;
    size_t length_at_offset = 0;
    size_t total_len_out = 0;
    const uint8_t* src = nullptr;
    OSStatus ptr_status = CMBlockBufferGetDataPointer(
        block_buf, 0, &length_at_offset, &total_len_out, &data_ptr);
    if (ptr_status == noErr && length_at_offset == total_len && data_ptr != nullptr) {
        src = reinterpret_cast<const uint8_t*>(data_ptr);
    } else {
        if (noncontig_scratch.size() < total_len) {
            noncontig_scratch.resize(total_len);
        }
        if (CMBlockBufferCopyDataBytes(block_buf, 0, total_len, noncontig_scratch.data()) !=
            kCMBlockBufferNoErr) {
            return false;
        }
        src = noncontig_scratch.data();
    }

    size_t offset = 0;
    const size_t hdr_len = static_cast<size_t>(nal_header_len);
    while (offset + hdr_len <= total_len) {
        uint32_t nal_len = 0;
        for (size_t b = 0; b < hdr_len; ++b) {
            nal_len = (nal_len << 8) | static_cast<uint32_t>(src[offset + b]);
        }
        offset += hdr_len;
        if (nal_len == 0 || offset + nal_len > total_len) {
            break;
        }
        append_start_code(out_buf);
        out_buf.insert(out_buf.end(), src + offset, src + offset + nal_len);
        offset += nal_len;
    }

    return !out_buf.empty();
}

struct ZbVtDecoderState {
    uint8_t codec = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    CMVideoFormatDescriptionRef format_desc = nullptr;
    VTDecompressionSessionRef session = nullptr;
    uint32_t consecutive_resets = 0;

    std::mutex mutex;
    std::vector<uint8_t> vps;
    std::vector<uint8_t> sps;
    std::vector<uint8_t> pps;
    std::vector<uint8_t> avcc_buf;
};

void destroy_decoder_session(ZbVtDecoderState* st) {
    if (st->session != nullptr) {
        VTDecompressionSessionWaitForAsynchronousFrames(st->session);
        VTDecompressionSessionInvalidate(st->session);
        CFRelease(st->session);
        st->session = nullptr;
    }
    if (st->format_desc != nullptr) {
        CFRelease(st->format_desc);
        st->format_desc = nullptr;
    }
}

bool find_next_start_code(
    const uint8_t* data,
    size_t len,
    size_t from,
    size_t* out_sc_pos,
    size_t* out_nal_pos
) {
    for (size_t i = from; i + 2 < len; ++i) {
        if (data[i] == 0x00 && data[i + 1] == 0x00) {
            if (data[i + 2] == 0x01) {
                *out_sc_pos = i;
                *out_nal_pos = i + 3;
                return true;
            }
            if (i + 3 < len && data[i + 2] == 0x00 && data[i + 3] == 0x01) {
                *out_sc_pos = i;
                *out_nal_pos = i + 4;
                return true;
            }
        }
    }
    return false;
}

bool update_param_set(std::vector<uint8_t>& dst, const uint8_t* ptr, size_t len) {
    if (dst.size() == len && std::memcmp(dst.data(), ptr, len) == 0) {
        return false;
    }
    dst.assign(ptr, ptr + len);
    return true;
}

ZbMacStatus ensure_decoder_session(ZbVtDecoderState* st, bool params_changed) {
    if (!params_changed && st->session != nullptr) {
        return ZB_MAC_OK;
    }

    CMVideoFormatDescriptionRef new_fmt = nullptr;
    OSStatus fmt_status = noErr;

    if (st->codec == kCodecH264) {
        if (st->sps.empty() || st->pps.empty()) {
            return (st->session != nullptr) ? ZB_MAC_OK : ZB_MAC_ERR_DECODER_UNAVAILABLE;
        }
        const uint8_t* ptrs[2] = {st->sps.data(), st->pps.data()};
        const size_t sizes[2] = {st->sps.size(), st->pps.size()};
        fmt_status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
            kCFAllocatorDefault, 2, ptrs, sizes, 4, &new_fmt);
    } else if (st->codec == kCodecHevc) {
        if (st->vps.empty() || st->sps.empty() || st->pps.empty()) {
            return (st->session != nullptr) ? ZB_MAC_OK : ZB_MAC_ERR_DECODER_UNAVAILABLE;
        }
        const uint8_t* ptrs[3] = {st->vps.data(), st->sps.data(), st->pps.data()};
        const size_t sizes[3] = {st->vps.size(), st->sps.size(), st->pps.size()};
        fmt_status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault, 3, ptrs, sizes, 4, nullptr, &new_fmt);
    } else if (st->codec == kCodecAv1) {
        if (st->width == 0 || st->height == 0) {
            return ZB_MAC_ERR_INVALID_ARG;
        }
        if (st->session != nullptr && !params_changed) {
            return ZB_MAC_OK;
        }
        NSDictionary* av1_ext = nil;
        if (!st->sps.empty()) {
            // st->sps holds the raw AV1 Sequence Header OBU used to construct av1C.
            std::vector<uint8_t> av1c;
            av1c.reserve(4 + st->sps.size());
            av1c.push_back(0x81); // marker=1, version=1
            av1c.push_back(0x0C); // seq_profile=0 (Main), seq_level_idx_0=12 (5.0)
            av1c.push_back(0x0C); // tier=0, high_bitdepth=0, monochrome=0, subsampling=4:2:0
            av1c.push_back(0x00);
            av1c.insert(av1c.end(), st->sps.begin(), st->sps.end());
            NSData* av1c_data = [NSData dataWithBytes:av1c.data() length:av1c.size()];
            av1_ext = @{
                (__bridge NSString*)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms : @{
                    @"av1C" : av1c_data,
                },
            };
        }
        fmt_status = CMVideoFormatDescriptionCreate(
            kCFAllocatorDefault,
            kCMVideoCodecType_AV1,
            static_cast<int32_t>(st->width),
            static_cast<int32_t>(st->height),
            (__bridge CFDictionaryRef)av1_ext,
            &new_fmt);
    } else {
        return ZB_MAC_ERR_UNSUPPORTED;
    }

    if (fmt_status != noErr || new_fmt == nullptr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    if (st->session != nullptr &&
        VTDecompressionSessionCanAcceptFormatDescription(st->session, new_fmt)) {
        if (st->format_desc != nullptr) {
            CFRelease(st->format_desc);
        }
        st->format_desc = new_fmt;
        return ZB_MAC_OK;
    }

    destroy_decoder_session(st);
    st->format_desc = new_fmt;

    NSDictionary* req_hw_spec = @{
        (__bridge NSString*)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder : @YES,
        (__bridge NSString*)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder : @YES,
    };
    NSDictionary* enable_hw_spec = @{
        (__bridge NSString*)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder : @YES,
    };
    NSDictionary* dst_attrs = @{
        (__bridge NSString*)kCVPixelBufferPixelFormatTypeKey : @[
            @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
            @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
            @(kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange),
            @(kCVPixelFormatType_420YpCbCr10BiPlanarFullRange),
        ],
        (__bridge NSString*)kCVPixelBufferIOSurfacePropertiesKey : @{},
        (__bridge NSString*)kCVPixelBufferMetalCompatibilityKey : @YES,
    };

    VTDecompressionSessionRef new_session = nullptr;
    OSStatus create_status = VTDecompressionSessionCreate(
        kCFAllocatorDefault,
        st->format_desc,
        (__bridge CFDictionaryRef)req_hw_spec,
        (__bridge CFDictionaryRef)dst_attrs,
        nullptr,
        &new_session);
    if (create_status != noErr || new_session == nullptr) {
        create_status = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            st->format_desc,
            (__bridge CFDictionaryRef)enable_hw_spec,
            (__bridge CFDictionaryRef)dst_attrs,
            nullptr,
            &new_session);
    }
    if (create_status != noErr || new_session == nullptr) {
        CFRelease(st->format_desc);
        st->format_desc = nullptr;
        return ZB_MAC_ERR_DECODER_UNAVAILABLE;
    }

    VTSessionSetProperty(new_session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(
        new_session, kVTDecompressionPropertyKey_MaximizePowerEfficiency, kCFBooleanFalse);
    st->session = new_session;
    return ZB_MAC_OK;
}

} // namespace

extern "C" {

ZbMacStatus zb_mac_vt_encoder_create(const ZbMacEncoderConfig* config, void** out_handle) {
    if (config == nullptr || out_handle == nullptr || config->width == 0 ||
        config->height == 0 || config->fps == 0 || config->bitrate_kbps == 0 ||
        config->zero_reorder_delay == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    @autoreleasepool {
        VTCompressionSessionRef session = nullptr;
        const ZbMacStatus rc = create_configured_vt_encoder_session(*config, &session);
        if (rc != ZB_MAC_OK) {
            return rc;
        }

        auto* state = new (std::nothrow) ZbVtEncoderState();
        if (state == nullptr) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            return ZB_MAC_ERR_OUT_OF_MEMORY;
        }
        state->session = session;
        state->config = *config;
        state->codec = config->codec;
        state->fps = config->fps;
        state->bitrate_kbps = config->bitrate_kbps;
        state->max_bitrate_kbps = config->max_bitrate_kbps;
        state->force_next_idr = true;
        state->active_call = std::make_shared<EncodeCallContext>();

        *out_handle = static_cast<void*>(state);
        return ZB_MAC_OK;
    }
}

ZbMacStatus zb_mac_vt_encoder_encode(
    void* handle,
    const ZbMacCapturedFrame* frame,
    bool force_idr,
    ZbMacEncodedPacketCallback cb,
    void* user_ctx
) {
    if (handle == nullptr || frame == nullptr || frame->cv_pixel_buffer == nullptr ||
        cb == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    auto* st = static_cast<ZbVtEncoderState*>(handle);
    std::unique_lock<std::mutex> lock(st->mutex);

    @autoreleasepool {
        // Detect live geometry or HDR/pixel-format changes and hot-reset cleanly with forced IDR.
        const bool frame_changed =
            (frame->width > 0 && frame->height > 0 &&
             (frame->width != st->config.width || frame->height != st->config.height)) ||
            (st->config.codec == kCodecHevc && (frame->is_hdr != 0) != (st->config.enable_10bit != 0));
        if (st->session == nullptr || frame_changed) {
            ZbMacEncoderConfig next_cfg = st->config;
            if (frame->width > 0 && frame->height > 0) {
                next_cfg.width = frame->width;
                next_cfg.height = frame->height;
            }
            if (st->config.codec == kCodecHevc) {
                next_cfg.enable_10bit = frame->is_hdr ? 1u : 0u;
                next_cfg.pixel_format = frame->is_hdr ? 3u : 2u;
            }
            const ZbMacStatus hr_rc = hot_reset_encoder_session_locked(st, next_cfg);
            if (hr_rc != ZB_MAC_OK) {
                return hr_rc;
            }
        }

        const bool effective_force_idr = force_idr || st->force_next_idr;

        for (uint32_t attempt = 0; attempt < 2; ++attempt) {
            if (st->session == nullptr) {
                return ZB_MAC_ERR_ENCODER_UNAVAILABLE;
            }
            if (st->active_call == nullptr) {
                st->active_call = std::make_shared<EncodeCallContext>();
            }
            std::shared_ptr<EncodeCallContext> call = st->active_call;
            {
                std::lock_guard<std::mutex> call_lock(call->call_mutex);
                call->cancelled.store(false, std::memory_order_release);
                call->done = false;
                call->status = ZB_MAC_OK;
                call->codec = st->codec;
                call->seq = frame->frame_seq;
                call->cb = cb;
                call->user_ctx = user_ctx;
            }

            VTCompressionSessionRef session_ref = st->session;
            CFRetain(session_ref);
            const uint32_t cur_fps = st->fps;

            auto* pixel_buffer = static_cast<CVPixelBufferRef>(frame->cv_pixel_buffer);
            const CMTime pts =
                CMTimeMake(static_cast<int64_t>(frame->frame_seq), static_cast<int32_t>(cur_fps));
            const CMTime dur = CMTimeMake(1, static_cast<int32_t>(cur_fps));
            const bool want_idr = effective_force_idr || (attempt > 0);
            NSDictionary* frame_props =
                want_idr ? @{(__bridge NSString*)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES} : nil;

            // Release st->mutex during VT encode & wait so concurrent bitrate updates never
            // stall behind frame encoding on 120Hz ProMotion pipelines.
            lock.unlock();

            VTEncodeInfoFlags info_flags = 0;
            const OSStatus enc_status = VTCompressionSessionEncodeFrameWithOutputHandler(
                session_ref,
                pixel_buffer,
                pts,
                dur,
                (__bridge CFDictionaryRef)frame_props,
                &info_flags,
                ^(OSStatus status, VTEncodeInfoFlags out_flags, CMSampleBufferRef sample_buffer) {
                    if (call->cancelled.load(std::memory_order_acquire)) {
                        return;
                    }
                    std::lock_guard<std::mutex> call_lock(call->call_mutex);
                    if (call->cancelled.load(std::memory_order_acquire)) {
                        return;
                    }

                    if (status != noErr || sample_buffer == nullptr ||
                        (out_flags & kVTEncodeInfo_FrameDropped) != 0) {
                        call->status = is_recoverable_vt_session_error(status)
                                           ? ZB_MAC_ERR_ENCODER_UNAVAILABLE
                                           : ZB_MAC_ERR_INTERNAL;
                        call->done = true;
                        call->call_cv.notify_one();
                        return;
                    }

                    bool is_idr = false;
                    if (!convert_sample_buffer_to_annexb(
                            sample_buffer,
                            call->codec,
                            call->annexb_buf,
                            call->noncontig_scratch,
                            &is_idr)) {
                        call->status = ZB_MAC_ERR_INTERNAL;
                        call->done = true;
                        call->call_cv.notify_one();
                        return;
                    }

                    const uint64_t done_us = monotonic_us();
                    if (call->cb != nullptr) {
                        call->cb(call->user_ctx,
                                 call->seq,
                                 is_idr,
                                 call->annexb_buf.data(),
                                 call->annexb_buf.size(),
                                 done_us);
                    }
                    call->done = true;
                    call->call_cv.notify_one();
                });

            if (enc_status != noErr) {
                CFRelease(session_ref);
                {
                    std::lock_guard<std::mutex> call_lock(call->call_mutex);
                    call->cancelled.store(true, std::memory_order_release);
                    call->cb = nullptr;
                    call->user_ctx = nullptr;
                }
                lock.lock();
                if (attempt == 0 && is_recoverable_vt_session_error(enc_status) &&
                    st->consecutive_hot_resets < kMaxConsecutiveVtResets) {
                    ++st->consecutive_hot_resets;
                    if (hot_reset_encoder_session_locked(st, st->config) == ZB_MAC_OK) {
                        continue;
                    }
                }
                return is_recoverable_vt_session_error(enc_status)
                           ? ZB_MAC_ERR_ENCODER_UNAVAILABLE
                           : ZB_MAC_ERR_INTERNAL;
            }

            std::unique_lock<std::mutex> call_lock(call->call_mutex);
            const bool finished = call->call_cv.wait_for(
                call_lock, std::chrono::seconds(2), [&call]() { return call->done; });
            if (!finished) {
                call->cancelled.store(true, std::memory_order_release);
                call->cb = nullptr;
                call->user_ctx = nullptr;
                call_lock.unlock();
                CFRelease(session_ref);
                lock.lock();
                st->active_call.reset();
                return ZB_MAC_ERR_TIMEOUT;
            }
            call->cb = nullptr;
            call->user_ctx = nullptr;
            const ZbMacStatus result = call->status;
            call_lock.unlock();
            CFRelease(session_ref);

            lock.lock();
            if (result == ZB_MAC_ERR_ENCODER_UNAVAILABLE && attempt == 0 &&
                st->consecutive_hot_resets < kMaxConsecutiveVtResets) {
                ++st->consecutive_hot_resets;
                if (hot_reset_encoder_session_locked(st, st->config) == ZB_MAC_OK) {
                    continue;
                }
            }
            if (result == ZB_MAC_OK) {
                st->force_next_idr = false;
                st->consecutive_hot_resets = 0;
            }
            return result;
        }
        return ZB_MAC_ERR_ENCODER_UNAVAILABLE;
    }
}

ZbMacStatus zb_mac_vt_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps) {
    if (handle == nullptr || bitrate_kbps == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    auto* st = static_cast<ZbVtEncoderState*>(handle);
    std::lock_guard<std::mutex> lock(st->mutex);
    if (st->session == nullptr) {
        return ZB_MAC_ERR_ENCODER_UNAVAILABLE;
    }
    @autoreleasepool {
        st->bitrate_kbps = bitrate_kbps;
        const uint32_t max_kbps = bitrate_kbps + bitrate_kbps / 4;
        st->max_bitrate_kbps = max_kbps;
        return apply_encoder_bitrate(st->session, bitrate_kbps, max_kbps);
    }
}

void zb_mac_vt_encoder_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* st = static_cast<ZbVtEncoderState*>(handle);
    {
        std::lock_guard<std::mutex> lock(st->mutex);
        if (st->active_call != nullptr) {
            std::shared_ptr<EncodeCallContext> old_call = std::move(st->active_call);
            {
                std::lock_guard<std::mutex> call_lock(old_call->call_mutex);
                old_call->cancelled.store(true, std::memory_order_release);
                old_call->cb = nullptr;
                old_call->user_ctx = nullptr;
            }
        }
        if (st->session != nullptr) {
            VTCompressionSessionInvalidate(st->session);
            CFRelease(st->session);
            st->session = nullptr;
        }
    }
    delete st;
}

ZbMacStatus zb_mac_vt_decoder_create(uint8_t codec, uint32_t width, uint32_t height, void** out_handle) {
    if (out_handle == nullptr || width == 0 || height == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    CMVideoCodecType cm_codec = 0;
    if (codec == kCodecHevc) {
        cm_codec = kCMVideoCodecType_HEVC;
    } else if (codec == kCodecH264) {
        cm_codec = kCMVideoCodecType_H264;
    } else if (codec == kCodecAv1) {
        cm_codec = kCMVideoCodecType_AV1;
    } else {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    if (!VTIsHardwareDecodeSupported(cm_codec)) {
        return ZB_MAC_ERR_DECODER_UNAVAILABLE;
    }

    auto* state = new (std::nothrow) ZbVtDecoderState();
    if (state == nullptr) {
        return ZB_MAC_ERR_OUT_OF_MEMORY;
    }
    state->codec = codec;
    state->width = width;
    state->height = height;
    state->avcc_buf.reserve(1024 * 1024);

    *out_handle = static_cast<void*>(state);
    return ZB_MAC_OK;
}

ZbMacStatus zb_mac_vt_decoder_decode(
    void* handle,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t frame_seq,
    void** out_cv_pixel_buffer
) {
    if (handle == nullptr || au_data == nullptr || au_len == 0 || out_cv_pixel_buffer == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_cv_pixel_buffer = nullptr;

    auto* st = static_cast<ZbVtDecoderState*>(handle);
    std::lock_guard<std::mutex> lock(st->mutex);

    st->avcc_buf.clear();
    bool params_changed = false;

    if (st->codec == kCodecAv1) {
        // AV1 streams arrive as OBU sequences (not Annex-B start-code NALUs).
        // Detect leading Sequence Header OBU (obu_type == 1) to refresh av1C when present.
        if (au_len >= 2) {
            const uint8_t obu_type = (au_data[0] >> 3) & 0x0Fu;
            if (obu_type == 1u) {
                const size_t seq_cap = std::min<size_t>(au_len, 64u);
                params_changed |= update_param_set(st->sps, au_data, seq_cap);
            }
        }
        st->avcc_buf.assign(au_data, au_data + au_len);
    } else {
        size_t sc_pos = 0;
        size_t nal_pos = 0;
        if (!find_next_start_code(au_data, au_len, 0, &sc_pos, &nal_pos)) {
            return ZB_MAC_ERR_INVALID_ARG;
        }

        while (nal_pos < au_len) {
            size_t next_sc = au_len;
            size_t next_nal = au_len;
            const bool has_next = find_next_start_code(au_data, au_len, nal_pos, &next_sc, &next_nal);
            size_t nal_end = has_next ? next_sc : au_len;
            while (nal_end > nal_pos && au_data[nal_end - 1] == 0x00) {
                // Trim trailing emulation/padding zero bytes before next start code.
                if (has_next) {
                    --nal_end;
                } else {
                    break;
                }
            }
            const size_t nal_len = nal_end - nal_pos;
            const uint8_t* nal_ptr = au_data + nal_pos;

            if (nal_len > 0) {
                if (st->codec == kCodecH264) {
                    const uint8_t nal_type = nal_ptr[0] & 0x1F;
                    if (nal_type == 7) {
                        params_changed |= update_param_set(st->sps, nal_ptr, nal_len);
                    } else if (nal_type == 8) {
                        params_changed |= update_param_set(st->pps, nal_ptr, nal_len);
                    } else if (nal_type != 9) {
                        append_be32(st->avcc_buf, static_cast<uint32_t>(nal_len));
                        st->avcc_buf.insert(st->avcc_buf.end(), nal_ptr, nal_ptr + nal_len);
                    }
                } else if (st->codec == kCodecHevc) {
                    const uint8_t nal_type = (nal_ptr[0] >> 1) & 0x3F;
                    if (nal_type == 32) {
                        params_changed |= update_param_set(st->vps, nal_ptr, nal_len);
                    } else if (nal_type == 33) {
                        params_changed |= update_param_set(st->sps, nal_ptr, nal_len);
                    } else if (nal_type == 34) {
                        params_changed |= update_param_set(st->pps, nal_ptr, nal_len);
                    } else if (nal_type != 35) {
                        append_be32(st->avcc_buf, static_cast<uint32_t>(nal_len));
                        st->avcc_buf.insert(st->avcc_buf.end(), nal_ptr, nal_ptr + nal_len);
                    }
                }
            }

            if (!has_next) {
                break;
            }
            nal_pos = next_nal;
        }
    }

    @autoreleasepool {
        const ZbMacStatus sess_status = ensure_decoder_session(st, params_changed);
        if (sess_status != ZB_MAC_OK) {
            return sess_status;
        }
        if (st->avcc_buf.empty()) {
            return ZB_MAC_OK;
        }

        CMBlockBufferRef block_buf = nullptr;
        OSStatus status = CMBlockBufferCreateWithMemoryBlock(
            kCFAllocatorDefault,
            st->avcc_buf.data(),
            st->avcc_buf.size(),
            kCFAllocatorNull,
            nullptr,
            0,
            st->avcc_buf.size(),
            0,
            &block_buf);
        if (status != kCMBlockBufferNoErr || block_buf == nullptr) {
            return ZB_MAC_ERR_INTERNAL;
        }

        const size_t sample_size = st->avcc_buf.size();
        CMSampleBufferRef sample_buf = nullptr;
        CMSampleTimingInfo timing{};
        timing.duration = kCMTimeInvalid;
        timing.presentationTimeStamp = CMTimeMake(static_cast<int64_t>(frame_seq), 1000);
        timing.decodeTimeStamp = kCMTimeInvalid;

        status = CMSampleBufferCreateReady(
            kCFAllocatorDefault,
            block_buf,
            st->format_desc,
            1,
            1,
            &timing,
            1,
            &sample_size,
            &sample_buf);
        CFRelease(block_buf);
        if (status != noErr || sample_buf == nullptr) {
            return ZB_MAC_ERR_INTERNAL;
        }

        __block CVPixelBufferRef decoded_pb = nullptr;
        __block OSStatus decode_cb_status = noErr;
        VTDecodeInfoFlags out_flags = 0;

        for (uint32_t attempt = 0; attempt < 2; ++attempt) {
            decoded_pb = nullptr;
            decode_cb_status = noErr;
            out_flags = 0;

            // DecodeFlags = 0 (no async, no temporal reordering) ensures immediate synchronous output.
            status = VTDecompressionSessionDecodeFrameWithOutputHandler(
                st->session,
                sample_buf,
                0,
                &out_flags,
                ^(OSStatus cb_status,
                  VTDecodeInfoFlags info_flags,
                  CVImageBufferRef image_buffer,
                  CMTime presentation_pts,
                  CMTime presentation_dur) {
                    (void)info_flags;
                    (void)presentation_pts;
                    (void)presentation_dur;
                    decode_cb_status = cb_status;
                    if (cb_status == noErr && image_buffer != nullptr) {
                        CFRetain(image_buffer);
                        decoded_pb = static_cast<CVPixelBufferRef>(image_buffer);
                    }
                });

            if (status == noErr && decode_cb_status == noErr) {
                st->consecutive_resets = 0;
                break;
            }
            if (decoded_pb != nullptr) {
                CFRelease(decoded_pb);
                decoded_pb = nullptr;
            }

            const OSStatus err_code = (status != noErr) ? status : decode_cb_status;
            if (attempt == 0 && is_recoverable_vt_session_error(err_code) &&
                st->consecutive_resets < kMaxConsecutiveVtResets) {
                ++st->consecutive_resets;
                destroy_decoder_session(st);
                if (ensure_decoder_session(st, true) == ZB_MAC_OK) {
                    continue;
                }
            }
            CFRelease(sample_buf);
            return is_recoverable_vt_session_error(err_code)
                       ? ZB_MAC_ERR_DECODER_UNAVAILABLE
                       : ZB_MAC_ERR_INTERNAL;
        }
        CFRelease(sample_buf);

        *out_cv_pixel_buffer = static_cast<void*>(decoded_pb);
        return ZB_MAC_OK;
    }
}

void zb_mac_vt_decoder_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* st = static_cast<ZbVtDecoderState*>(handle);
    {
        std::lock_guard<std::mutex> lock(st->mutex);
        destroy_decoder_session(st);
    }
    delete st;
}

} // extern "C"
