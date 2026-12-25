import 'dart:ffi' as ffi;
import 'dart:io' show File, Platform;
import 'dart:typed_data';

import 'package:path/path.dart' as p;

typedef _DecCreateNative = ffi.Pointer<ffi.Void> Function();
typedef _DecCreateDart = ffi.Pointer<ffi.Void> Function();

typedef _DecDecodeNative = ffi.Int32 Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
  ffi.Pointer<ffi.Uint8>,
  ffi.Uint32,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
);
typedef _DecDecodeDart = int Function(
  ffi.Pointer<ffi.Void>,
  ffi.Pointer<ffi.Uint8>,
  int,
  ffi.Pointer<ffi.Uint8>,
  int,
  ffi.Pointer<ffi.Uint32>,
  ffi.Pointer<ffi.Uint32>,
);

typedef _DecDestroyNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _DecDestroyDart = void Function(ffi.Pointer<ffi.Void>);

typedef _MallocNative = ffi.Pointer<ffi.Void> Function(ffi.Size);
typedef _MallocDart = ffi.Pointer<ffi.Void> Function(int);
typedef _FreeNative = ffi.Void Function(ffi.Pointer<ffi.Void>);
typedef _FreeDart = void Function(ffi.Pointer<ffi.Void>);

/// Windows client low-latency H.264 Annex-B decoder backed by `zb_live_h264.dll`
/// (Media Foundation `CLSID_CMSH264DecoderMFT` -> RGBA8888 for direct `RawImage` rendering).
class WinH264Decoder {
  WinH264Decoder._({
    required _DecDecodeDart decodeFn,
    required _DecDestroyDart destroyFn,
    required _FreeDart freeFn,
    required ffi.Pointer<ffi.Void> handle,
    required ffi.Pointer<ffi.Uint8> inBuf,
    required int inCap,
    required ffi.Pointer<ffi.Uint8> outBuf,
    required int outCap,
    required ffi.Pointer<ffi.Uint32> outW,
    required ffi.Pointer<ffi.Uint32> outH,
  })  : _decodeFn = decodeFn,
        _destroyFn = destroyFn,
        _freeFn = freeFn,
        _handle = handle,
        _inBuf = inBuf,
        _inCap = inCap,
        _outBuf = outBuf,
        _outCap = outCap,
        _outW = outW,
        _outH = outH;

  final _DecDecodeDart _decodeFn;
  final _DecDestroyDart _destroyFn;
  final _FreeDart _freeFn;
  ffi.Pointer<ffi.Void> _handle;
  ffi.Pointer<ffi.Uint8> _inBuf;
  final int _inCap;
  ffi.Pointer<ffi.Uint8> _outBuf;
  final int _outCap;
  ffi.Pointer<ffi.Uint32> _outW;
  ffi.Pointer<ffi.Uint32> _outH;
  bool _disposed = false;

  static WinH264Decoder? tryOpen() {
    if (!Platform.isWindows) return null;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final dllPath = p.join(exeDir, 'zb_live_h264.dll');
      if (!File(dllPath).existsSync()) return null;

      final lib = ffi.DynamicLibrary.open(dllPath);
      final crt = ffi.DynamicLibrary.open('ucrtbase.dll');
      final mallocFn = crt.lookupFunction<_MallocNative, _MallocDart>('malloc');
      final freeFn = crt.lookupFunction<_FreeNative, _FreeDart>('free');

      final createFn = lib.lookupFunction<_DecCreateNative, _DecCreateDart>('zb_win_h264_dec_create');
      final decodeFn = lib.lookupFunction<_DecDecodeNative, _DecDecodeDart>('zb_win_h264_dec_decode');
      final destroyFn =
          lib.lookupFunction<_DecDestroyNative, _DecDestroyDart>('zb_win_h264_dec_destroy');

      final handle = createFn();
      if (handle == ffi.nullptr) return null;

      const int inCap = 2 * 1024 * 1024; // 2 MiB max Annex-B access unit
      const int outCap = 3840 * 2160 * 4; // Up to 4K RGBA8888
      final inBuf = mallocFn(inCap).cast<ffi.Uint8>();
      final outBuf = mallocFn(outCap).cast<ffi.Uint8>();
      final outW = mallocFn(4).cast<ffi.Uint32>();
      final outH = mallocFn(4).cast<ffi.Uint32>();
      if (inBuf == ffi.nullptr ||
          outBuf == ffi.nullptr ||
          outW == ffi.nullptr ||
          outH == ffi.nullptr) {
        if (inBuf != ffi.nullptr) freeFn(inBuf.cast());
        if (outBuf != ffi.nullptr) freeFn(outBuf.cast());
        if (outW != ffi.nullptr) freeFn(outW.cast());
        if (outH != ffi.nullptr) freeFn(outH.cast());
        destroyFn(handle);
        return null;
      }

      return WinH264Decoder._(
        decodeFn: decodeFn,
        destroyFn: destroyFn,
        freeFn: freeFn,
        handle: handle,
        inBuf: inBuf,
        inCap: inCap,
        outBuf: outBuf,
        outCap: outCap,
        outW: outW,
        outH: outH,
      );
    } on Object {
      return null;
    }
  }

  ({Uint8List rgba, int width, int height})? decodeAnnexB(Uint8List annexB) {
    if (_disposed || _handle == ffi.nullptr || annexB.isEmpty || annexB.length > _inCap) {
      return null;
    }
    _inBuf.asTypedList(annexB.length).setAll(0, annexB);
    final produced = _decodeFn(
      _handle,
      _inBuf,
      annexB.length,
      _outBuf,
      _outCap,
      _outW,
      _outH,
    );
    if (produced != 1) return null;
    final w = _outW.value;
    final h = _outH.value;
    final byteLen = w * h * 4;
    if (w == 0 || h == 0 || byteLen <= 0 || byteLen > _outCap) return null;
    final copy = Uint8List.fromList(_outBuf.asTypedList(byteLen));
    return (rgba: copy, width: w, height: h);
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    if (_handle != ffi.nullptr) {
      _destroyFn(_handle);
      _handle = ffi.nullptr;
    }
    if (_inBuf != ffi.nullptr) {
      _freeFn(_inBuf.cast());
      _inBuf = ffi.nullptr;
    }
    if (_outBuf != ffi.nullptr) {
      _freeFn(_outBuf.cast());
      _outBuf = ffi.nullptr;
    }
    if (_outW != ffi.nullptr) {
      _freeFn(_outW.cast());
      _outW = ffi.nullptr;
    }
    if (_outH != ffi.nullptr) {
      _freeFn(_outH.cast());
      _outH = ffi.nullptr;
    }
  }
}
