#include "zb_native_macos.h"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#ifdef __APPLE__
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <pthread/qos.h>
#include <unistd.h>
#endif

extern "C" {
bool zb_mac_virtual_display_is_owned(uint32_t display_id);
}

namespace zb::mac_sys {

constexpr uint64_t kMacPrivacyHeartbeatTimeoutMs = 5000u;
constexpr uint64_t kMacPrivacyPollIntervalMs = 100u;
constexpr uint64_t kMacPrivacyMainQueueWaitMs = 150u;

inline uint64_t mac_monotonic_now_ms() noexcept {
    const auto now = std::chrono::steady_clock::now().time_since_epoch();
    const auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(now).count();
    return static_cast<uint64_t>(ms > 0 ? ms : 0) + 1u;
}

#ifdef __APPLE__

using PfnDisplayServicesGetBrightness = int (*)(CGDirectDisplayID, float*);
using PfnDisplayServicesSetBrightness = int (*)(CGDirectDisplayID, float);

struct DisplayServicesApi {
    void* handle = nullptr;
    PfnDisplayServicesGetBrightness get_brightness = nullptr;
    PfnDisplayServicesSetBrightness set_brightness = nullptr;

    bool load() noexcept {
        if (handle != nullptr) {
            return true;
        }
        handle = dlopen(
            "/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices",
            RTLD_LAZY | RTLD_LOCAL
        );
        if (handle == nullptr) {
            return false;
        }
        get_brightness = reinterpret_cast<PfnDisplayServicesGetBrightness>(
            dlsym(handle, "DisplayServicesGetBrightness")
        );
        set_brightness = reinterpret_cast<PfnDisplayServicesSetBrightness>(
            dlsym(handle, "DisplayServicesSetBrightness")
        );
        if (get_brightness == nullptr || set_brightness == nullptr) {
            dlclose(handle);
            handle = nullptr;
            get_brightness = nullptr;
            set_brightness = nullptr;
            return false;
        }
        return true;
    }

    void unload() noexcept {
        if (handle != nullptr) {
            dlclose(handle);
            handle = nullptr;
        }
        get_brightness = nullptr;
        set_brightness = nullptr;
    }
};

struct SavedMacBrightness {
    CGDirectDisplayID display_id = 0;
    float original_brightness = 0.5f;
};

// Bounded main-thread dispatch helper so watchdog teardown ALWAYS finishes well inside <= 500 ms.
static void run_on_main_bounded(uint64_t timeout_ms, dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
        return;
    }
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            block();
        }
        dispatch_semaphore_signal(sem);
    });
    const dispatch_time_t deadline = dispatch_time(
        DISPATCH_TIME_NOW,
        static_cast<int64_t>(timeout_ms) * NSEC_PER_MSEC
    );
    (void)dispatch_semaphore_wait(sem, deadline);
}

class MacPrivacyController {
public:
    static MacPrivacyController& instance() noexcept {
        static MacPrivacyController ctrl;
        return ctrl;
    }

    ZbMacStatus set_enabled(bool enabled) noexcept {
        if (enabled) {
            return enable_ex(1u, 0u, desired_block_local_input_.load(std::memory_order_acquire), nullptr, nullptr);
        }
        return disable();
    }

