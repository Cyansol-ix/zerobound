import 'dart:ffi' as ffi;
import 'dart:io' show Platform;

import 'package:ffi/ffi.dart';
import 'package:flutter/services.dart';

/// Codec preference matching `crates/zb-ffi/src/contract.rs::ZbCodecType`.
enum ZbCodecType {
  auto(0, 'Auto'),
  h264(1, 'H.264'),
  hevc(2, 'HEVC (H.265)'),
  av1(3, 'AV1');

  const ZbCodecType(this.wireValue, this.label);
  final int wireValue;
  final String label;

  static ZbCodecType fromWire(int value) {
    for (final v in values) {
      if (v.wireValue == value) return v;
    }
    return ZbCodecType.auto;
  }
}

/// Real-time link topology badge matching `crates/zb-ffi/src/contract.rs::ZbLinkBadge`.
enum ZbLinkBadge {
  lanDirect(0, 'LAN 直连'),
  ipv6P2p(1, 'IPv6 P2P'),
  natPunchP2p(2, 'NAT 打洞 P2P'),
  relayFallback(3, 'Relay 兜底');

  const ZbLinkBadge(this.wireValue, this.label);
  final int wireValue;
  final String label;

  static ZbLinkBadge fromWire(int value) {
    for (final v in values) {
      if (v.wireValue == value) return v;
    }
    return ZbLinkBadge.relayFallback;
  }
}

/// Modifier mapping profile matching `crates/zb-input/src/contract.rs::ModifierMappingProfile`.
enum ZbModifierMappingProfile {
  productivitySwap(0, '办公智能互换 (Cmd <-> Ctrl)'),
  rawGamePassthrough(1, '游戏物理直通 (1:1 原始键位)'),
  cmdToAltSwap(2, '窗口切换增强 (Cmd+Tab -> Alt+Tab)');

  const ZbModifierMappingProfile(this.wireValue, this.label);
  final int wireValue;
  final String label;
}

/// Client stream configuration matching `crates/zb-ffi/src/contract.rs::ZbStreamConfig`.
class ZbStreamConfig {
  const ZbStreamConfig({
    required this.hostId,
    required this.targetAddr,
    this.port = 47990,
    this.width = 1920,
    this.height = 1080,
    this.fps = 60,
    this.bitrateKbps = 25000,
    this.preferCodec = ZbCodecType.auto,
    this.chroma444 = false,
    this.useVirtualMonitor = false,
    this.audioEnabled = true,
  });

  final String hostId;
  final String targetAddr;
  final int port;
  final int width;
  final int height;
  final int fps;
  final int bitrateKbps;
  final ZbCodecType preferCodec;
  final bool chroma444;
  final bool useVirtualMonitor;
  final bool audioEnabled;

  ZbStreamConfig copyWith({
    String? hostId,
    String? targetAddr,
    int? port,
    int? width,
    int? height,
    int? fps,
    int? bitrateKbps,
    ZbCodecType? preferCodec,
    bool? chroma444,
    bool? useVirtualMonitor,
    bool? audioEnabled,
  }) {
    return ZbStreamConfig(
      hostId: hostId ?? this.hostId,
      targetAddr: targetAddr ?? this.targetAddr,
      port: port ?? this.port,
      width: width ?? this.width,
      height: height ?? this.height,
      fps: fps ?? this.fps,
      bitrateKbps: bitrateKbps ?? this.bitrateKbps,
      preferCodec: preferCodec ?? this.preferCodec,
      chroma444: chroma444 ?? this.chroma444,
      useVirtualMonitor: useVirtualMonitor ?? this.useVirtualMonitor,
      audioEnabled: audioEnabled ?? this.audioEnabled,
    );
  }
}

/// Snapshot of live stream metrics matching `crates/zb-ffi/src/contract.rs::ZbSessionMetrics`.
class ZbSessionMetrics {
  const ZbSessionMetrics({
    required this.sessionId,
    required this.linkBadge,
    required this.rttMs,
    required this.pipelineLatencyMs,
    required this.fps,
    required this.bitrateKbps,
    required this.packetLossPct,
  });

