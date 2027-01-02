#include "zb_av_internal.h"

#ifdef _WIN32

#include <dcomp.h>
#include <dxva.h>

#include <algorithm>
#include <array>
#include <new>

namespace {

using zb::win::av::ZbComPtr;
using zb::win::av::ZbComScope;
using zb::win::av::ZbHresultToStatus;

constexpr uint32_t kDpbPoolSize = 4;
constexpr uint32_t kMaxNalSlices = 32;

// Dynamic D3DCompile typedef (inbox d3dcompiler_47.dll, zero static lib required).
struct ZbId3dBlob : IUnknown {
    virtual void* STDMETHODCALLTYPE GetBufferPointer() = 0;
    virtual SIZE_T STDMETHODCALLTYPE GetBufferSize() = 0;
};

using PfnD3dCompile = HRESULT(WINAPI*)(
    LPCVOID pSrcData,
    SIZE_T SrcDataSize,
    LPCSTR pSourceName,
    const void* pDefines,
    void* pInclude,
    LPCSTR pEntrypoint,
    LPCSTR pTarget,
    UINT Flags1,
    UINT Flags2,
    ZbId3dBlob** ppCode,
    ZbId3dBlob** ppErrorMsgs
);

constexpr char kFullscreenVsHlsl[] = R"(
struct VsOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};
VsOut main(uint vid : SV_VertexID) {
    VsOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv  = uv;
    return o;
}
)";

constexpr char kNv12ToRgbaPsHlsl[] = R"(
Texture2DArray<float>  texY  : register(t0);
Texture2DArray<float2> texUV : register(t1);
SamplerState           samp  : register(s0);

cbuffer ToneMapCb : register(b0) {
    uint  is_hdr_pq;
    uint  tonemap_op;      // 0 = bypass/passthrough, 1 = ACES Filmic, 2 = Extended Reinhard
    float sdr_target_nits; // e.g. 203.0
    float source_peak_nits;// e.g. 1000.0
};

struct PsIn {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

float3 PqEotfNits(float3 pq) {
    const float m1 = 2610.0 / 16384.0;
    const float m2 = 2523.0 / 32.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = 2413.0 / 128.0;
    const float c3 = 2392.0 / 128.0;
    float3 e = saturate(pq);
    float3 ep = pow(max(e, 1e-6), 1.0 / m2);
    float3 num = max(ep - c1, 0.0);
    float3 den = max(c2 - c3 * ep, 1e-6);
    float3 lin = pow(num / den, 1.0 / m1);
    return clamp(lin * 10000.0, 0.0, 10000.0);
}

float3 Bt2020ToBt709Linear(float3 rgb2020) {
    float3 r;
    r.x =  1.6604910 * rgb2020.x - 0.5876411 * rgb2020.y - 0.0728499 * rgb2020.z;
    r.y = -0.1245505 * rgb2020.x + 1.1328999 * rgb2020.y - 0.0083494 * rgb2020.z;
    r.z = -0.0181508 * rgb2020.x - 0.1005789 * rgb2020.y + 1.1187297 * rgb2020.z;
    return max(r, 0.0);
}

float3 ToneMapAcesFilmic(float3 x) {
    const float a = 2.51;
    const float b = 0.03;
    const float c = 2.43;
    const float d = 0.59;
    const float e = 0.14;
    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
}

float3 ToneMapReinhard(float3 x, float white_point) {
    float wp = max(white_point, 1.0);
    float inv_wp2 = 1.0 / (wp * wp);
    return saturate((x * (1.0 + x * inv_wp2)) / (1.0 + x));
}

float3 LinearToBt709Oetf(float3 lin) {
    float3 c = saturate(lin);
    float3 lo = 4.5 * c;
    float3 hi = 1.099 * pow(max(c, 1e-6), 0.45) - 0.099;
    return saturate(lerp(hi, lo, step(c, float3(0.018, 0.018, 0.018))));
}

float4 main(PsIn input) : SV_TARGET {
    float3 uvw = float3(input.uv, 0.0);
    float y    = texY.Sample(samp, uvw);
    float2 uv  = texUV.Sample(samp, uvw);

    float yc = 1.16438356 * (y - 0.06274510);
    float u  = uv.x - 0.5;
    float v  = uv.y - 0.5;

    if (is_hdr_pq != 0u) {
        // BT.2020 limited-range YCbCr -> PQ RGB2020
        float3 pq_rgb = saturate(float3(
            yc + 1.6786741 * v,
            yc - 0.1873261 * u - 0.6504243 * v,
            yc + 2.1417723 * u
        ));
        if (tonemap_op == 0u) {
            // Native HDR10 P010 passthrough to BT.2020 PQ swapchain
            return float4(pq_rgb, 1.0);
        }
        float sdr_ref = max(sdr_target_nits, 80.0);
        float3 lin2020 = PqEotfNits(pq_rgb) / sdr_ref;
        float3 lin709 = Bt2020ToBt709Linear(lin2020);
        float3 mapped = (tonemap_op == 2u)
            ? ToneMapReinhard(lin709, max(source_peak_nits / sdr_ref, 1.0))
            : ToneMapAcesFilmic(lin709);
        return float4(LinearToBt709Oetf(mapped), 1.0);
    }

    // BT.709 limited-range YUV -> RGB
    float r = yc + 1.79274107 * v;
    float g = yc - 0.21324861 * u - 0.53290933 * v;
    float b = yc + 2.11240179 * u;
    return float4(saturate(float3(r, g, b)), 1.0);
}
)";

struct alignas(16) ToneMapCbData {
    uint32_t is_hdr_pq = 0;
    uint32_t tonemap_op = 1;  // 0 = bypass, 1 = ACES Filmic, 2 = Reinhard
    float sdr_target_nits = 203.0f;
    float source_peak_nits = 1000.0f;
};

constexpr uint32_t kMaxConsecutiveTdrRebuilds = 3;

struct NalSliceRange {
    uint32_t offset;
    uint32_t length;
    uint8_t nal_type;
};

struct ParsedAccessUnit {
    std::array<NalSliceRange, kMaxNalSlices> slices{};
    uint32_t slice_count = 0;
    bool is_idr = false;
    bool has_sps = false;
    bool has_pps = false;
    bool sps_is_10bit = false;
    bool sps_is_hdr_pq = false;
};

// Zero-allocation Annex-B RBSP bit reader (strips 0x00 0x00 0x03 emulation prevention bytes).
class ZbRbspBitReader {
public:
    ZbRbspBitReader(const uint8_t* data, size_t len) noexcept : data_(data), len_(len) {}

    bool ReadBit(uint32_t& out) noexcept {
        if (bit_rem_ == 0) {
            if (!LoadNextByte()) {
                return false;
            }
        }
        --bit_rem_;
        out = (cur_byte_ >> bit_rem_) & 1u;
        return true;
    }

    bool ReadBits(uint32_t n, uint32_t& out) noexcept {
        out = 0;
        for (uint32_t i = 0; i < n; ++i) {
            uint32_t b = 0;
            if (!ReadBit(b)) {
                return false;
            }
            out = (out << 1) | b;
        }
        return true;
    }

    bool SkipBits(uint32_t n) noexcept {
        for (uint32_t i = 0; i < n; ++i) {
            uint32_t b = 0;
            if (!ReadBit(b)) {
                return false;
            }
        }
        return true;
    }

    bool ReadUe(uint32_t& out) noexcept {
        uint32_t leading_zeros = 0;
        uint32_t b = 0;
        while (ReadBit(b) && b == 0) {
            ++leading_zeros;
            if (leading_zeros > 31) {
                return false;
            }
        }
        if (b == 0) {
            return false;
        }
        uint32_t suffix = 0;
        if (leading_zeros > 0 && !ReadBits(leading_zeros, suffix)) {
            return false;
        }
        out = ((1u << leading_zeros) - 1u) + suffix;
        return true;
    }

