import 'dart:async';
import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';

/// Wire constants byte-for-byte identical to `crates/zb-proto/src/contract.rs` and
/// `crates/zb-ffi/src/imp/ipc_client.rs`.
abstract final class ZbIpcConstants {
  static const int magic = 0x5A42;
  static const int version = 0x01;
  static const int headerBytes = 16;
  static const int maxPayloadBytes = 1024 * 1024; // 1 MiB
  static const int pingPayloadBytes = 8;
  static const int hostConfigBytes = 8;
  static const int sessionDecisionBytes = 8;
  static const int uiDetachBytes = 8;
  static const int telemetrySnapshotBytes = 32;
  static const int maxPinBytes = 64;
  static const int flagAck = 0x01;
  static const int defaultUiDetachDeadlineMs = 1000;
  static const String winIpcPipeName = r'\\.\pipe\zerobound-ipc-v1';
  static const String macIpcSockPrefix = 'zb-agent';
}

/// IPC message opcodes matching `crates/zb-proto/src/contract.rs::IpcMsgType`.
enum IpcMsgType {
  ping(0x0001),
  getStatusReq(0x0002),
  statusSnapshot(0x0003),
  startHostCtrl(0x0010),
  sessionRequest(0x0011),
  sessionDecision(0x0012),
  uiDetach(0x0020),
  metricsPush(0x0030),
  secureDesktopEvt(0x0101);

  const IpcMsgType(this.code);
  final int code;

  static IpcMsgType? fromCode(int value) {
    for (final t in values) {
      if (t.code == value) return t;
    }
    return null;
  }
}

/// Exception thrown on IPC framing, protocol validation, or transport failure.
class ZbIpcException implements Exception {
  const ZbIpcException(this.message);
  final String message;

  @override
  String toString() => 'ZbIpcException: $message';
}

/// Fixed 16-byte little-endian `ZbIpcHeader` matching `crates/zb-proto/src/contract.rs`.
class ZbIpcHeader {
  const ZbIpcHeader({
    required this.magic,
    required this.version,
    required this.flags,
    required this.msgType,
    required this.reserved,
    required this.seqId,
    required this.payloadLen,
  });

  factory ZbIpcHeader.create({
    required IpcMsgType msgType,
    required int seqId,
    required int payloadLen,
    int flags = 0,
  }) {
    return ZbIpcHeader(
      magic: ZbIpcConstants.magic,
      version: ZbIpcConstants.version,
      flags: flags & 0xFF,
      msgType: msgType.code,
      reserved: 0,
      seqId: seqId & 0xFFFFFFFF,
      payloadLen: payloadLen,
    );
  }

  factory ZbIpcHeader.decode(Uint8List bytes) {
    if (bytes.length < ZbIpcConstants.headerBytes) {
      throw ZbIpcException(
        'header buffer too small: ${bytes.length} < ${ZbIpcConstants.headerBytes}',
      );
    }
    final bd = ByteData.sublistView(bytes, 0, ZbIpcConstants.headerBytes);
    final hdr = ZbIpcHeader(
      magic: bd.getUint16(0, Endian.little),
      version: bd.getUint8(2),
      flags: bd.getUint8(3),
      msgType: bd.getUint16(4, Endian.little),
      reserved: bd.getUint16(6, Endian.little),
      seqId: bd.getUint32(8, Endian.little),
      payloadLen: bd.getUint32(12, Endian.little),
    );
    hdr.validate();
    return hdr;
  }

  final int magic;
  final int version;
  final int flags;
  final int msgType;
  final int reserved;
  final int seqId;
  final int payloadLen;

  void validate() {
    if (magic != ZbIpcConstants.magic) {
      throw ZbIpcException('invalid IPC magic: 0x${magic.toRadixString(16)}');
    }
    if (version != ZbIpcConstants.version) {
      throw ZbIpcException('unsupported IPC version: $version');
    }
    if (payloadLen < 0 || payloadLen > ZbIpcConstants.maxPayloadBytes) {
      throw ZbIpcException(
        'payload_len $payloadLen exceeds max ${ZbIpcConstants.maxPayloadBytes}',
      );
    }
  }