  factory ZbSessionMetrics.initial(int sessionId) => ZbSessionMetrics(
        sessionId: sessionId,
        linkBadge: ZbLinkBadge.lanDirect,
        rttMs: 0.0,
        pipelineLatencyMs: 0.0,
        fps: 0.0,
        bitrateKbps: 0,
        packetLossPct: 0.0,
      );

  final int sessionId;
  final ZbLinkBadge linkBadge;
  final double rttMs;
  final double pipelineLatencyMs;
  final double fps;
  final int bitrateKbps;
  final double packetLossPct;
}

/// Discriminant constants matching `crates/zb-ffi/src/imp/c_abi.rs`.
abstract final class ZbCInputKind {
  static const int mouseAbs = 1;
  static const int mouseRel = 2;
  static const int mouseButton = 3;
  static const int mouseWheel = 4;
  static const int key = 5;
  static const int gamepad = 6;
}

/// C ABI return status codes matching `crates/zb-ffi/src/imp/c_abi.rs`.
abstract final class ZbFfiStatus {
  static const int ok = 0;
  static const int errNullPtr = -1;
  static const int errSessionNotFound = -2;
  static const int errInvalidSurface = -3;
  static const int errInputQueueFull = -4;
  static const int errInvalidArg = -5;
  static const int errConnectFailed = -6;
  static const int errPanic = -99;
}

/// Opaque C handle for `ZbFfiRuntimeHandle`.
final class ZbFfiRuntimeHandle extends ffi.Opaque {}

/// Exact 24-byte `#[repr(C)]` struct matching `crates/zb-ffi/src/imp/c_abi.rs::ZbCInputPacket`.
final class ZbCInputPacket extends ffi.Struct {
  @ffi.Uint8()
  external int kind;

  @ffi.Uint8()
  external int slotOrButton;

  @ffi.Uint8()
  external int pressed;

  @ffi.Uint8()
  external int modifiers;

  @ffi.Int32()
  external int xOrDx;

  @ffi.Int32()
  external int yOrDy;

  @ffi.Uint32()
  external int codeOrButtons;

  @ffi.Uint16()
  external int lt;

  @ffi.Uint16()
  external int rt;

  @ffi.Int16()
  external int rx;

  @ffi.Int16()
  external int ry;
}

/// Exact 32-byte `#[repr(C)]` struct matching `crates/zb-ffi/src/imp/c_abi.rs::ZbCSessionMetrics`.
final class ZbCSessionMetrics extends ffi.Struct {
  @ffi.Uint64()
  external int sessionId;

  @ffi.Uint8()
  external int linkBadge;

  @ffi.Array<ffi.Uint8>(3)
  external ffi.Array<ffi.Uint8> reserved;

  @ffi.Float()
  external double rttMs;

  @ffi.Float()
  external double pipelineLatencyMs;

  @ffi.Float()
  external double fps;

  @ffi.Uint32()
  external int bitrateKbps;

  @ffi.Float()
  external double packetLossPct;
}

typedef _RuntimeCreateNative = ffi.Pointer<ZbFfiRuntimeHandle> Function();
typedef _RuntimeCreateDart = ffi.Pointer<ZbFfiRuntimeHandle> Function();

typedef _RuntimeDestroyNative = ffi.Void Function(ffi.Pointer<ZbFfiRuntimeHandle>);
typedef _RuntimeDestroyDart = void Function(ffi.Pointer<ZbFfiRuntimeHandle>);

typedef _AttachNativeWindowNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
  ffi.Pointer<ffi.Void>,
);
typedef _AttachNativeWindowDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
  ffi.Pointer<ffi.Void>,
);

typedef _DetachNativeWindowNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
);
typedef _DetachNativeWindowDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
);

