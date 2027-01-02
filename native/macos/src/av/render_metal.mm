#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CGColorSpace.h>
#import <CoreVideo/CVMetalTexture.h>
#import <CoreVideo/CVMetalTextureCache.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <QuartzCore/CATransaction.h>

#include <cstdint>
#include <mutex>
#include <new>

#include "zb_native_macos.h"

namespace {

static NSString* const kZeroBoundMetalShaderSource = @R"MSL(
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

struct ColorParams {
    uint32_t is_full_range;
    uint32_t is_bt2020;
    uint32_t is_pq_hdr;
    uint32_t tonemap_op;      // 0 = bypass/passthrough, 1 = ACES Filmic, 2 = Extended Reinhard
    float sdr_target_nits;    // e.g. 203.0
    float source_peak_nits;   // e.g. 1000.0
    float _pad0;
    float _pad1;
};

static inline float3 pq_eotf_nits(float3 pq) {
    constexpr float m1 = 2610.0f / 16384.0f;
    constexpr float m2 = 2523.0f / 32.0f;
    constexpr float c1 = 3424.0f / 4096.0f;
    constexpr float c2 = 2413.0f / 128.0f;
    constexpr float c3 = 2392.0f / 128.0f;
    float3 e = clamp(pq, 0.0f, 1.0f);
    float3 ep = pow(max(e, float3(1e-6f)), float3(1.0f / m2));
    float3 num = max(ep - float3(c1), float3(0.0f));
    float3 den = max(float3(c2) - float3(c3) * ep, float3(1e-6f));
    float3 lin = pow(num / den, float3(1.0f / m1));
    return clamp(lin * 10000.0f, 0.0f, 10000.0f);
}

static inline float3 bt2020_to_bt709_linear(float3 c) {
    float3 r;
    r.x =  1.6604910f * c.x - 0.5876411f * c.y - 0.0728499f * c.z;
    r.y = -0.1245505f * c.x + 1.1328999f * c.y - 0.0083494f * c.z;
    r.z = -0.0181508f * c.x - 0.1005789f * c.y + 1.1187297f * c.z;
    return max(r, float3(0.0f));
}

static inline float3 tonemap_aces_filmic(float3 x) {
    return clamp((x * (2.51f * x + 0.03f)) / (x * (2.43f * x + 0.59f) + 0.14f), 0.0f, 1.0f);
}

static inline float3 tonemap_reinhard(float3 x, float white_point) {
    float wp = max(white_point, 1.0f);
    float inv_wp2 = 1.0f / (wp * wp);
    return clamp((x * (1.0f + x * inv_wp2)) / (1.0f + x), 0.0f, 1.0f);
}

static inline float3 linear_to_bt709_oetf(float3 lin) {
    float3 c = clamp(lin, 0.0f, 1.0f);
    float3 lo = 4.5f * c;
    float3 hi = 1.099f * pow(max(c, float3(1e-6f)), float3(0.45f)) - 0.099f;
    return clamp(select(hi, lo, c < float3(0.018f)), 0.0f, 1.0f);
}

vertex VertexOut vertex_fullscreen(uint vid [[vertex_id]]) {
    VertexOut out;
    const float2 pos[3] = {
        float2(-1.0, -1.0),
        float2( 3.0, -1.0),
        float2(-1.0,  3.0)
    };
    const float2 uv[3] = {
        float2(0.0,  1.0),
        float2(2.0,  1.0),
        float2(0.0, -1.0)
    };
    out.position = float4(pos[vid], 0.0, 1.0);
    out.uv = uv[vid];
    return out;
}

fragment float4 fragment_nv12(
    VertexOut in [[stage_in]],
    texture2d<float> texY [[texture(0)]],
    texture2d<float> texUV [[texture(1)]],
    constant ColorParams& params [[buffer(0)]]
) {
    constexpr sampler s(mag_filter::linear, min_filter::linear, address::clamp_to_edge);
    float y_raw = texY.sample(s, in.uv).r;
    float2 uv_raw = texUV.sample(s, in.uv).rg;

    float y;
    float u;
    float v;
    if (params.is_full_range != 0u) {
        y = y_raw;
        u = uv_raw.x - 0.5;
        v = uv_raw.y - 0.5;
    } else {
        y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    }

    float3 rgb;
    if (params.is_bt2020 != 0u) {
        rgb.r = y + 1.4746f * v;
        rgb.g = y - 0.16455f * u - 0.57135f * v;
        rgb.b = y + 1.8814f * u;
    } else {
        rgb.r = y + 1.5748f * v;
        rgb.g = y - 0.187324f * u - 0.468124f * v;
        rgb.b = y + 1.8556f * u;
    }

    rgb = clamp(rgb, 0.0f, 1.0f);
    if (params.is_pq_hdr != 0u && params.tonemap_op != 0u) {
        float sdr_ref = max(params.sdr_target_nits, 80.0f);
        float3 lin2020 = pq_eotf_nits(rgb) / sdr_ref;
        float3 lin709 = bt2020_to_bt709_linear(lin2020);
        float3 mapped = (params.tonemap_op == 2u)
            ? tonemap_reinhard(lin709, max(params.source_peak_nits / sdr_ref, 1.0f))
            : tonemap_aces_filmic(lin709);
        return float4(linear_to_bt709_oetf(mapped), 1.0f);
    }

    return float4(rgb, 1.0f);
}

fragment float4 fragment_bgra(
    VertexOut in [[stage_in]],
    texture2d<float> texBGRA [[texture(0)]]
) {
    constexpr sampler s(mag_filter::linear, min_filter::linear, address::clamp_to_edge);
    float4 c = texBGRA.sample(s, in.uv);
    return float4(c.rgb, 1.0);
}
)MSL";

