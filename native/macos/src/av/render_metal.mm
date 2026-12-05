#import <CoreFoundation/CoreFoundation.h>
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
    uint32_t _pad0;
    uint32_t _pad1;
};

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
        rgb.r = y + 1.4746 * v;
        rgb.g = y - 0.16455 * u - 0.57135 * v;
        rgb.b = y + 1.8814 * u;
    } else {
        rgb.r = y + 1.5748 * v;
        rgb.g = y - 0.187324 * u - 0.468124 * v;
        rgb.b = y + 1.8556 * u;
    }

    return float4(clamp(rgb, 0.0, 1.0), 1.0);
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

struct ColorParams {
    uint32_t is_full_range;
    uint32_t is_bt2020;
    uint32_t _pad0;
    uint32_t _pad1;
};

struct ZbMetalRendererState {
    CAMetalLayer* layer = nil;
    id<MTLDevice> device = nil;
    id<MTLCommandQueue> command_queue = nil;
    id<MTLRenderPipelineState> nv12_pipeline = nil;
    id<MTLRenderPipelineState> bgra_pipeline = nil;
    CVMetalTextureCacheRef texture_cache = nullptr;
    std::mutex mutex;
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
        layer.maximumDrawableCount = 2;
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

        id<MTLRenderPipelineState> nv12_pso =
            build_pipeline(device, library, @"fragment_nv12", layer.pixelFormat);
        id<MTLRenderPipelineState> bgra_pso =
            build_pipeline(device, library, @"fragment_bgra", layer.pixelFormat);
        if (nv12_pso == nil || bgra_pso == nil) {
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
        state->nv12_pipeline = nv12_pso;
        state->bgra_pipeline = bgra_pso;
        state->texture_cache = cache;

        *out_handle = static_cast<void*>(state);
        return ZB_MAC_OK;
    }
}

ZbMacStatus zb_mac_metal_renderer_present(void* handle, void* cv_pixel_buffer) {
    if (handle == nullptr || cv_pixel_buffer == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    auto* st = static_cast<ZbMetalRendererState*>(handle);
    std::lock_guard<std::mutex> lock(st->mutex);
    if (st->layer == nil || st->texture_cache == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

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

        id<CAMetalDrawable> drawable = [st->layer nextDrawable];
        if (drawable == nil) {
            return ZB_MAC_OK;
        }

        CVMetalTextureRef cv_tex_0 = nullptr;
        CVMetalTextureRef cv_tex_1 = nullptr;

        if (is_bgra) {
            const size_t w = CVPixelBufferGetWidth(pixel_buffer);
            const size_t h = CVPixelBufferGetHeight(pixel_buffer);
            const CVReturn rc = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault,
                st->texture_cache,
                pixel_buffer,
                nullptr,
                MTLPixelFormatBGRA8Unorm,
                w,
                h,
                0,
                &cv_tex_0);
            if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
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
                st->texture_cache,
                pixel_buffer,
                nullptr,
                y_fmt,
                y_w,
                y_h,
                0,
                &cv_tex_0);
            if (rc != kCVReturnSuccess || cv_tex_0 == nullptr) {
                return ZB_MAC_ERR_INTERNAL;
            }

            rc = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault,
                st->texture_cache,
                pixel_buffer,
                nullptr,
                uv_fmt,
                uv_w,
                uv_h,
                1,
                &cv_tex_1);
            if (rc != kCVReturnSuccess || cv_tex_1 == nullptr) {
                CFRelease(cv_tex_0);
                return ZB_MAC_ERR_INTERNAL;
            }
        }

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

        id<MTLCommandBuffer> cmd_buf = [st->command_queue commandBuffer];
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
            [enc setRenderPipelineState:st->bgra_pipeline];
            [enc setFragmentTexture:mtl_tex_0 atIndex:0];
        } else {
            const bool is_full = (pix_fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
                                  pix_fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
            ColorParams params{};
            params.is_full_range = is_full ? 1u : 0u;
            params.is_bt2020 = is_bt2020_buffer(pixel_buffer) ? 1u : 0u;

            [enc setRenderPipelineState:st->nv12_pipeline];
            [enc setFragmentTexture:mtl_tex_0 atIndex:0];
            [enc setFragmentTexture:mtl_tex_1 atIndex:1];
            [enc setFragmentBytes:&params length:sizeof(params) atIndex:0];
        }
        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        [enc endEncoding];

        // Keep CVPixelBuffer & CVMetalTexture alive until GPU finishes rasterizing.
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
        CVMetalTextureCacheFlush(st->texture_cache, 0);
        return ZB_MAC_OK;
    }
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
        st->nv12_pipeline = nil;
        st->bgra_pipeline = nil;
        st->command_queue = nil;
        st->device = nil;
        st->layer = nil;
    }
    delete st;
}

} // extern "C"
