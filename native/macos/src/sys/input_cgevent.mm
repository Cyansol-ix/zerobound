#include "zb_native_macos.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <mutex>
#include <new>

#ifdef __APPLE__
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#endif

namespace zb::mac_sys {

constexpr uint8_t kMaxMouseButtons = 5u;
constexpr size_t kMaxKeySlots = 256u; // Covers macOS CGKeyCode [0..127] plus extended range

struct MacInputTracker {
    std::array<uint64_t, 4> key_bits{};
    std::array<uint16_t, kMaxKeySlots> key_order{};
    uint16_t key_count = 0;

    uint8_t mouse_mask = 0;
    std::array<uint8_t, kMaxMouseButtons> mouse_order{};
    uint8_t mouse_count = 0;

    void set_key(uint16_t keycode, bool pressed) noexcept {
        if (keycode >= kMaxKeySlots) {
            return;
        }
        const size_t word_idx = static_cast<size_t>(keycode >> 6u);
        const uint64_t bit = uint64_t{1} << (keycode & 63u);

        if (pressed) {
            if ((key_bits[word_idx] & bit) == 0) {
                key_bits[word_idx] |= bit;
                if (key_count < kMaxKeySlots) {
                    key_order[key_count++] = keycode;
                }
            }
        } else {
            if ((key_bits[word_idx] & bit) != 0) {
                key_bits[word_idx] &= ~bit;
                for (uint16_t i = 0; i < key_count; ++i) {
                    if (key_order[i] == keycode) {
                        for (uint16_t j = i; j + 1 < key_count; ++j) {
                            key_order[j] = key_order[j + 1];
                        }
                        --key_count;
                        break;
                    }
                }
            }
        }
    }

    bool is_key_pressed(uint16_t keycode) const noexcept {
        if (keycode >= kMaxKeySlots) {
            return false;
        }
        return ((key_bits[keycode >> 6u] >> (keycode & 63u)) & 1u) != 0;
    }

    void set_mouse_button(uint8_t button, bool pressed) noexcept {
        if (button >= kMaxMouseButtons) {
            return;
        }
        const uint8_t bit = static_cast<uint8_t>(1u << button);
        if (pressed) {
            if ((mouse_mask & bit) == 0) {
                mouse_mask |= bit;
                if (mouse_count < kMaxMouseButtons) {
                    mouse_order[mouse_count++] = button;
                }
            }
        } else {
            if ((mouse_mask & bit) != 0) {
                mouse_mask &= static_cast<uint8_t>(~bit);
                for (uint8_t i = 0; i < mouse_count; ++i) {
                    if (mouse_order[i] == button) {
                        for (uint8_t j = i; j + 1 < mouse_count; ++j) {
                            mouse_order[j] = mouse_order[j + 1];
                        }
                        --mouse_count;
                        break;
                    }
                }
            }
        }
    }

