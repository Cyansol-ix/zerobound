#include "edid_builder.h"

#include <algorithm>
#include <cmath>
#include <cstring>

namespace zb::idd {

namespace {

constexpr uint64_t kMaxDtdPixelClockHz = 655'350'000ull; // 65535 * 10 kHz (EDID 1.4 18B DTD limit)
constexpr uint32_t kDtdMaxActiveAxis = 4095u;            // 12-bit H/V active field limit in 18B DTD
constexpr uint32_t kDtdMaxBlankAxis = 4095u;             // 12-bit H/V blank field limit in 18B DTD

inline uint8_t finalize_checksum(uint8_t* block128) noexcept {
    uint32_t sum = 0;
    for (size_t i = 0; i < 127u; ++i) {
        sum += block128[i];
    }
    const uint8_t checksum = static_cast<uint8_t>((256u - (sum & 0xFFu)) & 0xFFu);
    block128[127] = checksum;
    return checksum;
}

inline void write_dtd_18(
    uint8_t* dst,
    const CvtTiming& timing,
    uint32_t width_mm,
    uint32_t height_mm
) noexcept {
    std::memset(dst, 0, 18u);

    const uint32_t h_active = std::min(timing.h_active, kDtdMaxActiveAxis);
    const uint32_t h_blank = std::min(timing.h_blank, kDtdMaxBlankAxis);
    const uint32_t v_active = std::min(timing.v_active, kDtdMaxActiveAxis);
    const uint32_t v_blank = std::min(timing.v_blank, kDtdMaxBlankAxis);

    const uint32_t h_sync_offset = std::min(timing.h_front_porch, 1023u);
    const uint32_t h_sync_width = std::min(timing.h_sync_width, 1023u);
    const uint32_t v_sync_offset = std::min(timing.v_front_porch, 63u);
    const uint32_t v_sync_width = std::min(timing.v_sync_width, 63u);

    const uint64_t pclk_10khz_raw = (timing.pixel_clock_hz + 5000ull) / 10000ull;
    const uint16_t pclk_10khz = static_cast<uint16_t>(
        std::clamp<uint64_t>(pclk_10khz_raw, 1ull, 65535ull)
    );

    const uint32_t w_mm = std::clamp(width_mm, 50u, 4095u);
    const uint32_t h_mm = std::clamp(height_mm, 50u, 4095u);

    dst[0] = static_cast<uint8_t>(pclk_10khz & 0xFFu);
    dst[1] = static_cast<uint8_t>((pclk_10khz >> 8u) & 0xFFu);

    dst[2] = static_cast<uint8_t>(h_active & 0xFFu);
    dst[3] = static_cast<uint8_t>(h_blank & 0xFFu);
    dst[4] = static_cast<uint8_t>((((h_active >> 8u) & 0x0Fu) << 4u) | ((h_blank >> 8u) & 0x0Fu));

    dst[5] = static_cast<uint8_t>(v_active & 0xFFu);
    dst[6] = static_cast<uint8_t>(v_blank & 0xFFu);
    dst[7] = static_cast<uint8_t>((((v_active >> 8u) & 0x0Fu) << 4u) | ((v_blank >> 8u) & 0x0Fu));

    dst[8] = static_cast<uint8_t>(h_sync_offset & 0xFFu);
    dst[9] = static_cast<uint8_t>(h_sync_width & 0xFFu);
    dst[10] = static_cast<uint8_t>(((v_sync_offset & 0x0Fu) << 4u) | (v_sync_width & 0x0Fu));
    dst[11] = static_cast<uint8_t>(
        (((h_sync_offset >> 8u) & 0x03u) << 6u) |
        (((h_sync_width >> 8u) & 0x03u) << 4u) |
        (((v_sync_offset >> 4u) & 0x03u) << 2u) |
        ((v_sync_width >> 4u) & 0x03u)
    );

    dst[12] = static_cast<uint8_t>(w_mm & 0xFFu);
    dst[13] = static_cast<uint8_t>(h_mm & 0xFFu);
    dst[14] = static_cast<uint8_t>((((w_mm >> 8u) & 0x0Fu) << 4u) | ((h_mm >> 8u) & 0x0Fu));

    dst[15] = 0u; // Horizontal border
    dst[16] = 0u; // Vertical border
    // Non-interlaced, normal display, digital separate sync, H-Sync+, V-Sync- (CVT-RB standard).
    dst[17] = 0x1Au;
}

inline void write_ascii_descriptor(uint8_t* dst, uint8_t tag, const char* text) noexcept {
    dst[0] = 0x00u;
    dst[1] = 0x00u;
    dst[2] = 0x00u;
    dst[3] = tag;
    dst[4] = 0x00u;
    size_t len = 0;
    if (text != nullptr) {
        len = std::min<size_t>(std::strlen(text), 13u);
        std::memcpy(dst + 5, text, len);
    }
    if (len < 13u) {
        dst[5 + len] = 0x0Au; // LF terminator per VESA EDID 1.4
        for (size_t i = len + 1u; i < 13u; ++i) {
            dst[5 + i] = 0x20u; // Space padding
        }
    }
}

inline void write_range_limits_descriptor(
    uint8_t* dst,
    uint32_t min_v_hz,
    uint32_t max_v_hz,
    uint32_t min_h_khz,
    uint32_t max_h_khz,
    uint32_t max_pclk_mhz
) noexcept {
    std::memset(dst, 0, 18u);
    dst[0] = 0x00u;
    dst[1] = 0x00u;
    dst[2] = 0x00u;
    dst[3] = 0xFDu; // Display Range Limits

    uint8_t offset_flags = 0u;
    if (max_v_hz > 255u) {
        offset_flags |= 0x02u; // +255 Hz to max V-rate
    }
    if (max_h_khz > 255u) {
        offset_flags |= 0x08u; // +255 kHz to max H-rate
    }
    dst[4] = offset_flags;

    dst[5] = static_cast<uint8_t>(std::clamp(min_v_hz, 1u, 255u));
    const uint32_t max_v_adj = (offset_flags & 0x02u) != 0 ? (max_v_hz - 255u) : max_v_hz;
    dst[6] = static_cast<uint8_t>(std::clamp(max_v_adj, 1u, 255u));

    dst[7] = static_cast<uint8_t>(std::clamp(min_h_khz, 1u, 255u));
    const uint32_t max_h_adj = (offset_flags & 0x08u) != 0 ? (max_h_khz - 255u) : max_h_khz;
    dst[8] = static_cast<uint8_t>(std::clamp(max_h_adj, 1u, 255u));

    // Pixel clock in 10 MHz steps (rounded up), max 2550 MHz.
    const uint32_t pclk_10mhz = std::clamp((max_pclk_mhz + 9u) / 10u, 1u, 255u);
    dst[9] = static_cast<uint8_t>(pclk_10mhz);

    // Byte 10 = 0x04: CVT supported (EDID 1.4)
    dst[10] = 0x04u;
    // CVT support definition bytes 11..17
    dst[11] = 0x12u; // CVT 1.2
    dst[12] = 0x00u; // Extra clock precision / max active
    dst[13] = 0x00u;
    dst[14] = 0xF8u; // Supported aspect ratios: 4:3, 16:9, 16:10, 5:4, 15:9
    dst[15] = 0x20u; // CVT Reduced Blanking preferred
    dst[16] = 0x00u;
    dst[17] = 0x00u;
}

inline uint8_t match_cta_vic(uint32_t width, uint32_t height, uint32_t refresh_hz) noexcept {
    if (width == 1920u && height == 1080u) {
        if (refresh_hz == 60u) {
            return 16u;
        }
        if (refresh_hz == 120u) {
            return 63u;
        }
    }
    if (width == 3840u && height == 2160u) {
        if (refresh_hz == 60u) {
            return 97u;
        }
        if (refresh_hz == 120u) {
            return 118u;
        }
    }
    if (width == 2560u && height == 1080u && refresh_hz == 60u) {
        return 90u;
    }
    if (width == 1280u && height == 720u && refresh_hz == 60u) {
        return 4u;
    }
    return 0u;
}

inline void resolve_physical_dimensions_mm(
    const EdidBuildParams& params,
    uint32_t primary_w,
    uint32_t primary_h,
    uint32_t& out_w_mm,
    uint32_t& out_h_mm
) noexcept {
    if (params.physical_width_mm >= 50u && params.physical_height_mm >= 50u) {
        out_w_mm = std::clamp(params.physical_width_mm, 50u, 2550u);
        out_h_mm = std::clamp(params.physical_height_mm, 50u, 2550u);
        return;
    }
    // Derive realistic physical dimensions from target PPI:
    // HiDPI uses ~180 PPI (Retina desktop/laptop), standard uses ~96 PPI.
    const double ppi = ((params.flags & ZB_IDD_FLAG_HIDPI) != 0u) ? 180.0 : 96.0;
    const double w_mm = (static_cast<double>(primary_w) / ppi) * 25.4;
    const double h_mm = (static_cast<double>(primary_h) / ppi) * 25.4;
    out_w_mm = static_cast<uint32_t>(std::clamp(std::lround(w_mm), 100l, 1600l));
    out_h_mm = static_cast<uint32_t>(std::clamp(std::lround(h_mm), 100l, 1200l));
}

} // namespace

bool compute_cvt_rbv2_timing(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    CvtTiming& out_timing
) noexcept {
    if (width < ZB_IDD_MIN_WIDTH || width > ZB_IDD_MAX_WIDTH ||
        height < ZB_IDD_MIN_HEIGHT || height > ZB_IDD_MAX_HEIGHT ||
        refresh_hz < ZB_IDD_MIN_REFRESH_HZ || refresh_hz > ZB_IDD_MAX_REFRESH_HZ) {
        return false;
    }

    // VESA CVT-RBv2 reduced blanking constants:
    // H_BLANK = 80 px (front porch = 8, sync width = 32, back porch = 40)
    // Minimum vertical blanking time = 460 us, minimum V_back_porch = 6 lines, V_sync = 8 lines.
    constexpr uint32_t kHBlank = 80u;
    constexpr uint32_t kHFrontPorch = 8u;
    constexpr uint32_t kHSyncWidth = 32u;
    constexpr uint32_t kVSyncWidth = 8u;
    constexpr uint32_t kVBackPorch = 6u;
    constexpr double kMinVBlankUs = 460.0;

    const double v_period_us = 1'000'000.0 / static_cast<double>(refresh_hz);
    const double h_period_est_us = (v_period_us - kMinVBlankUs) / static_cast<double>(height);
    uint32_t v_blank = static_cast<uint32_t>(std::floor(kMinVBlankUs / h_period_est_us)) + 1u;
    constexpr uint32_t kMinVBlankLines = 1u + kVSyncWidth + kVBackPorch; // >= 15 lines
    if (v_blank < kMinVBlankLines) {
        v_blank = kMinVBlankLines;
    }
    const uint32_t v_front_porch = v_blank - kVSyncWidth - kVBackPorch;

    const uint64_t h_total = static_cast<uint64_t>(width) + kHBlank;
    const uint64_t v_total = static_cast<uint64_t>(height) + v_blank;
    const uint64_t raw_pclk_hz = h_total * v_total * static_cast<uint64_t>(refresh_hz);

    out_timing.h_active = width;
    out_timing.h_blank = kHBlank;
    out_timing.h_front_porch = kHFrontPorch;
    out_timing.h_sync_width = kHSyncWidth;
    out_timing.v_active = height;
    out_timing.v_blank = v_blank;
    out_timing.v_front_porch = v_front_porch;
    out_timing.v_sync_width = kVSyncWidth;
    out_timing.pixel_clock_hz = raw_pclk_hz;
    out_timing.effective_refresh_hz = refresh_hz;
    out_timing.dtd_clock_capped = (raw_pclk_hz > kMaxDtdPixelClockHz);
    return true;
}

bool build_edid_14_cta861(
    const EdidBuildParams& params,
    std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES>& out_edid
) noexcept {
    if (params.modes == nullptr || params.mode_count == 0u) {
        return false;
    }

    const ZbIddDisplayMode& primary = params.modes[0];
    CvtTiming primary_raw{};
    if (!compute_cvt_rbv2_timing(primary.width, primary.height, primary.refresh_hz, primary_raw)) {
        return false;
    }

    // Determine global envelope across all requested modes for Display Range Limits (0xFD).
    uint32_t max_v_hz = std::max<uint32_t>(primary.refresh_hz, 60u);
    uint32_t max_h_khz = 120u;
    uint32_t max_pclk_mhz = 300u;
    bool any_hdr = ((params.flags & (ZB_IDD_FLAG_HDR10_PQ | ZB_IDD_FLAG_BT2020)) != 0u);

    for (size_t i = 0; i < params.mode_count; ++i) {
        const ZbIddDisplayMode& m = params.modes[i];
        CvtTiming t{};
        if (!compute_cvt_rbv2_timing(m.width, m.height, m.refresh_hz, t)) {
            return false;
        }
        max_v_hz = std::max(max_v_hz, m.refresh_hz);
        const uint32_t h_khz = static_cast<uint32_t>(
            ((static_cast<uint64_t>(t.v_active) + t.v_blank) * m.refresh_hz + 999ull) / 1000ull
        );
        max_h_khz = std::max(max_h_khz, h_khz);
        const uint32_t pclk_mhz = static_cast<uint32_t>((t.pixel_clock_hz + 999'999ull) / 1'000'000ull);
        max_pclk_mhz = std::max(max_pclk_mhz, pclk_mhz);
        if ((m.mode_flags & (ZB_IDD_FLAG_HDR10_PQ | ZB_IDD_FLAG_BT2020)) != 0u) {
            any_hdr = true;
        }
    }

    // If primary mode exceeds 18-byte DTD 655.35 MHz ceiling (e.g., 3840x2160@144),
    // keep the exact native width x height in Block 0 Preferred DTD at the highest
    // valid CVT-RBv2 rate <= 655.35 MHz (or 60Hz UHD base timing), while advertising
    // full refresh & pixel clock envelope in EDID 1.4 Range Limits and IddCx target modes.
    CvtTiming dtd0_timing = primary_raw;
    if (dtd0_timing.dtd_clock_capped) {
        const uint32_t max_dtd_hz = static_cast<uint32_t>(
            kMaxDtdPixelClockHz /
            ((static_cast<uint64_t>(primary.width) + 80ull) *
             (static_cast<uint64_t>(primary.height) + 64ull))
        );
        const uint32_t base_hz = (max_dtd_hz >= 60u) ? 60u : std::max<uint32_t>(max_dtd_hz, 24u);
        if (!compute_cvt_rbv2_timing(primary.width, primary.height, base_hz, dtd0_timing)) {
            return false;
        }
    }

    uint32_t width_mm = 0;
    uint32_t height_mm = 0;
    resolve_physical_dimensions_mm(params, primary.width, primary.height, width_mm, height_mm);

    out_edid.fill(0u);
    uint8_t* base = out_edid.data();
    uint8_t* cta = out_edid.data() + ZB_IDD_EDID_BASE_BYTES;

    // ------------------------------------------------------------------------
    // Block 0: EDID 1.4 Base Block (128 bytes)
    // ------------------------------------------------------------------------
    static constexpr uint8_t kEdidHeader[8] = {0x00u, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x00u};
    std::memcpy(base, kEdidHeader, sizeof(kEdidHeader));

    // Manufacturer ID "ZBD": ('Z'-64=26)<<10 | ('B'-64=2)<<5 | ('D'-64=4) = 0x6844 (big-endian)
    base[8] = 0x68u;
    base[9] = 0x44u;

    // Product ID (little-endian)
    const uint16_t product_id = static_cast<uint16_t>(0x0100u + (params.connector_index & 0x0Fu));
    base[10] = static_cast<uint8_t>(product_id & 0xFFu);
    base[11] = static_cast<uint8_t>((product_id >> 8u) & 0xFFu);

    // Serial Number (little-endian)
    const uint32_t serial = 0x5A420001u + params.connector_index;
    base[12] = static_cast<uint8_t>(serial & 0xFFu);
    base[13] = static_cast<uint8_t>((serial >> 8u) & 0xFFu);
    base[14] = static_cast<uint8_t>((serial >> 16u) & 0xFFu);
    base[15] = static_cast<uint8_t>((serial >> 24u) & 0xFFu);

    // Manufacture week 1, year 2026 (2026 - 1990 = 36)
    base[16] = 1u;
    base[17] = 36u;

    // EDID 1.4
    base[18] = 1u;
    base[19] = 4u;

    // Digital DisplayPort input: bit7=1, bits6..4=010 (8-bit) or 011 (10-bit HDR), bits3..0=0101 (DP)
    base[20] = any_hdr ? 0xB5u : 0xA5u;

    // Screen size in centimeters
    base[21] = static_cast<uint8_t>(std::clamp((width_mm + 5u) / 10u, 1u, 255u));
    base[22] = static_cast<uint8_t>(std::clamp((height_mm + 5u) / 10u, 1u, 255u));

    // Gamma = 2.20 ((2.20 * 100) - 100 = 120)
    base[23] = 120u;

    // Feature support: RGB 4:4:4 + YCrCb 4:4:4 (0x18) + Preferred Timing Mode (0x02) + Continuous Freq (0x01)
    base[24] = 0x1Bu;

    // Standard sRGB / Rec.709 CIE 1931 chromaticity coordinates
    static constexpr uint8_t kSrgbChromaticity[10] = {
        0xEEu, 0x91u, 0xA3u, 0x54u, 0x4Cu, 0x99u, 0x26u, 0x0Fu, 0x50u, 0x54u
    };
    std::memcpy(base + 25, kSrgbChromaticity, sizeof(kSrgbChromaticity));

    // Established timings: none forced (prefer native DTDs)
    base[35] = 0x00u;
    base[36] = 0x00u;
    base[37] = 0x00u;

    // Standard timings (8 slots): unused = 0x01 0x01
    for (size_t i = 0; i < 8u; ++i) {
        base[38 + i * 2u] = 0x01u;
        base[39 + i * 2u] = 0x01u;
    }

    // Descriptor 0 (bytes 54..71): Primary Preferred DTD
    write_dtd_18(base + 54, dtd0_timing, width_mm, height_mm);

    // Descriptor 1 (bytes 72..89): Secondary DTD if provided and fits DTD ceiling, else serial string
    bool wrote_second_dtd = false;
    if (params.mode_count >= 2u) {
        CvtTiming sec{};
        if (compute_cvt_rbv2_timing(
                params.modes[1].width,
                params.modes[1].height,
                params.modes[1].refresh_hz,
                sec
            ) && !sec.dtd_clock_capped) {
            write_dtd_18(base + 72, sec, width_mm, height_mm);
            wrote_second_dtd = true;
        }
    }
    if (!wrote_second_dtd) {
        write_ascii_descriptor(base + 72, 0xFFu, "ZB-IDD-0001");
    }

    // Descriptor 2 (bytes 90..107): Display Range Limits (0xFD)
    write_range_limits_descriptor(
        base + 90,
        ZB_IDD_MIN_REFRESH_HZ,
        std::max<uint32_t>(max_v_hz, 60u),
        24u,
        std::max<uint32_t>(max_h_khz, 120u),
        std::max<uint32_t>(max_pclk_mhz, 300u)
    );

    // Descriptor 3 (bytes 108..125): Monitor Name (0xFC)
    write_ascii_descriptor(base + 108, 0xFCu, "ZeroBound IDD");

    // Extension flag: 1 CTA-861 extension block follows
    base[126] = 1u;
    (void)finalize_checksum(base);

    // ------------------------------------------------------------------------
    // Block 1: CTA-861-G Extension Block (128 bytes)
    // ------------------------------------------------------------------------
    cta[0] = 0x02u; // CTA-861 tag
    cta[1] = 0x03u; // Revision 3

    size_t cursor = 4u;

    // 1) Video Data Block (Tag 2): collect unique standard VICs from mode list
    uint8_t vics[8]{};
    size_t vic_count = 0;
    for (size_t i = 0; i < params.mode_count && vic_count < 8u; ++i) {
        const uint8_t vic = match_cta_vic(
            params.modes[i].width,
            params.modes[i].height,
            params.modes[i].refresh_hz
        );
        if (vic != 0u) {
            bool dup = false;
            for (size_t k = 0; k < vic_count; ++k) {
                if (vics[k] == vic) {
                    dup = true;
                    break;
                }
            }
            if (!dup) {
                vics[vic_count++] = vic;
            }
        }
    }
    if (vic_count > 0u && cursor + 1u + vic_count < 90u) {
        cta[cursor++] = static_cast<uint8_t>((2u << 5u) | (vic_count & 0x1Fu));
        for (size_t k = 0; k < vic_count; ++k) {
            cta[cursor++] = vics[k];
        }
    }

    // 2) HDMI Forum Vendor-Specific Data Block (OUI C4-5D-D8) for high-bandwidth signaling
    if (cursor + 8u < 90u) {
        cta[cursor++] = static_cast<uint8_t>((3u << 5u) | 7u); // Tag 3 (VSDB), length 7
        cta[cursor++] = 0xD8u;                                 // IEEE OUI LSB
        cta[cursor++] = 0x5Du;
        cta[cursor++] = 0xC4u;                                 // IEEE OUI MSB
        cta[cursor++] = 0x01u;                                 // Version 1
        // Max TMDS character rate in 5 MHz units (e.g., 120 = 600 MHz for HDMI 2.0/2.1 FRL)
        cta[cursor++] = static_cast<uint8_t>(std::clamp((max_pclk_mhz + 4u) / 5u, 60u, 120u));
        cta[cursor++] = 0x80u;                                 // SCDC present
        cta[cursor++] = any_hdr ? 0x03u : 0x00u;               // 10-bit / 12-bit deep color 4:2:0
    }

    // 3) Colorimetry & HDR Static Metadata Data Blocks (Extended Tag 7)
    if (any_hdr && cursor + 11u < 90u) {
        // Colorimetry Data Block (ext tag 0x05): BT2020_RGB | BT2020_YCC
        cta[cursor++] = static_cast<uint8_t>((7u << 5u) | 3u);
        cta[cursor++] = 0x05u;
        cta[cursor++] = 0xC0u; // BT2020_RGB (bit7) | BT2020_YCC (bit6)
        cta[cursor++] = 0x00u;

        // HDR Static Metadata Data Block (ext tag 0x06): SDR + SMPTE ST 2084 PQ
        cta[cursor++] = static_cast<uint8_t>((7u << 5u) | 6u);
        cta[cursor++] = 0x06u;
        cta[cursor++] = 0x05u; // ET_0 (SDR) | ET_2 (SMPTE ST 2084 PQ)
        cta[cursor++] = 0x01u; // Static Metadata Type 1
        cta[cursor++] = 0x84u; // Desired Content Max Luminance (~1000 nits)
        cta[cursor++] = 0x62u; // Desired Content Max Frame-average Luminance (~400 nits)
        cta[cursor++] = 0x01u; // Desired Content Min Luminance
    }

    // Record start offset of Extension DTDs
    cta[2] = static_cast<uint8_t>(cursor);

    // Emit extra non-primary DTDs that fit into remaining CTA-861 block space (up to byte 126)
    uint8_t cta_dtd_count = 0;
    const size_t start_mode_idx = wrote_second_dtd ? 2u : 1u;
    for (size_t i = start_mode_idx; i < params.mode_count && (cursor + 18u) <= 126u; ++i) {
        CvtTiming t{};
        if (compute_cvt_rbv2_timing(
                params.modes[i].width,
                params.modes[i].height,
                params.modes[i].refresh_hz,
                t
            ) && !t.dtd_clock_capped) {
            write_dtd_18(cta + cursor, t, width_mm, height_mm);
            cursor += 18u;
            ++cta_dtd_count;
        }
    }

    // Byte 3: Underscan (0x80) | YCbCr 4:4:4 (0x20) | YCbCr 4:2:2 (0x10) | native DTD count
    cta[3] = static_cast<uint8_t>(0xB0u | (cta_dtd_count & 0x0Fu));
    (void)finalize_checksum(cta);

    return true;
}

uint8_t edid_block_checksum_sum(const uint8_t* block128) noexcept {
    if (block128 == nullptr) {
        return 1u;
    }
    uint32_t sum = 0;
    for (size_t i = 0; i < 128u; ++i) {
        sum += block128[i];
    }
    return static_cast<uint8_t>(sum & 0xFFu);
}

bool validate_edid_256(const uint8_t* edid256, size_t len) noexcept {
    if (edid256 == nullptr || len < ZB_IDD_EDID_TOTAL_BYTES) {
        return false;
    }
    static constexpr uint8_t kExpectedHeader[8] = {0x00u, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0xFFu, 0x00u};
    if (std::memcmp(edid256, kExpectedHeader, sizeof(kExpectedHeader)) != 0) {
        return false;
    }
    if (edid256[18] != 1u || edid256[19] != 4u) {
        return false;
    }
    if (edid256[126] < 1u) {
        return false;
    }
    if (edid_block_checksum_sum(edid256) != 0u) {
        return false;
    }

    const uint8_t* cta = edid256 + ZB_IDD_EDID_BASE_BYTES;
    if (cta[0] != 0x02u || cta[1] != 0x03u) {
        return false;
    }
    if (cta[2] < 4u || cta[2] > 127u) {
        return false;
    }
    if (edid_block_checksum_sum(cta) != 0u) {
        return false;
    }
    return true;
}

bool decode_edid_dtd(const uint8_t* dtd18, EdidDtdDecoded& out_decoded) noexcept {
    if (dtd18 == nullptr) {
        return false;
    }
    const uint16_t pclk_10khz = static_cast<uint16_t>(
        static_cast<uint16_t>(dtd18[0]) | (static_cast<uint16_t>(dtd18[1]) << 8u)
    );
    if (pclk_10khz == 0u) {
        return false; // Display descriptor, not a timing descriptor
    }

    const uint32_t h_active = static_cast<uint32_t>(dtd18[2]) |
                              ((static_cast<uint32_t>(dtd18[4]) & 0xF0u) << 4u);
    const uint32_t h_blank = static_cast<uint32_t>(dtd18[3]) |
                             ((static_cast<uint32_t>(dtd18[4]) & 0x0Fu) << 8u);
    const uint32_t v_active = static_cast<uint32_t>(dtd18[5]) |
                              ((static_cast<uint32_t>(dtd18[7]) & 0xF0u) << 4u);
    const uint32_t v_blank = static_cast<uint32_t>(dtd18[6]) |
                             ((static_cast<uint32_t>(dtd18[7]) & 0x0Fu) << 8u);

    if (h_active == 0u || v_active == 0u) {
        return false;
    }

    const uint32_t h_sync_offset = static_cast<uint32_t>(dtd18[8]) |
                                   (((static_cast<uint32_t>(dtd18[11]) >> 6u) & 0x03u) << 8u);
    const uint32_t h_sync_width = static_cast<uint32_t>(dtd18[9]) |
                                  (((static_cast<uint32_t>(dtd18[11]) >> 4u) & 0x03u) << 8u);
    const uint32_t v_sync_offset = ((static_cast<uint32_t>(dtd18[10]) >> 4u) & 0x0Fu) |
                                   (((static_cast<uint32_t>(dtd18[11]) >> 2u) & 0x03u) << 4u);
    const uint32_t v_sync_width = (static_cast<uint32_t>(dtd18[10]) & 0x0Fu) |
                                  ((static_cast<uint32_t>(dtd18[11]) & 0x03u) << 4u);

    const uint32_t width_mm = static_cast<uint32_t>(dtd18[12]) |
                              ((static_cast<uint32_t>(dtd18[14]) & 0xF0u) << 4u);
    const uint32_t height_mm = static_cast<uint32_t>(dtd18[13]) |
                               ((static_cast<uint32_t>(dtd18[14]) & 0x0Fu) << 8u);

    const uint64_t pclk_hz = static_cast<uint64_t>(pclk_10khz) * 10000ull;
    const uint64_t total_px = static_cast<uint64_t>(h_active + h_blank) *
                              static_cast<uint64_t>(v_active + v_blank);

    out_decoded.width = h_active;
    out_decoded.height = v_active;
    out_decoded.h_blank = h_blank;
    out_decoded.v_blank = v_blank;
    out_decoded.h_sync_offset = h_sync_offset;
    out_decoded.h_sync_width = h_sync_width;
    out_decoded.v_sync_offset = v_sync_offset;
    out_decoded.v_sync_width = v_sync_width;
    out_decoded.width_mm = width_mm;
    out_decoded.height_mm = height_mm;
    out_decoded.pixel_clock_hz = pclk_hz;
    out_decoded.refresh_hz = (total_px > 0ull)
        ? (static_cast<double>(pclk_hz) / static_cast<double>(total_px))
        : 0.0;
    return true;
}

bool decode_edid_range_limits(
    const uint8_t* edid128,
    uint32_t& out_max_v_rate_hz,
    uint32_t& out_max_h_rate_khz,
    uint32_t& out_max_pixel_clock_mhz
) noexcept {
    if (edid128 == nullptr) {
        return false;
    }
    for (size_t offset = 54u; offset <= 108u; offset += 18u) {
        const uint8_t* d = edid128 + offset;
        if (d[0] == 0x00u && d[1] == 0x00u && d[2] == 0x00u && d[3] == 0xFDu) {
            const uint8_t flags = d[4];
            out_max_v_rate_hz = static_cast<uint32_t>(d[6]) + (((flags & 0x02u) != 0u) ? 255u : 0u);
            out_max_h_rate_khz = static_cast<uint32_t>(d[8]) + (((flags & 0x08u) != 0u) ? 255u : 0u);
            out_max_pixel_clock_mhz = static_cast<uint32_t>(d[9]) * 10u;
            return true;
        }
    }
    return false;
}

bool edid_cta861_has_hdr10_metadata(const uint8_t* edid256) noexcept {
    if (!validate_edid_256(edid256, ZB_IDD_EDID_TOTAL_BYTES)) {
        return false;
    }
    const uint8_t* cta = edid256 + ZB_IDD_EDID_BASE_BYTES;
    const size_t dtd_offset = cta[2];
    size_t pos = 4u;
    while (pos < dtd_offset && pos < 127u) {
        const uint8_t hdr = cta[pos];
        const uint8_t tag = static_cast<uint8_t>((hdr >> 5u) & 0x07u);
        const size_t len = static_cast<size_t>(hdr & 0x1Fu);
        if (pos + 1u + len > dtd_offset) {
            break;
        }
        if (tag == 7u && len >= 3u) {
            const uint8_t ext_tag = cta[pos + 1u];
            const uint8_t eotf_bits = cta[pos + 2u];
            if (ext_tag == 0x06u && (eotf_bits & 0x04u) != 0u) {
                return true; // SMPTE ST 2084 PQ supported
            }
        }
        pos += 1u + len;
    }
    return false;
}

} // namespace zb::idd