    bool SkipUe() noexcept {
        uint32_t dummy = 0;
        return ReadUe(dummy);
    }

private:
    bool LoadNextByte() noexcept {
        while (pos_ < len_) {
            const uint8_t byte = data_[pos_++];
            if (zero_run_ >= 2 && byte == 0x03) {
                zero_run_ = 0;
                continue;
            }
            zero_run_ = (byte == 0x00) ? (zero_run_ + 1u) : 0u;
            cur_byte_ = byte;
            bit_rem_ = 8;
            return true;
        }
        return false;
    }

    const uint8_t* data_ = nullptr;
    size_t len_ = 0;
    size_t pos_ = 0;
    uint32_t zero_run_ = 0;
    uint8_t cur_byte_ = 0;
    uint32_t bit_rem_ = 0;
};

// Parses HEVC SPS RBSP for Main10 (general_profile_idc == 2 / bit_depth >= 10) and VUI
// BT.2020 (colour_primaries == 9) / ST.2084 PQ (transfer_characteristics == 16).
void ParseHevcSpsHdrMetadata(const uint8_t* nal_ptr, size_t nal_len, bool& out_is_10bit, bool& out_is_hdr_pq) noexcept {
    if (nal_ptr == nullptr || nal_len <= 4) {
        return;
    }
    // Skip 2-byte HEVC NAL unit header.
    ZbRbspBitReader br(nal_ptr + 2, nal_len - 2);
    uint32_t vps_id = 0, max_sub_layers_m1 = 0, temporal_nesting = 0;
    if (!br.ReadBits(4, vps_id) || !br.ReadBits(3, max_sub_layers_m1) || !br.ReadBit(temporal_nesting)) {
        return;
    }
    if (max_sub_layers_m1 > 6) {
        return;
    }

    // profile_tier_level(1, max_sub_layers_m1)
    uint32_t prof_space = 0, tier_flag = 0, profile_idc = 0, compat_flags = 0;
    if (!br.ReadBits(2, prof_space) || !br.ReadBit(tier_flag) || !br.ReadBits(5, profile_idc) ||
        !br.ReadBits(32, compat_flags) || !br.SkipBits(48) || !br.SkipBits(8)) {
        return;
    }
    bool is_main10 = (profile_idc == 2u) || (((compat_flags >> 29) & 1u) != 0u && profile_idc != 1u);

    std::array<uint32_t, 8> sub_prof{};
    std::array<uint32_t, 8> sub_lvl{};
    for (uint32_t i = 0; i < max_sub_layers_m1; ++i) {
        if (!br.ReadBit(sub_prof[i]) || !br.ReadBit(sub_lvl[i])) {
            return;
        }
    }
    if (max_sub_layers_m1 > 0) {
        if (!br.SkipBits(2u * (8u - max_sub_layers_m1))) {
            return;
        }
    }
    for (uint32_t i = 0; i < max_sub_layers_m1; ++i) {
        if (sub_prof[i] != 0 && !br.SkipBits(88)) {
            return;
        }
        if (sub_lvl[i] != 0 && !br.SkipBits(8)) {
            return;
        }
    }

    uint32_t sps_id = 0, chroma_fmt = 0, pic_w = 0, pic_h = 0, conf_win = 0;
    if (!br.ReadUe(sps_id) || !br.ReadUe(chroma_fmt)) {
        return;
    }
    if (chroma_fmt == 3u && !br.SkipBits(1)) {
        return;
    }
    if (!br.ReadUe(pic_w) || !br.ReadUe(pic_h) || !br.ReadBit(conf_win)) {
        return;
    }
    if (conf_win != 0) {
        if (!br.SkipUe() || !br.SkipUe() || !br.SkipUe() || !br.SkipUe()) {
            return;
        }
    }

    uint32_t bd_luma_m8 = 0, bd_chroma_m8 = 0;
    if (!br.ReadUe(bd_luma_m8) || !br.ReadUe(bd_chroma_m8)) {
        return;
    }
    out_is_10bit = is_main10 || (bd_luma_m8 >= 2u) || (bd_chroma_m8 >= 2u);
    out_is_hdr_pq = out_is_10bit;

    // Best-effort walk to VUI colour_primaries / transfer_characteristics (Ref ITU-T H.265 7.3.2.2.1).
    uint32_t log2_max_poc_m4 = 0, sub_layer_ordering = 0;
    if (!br.ReadUe(log2_max_poc_m4) || !br.ReadBit(sub_layer_ordering)) {
        return;
    }
    const uint32_t start_i = sub_layer_ordering ? 0u : max_sub_layers_m1;
    for (uint32_t i = start_i; i <= max_sub_layers_m1; ++i) {
        if (!br.SkipUe() || !br.SkipUe() || !br.SkipUe()) {
            return;
        }
    }
    // log2_min_luma_cb..max_transform_hierarchy_depth_intra (6 ue(v)) + scaling_list_enabled_flag
    uint32_t scaling_list_en = 0;
    for (uint32_t k = 0; k < 6; ++k) {
        if (!br.SkipUe()) {
            return;
        }
    }
    if (!br.ReadBit(scaling_list_en)) {
        return;
    }
    if (scaling_list_en != 0) {
        uint32_t scaling_list_present = 0;
        if (!br.ReadBit(scaling_list_present) || scaling_list_present != 0) {
            return;  // Custom scaling lists: keep conservative Main10 detection above.
        }
    }
    uint32_t amp_en = 0, sao_en = 0, pcm_en = 0;
    if (!br.ReadBit(amp_en) || !br.ReadBit(sao_en) || !br.ReadBit(pcm_en)) {
        return;
    }
    if (pcm_en != 0) {
        if (!br.SkipBits(8) || !br.SkipUe() || !br.SkipUe() || !br.SkipBits(1)) {
            return;
        }
    }
    uint32_t num_st_rps = 0;
    if (!br.ReadUe(num_st_rps) || num_st_rps > 0u) {
        // Short-term RPS arrays vary; preserve Main10 detection if present.
        return;
    }
    uint32_t ltr_present = 0;
    if (!br.ReadBit(ltr_present)) {
        return;
    }
    if (ltr_present != 0) {
        uint32_t num_ltr = 0;
        if (!br.ReadUe(num_ltr)) {
            return;
        }
        for (uint32_t i = 0; i < num_ltr; ++i) {
            if (!br.SkipBits(log2_max_poc_m4 + 4u + 1u)) {
                return;
            }
        }
    }
    uint32_t tmpp_en = 0, strong_intra = 0, vui_present = 0;
    if (!br.ReadBit(tmpp_en) || !br.ReadBit(strong_intra) || !br.ReadBit(vui_present) || vui_present == 0) {
        return;
    }

    // VUI parameters: aspect_ratio, overscan, video_signal_type
    uint32_t ar_present = 0;
    if (!br.ReadBit(ar_present)) {
        return;
    }
    if (ar_present != 0) {
        uint32_t ar_idc = 0;
        if (!br.ReadBits(8, ar_idc)) {
            return;
        }
        if (ar_idc == 255u && !br.SkipBits(32)) {
            return;
        }
    }
    uint32_t overscan_present = 0;
    if (!br.ReadBit(overscan_present)) {
        return;
    }
    if (overscan_present != 0 && !br.SkipBits(1)) {
        return;
    }
    uint32_t video_sig_present = 0;
    if (!br.ReadBit(video_sig_present) || video_sig_present == 0) {
        return;
    }
    uint32_t vid_fmt = 0, full_rng = 0, colour_desc_present = 0;
    if (!br.ReadBits(3, vid_fmt) || !br.ReadBit(full_rng) || !br.ReadBit(colour_desc_present) ||
        colour_desc_present == 0) {
        return;
    }
    uint32_t colour_primaries = 0, transfer_chars = 0, matrix_coeffs = 0;
    if (!br.ReadBits(8, colour_primaries) || !br.ReadBits(8, transfer_chars) ||
        !br.ReadBits(8, matrix_coeffs)) {
        return;
    }
    // ITU-T H.273: transfer_characteristics == 16 (SMPTE ST 2084 PQ), colour_primaries == 9 (BT.2020)
    out_is_hdr_pq = (transfer_chars == 16u) || (colour_primaries == 9u && out_is_10bit);
}

