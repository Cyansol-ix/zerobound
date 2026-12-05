#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <dispatch/dispatch.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <ctime>
#include <mutex>
#include <new>
#include <vector>

#include "zb_native_macos.h"

namespace {

inline uint64_t monotonic_us() noexcept {
    return static_cast<uint64_t>(clock_gettime_nsec_np(CLOCK_UPTIME_RAW)) / 1000ULL;
}

inline uint8_t map_cv_pixel_format(OSType fmt) noexcept {
    switch (fmt) {
        case kCVPixelFormatType_32BGRA:
            return 0; // PixelFormat::Bgra8Unorm
        case kCVPixelFormatType_32RGBA:
            return 1; // PixelFormat::Rgba8Unorm
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
            return 2; // PixelFormat::Nv12
        case kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr10BiPlanarFullRange:
            return 3; // PixelFormat::P010
        case kCVPixelFormatType_ARGB2101010LEPacked:
            return 4; // PixelFormat::Rgb10A2
        case kCVPixelFormatType_444YpCbCr8:
        case kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_444YpCbCr8BiPlanarFullRange:
            return 5; // PixelFormat::Yuv444
        default:
            return 2; // PixelFormat::Nv12
    }
}

inline uint8_t detect_color_space(CVPixelBufferRef pixel_buffer, OSType fmt) noexcept {
    CFTypeRef transfer = CVBufferCopyAttachment(
        pixel_buffer, kCVImageBufferTransferFunctionKey, nullptr);
    bool is_pq = false;
    if (transfer != nullptr) {
        if (CFGetTypeID(transfer) == CFStringGetTypeID()) {
            CFStringRef str = static_cast<CFStringRef>(transfer);
            if (CFStringCompare(str, kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ, 0) ==
                kCFCompareEqualTo) {
                is_pq = true;
            }
        }
        CFRelease(transfer);
    }
    if (is_pq) {
        return 2; // ColorSpace::Bt2020Pq
    }
    if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
        fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
        fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        return 1; // ColorSpace::Bt709Full
    }
    return 0; // ColorSpace::Bt709Limited
}

struct ZbSckCaptureState {
    SCStream* stream = nil;
    id delegate = nil;
    dispatch_queue_t video_queue = nullptr;
    dispatch_queue_t audio_queue = nullptr;

    ZbMacAudioPcmCallback audio_cb = nullptr;
    void* audio_ctx = nullptr;
    // Pre-allocated scratch buffer for planar-to-interleaved audio conversion (zero hot-path heap alloc).
    std::vector<float> audio_interleave_scratch;

    std::mutex mutex;
    std::condition_variable cv;
    bool has_pending = false;
    bool stopped = false;
    bool stream_lost = false;
    ZbMacCapturedFrame pending_frame{};
    std::atomic<uint64_t> frame_seq{0};
};

} // namespace

@interface ZbSckStreamDelegate : NSObject <SCStreamDelegate, SCStreamOutput>
@property(nonatomic, assign) ZbSckCaptureState* state;
@end

@implementation ZbSckStreamDelegate

- (void)stream:(SCStream*)stream didStopWithError:(NSError*)error {
    (void)stream;
    (void)error;
    ZbSckCaptureState* st = self.state;
    if (st == nullptr) {
        return;
    }
    {
        std::lock_guard<std::mutex> lock(st->mutex);
        st->stream_lost = true;
    }
    st->cv.notify_all();
}