    ZbMacStatus enable_ex(
        uint8_t mode,
        uint8_t style_id,
        bool block_local_input,
        const char* image_path_utf8,
        const char* caption_utf8
    ) noexcept {
        if (mode == 0u) {
            return disable();
        }
        if (mode > 2u || style_id > 3u) {
            return ZB_MAC_ERR_INVALID_ARG;
        }
        std::lock_guard<std::mutex> lock(lifecycle_mutex_);
        desired_block_local_input_.store(block_local_input, std::memory_order_release);

        {
            std::lock_guard<std::mutex> vlock(visual_mutex_);
            active_style_ = style_id;
            custom_caption_ = (caption_utf8 != nullptr) ? std::string(caption_utf8) : std::string();
            custom_image_path_ = (image_path_utf8 != nullptr) ? std::string(image_path_utf8) : std::string();
        }

        if (active_.load(std::memory_order_acquire)) {
            const uint8_t prev_mode = active_mode_.load(std::memory_order_acquire);
            active_mode_.store(mode, std::memory_order_release);
            block_local_input_.store(block_local_input, std::memory_order_release);
            if (prev_mode == 1u && mode == 2u) {
                restore_physical_brightness();
            } else if (prev_mode == 2u && mode == 1u) {
                dim_physical_brightness();
            }
            create_curtain_windows(session_gen_.load(std::memory_order_acquire), mode);
            heartbeat();
            return ZB_MAC_OK;
        }

        // Safely join any finished previous watchdog thread before spawning a new thread.
        if (watchdog_thread_.joinable()) {
            if (watchdog_thread_.get_id() != std::this_thread::get_id()) {
                watchdog_thread_.join();
            } else {
                watchdog_thread_.detach();
            }
        }

        const uint64_t gen = session_gen_.fetch_add(1u, std::memory_order_acq_rel) + 1u;
        active_mode_.store(mode, std::memory_order_release);
        block_local_input_.store(block_local_input, std::memory_order_release);

        // 1. Layer 1: Deploy ScreenCaptureKit-invisible full-screen NSWindows
        // (sharingType = NSWindowSharingNone) on all physical displays.
        // DisplayOff (mode=1) also dims brightness to 0.0; Screensaver (mode=2) keeps screen lit.
        create_curtain_windows(gen, mode);
        if (mode == 1u) {
            dim_physical_brightness();
        }

        // 2. Register screen-lock observer (com.apple.screenIsLocked) for instant physical escape.
        register_lock_observers();

        // 3. Layer 2: Start local physical input tap with Cmd+Opt+Ctrl+Esc & Ctrl+Opt+P escape chords.
        start_event_tap_thread();

        // 4. Arm independent high-priority POSIX/QoS 5000 ms hard watchdog thread.
        stop_watchdog_.store(false, std::memory_order_release);
        emergency_exit_.store(false, std::memory_order_release);
        teardown_executed_.store(false, std::memory_order_release);
        last_heartbeat_ms_.store(mac_monotonic_now_ms(), std::memory_order_release);
        active_.store(true, std::memory_order_release);

        try {
            watchdog_thread_ = std::thread([this]() noexcept { run_watchdog_loop(); });
        } catch (...) {
            active_.store(false, std::memory_order_release);
            teardown_layers_once(gen);
            return ZB_MAC_ERR_INTERNAL;
        }

        return ZB_MAC_OK;
    }

    uint32_t copy_window_numbers(uint32_t* out_ids, uint32_t cap) noexcept {
        if (out_ids == nullptr || cap == 0u) {
            return 0u;
        }
        std::lock_guard<std::mutex> lock(windows_mutex_);
        uint32_t count = 0u;
        for (CFTypeRef ref : curtain_windows_) {
            if (count >= cap) {
                break;
            }
            NSWindow* w = (__bridge NSWindow*)ref;
            if (w != nil) {
                out_ids[count++] = static_cast<uint32_t>(w.windowNumber);
            }
        }
        return count;
    }

    void heartbeat() noexcept {
        last_heartbeat_ms_.store(mac_monotonic_now_ms(), std::memory_order_release);
    }

    bool is_active() const noexcept {
        return active_.load(std::memory_order_acquire);
    }

    void set_block_local_input(bool block) noexcept {
        desired_block_local_input_.store(block, std::memory_order_release);
        if (active_.load(std::memory_order_acquire)) {
            block_local_input_.store(block, std::memory_order_release);
        }
    }

    void trigger_emergency_exit() noexcept {
        if (!active_.load(std::memory_order_acquire)) {
            return;
        }
        emergency_exit_.store(true, std::memory_order_release);
        {
            std::lock_guard<std::mutex> lock(wd_mutex_);
        }
        wd_cv_.notify_all();
    }

private:
    MacPrivacyController() noexcept : self_pid_(static_cast<int64_t>(getpid())) {}

    ~MacPrivacyController() noexcept {
        (void)disable();
    }