bool IsStartCode(const uint8_t* p, size_t rem, size_t& sc_len) noexcept {
    if (rem >= 3 && p[0] == 0x00 && p[1] == 0x00 && p[2] == 0x01) {
        sc_len = 3;
        return true;
    }
    if (rem >= 4 && p[0] == 0x00 && p[1] == 0x00 && p[2] == 0x00 && p[3] == 0x01) {
        sc_len = 4;
        return true;
    }
    return false;
}

void ParseAnnexBAccessUnit(uint8_t codec, const uint8_t* data, size_t len, ParsedAccessUnit& out) noexcept {
    out.slice_count = 0;
    out.is_idr = false;
    out.has_sps = false;
    out.has_pps = false;
    out.sps_is_10bit = false;
    out.sps_is_hdr_pq = false;

    size_t pos = 0;
    size_t current_nal_start = 0;
    size_t current_sc_len = 0;
    bool in_nal = false;

    auto commit_nal = [&](size_t end_pos) noexcept {
        if (!in_nal || current_nal_start + current_sc_len >= end_pos) {
            return;
        }
        const uint8_t* nal_ptr = data + current_nal_start + current_sc_len;
        const size_t nal_len = end_pos - (current_nal_start + current_sc_len);
        const uint8_t hdr = nal_ptr[0];
        bool is_vcl = false;
        uint8_t nal_type = 0;
        if (codec == ZB_WIN_CODEC_H264) {
            nal_type = hdr & 0x1Fu;
            if (nal_type == 7) out.has_sps = true;
            if (nal_type == 8) out.has_pps = true;
            if (nal_type == 5) out.is_idr = true;
            is_vcl = (nal_type >= 1 && nal_type <= 5);
        } else {
            nal_type = (hdr >> 1) & 0x3Fu;
            if (nal_type == 33) {
                out.has_sps = true;
                ParseHevcSpsHdrMetadata(nal_ptr, nal_len, out.sps_is_10bit, out.sps_is_hdr_pq);
            }
            if (nal_type == 34) out.has_pps = true;
            if (nal_type == 19 || nal_type == 20) out.is_idr = true;
            is_vcl = (nal_type <= 31);
        }
        if (is_vcl && out.slice_count < kMaxNalSlices) {
            out.slices[out.slice_count++] = NalSliceRange{
                static_cast<uint32_t>(current_nal_start),
                static_cast<uint32_t>(end_pos - current_nal_start),
                nal_type,
            };
        }
    };

    while (pos < len) {
        size_t sc_len = 0;
        if (IsStartCode(data + pos, len - pos, sc_len)) {
            if (in_nal) {
                commit_nal(pos);
            }
            in_nal = true;
            current_nal_start = pos;
            current_sc_len = sc_len;
            pos += sc_len;
        } else {
            ++pos;
        }
    }
    if (in_nal) {
        commit_nal(len);
    }
}

bool SelectDecoderProfileGuid(uint8_t codec, bool is_10bit, GUID& out_guid) noexcept {
    switch (codec) {
        case ZB_WIN_CODEC_H264:
            out_guid = D3D11_DECODER_PROFILE_H264_VLD_NOFGT;
            return true;
        case ZB_WIN_CODEC_HEVC:
            out_guid = is_10bit ? D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10
                                : D3D11_DECODER_PROFILE_HEVC_VLD_MAIN;
            return true;
        default:
            return false;
    }
}

struct ZbWinRendererContext {
    ZbComScope com_scope{COINIT_MULTITHREADED};
    HWND hwnd = nullptr;
    uint32_t width = 0;
    uint32_t height = 0;

    // D3D11 + DXGI + DirectComposition
    ZbComPtr<ID3D11Device> device;
    ZbComPtr<ID3D11DeviceContext> context;
    ZbComPtr<IDXGIFactory2> dxgi_factory;
    ZbComPtr<IDXGISwapChain3> swap_chain;
    HANDLE waitable_object = nullptr;
    UINT swap_chain_flags = 0;
    UINT swap_chain_buffer_count = 3;
    DXGI_FORMAT swap_chain_format = DXGI_FORMAT_B8G8R8A8_UNORM;
    bool tearing_supported = false;
    bool using_hwnd_swapchain = false;

    ZbComPtr<IDCompositionDevice> dcomp_device;
    ZbComPtr<IDCompositionTarget> dcomp_target;
    ZbComPtr<IDCompositionVisual> video_visual;
    ZbComPtr<ID3D11RenderTargetView> backbuffer_rtv;

    // Zero-copy NV12/P010 -> RGBA + HDR10->SDR (ACES/Reinhard) shader pipeline
    HMODULE d3dcompiler_dll = nullptr;
    ZbComPtr<ID3D11VertexShader> vs;
    ZbComPtr<ID3D11PixelShader> ps;
    ZbComPtr<ID3D11SamplerState> linear_sampler;
    ZbComPtr<ID3D11Buffer> tonemap_cb;
    ToneMapCbData tonemap_params{};
    bool display_supports_hdr10 = false;
    bool swap_chain_hdr_colorspace_active = false;
    bool stream_is_10bit = false;
    bool stream_is_10bit_hdr = false;
    bool active_dec_is_10bit = false;
    uint32_t consecutive_tdr_rebuilds = 0;

    // D3D11VA hardware decoder + DPB texture array (DEPTH <= 1 present queue)
    ZbComPtr<ID3D11VideoDevice> video_device;
    ZbComPtr<ID3D11VideoContext> video_context;
    ZbComPtr<ID3D11VideoDecoder> video_decoder;
    uint8_t active_codec = 0;
    uint32_t dec_width = 0;
    uint32_t dec_height = 0;
    GUID dec_profile{};

    ZbComPtr<ID3D11Texture2D> dpb_array_tex;
    std::array<ZbComPtr<ID3D11VideoDecoderOutputView>, kDpbPoolSize> dec_views{};
    std::array<ZbComPtr<ID3D11ShaderResourceView>, kDpbPoolSize> y_srvs{};
    std::array<ZbComPtr<ID3D11ShaderResourceView>, kDpbPoolSize> uv_srvs{};
    uint32_t prev_dpb_idx = 0;
    bool have_prev_ref = false;

    // Fallback VideoProcessor if d3dcompiler_47.dll is unavailable
    ZbComPtr<ID3D11VideoProcessorEnumerator> vp_enum;
    ZbComPtr<ID3D11VideoProcessor> vp;
    std::array<ZbComPtr<ID3D11VideoProcessorInputView>, kDpbPoolSize> vp_in_views{};
    ZbComPtr<ID3D11VideoProcessorOutputView> vp_out_view;

    ParsedAccessUnit parsed_au{};

    ~ZbWinRendererContext() noexcept { Shutdown(); }