  Uint8List encode() {
    validate();
    final out = Uint8List(ZbIpcConstants.headerBytes);
    final bd = ByteData.sublistView(out);
    bd.setUint16(0, magic, Endian.little);
    bd.setUint8(2, version);
    bd.setUint8(3, flags);
    bd.setUint16(4, msgType, Endian.little);
    bd.setUint16(6, reserved, Endian.little);
    bd.setUint32(8, seqId, Endian.little);
    bd.setUint32(12, payloadLen, Endian.little);
    return out;
  }
}

/// Binary `StatusSnapshot` (`0x0003`) payload aligned with `crates/zb-ffi/src/imp/ipc_client.rs`.
class DaemonStatusSnapshot {
  const DaemonStatusSnapshot({
    required this.deviceId,
    required this.deviceCode9,
    required this.currentPin,
    required this.activeSessions,
    required this.lanOnlyOffline,
    required this.signalConnected,
  });

  final Uint8List deviceId;
  final int? deviceCode9;
  final String currentPin;
  final int activeSessions;
  final bool lanOnlyOffline;
  final bool signalConnected;

  String get formattedDeviceCode {
    final code = deviceCode9;
    if (code == null || code < 100000000 || code > 999999999) {
      return '--- --- ---';
    }
    final raw = code.toString().padLeft(9, '0');
    return '${raw.substring(0, 3)} ${raw.substring(3, 6)} ${raw.substring(6, 9)}';
  }

  Uint8List encode() {
    if (deviceId.length != 16) {
      throw const ZbIpcException('deviceId must be exactly 16 bytes');
    }
    final pinBytes = utf8.encode(currentPin);
    if (pinBytes.length > ZbIpcConstants.maxPinBytes) {
      throw ZbIpcException(
        'PIN length ${pinBytes.length} exceeds ${ZbIpcConstants.maxPinBytes}',
      );
    }
    final total = 16 + 1 + 4 + 4 + 1 + 2 + pinBytes.length;
    final out = Uint8List(total);
    final bd = ByteData.sublistView(out);
    out.setRange(0, 16, deviceId);
    if (deviceCode9 != null) {
      bd.setUint8(16, 1);
      bd.setUint32(17, deviceCode9!, Endian.little);
    } else {
      bd.setUint8(16, 0);
      bd.setUint32(17, 0, Endian.little);
    }
    bd.setUint32(21, activeSessions, Endian.little);
    var flags = 0;
    if (lanOnlyOffline) flags |= 0x01;
    if (signalConnected) flags |= 0x02;
    bd.setUint8(25, flags);
    bd.setUint16(26, pinBytes.length, Endian.little);
    out.setRange(28, 28 + pinBytes.length, pinBytes);
    return out;
  }

  factory DaemonStatusSnapshot.decode(Uint8List payload) {
    if (payload.length < 28) {
      throw ZbIpcException('StatusSnapshot payload too small: ${payload.length} < 28');
    }
    final bd = ByteData.sublistView(payload);
    final deviceId = Uint8List.fromList(payload.sublist(0, 16));
    final hasCode = bd.getUint8(16);
    final rawCode = bd.getUint32(17, Endian.little);
    final activeSessions = bd.getUint32(21, Endian.little);
    final flags = bd.getUint8(25);
    final pinLen = bd.getUint16(26, Endian.little);
    if (pinLen > ZbIpcConstants.maxPinBytes) {
      throw ZbIpcException('StatusSnapshot PIN exceeds max: $pinLen');
    }
    if (payload.length < 28 + pinLen) {
      throw ZbIpcException(
        'StatusSnapshot truncated: ${payload.length} < ${28 + pinLen}',
      );
    }
    final currentPin = utf8.decode(payload.sublist(28, 28 + pinLen));
    return DaemonStatusSnapshot(
      deviceId: deviceId,
      deviceCode9: hasCode != 0 ? rawCode : null,
      currentPin: currentPin,
      activeSessions: activeSessions,
      lanOnlyOffline: (flags & 0x01) != 0,
      signalConnected: (flags & 0x02) != 0,
    );
  }
}

/// 8-byte little-endian `StartHostCtrl` (`0x0010`) payload.
class DaemonHostConfig {
  const DaemonHostConfig({
    this.listenPort = 47990,
    this.maxBitrateKbps = 50000,
    this.allowUnattended = false,
    this.lanOnlyOffline = false,
  });

  final int listenPort;
  final int maxBitrateKbps;
  final bool allowUnattended;
  final bool lanOnlyOffline;