typedef _PushInputPacketNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
  ffi.Pointer<ZbCInputPacket>,
);
typedef _PushInputPacketDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
  ffi.Pointer<ZbCInputPacket>,
);

typedef _GetSessionMetricsNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
  ffi.Pointer<ZbCSessionMetrics>,
);
typedef _GetSessionMetricsDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
  ffi.Pointer<ZbCSessionMetrics>,
);

typedef _DisconnectHostNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
);
typedef _DisconnectHostDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
);

typedef _SetPrivacyModeNative = ffi.Int32 Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  ffi.Uint64,
  ffi.Uint8,
  ffi.Uint8,
  ffi.Uint8,
);
typedef _SetPrivacyModeDart = int Function(
  ffi.Pointer<ZbFfiRuntimeHandle>,
  int,
  int,
  int,
  int,
);

/// Direct `dart:ffi` binding to `crates/zb-ffi` C ABI.
///
/// Pre-allocates reusable native structs (`_reusableInputPtr` & `_reusableMetricsPtr`)
/// so hot-path input and metrics polling incur zero dynamic native heap allocations.
class ZbFfiBridge {
  ZbFfiBridge._({
    required ffi.DynamicLibrary? lib,
    required ffi.Pointer<ZbFfiRuntimeHandle> runtimeHandle,
    required _RuntimeDestroyDart? destroyFn,
    required _AttachNativeWindowDart? attachFn,
    required _DetachNativeWindowDart? detachFn,
    required _PushInputPacketDart? pushInputFn,
    required _GetSessionMetricsDart? getMetricsFn,
    required _DisconnectHostDart? disconnectFn,
    _SetPrivacyModeDart? setPrivacyModeFn,
  })  : _lib = lib,
        _runtimeHandle = runtimeHandle,
        _destroyFn = destroyFn,
        _attachFn = attachFn,
        _detachFn = detachFn,
        _pushInputFn = pushInputFn,
        _getMetricsFn = getMetricsFn,
        _disconnectFn = disconnectFn,
        _setPrivacyModeFn = setPrivacyModeFn,
        _reusableInputPtr = calloc<ZbCInputPacket>(),
        _reusableMetricsPtr = calloc<ZbCSessionMetrics>();

  /// Loads `zb_ffi` shared library for the current OS and initializes `ZbFfiRuntimeHandle`.
  /// When running in a standalone UI preview without the compiled shared library present,
  /// returns a cleanly guarded instance with `isNativeLoaded == false`.
  factory ZbFfiBridge.open() {
    final ffi.DynamicLibrary? lib = _tryOpenLibrary();
    if (lib == null) {
      return ZbFfiBridge._(
        lib: null,
        runtimeHandle: ffi.nullptr,
        destroyFn: null,
        attachFn: null,
        detachFn: null,
        pushInputFn: null,
        getMetricsFn: null,
        disconnectFn: null,
      );
    }

    try {
      final createFn = lib.lookupFunction<_RuntimeCreateNative, _RuntimeCreateDart>(
        'zb_ffi_runtime_create',
      );
      final destroyFn = lib.lookupFunction<_RuntimeDestroyNative, _RuntimeDestroyDart>(
        'zb_ffi_runtime_destroy',
      );
      final attachFn = lib.lookupFunction<_AttachNativeWindowNative, _AttachNativeWindowDart>(
        'zb_ffi_attach_native_window',
      );
      final detachFn = lib.lookupFunction<_DetachNativeWindowNative, _DetachNativeWindowDart>(
        'zb_ffi_detach_native_window',
      );
      final pushInputFn = lib.lookupFunction<_PushInputPacketNative, _PushInputPacketDart>(
        'zb_push_input_packet',
      );
      final getMetricsFn = lib.lookupFunction<_GetSessionMetricsNative, _GetSessionMetricsDart>(
        'zb_ffi_get_session_metrics',
      );
      final disconnectFn = lib.lookupFunction<_DisconnectHostNative, _DisconnectHostDart>(
        'zb_ffi_disconnect_host',
      );
      _SetPrivacyModeDart? setPrivacyModeFn;
      try {
        setPrivacyModeFn = lib.lookupFunction<_SetPrivacyModeNative, _SetPrivacyModeDart>(
          'zb_ffi_set_privacy_mode',
        );
      } on Object {
        setPrivacyModeFn = null;
      }

      final handle = createFn();
      return ZbFfiBridge._(
        lib: lib,
        runtimeHandle: handle,
        destroyFn: destroyFn,
        attachFn: attachFn,
        detachFn: detachFn,
        pushInputFn: pushInputFn,
        getMetricsFn: getMetricsFn,
        disconnectFn: disconnectFn,
        setPrivacyModeFn: setPrivacyModeFn,
      );
    } on Object {
      return ZbFfiBridge._(
        lib: null,
        runtimeHandle: ffi.nullptr,
        destroyFn: null,
        attachFn: null,
        detachFn: null,
        pushInputFn: null,
        getMetricsFn: null,
        disconnectFn: null,
      );
    }
  }