    void ReleaseBackbuffer() noexcept {
        vp_out_view.Reset();
        backbuffer_rtv.Reset();
        if (context) {
            context->ClearState();
            context->Flush();
        }
    }

    void ReleaseDecoder() noexcept {
        for (uint32_t i = 0; i < kDpbPoolSize; ++i) {
            vp_in_views[i].Reset();
            uv_srvs[i].Reset();
            y_srvs[i].Reset();
            dec_views[i].Reset();
        }
        vp.Reset();
        vp_enum.Reset();
        dpb_array_tex.Reset();
        video_decoder.Reset();
        active_codec = 0;
        have_prev_ref = false;
    }

    void Shutdown() noexcept {
        ReleaseDecoder();
        ReleaseBackbuffer();
        tonemap_cb.Reset();
        linear_sampler.Reset();
        ps.Reset();
        vs.Reset();
        if (d3dcompiler_dll != nullptr) {
            FreeLibrary(d3dcompiler_dll);
            d3dcompiler_dll = nullptr;
        }
        video_visual.Reset();
        dcomp_target.Reset();
        dcomp_device.Reset();
        if (waitable_object != nullptr) {
            CloseHandle(waitable_object);
            waitable_object = nullptr;
        }
        swap_chain.Reset();
        dxgi_factory.Reset();
        video_context.Reset();
        video_device.Reset();
        context.Reset();
        device.Reset();
    }

    HRESULT RecreateBackbufferViews() noexcept {
        ReleaseBackbuffer();
        ZbComPtr<ID3D11Texture2D> backbuffer;
        HRESULT hr = swap_chain->GetBuffer(0, IID_PPV_ARGS(backbuffer.Put()));
        if (FAILED(hr)) {
            return hr;
        }
        hr = device->CreateRenderTargetView(backbuffer.Get(), nullptr, backbuffer_rtv.Put());
        if (FAILED(hr)) {
            return hr;
        }
        if (vp_enum && video_device) {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ovd{};
            ovd.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
            (void)video_device->CreateVideoProcessorOutputView(
                backbuffer.Get(),
                vp_enum.Get(),
                &ovd,
                vp_out_view.Put());
        }
        return S_OK;
    }

    bool InitShaders() noexcept {
        d3dcompiler_dll = LoadLibraryW(L"d3dcompiler_47.dll");
        if (d3dcompiler_dll == nullptr) {
            return false;
        }
        auto compile_fn = reinterpret_cast<PfnD3dCompile>(
            GetProcAddress(d3dcompiler_dll, "D3DCompile"));
        if (compile_fn == nullptr) {
            return false;
        }

        ZbComPtr<ZbId3dBlob> vs_blob;
        ZbComPtr<ZbId3dBlob> ps_blob;
        if (FAILED(compile_fn(
                kFullscreenVsHlsl,
                sizeof(kFullscreenVsHlsl) - 1,
                "zb_vs",
                nullptr,
                nullptr,
                "main",
                "vs_5_0",
                0,
                0,
                vs_blob.Put(),
                nullptr))) {
            return false;
        }
        if (FAILED(compile_fn(
                kNv12ToRgbaPsHlsl,
                sizeof(kNv12ToRgbaPsHlsl) - 1,
                "zb_ps",
                nullptr,
                nullptr,
                "main",
                "ps_5_0",
                0,
                0,
                ps_blob.Put(),
                nullptr))) {
            return false;
        }

        if (FAILED(device->CreateVertexShader(
                vs_blob->GetBufferPointer(),
                vs_blob->GetBufferSize(),
                nullptr,
                vs.Put()))) {
            return false;
        }
        if (FAILED(device->CreatePixelShader(
                ps_blob->GetBufferPointer(),
                ps_blob->GetBufferSize(),
                nullptr,
                ps.Put()))) {
            return false;
        }

        D3D11_SAMPLER_DESC sdesc{};
        sdesc.Filter = D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        sdesc.AddressU = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.AddressV = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
        sdesc.MaxLOD = D3D11_FLOAT32_MAX;
        if (FAILED(device->CreateSamplerState(&sdesc, linear_sampler.Put()))) {
            return false;
        }

        D3D11_BUFFER_DESC cb_desc{};
        cb_desc.ByteWidth = sizeof(ToneMapCbData);
        cb_desc.Usage = D3D11_USAGE_DEFAULT;
        cb_desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        return SUCCEEDED(device->CreateBuffer(&cb_desc, nullptr, tonemap_cb.Put()));
    }

    bool IsDeviceLost() const noexcept {
        if (!device) {
            return true;
        }
        return FAILED(device->GetDeviceRemovedReason());
    }

    ZbWinStatus RecoverFromDeviceLost() noexcept {
        if (consecutive_tdr_rebuilds >= kMaxConsecutiveTdrRebuilds || hwnd == nullptr) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        ++consecutive_tdr_rebuilds;
        const HWND saved_hwnd = hwnd;
        const uint32_t saved_w = width;
        const uint32_t saved_h = height;
        // Phase 1 & 2: Release all dirty GPU/DComp/SwapChain/Decoder objects with zero leaks.
        Shutdown();
        // Phase 3: Rebuild D3D11 device, DirectComposition tree, Waitable SwapChain, and Shaders.
        const HRESULT hr = Init(saved_hwnd, saved_w, saved_h);
        if (FAILED(hr)) {
            // Ensure no half-initialized COM resources remain on failed rebuild.
            Shutdown();
            return ZbHresultToStatus(hr);
        }
        return ZB_WIN_OK;
    }