  Uint8List encode() {
    final out = Uint8List(ZbIpcConstants.hostConfigBytes);
    final bd = ByteData.sublistView(out);
    bd.setUint16(0, listenPort, Endian.little);
    bd.setUint32(2, maxBitrateKbps, Endian.little);
    var flags = 0;
    if (allowUnattended) flags |= 0x01;
    if (lanOnlyOffline) flags |= 0x02;
    bd.setUint8(6, flags);
    bd.setUint8(7, 0);
    return out;
  }

  factory DaemonHostConfig.decode(Uint8List payload) {
    if (payload.length < ZbIpcConstants.hostConfigBytes) {
      throw const ZbIpcException('DaemonHostConfig payload < 8 bytes');
    }
    final bd = ByteData.sublistView(payload);
    final flags = bd.getUint8(6);
    return DaemonHostConfig(
      listenPort: bd.getUint16(0, Endian.little),
      maxBitrateKbps: bd.getUint32(2, Endian.little),
      allowUnattended: (flags & 0x01) != 0,
      lanOnlyOffline: (flags & 0x02) != 0,
    );
  }
}

/// 8-byte little-endian `SessionDecision` (`0x0012`) request payload.
class SessionDecisionPayload {
  const SessionDecisionPayload({
    required this.sessionId,
    required this.accepted,
    required this.enablePrivacyScreen,
  });

  final int sessionId;
  final bool accepted;
  final bool enablePrivacyScreen;

  Uint8List encode() {
    final out = Uint8List(ZbIpcConstants.sessionDecisionBytes);
    final bd = ByteData.sublistView(out);
    bd.setUint32(0, sessionId, Endian.little);
    bd.setUint8(4, accepted ? 1 : 0);
    bd.setUint8(5, enablePrivacyScreen ? 1 : 0);
    bd.setUint16(6, 0, Endian.little);
    return out;
  }
}

/// 8-byte little-endian `SessionDecision` ACK payload.
class SessionDecisionAck {
  const SessionDecisionAck({
    required this.sessionId,
    required this.activeSessions,
  });

  final int sessionId;
  final int activeSessions;

  factory SessionDecisionAck.decode(Uint8List payload) {
    if (payload.length < ZbIpcConstants.sessionDecisionBytes) {
      throw const ZbIpcException('SessionDecisionAck payload < 8 bytes');
    }
    final bd = ByteData.sublistView(payload);
    return SessionDecisionAck(
      sessionId: bd.getUint32(0, Endian.little),
      activeSessions: bd.getUint32(4, Endian.little),
    );
  }
}

/// 8-byte little-endian `UiDetach` (`0x0020`) request payload.
class UiDetachPayload {
  const UiDetachPayload({
    required this.uiPid,
    required this.exitDeadlineMs,
  });

  final int uiPid;
  final int exitDeadlineMs;

  Uint8List encode() {
    final out = Uint8List(ZbIpcConstants.uiDetachBytes);
    final bd = ByteData.sublistView(out);
    bd.setUint32(0, uiPid, Endian.little);
    bd.setUint32(4, exitDeadlineMs.clamp(100, ZbIpcConstants.defaultUiDetachDeadlineMs), Endian.little);
    return out;
  }
}

/// 8-byte little-endian `UiDetach` ACK payload.
class UiDetachAck {
  const UiDetachAck({
    required this.effectiveDeadlineMs,
    required this.activeSessions,
  });

  final int effectiveDeadlineMs;
  final int activeSessions;

  factory UiDetachAck.decode(Uint8List payload) {
    if (payload.length < ZbIpcConstants.uiDetachBytes) {
      throw const ZbIpcException('UiDetachAck payload < 8 bytes');
    }
    final bd = ByteData.sublistView(payload);
    return UiDetachAck(
      effectiveDeadlineMs: bd.getUint32(0, Endian.little),
      activeSessions: bd.getUint32(4, Endian.little),
    );
  }
}

/// 32-byte little-endian `MetricsPush` (`0x0030`) payload.
class DaemonTelemetrySnapshot {
  const DaemonTelemetrySnapshot({
    required this.rttUs,
    required this.encodeUs,
    required this.decodeUs,
    required this.bitrateKbps,
    required this.fpsX10,
    required this.lossPermille,
    required this.pathTier,
    required this.idle0Fps,
    required this.privacyActive,
    required this.timestampUs,
    this.reserved0 = 0,
  });

