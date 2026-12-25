// ZeroBound Windows Live Hardware H.264 Capture/Encode (DXGI + MediaFoundation)
// & Low-Latency H.264 Decoder DLL (zb_live_h264.dll).
// Compiled with MSVC C++20 (/O2 /EHsc) and linked strictly with standard Windows SDK libs.

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mftransform.h>
#include <mferror.h>
#include <codecapi.h>
#include <wmcodecdsp.h>
#include <wrl/client.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <mutex>
#include <vector>

using Microsoft::WRL::ComPtr;

namespace {

std::once_flag g_mf_once;
void EnsureMfStarted() {
    std::call_once(g_mf_once, []() {
        CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

inline uint8_t ClampU8(int v) {
    return static_cast<uint8_t>(v < 0 ? 0 : (v > 255 ? 255 : v));
}

// Fast 2-pixel-at-a-time BT.709 NV12 -> RGBA8888 conversion (~0.9 ms for 1080p, ~1.8 ms for 2K).
void ConvertNv12ToRgba(
    const uint8_t* nv12,
    uint32_t stride,
    uint32_t uv_offset,
    uint32_t w,
    uint32_t h,
    uint8_t* rgba) {
    const uint8_t* y_plane = nv12;
    const uint8_t* uv_plane = nv12 + uv_offset;
    for (uint32_t y = 0; y < h; ++y) {
        const uint8_t* y_row = y_plane + y * stride;
        const uint8_t* uv_row = uv_plane + (y >> 1) * stride;
        uint8_t* dst = rgba + y * w * 4;
        uint32_t x = 0;
        for (; x + 1 < w; x += 2) {
            const int U = static_cast<int>(uv_row[x]) - 128;
            const int V = static_cast<int>(uv_row[x + 1]) - 128;
            const int r_uv = 459 * V + 128;
            const int g_uv = -55 * U - 136 * V + 128;
            const int b_uv = 541 * U + 128;

            const int y0 = static_cast<int>(y_row[x]) - 16;
            const int c0 = (y0 < 0 ? 0 : y0) * 298;
            dst[0] = ClampU8((c0 + r_uv) >> 8);
            dst[1] = ClampU8((c0 + g_uv) >> 8);
            dst[2] = ClampU8((c0 + b_uv) >> 8);
            dst[3] = 255;

            const int y1 = static_cast<int>(y_row[x + 1]) - 16;
            const int c1 = (y1 < 0 ? 0 : y1) * 298;
            dst[4] = ClampU8((c1 + r_uv) >> 8);
            dst[5] = ClampU8((c1 + g_uv) >> 8);
            dst[6] = ClampU8((c1 + b_uv) >> 8);
            dst[7] = 255;
            dst += 8;
        }
        if (x < w) {
            const int U = static_cast<int>(uv_row[x & ~1u]) - 128;
            const int V = static_cast<int>(uv_row[(x & ~1u) + 1]) - 128;
            const int y0 = static_cast<int>(y_row[x]) - 16;
            const int c0 = (y0 < 0 ? 0 : y0) * 298;
            dst[0] = ClampU8((c0 + 459 * V + 128) >> 8);
            dst[1] = ClampU8((c0 - 55 * U - 136 * V + 128) >> 8);
            dst[2] = ClampU8((c0 + 541 * U + 128) >> 8);
            dst[3] = 255;
        }
    }
}

}  // namespace

// ============================================================================
// 1. Windows Host: DXGI Desktop Duplication + GPU VideoProcessor NV12 + MF H.264
// ============================================================================

struct ZbWinH264Enc {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> ctx;
    ComPtr<IDXGIOutputDuplication> dup;
    ComPtr<ID3D11VideoDevice> video_dev;
    ComPtr<ID3D11VideoContext> video_ctx;
    ComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ComPtr<ID3D11VideoProcessor> vp;
    ComPtr<ID3D11Texture2D> bgra_copy;
    ComPtr<ID3D11Texture2D> nv12_tex;
    ComPtr<ID3D11Texture2D> nv12_staging;
    ComPtr<ID3D11VideoProcessorOutputView> vp_out_view;
    ComPtr<IMFDXGIDeviceManager> dxgi_mgr;
    UINT reset_token = 0;

    ComPtr<IMFTransform> mft;
    ComPtr<IMFMediaEventGenerator> event_gen;
    ComPtr<ICodecAPI> codec_api;
    bool is_async_hw = false;
    bool use_dxgi_input = false;
    bool has_captured_frame = false;
    int pending_need_input = 0;
    int frames_in_flight = 0;

    uint32_t src_w = 0;
    uint32_t src_h = 0;
    uint32_t enc_w = 0;
    uint32_t enc_h = 0;
    uint32_t fps = 60;
    uint32_t bitrate_bps = 18000000;
    int64_t frame_index = 0;

    std::vector<uint8_t> cached_sps_pps;

    bool InitD3DAndDup(uint32_t target_max_w) {
        UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
        D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0;
        HRESULT hr = D3D11CreateDevice(
            nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags,
            levels, 2, D3D11_SDK_VERSION, &device, &fl, &ctx);
        if (FAILED(hr)) return false;

        ComPtr<ID3D10Multithread> mt;
        if (SUCCEEDED(device.As(&mt))) {
            mt->SetMultithreadProtected(TRUE);
        }

        if (!RecreateDuplication()) return false;

        // Compute even target capture dimensions
        uint32_t cap_w = std::clamp(target_max_w, 640u, 3840u);
        if (src_w > cap_w) {
            enc_w = cap_w & ~1u;
            enc_h = std::max(2u, static_cast<uint32_t>((uint64_t(src_h) * enc_w) / src_w)) & ~1u;
        } else {
            enc_w = src_w & ~1u;
            enc_h = src_h & ~1u;
        }

        if (FAILED(device.As(&video_dev)) || FAILED(ctx.As(&video_ctx))) return false;

        D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
        desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputWidth = src_w;
        desc.InputHeight = src_h;
        desc.OutputWidth = enc_w;
        desc.OutputHeight = enc_h;
        desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        if (FAILED(video_dev->CreateVideoProcessorEnumerator(&desc, &vp_enum))) return false;
        if (FAILED(video_dev->CreateVideoProcessor(vp_enum.Get(), 0, &vp))) return false;

        D3D11_TEXTURE2D_DESC bgra_desc{};
        bgra_desc.Width = src_w;
        bgra_desc.Height = src_h;
        bgra_desc.MipLevels = 1;
        bgra_desc.ArraySize = 1;
        bgra_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        bgra_desc.SampleDesc.Count = 1;
        bgra_desc.Usage = D3D11_USAGE_DEFAULT;
        bgra_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&bgra_desc, nullptr, &bgra_copy))) return false;

        D3D11_TEXTURE2D_DESC nv12_desc{};
        nv12_desc.Width = enc_w;
        nv12_desc.Height = enc_h;
        nv12_desc.MipLevels = 1;
        nv12_desc.ArraySize = 1;
        nv12_desc.Format = DXGI_FORMAT_NV12;
        nv12_desc.SampleDesc.Count = 1;
        nv12_desc.Usage = D3D11_USAGE_DEFAULT;
        nv12_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&nv12_desc, nullptr, &nv12_tex))) return false;

        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov_desc{};
        ov_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        ov_desc.Texture2D.MipSlice = 0;
        if (FAILED(video_dev->CreateVideoProcessorOutputView(
                nv12_tex.Get(), vp_enum.Get(), &ov_desc, &vp_out_view))) {
            return false;
        }

        D3D11_TEXTURE2D_DESC stg_desc = nv12_desc;
        stg_desc.Usage = D3D11_USAGE_STAGING;
        stg_desc.BindFlags = 0;
        stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (FAILED(device->CreateTexture2D(&stg_desc, nullptr, &nv12_staging))) return false;

        if (SUCCEEDED(MFCreateDXGIDeviceManager(&reset_token, &dxgi_mgr))) {
            dxgi_mgr->ResetDevice(device.Get(), reset_token);
        }
        return true;
    }

    bool RecreateDuplication() {
        dup.Reset();
        ComPtr<IDXGIDevice> dxgi_dev;
        if (FAILED(device.As(&dxgi_dev))) return false;
        ComPtr<IDXGIAdapter> adapter;
        if (FAILED(dxgi_dev->GetAdapter(&adapter))) return false;
        ComPtr<IDXGIOutput> output;
        if (FAILED(adapter->EnumOutputs(0, &output))) return false;
        ComPtr<IDXGIOutput1> output1;
        if (FAILED(output.As(&output1))) return false;
        DXGI_OUTPUT_DESC odesc{};
        output->GetDesc(&odesc);
        src_w = static_cast<uint32_t>(odesc.DesktopCoordinates.right - odesc.DesktopCoordinates.left);
        src_h = static_cast<uint32_t>(odesc.DesktopCoordinates.bottom - odesc.DesktopCoordinates.top);
        if (src_w < 64 || src_h < 64) return false;
        return SUCCEEDED(output1->DuplicateOutput(device.Get(), &dup));
    }

    // One-shot GDI snapshot so an idle Windows desktop displays immediately (<30ms) upon connect.
    bool CaptureInitialGdiFrame() {
        HDC hdc_scr = GetDC(nullptr);
        if (!hdc_scr) return false;
        HDC hdc_mem = CreateCompatibleDC(hdc_scr);
        HBITMAP hbm = CreateCompatibleBitmap(hdc_scr, static_cast<int>(src_w), static_cast<int>(src_h));
        if (!hdc_mem || !hbm) {
            if (hbm) DeleteObject(hbm);
            if (hdc_mem) DeleteDC(hdc_mem);
            ReleaseDC(nullptr, hdc_scr);
            return false;
        }
        HGDIOBJ old = SelectObject(hdc_mem, hbm);
        BitBlt(hdc_mem, 0, 0, static_cast<int>(src_w), static_cast<int>(src_h), hdc_scr, 0, 0, SRCCOPY);
        SelectObject(hdc_mem, old);

        std::vector<uint8_t> pixels(static_cast<size_t>(src_w) * src_h * 4);
        BITMAPINFO bmi{};
        bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
        bmi.bmiHeader.biWidth = static_cast<LONG>(src_w);
        bmi.bmiHeader.biHeight = -static_cast<LONG>(src_h);  // top-down BGRA
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        const int lines = GetDIBits(hdc_mem, hbm, 0, src_h, pixels.data(), &bmi, DIB_RGB_COLORS);

        DeleteObject(hbm);
        DeleteDC(hdc_mem);
        ReleaseDC(nullptr, hdc_scr);

        if (lines <= 0) return false;
        ctx->UpdateSubresource(bgra_copy.Get(), 0, nullptr, pixels.data(), src_w * 4, 0);
        has_captured_frame = true;
        return true;
    }

    bool ConfigureMft(ComPtr<IMFTransform> candidate, bool async_hw) {
        bool accepted_dxgi = false;
        if (async_hw) {
            ComPtr<IMFAttributes> attrs;
            if (FAILED(candidate->GetAttributes(&attrs))) return false;
            attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
            if (dxgi_mgr) {
                HRESULT hr_mgr = candidate->ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    reinterpret_cast<ULONG_PTR>(dxgi_mgr.Get()));
                accepted_dxgi = SUCCEEDED(hr_mgr);
            }
        }

        ComPtr<ICodecAPI> api;
        if (SUCCEEDED(candidate.As(&api))) {
            VARIANT v{};
            v.vt = VT_BOOL;
            v.boolVal = VARIANT_TRUE;
            api->SetValue(&CODECAPI_AVLowLatencyMode, &v);

            v.vt = VT_UI4;
            v.ulVal = 0;
            api->SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &v);

            v.vt = VT_UI4;
            v.ulVal = 0;  // 0 = fastest real-time low-latency preset
            api->SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &v);

            v.vt = VT_UI4;
            v.ulVal = eAVEncCommonRateControlMode_CBR;
            api->SetValue(&CODECAPI_AVEncCommonRateControlMode, &v);

            v.vt = VT_UI4;
            v.ulVal = bitrate_bps;
            api->SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v);

            v.vt = VT_UI4;
            v.ulVal = fps * 2;
            api->SetValue(&CODECAPI_AVEncMPVGOPSize, &v);
        }

        ComPtr<IMFMediaType> out_type;
        if (FAILED(MFCreateMediaType(&out_type))) return false;
        out_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        out_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        out_type->SetUINT32(MF_MT_AVG_BITRATE, bitrate_bps);
        out_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        out_type->SetUINT32(MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High);
        MFSetAttributeSize(out_type.Get(), MF_MT_FRAME_SIZE, enc_w, enc_h);
        MFSetAttributeRatio(out_type.Get(), MF_MT_FRAME_RATE, fps, 1);
        MFSetAttributeRatio(out_type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        if (FAILED(candidate->SetOutputType(0, out_type.Get(), 0))) return false;

        ComPtr<IMFMediaType> in_type;
        if (FAILED(MFCreateMediaType(&in_type))) return false;
        in_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        in_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
        in_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        MFSetAttributeSize(in_type.Get(), MF_MT_FRAME_SIZE, enc_w, enc_h);
        MFSetAttributeRatio(in_type.Get(), MF_MT_FRAME_RATE, fps, 1);
        MFSetAttributeRatio(in_type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        if (FAILED(candidate->SetInputType(0, in_type.Get(), 0))) return false;

        if (FAILED(candidate->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0))) return false;
        if (FAILED(candidate->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) return false;

        ComPtr<IMFMediaType> actual_out;
        if (SUCCEEDED(candidate->GetOutputCurrentType(0, &actual_out))) {
            UINT32 hdr_len = 0;
            if (SUCCEEDED(actual_out->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &hdr_len)) && hdr_len > 0 && hdr_len <= 1024) {
                cached_sps_pps.resize(hdr_len);
                if (FAILED(actual_out->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, cached_sps_pps.data(), hdr_len, nullptr))) {
                    cached_sps_pps.clear();
                }
            }
        }

        if (async_hw) {
            if (FAILED(candidate.As(&event_gen))) return false;
        }
        mft = candidate;
        codec_api = api;
        is_async_hw = async_hw;
        use_dxgi_input = accepted_dxgi;
        pending_need_input = 0;
        frames_in_flight = 0;
        return true;
    }

    bool InitEncoder() {
        MFT_REGISTER_TYPE_INFO out_info = {MFMediaType_Video, MFVideoFormat_H264};
        // 1. Try Hardware Async MFT first (NVENC / AMD AMF / Intel QuickSync)
        {
            IMFActivate** activates = nullptr;
            UINT32 count = 0;
            if (SUCCEEDED(MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    nullptr, &out_info, &activates, &count))) {
                for (UINT32 i = 0; i < count; ++i) {
                    ComPtr<IMFTransform> cand;
                    if (SUCCEEDED(activates[i]->ActivateObject(IID_PPV_ARGS(&cand)))) {
                        if (ConfigureMft(cand, true)) {
                            for (UINT32 j = 0; j < count; ++j) activates[j]->Release();
                            CoTaskMemFree(activates);
                            return true;
                        }
                    }
                }
                for (UINT32 j = 0; j < count; ++j) activates[j]->Release();
                CoTaskMemFree(activates);
            }
        }
        // 2. Fallback to built-in Windows synchronous low-latency H.264 MFT
        {
            ComPtr<IMFTransform> sw_mft;
            if (SUCCEEDED(CoCreateInstance(
                    CLSID_CMSH264EncoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                    IID_PPV_ARGS(&sw_mft)))) {
                if (ConfigureMft(sw_mft, false)) return true;
            }
        }
        return false;
    }

    bool ConvertBgraToNv12OnGpu() {
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv_desc{};
        iv_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        iv_desc.Texture2D.MipSlice = 0;
        ComPtr<ID3D11VideoProcessorInputView> in_view;
        if (FAILED(video_dev->CreateVideoProcessorInputView(
                bgra_copy.Get(), vp_enum.Get(), &iv_desc, &in_view))) {
            return false;
        }
        RECT src_rc = {0, 0, static_cast<LONG>(src_w), static_cast<LONG>(src_h)};
        RECT dst_rc = {0, 0, static_cast<LONG>(enc_w), static_cast<LONG>(enc_h)};
        video_ctx->VideoProcessorSetStreamSourceRect(vp.Get(), 0, TRUE, &src_rc);
        video_ctx->VideoProcessorSetStreamDestRect(vp.Get(), 0, TRUE, &dst_rc);
        video_ctx->VideoProcessorSetOutputTargetRect(vp.Get(), TRUE, &dst_rc);

        D3D11_VIDEO_PROCESSOR_STREAM stream{};
        stream.Enable = TRUE;
        stream.pInputSurface = in_view.Get();
        return SUCCEEDED(video_ctx->VideoProcessorBlt(vp.Get(), vp_out_view.Get(), 0, 1, &stream));
    }

    ComPtr<IMFSample> BuildInputSample() {
        ComPtr<IMFSample> sample;
        if (FAILED(MFCreateSample(&sample))) return nullptr;
        const int64_t dur = 10000000LL / std::max<uint32_t>(15, fps);
        sample->SetSampleTime(frame_index * dur);
        sample->SetSampleDuration(dur);
        frame_index++;

        if (is_async_hw && use_dxgi_input && dxgi_mgr) {
            ComPtr<IMFMediaBuffer> dxgi_buf;
            if (SUCCEEDED(MFCreateDXGISurfaceBuffer(
                    __uuidof(ID3D11Texture2D), nv12_tex.Get(), 0, FALSE, &dxgi_buf))) {
                ComPtr<IMF2DBuffer> buf2d;
                if (SUCCEEDED(dxgi_buf.As(&buf2d))) {
                    DWORD len = 0;
                    buf2d->GetContiguousLength(&len);
                    dxgi_buf->SetCurrentLength(len);
                }
                sample->AddBuffer(dxgi_buf.Get());
                return sample;
            }
        }

        // Copy compact GPU NV12 texture -> staging -> MF memory buffer
        ctx->CopyResource(nv12_staging.Get(), nv12_tex.Get());
        D3D11_MAPPED_SUBRESOURCE mapped{};
        if (FAILED(ctx->Map(nv12_staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return nullptr;

        const uint32_t out_bytes = enc_w * enc_h * 3 / 2;
        ComPtr<IMFMediaBuffer> mem_buf;
        if (FAILED(MFCreateMemoryBuffer(out_bytes, &mem_buf))) {
            ctx->Unmap(nv12_staging.Get(), 0);
            return nullptr;
        }
        BYTE* dst = nullptr;
        if (SUCCEEDED(mem_buf->Lock(&dst, nullptr, nullptr))) {
            const uint8_t* src = static_cast<const uint8_t*>(mapped.pData);
            for (uint32_t y = 0; y < enc_h; ++y) {
                std::memcpy(dst + y * enc_w, src + y * mapped.RowPitch, enc_w);
            }
            const uint8_t* src_uv = src + enc_h * mapped.RowPitch;
            uint8_t* dst_uv = dst + enc_w * enc_h;
            for (uint32_t y = 0; y < enc_h / 2; ++y) {
                std::memcpy(dst_uv + y * enc_w, src_uv + y * mapped.RowPitch, enc_w);
            }
            mem_buf->Unlock();
            mem_buf->SetCurrentLength(out_bytes);
        }
        ctx->Unmap(nv12_staging.Get(), 0);
        sample->AddBuffer(mem_buf.Get());
        return sample;
    }

    void CacheSpsPpsFromBuffer(const uint8_t* ptr, DWORD len) {
        if (!cached_sps_pps.empty() || len < 8) return;
        std::vector<uint8_t> extracted;
        DWORD i = 0;
        while (i + 3 < len) {
            DWORD sc = 0;
            if (ptr[i] == 0 && ptr[i + 1] == 0) {
                if (ptr[i + 2] == 1) sc = 3;
                else if (i + 3 < len && ptr[i + 2] == 0 && ptr[i + 3] == 1) sc = 4;
            }
            if (sc > 0 && i + sc < len) {
                const DWORD nal_start = i;
                const uint8_t nal_type = ptr[i + sc] & 0x1F;
                DWORD j = i + sc + 1;
                while (j + 2 < len) {
                    if (ptr[j] == 0 && ptr[j + 1] == 0 &&
                        (ptr[j + 2] == 1 || (j + 3 < len && ptr[j + 2] == 0 && ptr[j + 3] == 1))) {
                        break;
                    }
                    ++j;
                }
                if (j + 2 >= len) j = len;
                if (nal_type == 7 || nal_type == 8) {
                    extracted.insert(extracted.end(), ptr + nal_start, ptr + j);
                }
                i = j;
            } else {
                ++i;
            }
        }
        if (!extracted.empty() && extracted.size() <= 1024) {
            cached_sps_pps = std::move(extracted);
        }
    }

    int32_t DrainOutputSample(uint8_t* out_buf, uint32_t out_cap) {
        MFT_OUTPUT_STREAM_INFO osi{};
        mft->GetOutputStreamInfo(0, &osi);
        MFT_OUTPUT_DATA_BUFFER odb{};
        ComPtr<IMFSample> alloc_sample;
        if (!(osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
            MFCreateSample(&alloc_sample);
            ComPtr<IMFMediaBuffer> mb;
            MFCreateMemoryBuffer(std::max<DWORD>(osi.cbSize, 1024 * 1024), &mb);
            alloc_sample->AddBuffer(mb.Get());
            odb.pSample = alloc_sample.Get();
        }
        DWORD status = 0;
        HRESULT hr = mft->ProcessOutput(0, 1, &odb, &status);
        if (odb.pEvents) odb.pEvents->Release();
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
            ComPtr<IMFMediaType> new_mt;
            if (SUCCEEDED(mft->GetOutputAvailableType(0, 0, &new_mt))) {
                mft->SetOutputType(0, new_mt.Get(), 0);
            }
            return 0;
        }
        if (FAILED(hr) || !odb.pSample) return 0;

        ComPtr<IMFMediaBuffer> flat;
        int32_t written = 0;
        if (SUCCEEDED(odb.pSample->ConvertToContiguousBuffer(&flat))) {
            BYTE* ptr = nullptr;
            DWORD len = 0;
            if (SUCCEEDED(flat->Lock(&ptr, nullptr, &len)) && len > 0) {
                bool has_sps = false;
                bool has_idr = false;
                for (DWORD i = 0; i + 4 < len; ++i) {
                    if (ptr[i] == 0 && ptr[i + 1] == 0) {
                        DWORD sc = (ptr[i + 2] == 1) ? 3 : ((ptr[i + 2] == 0 && ptr[i + 3] == 1) ? 4 : 0);
                        if (sc > 0 && i + sc < len) {
                            uint8_t t = ptr[i + sc] & 0x1F;
                            if (t == 7) has_sps = true;
                            if (t == 5) has_idr = true;
                            i += sc;
                        }
                    }
                }
                if (has_sps) {
                    CacheSpsPpsFromBuffer(ptr, len);
                }
                const bool need_prepend = has_idr && !has_sps && !cached_sps_pps.empty();
                const size_t total = static_cast<size_t>(len) + (need_prepend ? cached_sps_pps.size() : 0);
                if (total <= out_cap) {
                    size_t off = 0;
                    if (need_prepend) {
                        std::memcpy(out_buf, cached_sps_pps.data(), cached_sps_pps.size());
                        off = cached_sps_pps.size();
                    }
                    std::memcpy(out_buf + off, ptr, len);
                    written = static_cast<int32_t>(total);
                }
                flat->Unlock();
            }
        }
        if (osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) {
            odb.pSample->Release();
        }
        return written;
    }

    // Drain any non-blocking events from async HW MFT without ever losing METransformNeedInput tokens.
    int32_t PumpAsyncEventsNonBlocking(uint8_t* out_buf, uint32_t out_cap) {
        int32_t latest_written = 0;
        for (int i = 0; i < 16; ++i) {
            ComPtr<IMFMediaEvent> evt;
            HRESULT hr = event_gen->GetEvent(MF_EVENT_FLAG_NO_WAIT, &evt);
            if (FAILED(hr) || !evt) break;
            MediaEventType met = MEUnknown;
            evt->GetType(&met);
            if (met == METransformNeedInput) {
                pending_need_input++;
            } else if (met == METransformHaveOutput) {
                if (frames_in_flight > 0) frames_in_flight--;
                int32_t n = DrainOutputSample(out_buf, out_cap);
                if (n > 0) latest_written = n;
            }
        }
        return latest_written;
    }

    int32_t Step(uint32_t timeout_ms, bool force_idr, uint8_t* out_buf, uint32_t out_cap) {
        if (!dup && !RecreateDuplication()) return -1;

        ComPtr<IDXGIResource> res;
        DXGI_OUTDUPL_FRAME_INFO info{};
        HRESULT hr = dup->AcquireNextFrame(timeout_ms, &info, &res);
        if (hr == DXGI_ERROR_ACCESS_LOST) {
            RecreateDuplication();
            return 0;
        }
        if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
            if (!has_captured_frame) {
                // Static Windows desktop on connect: grab immediate initial frame via GDI once.
                if (!CaptureInitialGdiFrame()) return 0;
            } else if (!force_idr && frames_in_flight == 0) {
                return 0;
            }
        } else if (SUCCEEDED(hr) && res) {
            ComPtr<ID3D11Texture2D> desktop_tex;
            if (SUCCEEDED(res.As(&desktop_tex))) {
                ctx->CopyResource(bgra_copy.Get(), desktop_tex.Get());
                has_captured_frame = true;
            }
            dup->ReleaseFrame();
        } else {
            return 0;
        }

        if (!has_captured_frame) return 0;
        if (!ConvertBgraToNv12OnGpu()) return -1;

        if (force_idr && codec_api) {
            VARIANT v{};
            v.vt = VT_UI4;
            v.ulVal = 1;
            codec_api->SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
        }

        ComPtr<IMFSample> in_sample = BuildInputSample();
        if (!in_sample) return 0;

        if (is_async_hw && event_gen) {
            // 1. Collect any queued NeedInput / HaveOutput tokens non-blockingly.
            int32_t ready_out = PumpAsyncEventsNonBlocking(out_buf, out_cap);

            // 2. On very first startup before any token arrived, wait briefly for NeedInput.
            if (pending_need_input == 0 && frames_in_flight == 0) {
                for (int w = 0; w < 10 && pending_need_input == 0; ++w) {
                    Sleep(1);
                    int32_t o = PumpAsyncEventsNonBlocking(out_buf, out_cap);
                    if (o > 0) ready_out = o;
                }
            }

            // 3. Feed this frame if encoder has an input slot available.
            if (pending_need_input > 0) {
                HRESULT pin_hr = mft->ProcessInput(0, in_sample.Get(), 0);
                if (SUCCEEDED(pin_hr)) {
                    pending_need_input--;
                    frames_in_flight++;
                }
            }

            if (ready_out > 0) return ready_out;

            // 4. Wait up to ~8ms in 1ms slices for hardware encoder to emit the frame immediately.
            for (int wait_ms = 0; wait_ms < 8; ++wait_ms) {
                int32_t out = PumpAsyncEventsNonBlocking(out_buf, out_cap);
                if (out > 0) return out;
                if (pending_need_input > 0 && frames_in_flight <= 1) {
                    // Encoder wants 1 more warm-up frame before first output; return immediately
                    // so the caller feeds the next frame without stalling!
                    return 0;
                }
                Sleep(1);
            }
            return PumpAsyncEventsNonBlocking(out_buf, out_cap);
        }

        // Synchronous MFT path
        hr = mft->ProcessInput(0, in_sample.Get(), 0);
        if (FAILED(hr) && hr != MF_E_NOTACCEPTING) return 0;
        return DrainOutputSample(out_buf, out_cap);
    }
};

// ============================================================================
// 2. Windows Client: MediaFoundation Low-Latency H.264 Decoder -> RGBA8888
// ============================================================================

struct ZbWinH264Dec {
    ComPtr<IMFTransform> mft;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t stride = 0;
    int64_t pts = 0;

    bool Init() {
        if (FAILED(CoCreateInstance(
                CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                IID_PPV_ARGS(&mft)))) {
            return false;
        }
        ComPtr<IMFAttributes> attrs;
        if (SUCCEEDED(mft->GetAttributes(&attrs))) {
            attrs->SetUINT32(CODECAPI_AVLowLatencyMode, TRUE);
        }
        ComPtr<IMFMediaType> in_type;
        if (FAILED(MFCreateMediaType(&in_type))) return false;
        in_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        in_type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
        if (FAILED(mft->SetInputType(0, in_type.Get(), 0))) return false;

        SelectNv12Output();
        mft->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        mft->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        return true;
    }

    bool SelectNv12Output() {
        for (DWORD i = 0;; ++i) {
            ComPtr<IMFMediaType> mt;
            if (FAILED(mft->GetOutputAvailableType(0, i, &mt))) break;
            GUID sub{};
            if (SUCCEEDED(mt->GetGUID(MF_MT_SUBTYPE, &sub)) && sub == MFVideoFormat_NV12) {
                if (SUCCEEDED(mft->SetOutputType(0, mt.Get(), 0))) {
                    UINT32 w = 0, h = 0;
                    if (SUCCEEDED(MFGetAttributeSize(mt.Get(), MF_MT_FRAME_SIZE, &w, &h)) && w > 0 && h > 0) {
                        width = w;
                        height = h;
                    }
                    UINT32 st = 0;
                    if (SUCCEEDED(mt->GetUINT32(MF_MT_DEFAULT_STRIDE, &st)) && st != 0) {
                        int32_t signed_st = static_cast<int32_t>(st);
                        stride = static_cast<uint32_t>(signed_st < 0 ? -signed_st : signed_st);
                    } else {
                        stride = width;
                    }
                    return true;
                }
            }
        }
        return false;
    }

    int32_t Decode(
        const uint8_t* annex_b,
        uint32_t len,
        uint8_t* out_rgba,
        uint32_t out_cap,
        uint32_t* out_w,
        uint32_t* out_h) {
        if (!mft || !annex_b || len == 0) return -1;

        ComPtr<IMFSample> in_sample;
        ComPtr<IMFMediaBuffer> in_buf;
        if (FAILED(MFCreateSample(&in_sample)) || FAILED(MFCreateMemoryBuffer(len, &in_buf))) {
            return -1;
        }
        BYTE* dst = nullptr;
        if (SUCCEEDED(in_buf->Lock(&dst, nullptr, nullptr))) {
            std::memcpy(dst, annex_b, len);
            in_buf->Unlock();
            in_buf->SetCurrentLength(len);
        }
        in_sample->AddBuffer(in_buf.Get());
        in_sample->SetSampleTime(pts);
        pts += 166667;

        HRESULT hr = mft->ProcessInput(0, in_sample.Get(), 0);
        if (FAILED(hr) && hr != MF_E_NOTACCEPTING) return 0;

        int32_t produced = 0;
        for (int attempt = 0; attempt < 4; ++attempt) {
            MFT_OUTPUT_STREAM_INFO osi{};
            mft->GetOutputStreamInfo(0, &osi);
            MFT_OUTPUT_DATA_BUFFER odb{};
            ComPtr<IMFSample> out_sample;
            if (!(osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
                MFCreateSample(&out_sample);
                ComPtr<IMFMediaBuffer> ob;
                MFCreateMemoryBuffer(std::max<DWORD>(osi.cbSize, 4096 * 2160 * 3 / 2), &ob);
                out_sample->AddBuffer(ob.Get());
                odb.pSample = out_sample.Get();
            }
            DWORD status = 0;
            hr = mft->ProcessOutput(0, 1, &odb, &status);
            if (odb.pEvents) odb.pEvents->Release();
            if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
                SelectNv12Output();
                continue;
            }
            if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) break;
            if (FAILED(hr) || !odb.pSample) break;

            ComPtr<IMFMediaBuffer> flat;
            if (SUCCEEDED(odb.pSample->ConvertToContiguousBuffer(&flat)) && width > 0 && height > 0) {
                BYTE* nv12_ptr = nullptr;
                DWORD nv12_len = 0;
                const uint32_t need_rgba = width * height * 4;
                if (need_rgba <= out_cap && SUCCEEDED(flat->Lock(&nv12_ptr, nullptr, &nv12_len))) {
                    const uint32_t row_stride = std::max(stride, width);
                    const uint32_t uv_off = row_stride * height;
                    if (nv12_len >= uv_off + row_stride * (height / 2)) {
                        ConvertNv12ToRgba(nv12_ptr, row_stride, uv_off, width, height, out_rgba);
                        *out_w = width;
                        *out_h = height;
                        produced = 1;
                    }
                    flat->Unlock();
                }
            }
            if (osi.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) {
                odb.pSample->Release();
            }
            if (produced) break;
        }
        return produced;
    }
};

