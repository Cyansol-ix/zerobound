import 'dart:async';
import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io' show BytesBuilder, File, Platform, Socket, SocketOption, WebSocket;
import 'dart:isolate';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';
import 'package:path/path.dart' as p;

import 'ffi_bridge.dart';

typedef _ZbP2pIdentityNative = ffi.Pointer<Utf8> Function();
typedef _ZbP2pIdentityDart = ffi.Pointer<Utf8> Function();

typedef _ZbP2pPrepareNative = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8> stunCsv);
typedef _ZbP2pPrepareDart = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8> stunCsv);

typedef _ZbP2pStartNative = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8> configJson);
typedef _ZbP2pStartDart = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8> configJson);

typedef _ZbP2pPollNative = ffi.Pointer<Utf8> Function(ffi.Uint64 sessionHandle);
typedef _ZbP2pPollDart = ffi.Pointer<Utf8> Function(int sessionHandle);

typedef _ZbP2pStopNative = ffi.Void Function(ffi.Uint64 sessionHandle);
typedef _ZbP2pStopDart = void Function(int sessionHandle);

typedef _ZbP2pFreeNative = ffi.Void Function(ffi.Pointer<Utf8> ptr);
typedef _ZbP2pFreeDart = void Function(ffi.Pointer<Utf8> ptr);

/// Stable cryptographic identity exported by Rust `zb-net` (`LocalDeviceKeypair`).
class P2pIdentity {
  const P2pIdentity({
    required this.deviceId,
    required this.ed25519PubHex,
    required this.x25519PubHex,
  });

  final String deviceId;
  final String ed25519PubHex;
  final String x25519PubHex;
}

/// Prepared warm UDP socket + dual-STUN NAT classification + candidates.
class P2pPreparedSocket {
  const P2pPreparedSocket({
    required this.handle,
    required this.localPort,
    required this.natType,
    required this.natPortDelta,
    required this.candidates,
  });

  final int handle;
  final int localPort;
  final String natType;
  final int natPortDelta;
  final List<Map<String, Object>> candidates;
}

/// Immediately returned handles/ports when starting an async P2P punch + Noise_IK tunnel.
class P2pStartedSession {
  const P2pStartedSession({
    required this.sessionHandle,
    required this.localTunnelPort,
    required this.relayBridgePort,
  });

  final int sessionHandle;
  final int localTunnelPort;
  final int relayBridgePort;
}

/// Live status snapshot polled from Rust `zb_p2p_poll_status_json`.
class P2pPollStatus {
  const P2pPollStatus({
    required this.ok,
    required this.state,
    required this.linkBadge,
    required this.rttMs,
    required this.peerAddr,
    required this.localTunnelPort,
    required this.relayBridgePort,
    required this.needRelay,
    required this.upgradedToP2p,
    required this.error,
  });

  final bool ok;
  final String state;
  final ZbLinkBadge linkBadge;
  final double rttMs;
  final String peerAddr;
  final int localTunnelPort;
  final int relayBridgePort;
  final bool needRelay;
  final bool upgradedToP2p;
  final String error;
}

/// Native FFI bindings to `zb_p2p_*` in `libzb_ffi.dylib` / `zb_ffi.dll`.
class P2pFfi {
  P2pFfi._();

  static ffi.DynamicLibrary? _lib;
  static bool _loadAttempted = false;

  static _ZbP2pIdentityDart? _identityFn;
  static _ZbP2pPrepareDart? _prepareFn;
  static _ZbP2pStartDart? _startFn;
  static _ZbP2pPollDart? _pollFn;
  static _ZbP2pStopDart? _stopFn;
  static _ZbP2pFreeDart? _freeFn;

  static bool ensureLoaded() {
    if (_lib != null) return true;
    if (_loadAttempted) return false;
    _loadAttempted = true;

    final candidates = <String>[];
    final exeDir = p.dirname(Platform.resolvedExecutable);
    if (Platform.isMacOS) {
      candidates.addAll(<String>[
        p.normalize(p.join(exeDir, '..', 'Frameworks', 'libzb_ffi.dylib')),
        p.join(exeDir, 'libzb_ffi.dylib'),
        'libzb_ffi.dylib',
      ]);
    } else if (Platform.isWindows) {
      candidates.addAll(<String>[
        p.join(exeDir, 'zb_ffi.dll'),
        'zb_ffi.dll',
      ]);
    } else if (Platform.isLinux || Platform.isAndroid) {
      candidates.addAll(<String>[
        p.join(exeDir, 'libzb_ffi.so'),
        'libzb_ffi.so',
      ]);
    }

    for (final path in candidates) {
      if (path.contains(Platform.pathSeparator) && !File(path).existsSync()) {
        continue;
      }
      try {
        final lib = ffi.DynamicLibrary.open(path);
        _identityFn = lib.lookupFunction<_ZbP2pIdentityNative, _ZbP2pIdentityDart>(
          'zb_p2p_identity_json',
        );
        _prepareFn = lib.lookupFunction<_ZbP2pPrepareNative, _ZbP2pPrepareDart>(
          'zb_p2p_prepare_json',
        );
        _startFn = lib.lookupFunction<_ZbP2pStartNative, _ZbP2pStartDart>(
          'zb_p2p_start_session_json',
        );
        _pollFn = lib.lookupFunction<_ZbP2pPollNative, _ZbP2pPollDart>(
          'zb_p2p_poll_status_json',
        );
        _stopFn = lib.lookupFunction<_ZbP2pStopNative, _ZbP2pStopDart>(
          'zb_p2p_stop_session',
        );
        _freeFn = lib.lookupFunction<_ZbP2pFreeNative, _ZbP2pFreeDart>(
          'zb_p2p_free_string',
        );
        _lib = lib;
        return true;
      } on Object {
        // Try next candidate path.
      }
    }
    return false;
  }