  final int rttUs;
  final int encodeUs;
  final int decodeUs;
  final int bitrateKbps;
  final int fpsX10;
  final int lossPermille;
  final int pathTier;
  final int idle0Fps;
  final int privacyActive;
  final int reserved0;
  final int timestampUs;

  Uint8List encode() {
    final out = Uint8List(ZbIpcConstants.telemetrySnapshotBytes);
    final bd = ByteData.sublistView(out);
    bd.setUint32(0, rttUs, Endian.little);
    bd.setUint32(4, encodeUs, Endian.little);
    bd.setUint32(8, decodeUs, Endian.little);
    bd.setUint32(12, bitrateKbps, Endian.little);
    bd.setUint16(16, fpsX10, Endian.little);
    bd.setUint16(18, lossPermille, Endian.little);
    bd.setUint8(20, pathTier);
    bd.setUint8(21, idle0Fps);
    bd.setUint8(22, privacyActive);
    bd.setUint8(23, reserved0);
    bd.setUint64(24, timestampUs, Endian.little);
    return out;
  }

  factory DaemonTelemetrySnapshot.decode(Uint8List payload) {
    if (payload.length != ZbIpcConstants.telemetrySnapshotBytes) {
      throw ZbIpcException(
        'DaemonTelemetrySnapshot requires exactly 32 bytes, got ${payload.length}',
      );
    }
    final bd = ByteData.sublistView(payload);
    return DaemonTelemetrySnapshot(
      rttUs: bd.getUint32(0, Endian.little),
      encodeUs: bd.getUint32(4, Endian.little),
      decodeUs: bd.getUint32(8, Endian.little),
      bitrateKbps: bd.getUint32(12, Endian.little),
      fpsX10: bd.getUint16(16, Endian.little),
      lossPermille: bd.getUint16(18, Endian.little),
      pathTier: bd.getUint8(20),
      idle0Fps: bd.getUint8(21),
      privacyActive: bd.getUint8(22),
      reserved0: bd.getUint8(23),
      timestampUs: bd.getUint64(24, Endian.little),
    );
  }
}

/// Abstract stream transport for 16-byte binary IPC (Unix Domain Socket / Windows Named Pipe).
abstract class IpcBinaryTransport {
  Future<void> writeAll(Uint8List bytes);
  Future<Uint8List> readExact(int length);
  Future<void> close();
}

/// Unix Domain Socket transport (`$TMPDIR/zb-agent-<uid>.sock`).
class UnixSocketIpcTransport implements IpcBinaryTransport {
  UnixSocketIpcTransport._(this._socket) {
    _sub = _socket.listen(
      (Uint8List chunk) {
        _buffer.add(chunk);
        _drainWaiter();
      },
      onError: (Object err) {
        _closedError = err;
        _drainWaiter();
      },
      onDone: () {
        _eof = true;
        _drainWaiter();
      },
      cancelOnError: true,
    );
  }

  static Future<UnixSocketIpcTransport> connect(
    String socketPath, {
    Duration timeout = const Duration(milliseconds: 500),
  }) async {
    final addr = InternetAddress(socketPath, type: InternetAddressType.unix);
    final socket = await Socket.connect(addr, 0, timeout: timeout);
    return UnixSocketIpcTransport._(socket);
  }

  final Socket _socket;
  late final StreamSubscription<Uint8List> _sub;
  final BytesBuilder _buffer = BytesBuilder(copy: false);
  Completer<void>? _dataAvailable;
  bool _eof = false;
  Object? _closedError;

  void _drainWaiter() {
    final waiter = _dataAvailable;
    if (waiter != null && !waiter.isCompleted) {
      waiter.complete();
    }
  }

  @override
  Future<void> writeAll(Uint8List bytes) async {
    _socket.add(bytes);
    await _socket.flush();
  }

  @override
  Future<Uint8List> readExact(int length) async {
    if (length == 0) return Uint8List(0);
    while (_buffer.length < length) {
      if (_closedError != null) {
        throw ZbIpcException('IPC socket error: $_closedError');
      }
      if (_eof) {
        throw ZbIpcException(
          'IPC unexpected EOF: needed $length bytes, had ${_buffer.length}',
        );
      }
      _dataAvailable = Completer<void>();
      await _dataAvailable!.future;
    }
    final all = _buffer.takeBytes();
    final result = Uint8List.fromList(all.sublist(0, length));
    if (all.length > length) {
      _buffer.add(all.sublist(length));
    }
    return result;
  }

