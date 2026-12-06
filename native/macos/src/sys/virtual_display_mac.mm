#include "zb_native_macos.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <mutex>
#include <unordered_map>
#include <vector>

#ifdef __APPLE__
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#endif

#ifdef __APPLE__

// Dynamic reflection protocols for Apple's semi-private CoreGraphics virtual display API.
// Instantiated exclusively via NSClassFromString so linking succeeds cleanly against
// public macOS SDKs without private framework dependencies.
@protocol ZbCGVirtualDisplayModeProto <NSObject>
- (nullable instancetype)initWithWidth:(unsigned int)width
                                height:(unsigned int)height
                           refreshRate:(double)refreshRate;
@end

@protocol ZbCGVirtualDisplayDescriptorProto <NSObject>
- (void)setQueue:(dispatch_queue_t)queue;
- (void)setName:(NSString*)name;
- (void)setMaxPixelsWide:(unsigned int)maxPixelsWide;
- (void)setMaxPixelsHigh:(unsigned int)maxPixelsHigh;
- (void)setSizeInMillimeters:(CGSize)sizeInMillimeters;
- (void)setProductID:(unsigned int)productID;
- (void)setVendorID:(unsigned int)vendorID;
- (void)setSerialNum:(unsigned int)serialNum;
- (void)setTerminationHandler:(void (^)(id display, id error))handler;
@end

@protocol ZbCGVirtualDisplaySettingsProto <NSObject>
- (void)setHiDPI:(unsigned int)hiDPI;
- (void)setModes:(NSArray*)modes;
@end

@protocol ZbCGVirtualDisplayProto <NSObject>
- (nullable instancetype)initWithDescriptor:(id)descriptor;
- (BOOL)applySettings:(id)settings;
- (CGDirectDisplayID)displayID;
@end

namespace zb::mac_sys {

constexpr uint32_t kMinVirtualWidth = 320u;
constexpr uint32_t kMaxVirtualWidth = 7680u;
constexpr uint32_t kMinVirtualHeight = 240u;
constexpr uint32_t kMaxVirtualHeight = 4320u;
constexpr uint32_t kMinRefreshHz = 24u;
constexpr uint32_t kMaxRefreshHz = 240u;

struct PhysicalDisplayModeSnapshot {
    CGDirectDisplayID display_id = 0;
    CGDisplayModeRef mode = nullptr;
};

struct VirtualDisplayEntry {
    CGDirectDisplayID display_id = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    uint32_t refresh_hz = 60;
    bool hidpi = false;
    // Retained via CFBridgingRetain so ARC keeps CGVirtualDisplay alive until explicit teardown.
    CFTypeRef display_obj = nullptr;
};

class MacVirtualDisplayManager {
public:
    static MacVirtualDisplayManager& instance() noexcept {
        static MacVirtualDisplayManager mgr;
        return mgr;
    }

    ZbMacStatus snapshot_physical_modes() noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        return snapshot_physical_modes_locked(/*preserve_existing=*/true);
    }