  static String? _takeCString(ffi.Pointer<Utf8> ptr) {
    if (ptr == ffi.nullptr) return null;
    try {
      return ptr.toDartString();
    } finally {
      _freeFn?.call(ptr);
    }
  }

  static P2pIdentity? getIdentity() {
    if (!ensureLoaded() || _identityFn == null) return null;
    final raw = _takeCString(_identityFn!());
    if (raw == null) return null;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?>) return null;
      final deviceId = decoded['deviceId'];
      final ed = decoded['ed25519PubHex'];
      final x = decoded['x25519PubHex'];
      if (deviceId is String && ed is String && x is String) {
        return P2pIdentity(
          deviceId: deviceId,
          ed25519PubHex: ed,
          x25519PubHex: x,
        );
      }
    } on Object {
      // Ignore malformed JSON.
    }
    return null;
  }

  /// Synchronous FFI STUN + IPv6 candidate gatherer (run via `prepareSocketAsync` on UI thread).
  static String? _prepareSocketRawSync(String stunCsv) {
    if (!ensureLoaded() || _prepareFn == null) return null;
    final cStr = stunCsv.toNativeUtf8();
    try {
      return _takeCString(_prepareFn!(cStr));
    } finally {
      malloc.free(cStr);
    }
  }

  /// Runs dual-STUN + IPv6 probing in a background worker isolate so Flutter stays 60-120fps smooth.
  /// Because Rust's `P2pRegistry` is process-global static memory, the returned `handle` remains
  /// immediately usable from the main isolate's `startSession`.
  static Future<P2pPreparedSocket?> prepareSocketAsync(String stunCsv) async {
    final raw = await Isolate.run<String?>(() => _prepareSocketRawSync(stunCsv));
    if (raw == null) return null;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?> || decoded['ok'] != true) return null;
      final rawCands = decoded['candidates'];
      final cands = <Map<String, Object>>[];
      if (rawCands is List<Object?>) {
        for (final item in rawCands) {
          if (item is Map<String, Object?>) {
            final kind = item['kind'];
            final addr = item['addr'];
            final priority = item['priority'];
            if (kind is String && addr is String) {
              cands.add(<String, Object>{
                'kind': kind,
                'addr': addr,
                'priority': priority is num ? priority.toInt() : 100,
              });
            }
          }
        }
      }
      return P2pPreparedSocket(
        handle: (decoded['handle'] as num?)?.toInt() ?? 0,
        localPort: (decoded['localPort'] as num?)?.toInt() ?? 0,
        natType: (decoded['natType'] as String?) ?? 'unknown',
        natPortDelta: (decoded['natPortDelta'] as num?)?.toInt() ?? 0,
        candidates: cands,
      );
    } on Object {
      return null;
    }
  }

  static P2pStartedSession? startSession(Map<String, Object?> config) {
    if (!ensureLoaded() || _startFn == null) return null;
    final cStr = jsonEncode(config).toNativeUtf8();
    try {
      final raw = _takeCString(_startFn!(cStr));
      if (raw == null) return null;
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?> || decoded['ok'] != true) return null;
      return P2pStartedSession(
        sessionHandle: (decoded['sessionHandle'] as num?)?.toInt() ?? 0,
        localTunnelPort: (decoded['localTunnelPort'] as num?)?.toInt() ?? 0,
        relayBridgePort: (decoded['relayBridgePort'] as num?)?.toInt() ?? 0,
      );
    } on Object {
      return null;
    } finally {
      malloc.free(cStr);
    }
  }

  static P2pPollStatus pollStatus(int sessionHandle) {
    if (!ensureLoaded() || _pollFn == null || sessionHandle == 0) {
      return const P2pPollStatus(
        ok: false,
        state: 'closed',
        linkBadge: ZbLinkBadge.relayFallback,
        rttMs: 0,
        peerAddr: '',
        localTunnelPort: 0,
        relayBridgePort: 0,
        needRelay: false,
        upgradedToP2p: false,
        error: 'ffi_unavailable',
      );
    }
    final raw = _takeCString(_pollFn!(sessionHandle));
    if (raw == null) {
      return const P2pPollStatus(
        ok: false,
        state: 'closed',
        linkBadge: ZbLinkBadge.relayFallback,
        rttMs: 0,
        peerAddr: '',
        localTunnelPort: 0,
        relayBridgePort: 0,
        needRelay: false,
        upgradedToP2p: false,
        error: 'null_status',
      );
    }
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! Map<String, Object?>) {
        throw const FormatException('not_map');
      }
      return P2pPollStatus(
        ok: decoded['ok'] == true,
        state: (decoded['state'] as String?) ?? 'closed',
        linkBadge: ZbLinkBadge.fromWire((decoded['linkBadge'] as num?)?.toInt() ?? 2),
        rttMs: (decoded['rttMs'] as num?)?.toDouble() ?? 0.0,
        peerAddr: (decoded['peerAddr'] as String?) ?? '',
        localTunnelPort: (decoded['localTunnelPort'] as num?)?.toInt() ?? 0,
        relayBridgePort: (decoded['relayBridgePort'] as num?)?.toInt() ?? 0,
        needRelay: decoded['needRelay'] == true,
        upgradedToP2p: decoded['upgradedToP2p'] == true,
        error: (decoded['error'] as String?) ?? '',
      );
    } on Object {
      return const P2pPollStatus(
        ok: false,
        state: 'closed',
        linkBadge: ZbLinkBadge.relayFallback,
        rttMs: 0,
        peerAddr: '',
        localTunnelPort: 0,
        relayBridgePort: 0,
        needRelay: false,
        upgradedToP2p: false,
        error: 'parse_error',
      );
    }
  }

  static void stopSession(int sessionHandle) {
    if (sessionHandle == 0 || !ensureLoaded() || _stopFn == null) return;
    _stopFn!(sessionHandle);
  }
}