  @override
  Future<void> close() async {
    await _sub.cancel();
    await _socket.close();
  }
}

typedef _WinCreateFileWNative = ffi.IntPtr Function(
  ffi.Pointer<Utf16> lpFileName,
  ffi.Uint32 dwDesiredAccess,
  ffi.Uint32 dwShareMode,
  ffi.Pointer<ffi.Void> lpSecurityAttributes,
  ffi.Uint32 dwCreationDisposition,
  ffi.Uint32 dwFlagsAndAttributes,
  ffi.IntPtr hTemplateFile,
);
typedef _WinCreateFileWDart = int Function(
  ffi.Pointer<Utf16> lpFileName,
  int dwDesiredAccess,
  int dwShareMode,
  ffi.Pointer<ffi.Void> lpSecurityAttributes,
  int dwCreationDisposition,
  int dwFlagsAndAttributes,
  int hTemplateFile,
);

typedef _WinReadWriteFileNative = ffi.Int32 Function(
  ffi.IntPtr hFile,
  ffi.Pointer<ffi.Uint8> lpBuffer,
  ffi.Uint32 nNumberOfBytesToTransfer,
  ffi.Pointer<ffi.Uint32> lpNumberOfBytesTransferred,
  ffi.Pointer<ffi.Void> lpOverlapped,
);
typedef _WinReadWriteFileDart = int Function(
  int hFile,
  ffi.Pointer<ffi.Uint8> lpBuffer,
  int nNumberOfBytesToTransfer,
  ffi.Pointer<ffi.Uint32> lpNumberOfBytesTransferred,
  ffi.Pointer<ffi.Void> lpOverlapped,
);

typedef _WinCloseHandleNative = ffi.Int32 Function(ffi.IntPtr hObject);
typedef _WinCloseHandleDart = int Function(int hObject);

/// Windows Named Pipe binary IPC transport (`\\.\pipe\zerobound-ipc-v1`) using Win32 `kernel32.dll`.
class WindowsNamedPipeIpcTransport implements IpcBinaryTransport {
  WindowsNamedPipeIpcTransport._(
    this._handle,
    this._readFile,
    this._writeFile,
    this._closeHandle,
  );

  static const int _genericRead = 0x80000000;
  static const int _genericWrite = 0x40000000;
  static const int _openExisting = 3;
  static const int _fileAttributeNormal = 0x80;
  static const int _invalidHandleValue = -1;

  static Future<WindowsNamedPipeIpcTransport> connect(String pipeName) async {
    if (!Platform.isWindows) {
      throw const ZbIpcException('Named Pipe transport is only supported on Windows');
    }
    final kernel32 = ffi.DynamicLibrary.open('kernel32.dll');
    final createFileW = kernel32.lookupFunction<_WinCreateFileWNative, _WinCreateFileWDart>(
      'CreateFileW',
    );
    final readFile = kernel32.lookupFunction<_WinReadWriteFileNative, _WinReadWriteFileDart>(
      'ReadFile',
    );
    final writeFile = kernel32.lookupFunction<_WinReadWriteFileNative, _WinReadWriteFileDart>(
      'WriteFile',
    );
    final closeHandle = kernel32.lookupFunction<_WinCloseHandleNative, _WinCloseHandleDart>(
      'CloseHandle',
    );

    final namePtr = pipeName.toNativeUtf16();
    try {
      final handle = createFileW(
        namePtr,
        _genericRead | _genericWrite,
        0,
        ffi.nullptr,
        _openExisting,
        _fileAttributeNormal,
        0,
      );
      if (handle == _invalidHandleValue || handle == 0) {
        throw ZbIpcException('Failed to open Windows Named Pipe: $pipeName');
      }
      return WindowsNamedPipeIpcTransport._(handle, readFile, writeFile, closeHandle);
    } finally {
      calloc.free(namePtr);
    }
  }

  int _handle;
  final _WinReadWriteFileDart _readFile;
  final _WinReadWriteFileDart _writeFile;
  final _WinCloseHandleDart _closeHandle;