struct alignas(16) ColorParams {
    uint32_t is_full_range;
    uint32_t is_bt2020;
    uint32_t is_pq_hdr;
    uint32_t tonemap_op;
    float sdr_target_nits;
    float source_peak_nits;
    float _pad0;
    float _pad1;
};

struct ZbMetalRendererState {
    CAMetalLayer* layer = nil;
    id<MTLDevice> device = nil;
    id<MTLCommandQueue> command_queue = nil;
    id<MTLRenderPipelineState> nv12_pipeline_sdr = nil;
    id<MTLRenderPipelineState> bgra_pipeline_sdr = nil;
    id<MTLRenderPipelineState> nv12_pipeline_hdr = nil;
    id<MTLRenderPipelineState> bgra_pipeline_hdr = nil;
    CVMetalTextureCacheRef texture_cache = nullptr;
    CGColorSpaceRef pq_colorspace = nullptr;
    CGColorSpaceRef sdr_colorspace = nullptr;
    uint32_t tonemap_op = 1u;  // 1 = ACES Filmic (default for HDR10->SDR), 2 = Extended Reinhard
    float sdr_target_nits = 203.0f;
    float source_peak_nits = 1000.0f;
    uint64_t present_count = 0;
    std::mutex mutex;
    std::mutex cache_mutex;
};

inline bool is_bt2020_buffer(CVPixelBufferRef pb) noexcept {
    CFTypeRef primaries = CVBufferCopyAttachment(pb, kCVImageBufferColorPrimariesKey, nullptr);
    bool bt2020 = false;
    if (primaries != nullptr) {
        if (CFGetTypeID(primaries) == CFStringGetTypeID()) {
            bt2020 = (CFStringCompare(static_cast<CFStringRef>(primaries),
                                      kCVImageBufferColorPrimaries_ITU_R_2020,
                                      0) == kCFCompareEqualTo);
        }
        CFRelease(primaries);
    }
    return bt2020;
}

inline bool is_pq_hdr_buffer(CVPixelBufferRef pb) noexcept {
    CFTypeRef transfer = CVBufferCopyAttachment(pb, kCVImageBufferTransferFunctionKey, nullptr);
    bool is_pq = false;
    if (transfer != nullptr) {
        if (CFGetTypeID(transfer) == CFStringGetTypeID()) {
            is_pq = (CFStringCompare(static_cast<CFStringRef>(transfer),
                                     kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
                                     0) == kCFCompareEqualTo);
        }
        CFRelease(transfer);
    }
    return is_pq;
}

id<MTLRenderPipelineState> build_pipeline(
    id<MTLDevice> device,
    id<MTLLibrary> library,
    NSString* frag_name,
    MTLPixelFormat color_format
) {
    id<MTLFunction> vert_fn = [library newFunctionWithName:@"vertex_fullscreen"];
    id<MTLFunction> frag_fn = [library newFunctionWithName:frag_name];
    if (vert_fn == nil || frag_fn == nil) {
        return nil;
    }

    MTLRenderPipelineDescriptor* desc = [[MTLRenderPipelineDescriptor alloc] init];
    desc.vertexFunction = vert_fn;
    desc.fragmentFunction = frag_fn;
    desc.colorAttachments[0].pixelFormat = color_format;

    NSError* err = nil;
    return [device newRenderPipelineStateWithDescriptor:desc error:&err];
}

} // namespace