/// Tier 5 E2E-encrypted WebSocket blind relay pipe bridging Rust's local loopback
/// `relayBridgePort` (`[u16 BE len][raw AEAD ciphertext]`) to Cloudflare Durable Object `/relay`.
///
/// Strictly forwards untouched ciphertext bytes; never sees plaintext or session keys.
class RelayWebSocketBridge {
  RelayWebSocketBridge._(this._ws, this._tcp);

  final WebSocket _ws;
  final Socket _tcp;
  StreamSubscription<Object?>? _wsSub;
  StreamSubscription<Uint8List>? _tcpSub;
  bool _closed = false;

  static Future<RelayWebSocketBridge?> connect({
    required String wsRelayUrl,
    required int localRelayBridgePort,
  }) async {
    WebSocket? ws;
    Socket? tcp;
    try {
      ws = await WebSocket.connect(wsRelayUrl).timeout(const Duration(seconds: 6));
      tcp = await Socket.connect('127.0.0.1', localRelayBridgePort)
          .timeout(const Duration(seconds: 4));
      tcp.setOption(SocketOption.tcpNoDelay, true);
      final bridge = RelayWebSocketBridge._(ws, tcp);
      bridge._startPump();
      return bridge;
    } on Object {
      try {
        await ws?.close();
      } on Object {
        // Ignore cleanup failure.
      }
      tcp?.destroy();
      return null;
    }
  }

  void _startPump() {
    final pending = BytesBuilder(copy: false);

    // Local Rust AEAD ciphertext -> Cloudflare DO `/relay` binary WS frame
    _tcpSub = _tcp.listen(
      (Uint8List chunk) {
        if (_closed) return;
        pending.add(chunk);
        final buf = pending.takeBytes();
        var off = 0;
        while (buf.length - off >= 2) {
          final frameLen = (buf[off] << 8) | buf[off + 1];
          if (buf.length - off - 2 < frameLen) break;
          final payload = Uint8List.sublistView(buf, off + 2, off + 2 + frameLen);
          try {
            _ws.add(payload);
          } on Object {
            unawaited(close());
            return;
          }
          off += 2 + frameLen;
        }
        if (off < buf.length) {
          pending.add(Uint8List.sublistView(buf, off));
        }
      },
      onDone: () => unawaited(close()),
      onError: (Object _) => unawaited(close()),
    );

    // Cloudflare DO `/relay` binary WS frame -> Local Rust AEAD ciphertext
    _wsSub = _ws.listen(
      (Object? event) {
        if (_closed) return;
        if (event is List<int>) {
          final len = event.length;
          if (len > 0 && len <= 65535) {
            final framed = Uint8List(2 + len);
            framed[0] = (len >> 8) & 0xFF;
            framed[1] = len & 0xFF;
            framed.setRange(2, 2 + len, event);
            try {
              _tcp.add(framed);
            } on Object {
              unawaited(close());
            }
          }
        }
      },
      onDone: () => unawaited(close()),
      onError: (Object _) => unawaited(close()),
    );
  }

  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    await _wsSub?.cancel();
    await _tcpSub?.cancel();
    _tcp.destroy();
    try {
      await _ws.close();
    } on Object {
      // Ignore already closed socket.
    }
  }
}
