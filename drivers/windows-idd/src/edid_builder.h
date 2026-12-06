#ifndef ZB_IDD_EDID_BUILDER_H
#define ZB_IDD_EDID_BUILDER_H

#include "zb_idd_ioctl.h"

#include <array>
#include <cstddef>
#include <cstdint>

namespace zb::idd {

struct CvtTiming {
    uint32_t h_active = 0;
    uint32_t h_blank = 0;
    uint32_t h_front_porch = 0;
    uint32_t h_sync_width = 0;
    uint32_t v_active = 0;
    uint32_t v_blank = 0;
    uint32_t v_front_porch = 0;
    uint32_t v_sync_width = 0;
    uint64_t pixel_clock_hz = 0;
    uint32_t effective_refresh_hz = 0;
    bool dtd_clock_capped = false;
};

struct EdidDtdDecoded {
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t h_blank = 0;
    uint32_t v_blank = 0;
    uint32_t h_sync_offset = 0;
    uint32_t h_sync_width = 0;
    uint32_t v_sync_offset = 0;
    uint32_t v_sync_width = 0;
    uint32_t width_mm = 0;
    uint32_t height_mm = 0;
    uint64_t pixel_clock_hz = 0;
    double refresh_hz = 0.0;
};

struct EdidBuildParams {
    uint32_t connector_index = 0;
    uint32_t flags = ZB_IDD_FLAG_NONE;
    uint32_t physical_width_mm = 0;
    uint32_t physical_height_mm = 0;
    const ZbIddDisplayMode* modes = nullptr;
    size_t mode_count = 0;
};

// Computes CVT-RBv2 reduced-blanking timing for any custom resolution & refresh rate
// (16:9, 21:9 ultrawide, 20:9 mobile, 4K144, up to 240Hz).
bool compute_cvt_rbv2_timing(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    CvtTiming& out_timing
) noexcept;

// Generates a standards-compliant 256-byte EDID 1.4 Base Block + CTA-861-G Extension Block.
// Both 128-byte blocks are guaranteed to have byte-sum % 256 == 0.
bool build_edid_14_cta861(
    const EdidBuildParams& params,
    std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES>& out_edid
) noexcept;

// Computes raw modulo-256 sum of a 128-byte EDID block (0 == valid checksum).
uint8_t edid_block_checksum_sum(const uint8_t* block128) noexcept;

// Validates header, version 1.4, CTA-861 extension tag/revision, and both checksums.
bool validate_edid_256(const uint8_t* edid256, size_t len) noexcept;

// Decodes an 18-byte EDID Detailed Timing Descriptor (DTD) into pixels, blanking & clock.
bool decode_edid_dtd(const uint8_t* dtd18, EdidDtdDecoded& out_decoded) noexcept;

// Extracts max V-rate (Hz) and max pixel clock (MHz) from the Base Block Display Range Limits (0xFD).
bool decode_edid_range_limits(
    const uint8_t* edid128,
    uint32_t& out_max_v_rate_hz,
    uint32_t& out_max_h_rate_khz,
    uint32_t& out_max_pixel_clock_mhz
) noexcept;

// Checks whether the CTA-861 extension block contains an HDR Static Metadata Data Block (SMPTE ST 2084).
bool edid_cta861_has_hdr10_metadata(const uint8_t* edid256) noexcept;

} // namespace zb::idd

#endif /* ZB_IDD_EDID_BUILDER_H */
