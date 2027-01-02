import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io' show File, Platform;
import 'dart:typed_data';

import 'package:path/path.dart' as p;

typedef _CreateNative = ffi.Pointer<ffi.Void> Function(
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint16,
  ffi.Pointer<ffi.Uint8>,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
);
typedef _CreateDart = ffi.Pointer<ffi.Void> Function(
  ffi.Pointer<ffi.Uint8>,
  int,
  ffi.Pointer<ffi.Uint8>,
  int,
  int,
  int,
  int,
  int,
);

typedef _ShowNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _ShowDart = void Function(ffi.Pointer<ffi.Void>);

typedef _SendInputNative = ffi.Void Function(
  ffi.Pointer<ffi.Void>,
  ffi.Uint8,
  ffi.Int32,
  ffi.Int32,
);
typedef _SendInputDart = void Function(ffi.Pointer<ffi.Void>, int, int, int);

typedef _SetFillNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32);
typedef _SetFillDart = void Function(ffi.Pointer<ffi.Void>, int);

typedef _SetPopoverNative = ffi.Void Function(
  ffi.Pointer<ffi.Void>,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
);
typedef _SetPopoverDart = void Function(ffi.Pointer<ffi.Void>, int, int, int);

typedef _ReleaseAllNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _ReleaseAllDart = void Function(ffi.Pointer<ffi.Void>);

typedef _PollNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
);
typedef _PollDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
);

typedef _GetErrorNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
);
typedef _GetErrorDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  int,
);
typedef _PollTransferNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
);
typedef _PollTransferDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  int,
);
typedef _PullFilesNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _PullFilesDart = void Function(ffi.Pointer<ffi.Void>);

typedef _OpenMenuNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
  ffi.Int32,
);
typedef _OpenMenuDart = int Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
  int,
);

typedef _SetTopInsetNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32);
typedef _SetTopInsetDart = void Function(ffi.Pointer<ffi.Void>, int);

typedef _SetFullscreenNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32);
typedef _SetFullscreenDart = void Function(ffi.Pointer<ffi.Void>, int);

typedef _SetStatsHudNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32);
typedef _SetStatsHudDart = void Function(ffi.Pointer<ffi.Void>, int);

typedef _SetLinkInfoNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32, ffi.Uint32);
typedef _SetLinkInfoDart = void Function(ffi.Pointer<ffi.Void>, int, int);

typedef _SetViewOnlyNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32);
typedef _SetViewOnlyDart = void Function(ffi.Pointer<ffi.Void>, int);

typedef _SetAudioConfigNative = ffi.Void Function(ffi.Pointer<ffi.Void>, ffi.Int32, ffi.Int32);
typedef _SetAudioConfigDart = void Function(ffi.Pointer<ffi.Void>, int, int);

typedef _PollAudioStatusNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
);
typedef _PollAudioStatusDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  int,
);

typedef _PollUiEventsNative = ffi.Void Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
);
typedef _PollUiEventsDart = void Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
);

typedef _SuperAvailNative = ffi.Int32 Function();
typedef _SuperAvailDart = int Function();

typedef _DestroyNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _DestroyDart = void Function(ffi.Pointer<ffi.Void>);

typedef _WindowStateInitNative = ffi.Int32 Function(ffi.Int32);
typedef _WindowStateInitDart = int Function(int);
typedef _WindowStateSaveNative = ffi.Void Function();
typedef _WindowStateSaveDart = void Function();
typedef _WinBoolToggleNative = ffi.Int32 Function(ffi.Int32);
typedef _WinBoolToggleDart = int Function(int);
typedef _WinTrayConfigNative = ffi.Void Function(ffi.Int32, ffi.Int32);
typedef _WinTrayConfigDart = void Function(int, int);
typedef _SetMenuExtrasNative = ffi.Void Function(
  ffi.Pointer<ffi.Void>,
  ffi.Int32,
  ffi.Int32,
);
typedef _SetMenuExtrasDart = void Function(
  ffi.Pointer<ffi.Void>,
  int,
  int,
);
typedef _SendPingNative = ffi.Int32 Function(ffi.Pointer<ffi.Void>);
typedef _SendPingDart = int Function(ffi.Pointer<ffi.Void>);
typedef _SendPrivacyConfigNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
);
typedef _SendPrivacyConfigDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  int,
);
typedef _PollPrivacyStatusNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
);
typedef _PollPrivacyStatusDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
  ffi.Pointer<ffi.Int32>,
);
typedef _PickImageFileNative = ffi.Int32 Function(ffi.Pointer<ffi.Uint8>, ffi.Uint32);
typedef _PickImageFileDart = int Function(ffi.Pointer<ffi.Uint8>, int);