    ZbMacStatus disable() noexcept {
        std::lock_guard<std::mutex> lock(lifecycle_mutex_);
        stop_watchdog_.store(true, std::memory_order_release);
        {
            std::lock_guard<std::mutex> wd_lock(wd_mutex_);
        }
        wd_cv_.notify_all();

        if (watchdog_thread_.joinable()) {
            if (watchdog_thread_.get_id() != std::this_thread::get_id()) {
                watchdog_thread_.join();
            } else {
                watchdog_thread_.detach();
            }
        }

        teardown_layers_once(session_gen_.load(std::memory_order_acquire));
        return ZB_MAC_OK;
    }

    void run_watchdog_loop() noexcept {
        // Elevate watchdog thread to User-Interactive QoS so it preempts background work
        // and guarantees <= 500 ms restoration SLA under load.
        (void)pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);

        for (;;) {
            {
                std::unique_lock<std::mutex> lock(wd_mutex_);
                wd_cv_.wait_for(
                    lock,
                    std::chrono::milliseconds(kMacPrivacyPollIntervalMs),
                    [this]() noexcept {
                        return stop_watchdog_.load(std::memory_order_acquire) ||
                               emergency_exit_.load(std::memory_order_acquire);
                    }
                );
            }

            if (stop_watchdog_.load(std::memory_order_acquire)) {
                break;
            }

            if (emergency_exit_.load(std::memory_order_acquire)) {
                teardown_layers_once(session_gen_.load(std::memory_order_acquire));
                break;
            }

            const uint64_t now_ms = mac_monotonic_now_ms();
            const uint64_t last_hb = last_heartbeat_ms_.load(std::memory_order_acquire);
            if (now_ms >= last_hb && (now_ms - last_hb) >= kMacPrivacyHeartbeatTimeoutMs) {
                teardown_layers_once(session_gen_.load(std::memory_order_acquire));
                break;
            }
        }
    }

    void create_curtain_windows(uint64_t target_gen, uint8_t mode) noexcept {
        uint8_t style_copy = 0u;
        std::string img_path_copy;
        std::string caption_copy;
        {
            std::lock_guard<std::mutex> vlock(visual_mutex_);
            style_copy = active_style_;
            img_path_copy = custom_image_path_;
            caption_copy = custom_caption_;
        }

        run_on_main_bounded(kMacPrivacyMainQueueWaitMs, ^{
            std::lock_guard<std::mutex> lock(windows_mutex_);
            if (session_gen_.load(std::memory_order_acquire) != target_gen) {
                return;
            }
            for (CFTypeRef ref : curtain_windows_) {
                NSWindow* w = CFBridgingRelease(ref);
                [w orderOut:nil];
                [w close];
            }
            curtain_windows_.clear();

            NSImage* custom_img = nil;
            if (mode == 2u && style_copy == 3u && !img_path_copy.empty()) {
                NSString* ns_path = [NSString stringWithUTF8String:img_path_copy.c_str()];
                if (ns_path != nil && ![ns_path containsString:@".."]) {
                    custom_img = [[NSImage alloc] initWithContentsOfFile:ns_path];
                }
            }

            NSArray<NSScreen*>* screens = [NSScreen screens];
            for (NSScreen* screen in screens) {
                NSNumber* screen_num = screen.deviceDescription[@"NSScreenNumber"];
                const uint32_t did = screen_num != nil ? screen_num.unsignedIntValue : 0u;
                // Do not cover ZeroBound's own virtual display; only physical displays.
                if (did != 0u && zb_mac_virtual_display_is_owned(did)) {
                    continue;
                }

                NSWindow* win = [[NSWindow alloc]
                    initWithContentRect:screen.frame
                              styleMask:NSWindowStyleMaskBorderless
                                backing:NSBackingStoreBuffered
                                  defer:NO];
                if (win == nil) {
                    continue;
                }
                win.opaque = YES;
                win.hasShadow = NO;
                win.releasedWhenClosed = NO;
                win.level = static_cast<NSWindowLevel>(CGShieldingWindowLevel());
                win.collectionBehavior =
                    NSWindowCollectionBehaviorCanJoinAllSpaces |
                    NSWindowCollectionBehaviorFullScreenAuxiliary |
                    NSWindowCollectionBehaviorStationary |
                    NSWindowCollectionBehaviorIgnoresCycle;
                // Critical: invisible to ScreenCaptureKit / CGWindowList capture.
                win.sharingType = NSWindowSharingNone;
                win.ignoresMouseEvents = YES;

                if (mode == 2u) {
                    NSColor* bg = [NSColor colorWithSRGBRed:0.04 green:0.055 blue:0.095 alpha:1.0];
                    NSString* default_title = @"ZeroBound 隐私防窥保护中";
                    if (style_copy == 1u) {
                        bg = [NSColor colorWithSRGBRed:0.059 green:0.09 blue:0.165 alpha:1.0];
                        default_title = @"系统正在执行远程维护，请勿关闭电源";
                    } else if (style_copy == 2u) {
                        bg = [NSColor colorWithSRGBRed:0.047 green:0.075 blue:0.125 alpha:1.0];
                        default_title = @"专注隐私屏保已开启";
                    }
                    win.backgroundColor = bg;

                    NSRect bounds = NSMakeRect(0, 0, screen.frame.size.width, screen.frame.size.height);
                    NSView* root = [[NSView alloc] initWithFrame:bounds];
                    root.wantsLayer = YES;
                    root.layer.backgroundColor = bg.CGColor;

                    if (custom_img != nil) {
                        NSImageView* iv = [[NSImageView alloc] initWithFrame:bounds];
                        iv.image = custom_img;
                        iv.imageScaling = NSImageScaleProportionallyUpOrDown;
                        iv.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
                        [root addSubview:iv];
                    } else {
                        NSString* title = default_title;
                        if (!caption_copy.empty()) {
                            NSString* cstr = [NSString stringWithUTF8String:caption_copy.c_str()];
                            if (cstr != nil && cstr.length > 0) {
                                title = cstr;
                            }
                        }
                        NSTextField* label = [NSTextField labelWithString:title];
                        label.alignment = NSTextAlignmentCenter;
                        label.textColor = [NSColor colorWithSRGBRed:0.945 green:0.961 blue:0.976 alpha:1.0];
                        label.font = [NSFont systemFontOfSize:32.0 weight:NSFontWeightSemibold];
                        label.frame = NSMakeRect(bounds.size.width * 0.1, bounds.size.height * 0.5 - 24.0, bounds.size.width * 0.8, 48.0);
                        [root addSubview:label];
                    }

                    NSTextField* hint = [NSTextField labelWithString:@"按 Ctrl+Option+P 或 Cmd+Option+Ctrl+Esc 可立即退出防窥模式"];
                    hint.alignment = NSTextAlignmentCenter;
                    hint.textColor = [NSColor colorWithSRGBRed:0.58 green:0.64 blue:0.72 alpha:0.9];
                    hint.font = [NSFont systemFontOfSize:14.0 weight:NSFontWeightRegular];
                    hint.frame = NSMakeRect(0, 24.0, bounds.size.width, 24.0);
                    [root addSubview:hint];
                    win.contentView = root;
                } else {
                    win.backgroundColor = [NSColor blackColor];
                }

                [win orderFrontRegardless];
                curtain_windows_.push_back(CFBridgingRetain(win));
            }
        });
    }

    void destroy_curtain_windows(uint64_t target_gen) noexcept {
        run_on_main_bounded(kMacPrivacyMainQueueWaitMs, ^{
            std::lock_guard<std::mutex> lock(windows_mutex_);
            // Guard against a delayed async block from an older session closing
            // curtain windows owned by a newer re-enabled privacy session.
            if (session_gen_.load(std::memory_order_acquire) != target_gen) {
                return;
            }
            for (CFTypeRef ref : curtain_windows_) {
                NSWindow* w = CFBridgingRelease(ref);
                [w orderOut:nil];
                [w close];
            }
            curtain_windows_.clear();
        });
    }

    void dim_physical_brightness() noexcept {
        std::lock_guard<std::mutex> lock(brightness_mutex_);
        saved_brightness_.clear();
        if (!display_services_.load()) {
            return;
        }
        uint32_t count = 0;
        if (CGGetOnlineDisplayList(0, nullptr, &count) != kCGErrorSuccess || count == 0u) {
            return;
        }
        std::vector<CGDirectDisplayID> ids(count);
        if (CGGetOnlineDisplayList(count, ids.data(), &count) != kCGErrorSuccess) {
            return;
        }
        ids.resize(count);

        for (CGDirectDisplayID did : ids) {
            if (zb_mac_virtual_display_is_owned(static_cast<uint32_t>(did))) {
                continue;
            }
            float orig = 0.0f;
            if (display_services_.get_brightness(did, &orig) == 0) {
                if (display_services_.set_brightness(did, 0.0f) == 0) {
                    saved_brightness_.push_back({did, orig});
                }
            }
        }
    }

    void restore_physical_brightness() noexcept {
        std::lock_guard<std::mutex> lock(brightness_mutex_);
        if (display_services_.handle != nullptr && display_services_.set_brightness != nullptr) {
            for (const auto& saved : saved_brightness_) {
                (void)display_services_.set_brightness(saved.display_id, saved.original_brightness);
            }
        }
        saved_brightness_.clear();
        display_services_.unload();
    }

    void register_lock_observers() noexcept {
        std::lock_guard<std::mutex> lock(observer_mutex_);
        if (lock_observer_ != nullptr) {
            return;
        }
        @autoreleasepool {
            id obs = [[NSDistributedNotificationCenter defaultCenter]
                addObserverForName:@"com.apple.screenIsLocked"
                            object:nil
                             queue:nil
                        usingBlock:^(NSNotification* /*note*/) {
                            MacPrivacyController::instance().trigger_emergency_exit();
                        }];
            if (obs != nil) {
                lock_observer_ = CFBridgingRetain(obs);
            }
            id ws_obs = [[[NSWorkspace sharedWorkspace] notificationCenter]
                addObserverForName:NSWorkspaceSessionDidResignActiveNotification
                            object:nil
                             queue:nil
                        usingBlock:^(NSNotification* /*note*/) {
                            MacPrivacyController::instance().trigger_emergency_exit();
                        }];
            if (ws_obs != nil) {
                resign_observer_ = CFBridgingRetain(ws_obs);
            }
        }
    }

    void unregister_lock_observers() noexcept {
        std::lock_guard<std::mutex> lock(observer_mutex_);
        @autoreleasepool {
            if (lock_observer_ != nullptr) {
                id obs = CFBridgingRelease(lock_observer_);
                lock_observer_ = nullptr;
                [[NSDistributedNotificationCenter defaultCenter] removeObserver:obs];
            }
            if (resign_observer_ != nullptr) {
                id ws_obs = CFBridgingRelease(resign_observer_);
                resign_observer_ = nullptr;
                [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:ws_obs];
            }
        }
    }

    static CGEventRef event_tap_callback(
        CGEventTapProxy /*proxy*/,
        CGEventType type,
        CGEventRef event,
        void* user_info
    ) noexcept {
        auto* self = static_cast<MacPrivacyController*>(user_info);
        if (self == nullptr || event == nullptr) {
            return event;
        }

        if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
            CFMachPortRef retained_tap = nullptr;
            {
                std::lock_guard<std::mutex> cf_lock(self->tap_cf_mutex_);
                if (self->event_tap_ != nullptr && self->active_.load(std::memory_order_acquire)) {
                    retained_tap = self->event_tap_;
                    CFRetain(retained_tap);
                }
            }
            if (retained_tap != nullptr) {
                CGEventTapEnable(retained_tap, true);
                CFRelease(retained_tap);
            }
            return event;
        }

        // Always allow events injected by ZeroBound's own remote input engine.
        const int64_t source_pid = CGEventGetIntegerValueField(event, kCGEventSourceUnixProcessID);
        if (source_pid == self->self_pid_) {
            return event;
        }

        // Emergency local escape chords:
        // - Cmd + Opt + Ctrl + Esc (CGKeyCode 0x35)
        // - Ctrl + Opt + P (CGKeyCode 0x23)
        if (type == kCGEventKeyDown) {
            const int64_t keycode = CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode);
            const CGEventFlags flags = CGEventGetFlags(event);
            constexpr CGEventFlags kEscapeMods =
                kCGEventFlagMaskCommand | kCGEventFlagMaskAlternate | kCGEventFlagMaskControl;
            constexpr CGEventFlags kCtrlOptMods =
                kCGEventFlagMaskAlternate | kCGEventFlagMaskControl;
            if ((keycode == 0x35 && (flags & kEscapeMods) == kEscapeMods) ||
                (keycode == 0x23 && (flags & kCtrlOptMods) == kCtrlOptMods)) {
                self->trigger_emergency_exit();
                return event;
            }
        }

        if (self->block_local_input_.load(std::memory_order_acquire)) {
            return nullptr; // Swallow local physical keyboard/mouse input during privacy blackout
        }
        return event;
    }

    void start_event_tap_thread() noexcept {
        std::lock_guard<std::mutex> lock(tap_mutex_);
        if (tap_thread_.joinable()) {
            return;
        }
        tap_stop_.store(false, std::memory_order_release);
        try {
            tap_thread_ = std::thread([this]() noexcept { run_event_tap_loop(); });
        } catch (...) {
            // Accessibility permission may be absent; Layer 1 curtain still works safely.
        }
    }

    void run_event_tap_loop() noexcept {
        const CGEventMask mask =
            CGEventMaskBit(kCGEventKeyDown) |
            CGEventMaskBit(kCGEventKeyUp) |
            CGEventMaskBit(kCGEventFlagsChanged) |
            CGEventMaskBit(kCGEventLeftMouseDown) |
            CGEventMaskBit(kCGEventLeftMouseUp) |
            CGEventMaskBit(kCGEventRightMouseDown) |
            CGEventMaskBit(kCGEventRightMouseUp) |
            CGEventMaskBit(kCGEventMouseMoved) |
            CGEventMaskBit(kCGEventLeftMouseDragged) |
            CGEventMaskBit(kCGEventRightMouseDragged) |
            CGEventMaskBit(kCGEventScrollWheel);

        CFMachPortRef tap = CGEventTapCreate(
            kCGHIDEventTap,
            kCGHeadInsertEventTap,
            kCGEventTapOptionDefault,
            mask,
            &event_tap_callback,
            this
        );
        if (tap == nullptr) {
            return; // TCC Accessibility not granted; gracefully skip local input blocking
        }

        CFRunLoopSourceRef source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0);
        if (source == nullptr) {
            CFRelease(tap);
            return;
        }

        CFRunLoopRef rl = CFRunLoopGetCurrent();
        CFRetain(rl);
        {
            std::lock_guard<std::mutex> cf_lock(tap_cf_mutex_);
            event_tap_ = tap;
            tap_runloop_ = rl;
        }

        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);

        // Bounded 50 ms runloop slices guarantee exit <= 50 ms even if CFRunLoopStop
        // raced with thread startup (eliminates lost-wakeup deadlock).
        while (!tap_stop_.load(std::memory_order_acquire)) {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, false);
        }

        CGEventTapEnable(tap, false);
        CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
        {
            std::lock_guard<std::mutex> cf_lock(tap_cf_mutex_);
            event_tap_ = nullptr;
            tap_runloop_ = nullptr;
        }
        CFRelease(rl);
        CFRelease(source);
        CFRelease(tap);
    }

    void stop_event_tap_thread() noexcept {
        std::lock_guard<std::mutex> lock(tap_mutex_);
        tap_stop_.store(true, std::memory_order_release);

        // Safely CFRetain handles under tap_cf_mutex_ before operating outside the lock
        // so concurrent teardown in run_event_tap_loop() can never cause CF UAF.
        CFMachPortRef retained_tap = nullptr;
        CFRunLoopRef retained_rl = nullptr;
        {
            std::lock_guard<std::mutex> cf_lock(tap_cf_mutex_);
            if (event_tap_ != nullptr) {
                retained_tap = event_tap_;
                CFRetain(retained_tap);
            }
            if (tap_runloop_ != nullptr) {
                retained_rl = tap_runloop_;
                CFRetain(retained_rl);
            }
        }
        if (retained_tap != nullptr) {
            CGEventTapEnable(retained_tap, false);
            CFRelease(retained_tap);
        }
        if (retained_rl != nullptr) {
            CFRunLoopStop(retained_rl);
            CFRelease(retained_rl);
        }

        if (tap_thread_.joinable()) {
            if (tap_thread_.get_id() != std::this_thread::get_id()) {
                tap_thread_.join();
            } else {
                tap_thread_.detach();
            }
        }
    }

    void teardown_layers_once(uint64_t target_gen) noexcept {
        if (teardown_executed_.exchange(true, std::memory_order_acq_rel)) {
            active_.store(false, std::memory_order_release);
            return;
        }

        // 1. Immediately unblock local physical input and tear down CGEventTap.
        block_local_input_.store(false, std::memory_order_release);
        stop_event_tap_thread();

        // 2. Restore original physical display brightness.
        restore_physical_brightness();

        // 3. Remove screen-lock notification observers.
        unregister_lock_observers();

        // 4. Close all black curtain NSWindows (generation-checked, bounded << 500 ms).
        destroy_curtain_windows(target_gen);

        active_.store(false, std::memory_order_release);
        active_mode_.store(0u, std::memory_order_release);
    }

    int64_t self_pid_ = 0;
    std::mutex lifecycle_mutex_;
    std::mutex wd_mutex_;
    std::condition_variable wd_cv_;
    std::mutex windows_mutex_;
    std::mutex brightness_mutex_;
    std::mutex observer_mutex_;
    std::mutex tap_mutex_;
    std::mutex tap_cf_mutex_;
    std::mutex visual_mutex_;

    std::atomic<bool> active_{false};
    std::atomic<uint8_t> active_mode_{0u};
    uint8_t active_style_ = 0u;
    std::string custom_image_path_;
    std::string custom_caption_;
    std::atomic<bool> stop_watchdog_{false};
    std::atomic<bool> emergency_exit_{false};
    std::atomic<bool> teardown_executed_{true};
    std::atomic<bool> desired_block_local_input_{true};
    std::atomic<bool> block_local_input_{true};
    std::atomic<uint64_t> last_heartbeat_ms_{0};
    std::atomic<uint64_t> session_gen_{0};

    std::thread watchdog_thread_;
    std::thread tap_thread_;
    std::atomic<bool> tap_stop_{false};
    CFMachPortRef event_tap_ = nullptr;
    CFRunLoopRef tap_runloop_ = nullptr;

    std::vector<CFTypeRef> curtain_windows_;
    DisplayServicesApi display_services_{};
    std::vector<SavedMacBrightness> saved_brightness_;
    CFTypeRef lock_observer_ = nullptr;
    CFTypeRef resign_observer_ = nullptr;
};