    ZbMacStatus restore_physical_modes() noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        return restore_physical_modes_locked();
    }

    ZbMacStatus create(
        uint32_t width,
        uint32_t height,
        uint32_t refresh_hz,
        bool hidpi,
        uint32_t* out_display_id
    ) noexcept {
        if (out_display_id == nullptr ||
            width < kMinVirtualWidth || width > kMaxVirtualWidth ||
            height < kMinVirtualHeight || height > kMaxVirtualHeight ||
            refresh_hz < kMinRefreshHz || refresh_hz > kMaxRefreshHz ||
            (width & 1u) != 0u || (height & 1u) != 0u) {
            return ZB_MAC_ERR_INVALID_ARG;
        }
        *out_display_id = 0;

        @autoreleasepool {
            @try {
                Class desc_cls = NSClassFromString(@"CGVirtualDisplayDescriptor");
                Class settings_cls = NSClassFromString(@"CGVirtualDisplaySettings");
                Class mode_cls = NSClassFromString(@"CGVirtualDisplayMode");
                Class display_cls = NSClassFromString(@"CGVirtualDisplay");

                if (desc_cls == Nil || settings_cls == Nil || mode_cls == Nil || display_cls == Nil) {
                    return ZB_MAC_ERR_UNSUPPORTED;
                }
                if (![desc_cls instancesRespondToSelector:@selector(setMaxPixelsWide:)] ||
                    ![desc_cls instancesRespondToSelector:@selector(setMaxPixelsHigh:)] ||
                    ![mode_cls instancesRespondToSelector:@selector(initWithWidth:height:refreshRate:)] ||
                    ![settings_cls instancesRespondToSelector:@selector(setModes:)] ||
                    ![display_cls instancesRespondToSelector:@selector(initWithDescriptor:)] ||
                    ![display_cls instancesRespondToSelector:@selector(applySettings:)] ||
                    ![display_cls instancesRespondToSelector:@selector(displayID)]) {
                    return ZB_MAC_ERR_UNSUPPORTED;
                }

                std::lock_guard<std::mutex> lock(mutex_);
                (void)snapshot_physical_modes_locked(/*preserve_existing=*/true);

                // Compute backing pixel dimensions for 2x HiDPI Retina vs 1x standard displays.
                const uint32_t max_w = hidpi ? std::min<uint32_t>(width * 2u, kMaxVirtualWidth) : width;
                const uint32_t max_h = hidpi ? std::min<uint32_t>(height * 2u, kMaxVirtualHeight) : height;
                const double ppi = hidpi ? 220.0 : 110.0;
                const CGSize size_mm = CGSizeMake(
                    std::clamp((static_cast<double>(max_w) / ppi) * 25.4, 120.0, 1600.0),
                    std::clamp((static_cast<double>(max_h) / ppi) * 25.4, 80.0, 1200.0)
                );

                id<ZbCGVirtualDisplayDescriptorProto> desc = [[desc_cls alloc] init];
                if (desc == nil) {
                    return ZB_MAC_ERR_OUT_OF_MEMORY;
                }

                dispatch_queue_t q = dispatch_queue_create("com.zerobound.vdisplay", DISPATCH_QUEUE_SERIAL);
                if ([desc respondsToSelector:@selector(setQueue:)]) {
                    [desc setQueue:q];
                }
                if ([desc respondsToSelector:@selector(setName:)]) {
                    [desc setName:[NSString stringWithFormat:@"ZeroBound Virtual Display %ux%u", width, height]];
                }
                if ([desc respondsToSelector:@selector(setMaxPixelsWide:)]) {
                    [desc setMaxPixelsWide:max_w];
                }
                if ([desc respondsToSelector:@selector(setMaxPixelsHigh:)]) {
                    [desc setMaxPixelsHigh:max_h];
                }
                if ([desc respondsToSelector:@selector(setSizeInMillimeters:)]) {
                    [desc setSizeInMillimeters:size_mm];
                }
                if ([desc respondsToSelector:@selector(setProductID:)]) {
                    [desc setProductID:0x5A42u];
                }
                if ([desc respondsToSelector:@selector(setVendorID:)]) {
                    [desc setVendorID:0x5A42u];
                }
                if ([desc respondsToSelector:@selector(setSerialNum:)]) {
                    [desc setSerialNum:++serial_counter_];
                }
                if ([desc respondsToSelector:@selector(setTerminationHandler:)]) {
                    [desc setTerminationHandler:^(id terminated_display, id /*error*/) {
                        if (terminated_display != nil &&
                            [terminated_display respondsToSelector:@selector(displayID)]) {
                            const CGDirectDisplayID tid =
                                [static_cast<id<ZbCGVirtualDisplayProto>>(terminated_display) displayID];
                            MacVirtualDisplayManager::instance().on_display_terminated(tid);
                        }
                    }];
                }

                id<ZbCGVirtualDisplayProto> display =
                    [static_cast<id<ZbCGVirtualDisplayProto>>([display_cls alloc]) initWithDescriptor:desc];
                if (display == nil) {
                    return ZB_MAC_ERR_UNSUPPORTED;
                }

                // Build mode list: primary requested logical mode (backed by 2x pixels if HiDPI)
                // plus standard 60Hz fallback and native physical pixel mode when HiDPI.
                NSMutableArray* modes = [[NSMutableArray alloc] initWithCapacity:4];
                auto append_mode = [&](uint32_t mw, uint32_t mh, double mhz) {
                    id<ZbCGVirtualDisplayModeProto> m =
                        [static_cast<id<ZbCGVirtualDisplayModeProto>>([mode_cls alloc])
                            initWithWidth:mw
                                   height:mh
                              refreshRate:mhz];
                    if (m != nil) {
                        [modes addObject:m];
                    }
                };

                append_mode(width, height, static_cast<double>(refresh_hz));
                if (refresh_hz != 60u) {
                    append_mode(width, height, 60.0);
                }
                if (hidpi && (max_w != width || max_h != height)) {
                    append_mode(max_w, max_h, static_cast<double>(refresh_hz));
                }

                id<ZbCGVirtualDisplaySettingsProto> settings = [[settings_cls alloc] init];
                if (settings == nil) {
                    return ZB_MAC_ERR_OUT_OF_MEMORY;
                }
                if ([settings respondsToSelector:@selector(setHiDPI:)]) {
                    [settings setHiDPI:(hidpi ? 1u : 0u)];
                }
                if ([settings respondsToSelector:@selector(setModes:)]) {
                    [settings setModes:modes];
                }

                if (![display applySettings:settings]) {
                    return ZB_MAC_ERR_INTERNAL;
                }

                const CGDirectDisplayID did = [display displayID];
                if (did == kCGNullDirectDisplay) {
                    return ZB_MAC_ERR_INTERNAL;
                }

                VirtualDisplayEntry entry{};
                entry.display_id = did;
                entry.width = width;
                entry.height = height;
                entry.refresh_hz = refresh_hz;
                entry.hidpi = hidpi;
                entry.display_obj = CFBridgingRetain(display);
                active_displays_[did] = entry;

                *out_display_id = static_cast<uint32_t>(did);
                return ZB_MAC_OK;
            } @catch (NSException* /*ex*/) {
                return ZB_MAC_ERR_UNSUPPORTED;
            }
        }
    }

    ZbMacStatus destroy(uint32_t display_id) noexcept {
        if (display_id == 0u) {
            return ZB_MAC_ERR_INVALID_ARG;
        }

        CFTypeRef obj_to_release = nullptr;
        bool should_restore = false;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            const auto it = active_displays_.find(static_cast<CGDirectDisplayID>(display_id));
            if (it == active_displays_.end()) {
                return ZB_MAC_ERR_DISPLAY_LOST;
            }
            obj_to_release = it->second.display_obj;
            active_displays_.erase(it);
            should_restore = active_displays_.empty() && !physical_snapshots_.empty();
        }

        // Release outside lock so CGVirtualDisplay teardown / terminationHandler never deadlocks.
        if (obj_to_release != nullptr) {
            @autoreleasepool {
                id released = CFBridgingRelease(obj_to_release);
                (void)released;
            }
        }

        if (should_restore) {
            (void)restore_physical_modes();
        }
        return ZB_MAC_OK;
    }

    ZbMacStatus destroy_all() noexcept {
        std::vector<CFTypeRef> to_release;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            to_release.reserve(active_displays_.size());
            for (auto& kv : active_displays_) {
                if (kv.second.display_obj != nullptr) {
                    to_release.push_back(kv.second.display_obj);
                }
            }
            active_displays_.clear();
        }

        @autoreleasepool {
            for (CFTypeRef ref : to_release) {
                id released = CFBridgingRelease(ref);
                (void)released;
            }
        }
        return restore_physical_modes();
    }

    bool is_virtual_display(CGDirectDisplayID display_id) const noexcept {
        std::lock_guard<std::mutex> lock(mutex_);
        return active_displays_.find(display_id) != active_displays_.end();
    }