typedef _MallocNative = ffi.Pointer<ffi.Void> Function(ffi.Size);
typedef _MallocDart = ffi.Pointer<ffi.Void> Function(int);
typedef _FreeNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _FreeDart = void Function(ffi.Pointer<ffi.Void>);

class WinViewerPollSnapshot {
  const WinViewerPollSnapshot({
    required this.state,
    required this.fps,
    required this.bitrateKbps,
    required this.rttMs,
    required this.remoteWidth,
    required this.remoteHeight,
    required this.videoClicked,
    this.decodeMode = 0,
    this.decodeMs = 0.0,
    this.topEdgeHovered = false,
    this.cornerBtnClicked = false,
    this.isFullscreen = false,
  });

  /// 0 = connecting, 1 = streaming, 2 = closed/error, 3 = remote permission missing
  final int state;
  final double fps;
  final int bitrateKbps;
  final double rttMs;
  final int remoteWidth;
  final int remoteHeight;
  final bool videoClicked;
  /// 0 = init, 1 = D3D11VA zero-copy GPU, 2 = GPU-NV12
  final int decodeMode;
  final double decodeMs;
  final bool topEdgeHovered;
  final bool cornerBtnClicked;
  final bool isFullscreen;

  String get decodeBadge {
    if (decodeMode == 1) return 'D3D11VA ${decodeMs.toStringAsFixed(1)}ms';
    if (decodeMode == 2) return 'GPU-NV12 ${decodeMs.toStringAsFixed(1)}ms';
    return 'D3D11';
  }
}

/// Zero-copy Windows D3D11VA hardware H.264 decoder + DXGI `FLIP_DISCARD` SwapChain viewer
/// running completely off the Dart UI thread inside `zb_live_h264.dll`.
class WinNativeViewer {
  WinNativeViewer._({
    required _ShowDart showFn,
    required _SendInputDart sendInputFn,
    required _SetFillDart setFillFn,
    required _SetPopoverDart setPopoverFn,
    required _ReleaseAllDart releaseAllFn,
    required _PollDart pollFn,
    required _GetErrorDart getErrorFn,
    _PollTransferDart? pollTransferFn,
    _PullFilesDart? pullFilesFn,
    required _OpenMenuDart openMenuFn,
    required _SetTopInsetDart setTopInsetFn,
    required _SetFullscreenDart setFullscreenFn,
    required _SetStatsHudDart setStatsHudFn,
    _SetLinkInfoDart? setLinkInfoFn,
    _SetViewOnlyDart? setViewOnlyFn,
    _SetAudioConfigDart? setAudioConfigFn,
    _PollAudioStatusDart? pollAudioStatusFn,
    _SetMenuExtrasDart? setMenuExtrasFn,
    _SendPingDart? sendPingFn,
    _SendPrivacyConfigDart? sendPrivacyConfigFn,
    _PollPrivacyStatusDart? pollPrivacyStatusFn,
    required _PollUiEventsDart pollUiEventsFn,
    required _DestroyDart destroyFn,
    required _MallocDart mallocFn,
    required _FreeDart freeFn,
    required ffi.Pointer<ffi.Void> handle,
    required ffi.Pointer<ffi.Uint32> scratchU32,
    required ffi.Pointer<ffi.Int32> scratchI32,
    required ffi.Pointer<ffi.Uint8> errBuf,
    required ffi.Pointer<ffi.Uint8> transferBuf,
  })  : _showFn = showFn,
        _sendInputFn = sendInputFn,
        _setFillFn = setFillFn,
        _setPopoverFn = setPopoverFn,
        _releaseAllFn = releaseAllFn,
        _pollFn = pollFn,
        _getErrorFn = getErrorFn,
        _pollTransferFn = pollTransferFn,
        _pullFilesFn = pullFilesFn,
        _openMenuFn = openMenuFn,
        _setTopInsetFn = setTopInsetFn,
        _setFullscreenFn = setFullscreenFn,
        _setStatsHudFn = setStatsHudFn,
        _setLinkInfoFn = setLinkInfoFn,
        _setViewOnlyFn = setViewOnlyFn,
        _setAudioConfigFn = setAudioConfigFn,
        _pollAudioStatusFn = pollAudioStatusFn,
        _setMenuExtrasFn = setMenuExtrasFn,
        _sendPingFn = sendPingFn,
        _sendPrivacyConfigFn = sendPrivacyConfigFn,
        _pollPrivacyStatusFn = pollPrivacyStatusFn,
        _pollUiEventsFn = pollUiEventsFn,
        _destroyFn = destroyFn,
        _mallocFn = mallocFn,
        _freeFn = freeFn,
        _handle = handle,
        _scratchU32 = scratchU32,
        _scratchI32 = scratchI32,
        _errBuf = errBuf,
        _transferBuf = transferBuf;