    void drain_reverse(
        std::array<uint16_t, kMaxKeySlots>& out_keys,
        uint16_t& out_key_count,
        std::array<uint8_t, kMaxMouseButtons>& out_buttons,
        uint8_t& out_button_count
    ) noexcept {
        out_key_count = 0;
        for (uint16_t i = key_count; i > 0; --i) {
            out_keys[out_key_count++] = key_order[i - 1];
        }
        for (size_t w = 0; w < key_bits.size(); ++w) {
            uint64_t bits = key_bits[w];
            while (bits != 0) {
                const uint64_t lsb = bits & (~bits + 1u);
                unsigned bit_idx = 0;
                uint64_t probe = lsb;
                while ((probe >>= 1u) != 0) {
                    ++bit_idx;
                }
                const uint16_t keycode = static_cast<uint16_t>((w << 6u) | bit_idx);
                bool seen = false;
                for (uint16_t k = 0; k < out_key_count; ++k) {
                    if (out_keys[k] == keycode) {
                        seen = true;
                        break;
                    }
                }
                if (!seen && out_key_count < kMaxKeySlots) {
                    out_keys[out_key_count++] = keycode;
                }
                bits &= (bits - 1u);
            }
            key_bits[w] = 0;
        }
        key_count = 0;

        out_button_count = 0;
        for (uint8_t i = mouse_count; i > 0; --i) {
            out_buttons[out_button_count++] = mouse_order[i - 1];
        }
        for (uint8_t b = 0; b < kMaxMouseButtons; ++b) {
            if ((mouse_mask & static_cast<uint8_t>(1u << b)) != 0) {
                bool seen = false;
                for (uint8_t k = 0; k < out_button_count; ++k) {
                    if (out_buttons[k] == b) {
                        seen = true;
                        break;
                    }
                }
                if (!seen && out_button_count < kMaxMouseButtons) {
                    out_buttons[out_button_count++] = b;
                }
            }
        }
        mouse_mask = 0;
        mouse_count = 0;
    }
};

#ifdef __APPLE__

static CGEventFlags compute_modifier_flags(const MacInputTracker& tracker) noexcept {
    CGEventFlags flags = 0;
    if (tracker.is_key_pressed(0x37u) || tracker.is_key_pressed(0x36u)) {
        flags |= kCGEventFlagMaskCommand;
    }
    if (tracker.is_key_pressed(0x38u) || tracker.is_key_pressed(0x3Cu)) {
        flags |= kCGEventFlagMaskShift;
    }
    if (tracker.is_key_pressed(0x3Au) || tracker.is_key_pressed(0x3Du)) {
        flags |= kCGEventFlagMaskAlternate;
    }
    if (tracker.is_key_pressed(0x3Bu) || tracker.is_key_pressed(0x3Eu)) {
        flags |= kCGEventFlagMaskControl;
    }
    if (tracker.is_key_pressed(0x3Fu)) {
        flags |= kCGEventFlagMaskSecondaryFn;
    }
    return flags;
}

static void resolve_move_event_type(
    uint8_t mouse_mask,
    CGEventType& out_type,
    CGMouseButton& out_button,
    int64_t& out_button_number
) noexcept {
    if ((mouse_mask & 0x01u) != 0) {
        out_type = kCGEventLeftMouseDragged;
        out_button = kCGMouseButtonLeft;
        out_button_number = 0;
    } else if ((mouse_mask & 0x02u) != 0) {
        out_type = kCGEventRightMouseDragged;
        out_button = kCGMouseButtonRight;
        out_button_number = 1;
    } else if ((mouse_mask & 0x04u) != 0) {
        out_type = kCGEventOtherMouseDragged;
        out_button = kCGMouseButtonCenter;
        out_button_number = 2;
    } else if ((mouse_mask & 0x08u) != 0) {
        out_type = kCGEventOtherMouseDragged;
        out_button = static_cast<CGMouseButton>(3);
        out_button_number = 3;
    } else if ((mouse_mask & 0x10u) != 0) {
        out_type = kCGEventOtherMouseDragged;
        out_button = static_cast<CGMouseButton>(4);
        out_button_number = 4;
    } else {
        out_type = kCGEventMouseMoved;
        out_button = kCGMouseButtonLeft;
        out_button_number = 0;
    }
}

static bool resolve_button_event_type(
    uint8_t button,
    bool pressed,
    CGEventType& out_type,
    CGMouseButton& out_button,
    int64_t& out_button_number
) noexcept {
    switch (button) {
        case 0:
            out_type = pressed ? kCGEventLeftMouseDown : kCGEventLeftMouseUp;
            out_button = kCGMouseButtonLeft;
            out_button_number = 0;
            return true;
        case 1:
            out_type = pressed ? kCGEventRightMouseDown : kCGEventRightMouseUp;
            out_button = kCGMouseButtonRight;
            out_button_number = 1;
            return true;
        case 2:
            out_type = pressed ? kCGEventOtherMouseDown : kCGEventOtherMouseUp;
            out_button = kCGMouseButtonCenter;
            out_button_number = 2;
            return true;
        case 3:
            out_type = pressed ? kCGEventOtherMouseDown : kCGEventOtherMouseUp;
            out_button = static_cast<CGMouseButton>(3);
            out_button_number = 3;
            return true;
        case 4:
            out_type = pressed ? kCGEventOtherMouseDown : kCGEventOtherMouseUp;
            out_button = static_cast<CGMouseButton>(4);
            out_button_number = 4;
            return true;
        default:
            return false;
    }
}

struct MacInputContext {
    std::mutex mutex;
    CGEventSourceRef event_source = nullptr;
    CGPoint last_pos = CGPointZero;
    bool relative_mode_active = false;
    MacInputTracker tracker{};