  static ffi.DynamicLibrary? _tryOpenLibrary() {
    final candidates = <String>[];
    if (Platform.isMacOS) {
      candidates.addAll(<String>['libzb_ffi.dylib', 'zb_ffi.framework/zb_ffi']);
    } else if (Platform.isWindows) {
      candidates.add('zb_ffi.dll');
    } else if (Platform.isAndroid || Platform.isLinux) {
      candidates.add('libzb_ffi.so');
    }

    for (final name in candidates) {
      try {
        return ffi.DynamicLibrary.open(name);
      } on ArgumentError {
        continue;
      }
    }
    try {
      final proc = ffi.DynamicLibrary.process();
      proc.lookup<ffi.NativeFunction<_RuntimeCreateNative>>('zb_ffi_runtime_create');
      return proc;
    } on ArgumentError {
      return null;
    }
  }

  final ffi.DynamicLibrary? _lib;
  ffi.Pointer<ZbFfiRuntimeHandle> _runtimeHandle;
  final _RuntimeDestroyDart? _destroyFn;
  final _AttachNativeWindowDart? _attachFn;
  final _DetachNativeWindowDart? _detachFn;
  final _PushInputPacketDart? _pushInputFn;
  final _GetSessionMetricsDart? _getMetricsFn;
  final _DisconnectHostDart? _disconnectFn;
  final _SetPrivacyModeDart? _setPrivacyModeFn;

  final ffi.Pointer<ZbCInputPacket> _reusableInputPtr;
  final ffi.Pointer<ZbCSessionMetrics> _reusableMetricsPtr;
  bool _disposed = false;

  bool get isNativeLoaded => _lib != null && _runtimeHandle != ffi.nullptr && !_disposed;

  /// Dispatches Host Privacy Mode (`0=Off, 1=DisplayOff, 2=Screensaver`) over core UDP `0x04`.
  int setPrivacyMode({
    required int sessionId,
    required int mode,
    required int style,
    required bool blockLocalInput,
  }) {
    final fn = _setPrivacyModeFn;
    if (!isNativeLoaded || fn == null || sessionId == 0) return -1;
    return fn(_runtimeHandle, sessionId, mode, style, blockLocalInput ? 1 : 0);
  }

  /// Raw address of `ZbFfiRuntimeHandle*` passed over MethodChannel to native video hosts.
  int get runtimeHandleAddress => _disposed ? 0 : _runtimeHandle.address;

  int attachNativeWindow(int sessionId, int nativeHandleAddress) {
    if (!isNativeLoaded || _attachFn == null || nativeHandleAddress == 0) {
      return ZbFfiStatus.errInvalidSurface;
    }
    final ptr = ffi.Pointer<ffi.Void>.fromAddress(nativeHandleAddress);
    return _attachFn(_runtimeHandle, sessionId, ptr);
  }