private:
    MacVirtualDisplayManager() noexcept = default;
    ~MacVirtualDisplayManager() noexcept {
        (void)destroy_all();
    }

    void on_display_terminated(CGDirectDisplayID display_id) noexcept {
        CFTypeRef obj_to_release = nullptr;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            const auto it = active_displays_.find(display_id);
            if (it != active_displays_.end()) {
                obj_to_release = it->second.display_obj;
                active_displays_.erase(it);
            }
        }
        if (obj_to_release != nullptr) {
            @autoreleasepool {
                id released = CFBridgingRelease(obj_to_release);
                (void)released;
            }
        }
    }

    ZbMacStatus snapshot_physical_modes_locked(bool preserve_existing) noexcept {
        if (preserve_existing && !physical_snapshots_.empty()) {
            return ZB_MAC_OK;
        }
        clear_snapshots_locked();

        uint32_t display_count = 0;
        if (CGGetOnlineDisplayList(0, nullptr, &display_count) != kCGErrorSuccess || display_count == 0u) {
            return ZB_MAC_ERR_DISPLAY_LOST;
        }
        std::vector<CGDirectDisplayID> ids(display_count);
        if (CGGetOnlineDisplayList(display_count, ids.data(), &display_count) != kCGErrorSuccess) {
            return ZB_MAC_ERR_INTERNAL;
        }
        ids.resize(display_count);

        for (CGDirectDisplayID did : ids) {
            if (active_displays_.find(did) != active_displays_.end()) {
                continue; // Do not snapshot our own virtual displays as physical targets
            }
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
            if (mode != nullptr) {
                PhysicalDisplayModeSnapshot snap{};
                snap.display_id = did;
                snap.mode = mode; // Ownership transferred from CGDisplayCopyDisplayMode
                physical_snapshots_.push_back(snap);
            }
        }
        return ZB_MAC_OK;
    }

    ZbMacStatus restore_physical_modes_locked() noexcept {
        if (physical_snapshots_.empty()) {
            return ZB_MAC_OK;
        }

        CGDisplayConfigRef cfg = nullptr;
        if (CGBeginDisplayConfiguration(&cfg) != kCGErrorSuccess || cfg == nullptr) {
            clear_snapshots_locked();
            return ZB_MAC_ERR_INTERNAL;
        }

        bool any_configured = false;
        for (const auto& snap : physical_snapshots_) {
            if (snap.mode != nullptr && CGDisplayIsOnline(snap.display_id)) {
                if (CGConfigureDisplayWithDisplayMode(cfg, snap.display_id, snap.mode, nullptr) ==
                    kCGErrorSuccess) {
                    any_configured = true;
                }
            }
        }

        CGError err = kCGErrorSuccess;
        if (any_configured) {
            err = CGCompleteDisplayConfiguration(cfg, kCGConfigureForSession);
        } else {
            (void)CGCancelDisplayConfiguration(cfg);
        }

        clear_snapshots_locked();
        return (err == kCGErrorSuccess) ? ZB_MAC_OK : ZB_MAC_ERR_INTERNAL;
    }

    void clear_snapshots_locked() noexcept {
        for (auto& snap : physical_snapshots_) {
            if (snap.mode != nullptr) {
                CGDisplayModeRelease(snap.mode);
                snap.mode = nullptr;
            }
        }
        physical_snapshots_.clear();
    }

    mutable std::mutex mutex_;
    std::unordered_map<CGDirectDisplayID, VirtualDisplayEntry> active_displays_;
    std::vector<PhysicalDisplayModeSnapshot> physical_snapshots_;
    uint32_t serial_counter_ = 1u;
};

} // namespace zb::mac_sys

#endif // __APPLE__

extern "C" {

ZbMacStatus zb_mac_virtual_display_create(
    uint32_t width,
    uint32_t height,
    uint32_t refresh_hz,
    bool hidpi,
    uint32_t* out_display_id
) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().create(
        width,
        height,
        refresh_hz,
        hidpi,
        out_display_id
    );
#else
    (void)width;
    (void)height;
    (void)refresh_hz;
    (void)hidpi;
    if (out_display_id != nullptr) {
        *out_display_id = 0;
    }
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_virtual_display_destroy(uint32_t display_id) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().destroy(display_id);
#else
    (void)display_id;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_virtual_display_destroy_all(void) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().destroy_all();
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_virtual_display_snapshot_physical_modes(void) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().snapshot_physical_modes();
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_virtual_display_restore_physical_modes(void) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().restore_physical_modes();
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

bool zb_mac_virtual_display_is_owned(uint32_t display_id) {
#ifdef __APPLE__
    return zb::mac_sys::MacVirtualDisplayManager::instance().is_virtual_display(
        static_cast<CGDirectDisplayID>(display_id)
    );
#else
    (void)display_id;
    return false;
#endif
}

} // extern "C"