#endif // __APPLE__

} // namespace zb::mac_sys

extern "C" {

ZbMacStatus zb_mac_privacy_set_enabled(bool enabled) {
#ifdef __APPLE__
    return zb::mac_sys::MacPrivacyController::instance().set_enabled(enabled);
#else
    (void)enabled;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_privacy_enable_ex(
    uint8_t mode,
    uint8_t style_id,
    bool block_local_input,
    const char* image_path_utf8,
    const char* caption_utf8
) {
#ifdef __APPLE__
    return zb::mac_sys::MacPrivacyController::instance().enable_ex(
        mode, style_id, block_local_input, image_path_utf8, caption_utf8);
#else
    (void)mode;
    (void)style_id;
    (void)block_local_input;
    (void)image_path_utf8;
    (void)caption_utf8;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

uint32_t zb_mac_privacy_copy_window_numbers(uint32_t* out_ids, uint32_t cap) {
#ifdef __APPLE__
    return zb::mac_sys::MacPrivacyController::instance().copy_window_numbers(out_ids, cap);
#else
    (void)out_ids;
    (void)cap;
    return 0u;
#endif
}

void zb_mac_privacy_heartbeat(void) {
#ifdef __APPLE__
    zb::mac_sys::MacPrivacyController::instance().heartbeat();
#endif
}

bool zb_mac_privacy_is_active(void) {
#ifdef __APPLE__
    return zb::mac_sys::MacPrivacyController::instance().is_active();
#else
    return false;
#endif
}

void zb_mac_privacy_set_input_block(bool block_local_input) {
#ifdef __APPLE__
    zb::mac_sys::MacPrivacyController::instance().set_block_local_input(block_local_input);
#else
    (void)block_local_input;
#endif
}

void zb_mac_privacy_trigger_emergency_exit(void) {
#ifdef __APPLE__
    zb::mac_sys::MacPrivacyController::instance().trigger_emergency_exit();
#endif
}

} // extern "C"