  int detachNativeWindow(int sessionId) {
    if (!isNativeLoaded || _detachFn == null) {
      return ZbFfiStatus.ok;
    }
    return _detachFn(_runtimeHandle, sessionId);
  }

  int pushMouseAbs(int sessionId, int normX, int normY) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.mouseAbs,
      xOrDx: normX.clamp(0, 1000000),
      yOrDy: normY.clamp(0, 1000000),
    );
  }

  int pushMouseRel(int sessionId, int dx, int dy) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.mouseRel,
      xOrDx: dx.clamp(-32768, 32767),
      yOrDy: dy.clamp(-32768, 32767),
    );
  }

  int pushMouseButton(int sessionId, int button, bool pressed) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.mouseButton,
      slotOrButton: button & 0xFF,
      pressed: pressed ? 1 : 0,
    );
  }

  int pushMouseWheel(int sessionId, int deltaX, int deltaY) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.mouseWheel,
      xOrDx: deltaX.clamp(-32768, 32767),
      yOrDy: deltaY.clamp(-32768, 32767),
    );
  }

  int pushKey(int sessionId, int hidScancode, bool pressed, {int modifiers = 0}) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.key,
      pressed: pressed ? 1 : 0,
      modifiers: modifiers & 0xFF,
      codeOrButtons: hidScancode & 0xFF,
    );
  }

  int pushGamepad({
    required int sessionId,
    required int slotIndex,
    required int buttons,
    required int lt,
    required int rt,
    required int lx,
    required int ly,
    required int rx,
    required int ry,
  }) {
    return _pushPacket(
      sessionId: sessionId,
      kind: ZbCInputKind.gamepad,
      slotOrButton: slotIndex.clamp(0, 3),
      xOrDx: lx.clamp(-32768, 32767),
      yOrDy: ly.clamp(-32768, 32767),
      codeOrButtons: buttons & 0xFFFFFFFF,
      lt: lt.clamp(0, 65535),
      rt: rt.clamp(0, 65535),
      rx: rx.clamp(-32768, 32767),
      ry: ry.clamp(-32768, 32767),
    );
  }

  int _pushPacket({
    required int sessionId,
    required int kind,
    int slotOrButton = 0,
    int pressed = 0,
    int modifiers = 0,
    int xOrDx = 0,
    int yOrDy = 0,
    int codeOrButtons = 0,
    int lt = 0,
    int rt = 0,
    int rx = 0,
    int ry = 0,
  }) {
    if (!isNativeLoaded || _pushInputFn == null) {
      return ZbFfiStatus.ok;
    }
    final pkt = _reusableInputPtr.ref;
    pkt.kind = kind;
    pkt.slotOrButton = slotOrButton;
    pkt.pressed = pressed;
    pkt.modifiers = modifiers;
    pkt.xOrDx = xOrDx;
    pkt.yOrDy = yOrDy;
    pkt.codeOrButtons = codeOrButtons;
    pkt.lt = lt;
    pkt.rt = rt;
    pkt.rx = rx;
    pkt.ry = ry;
    return _pushInputFn(_runtimeHandle, sessionId, _reusableInputPtr);
  }

  ZbSessionMetrics? getSessionMetrics(int sessionId) {
    if (!isNativeLoaded || _getMetricsFn == null) {
      return null;
    }
    final status = _getMetricsFn(_runtimeHandle, sessionId, _reusableMetricsPtr);
    if (status != ZbFfiStatus.ok) {
      return null;
    }
    final m = _reusableMetricsPtr.ref;
    return ZbSessionMetrics(
      sessionId: m.sessionId,
      linkBadge: ZbLinkBadge.fromWire(m.linkBadge),
      rttMs: m.rttMs,
      pipelineLatencyMs: m.pipelineLatencyMs,
      fps: m.fps,
      bitrateKbps: m.bitrateKbps,
      packetLossPct: m.packetLossPct,
    );
  }

  int disconnectHost(int sessionId) {
    if (!isNativeLoaded || _disconnectFn == null) {
      return ZbFfiStatus.ok;
    }
    return _disconnectFn(_runtimeHandle, sessionId);
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    if (_runtimeHandle != ffi.nullptr && _destroyFn != null) {
      _destroyFn(_runtimeHandle);
      _runtimeHandle = ffi.nullptr;
    }
    calloc.free(_reusableInputPtr);
    calloc.free(_reusableMetricsPtr);
  }
}