    // Double-click cadence tracking per button.
    std::array<std::chrono::steady_clock::time_point, kMaxMouseButtons> last_click_time{};
    std::array<CGPoint, kMaxMouseButtons> last_click_pos{};
    std::array<int64_t, kMaxMouseButtons> click_count{};

    void restore_cursor_association_locked() noexcept {
        if (relative_mode_active) {
            (void)CGAssociateMouseAndMouseCursorPosition(true);
            relative_mode_active = false;
        }
    }
};

static void run_on_main_sync(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_sync(dispatch_get_main_queue(), block);
    }
}

#endif // __APPLE__

} // namespace zb::mac_sys

#ifdef __APPLE__

using ZbMacStatusCmdCallback = void (*)(void* user_ctx, uint32_t cmd_id);

@interface ZbMacStatusBarController : NSObject
@property(nonatomic, strong, nullable) NSStatusItem* statusItem;
@property(nonatomic, strong, nullable) NSMenuItem* disconnectItem;
@property(nonatomic, assign) ZbMacStatusCmdCallback onCommand;
@property(nonatomic, assign) void* userCtx;
- (instancetype)initWithTitle:(NSString*)title
                    onCommand:(ZbMacStatusCmdCallback)callback
                      userCtx:(void*)userCtx;
- (void)updateState:(uint8_t)state tooltip:(nullable NSString*)tooltip;
- (void)teardown;
@end

@implementation ZbMacStatusBarController

- (instancetype)initWithTitle:(NSString*)title
                    onCommand:(ZbMacStatusCmdCallback)callback
                      userCtx:(void*)userCtx {
    self = [super init];
    if (self == nil) {
        return nil;
    }
    _onCommand = callback;
    _userCtx = userCtx;

    NSStatusItem* item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    if (item == nil) {
        return nil;
    }
    if (item.button != nil) {
        item.button.title = title.length > 0 ? title : @"ZB";
        item.button.toolTip = @"ZeroBound";
    }

    NSMenu* menu = [[NSMenu alloc] initWithTitle:@"ZeroBound"];

    NSMenuItem* openItem = [[NSMenuItem alloc] initWithTitle:@"Open ZeroBound"
                                                      action:@selector(handleOpenUi:)
                                               keyEquivalent:@""];
    openItem.target = self;
    [menu addItem:openItem];

    NSMenuItem* disconnectItem = [[NSMenuItem alloc] initWithTitle:@"Disconnect Session"
                                                            action:@selector(handleDisconnect:)
                                                     keyEquivalent:@""];
    disconnectItem.target = self;
    disconnectItem.hidden = YES;
    [menu addItem:disconnectItem];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem* quitItem = [[NSMenuItem alloc] initWithTitle:@"Quit ZeroBound"
                                                      action:@selector(handleQuit:)
                                               keyEquivalent:@""];
    quitItem.target = self;
    [menu addItem:quitItem];

    item.menu = menu;
    _statusItem = item;
    _disconnectItem = disconnectItem;
    return self;
}

- (void)updateState:(uint8_t)state tooltip:(nullable NSString*)tooltip {
    if (self.statusItem == nil) {
        return;
    }
    if (self.statusItem.button != nil) {
        if (tooltip != nil) {
            self.statusItem.button.toolTip = tooltip;
        }
        // State codes: 0=Standby, 1=Connected, 2=PrivacyActive, 3=Warning
        if (state == 1u || state == 2u) {
            self.statusItem.button.title = @"ZB ●";
        } else if (state == 3u) {
            self.statusItem.button.title = @"ZB !";
        } else {
            self.statusItem.button.title = @"ZB";
        }
    }
    if (self.disconnectItem != nil) {
        self.disconnectItem.hidden = !(state == 1u || state == 2u);
    }
}