- (void)stream:(SCStream*)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    ZbSckCaptureState* st = self.state;
    if (st == nullptr || sampleBuffer == nullptr || !CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }

    if (type == SCStreamOutputTypeScreen) {
        const uint64_t start_us = monotonic_us();

        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        NSDictionary* info = nil;
        if (attachments != nullptr && CFArrayGetCount(attachments) > 0) {
            info = (__bridge NSDictionary*)CFArrayGetValueAtIndex(attachments, 0);
        }

        if (info != nil) {
            NSNumber* status_num = info[SCStreamFrameInfoStatus];
            if (status_num != nil) {
                const NSInteger status = [status_num integerValue];
                if (status == SCFrameStatusStopped) {
                    {
                        std::lock_guard<std::mutex> lock(st->mutex);
                        st->stream_lost = true;
                    }
                    st->cv.notify_all();
                    return;
                }
                if (status != SCFrameStatusComplete && status != SCFrameStatusStarted) {
                    // Idle/blank/suspended frames are skipped to trigger 0fps idle without encoding.
                    return;
                }
            }
        }

        CVPixelBufferRef pixel_buffer = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (pixel_buffer == nullptr) {
            return;
        }
        IOSurfaceRef io_surface = CVPixelBufferGetIOSurface(pixel_buffer);
        if (io_surface == nullptr) {
            return;
        }

        // Zero-copy: retain CVPixelBufferRef directly without CVPixelBufferLockBaseAddress.
        CFRetain(pixel_buffer);

        const OSType cv_fmt = CVPixelBufferGetPixelFormatType(pixel_buffer);
        const uint8_t zb_fmt = map_cv_pixel_format(cv_fmt);
        const uint8_t color_space = detect_color_space(pixel_buffer, cv_fmt);

        ZbMacCapturedFrame frame{};
        frame.cv_pixel_buffer = static_cast<void*>(pixel_buffer);
        frame.io_surface = static_cast<void*>(io_surface);
        frame.width = static_cast<uint32_t>(CVPixelBufferGetWidth(pixel_buffer));
        frame.height = static_cast<uint32_t>(CVPixelBufferGetHeight(pixel_buffer));
        frame.pixel_format = zb_fmt;
        frame.color_space = color_space;
        frame.is_hdr = (color_space == 2) ? 1 : 0;
        frame.cursor_included = 0;
        frame.capture_start_us = start_us;
        frame.frame_seq = st->frame_seq.fetch_add(1, std::memory_order_relaxed) + 1;
        frame.dirty_rect_count = 0;

        if (info != nil) {
            NSArray* dirty_rects = info[SCStreamFrameInfoDirtyRects];
            if ([dirty_rects isKindOfClass:[NSArray class]]) {
                uint32_t count = 0;
                for (id elem in dirty_rects) {
                    if (count >= 8) {
                        break;
                    }
                    CGRect r = CGRectZero;
                    bool parsed = false;
                    if ([elem isKindOfClass:[NSDictionary class]]) {
                        parsed = CGRectMakeWithDictionaryRepresentation(
                            (__bridge CFDictionaryRef)elem, &r);
                    } else if ([elem isKindOfClass:[NSValue class]]) {
                        [static_cast<NSValue*>(elem) getValue:&r size:sizeof(r)];
                        parsed = true;
                    }
                    if (parsed) {
                        frame.dirty_rects[count].x = static_cast<int32_t>(r.origin.x);
                        frame.dirty_rects[count].y = static_cast<int32_t>(r.origin.y);
                        frame.dirty_rects[count].width = static_cast<int32_t>(r.size.width);
                        frame.dirty_rects[count].height = static_cast<int32_t>(r.size.height);
                        ++count;
                    }
                }
                frame.dirty_rect_count = count;
            }
        }

        frame.capture_done_us = monotonic_us();

        {
            std::lock_guard<std::mutex> lock(st->mutex);
            if (st->stopped) {
                CFRelease(pixel_buffer);
                return;
            }
            if (st->has_pending && st->pending_frame.cv_pixel_buffer != nullptr) {
                // Depth <= 1: drop stale unconsumed frame immediately.
                CFRelease(static_cast<CVPixelBufferRef>(st->pending_frame.cv_pixel_buffer));
                st->pending_frame.cv_pixel_buffer = nullptr;
            }
            st->pending_frame = frame;
            st->has_pending = true;
        }
        st->cv.notify_one();
    } else if (type == SCStreamOutputTypeAudio) {
        if (st->audio_cb == nullptr) {
            return;
        }
        const CMItemCount num_samples = CMSampleBufferGetNumSamples(sampleBuffer);
        if (num_samples <= 0) {
            return;
        }

        CMFormatDescriptionRef fmt_desc = CMSampleBufferGetFormatDescription(sampleBuffer);
        const AudioStreamBasicDescription* asbd =
            fmt_desc != nullptr ? CMAudioFormatDescriptionGetStreamBasicDescription(fmt_desc)
                                : nullptr;
        if (asbd == nullptr || asbd->mFormatID != kAudioFormatLinearPCM ||
            (asbd->mFormatFlags & kAudioFormatFlagIsFloat) == 0) {
            return;
        }

        size_t abl_size = 0;
        OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer, &abl_size, nullptr, 0, nullptr, nullptr, 0, nullptr);
        if (status != noErr || abl_size == 0 || abl_size > 256) {
            return;
        }

        alignas(AudioBufferList) uint8_t abl_storage[256];
        auto* abl = reinterpret_cast<AudioBufferList*>(abl_storage);
        CMBlockBufferRef block_buffer = nullptr;
        status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sampleBuffer,
            nullptr,
            abl,
            abl_size,
            kCFAllocatorDefault,
            kCFAllocatorDefault,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &block_buffer);
        if (status != noErr) {
            if (block_buffer != nullptr) {
                CFRelease(block_buffer);
            }
            return;
        }

        const uint64_t ts_us = monotonic_us();
        const size_t frames = static_cast<size_t>(num_samples);

        if (abl->mNumberBuffers == 1 && abl->mBuffers[0].mNumberChannels == 2 &&
            abl->mBuffers[0].mData != nullptr &&
            abl->mBuffers[0].mDataByteSize >= frames * 2 * sizeof(float)) {
            st->audio_cb(st->audio_ctx,
                         static_cast<const float*>(abl->mBuffers[0].mData),
                         frames,
                         ts_us);
        } else if (abl->mNumberBuffers >= 2 && abl->mBuffers[0].mData != nullptr &&
                   abl->mBuffers[1].mData != nullptr &&
                   abl->mBuffers[0].mDataByteSize >= frames * sizeof(float) &&
                   abl->mBuffers[1].mDataByteSize >= frames * sizeof(float)) {
            const size_t max_chunk_frames = st->audio_interleave_scratch.size() / 2;
            if (max_chunk_frames > 0) {
                const float* ch0 = static_cast<const float*>(abl->mBuffers[0].mData);
                const float* ch1 = static_cast<const float*>(abl->mBuffers[1].mData);
                float* dst = st->audio_interleave_scratch.data();
                size_t offset = 0;
                while (offset < frames) {
                    const size_t chunk = (frames - offset < max_chunk_frames)
                                             ? (frames - offset)
                                             : max_chunk_frames;
                    for (size_t i = 0; i < chunk; ++i) {
                        dst[i * 2] = ch0[offset + i];
                        dst[i * 2 + 1] = ch1[offset + i];
                    }
                    st->audio_cb(st->audio_ctx, dst, chunk, ts_us);
                    offset += chunk;
                }
            }
        }

        if (block_buffer != nullptr) {
            CFRelease(block_buffer);
        }
    }
}