/// Controller for native zero-copy surface attachment and desktop/Android platform controls
/// over `MethodChannel('com.zerobound/native_surface')`.
class NativeSurfaceChannel {
  NativeSurfaceChannel({
    VoidCallback? onFocusLostReleaseKeys,
    VoidCallback? onWindowClosing,
    void Function(String text, bool handledNatively)? onImeCommitText,
    void Function(String key, int hidCode, int repeat, bool handledNatively)? onImeSpecialKey,
    void Function(String reason)? onNativeIdrRequested,
    void Function(String state, int width, int height, bool valid)? onSurfaceLifecycleChanged,
  })  : _onFocusLostReleaseKeys = onFocusLostReleaseKeys,
        _onWindowClosing = onWindowClosing,
        _onImeCommitText = onImeCommitText,
        _onImeSpecialKey = onImeSpecialKey,
        _onNativeIdrRequested = onNativeIdrRequested,
        _onSurfaceLifecycleChanged = onSurfaceLifecycleChanged {
    _surfaceChannel.setMethodCallHandler(_handleIncomingCall);
  }

  static const MethodChannel _surfaceChannel =
      MethodChannel('com.zerobound/native_surface');
  static const MethodChannel _androidPeripheralsChannel =
      MethodChannel('com.zerobound/android_peripherals');
  static const MethodChannel _androidVideoChannel =
      MethodChannel('com.zerobound/android_video');

  final VoidCallback? _onFocusLostReleaseKeys;
  final VoidCallback? _onWindowClosing;
  void Function(String text, bool handledNatively)? _onImeCommitText;
  void Function(String key, int hidCode, int repeat, bool handledNatively)? _onImeSpecialKey;
  void Function(String reason)? _onNativeIdrRequested;
  void Function(String state, int width, int height, bool valid)? _onSurfaceLifecycleChanged;

  /// Registers or clears Android native IME commit/special-key callbacks.
  void setImeCallback({
    void Function(String text, bool handledNatively)? onCommitText,
    void Function(String key, int hidCode, int repeat, bool handledNatively)? onSpecialKey,
  }) {
    _onImeCommitText = onCommitText;
    _onImeSpecialKey = onSpecialKey;
  }

  /// Registers or clears callback invoked when Android native video/surface requests an IDR.
  void setSurfaceIdrCallback(void Function(String reason)? onIdrRequested) {
    _onNativeIdrRequested = onIdrRequested;
  }

  /// Registers or clears callback invoked on Android `SurfaceView` lifecycle transitions
  /// (`"created"`, `"changed"`, `"destroyed"`, `"resumed"`).
  void setSurfaceLifecycleCallback(
    void Function(String state, int width, int height, bool valid)? onLifecycleChanged,
  ) {
    _onSurfaceLifecycleChanged = onLifecycleChanged;
  }