    HRESULT Init(HWND target_hwnd, uint32_t w, uint32_t h) noexcept {
        hwnd = target_hwnd;
        width = w;
        height = h;

        static constexpr D3D_FEATURE_LEVEL kLevels[] = {
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
        };
        D3D_FEATURE_LEVEL chosen = D3D_FEATURE_LEVEL_11_0;
        HRESULT hr = D3D11CreateDevice(
            nullptr,
            D3D_DRIVER_TYPE_HARDWARE,
            nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            kLevels,
            2,
            D3D11_SDK_VERSION,
            device.Put(),
            &chosen,
            context.Put());
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<ID3D11Multithread> mt;
        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(mt.Put())))) {
            mt->SetMultithreadProtected(TRUE);
        }

        (void)device->QueryInterface(IID_PPV_ARGS(video_device.Put()));
        (void)context->QueryInterface(IID_PPV_ARGS(video_context.Put()));

        ZbComPtr<IDXGIDevice> dxgi_dev;
        hr = device->QueryInterface(IID_PPV_ARGS(dxgi_dev.Put()));
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<IDXGIAdapter> dxgi_adapter;
        hr = dxgi_dev->GetAdapter(dxgi_adapter.Put());
        if (FAILED(hr)) {
            return hr;
        }
        hr = dxgi_adapter->GetParent(IID_PPV_ARGS(dxgi_factory.Put()));
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<IDXGIFactory5> factory5;
        if (SUCCEEDED(dxgi_factory->QueryInterface(IID_PPV_ARGS(factory5.Put())))) {
            BOOL allow = FALSE;
            if (SUCCEEDED(factory5->CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING, &allow, sizeof(allow)))) {
                tearing_supported = (allow == TRUE);
            }
        }

        // Query output HDR10 capability (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) via IDXGIOutput6.
        display_supports_hdr10 = false;
        const HMONITOR target_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        ZbComPtr<IDXGIOutput> cand_out;
        for (UINT oi = 0; dxgi_adapter->EnumOutputs(oi, cand_out.Put()) != DXGI_ERROR_NOT_FOUND; ++oi) {
            DXGI_OUTPUT_DESC odesc{};
            const bool is_match = (SUCCEEDED(cand_out->GetDesc(&odesc)) && odesc.Monitor == target_mon) ||
                                  (target_mon == nullptr && oi == 0);
            if (is_match) {
                ZbComPtr<IDXGIOutput6> out6;
                if (SUCCEEDED(cand_out->QueryInterface(IID_PPV_ARGS(out6.Put())))) {
                    DXGI_OUTPUT_DESC1 desc1{};
                    if (SUCCEEDED(out6->GetDesc1(&desc1))) {
                        display_supports_hdr10 =
                            (desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                    }
                }
                break;
            }
            cand_out.Reset();
        }

        swap_chain_format =
            display_supports_hdr10 ? DXGI_FORMAT_R10G10B10A2_UNORM : DXGI_FORMAT_B8G8R8A8_UNORM;

        DXGI_SWAP_CHAIN_DESC1 sc_desc{};
        sc_desc.Width = width;
        sc_desc.Height = height;
        sc_desc.Format = swap_chain_format;
        sc_desc.SampleDesc.Count = 1;
        sc_desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        // Triple buffering eliminates DWM stall at 144Hz/240Hz while SetMaximumFrameLatency(1)
        // strictly enforces a <= 1 queued frame latency budget.
        swap_chain_buffer_count = 3;
        sc_desc.BufferCount = swap_chain_buffer_count;
        sc_desc.Scaling = DXGI_SCALING_STRETCH;
        sc_desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
        sc_desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
        swap_chain_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT |
                           (tearing_supported ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0u);
        sc_desc.Flags = swap_chain_flags;

        // DXGI forbids DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING on CreateSwapChainForComposition.
        // Prefer CreateSwapChainForHwnd when tearing/VRR is supported so 144Hz/240Hz VRR +
        // DXGI_PRESENT_ALLOW_TEARING work natively, falling back cleanly to DirectComposition.
        using_hwnd_swapchain = false;
        ZbComPtr<IDXGISwapChain1> sc1;
        hr = E_FAIL;
        if (tearing_supported && hwnd != nullptr) {
            hr = dxgi_factory->CreateSwapChainForHwnd(
                device.Get(), hwnd, &sc_desc, nullptr, nullptr, sc1.Put());
            if (FAILED(hr) && display_supports_hdr10) {
                display_supports_hdr10 = false;
                swap_chain_format = DXGI_FORMAT_B8G8R8A8_UNORM;
                sc_desc.Format = swap_chain_format;
                hr = dxgi_factory->CreateSwapChainForHwnd(
                    device.Get(), hwnd, &sc_desc, nullptr, nullptr, sc1.Put());
            }
            if (SUCCEEDED(hr)) {
                using_hwnd_swapchain = true;
                (void)dxgi_factory->MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            }
        }
        if (FAILED(hr)) {
            tearing_supported = false;
            swap_chain_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
            sc_desc.Flags = swap_chain_flags;
            hr = dxgi_factory->CreateSwapChainForComposition(
                device.Get(), &sc_desc, nullptr, sc1.Put());
            if (FAILED(hr) && display_supports_hdr10) {
                // Fall back to 8-bit SDR swapchain and engage HLSL GPU HDR10->SDR tone mapping.
                display_supports_hdr10 = false;
                swap_chain_format = DXGI_FORMAT_B8G8R8A8_UNORM;
                sc_desc.Format = swap_chain_format;
                hr = dxgi_factory->CreateSwapChainForComposition(
                    device.Get(), &sc_desc, nullptr, sc1.Put());
            }
        }
        if (FAILED(hr)) {
            return hr;
        }

        hr = sc1->QueryInterface(IID_PPV_ARGS(swap_chain.Put()));
        if (FAILED(hr)) {
            return hr;
        }
        swap_chain_hdr_colorspace_active = false;
        if (display_supports_hdr10) {
            UINT cs_support = 0;
            if (SUCCEEDED(swap_chain->CheckColorSpaceSupport(
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, &cs_support)) &&
                (cs_support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT) != 0) {
                (void)swap_chain->SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            } else {
                display_supports_hdr10 = false;
            }
        }
        (void)swap_chain->SetMaximumFrameLatency(1);
        waitable_object = swap_chain->GetFrameLatencyWaitableObject();

        // Bind SwapChain to bottom-most DirectComposition Visual when using composition swapchain.
        if (!using_hwnd_swapchain) {
            hr = DCompositionCreateDevice(dxgi_dev.Get(), IID_PPV_ARGS(dcomp_device.Put()));
            if (FAILED(hr)) {
                return hr;
            }
            hr = dcomp_device->CreateTargetForHwnd(hwnd, FALSE, dcomp_target.Put());
            if (FAILED(hr)) {
                return hr;
            }
            hr = dcomp_device->CreateVisual(video_visual.Put());
            if (FAILED(hr)) {
                return hr;
            }
            hr = video_visual->SetContent(swap_chain.Get());
            if (FAILED(hr)) {
                return hr;
            }
            hr = dcomp_target->SetRoot(video_visual.Get());
            if (FAILED(hr)) {
                return hr;
            }
            hr = dcomp_device->Commit();
            if (FAILED(hr)) {
                return hr;
            }
        }

        (void)InitShaders();
        return RecreateBackbufferViews();
    }

    ZbWinStatus EnsureDecoder(uint8_t codec, uint32_t w, uint32_t h) noexcept {
        const bool want_10bit = (codec == ZB_WIN_CODEC_HEVC) && stream_is_10bit;
        if (video_decoder && active_codec == codec && dec_width == w && dec_height == h &&
            active_dec_is_10bit == want_10bit) {
            return ZB_WIN_OK;
        }
        ReleaseDecoder();

        if (!video_device || !video_context) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }

        bool dec_10bit = want_10bit;
        GUID wanted{};
        if (!SelectDecoderProfileGuid(codec, dec_10bit, wanted)) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }
        const UINT profile_count = video_device->GetVideoDecoderProfileCount();
        bool supported = false;
        for (UINT i = 0; i < profile_count; ++i) {
            GUID p{};
            if (SUCCEEDED(video_device->GetVideoDecoderProfile(i, &p)) && p == wanted) {
                supported = true;
                break;
            }
        }
        if (!supported && dec_10bit && codec == ZB_WIN_CODEC_HEVC) {
            // Gracefully fall back to 8-bit Main profile if Main10 is not exposed by driver.
            dec_10bit = false;
            stream_is_10bit = false;
            stream_is_10bit_hdr = false;
            wanted = D3D11_DECODER_PROFILE_HEVC_VLD_MAIN;
            for (UINT i = 0; i < profile_count; ++i) {
                GUID p{};
                if (SUCCEEDED(video_device->GetVideoDecoderProfile(i, &p)) && p == wanted) {
                    supported = true;
                    break;
                }
            }
        }
        if (!supported) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }

        const DXGI_FORMAT dpb_fmt = dec_10bit ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
        D3D11_VIDEO_DECODER_DESC dec_desc{};
        dec_desc.Guid = wanted;
        dec_desc.SampleWidth = w;
        dec_desc.SampleHeight = h;
        dec_desc.OutputFormat = dpb_fmt;

        UINT cfg_count = 0;
        HRESULT hr = video_device->GetVideoDecoderConfigCount(&dec_desc, &cfg_count);
        if (FAILED(hr) || cfg_count == 0) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }

        D3D11_VIDEO_DECODER_CONFIG chosen_cfg{};
        bool found_cfg = false;
        for (UINT i = 0; i < cfg_count; ++i) {
            D3D11_VIDEO_DECODER_CONFIG c{};
            if (SUCCEEDED(video_device->GetVideoDecoderConfig(&dec_desc, i, &c))) {
                chosen_cfg = c;
                found_cfg = true;
                if (c.ConfigBitstreamRaw == 2) {  // Prefer short slice control format
                    break;
                }
            }
        }
        if (!found_cfg) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }

        hr = video_device->CreateVideoDecoder(&dec_desc, &chosen_cfg, video_decoder.Put());
        if (FAILED(hr) || !video_decoder) {
            return ZB_WIN_ERR_DECODER_UNAVAILABLE;
        }

        // Allocate DPB texture array with BIND_DECODER | BIND_SHADER_RESOURCE (zero copy to shader).
        D3D11_TEXTURE2D_DESC tdesc{};
        tdesc.Width = w;
        tdesc.Height = h;
        tdesc.MipLevels = 1;
        tdesc.ArraySize = kDpbPoolSize;
        tdesc.Format = dpb_fmt;
        tdesc.SampleDesc.Count = 1;
        tdesc.Usage = D3D11_USAGE_DEFAULT;
        tdesc.BindFlags = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;
        hr = device->CreateTexture2D(&tdesc, nullptr, dpb_array_tex.Put());
        if (FAILED(hr)) {
            ReleaseDecoder();
            return ZbHresultToStatus(hr);
        }

        // Optional fallback VideoProcessor if HLSL compiler wasn't available
        if (!vs || !ps) {
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC vp_desc{};
            vp_desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
            vp_desc.InputWidth = w;
            vp_desc.InputHeight = h;
            vp_desc.OutputWidth = width;
            vp_desc.OutputHeight = height;
            vp_desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
            if (SUCCEEDED(video_device->CreateVideoProcessorEnumerator(&vp_desc, vp_enum.Put()))) {
                (void)video_device->CreateVideoProcessor(vp_enum.Get(), 0, vp.Put());
                (void)RecreateBackbufferViews();
            }
        }

        for (uint32_t i = 0; i < kDpbPoolSize; ++i) {
            D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC vovd{};
            vovd.DecodeProfile = wanted;
            vovd.ViewDimension = D3D11_VDOV_DIMENSION_TEXTURE2D;
            vovd.Texture2D.ArraySlice = i;
            hr = video_device->CreateVideoDecoderOutputView(
                dpb_array_tex.Get(), &vovd, dec_views[i].Put());
            if (FAILED(hr)) {
                ReleaseDecoder();
                return ZbHresultToStatus(hr);
            }

            D3D11_SHADER_RESOURCE_VIEW_DESC ysrv{};
            ysrv.Format = dec_10bit ? DXGI_FORMAT_R16_UNORM : DXGI_FORMAT_R8_UNORM;
            ysrv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
            ysrv.Texture2DArray.MipLevels = 1;
            ysrv.Texture2DArray.FirstArraySlice = i;
            ysrv.Texture2DArray.ArraySize = 1;
            (void)device->CreateShaderResourceView(dpb_array_tex.Get(), &ysrv, y_srvs[i].Put());

            D3D11_SHADER_RESOURCE_VIEW_DESC uvsrv{};
            uvsrv.Format = dec_10bit ? DXGI_FORMAT_R16G16_UNORM : DXGI_FORMAT_R8G8_UNORM;
            uvsrv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
            uvsrv.Texture2DArray.MipLevels = 1;
            uvsrv.Texture2DArray.FirstArraySlice = i;
            uvsrv.Texture2DArray.ArraySize = 1;
            (void)device->CreateShaderResourceView(dpb_array_tex.Get(), &uvsrv, uv_srvs[i].Put());

            if (vp_enum) {
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC ivd{};
                ivd.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
                ivd.Texture2D.ArraySlice = i;
                (void)video_device->CreateVideoProcessorInputView(
                    dpb_array_tex.Get(), vp_enum.Get(), &ivd, vp_in_views[i].Put());
            }
        }

        active_codec = codec;
        dec_width = w;
        dec_height = h;
        dec_profile = wanted;
        active_dec_is_10bit = dec_10bit;
        return ZB_WIN_OK;
    }

    ZbWinStatus SubmitD3D11VaFrame(
        uint8_t codec,
        const uint8_t* au_data,
        size_t au_len,
        uint64_t frame_seq,
        uint32_t dst_slot
    ) noexcept {
        HRESULT hr = video_context->DecoderBeginFrame(
            video_decoder.Get(), dec_views[dst_slot].Get(), 0, nullptr);
        if (FAILED(hr)) {
            return ZbHresultToStatus(hr);
        }

        std::array<D3D11_VIDEO_DECODER_BUFFER_DESC, 4> bufs{};
        UINT buf_count = 0;

        // 1. Picture Parameters
        void* pp_ptr = nullptr;
        UINT pp_size = 0;
        if (SUCCEEDED(video_context->GetDecoderBuffer(
                video_decoder.Get(),
                D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
                &pp_size,
                &pp_ptr))) {
            if (pp_ptr != nullptr && codec == ZB_WIN_CODEC_H264 && pp_size >= sizeof(DXVA_PicParams_H264)) {
                auto* pp = static_cast<DXVA_PicParams_H264*>(pp_ptr);
                std::memset(pp, 0, sizeof(*pp));
                pp->wFrameWidthInMbsMinus1 = static_cast<USHORT>((dec_width + 15) / 16 - 1);
                pp->wFrameHeightInMbsMinus1 = static_cast<USHORT>((dec_height + 15) / 16 - 1);
                pp->CurrPic.bPicEntry = static_cast<UCHAR>(dst_slot & 0x7Fu);
                pp->num_ref_frames = 1;
                pp->frame_mbs_only_flag = 1;
                pp->IntraPicFlag = parsed_au.is_idr ? 1 : 0;
                pp->RefPicFlag = 1;
                pp->frame_num = static_cast<USHORT>(frame_seq & 0xFFFFu);
                pp->CurrFieldOrderCnt[0] = static_cast<INT>(frame_seq * 2);
                pp->CurrFieldOrderCnt[1] = static_cast<INT>(frame_seq * 2);
                for (auto& r : pp->RefFrameList) {
                    r.bPicEntry = 0xFF;
                }
                if (!parsed_au.is_idr && have_prev_ref) {
                    pp->RefFrameList[0].bPicEntry = static_cast<UCHAR>(prev_dpb_idx & 0x7Fu);
                    pp->UsedForReferenceFlags = 0x3u;
                }
                bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS;
                bufs[buf_count].DataSize = sizeof(DXVA_PicParams_H264);
                ++buf_count;
            } else if (pp_ptr != nullptr && codec == ZB_WIN_CODEC_HEVC && pp_size >= sizeof(DXVA_PicParams_HEVC)) {
                auto* pp = static_cast<DXVA_PicParams_HEVC*>(pp_ptr);
                std::memset(pp, 0, sizeof(*pp));
                pp->PicWidthInMinCbsY = static_cast<USHORT>(dec_width / 8);
                pp->PicHeightInMinCbsY = static_cast<USHORT>(dec_height / 8);
                pp->chroma_format_idc = 1;
                pp->bit_depth_luma_minus8 = active_dec_is_10bit ? 2 : 0;
                pp->bit_depth_chroma_minus8 = active_dec_is_10bit ? 2 : 0;
                pp->CurrPic.bPicEntry = static_cast<UCHAR>(dst_slot & 0x7Fu);
                pp->sps_max_dec_pic_buffering_minus1 = 1;
                pp->log2_min_luma_coding_block_size_minus3 = 0;
                pp->log2_diff_max_min_luma_coding_block_size = 3;
                pp->log2_min_transform_block_size_minus2 = 0;
                pp->log2_diff_max_min_transform_block_size = 3;
                pp->max_transform_hierarchy_depth_inter = 2;
                pp->max_transform_hierarchy_depth_intra = 2;
                pp->IntraPicFlag = parsed_au.is_idr ? 1 : 0;
                pp->CurrPicOrderCntVal = static_cast<INT>(frame_seq);
                for (auto& r : pp->RefPicList) {
                    r.bPicEntry = 0xFF;
                }
                if (!parsed_au.is_idr && have_prev_ref) {
                    pp->RefPicList[0].bPicEntry = static_cast<UCHAR>(prev_dpb_idx & 0x7Fu);
                    pp->PicOrderCntValList[0] = static_cast<INT>(frame_seq - 1);
                    pp->RefPicSetStCurrBefore[0] = 0;
                    for (uint32_t k = 1; k < 8; ++k) {
                        pp->RefPicSetStCurrBefore[k] = 0xFF;
                    }
                } else {
                    for (uint32_t k = 0; k < 8; ++k) {
                        pp->RefPicSetStCurrBefore[k] = 0xFF;
                    }
                }
                bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS;
                bufs[buf_count].DataSize = sizeof(DXVA_PicParams_HEVC);
                ++buf_count;
            }
            (void)video_context->ReleaseDecoderBuffer(
                video_decoder.Get(), D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS);
        }

        // 2. Inverse Quantization Matrix
        void* qm_ptr = nullptr;
        UINT qm_size = 0;
        if (SUCCEEDED(video_context->GetDecoderBuffer(
                video_decoder.Get(),
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                &qm_size,
                &qm_ptr))) {
            if (qm_ptr != nullptr) {
                const UINT write_sz = (codec == ZB_WIN_CODEC_H264)
                                          ? static_cast<UINT>(sizeof(DXVA_Qmatrix_H264))
                                          : static_cast<UINT>(sizeof(DXVA_Qmatrix_HEVC));
                if (qm_size >= write_sz) {
                    std::memset(qm_ptr, 16, write_sz);
                    bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX;
                    bufs[buf_count].DataSize = write_sz;
                    ++buf_count;
                }
            }
            (void)video_context->ReleaseDecoderBuffer(
                video_decoder.Get(), D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX);
        }

        // 3. Bitstream Buffer
        void* bs_ptr = nullptr;
        UINT bs_size = 0;
        bool bitstream_too_small = false;
        if (SUCCEEDED(video_context->GetDecoderBuffer(
                video_decoder.Get(),
                D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
                &bs_size,
                &bs_ptr))) {
            if (bs_ptr != nullptr && bs_size >= au_len) {
                std::memcpy(bs_ptr, au_data, au_len);
                bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_BITSTREAM;
                bufs[buf_count].DataSize = static_cast<UINT>(au_len);
                ++buf_count;
            } else {
                bitstream_too_small = true;
            }
            (void)video_context->ReleaseDecoderBuffer(
                video_decoder.Get(), D3D11_VIDEO_DECODER_BUFFER_BITSTREAM);
        }
        if (bitstream_too_small) {
            (void)video_context->DecoderEndFrame(video_decoder.Get());
            return ZB_WIN_ERR_OUT_OF_MEMORY;
        }

        // 4. Slice Control
        void* sc_ptr = nullptr;
        UINT sc_size = 0;
        const uint32_t sc_cnt = std::max<uint32_t>(1u, parsed_au.slice_count);
        if (SUCCEEDED(video_context->GetDecoderBuffer(
                video_decoder.Get(),
                D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
                &sc_size,
                &sc_ptr))) {
            if (sc_ptr != nullptr && codec == ZB_WIN_CODEC_H264 &&
                sc_size >= sc_cnt * sizeof(DXVA_Slice_H264_Short)) {
                auto* slices = static_cast<DXVA_Slice_H264_Short*>(sc_ptr);
                for (uint32_t i = 0; i < sc_cnt; ++i) {
                    std::memset(&slices[i], 0, sizeof(DXVA_Slice_H264_Short));
                    slices[i].BSNALunitDataLocation =
                        (i < parsed_au.slice_count) ? parsed_au.slices[i].offset : 0u;
                    slices[i].SliceBytesInBuffer =
                        (i < parsed_au.slice_count) ? parsed_au.slices[i].length : static_cast<UINT>(au_len);
                }
                bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL;
                bufs[buf_count].DataSize = static_cast<UINT>(sc_cnt * sizeof(DXVA_Slice_H264_Short));
                ++buf_count;
            } else if (sc_ptr != nullptr && codec == ZB_WIN_CODEC_HEVC &&
                       sc_size >= sc_cnt * sizeof(DXVA_Slice_HEVC_Short)) {
                auto* slices = static_cast<DXVA_Slice_HEVC_Short*>(sc_ptr);
                for (uint32_t i = 0; i < sc_cnt; ++i) {
                    std::memset(&slices[i], 0, sizeof(DXVA_Slice_HEVC_Short));
                    slices[i].BSNALunitDataLocation =
                        (i < parsed_au.slice_count) ? parsed_au.slices[i].offset : 0u;
                    slices[i].SliceBytesInBuffer =
                        (i < parsed_au.slice_count) ? parsed_au.slices[i].length : static_cast<UINT>(au_len);
                }
                bufs[buf_count].BufferType = D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL;
                bufs[buf_count].DataSize = static_cast<UINT>(sc_cnt * sizeof(DXVA_Slice_HEVC_Short));
                ++buf_count;
            }
            (void)video_context->ReleaseDecoderBuffer(
                video_decoder.Get(), D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL);
        }

        if (buf_count > 0) {
            hr = video_context->SubmitDecoderBuffers(video_decoder.Get(), buf_count, bufs.data());
        }
        HRESULT end_hr = video_context->DecoderEndFrame(video_decoder.Get());
        if (FAILED(hr)) {
            return ZbHresultToStatus(hr);
        }
        if (FAILED(end_hr)) {
            return ZbHresultToStatus(end_hr);
        }

        prev_dpb_idx = dst_slot;
        have_prev_ref = true;
        return ZB_WIN_OK;
    }

    void RenderSlotToBackbuffer(uint32_t slot_idx) noexcept {
        if (vs && ps && backbuffer_rtv && y_srvs[slot_idx] && uv_srvs[slot_idx]) {
            ID3D11RenderTargetView* rtv = backbuffer_rtv.Get();
            context->OMSetRenderTargets(1, &rtv, nullptr);

            D3D11_VIEWPORT vp_rect{};
            vp_rect.Width = static_cast<FLOAT>(width);
            vp_rect.Height = static_cast<FLOAT>(height);
            vp_rect.MaxDepth = 1.0f;
            context->RSSetViewports(1, &vp_rect);

            context->IASetInputLayout(nullptr);
            context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context->VSSetShader(vs.Get(), nullptr, 0);
            context->PSSetShader(ps.Get(), nullptr, 0);

            if (tonemap_cb) {
                tonemap_params.is_hdr_pq = stream_is_10bit_hdr ? 1u : 0u;
                tonemap_params.tonemap_op =
                    (stream_is_10bit_hdr && !swap_chain_hdr_colorspace_active) ? 1u : 0u;
                context->UpdateSubresource(tonemap_cb.Get(), 0, nullptr, &tonemap_params, 0, 0);
                ID3D11Buffer* cb = tonemap_cb.Get();
                context->PSSetConstantBuffers(0, 1, &cb);
            }

            ID3D11ShaderResourceView* srvs[2] = {y_srvs[slot_idx].Get(), uv_srvs[slot_idx].Get()};
            context->PSSetShaderResources(0, 2, srvs);
            ID3D11SamplerState* samp = linear_sampler.Get();
            context->PSSetSamplers(0, 1, &samp);
            context->Draw(3, 0);

            ID3D11ShaderResourceView* null_srvs[2] = {nullptr, nullptr};
            context->PSSetShaderResources(0, 2, null_srvs);
        } else if (vp && vp_out_view && vp_in_views[slot_idx] && video_context) {
            D3D11_VIDEO_PROCESSOR_STREAM stream{};
            stream.Enable = TRUE;
            stream.pInputSurface = vp_in_views[slot_idx].Get();
            (void)video_context->VideoProcessorBlt(vp.Get(), vp_out_view.Get(), 0, 1, &stream);
        }
    }
};

}  // namespace