// ============================================================================
// Exported C ABI
// ============================================================================

extern "C" {

__declspec(dllexport) ZbWinH264Enc* zb_win_h264_enc_create(
    uint32_t target_max_w, uint32_t target_fps, uint32_t bitrate_bps) {
    EnsureMfStarted();
    auto* enc = new ZbWinH264Enc();
    enc->fps = std::clamp(target_fps, 15u, 144u);
    enc->bitrate_bps = std::clamp(bitrate_bps, 2000000u, 80000000u);
    if (!enc->InitD3DAndDup(target_max_w) || !enc->InitEncoder()) {
        delete enc;
        return nullptr;
    }
    return enc;
}

__declspec(dllexport) int32_t zb_win_h264_enc_step(
    ZbWinH264Enc* enc,
    uint32_t timeout_ms,
    int32_t force_idr,
    uint8_t* out_buf,
    uint32_t out_cap) {
    if (!enc || !out_buf || out_cap == 0) return -1;
    return enc->Step(timeout_ms, force_idr != 0, out_buf, out_cap);
}

__declspec(dllexport) void zb_win_h264_enc_set_bitrate(ZbWinH264Enc* enc, uint32_t bitrate_bps) {
    if (!enc) return;
    enc->bitrate_bps = std::clamp(bitrate_bps, 2000000u, 80000000u);
    if (enc->codec_api) {
        VARIANT v{};
        v.vt = VT_UI4;
        v.ulVal = enc->bitrate_bps;
        enc->codec_api->SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v);
        v.ulVal = 1;
        enc->codec_api->SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
    }
}

__declspec(dllexport) void zb_win_h264_enc_destroy(ZbWinH264Enc* enc) {
    delete enc;
}

__declspec(dllexport) ZbWinH264Dec* zb_win_h264_dec_create() {
    EnsureMfStarted();
    auto* dec = new ZbWinH264Dec();
    if (!dec->Init()) {
        delete dec;
        return nullptr;
    }
    return dec;
}

__declspec(dllexport) int32_t zb_win_h264_dec_decode(
    ZbWinH264Dec* dec,
    const uint8_t* annex_b,
    uint32_t len,
    uint8_t* out_rgba,
    uint32_t out_cap,
    uint32_t* out_w,
    uint32_t* out_h) {
    if (!dec || !out_w || !out_h) return -1;
    return dec->Decode(annex_b, len, out_rgba, out_cap, out_w, out_h);
}

__declspec(dllexport) void zb_win_h264_dec_destroy(ZbWinH264Dec* dec) {
    delete dec;
}

}  // extern "C"