extern "C" {

ZbMacStatus zb_mac_metal_renderer_create(
    void* ca_metal_layer,
    uint32_t width,
    uint32_t height,
    void** out_handle
) {
    if (ca_metal_layer == nullptr || out_handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    @autoreleasepool {
        id obj = (__bridge id)ca_metal_layer;
        if (![obj isKindOfClass:[CAMetalLayer class]]) {
            return ZB_MAC_ERR_INVALID_ARG;
        }
        CAMetalLayer* layer = static_cast<CAMetalLayer*>(obj);

        id<MTLDevice> device = layer.device;
        if (device == nil) {
            device = MTLCreateSystemDefaultDevice();
            if (device == nil) {
                return ZB_MAC_ERR_UNSUPPORTED;
            }
            layer.device = device;
        }

        layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
        layer.presentsWithTransaction = NO;
        layer.displaySyncEnabled = YES; // ProMotion 120Hz aligned presentation
        layer.framebufferOnly = YES;
        layer.maximumDrawableCount = 3; // Triple buffering eliminates 120Hz nextDrawable stalls
        if (width > 0 && height > 0) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            layer.drawableSize = CGSizeMake(static_cast<CGFloat>(width), static_cast<CGFloat>(height));
            [CATransaction commit];
        }

        id<MTLCommandQueue> queue = [device newCommandQueue];
        if (queue == nil) {
            return ZB_MAC_ERR_INTERNAL;
        }

        NSError* compile_err = nil;
        id<MTLLibrary> library = [device newLibraryWithSource:kZeroBoundMetalShaderSource
                                                      options:nil
                                                        error:&compile_err];
        if (library == nil) {
            return ZB_MAC_ERR_INTERNAL;
        }

        id<MTLRenderPipelineState> nv12_pso_sdr =
            build_pipeline(device, library, @"fragment_nv12", MTLPixelFormatBGRA8Unorm);
        id<MTLRenderPipelineState> bgra_pso_sdr =
            build_pipeline(device, library, @"fragment_bgra", MTLPixelFormatBGRA8Unorm);
        id<MTLRenderPipelineState> nv12_pso_hdr =
            build_pipeline(device, library, @"fragment_nv12", MTLPixelFormatRGBA16Float);
        id<MTLRenderPipelineState> bgra_pso_hdr =
            build_pipeline(device, library, @"fragment_bgra", MTLPixelFormatRGBA16Float);
        if (nv12_pso_sdr == nil || bgra_pso_sdr == nil) {
            return ZB_MAC_ERR_INTERNAL;
        }

        CVMetalTextureCacheRef cache = nullptr;
        const CVReturn cache_rc =
            CVMetalTextureCacheCreate(kCFAllocatorDefault, nullptr, device, nullptr, &cache);
        if (cache_rc != kCVReturnSuccess || cache == nullptr) {
            return ZB_MAC_ERR_INTERNAL;
        }

        auto* state = new (std::nothrow) ZbMetalRendererState();
        if (state == nullptr) {
            CFRelease(cache);
            return ZB_MAC_ERR_OUT_OF_MEMORY;
        }
        state->layer = layer;
        state->device = device;
        state->command_queue = queue;
        state->nv12_pipeline_sdr = nv12_pso_sdr;
        state->bgra_pipeline_sdr = bgra_pso_sdr;
        state->nv12_pipeline_hdr = nv12_pso_hdr;
        state->bgra_pipeline_hdr = bgra_pso_hdr;
        state->texture_cache = cache;
        state->pq_colorspace = CGColorSpaceCreateWithName(kCGColorSpaceITUR_2100_PQ);
        state->sdr_colorspace = CGColorSpaceCreateWithName(kCGColorSpaceITUR_709);

        *out_handle = static_cast<void*>(state);
        return ZB_MAC_OK;
    }
}

ZbMacStatus zb_mac_metal_renderer_present(void* handle, void* cv_pixel_buffer) {
    if (handle == nullptr || cv_pixel_buffer == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    auto* st = static_cast<ZbMetalRendererState*>(handle);

    @autoreleasepool {
        auto* pixel_buffer = static_cast<CVPixelBufferRef>(cv_pixel_buffer);
        const OSType pix_fmt = CVPixelBufferGetPixelFormatType(pixel_buffer);

        const bool is_bgra = (pix_fmt == kCVPixelFormatType_32BGRA);
        const bool is_nv12 = (pix_fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
                              pix_fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        const bool is_p010 = (pix_fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
                              pix_fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
        if (!is_bgra && !is_nv12 && !is_p010) {
            return ZB_MAC_ERR_UNSUPPORTED;
        }

        const bool is_bt2020 = !is_bgra && (is_bt2020_buffer(pixel_buffer) || is_p010);
        const bool is_pq = !is_bgra && (is_pq_hdr_buffer(pixel_buffer) || (is_p010 && is_bt2020));

        // Snapshot immutable handles & update layer format under st->mutex, then release
        // BEFORE blocking on [layer nextDrawable] or GPU command encoding so resize/tonemap
        // calls never contend with 120Hz ProMotion frame presentation.
        CAMetalLayer* layer = nil;
        id<MTLCommandQueue> command_queue = nil;
        id<MTLRenderPipelineState> nv12_pso_sdr = nil;
        id<MTLRenderPipelineState> bgra_pso_sdr = nil;
        id<MTLRenderPipelineState> nv12_pso_hdr = nil;
        id<MTLRenderPipelineState> bgra_pso_hdr = nil;
        CVMetalTextureCacheRef tex_cache = nullptr;
        uint32_t tonemap_op = 1u;
        float sdr_target_nits = 203.0f;
        float source_peak_nits = 1000.0f;
        uint64_t frame_num = 0;

        {
            std::lock_guard<std::mutex> lock(st->mutex);
            if (st->layer == nil || st->texture_cache == nullptr || st->command_queue == nil) {
                return ZB_MAC_ERR_INVALID_ARG;
            }
            const bool wants_edr_hdr =
                is_pq && st->layer.wantsExtendedDynamicRangeContent && st->nv12_pipeline_hdr != nil;
            const MTLPixelFormat target_fmt =
                wants_edr_hdr ? MTLPixelFormatRGBA16Float : MTLPixelFormatBGRA8Unorm;
            if (st->layer.pixelFormat != target_fmt) {
                [CATransaction begin];
                [CATransaction setDisableActions:YES];
                st->layer.pixelFormat = target_fmt;
                if (wants_edr_hdr && st->pq_colorspace != nullptr) {
                    st->layer.colorspace = st->pq_colorspace;
                } else if (!wants_edr_hdr && st->sdr_colorspace != nullptr) {
                    st->layer.colorspace = st->sdr_colorspace;
                }
                [CATransaction commit];
            }
            layer = st->layer;
            command_queue = st->command_queue;
            nv12_pso_sdr = st->nv12_pipeline_sdr;
            bgra_pso_sdr = st->bgra_pipeline_sdr;
            nv12_pso_hdr = st->nv12_pipeline_hdr;
            bgra_pso_hdr = st->bgra_pipeline_hdr;
            tex_cache = st->texture_cache;
            CFRetain(tex_cache);
            tonemap_op = st->tonemap_op;
            sdr_target_nits = st->sdr_target_nits;
            source_peak_nits = st->source_peak_nits;
            frame_num = ++st->present_count;
        }

        id<CAMetalDrawable> drawable = [layer nextDrawable];
        if (drawable == nil) {
            CFRelease(tex_cache);
            return ZB_MAC_OK;
        }
        const bool drawable_is_fp16 = (drawable.texture.pixelFormat == MTLPixelFormatRGBA16Float);

        CVMetalTextureRef cv_tex_0 = nullptr;
        CVMetalTextureRef cv_tex_1 = nullptr;

        {
            std::lock_guard<std::mutex> cache_lock(st->cache_mutex);
            // Reclaim completed IOSurface wrappers periodically BEFORE creating new textures
            // (never synchronously after [cmd_buf commit] when the in-flight frame still owns them).
            if ((frame_num & 15u) == 0u) {
                CVMetalTextureCacheFlush(tex_cache, 0);
            }

            if (is_bgra) {
                const size_t w = CVPixelBufferGetWidth(pixel_buffer);
                const size_t h = CVPixelBufferGetHeight(pixel_buffer);
                CVReturn rc = CVMetalTextureCacheCreateTextureFromImage(
                    kCFAllocatorDefault,
                    tex_cache,
                    pixel_buffer,
                    nullptr,
                    MTLPixelFormatBGRA8Unorm,
                    w,
                    h,
                    0,
                    &cv_tex_0);
                if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
                    CVMetalTextureCacheFlush(tex_cache, 0);
                    rc = CVMetalTextureCacheCreateTextureFromImage(
                        kCFAllocatorDefault,
                        tex_cache,
                        pixel_buffer,
                        nullptr,
                        MTLPixelFormatBGRA8Unorm,
                        w,
                        h,
                        0,
                        &cv_tex_0);
                }
                if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
                    CFRelease(tex_cache);
                    return ZB_MAC_ERR_INTERNAL;
                }
            } else {
                const MTLPixelFormat y_fmt = is_p010 ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
                const MTLPixelFormat uv_fmt = is_p010 ? MTLPixelFormatRG16Unorm : MTLPixelFormatRG8Unorm;
                const size_t y_w = CVPixelBufferGetWidthOfPlane(pixel_buffer, 0);
                const size_t y_h = CVPixelBufferGetHeightOfPlane(pixel_buffer, 0);
                const size_t uv_w = CVPixelBufferGetWidthOfPlane(pixel_buffer, 1);
                const size_t uv_h = CVPixelBufferGetHeightOfPlane(pixel_buffer, 1);

                CVReturn rc = CVMetalTextureCacheCreateTextureFromImage(
                    kCFAllocatorDefault,
                    tex_cache,
                    pixel_buffer,
                    nullptr,
                    y_fmt,
                    y_w,
                    y_h,
                    0,
                    &cv_tex_0);
                if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
                    CVMetalTextureCacheFlush(tex_cache, 0);
                    rc = CVMetalTextureCacheCreateTextureFromImage(
                        kCFAllocatorDefault,
                        tex_cache,
                        pixel_buffer,
                        nullptr,
                        y_fmt,
                        y_w,
                        y_h,
                        0,
                        &cv_tex_0);
                }
                if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
                    CFRelease(tex_cache);
                    return ZB_MAC_ERR_INTERNAL;
                }

                rc = CVMetalTextureCacheCreateTextureFromImage(
                    kCFAllocatorDefault,
                    tex_cache,
                    pixel_buffer,
                    nullptr,
                    uv_fmt,
                    uv_w,
                    uv_h,
                    1,
                    &cv_tex_1);
                if (rc != kCVReturnSuccess || cv_tex_1 == nullptr) {
                    CFRelease(cv_tex_0);
                    CFRelease(tex_cache);
                    return ZB_MAC_ERR_INTERNAL;
                }
            }
        }
        CFRelease(tex_cache);

        id<MTLTexture> mtl_tex_0 = CVMetalTextureGetTexture(cv_tex_0);
        id<MTLTexture> mtl_tex_1 = (cv_tex_1 != nullptr) ? CVMetalTextureGetTexture(cv_tex_1) : nil;
        if (mtl_tex_0 == nil || (!is_bgra && mtl_tex_1 == nil)) {
            if (cv_tex_0 != nullptr) {
                CFRelease(cv_tex_0);
            }
            if (cv_tex_1 != nullptr) {
                CFRelease(cv_tex_1);
            }
            return ZB_MAC_ERR_INTERNAL;
        }

        id<MTLCommandBuffer> cmd_buf = [command_queue commandBuffer];
        if (cmd_buf == nil) {
            if (cv_tex_0 != nullptr) {
                CFRelease(cv_tex_0);
            }
            if (cv_tex_1 != nullptr) {
                CFRelease(cv_tex_1);
            }
            return ZB_MAC_ERR_INTERNAL;
        }

        MTLRenderPassDescriptor* rpd = [MTLRenderPassDescriptor renderPassDescriptor];
        rpd.colorAttachments[0].texture = drawable.texture;
        rpd.colorAttachments[0].loadAction = MTLLoadActionDontCare;
        rpd.colorAttachments[0].storeAction = MTLStoreActionStore;

        id<MTLRenderCommandEncoder> enc = [cmd_buf renderCommandEncoderWithDescriptor:rpd];
        if (is_bgra) {
            id<MTLRenderPipelineState> bgra_pso =
                (drawable_is_fp16 && bgra_pso_hdr != nil) ? bgra_pso_hdr : bgra_pso_sdr;
            [enc setRenderPipelineState:bgra_pso];
            [enc setFragmentTexture:mtl_tex_0 atIndex:0];
        } else {
            const bool is_full = (pix_fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
                                  pix_fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
            const bool layer_hdr_passthrough =
                drawable_is_fp16 && layer.wantsExtendedDynamicRangeContent;

            ColorParams params{};
            params.is_full_range = is_full ? 1u : 0u;
            params.is_bt2020 = is_bt2020 ? 1u : 0u;
            params.is_pq_hdr = is_pq ? 1u : 0u;
            params.tonemap_op = (is_pq && !layer_hdr_passthrough) ? tonemap_op : 0u;
            params.sdr_target_nits = sdr_target_nits;
            params.source_peak_nits = source_peak_nits;
            params._pad0 = 0.0f;
            params._pad1 = 0.0f;

            id<MTLRenderPipelineState> nv12_pso =
                (drawable_is_fp16 && nv12_pso_hdr != nil) ? nv12_pso_hdr : nv12_pso_sdr;
            [enc setRenderPipelineState:nv12_pso];
            [enc setFragmentTexture:mtl_tex_0 atIndex:0];
            [enc setFragmentTexture:mtl_tex_1 atIndex:1];
            [enc setFragmentBytes:&params length:sizeof(params) atIndex:0];
        }
        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        [enc endEncoding];

        // Keep CVPixelBuffer & CVMetalTexture alive until GPU finishes rasterizing so
        // CVPixelBufferPool recycles cleanly with zero race or stalling cache flush.
        CFRetain(pixel_buffer);
        [cmd_buf addCompletedHandler:^(id<MTLCommandBuffer> completed) {
            (void)completed;
            if (cv_tex_0 != nullptr) {
                CFRelease(cv_tex_0);
            }
            if (cv_tex_1 != nullptr) {
                CFRelease(cv_tex_1);
            }
            CFRelease(pixel_buffer);
        }];

        [cmd_buf presentDrawable:drawable];
        [cmd_buf commit];
        return ZB_MAC_OK;
    }
}

ZbMacStatus zb_mac_metal_renderer_set_vrr_low_latency(
    void* handle,
    bool low_latency_vrr,
    uint32_t target_fps
) {
    if (handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    auto* st = static_cast<ZbMetalRendererState*>(handle);
    std::lock_guard<std::mutex> lock(st->mutex);
    if (st->layer == nil) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    @autoreleasepool {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        // Align with ProMotion / VRR display sync up to 120 Hz; allow unlocking VSync when
        // user explicitly enables low-latency VRR mode at 144Hz/240Hz to avoid 120Hz capping.
        st->layer.displaySyncEnabled = (low_latency_vrr && target_fps > 120u) ? NO : YES;
        [CATransaction commit];
    }
    return ZB_MAC_OK;
}

ZbMacStatus zb_mac_metal_renderer_resize(void* handle, uint32_t width, uint32_t height) {
    if (handle == nullptr || width == 0 || height == 0) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    auto* st = static_cast<ZbMetalRendererState*>(handle);
    std::lock_guard<std::mutex> lock(st->mutex);
    if (st->layer == nil) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    @autoreleasepool {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        st->layer.drawableSize =
            CGSizeMake(static_cast<CGFloat>(width), static_cast<CGFloat>(height));
        [CATransaction commit];
    }
    return ZB_MAC_OK;
}

void zb_mac_metal_renderer_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* st = static_cast<ZbMetalRendererState*>(handle);
    @autoreleasepool {
        std::lock_guard<std::mutex> lock(st->mutex);
        if (st->texture_cache != nullptr) {
            CVMetalTextureCacheFlush(st->texture_cache, 0);
            CFRelease(st->texture_cache);
            st->texture_cache = nullptr;
        }
        if (st->pq_colorspace != nullptr) {
            CGColorSpaceRelease(st->pq_colorspace);
            st->pq_colorspace = nullptr;
        }
        if (st->sdr_colorspace != nullptr) {
            CGColorSpaceRelease(st->sdr_colorspace);
            st->sdr_colorspace = nullptr;
        }
        st->nv12_pipeline_sdr = nil;
        st->bgra_pipeline_sdr = nil;
        st->nv12_pipeline_hdr = nil;
        st->bgra_pipeline_hdr = nil;
        st->command_queue = nil;
        st->device = nil;
        st->layer = nil;
    }
    delete st;
}

} // extern "C"