  final _ShowDart _showFn;
  final _SendInputDart _sendInputFn;
  final _SetFillDart _setFillFn;
  final _SetPopoverDart _setPopoverFn;
  final _ReleaseAllDart _releaseAllFn;
  final _PollDart _pollFn;
  final _GetErrorDart _getErrorFn;
  final _PollTransferDart? _pollTransferFn;
  final _PullFilesDart? _pullFilesFn;
  final _OpenMenuDart _openMenuFn;
  final _SetTopInsetDart _setTopInsetFn;
  final _SetFullscreenDart _setFullscreenFn;
  final _SetStatsHudDart _setStatsHudFn;
  final _SetLinkInfoDart? _setLinkInfoFn;
  final _SetViewOnlyDart? _setViewOnlyFn;
  final _SetAudioConfigDart? _setAudioConfigFn;
  final _PollAudioStatusDart? _pollAudioStatusFn;
  final _SetMenuExtrasDart? _setMenuExtrasFn;
  final _SendPingDart? _sendPingFn;
  final _SendPrivacyConfigDart? _sendPrivacyConfigFn;
  final _PollPrivacyStatusDart? _pollPrivacyStatusFn;
  final _PollUiEventsDart _pollUiEventsFn;
  final _DestroyDart _destroyFn;
  final _MallocDart _mallocFn;
  final _FreeDart _freeFn;

  ffi.Pointer<ffi.Void> _handle;
  ffi.Pointer<ffi.Uint32> _scratchU32;
  ffi.Pointer<ffi.Int32> _scratchI32;
  ffi.Pointer<ffi.Uint8> _errBuf;
  ffi.Pointer<ffi.Uint8> _transferBuf;
  bool _disposed = false;

  static ffi.Pointer<ffi.Uint8> _allocCString(_MallocDart mallocFn, String s) {
    final bytes = utf8.encode(s);
    final ptr = mallocFn(bytes.length + 1).cast<ffi.Uint8>();
    if (ptr == ffi.nullptr) return ptr;
    final view = ptr.asTypedList(bytes.length + 1);
    view.setRange(0, bytes.length, bytes);
    view[bytes.length] = 0;
    return ptr;
  }

  static ffi.DynamicLibrary? _windowLib;
  static _WindowStateInitDart? _windowStateInitFn;
  static _WindowStateSaveDart? _windowStateSaveFn;
  static _WinBoolToggleDart? _setAutoStartFn;
  static _WinBoolToggleDart? _setPreventSleepFn;
  static _WinTrayConfigDart? _trayConfigureFn;