- (void)handleOpenUi:(id)sender {
    (void)sender;
    if (self.onCommand != nullptr) {
        self.onCommand(self.userCtx, 1u);
    }
}

- (void)handleDisconnect:(id)sender {
    (void)sender;
    if (self.onCommand != nullptr) {
        self.onCommand(self.userCtx, 2u);
    }
}

- (void)handleQuit:(id)sender {
    (void)sender;
    if (self.onCommand != nullptr) {
        self.onCommand(self.userCtx, 3u);
    }
}

- (void)teardown {
    if (self.statusItem != nil) {
        [[NSStatusBar systemStatusBar] removeStatusItem:self.statusItem];
        self.statusItem = nil;
    }
    self.disconnectItem = nil;
    self.onCommand = nullptr;
    self.userCtx = nullptr;
}

@end

#endif // __APPLE__

extern "C" {

ZbMacStatus zb_mac_input_create(void** out_handle) {
    if (out_handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

#ifdef __APPLE__
    auto* ctx = new (std::nothrow) zb::mac_sys::MacInputContext();
    if (ctx == nullptr) {
        return ZB_MAC_ERR_OUT_OF_MEMORY;
    }

    ctx->event_source = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
    if (ctx->event_source == nullptr) {
        ctx->event_source = CGEventSourceCreate(kCGEventSourceStateCombinedSessionState);
    }
    if (ctx->event_source == nullptr) {
        delete ctx;
        return ZB_MAC_ERR_INTERNAL;
    }

    CGEventRef probe = CGEventCreate(nullptr);
    if (probe != nullptr) {
        ctx->last_pos = CGEventGetLocation(probe);
        CFRelease(probe);
    }

    *out_handle = ctx;
    return ZB_MAC_OK;
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_input_move_abs(void* handle, double logical_x, double logical_y) {
    if (handle == nullptr || !std::isfinite(logical_x) || !std::isfinite(logical_y)) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->mutex);

    ctx->restore_cursor_association_locked();

    const CGPoint prev_pos = ctx->last_pos;
    const CGPoint next_pos = CGPointMake(logical_x, logical_y);
    ctx->last_pos = next_pos;

    CGEventType event_type = kCGEventMouseMoved;
    CGMouseButton cg_button = kCGMouseButtonLeft;
    int64_t button_number = 0;
    zb::mac_sys::resolve_move_event_type(
        ctx->tracker.mouse_mask,
        event_type,
        cg_button,
        button_number
    );

    CGEventRef event = CGEventCreateMouseEvent(ctx->event_source, event_type, next_pos, cg_button);
    if (event == nullptr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    const int64_t delta_x = static_cast<int64_t>(std::llround(next_pos.x - prev_pos.x));
    const int64_t delta_y = static_cast<int64_t>(std::llround(next_pos.y - prev_pos.y));
    CGEventSetIntegerValueField(event, kCGMouseEventDeltaX, delta_x);
    CGEventSetIntegerValueField(event, kCGMouseEventDeltaY, delta_y);
    if (event_type == kCGEventOtherMouseDragged) {
        CGEventSetIntegerValueField(event, kCGMouseEventButtonNumber, button_number);
    }
    const CGEventFlags flags = zb::mac_sys::compute_modifier_flags(ctx->tracker);
    if (flags != 0) {
        CGEventSetFlags(event, flags);
    }

    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return ZB_MAC_OK;
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_input_move_rel(void* handle, int16_t dx, int16_t dy) {
    if (handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->mutex);

    if (!ctx->relative_mode_active) {
        (void)CGAssociateMouseAndMouseCursorPosition(false);
        ctx->relative_mode_active = true;
    }

    if (dx == 0 && dy == 0) {
        return ZB_MAC_OK;
    }

    CGEventType event_type = kCGEventMouseMoved;
    CGMouseButton cg_button = kCGMouseButtonLeft;
    int64_t button_number = 0;
    zb::mac_sys::resolve_move_event_type(
        ctx->tracker.mouse_mask,
        event_type,
        cg_button,
        button_number
    );

    CGEventRef event = CGEventCreateMouseEvent(ctx->event_source, event_type, ctx->last_pos, cg_button);
    if (event == nullptr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    CGEventSetIntegerValueField(event, kCGMouseEventDeltaX, static_cast<int64_t>(dx));
    CGEventSetIntegerValueField(event, kCGMouseEventDeltaY, static_cast<int64_t>(dy));
    if (event_type == kCGEventOtherMouseDragged) {
        CGEventSetIntegerValueField(event, kCGMouseEventButtonNumber, button_number);
    }
    const CGEventFlags flags = zb::mac_sys::compute_modifier_flags(ctx->tracker);
    if (flags != 0) {
        CGEventSetFlags(event, flags);
    }

    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return ZB_MAC_OK;
#else
    (void)dx;
    (void)dy;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_input_mouse_button(void* handle, uint8_t button, bool pressed) {
    if (handle == nullptr || button >= zb::mac_sys::kMaxMouseButtons) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->mutex);

    CGEventType event_type = kCGEventNull;
    CGMouseButton cg_button = kCGMouseButtonLeft;
    int64_t button_number = 0;
    if (!zb::mac_sys::resolve_button_event_type(button, pressed, event_type, cg_button, button_number)) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

    ctx->tracker.set_mouse_button(button, pressed);

    int64_t click_state = 1;
    const auto now = std::chrono::steady_clock::now();
    if (pressed) {
        const auto elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
            now - ctx->last_click_time[button]
        ).count();
        const double dist_x = std::abs(ctx->last_pos.x - ctx->last_click_pos[button].x);
        const double dist_y = std::abs(ctx->last_pos.y - ctx->last_click_pos[button].y);
        if (ctx->click_count[button] > 0 && elapsed_ms >= 0 && elapsed_ms <= 500 &&
            dist_x <= 4.0 && dist_y <= 4.0) {
            click_state = std::min<int64_t>(ctx->click_count[button] + 1, 3);
        } else {
            click_state = 1;
        }
        ctx->click_count[button] = click_state;
        ctx->last_click_time[button] = now;
        ctx->last_click_pos[button] = ctx->last_pos;
    } else {
        click_state = std::max<int64_t>(ctx->click_count[button], 1);
    }

    CGEventRef event = CGEventCreateMouseEvent(ctx->event_source, event_type, ctx->last_pos, cg_button);
    if (event == nullptr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    CGEventSetIntegerValueField(event, kCGMouseEventClickState, click_state);
    if (button >= 2u) {
        CGEventSetIntegerValueField(event, kCGMouseEventButtonNumber, button_number);
    }
    const CGEventFlags flags = zb::mac_sys::compute_modifier_flags(ctx->tracker);
    if (flags != 0) {
        CGEventSetFlags(event, flags);
    }

    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return ZB_MAC_OK;
#else
    (void)pressed;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_input_key(void* handle, uint16_t cg_keycode, bool pressed) {
    if (handle == nullptr || cg_keycode >= zb::mac_sys::kMaxKeySlots) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->mutex);

    ctx->tracker.set_key(cg_keycode, pressed);

    CGEventRef event = CGEventCreateKeyboardEvent(
        ctx->event_source,
        static_cast<CGKeyCode>(cg_keycode),
        pressed
    );
    if (event == nullptr) {
        return ZB_MAC_ERR_INTERNAL;
    }

    const CGEventFlags flags = zb::mac_sys::compute_modifier_flags(ctx->tracker);
    CGEventSetFlags(event, flags);
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return ZB_MAC_OK;
#else
    (void)pressed;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_input_release_all(void* handle) {
    if (handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    std::lock_guard<std::mutex> lock(ctx->mutex);

    std::array<uint16_t, zb::mac_sys::kMaxKeySlots> keys_to_release{};
    uint16_t key_count = 0;
    std::array<uint8_t, zb::mac_sys::kMaxMouseButtons> buttons_to_release{};
    uint8_t button_count = 0;
    ctx->tracker.drain_reverse(keys_to_release, key_count, buttons_to_release, button_count);

    for (uint16_t i = 0; i < key_count; ++i) {
        CGEventRef ev = CGEventCreateKeyboardEvent(
            ctx->event_source,
            static_cast<CGKeyCode>(keys_to_release[i]),
            false
        );
        if (ev != nullptr) {
            CGEventSetFlags(ev, 0);
            CGEventPost(kCGHIDEventTap, ev);
            CFRelease(ev);
        }
    }

    for (uint8_t i = 0; i < button_count; ++i) {
        CGEventType ev_type = kCGEventNull;
        CGMouseButton cg_btn = kCGMouseButtonLeft;
        int64_t btn_num = 0;
        if (zb::mac_sys::resolve_button_event_type(
                buttons_to_release[i],
                false,
                ev_type,
                cg_btn,
                btn_num
            )) {
            CGEventRef ev = CGEventCreateMouseEvent(ctx->event_source, ev_type, ctx->last_pos, cg_btn);
            if (ev != nullptr) {
                if (buttons_to_release[i] >= 2u) {
                    CGEventSetIntegerValueField(ev, kCGMouseEventButtonNumber, btn_num);
                }
                CGEventPost(kCGHIDEventTap, ev);
                CFRelease(ev);
            }
        }
    }

    // Unconditionally restore cursor association on full release so any
    // out-of-band relative capture cannot leave the local pointer frozen.
    (void)CGAssociateMouseAndMouseCursorPosition(true);
    ctx->relative_mode_active = false;
    return ZB_MAC_OK;
#else
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

void zb_mac_input_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }

#ifdef __APPLE__
    (void)zb_mac_input_release_all(handle);
    auto* ctx = static_cast<zb::mac_sys::MacInputContext*>(handle);
    if (ctx->event_source != nullptr) {
        CFRelease(ctx->event_source);
        ctx->event_source = nullptr;
    }
    delete ctx;
#endif
}

// Lightweight native NSStatusBar status item helper (zero Flutter / NSWindow overhead).
ZbMacStatus zb_mac_status_item_create(
    const char* title_utf8,
    void (*on_command)(void* user_ctx, uint32_t cmd_id),
    void* user_ctx,
    void** out_handle
) {
    if (out_handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

#ifdef __APPLE__
    @autoreleasepool {
        __block ZbMacStatusBarController* controller = nil;
        NSString* title = (title_utf8 != nullptr && title_utf8[0] != '\0')
            ? [NSString stringWithUTF8String:title_utf8]
            : @"ZB";
        if (title == nil) {
            title = @"ZB";
        }

        zb::mac_sys::run_on_main_sync(^{
            @autoreleasepool {
                controller = [[ZbMacStatusBarController alloc] initWithTitle:title
                                                                   onCommand:on_command
                                                                     userCtx:user_ctx];
            }
        });

        if (controller == nil) {
            return ZB_MAC_ERR_INTERNAL;
        }
        *out_handle = const_cast<void*>(CFBridgingRetain(controller));
        return ZB_MAC_OK;
    }
#else
    (void)title_utf8;
    (void)on_command;
    (void)user_ctx;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

ZbMacStatus zb_mac_status_item_update(void* handle, uint8_t state, const char* tooltip_utf8) {
    if (handle == nullptr) {
        return ZB_MAC_ERR_INVALID_ARG;
    }

#ifdef __APPLE__
    @autoreleasepool {
        ZbMacStatusBarController* controller = (__bridge ZbMacStatusBarController*)handle;
        NSString* tooltip = (tooltip_utf8 != nullptr) ? [NSString stringWithUTF8String:tooltip_utf8] : nil;
        zb::mac_sys::run_on_main_sync(^{
            @autoreleasepool {
                [controller updateState:state tooltip:tooltip];
            }
        });
        return ZB_MAC_OK;
    }
#else
    (void)state;
    (void)tooltip_utf8;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

void zb_mac_status_item_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }

#ifdef __APPLE__
    @autoreleasepool {
        ZbMacStatusBarController* controller = CFBridgingRelease(handle);
        zb::mac_sys::run_on_main_sync(^{
            @autoreleasepool {
                [controller teardown];
            }
        });
    }
#endif
}

} // extern "C"