@end

extern "C" {

ZbMacStatus zb_mac_sck_create(
    uint32_t display_id,
    uint32_t target_fps,
    bool capture_audio,
    ZbMacAudioPcmCallback audio_cb,
    void* audio_ctx,
    void** out_handle
) {
    if (out_handle == nullptr || target_fps == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    if (!CGPreflightScreenCaptureAccess()) {
        return ZB_MAC_ERR_TCC_DENIED;
    }

    @autoreleasepool {
        __block SCShareableContent* shareable = nil;
        __block NSError* content_err = nil;
        dispatch_semaphore_t content_sem = dispatch_semaphore_create(0);

        [SCShareableContent
            getShareableContentExcludingDesktopWindows:NO
                                   onScreenWindowsOnly:YES
                                     completionHandler:^(SCShareableContent* content, NSError* error) {
                                         shareable = content;
                                         content_err = error;
                                         dispatch_semaphore_signal(content_sem);
                                     }];

        const dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, 5LL * NSEC_PER_SEC);
        if (dispatch_semaphore_wait(content_sem, timeout) != 0) {
            return ZB_MAC_ERR_TIMEOUT;
        }
        if (content_err != nil || shareable == nil) {
            if (content_err != nil &&
                [content_err.domain isEqualToString:SCStreamErrorDomain] &&
                content_err.code == SCStreamErrorUserDeclined) {
                return ZB_MAC_ERR_TCC_DENIED;
            }
            return ZB_MAC_ERR_INTERNAL;
        }

        const CGDirectDisplayID target_cg_id =
            (display_id == 0) ? CGMainDisplayID() : static_cast<CGDirectDisplayID>(display_id);
        SCDisplay* target_display = nil;
        for (SCDisplay* disp in shareable.displays) {
            if (disp.displayID == target_cg_id) {
                target_display = disp;
                break;
            }
        }
        if (target_display == nil && display_id == 0 && shareable.displays.count > 0) {
            target_display = shareable.displays.firstObject;
        }
        if (target_display == nil) {
            return ZB_MAC_ERR_DISPLAY_LOST;
        }

        // Anti-recursion: exclude our own process windows from capture.
        NSMutableArray<SCRunningApplication*>* excluded_apps = [NSMutableArray array];
        const pid_t self_pid = getpid();
        NSString* self_bundle_id = NSBundle.mainBundle.bundleIdentifier;
        for (SCRunningApplication* app in shareable.applications) {
            if (app.processID == self_pid ||
                (self_bundle_id != nil &&
                 [app.bundleIdentifier isEqualToString:self_bundle_id])) {
                [excluded_apps addObject:app];
            }
        }

        SCContentFilter* filter = [[SCContentFilter alloc] initWithDisplay:target_display
                                                     excludingApplications:excluded_apps
                                                          exceptingWindows:@[]];

        size_t pixel_w = static_cast<size_t>(target_display.width);
        size_t pixel_h = static_cast<size_t>(target_display.height);
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(target_display.displayID);
        if (mode != nullptr) {
            const size_t mw = CGDisplayModeGetPixelWidth(mode);
            const size_t mh = CGDisplayModeGetPixelHeight(mode);
            if (mw > 0 && mh > 0) {
                pixel_w = mw;
                pixel_h = mh;
            }
            CGDisplayModeRelease(mode);
        }

        SCStreamConfiguration* config = [[SCStreamConfiguration alloc] init];
        config.width = pixel_w;
        config.height = pixel_h;
        config.minimumFrameInterval = CMTimeMake(1, static_cast<int32_t>(target_fps));
        config.showsCursor = NO;
        config.scalesToFit = NO;
        config.queueDepth = 3;
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        config.capturesAudio = capture_audio ? YES : NO;
        config.excludesCurrentProcessAudio = YES;
        config.sampleRate = 48000;
        config.channelCount = 2;

        auto* state = new (std::nothrow) ZbSckCaptureState();
        if (state == nullptr) {
            return ZB_MAC_ERR_OUT_OF_MEMORY;
        }
        state->audio_cb = audio_cb;
        state->audio_ctx = audio_ctx;
        if (capture_audio) {
            // Pre-allocate 4096 stereo float32 frames (32 KiB) to eliminate audio callback allocations.
            state->audio_interleave_scratch.resize(4096 * 2);
        }

        ZbSckStreamDelegate* delegate = [[ZbSckStreamDelegate alloc] init];
        delegate.state = state;
        state->delegate = delegate;

        SCStream* stream = [[SCStream alloc] initWithFilter:filter
                                              configuration:config
                                                   delegate:delegate];
        if (stream == nil) {
            delegate.state = nullptr;
            delete state;
            return ZB_MAC_ERR_INTERNAL;
        }
        state->stream = stream;

        dispatch_queue_attr_t video_attr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        state->video_queue = dispatch_queue_create("com.zerobound.sck.video", video_attr);

        NSError* add_err = nil;
        if (![stream addStreamOutput:delegate
                                type:SCStreamOutputTypeScreen
                  sampleHandlerQueue:state->video_queue
                               error:&add_err]) {
            delegate.state = nullptr;
            delete state;
            return ZB_MAC_ERR_INTERNAL;
        }

        if (capture_audio) {
            dispatch_queue_attr_t audio_attr = dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
            state->audio_queue = dispatch_queue_create("com.zerobound.sck.audio", audio_attr);
            if (![stream addStreamOutput:delegate
                                    type:SCStreamOutputTypeAudio
                      sampleHandlerQueue:state->audio_queue
                                   error:&add_err]) {
                delegate.state = nullptr;
                delete state;
                return ZB_MAC_ERR_INTERNAL;
            }
        }

        __block NSError* start_err = nil;
        dispatch_semaphore_t start_sem = dispatch_semaphore_create(0);
        [stream startCaptureWithCompletionHandler:^(NSError* error) {
            start_err = error;
            dispatch_semaphore_signal(start_sem);
        }];

        if (dispatch_semaphore_wait(start_sem, timeout) != 0) {
            delegate.state = nullptr;
            delete state;
            return ZB_MAC_ERR_TIMEOUT;
        }
        if (start_err != nil) {
            const ZbMacStatus err_code =
                ([start_err.domain isEqualToString:SCStreamErrorDomain] &&
                 start_err.code == SCStreamErrorUserDeclined)
                    ? ZB_MAC_ERR_TCC_DENIED
                    : ZB_MAC_ERR_INTERNAL;
            delegate.state = nullptr;
            delete state;
            return err_code;
        }

        *out_handle = static_cast<void*>(state);
        return ZB_MAC_OK;
    }
}

ZbMacStatus zb_mac_sck_acquire_frame(void* handle, uint32_t timeout_ms, ZbMacCapturedFrame* out_frame) {
    if (handle == nullptr || out_frame == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    auto* st = static_cast<ZbSckCaptureState*>(handle);

    std::unique_lock<std::mutex> lock(st->mutex);
    if (!st->has_pending && !st->stopped && !st->stream_lost) {
        st->cv.wait_for(lock, std::chrono::milliseconds(timeout_ms), [st]() {
            return st->has_pending || st->stopped || st->stream_lost;
        });
    }

    if (st->stream_lost) {
        return ZB_MAC_ERR_DISPLAY_LOST;
    }
    if (st->stopped || !st->has_pending) {
        return ZB_MAC_ERR_TIMEOUT;
    }

    *out_frame = st->pending_frame;
    st->pending_frame = ZbMacCapturedFrame{};
    st->has_pending = false;
    return ZB_MAC_OK;
}

void zb_mac_sck_release_frame(void* handle, const ZbMacCapturedFrame* frame) {
    (void)handle;
    if (frame == nullptr) {
        return;
    }
    if (frame->cv_pixel_buffer != nullptr) {
        CFRelease(static_cast<CVPixelBufferRef>(frame->cv_pixel_buffer));
    }
}

void zb_mac_sck_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* st = static_cast<ZbSckCaptureState*>(handle);

    @autoreleasepool {
        {
            std::lock_guard<std::mutex> lock(st->mutex);
            st->stopped = true;
            if (st->has_pending && st->pending_frame.cv_pixel_buffer != nullptr) {
                CFRelease(static_cast<CVPixelBufferRef>(st->pending_frame.cv_pixel_buffer));
                st->pending_frame.cv_pixel_buffer = nullptr;
                st->has_pending = false;
            }
        }
        st->cv.notify_all();

        if (st->stream != nil) {
            dispatch_semaphore_t stop_sem = dispatch_semaphore_create(0);
            [st->stream stopCaptureWithCompletionHandler:^(NSError* error) {
                (void)error;
                dispatch_semaphore_signal(stop_sem);
            }];
            dispatch_semaphore_wait(stop_sem, dispatch_time(DISPATCH_TIME_NOW, 2LL * NSEC_PER_SEC));
            st->stream = nil;
        }

        if (st->delegate != nil) {
            static_cast<ZbSckStreamDelegate*>(st->delegate).state = nullptr;
            st->delegate = nil;
        }

        // Drain queues before deleting state.
        if (st->video_queue != nullptr) {
            dispatch_sync(st->video_queue, ^{});
            st->video_queue = nullptr;
        }
        if (st->audio_queue != nullptr) {
            dispatch_sync(st->audio_queue, ^{});
            st->audio_queue = nullptr;
        }

        delete st;
    }
}

} // extern "C"
