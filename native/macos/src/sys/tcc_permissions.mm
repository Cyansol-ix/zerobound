#include "zb_native_macos.h"

#include <cstdint>

#ifdef __APPLE__
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#endif

extern "C" {

bool zb_mac_tcc_has_screen_recording(void) {
#ifdef __APPLE__
    return CGPreflightScreenCaptureAccess();
#else
    return false;
#endif
}

bool zb_mac_tcc_request_screen_recording(void) {
#ifdef __APPLE__
    return CGRequestScreenCaptureAccess();
#else
    return false;
#endif
}

bool zb_mac_tcc_has_accessibility(void) {
#ifdef __APPLE__
    @autoreleasepool {
        NSDictionary* options = @{
            (__bridge NSString*)kAXTrustedCheckOptionPrompt : @NO
        };
        return AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)options);
    }
#else
    return false;
#endif
}

ZbMacStatus zb_mac_tcc_open_privacy_pane(uint8_t pane_kind) {
#ifdef __APPLE__
    @autoreleasepool {
        NSString* url_str = nil;
        switch (pane_kind) {
            case 0u:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
                break;
            case 1u:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
                break;
            case 2u:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";
                break;
            case 3u:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";
                break;
            default:
                return ZB_MAC_ERR_INVALID_ARG;
        }

        NSURL* url = [NSURL URLWithString:url_str];
        if (url == nil) {
            return ZB_MAC_ERR_INTERNAL;
        }

        const BOOL opened = [[NSWorkspace sharedWorkspace] openURL:url];
        return opened ? ZB_MAC_OK : ZB_MAC_ERR_INTERNAL;
    }
#else
    (void)pane_kind;
    return ZB_MAC_ERR_UNSUPPORTED;
#endif
}

} // extern "C"