  @override
  Future<void> writeAll(Uint8List bytes) async {
    if (_handle == _invalidHandleValue) {
      throw const ZbIpcException('Named Pipe already closed');
    }
    final buf = calloc<ffi.Uint8>(bytes.length);
    final writtenPtr = calloc<ffi.Uint32>();
    try {
      buf.asTypedList(bytes.length).setAll(0, bytes);
      var offset = 0;
      while (offset < bytes.length) {
        final ok = _writeFile(
          _handle,
          buf.elementAt(offset),
          bytes.length - offset,
          writtenPtr,
          ffi.nullptr,
        );
        if (ok == 0 || writtenPtr.value == 0) {
          throw const ZbIpcException('WriteFile failed on Windows Named Pipe');
        }
        offset += writtenPtr.value;
      }
    } finally {
      calloc.free(buf);
      calloc.free(writtenPtr);
    }
  }

  @override
  Future<Uint8List> readExact(int length) async {
    if (length == 0) return Uint8List(0);
    if (_handle == _invalidHandleValue) {
      throw const ZbIpcException('Named Pipe already closed');
    }
    final buf = calloc<ffi.Uint8>(length);
    final readPtr = calloc<ffi.Uint32>();
    try {
      var offset = 0;
      while (offset < length) {
        final ok = _readFile(
          _handle,
          buf.elementAt(offset),
          length - offset,
          readPtr,
          ffi.nullptr,
        );
        if (ok == 0 || readPtr.value == 0) {
          throw const ZbIpcException('ReadFile failed on Windows Named Pipe');
        }
        offset += readPtr.value;
      }
      return Uint8List.fromList(buf.asTypedList(length));
    } finally {
      calloc.free(buf);
      calloc.free(readPtr);
    }
  }

  @override
  Future<void> close() async {
    if (_handle != _invalidHandleValue) {
      _closeHandle(_handle);
      _handle = _invalidHandleValue;
    }
  }
}

typedef _PosixGetUidNative = ffi.Uint32 Function();
typedef _PosixGetUidDart = int Function();

/// Resolves default platform IPC endpoint matching `crates/zb-ffi/src/imp/ipc_client.rs`.
String defaultDaemonIpcEndpoint() {
  if (Platform.isWindows) {
    return ZbIpcConstants.winIpcPipeName;
  }
  final tmpDir = Platform.environment['TMPDIR'] ?? Directory.systemTemp.path;
  final uid = _currentUnixUid();
  final sep = tmpDir.endsWith('/') ? '' : '/';
  return '$tmpDir$sep${ZbIpcConstants.macIpcSockPrefix}-$uid.sock';
}

int _currentUnixUid() {
  try {
    final proc = ffi.DynamicLibrary.process();
    final getuid = proc.lookupFunction<_PosixGetUidNative, _PosixGetUidDart>('getuid');
    return getuid();
  } on ArgumentError {
    return 0;
  }
}

/// Pure Dart 16-byte binary IPC client strictly wire-compatible with `zb-agent`.
class LocalDaemonIpcClient {
  LocalDaemonIpcClient(this._transport);

  static Future<LocalDaemonIpcClient> connectDefault({String? customEndpoint}) async {
    final endpoint = customEndpoint ?? defaultDaemonIpcEndpoint();
    if (Platform.isWindows) {
      final pipe = await WindowsNamedPipeIpcTransport.connect(endpoint);
      return LocalDaemonIpcClient(pipe);
    }
    final uds = await UnixSocketIpcTransport.connect(endpoint);
    return LocalDaemonIpcClient(uds);
  }

  final IpcBinaryTransport _transport;
  int _nextSeq = 1;

  Future<int> sendFrame(IpcMsgType msgType, Uint8List payload, {int flags = 0}) async {
    if (payload.length > ZbIpcConstants.maxPayloadBytes) {
      throw ZbIpcException(
        'IPC payload ${payload.length} exceeds max ${ZbIpcConstants.maxPayloadBytes}',
      );
    }
    final seqId = _nextSeq;
    _nextSeq = (_nextSeq + 1) & 0xFFFFFFFF;
    if (_nextSeq == 0) _nextSeq = 1;

    final hdr = ZbIpcHeader.create(
      msgType: msgType,
      seqId: seqId,
      payloadLen: payload.length,
      flags: flags,
    );
    final frame = Uint8List(ZbIpcConstants.headerBytes + payload.length);
    frame.setRange(0, ZbIpcConstants.headerBytes, hdr.encode());
    if (payload.isNotEmpty) {
      frame.setRange(ZbIpcConstants.headerBytes, frame.length, payload);
    }
    await _transport.writeAll(frame);
    return seqId;
  }