  static void _ensureWindowStateFns() {
    if (!Platform.isWindows || _windowStateInitFn != null) return;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final dllPath = p.join(exeDir, 'zb_live_h264.dll');
      if (!File(dllPath).existsSync()) return;
      final lib = _windowLib ?? ffi.DynamicLibrary.open(dllPath);
      _windowLib = lib;
      _windowStateInitFn =
          lib.lookupFunction<_WindowStateInitNative, _WindowStateInitDart>('zb_win_window_state_init');
      _windowStateSaveFn =
          lib.lookupFunction<_WindowStateSaveNative, _WindowStateSaveDart>('zb_win_window_state_save');
      try {
        _setAutoStartFn = lib.lookupFunction<_WinBoolToggleNative, _WinBoolToggleDart>('zb_win_set_autostart');
      } on Object {
        _setAutoStartFn = null;
      }
      try {
        _setPreventSleepFn =
            lib.lookupFunction<_WinBoolToggleNative, _WinBoolToggleDart>('zb_win_set_prevent_sleep');
      } on Object {
        _setPreventSleepFn = null;
      }
      try {
        _trayConfigureFn = lib.lookupFunction<_WinTrayConfigNative, _WinTrayConfigDart>('zb_win_tray_configure');
      } on Object {
        _trayConfigureFn = null;
      }
    } on Object {
      // Non-fatal if DLL is unavailable during desktop tests
    }
  }

  static bool setAutoStart(bool enabled) {
    if (!Platform.isWindows) return false;
    _ensureWindowStateFns();
    final fn = _setAutoStartFn;
    if (fn == null) return false;
    try {
      return fn(enabled ? 1 : 0) != 0;
    } on Object {
      return false;
    }
  }

  static bool setPreventSleep(bool enabled) {
    if (!Platform.isWindows) return false;
    _ensureWindowStateFns();
    final fn = _setPreventSleepFn;
    if (fn == null) return false;
    try {
      return fn(enabled ? 1 : 0) != 0;
    } on Object {
      return false;
    }
  }

  static void configureTray({required bool closeToTray, bool startHidden = false}) {
    if (!Platform.isWindows) return;
    _ensureWindowStateFns();
    final fn = _trayConfigureFn;
    if (fn == null) return;
    try {
      fn(closeToTray ? 1 : 0, startHidden ? 1 : 0);
    } on Object {
      // Non-fatal
    }
  }

  /// Restores last saved window size/position independently for Main App vs Viewer Window on Windows
  /// and hooks resize/move/close persistence. Returns `true` if Viewer Window should restore fullscreen.
  static bool initWindowState({required bool isViewer}) {
    if (!Platform.isWindows) return false;
    _ensureWindowStateFns();
    final fn = _windowStateInitFn;
    if (fn == null) return false;
    try {
      return fn(isViewer ? 1 : 0) != 0;
    } on Object {
      return false;
    }
  }

  /// Flushes current Windows window bounds/state immediately (used before `exit(0)`).
  static void saveWindowState() {
    if (!Platform.isWindows) return;
    _ensureWindowStateFns();
    final fn = _windowStateSaveFn;
    if (fn == null) return;
    try {
      fn();
    } on Object {
      // Non-fatal
    }
  }

  static WinNativeViewer? tryStart({
    required String host,
    required int port,
    required String pin,
    required int targetWidth,
    required int fps,
    required int quality,
    required bool fillViewport,
    int topInsetDip = 34,
  }) {
    if (!Platform.isWindows) return null;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final dllPath = p.join(exeDir, 'zb_live_h264.dll');
      if (!File(dllPath).existsSync()) return null;

      final lib = ffi.DynamicLibrary.open(dllPath);
      final crt = ffi.DynamicLibrary.open('ucrtbase.dll');
      final mallocFn = crt.lookupFunction<_MallocNative, _MallocDart>('malloc');
      final freeFn = crt.lookupFunction<_FreeNative, _FreeDart>('free');

      final createFn = lib.lookupFunction<_CreateNative, _CreateDart>('zb_win_viewer_create');
      final showFn = lib.lookupFunction<_ShowNative, _ShowDart>('zb_win_viewer_show');
      final sendInputFn = lib.lookupFunction<_SendInputNative, _SendInputDart>('zb_win_viewer_send_input');
      final setFillFn = lib.lookupFunction<_SetFillNative, _SetFillDart>('zb_win_viewer_set_fill');
      final setPopoverFn =
          lib.lookupFunction<_SetPopoverNative, _SetPopoverDart>('zb_win_viewer_set_popover_hole');
      final releaseAllFn =
          lib.lookupFunction<_ReleaseAllNative, _ReleaseAllDart>('zb_win_viewer_release_all');
      final pollFn = lib.lookupFunction<_PollNative, _PollDart>('zb_win_viewer_poll');
      final getErrorFn =
          lib.lookupFunction<_GetErrorNative, _GetErrorDart>('zb_win_viewer_get_error');
      _PollTransferDart? pollTransferFn;
      try {
        pollTransferFn = lib.lookupFunction<_PollTransferNative, _PollTransferDart>(
          'zb_win_viewer_poll_transfer',
        );
      } on Object {
        pollTransferFn = null;
      }
      _PullFilesDart? pullFilesFn;
      try {
        pullFilesFn = lib.lookupFunction<_PullFilesNative, _PullFilesDart>(
          'zb_win_viewer_pull_files',
        );
      } on Object {
        pullFilesFn = null;
      }
      final openMenuFn =
          lib.lookupFunction<_OpenMenuNative, _OpenMenuDart>('zb_win_viewer_open_menu');
      final setTopInsetFn =
          lib.lookupFunction<_SetTopInsetNative, _SetTopInsetDart>('zb_win_viewer_set_top_inset');
      final setFullscreenFn =
          lib.lookupFunction<_SetFullscreenNative, _SetFullscreenDart>('zb_win_viewer_set_fullscreen');
      final setStatsHudFn =
          lib.lookupFunction<_SetStatsHudNative, _SetStatsHudDart>('zb_win_viewer_set_stats_hud');
      _SetLinkInfoDart? setLinkInfoFn;
      try {
        setLinkInfoFn =
            lib.lookupFunction<_SetLinkInfoNative, _SetLinkInfoDart>('zb_win_viewer_set_link_info');
      } on Object {
        setLinkInfoFn = null;
      }
      _SetViewOnlyDart? setViewOnlyFn;
      try {
        setViewOnlyFn =
            lib.lookupFunction<_SetViewOnlyNative, _SetViewOnlyDart>('zb_win_viewer_set_view_only');
      } on Object {
        setViewOnlyFn = null;
      }
      _SetAudioConfigDart? setAudioConfigFn;
      try {
        setAudioConfigFn = lib.lookupFunction<_SetAudioConfigNative, _SetAudioConfigDart>(
          'zb_win_viewer_set_audio_config',
        );
      } on Object {
        setAudioConfigFn = null;
      }
      _PollAudioStatusDart? pollAudioStatusFn;
      try {
        pollAudioStatusFn = lib.lookupFunction<_PollAudioStatusNative, _PollAudioStatusDart>(
          'zb_win_viewer_poll_audio_status',
        );
      } on Object {
        pollAudioStatusFn = null;
      }
      final pollUiEventsFn =
          lib.lookupFunction<_PollUiEventsNative, _PollUiEventsDart>('zb_win_viewer_poll_ui_events');
      final destroyFn = lib.lookupFunction<_DestroyNative, _DestroyDart>('zb_win_viewer_destroy');

      final hostPtr = _allocCString(mallocFn, host);
      final pinPtr = _allocCString(mallocFn, pin);
      if (hostPtr == ffi.nullptr || pinPtr == ffi.nullptr) {
        if (hostPtr != ffi.nullptr) freeFn(hostPtr.cast());
        if (pinPtr != ffi.nullptr) freeFn(pinPtr.cast());
        return null;
      }

      final handle = createFn(
        hostPtr,
        port,
        pinPtr,
        targetWidth,
        fps,
        quality,
        fillViewport ? 1 : 0,
        topInsetDip,
      );
      freeFn(hostPtr.cast());
      freeFn(pinPtr.cast());
      if (handle == ffi.nullptr) return null;

      final scratchU32 = mallocFn(7 * 4).cast<ffi.Uint32>();
      final scratchI32 = mallocFn(4 * 4).cast<ffi.Int32>();
      final errBuf = mallocFn(512).cast<ffi.Uint8>();
      final transferBuf = mallocFn(1024).cast<ffi.Uint8>();
      if (scratchU32 == ffi.nullptr ||
          scratchI32 == ffi.nullptr ||
          errBuf == ffi.nullptr ||
          transferBuf == ffi.nullptr) {
        if (scratchU32 != ffi.nullptr) freeFn(scratchU32.cast());
        if (scratchI32 != ffi.nullptr) freeFn(scratchI32.cast());
        if (errBuf != ffi.nullptr) freeFn(errBuf.cast());
        if (transferBuf != ffi.nullptr) freeFn(transferBuf.cast());
        destroyFn(handle);
        return null;
      }

      _SetMenuExtrasDart? setMenuExtrasFn;
      try {
        setMenuExtrasFn = lib.lookupFunction<_SetMenuExtrasNative, _SetMenuExtrasDart>(
          'zb_win_viewer_set_menu_extras',
        );
      } on Object {
        setMenuExtrasFn = null;
      }
      _SendPingDart? sendPingFn;
      try {
        sendPingFn = lib.lookupFunction<_SendPingNative, _SendPingDart>(
          'zb_win_viewer_send_ping',
        );
      } on Object {
        sendPingFn = null;
      }
      _SendPrivacyConfigDart? sendPrivacyConfigFn;
      try {
        sendPrivacyConfigFn =
            lib.lookupFunction<_SendPrivacyConfigNative, _SendPrivacyConfigDart>(
          'zb_win_viewer_send_privacy_config',
        );
      } on Object {
        sendPrivacyConfigFn = null;
      }
      _PollPrivacyStatusDart? pollPrivacyStatusFn;
      try {
        pollPrivacyStatusFn =
            lib.lookupFunction<_PollPrivacyStatusNative, _PollPrivacyStatusDart>(
          'zb_win_viewer_poll_privacy_status',
        );
      } on Object {
        pollPrivacyStatusFn = null;
      }

      return WinNativeViewer._(
        showFn: showFn,
        sendInputFn: sendInputFn,
        setFillFn: setFillFn,
        setPopoverFn: setPopoverFn,
        releaseAllFn: releaseAllFn,
        pollFn: pollFn,
        getErrorFn: getErrorFn,
        pollTransferFn: pollTransferFn,
        pullFilesFn: pullFilesFn,
        openMenuFn: openMenuFn,
        setTopInsetFn: setTopInsetFn,
        setFullscreenFn: setFullscreenFn,
        setStatsHudFn: setStatsHudFn,
        setLinkInfoFn: setLinkInfoFn,
        setViewOnlyFn: setViewOnlyFn,
        setAudioConfigFn: setAudioConfigFn,
        pollAudioStatusFn: pollAudioStatusFn,
        setMenuExtrasFn: setMenuExtrasFn,
        sendPingFn: sendPingFn,
        sendPrivacyConfigFn: sendPrivacyConfigFn,
        pollPrivacyStatusFn: pollPrivacyStatusFn,
        pollUiEventsFn: pollUiEventsFn,
        destroyFn: destroyFn,
        mallocFn: mallocFn,
        freeFn: freeFn,
        handle: handle,
        scratchU32: scratchU32,
        scratchI32: scratchI32,
        errBuf: errBuf,
        transferBuf: transferBuf,
      );
    } on Object {
      return null;
    }
  }

  void show() {
    if (_disposed || _handle == ffi.nullptr) return;
    _showFn(_handle);
  }

  void sendInput(int kind, int a, int b) {
    if (_disposed || _handle == ffi.nullptr) return;
    _sendInputFn(_handle, kind, a, b);
  }

  void setFillViewport(bool fill) {
    if (_disposed || _handle == ffi.nullptr) return;
    _setFillFn(_handle, fill ? 1 : 0);
  }

  void setPopoverHole({required bool open, int widthDip = 0, int heightDip = 0}) {
    if (_disposed || _handle == ffi.nullptr) return;
    _setPopoverFn(_handle, open ? 1 : 0, widthDip, heightDip);
  }

  void releaseAllHeld() {
    if (_disposed || _handle == ffi.nullptr) return;
    _releaseAllFn(_handle);
  }

  WinViewerPollSnapshot poll() {
    if (_disposed || _handle == ffi.nullptr) {
      return const WinViewerPollSnapshot(
        state: 2,
        fps: 0,
        bitrateKbps: 0,
        rttMs: 0,
        remoteWidth: 1920,
        remoteHeight: 1080,
        videoClicked: false,
      );
    }
    final state = _pollFn(
      _handle,
      _scratchU32,
      _scratchU32 + 1,
      _scratchU32 + 2,
      _scratchU32 + 3,
      _scratchU32 + 4,
      _scratchI32,
      _scratchU32 + 5,
      _scratchU32 + 6,
    );
    _pollUiEventsFn(
      _handle,
      _scratchI32 + 1,
      _scratchI32 + 2,
      _scratchI32 + 3,
    );
    return WinViewerPollSnapshot(
      state: state,
      fps: _scratchU32[0] / 10.0,
      bitrateKbps: _scratchU32[1],
      rttMs: _scratchU32[2] / 10.0,
      remoteWidth: _scratchU32[3] > 0 ? _scratchU32[3] : 1920,
      remoteHeight: _scratchU32[4] > 0 ? _scratchU32[4] : 1080,
      videoClicked: _scratchI32[0] != 0,
      decodeMode: _scratchU32[5],
      decodeMs: _scratchU32[6] / 10.0,
      topEdgeHovered: _scratchI32[1] != 0,
      cornerBtnClicked: _scratchI32[2] != 0,
      isFullscreen: _scratchI32[3] != 0,
    );
  }

  void setTopInset(int topInsetDip) {
    if (_disposed || _handle == ffi.nullptr) return;
    _setTopInsetFn(_handle, topInsetDip);
  }

  void setFullscreen(bool fullscreen) {
    if (_disposed || _handle == ffi.nullptr) return;
    _setFullscreenFn(_handle, fullscreen ? 1 : 0);
  }

  void setStatsHudVisible(bool visible) {
    if (_disposed || _handle == ffi.nullptr) return;
    _setStatsHudFn(_handle, visible ? 1 : 0);
  }

  void setLinkInfo(int linkBadge, double rttMs) {
    final fn = _setLinkInfoFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    final rttX10 = rttMs > 0 ? (rttMs * 10.0).round().clamp(1, 99999) : 0;
    fn(_handle, linkBadge.clamp(0, 3), rttX10);
  }

  void setViewOnly(bool enabled) {
    final fn = _setViewOnlyFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    fn(_handle, enabled ? 1 : 0);
  }

  void setAudioConfig({required bool remoteAudio, required bool mic}) {
    final fn = _setAudioConfigFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    fn(_handle, remoteAudio ? 1 : 0, mic ? 1 : 0);
  }

  Map<String, Object?>? pollAudioStatus() {
    final fn = _pollAudioStatusFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return null;
    final n = fn(_handle, _transferBuf, 1024);
    if (n <= 0) return null;
    try {
      final raw = utf8.decode(_transferBuf.asTypedList(n), allowMalformed: true);
      final decoded = jsonDecode(raw);
      return decoded is Map<String, Object?> ? decoded : null;
    } on Object {
      return null;
    }
  }

  int openNativeMenu({
    required int curWidth,
    required int curHeight,
    required int remoteWidth,
    required int remoteHeight,
    required int curFps,
    required int curQuality,
    required bool fillViewport,
    required bool superScreenEnabled,
    required bool isFullscreen,
    required bool autoHideTopBar,
    required bool statsHudVisible,
    required bool followHostResolution,
  }) {
    if (_disposed || _handle == ffi.nullptr) return 0;
    return _openMenuFn(
      _handle,
      curWidth,
      curHeight,
      remoteWidth,
      remoteHeight,
      curFps,
      curQuality,
      fillViewport ? 1 : 0,
      superScreenEnabled ? 1 : 0,
      isFullscreen ? 1 : 0,
      autoHideTopBar ? 1 : 0,
      statsHudVisible ? 1 : 0,
      followHostResolution ? 1 : 0,
    );
  }

  static bool isSuperScreenDriverInstalled() {
    if (!Platform.isWindows) return false;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final dllPath = p.join(exeDir, 'zb_live_h264.dll');
      if (!File(dllPath).existsSync()) return false;
      final lib = ffi.DynamicLibrary.open(dllPath);
      final fn = lib.lookupFunction<_SuperAvailNative, _SuperAvailDart>(
        'zb_win_super_screen_available',
      );
      return fn() != 0;
    } on Object {
      return false;
    }
  }

  String getLastError() {
    if (_disposed || _handle == ffi.nullptr) return '';
    final n = _getErrorFn(_handle, _errBuf, 512);
    if (n <= 0) return '';
    return utf8.decode(_errBuf.asTypedList(n), allowMalformed: true);
  }

  void pullRemoteFiles() {
    final fn = _pullFilesFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    fn(_handle);
  }

  /// Polls active/recent Windows drag-and-drop file transfer state JSON (empty when idle).
  Map<String, Object?>? pollTransferStatus() {
    final fn = _pollTransferFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return null;
    final n = fn(_handle, _transferBuf, 1024);
    if (n <= 0) return null;
    try {
      final raw = utf8.decode(_transferBuf.asTypedList(n), allowMalformed: true);
      final decoded = jsonDecode(raw);
      return decoded is Map<String, Object?> ? decoded : null;
    } on Object {
      return null;
    }
  }

  void setMenuExtras({required bool vrrLowLatency, required int privacyMode}) {
    final fn = _setMenuExtrasFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    fn(_handle, vrrLowLatency ? 1 : 0, privacyMode.clamp(0, 2));
  }

  void sendPing() {
    final fn = _sendPingFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return;
    fn(_handle);
  }

  bool sendPrivacyConfig(Uint8List payload) {
    final fn = _sendPrivacyConfigFn;
    if (_disposed || _handle == ffi.nullptr || fn == null || payload.isEmpty) {
      return false;
    }
    final ptr = _mallocFn(payload.length).cast<ffi.Uint8>();
    if (ptr == ffi.nullptr) return false;
    try {
      ptr.asTypedList(payload.length).setAll(0, payload);
      return fn(_handle, ptr, payload.length) != 0;
    } finally {
      _freeFn(ptr.cast());
    }
  }

  ({int mode, int style, int reason})? pollPrivacyStatus() {
    final fn = _pollPrivacyStatusFn;
    if (_disposed || _handle == ffi.nullptr || fn == null) return null;
    final hasUpdate = fn(
      _handle,
      _scratchI32,
      _scratchI32 + 1,
      _scratchI32 + 2,
    );
    if (hasUpdate == 0) return null;
    return (
      mode: _scratchI32[0],
      style: _scratchI32[1],
      reason: _scratchI32[2],
    );
  }

  static String? pickImageFile() {
    if (!Platform.isWindows) return null;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final dllPath = p.join(exeDir, 'zb_live_h264.dll');
      if (!File(dllPath).existsSync()) return null;
      final lib = _windowLib ?? ffi.DynamicLibrary.open(dllPath);
      _windowLib = lib;
      final fn = lib.lookupFunction<_PickImageFileNative, _PickImageFileDart>(
        'zb_win_pick_image_file',
      );
      final crt = ffi.DynamicLibrary.open('ucrtbase.dll');
      final mallocFn = crt.lookupFunction<_MallocNative, _MallocDart>('malloc');
      final freeFn = crt.lookupFunction<_FreeNative, _FreeDart>('free');
      final buf = mallocFn(2048).cast<ffi.Uint8>();
      if (buf == ffi.nullptr) return null;
      try {
        final n = fn(buf, 2048);
        if (n <= 0) return null;
        return utf8.decode(buf.asTypedList(n), allowMalformed: true).trim();
      } finally {
        freeFn(buf.cast());
      }
    } on Object {
      return null;
    }
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    if (_handle != ffi.nullptr) {
      _destroyFn(_handle);
      _handle = ffi.nullptr;
    }
    if (_scratchU32 != ffi.nullptr) {
      _freeFn(_scratchU32.cast());
      _scratchU32 = ffi.nullptr;
    }
    if (_scratchI32 != ffi.nullptr) {
      _freeFn(_scratchI32.cast());
      _scratchI32 = ffi.nullptr;
    }
    if (_errBuf != ffi.nullptr) {
      _freeFn(_errBuf.cast());
      _errBuf = ffi.nullptr;
    }
    if (_transferBuf != ffi.nullptr) {
      _freeFn(_transferBuf.cast());
      _transferBuf = ffi.nullptr;
    }
  }
}
