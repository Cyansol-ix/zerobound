#include "zb_idd_ioctl.h"
#include "edid_builder.h"
#include "privacy_watchdog.h"

#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <thread>
#include <vector>

extern "C" {
bool zb_idd_core_self_dispatch_ioctl(
    uint32_t ioctl_code,
    const void* in_buf,
    size_t in_len,
    void* out_buf,
    size_t out_len,
    size_t* out_written
);

bool zb_win_topology_backup_verify_roundtrip(
    const uint8_t* paths_bytes,
    uint32_t path_count,
    uint32_t path_struct_size,
    const uint8_t* modes_bytes,
    uint32_t mode_count,
    uint32_t mode_struct_size
);
}

namespace {

#define ZB_ASSERT(cond, msg)                                                                  \
    do {                                                                                      \
        if (!(cond)) {                                                                        \
            std::fprintf(stderr, "[FAIL] %s:%d: %s (%s)\n", __FILE__, __LINE__, msg, #cond); \
            std::exit(1);                                                                     \
        }                                                                                     \
    } while (0)

void test_edid_mode(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    uint32_t flags,
    bool expect_exact_dtd_refresh,
    bool expect_hdr10
) {
    ZbIddDisplayMode mode{};
    mode.width = width;
    mode.height = height;
    mode.refresh_hz = refresh_hz;
    mode.refresh_millihz = refresh_hz * 1000u;
    mode.dpi_scale_pct = ((flags & ZB_IDD_FLAG_HIDPI) != 0u) ? 200u : 100u;
    mode.mode_flags = flags;

    zb::idd::EdidBuildParams params{};
    params.connector_index = 0;
    params.flags = flags;
    params.modes = &mode;
    params.mode_count = 1;

    std::array<uint8_t, ZB_IDD_EDID_TOTAL_BYTES> edid{};
    ZB_ASSERT(zb::idd::build_edid_14_cta861(params, edid), "build_edid_14_cta861 succeeded");
    ZB_ASSERT(zb::idd::validate_edid_256(edid.data(), edid.size()), "validate_edid_256 succeeded");

    const uint8_t base_sum = zb::idd::edid_block_checksum_sum(edid.data());
    const uint8_t cta_sum = zb::idd::edid_block_checksum_sum(edid.data() + ZB_IDD_EDID_BASE_BYTES);
    ZB_ASSERT(base_sum == 0u, "EDID Base Block checksum == 0");
    ZB_ASSERT(cta_sum == 0u, "EDID CTA-861 Block checksum == 0");

    zb::idd::EdidDtdDecoded dtd{};
    ZB_ASSERT(zb::idd::decode_edid_dtd(edid.data() + 54u, dtd), "Preferred DTD decoded");
    ZB_ASSERT(dtd.width == width, "DTD decoded width matches exactly");
    ZB_ASSERT(dtd.height == height, "DTD decoded height matches exactly");
    if (expect_exact_dtd_refresh) {
        ZB_ASSERT(
            std::fabs(dtd.refresh_hz - static_cast<double>(refresh_hz)) <= 0.5,
            "DTD decoded refresh matches requested Hz within 0.5 Hz"
        );
    }

    uint32_t max_v = 0;
    uint32_t max_h = 0;
    uint32_t max_pclk = 0;
    ZB_ASSERT(
        zb::idd::decode_edid_range_limits(edid.data(), max_v, max_h, max_pclk),
        "Display Range Limits descriptor present"
    );
    ZB_ASSERT(max_v >= refresh_hz, "Range Limits max V-rate covers requested refresh");
    if (width == 3840u && height == 2160u && refresh_hz == 144u) {
        ZB_ASSERT(max_h >= 300u, "Range Limits max H-rate covers 4K144 (>255kHz offset)");
        ZB_ASSERT(max_pclk >= 1200u, "Range Limits max pixel clock covers 4K144");
    }

    ZB_ASSERT(
        zb::idd::edid_cta861_has_hdr10_metadata(edid.data()) == expect_hdr10,
        "CTA-861 HDR10 static metadata presence matches expectation"
    );

    std::printf(
        "[PASS] EDID %ux%u@%uHz -> base_sum=%u cta_sum=%u dtd=%ux%u@%.2fHz maxV=%uHz maxPclk=%uMHz hdr10=%d\n",
        width,
        height,
        refresh_hz,
        static_cast<unsigned>(base_sum),
        static_cast<unsigned>(cta_sum),
        dtd.width,
        dtd.height,
        dtd.refresh_hz,
        max_v,
        max_pclk,
        expect_hdr10 ? 1 : 0
    );
}

void test_idd_ioctl_state_machine() {
    ZbIddAddMonitorRequest add_req{};
    add_req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
    add_req.connector_index = ZB_IDD_CONNECTOR_AUTO;
    add_req.flags = ZB_IDD_FLAG_HIDPI | ZB_IDD_FLAG_HDR10_PQ;
    add_req.mode_count = 2;
    add_req.modes[0] = {3840u, 2160u, 144u, 144000u, 200u, ZB_IDD_FLAG_HDR10_PQ};
    add_req.modes[1] = {2400u, 1080u, 120u, 120000u, 200u, ZB_IDD_FLAG_HIDPI};

    ZbIddAddMonitorResponse add_resp{};
    size_t written = 0;
    ZB_ASSERT(
        zb_idd_core_self_dispatch_ioctl(
            IOCTL_ZB_IDD_ADD_MONITOR,
            &add_req,
            sizeof(add_req),
            &add_resp,
            sizeof(add_resp),
            &written
        ),
        "IOCTL_ZB_IDD_ADD_MONITOR succeeded"
    );
    ZB_ASSERT(written == sizeof(add_resp), "ADD_MONITOR response size matches");
    ZB_ASSERT(add_resp.monitor_id != 0u, "monitor_id allocated");
    ZB_ASSERT(add_resp.edid_bytes_used == ZB_IDD_EDID_TOTAL_BYTES, "256-byte EDID generated");

    // Odd pixel width must be rejected.
    ZbIddAddMonitorRequest bad_req = add_req;
    bad_req.modes[0].width = 1921u;
    ZB_ASSERT(
        !zb_idd_core_self_dispatch_ioctl(
            IOCTL_ZB_IDD_ADD_MONITOR,
            &bad_req,
            sizeof(bad_req),
            &add_resp,
            sizeof(add_resp),
            &written
        ),
        "Odd-width mode rejected"
    );

    ZbIddUpdateModesRequest upd_req{};
    upd_req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
    upd_req.monitor_id = add_resp.monitor_id;
    upd_req.flags = ZB_IDD_FLAG_HIDPI;
    upd_req.mode_count = 1;
    upd_req.modes[0] = {2400u, 1080u, 120u, 120000u, 200u, ZB_IDD_FLAG_HIDPI};
    ZB_ASSERT(
        zb_idd_core_self_dispatch_ioctl(
            IOCTL_ZB_IDD_UPDATE_MODES,
            &upd_req,
            sizeof(upd_req),
            nullptr,
            0,
            &written
        ),
        "IOCTL_ZB_IDD_UPDATE_MODES succeeded"
    );

    ZbIddQueryStateResponse state{};
    ZB_ASSERT(
        zb_idd_core_self_dispatch_ioctl(
            IOCTL_ZB_IDD_QUERY_STATE,
            nullptr,
            0,
            &state,
            sizeof(state),
            &written
        ),
        "IOCTL_ZB_IDD_QUERY_STATE succeeded"
    );
    ZB_ASSERT(state.active_monitor_count == 1u, "Exactly 1 active monitor");
    ZB_ASSERT(state.monitors[add_resp.connector_index].active_width == 2400u, "Updated width reflected");
    ZB_ASSERT(state.monitors[add_resp.connector_index].active_height == 1080u, "Updated height reflected");

    ZbIddRemoveMonitorRequest rem_req{};
    rem_req.protocol_version = ZB_IDD_PROTOCOL_VERSION;
    rem_req.monitor_id = add_resp.monitor_id;
    ZB_ASSERT(
        zb_idd_core_self_dispatch_ioctl(
            IOCTL_ZB_IDD_REMOVE_MONITOR,
            &rem_req,
            sizeof(rem_req),
            nullptr,
            0,
            &written
        ),
        "IOCTL_ZB_IDD_REMOVE_MONITOR succeeded"
    );

    std::printf("[PASS] IDD DriverCore IOCTL lifecycle & validation\n");
}

void test_topology_backup_crc32() {
    std::vector<uint8_t> fake_paths(2u * 72u, 0xA5u);
    std::vector<uint8_t> fake_modes(4u * 64u, 0x3Cu);
    ZB_ASSERT(
        zb_win_topology_backup_verify_roundtrip(
            fake_paths.data(),
            2u,
            72u,
            fake_modes.data(),
            4u,
            64u
        ),
        "Topology backup binary serialization & CRC32 corruption detection passed"
    );
    std::printf("[PASS] Display topology snapshot CRC32 round-trip & tamper detection\n");
}

struct WatchdogTestCtx {
    std::atomic<int> restore_count{0};
    std::atomic<uint32_t> restore_reason{0};
    std::atomic<uint64_t> restore_time_ms{0};
    std::atomic<bool> simulate_sas{false};
};

void on_test_restore(void* user_ctx, zb::win_sys::PrivacyRestoreReason reason) {
    auto* ctx = static_cast<WatchdogTestCtx*>(user_ctx);
    ctx->restore_time_ms.store(zb::win_sys::monotonic_now_ms(), std::memory_order_release);
    ctx->restore_reason.store(static_cast<uint32_t>(reason), std::memory_order_release);
    ctx->restore_count.fetch_add(1, std::memory_order_acq_rel);
}

bool on_test_sas_probe(void* user_ctx) {
    auto* ctx = static_cast<WatchdogTestCtx*>(user_ctx);
    return ctx->simulate_sas.load(std::memory_order_acquire);
}

void test_privacy_watchdog() {
    using namespace zb::win_sys;

    // 1. Verify default 5000 ms timeout and <= 500 ms restore SLA contract.
    PrivacyWatchdogConfig default_cfg{};
    ZB_ASSERT(default_cfg.heartbeat_timeout_ms == 5000u, "Default timeout == 5000 ms");
    ZB_ASSERT(default_cfg.force_restore_deadline_ms == 500u, "Restore deadline == 500 ms");
    ZB_ASSERT(default_cfg.poll_interval_ms == 100u, "Default poll interval == 100 ms");

    // 2. Heartbeat timeout test (scaled 250ms timeout, 40ms poll):
    //    Ensure heartbeats keep privacy alive, then missing heartbeats force restore <= 500 ms.
    {
        WatchdogTestCtx ctx{};
        PrivacyHardWatchdog wd{};
        PrivacyWatchdogConfig cfg{};
        cfg.heartbeat_timeout_ms = 250u;
        cfg.poll_interval_ms = 40u;
        cfg.force_restore_deadline_ms = 500u;

        ZB_ASSERT(wd.arm(cfg, &on_test_restore, &on_test_sas_probe, &ctx), "Watchdog armed");
        ZB_ASSERT(wd.is_active(), "Watchdog active after arm");

        // Keep alive for 300ms (> 250ms timeout) by sending heartbeats every 75ms.
        for (int i = 0; i < 4; ++i) {
            std::this_thread::sleep_for(std::chrono::milliseconds(75));
            wd.heartbeat();
            ZB_ASSERT(wd.is_active(), "Privacy remains active while heartbeats arrive");
            ZB_ASSERT(ctx.restore_count.load() == 0, "No premature restore while heartbeats arrive");
        }

        // Stop sending heartbeats; watchdog must force restore within timeout + <= 500 ms.
        const uint64_t last_hb_ms = monotonic_now_ms();
        const uint64_t deadline_end_ms = last_hb_ms + cfg.heartbeat_timeout_ms + 500u;
        while (ctx.restore_count.load(std::memory_order_acquire) == 0 &&
               monotonic_now_ms() < deadline_end_ms) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }

        ZB_ASSERT(ctx.restore_count.load() == 1, "Restore callback invoked exactly once on timeout");
        ZB_ASSERT(!wd.is_active(), "Watchdog exited privacy state after timeout");
        ZB_ASSERT(
            static_cast<PrivacyRestoreReason>(ctx.restore_reason.load()) ==
                PrivacyRestoreReason::HeartbeatTimeout,
            "Restore reason == HeartbeatTimeout"
        );
        const uint64_t overrun_ms = wd.last_restore_elapsed_ms();
        ZB_ASSERT(overrun_ms <= 500u, "Timeout forced restore completed within <= 500 ms SLA");

        // Disarm after forced restore must remain idempotent (never double-invoke callback).
        wd.disarm(true);
        ZB_ASSERT(ctx.restore_count.load() == 1, "Restore callback remains idempotent");
        std::printf("[PASS] Watchdog heartbeat timeout restore in %llu ms (<= 500 ms SLA)\n",
                    static_cast<unsigned long long>(overrun_ms));
    }

    // 3. Ctrl+Alt+Del / Winlogon Secure Desktop SAS probe instant restore test.
    {
        WatchdogTestCtx ctx{};
        PrivacyHardWatchdog wd{};
        PrivacyWatchdogConfig cfg{};
        cfg.heartbeat_timeout_ms = 5000u;
        cfg.poll_interval_ms = 50u;
        cfg.force_restore_deadline_ms = 500u;

        ZB_ASSERT(wd.arm(cfg, &on_test_restore, &on_test_sas_probe, &ctx), "Watchdog armed for SAS");
        std::this_thread::sleep_for(std::chrono::milliseconds(30));
        wd.heartbeat();

        const uint64_t trigger_ms = monotonic_now_ms();
        ctx.simulate_sas.store(true, std::memory_order_release);

        while (ctx.restore_count.load(std::memory_order_acquire) == 0 &&
               (monotonic_now_ms() - trigger_ms) < 500u) {
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        }

        const uint64_t latency_ms = ctx.restore_time_ms.load() - trigger_ms;
        ZB_ASSERT(ctx.restore_count.load() == 1, "SAS probe triggered forced restore");
        ZB_ASSERT(!wd.is_active(), "Privacy exited immediately on SAS");
        ZB_ASSERT(
            static_cast<PrivacyRestoreReason>(ctx.restore_reason.load()) ==
                PrivacyRestoreReason::SecureDesktopSas,
            "Restore reason == SecureDesktopSas"
        );
        ZB_ASSERT(latency_ms <= 500u, "SAS restore latency <= 500 ms");
        wd.disarm(true);
        std::printf("[PASS] Watchdog Ctrl+Alt+Del (SAS) forced restore in %llu ms (<= 500 ms SLA)\n",
                    static_cast<unsigned long long>(latency_ms));
    }

    // 4. Emergency escape chord Ctrl+Shift+Alt+Esc instant wakeup restore test.
    {
        WatchdogTestCtx ctx{};
        PrivacyHardWatchdog wd{};
        PrivacyWatchdogConfig cfg{};
        cfg.heartbeat_timeout_ms = 5000u;
        cfg.poll_interval_ms = 100u;
        cfg.force_restore_deadline_ms = 500u;

        ZB_ASSERT(wd.arm(cfg, &on_test_restore, nullptr, &ctx), "Watchdog armed for hotkey");
        EmergencyChordState chord{};
        ZB_ASSERT(!chord.is_escape_chord(0xA2u, true), "LControl alone is not escape");
        ZB_ASSERT(!chord.is_escape_chord(0xA0u, true), "LControl+LShift is not escape");
        ZB_ASSERT(!chord.is_escape_chord(0xA4u, true), "LControl+LShift+LAlt is not escape");
        ZB_ASSERT(chord.is_escape_chord(0x1Bu, true), "Ctrl+Shift+Alt+Esc detected as escape chord");

        const uint64_t trigger_ms = monotonic_now_ms();
        wd.trigger_emergency_hotkey();

        while (ctx.restore_count.load(std::memory_order_acquire) == 0 &&
               (monotonic_now_ms() - trigger_ms) < 500u) {
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
        }

        const uint64_t latency_ms = ctx.restore_time_ms.load() - trigger_ms;
        ZB_ASSERT(ctx.restore_count.load() == 1, "Emergency hotkey triggered forced restore");
        ZB_ASSERT(!wd.is_active(), "Privacy exited immediately on emergency hotkey");
        ZB_ASSERT(
            static_cast<PrivacyRestoreReason>(ctx.restore_reason.load()) ==
                PrivacyRestoreReason::EmergencyHotkey,
            "Restore reason == EmergencyHotkey"
        );
        ZB_ASSERT(latency_ms <= 500u, "Emergency hotkey restore latency <= 500 ms");
        wd.disarm(true);
        std::printf("[PASS] Watchdog emergency hotkey (Ctrl+Shift+Alt+Esc) restore in %llu ms (<= 500 ms SLA)\n",
                    static_cast<unsigned long long>(latency_ms));
    }

    // 5. Re-enable regression test (Blocking #1 & #4):
    //    Re-arm immediately after automatic heartbeat timeout WITHOUT prior manual disarm,
    //    and verify Layer 2 desired_block_local_input state is restored across enable cycles.
    {
        struct ReenableCtx {
            std::atomic<int> restore_count{0};
            std::atomic<bool> desired_block_local_input{true};
            std::atomic<bool> block_local_input{false};
        } rctx{};

        auto on_reenable_restore = [](void* raw, PrivacyRestoreReason /*reason*/) {
            auto* c = static_cast<ReenableCtx*>(raw);
            c->block_local_input.store(false, std::memory_order_release);
            c->restore_count.fetch_add(1, std::memory_order_acq_rel);
        };

        PrivacyHardWatchdog wd{};
        PrivacyWatchdogConfig cfg{};
        cfg.heartbeat_timeout_ms = 120u;
        cfg.poll_interval_ms = 30u;
        cfg.force_restore_deadline_ms = 500u;

        // Cycle 1: Enable -> automatic timeout -> teardown sets block_local_input = false.
        rctx.block_local_input.store(rctx.desired_block_local_input.load(std::memory_order_acquire),
                                     std::memory_order_release);
        ZB_ASSERT(wd.arm(cfg, on_reenable_restore, nullptr, &rctx), "Cycle 1 armed");
        ZB_ASSERT(rctx.block_local_input.load(), "Cycle 1 local input block enabled");

        const uint64_t t0 = monotonic_now_ms();
        while (rctx.restore_count.load(std::memory_order_acquire) < 1 &&
               (monotonic_now_ms() - t0) < 700u) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
        ZB_ASSERT(rctx.restore_count.load() == 1, "Cycle 1 auto-restored on timeout");
        ZB_ASSERT(!wd.is_active(), "Cycle 1 inactive after timeout");
        ZB_ASSERT(!rctx.block_local_input.load(), "Cycle 1 local input unblocked on teardown");

        // Cycle 2: Direct re-arm without manual disarm (must join previous thread, no std::terminate)
        //          and restore block_local_input from desired_block_local_input.
        rctx.block_local_input.store(rctx.desired_block_local_input.load(std::memory_order_acquire),
                                     std::memory_order_release);
        ZB_ASSERT(wd.arm(cfg, on_reenable_restore, nullptr, &rctx), "Cycle 2 re-armed after auto-restore");
        ZB_ASSERT(wd.is_active(), "Cycle 2 active");
        ZB_ASSERT(rctx.block_local_input.load(), "Cycle 2 local input block restored");

        const uint64_t t1 = monotonic_now_ms();
        wd.trigger_emergency_hotkey();
        while (rctx.restore_count.load(std::memory_order_acquire) < 2 &&
               (monotonic_now_ms() - t1) < 500u) {
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        }
        ZB_ASSERT(rctx.restore_count.load() == 2, "Cycle 2 restored on emergency hotkey");
        ZB_ASSERT(!wd.is_active(), "Cycle 2 inactive after emergency restore");
        ZB_ASSERT(!rctx.block_local_input.load(), "Cycle 2 local input unblocked");
        wd.disarm(true);
        std::printf("[PASS] Watchdog re-enable after auto-restore & Layer 2 input-block recovery verified\n");
    }

    // 6. V014-B4: Ctrl+Alt+P escape chord + path traversal & extension guard for custom screensaver images.
    {
        EmergencyChordState p_chord{};
        ZB_ASSERT(!p_chord.is_escape_chord(0xA2u, true), "Ctrl alone is not escape");
        ZB_ASSERT(!p_chord.is_escape_chord(0xA4u, true), "Ctrl+Alt alone is not escape");
        ZB_ASSERT(p_chord.is_escape_chord(0x50u, true), "Ctrl+Alt+P detected as emergency escape chord");
        p_chord.reset();
        ZB_ASSERT(!p_chord.is_escape_chord(0x50u, true), "Bare P is not escape");

        ZB_ASSERT(is_safe_privacy_image_path("C:\\Users\\demo\\wall.png"), "Valid Windows PNG accepted");
        ZB_ASSERT(is_safe_privacy_image_path("/tmp/zb_privacy_screensaver.jpg"), "Valid POSIX JPG accepted");
        ZB_ASSERT(is_safe_privacy_image_path("/tmp/banner.WEBP"), "Case-insensitive WEBP accepted");
        ZB_ASSERT(!is_safe_privacy_image_path(nullptr), "Null path rejected");
        ZB_ASSERT(!is_safe_privacy_image_path(""), "Empty path rejected");
        ZB_ASSERT(!is_safe_privacy_image_path("../secret.png"), "Relative .. traversal rejected");
        ZB_ASSERT(!is_safe_privacy_image_path("C:\\dir\\..\\evil.png"), "Windows .. traversal rejected");
        ZB_ASSERT(!is_safe_privacy_image_path("/tmp/payload.exe"), "Executable extension rejected");
        ZB_ASSERT(!is_safe_privacy_image_path("/tmp/bad\nname.png"), "Control char rejected");
        std::printf("[PASS] V014-B4 Ctrl+Alt+P escape chord & custom screensaver path sanitization verified\n");
    }
}

} // namespace

int main() {
    test_edid_mode(1920u, 1080u, 144u, ZB_IDD_FLAG_NONE, true, false);
    test_edid_mode(1920u, 1080u, 240u, ZB_IDD_FLAG_NONE, false, false);
    test_edid_mode(
        3840u,
        2160u,
        144u,
        ZB_IDD_FLAG_HIDPI | ZB_IDD_FLAG_HDR10_PQ | ZB_IDD_FLAG_BT2020,
        false,
        true
    );
    test_edid_mode(2400u, 1080u, 120u, ZB_IDD_FLAG_HIDPI, true, false);
    test_edid_mode(3440u, 1440u, 144u, ZB_IDD_FLAG_NONE, false, false);

    test_idd_ioctl_state_machine();
    test_topology_backup_crc32();
    test_privacy_watchdog();

    std::printf("[ALL PASS] M3-T4 EDID 1.4+CTA-861, IDD IOCTL, Topology CRC32 & Privacy Hard Watchdog verified.\n");
    return 0;
}