  Future<dynamic> _handleIncomingCall(MethodCall call) async {
    switch (call.method) {
      case 'onFocusLostReleaseKeys':
        _onFocusLostReleaseKeys?.call();
        return null;
      case 'onWindowClosing':
        _onWindowClosing?.call();
        return null;
      case 'onImeCommitText':
        final commitArgs = call.arguments;
        if (commitArgs is Map<Object?, Object?>) {
          final text = (commitArgs['text'] as String?) ?? '';
          final handledNatively = (commitArgs['handledNatively'] as bool?) ?? false;
          if (text.isNotEmpty) {
            _onImeCommitText?.call(text, handledNatively);
          }
        }
        return null;
      case 'onImeSpecialKey':
        final specialArgs = call.arguments;
        if (specialArgs is Map<Object?, Object?>) {
          final key = (specialArgs['key'] as String?) ?? '';
          final hid = (specialArgs['hid'] as num?)?.toInt() ?? 0;
          final repeat = ((specialArgs['repeat'] as num?)?.toInt() ?? 1).clamp(1, 16);
          final handledNatively = (specialArgs['handledNatively'] as bool?) ?? false;
          if (key.isNotEmpty && hid > 0) {
            _onImeSpecialKey?.call(key, hid, repeat, handledNatively);
          }
        }
        return null;
      case 'onNativeIdrRequested':
        final idrArgs = call.arguments;
        if (idrArgs is Map<Object?, Object?>) {
          final reason = (idrArgs['reason'] as String?) ?? 'native';
          _onNativeIdrRequested?.call(reason);
        } else {
          _onNativeIdrRequested?.call('native');
        }
        return null;
      case 'onSurfaceLifecycleChanged':
        final surfaceArgs = call.arguments;
        if (surfaceArgs is Map<Object?, Object?>) {
          final state = (surfaceArgs['state'] as String?) ?? '';
          final width = (surfaceArgs['width'] as num?)?.toInt() ?? 0;
          final height = (surfaceArgs['height'] as num?)?.toInt() ?? 0;
          final valid = (surfaceArgs['valid'] as bool?) ?? false;
          _onSurfaceLifecycleChanged?.call(state, width, height, valid);
        }
        return null;
      default:
        return null;
    }
  }

  Future<int> getNativeSurfaceHandle() async {
    try {
      final result = await _surfaceChannel.invokeMethod<int>('getNativeSurfaceHandle');
      return result ?? 0;
    } on MissingPluginException {
      return 0;
    }
  }

  Future<int> attachNativeSurface({
    required int runtimeAddr,
    required int sessionId,
    double targetFps = 60.0,
  }) async {
    try {
      final result = await _surfaceChannel.invokeMethod<int>(
        'attachNativeSurface',
        <String, Object>{
          'runtimeAddr': runtimeAddr,
          'sessionId': sessionId,
          'targetFps': targetFps,
        },
      );
      return result ?? ZbFfiStatus.ok;
    } on MissingPluginException {
      return ZbFfiStatus.ok;
    }
  }

  Future<int> detachNativeSurface() async {
    try {
      final result = await _surfaceChannel.invokeMethod<int>('detachNativeSurface');
      return result ?? ZbFfiStatus.ok;
    } on MissingPluginException {
      return ZbFfiStatus.ok;
    }
  }

  Future<void> setStreamActive(bool active) async {
    try {
      await _surfaceChannel.invokeMethod<void>(
        'setStreamActive',
        <String, Object>{'active': active},
      );
    } on MissingPluginException {
      return;
    }
  }

  Future<void> resizeSurface() async {
    try {
      await _surfaceChannel.invokeMethod<void>('resizeSurface');
    } on MissingPluginException {
      return;
    }
  }

  Future<void> setRelativePointerLock(bool enabled) async {
    try {
      await _surfaceChannel.invokeMethod<void>(
        'setRelativePointerLock',
        <String, Object>{'enabled': enabled},
      );
    } on MissingPluginException {
      return;
    }
  }

  Future<void> requestImmediateExit({int exitDeadlineMs = 1000}) async {
    try {
      await _surfaceChannel.invokeMethod<void>(
        'requestImmediateExit',
        <String, Object>{'exitDeadlineMs': exitDeadlineMs.clamp(100, 1000)},
      );
    } on MissingPluginException {
      return;
    }
  }

  Future<void> triggerAndroidRumble({
    required int largeMotor,
    required int smallMotor,
    int deviceId = -1,
  }) async {
    if (!Platform.isAndroid) return;
    try {
      await _androidPeripheralsChannel.invokeMethod<void>(
        'triggerRumble',
        <String, Object>{
          'largeMotor': largeMotor.clamp(0, 65535),
          'smallMotor': smallMotor.clamp(0, 65535),
          'deviceId': deviceId,
        },
      );
    } on MissingPluginException {
      return;
    }
  }