  Future<(ZbIpcHeader, Uint8List)> recvFrame() async {
    final hdrBytes = await _transport.readExact(ZbIpcConstants.headerBytes);
    final hdr = ZbIpcHeader.decode(hdrBytes);
    final payload = hdr.payloadLen > 0
        ? await _transport.readExact(hdr.payloadLen)
        : Uint8List(0);
    return (hdr, payload);
  }

  void _validateReply(ZbIpcHeader hdr, IpcMsgType expectedType, int expectedSeq) {
    if (hdr.msgType != expectedType.code) {
      throw ZbIpcException(
        'Unexpected IPC reply msg_type: expected 0x${expectedType.code.toRadixString(16)}, '
        'got 0x${hdr.msgType.toRadixString(16)}',
      );
    }
    if (hdr.seqId != expectedSeq) {
      throw ZbIpcException(
        'IPC reply seq mismatch: expected $expectedSeq, got ${hdr.seqId}',
      );
    }
  }

  /// Sends 8-byte LE `Ping` timestamp and verifies echoed 8-byte `Ping` ACK.
  Future<int> ping(int timestampUs) async {
    final req = Uint8List(ZbIpcConstants.pingPayloadBytes);
    ByteData.sublistView(req).setUint64(0, timestampUs, Endian.little);
    final seq = await sendFrame(IpcMsgType.ping, req);
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.ping, seq);
    if (resp.length < ZbIpcConstants.pingPayloadBytes) {
      throw const ZbIpcException('Ping ACK payload < 8 bytes');
    }
    return ByteData.sublistView(resp).getUint64(0, Endian.little);
  }

  /// Sends empty `GetStatusReq` and decodes binary `StatusSnapshot`.
  Future<DaemonStatusSnapshot> getStatus() async {
    final seq = await sendFrame(IpcMsgType.getStatusReq, Uint8List(0));
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.statusSnapshot, seq);
    return DaemonStatusSnapshot.decode(resp);
  }

  /// Sends 8-byte `StartHostCtrl` and decodes updated binary `StatusSnapshot`.
  Future<DaemonStatusSnapshot> startHostCtrl(DaemonHostConfig cfg) async {
    final seq = await sendFrame(IpcMsgType.startHostCtrl, cfg.encode());
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.statusSnapshot, seq);
    return DaemonStatusSnapshot.decode(resp);
  }

  /// Sends 8-byte `SessionDecision` and validates mandatory 8-byte `SessionDecisionAck`.
  Future<SessionDecisionAck> sendSessionDecision(SessionDecisionPayload decision) async {
    final seq = await sendFrame(IpcMsgType.sessionDecision, decision.encode());
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.sessionDecision, seq);
    final ack = SessionDecisionAck.decode(resp);
    if (ack.sessionId != decision.sessionId) {
      throw const ZbIpcException('SessionDecision ACK session_id mismatch');
    }
    return ack;
  }

  /// Sends 8-byte `UiDetach` (`exit_deadline_ms <= 1000`) and validates mandatory 8-byte ACK.
  Future<UiDetachAck> sendUiDetach({
    int? uiPid,
    int exitDeadlineMs = ZbIpcConstants.defaultUiDetachDeadlineMs,
  }) async {
    final payload = UiDetachPayload(
      uiPid: uiPid ?? pid,
      exitDeadlineMs: exitDeadlineMs.clamp(100, ZbIpcConstants.defaultUiDetachDeadlineMs),
    );
    final seq = await sendFrame(IpcMsgType.uiDetach, payload.encode());
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.uiDetach, seq);
    return UiDetachAck.decode(resp);
  }

  /// Queries latest 32-byte `MetricsPush` telemetry snapshot from `zb-agent`.
  Future<DaemonTelemetrySnapshot> queryMetrics() async {
    final seq = await sendFrame(IpcMsgType.metricsPush, Uint8List(0));
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.metricsPush, seq);
    return DaemonTelemetrySnapshot.decode(resp);
  }

  /// Pushes a 32-byte `MetricsPush` telemetry snapshot and reads echoed 32-byte ACK.
  Future<DaemonTelemetrySnapshot> pushMetrics(DaemonTelemetrySnapshot snapshot) async {
    final seq = await sendFrame(IpcMsgType.metricsPush, snapshot.encode());
    final (hdr, resp) = await recvFrame();
    _validateReply(hdr, IpcMsgType.metricsPush, seq);
    return DaemonTelemetrySnapshot.decode(resp);
  }

  Future<void> close() => _transport.close();
}