extern "C" {

ZbWinStatus zb_win_renderer_create(void* hwnd, uint32_t width, uint32_t height, void** out_handle) {
    if (hwnd == nullptr || out_handle == nullptr || width == 0 || height == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* ctx = new (std::nothrow) ZbWinRendererContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }

    HRESULT hr = ctx->Init(static_cast<HWND>(hwnd), width, height);
    if (FAILED(hr)) {
        delete ctx;
        return ZbHresultToStatus(hr);
    }

    *out_handle = ctx;
    return ZB_WIN_OK;
}

ZbWinStatus zb_win_renderer_decode_and_present(
    void* handle,
    uint8_t codec,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t frame_seq,
    bool allow_tearing
) {
    if (handle == nullptr || au_data == nullptr || au_len == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinRendererContext*>(handle);
    if (!ctx->swap_chain || ctx->IsDeviceLost()) {
        ZbWinStatus rec = ctx->RecoverFromDeviceLost();
        if (rec != ZB_WIN_OK) {
            return rec;
        }
    }
    if (!ctx->swap_chain) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }

    // Parse Annex-B AU before EnsureDecoder so HEVC Main10 / HDR10 SPS transitions trigger
    // P010 <-> NV12 DPB + SRV rebuild immediately before submitting the frame.
    ParseAnnexBAccessUnit(codec, au_data, au_len, ctx->parsed_au);
    if (ctx->parsed_au.has_sps) {
        ctx->stream_is_10bit = (codec == ZB_WIN_CODEC_HEVC) && ctx->parsed_au.sps_is_10bit;
        ctx->stream_is_10bit_hdr = (codec == ZB_WIN_CODEC_HEVC) && ctx->parsed_au.sps_is_hdr_pq;
        if (ctx->display_supports_hdr10 && ctx->swap_chain) {
            const bool want_hdr_cs = ctx->stream_is_10bit_hdr;
            if (want_hdr_cs != ctx->swap_chain_hdr_colorspace_active) {
                const DXGI_COLOR_SPACE_TYPE target_cs =
                    want_hdr_cs ? DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                                : DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
                if (SUCCEEDED(ctx->swap_chain->SetColorSpace1(target_cs))) {
                    ctx->swap_chain_hdr_colorspace_active = want_hdr_cs;
                }
            }
        }
    }

    ZbWinStatus dec_init = ctx->EnsureDecoder(codec, ctx->width, ctx->height);
    if (dec_init != ZB_WIN_OK) {
        if (dec_init == ZB_WIN_ERR_DEVICE_LOST || ctx->IsDeviceLost()) {
            ZbWinStatus rec = ctx->RecoverFromDeviceLost();
            if (rec == ZB_WIN_OK) {
                dec_init = ctx->EnsureDecoder(codec, ctx->width, ctx->height);
            }
        }
        if (dec_init != ZB_WIN_OK) {
            return dec_init;
        }
    }

    const uint32_t slot_idx = static_cast<uint32_t>(frame_seq % kDpbPoolSize);

    ZbWinStatus dec_st = ctx->SubmitD3D11VaFrame(codec, au_data, au_len, frame_seq, slot_idx);
    if (dec_st != ZB_WIN_OK) {
        if (dec_st == ZB_WIN_ERR_DEVICE_LOST || ctx->IsDeviceLost()) {
            (void)ctx->RecoverFromDeviceLost();
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        return dec_st;
    }

    if (ctx->waitable_object != nullptr) {
        const DWORD wait_ms = (allow_tearing && ctx->tearing_supported) ? 4u : 16u;
        (void)WaitForSingleObjectEx(ctx->waitable_object, wait_ms, TRUE);
    }

    ctx->RenderSlotToBackbuffer(slot_idx);

    if (!ctx->swap_chain) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }
    const UINT sync_interval = 0;
    const UINT present_flags = (allow_tearing && ctx->tearing_supported) ? DXGI_PRESENT_ALLOW_TEARING : 0u;
    HRESULT hr = ctx->swap_chain->Present(sync_interval, present_flags);
    if (FAILED(hr)) {
        const ZbWinStatus pst = ZbHresultToStatus(hr);
        if (pst == ZB_WIN_ERR_DEVICE_LOST || ctx->IsDeviceLost()) {
            (void)ctx->RecoverFromDeviceLost();
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        return pst;
    }
    ctx->consecutive_tdr_rebuilds = 0;
    return ZB_WIN_OK;
}

ZbWinStatus zb_win_renderer_resize(void* handle, uint32_t width, uint32_t height) {
    if (handle == nullptr || width == 0 || height == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinRendererContext*>(handle);
    if (!ctx->swap_chain || ctx->IsDeviceLost()) {
        ctx->width = width;
        ctx->height = height;
        return ctx->RecoverFromDeviceLost();
    }
    if (ctx->width == width && ctx->height == height) {
        return ZB_WIN_OK;
    }

    ctx->ReleaseBackbuffer();
    HRESULT hr = ctx->swap_chain->ResizeBuffers(
        ctx->swap_chain_buffer_count,
        width,
        height,
        ctx->swap_chain_format,
        ctx->swap_chain_flags);
    if (FAILED(hr)) {
        const ZbWinStatus rst = ZbHresultToStatus(hr);
        if (rst == ZB_WIN_ERR_DEVICE_LOST || ctx->IsDeviceLost()) {
            ctx->width = width;
            ctx->height = height;
            return ctx->RecoverFromDeviceLost();
        }
        return rst;
    }
    ctx->width = width;
    ctx->height = height;
    hr = ctx->RecreateBackbufferViews();
    if (FAILED(hr)) {
        return ZbHresultToStatus(hr);
    }
    if (ctx->dcomp_device) {
        (void)ctx->dcomp_device->Commit();
    }
    return ZB_WIN_OK;
}

void zb_win_renderer_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* ctx = static_cast<ZbWinRendererContext*>(handle);
    delete ctx;
}

}  // extern "C"

#else  // !_WIN32

extern "C" {

ZbWinStatus zb_win_renderer_create(void* hwnd, uint32_t width, uint32_t height, void** out_handle) {
    (void)hwnd;
    (void)width;
    (void)height;
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_renderer_decode_and_present(
    void* handle,
    uint8_t codec,
    const uint8_t* au_data,
    size_t au_len,
    uint64_t frame_seq,
    bool allow_tearing
) {
    (void)handle;
    (void)codec;
    (void)au_data;
    (void)au_len;
    (void)frame_seq;
    (void)allow_tearing;
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_renderer_resize(void* handle, uint32_t width, uint32_t height) {
    (void)handle;
    (void)width;
    (void)height;
    return ZB_WIN_ERR_UNSUPPORTED;
}

void zb_win_renderer_destroy(void* handle) {
    (void)handle;
}

}  // extern "C"

#endif  // _WIN32