  Future<void> setAndroidGyroAim({
    required bool enabled,
    double sensitivityYaw = 18.0,
    double sensitivityPitch = 14.0,
  }) async {
    if (!Platform.isAndroid) return;
    try {
      await _androidPeripheralsChannel.invokeMethod<void>(
        'setGyroAim',
        <String, Object>{
          'enabled': enabled,
          'sensitivityYaw': sensitivityYaw,
          'sensitivityPitch': sensitivityPitch,
        },
      );
    } on MissingPluginException {
      return;
    }
  }

  /// Shows the Android native IME proxy (`EditText` + `InputConnectionWrapper`) so Chinese /
  /// CJK / emoji composition works natively without Flutter composing-text glitches.
  /// When [directSend] is true, committed text is also forwarded directly inside `MainActivity`.
  Future<bool> showNativeIme({bool directSend = false}) async {
    if (!Platform.isAndroid) return false;
    try {
      final ok = await _surfaceChannel.invokeMethod<bool>(
        'showNativeIme',
        <String, Object>{'directSend': directSend},
      );
      return ok ?? false;
    } on MissingPluginException {
      return false;
    }
  }

  /// Hides the Android native IME proxy and dismisses the soft keyboard.
  Future<void> hideNativeIme() async {
    if (!Platform.isAndroid) return;
    try {
      await _surfaceChannel.invokeMethod<void>('hideNativeIme');
    } on MissingPluginException {
      return;
    }
  }

  /// Triggers an immediate IDR refresh on Android native video/surface pipeline.
  Future<void> requestSurfaceIdr() async {
    if (!Platform.isAndroid) return;
    try {
      await _surfaceChannel.invokeMethod<void>('requestSurfaceIdr');
    } on MissingPluginException {
      return;
    }
  }

  /// Sends a committed Unicode string (Chinese, full-width punctuation, emoji, ASCII) directly
  /// over the active Android native live video connection (`com.zerobound/android_video`).
  Future<void> sendAndroidLiveUnicodeText(String text) async {
    if (!Platform.isAndroid || text.isEmpty) return;
    try {
      await _androidVideoChannel.invokeMethod<void>(
        'sendUnicodeText',
        <String, Object>{'text': text},
      );
    } on MissingPluginException {
      return;
    }
  }

  /// Configures macOS/desktop Metal/VRR low-latency presentation (`144Hz / 240Hz`).
  Future<void> configureHighRefresh({
    required int targetFps,
    required bool vrrLowLatency,
  }) async {
    try {
      await _surfaceChannel.invokeMethod<void>(
        'configureHighRefresh',
        <String, Object>{
          'targetFps': targetFps.clamp(15, 240),
          'vrrLowLatency': vrrLowLatency,
        },
      );
    } on MissingPluginException {
      return;
    }
  }

  /// Opens the native OS image picker (`NSOpenPanel` on macOS) to choose a custom privacy screensaver.
  Future<String?> pickPrivacyImage() async {
    try {
      final path = await _surfaceChannel.invokeMethod<String>('pickPrivacyImage');
      if (path == null || path.trim().isEmpty) return null;
      return path.trim();
    } on MissingPluginException {
      return null;
    }
  }

  /// Requests an immediate IDR keyframe over `com.zerobound/android_video`.
  Future<void> requestAndroidLiveIdr() async {
    if (!Platform.isAndroid) return;
    try {
      await _androidVideoChannel.invokeMethod<void>('requestIdr');
    } on MissingPluginException {
      return;
    }
  }

  void dispose() {
    _onImeCommitText = null;
    _onImeSpecialKey = null;
    _onNativeIdrRequested = null;
    _onSurfaceLifecycleChanged = null;
    _surfaceChannel.setMethodCallHandler(null);
  }
}
