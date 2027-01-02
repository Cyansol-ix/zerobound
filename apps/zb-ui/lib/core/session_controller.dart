import 'dart:async';
import 'dart:convert';
import 'dart:io'
    show
        File,
        InternetAddress,
        InternetAddressType,
        NetworkInterface,
        Platform,
        Process,
        ProcessStartMode,
        RawDatagramSocket,
        RawSocketEvent,
        Socket,
        SocketOption,
        exit;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:path/path.dart' as p;

import 'cloud_signal_client.dart';
import 'device_platform.dart';
import 'ffi_bridge.dart';
import 'hud_models.dart';
import 'hud_profile_store.dart';
import 'ipc_client.dart';
import 'p2p_ffi.dart';
import 'privacy_mode_prefs.dart';
import 'viewer_prefs.dart';
import 'win_h264_decoder.dart';
import 'win_native_viewer.dart';

/// Session lifecycle states for the ZeroBound client UI.
enum SessionLifecycleState {
  idle,
  connecting,
  streaming,
  migrating,
  disconnecting,
}

/// Android touch interaction modes matching `crates/zb-input/src/contract.rs::TouchInteractionMode`.
enum TouchInteractionMode {
  directTouch('直接触屏模式'),
  trackpadPointer('触控板相对光标');

  const TouchInteractionMode(this.label);
  final String label;
}

/// Discovered host entry returned via mDNS (`_zerobound._udp.local.`) or UDP `47988`.
class DiscoveredHost {
  const DiscoveredHost({
    required this.hostId,
    required this.displayName,
    required this.address,
    this.port = 47990,
    required this.osTag,
    required this.deviceCode9,
    this.rttHintMs = 1.2,
    this.hasIpv6 = false,
    this.isOnline = true,
    this.isCloudPeer = false,
    this.cloudDeviceId,
    this.sameAccount = false,
    this.natType,
  });

  final String hostId;
  final String displayName;
  final String address;
  final int port;
  final String osTag;
  final int deviceCode9;
  final double rttHintMs;
  final bool hasIpv6;
  final bool isOnline;
  final bool isCloudPeer;
  final String? cloudDeviceId;
  final bool sameAccount;
  final String? natType;

  String get formattedCode {
    final s = deviceCode9.toString().padLeft(9, '0');
    return '${s.substring(0, 3)} ${s.substring(3, 6)} ${s.substring(6, 9)}';
  }
}

/// Active or completed file transfer item displayed in `TransferPanel`.
class FileTransferItem {
  const FileTransferItem({
    required this.transferId,
    required this.sanitizedName,
    required this.totalBytes,
    required this.transferredBytes,
    required this.speedBytesPerSec,
    required this.isUpload,
    required this.resumedFromBitmap,
    required this.completed,
    this.errorMessage,
  });

  final int transferId;
  final String sanitizedName;
  final int totalBytes;
  final int transferredBytes;
  final int speedBytesPerSec;
  final bool isUpload;
  final bool resumedFromBitmap;
  final bool completed;
  final String? errorMessage;

  double get progress =>
      totalBytes <= 0 ? 1.0 : (transferredBytes / totalBytes).clamp(0.0, 1.0);
}

/// Live cross-device drag-and-drop file transfer banner status shown inside the viewer window.
class ActiveDragTransferStatus {
  const ActiveDragTransferStatus({
    required this.transferId,
    required this.fileName,
    required this.totalBytes,
    required this.sentBytes,
    required this.completed,
    required this.ok,
    this.isUpload = true,
    this.savedPath = '',
    this.error = '',
  });

  final int transferId;
  final String fileName;
  final int totalBytes;
  final int sentBytes;
  final bool completed;
  final bool ok;
  final bool isUpload;
  final String savedPath;
  final String error;

  double get progress =>
      totalBytes <= 0 ? (completed && ok ? 1.0 : 0.0) : (sentBytes / totalBytes).clamp(0.0, 1.0);
}

/// Clipboard lazy-fetch synchronization status with loop-suppression sequence tracking.
class ClipboardSyncState {
  const ClipboardSyncState({
    this.enabled = true,
    this.lastSeq = 0,
    this.lastFormat = 'Text/UTF-8',
    this.lastSizeBytes = 0,
    this.pendingLazyFetch = false,
    this.echoSuppressedCount = 0,
    this.imageLimitBytes = 32 * 1024 * 1024, // 32 MB per AGENTS.md §4.5
  });

  final bool enabled;
  final int lastSeq;
  final String lastFormat;
  final int lastSizeBytes;
  final bool pendingLazyFetch;
  final int echoSuppressedCount;
  final int imageLimitBytes;

  ClipboardSyncState copyWith({
    bool? enabled,
    int? lastSeq,
    String? lastFormat,
    int? lastSizeBytes,
    bool? pendingLazyFetch,
    int? echoSuppressedCount,
  }) {
    return ClipboardSyncState(
      enabled: enabled ?? this.enabled,
      lastSeq: lastSeq ?? this.lastSeq,
      lastFormat: lastFormat ?? this.lastFormat,
      lastSizeBytes: lastSizeBytes ?? this.lastSizeBytes,
      pendingLazyFetch: pendingLazyFetch ?? this.pendingLazyFetch,
      echoSuppressedCount: echoSuppressedCount ?? this.echoSuppressedCount,
    );
  }
}

/// Central client session state machine coordinating `ZbFfiBridge`, `NativeSurfaceChannel`,
/// 16-byte binary `LocalDaemonIpcClient`, anti-stuck-key bitset tracking, and desktop
/// `<= 1000 ms` `exit(0)` shutdown policy.
class SessionController extends ChangeNotifier {
  SessionController({
    ZbFfiBridge? ffiBridge,
    NativeSurfaceChannel? surfaceChannel,
  }) : _ffi = ffiBridge ?? ZbFfiBridge.open() {
    _loadPersistedPrefs();
    _surfaceChannel = surfaceChannel ??
        NativeSurfaceChannel(
          onFocusLostReleaseKeys: releaseAllKeys,
          onWindowClosing: () {
            unawaited(handleDesktopWindowClose());
          },
          onNativeIdrRequested: _handleNativeIdrRequested,
          onSurfaceLifecycleChanged: _handleSurfaceLifecycleChanged,
        );
    _cloudSignal = CloudSignalClient(
      localCodeProvider: () => _localDaemonStatus?.deviceCode9 ?? 0,
      localPinProvider: () => _localDaemonStatus?.currentPin ?? '',
      localLanIpsProvider: () => List<String>.unmodifiable(
        _localPhysicalIps.isNotEmpty ? _localPhysicalIps : <String>[_localLanIp],
      ),
      onAccountDevicesUpdated: _mergeCloudAccountDevices,
    );
    _cloudSignal.addListener(notifyListeners);
  }

  void reloadPersistedPrefs() {
    if (isStreaming || _disposed) return;
    _loadPersistedPrefs();
    notifyListeners();
  }

  void _loadPersistedPrefs() {
    final prefs = ViewerPrefs.loadSync();
    _recentConnections = List<RecentConnectionEntry>.of(
      ViewerPrefs.loadRecentConnectionsSync(),
    );
    _deviceNotes = ViewerPrefs.loadDeviceNotesSync();
    _followHostResolution = prefs.followHostResolution;
    _jpegQuality = prefs.quality;
    _fillViewport = prefs.fillViewport;
    _superScreenEnabled = prefs.superScreenEnabled;
    _autoHideTopBar = prefs.autoHideTopBar;
    _showStatsHud = prefs.showStatsHud;
    _autoStart = prefs.autoStart;
    _preventSleep = prefs.preventSleep;
    _closeToTray = prefs.closeToTray;
    _remoteAudioEnabled = prefs.remoteAudioEnabled;
    _vrrLowLatencyEnabled = prefs.vrrLowLatencyEnabled;
    _privacyConfig = PrivacyPrefsStore.loadSync();
    _modifierProfile = ZbModifierMappingProfile.values.firstWhere(
      (ZbModifierMappingProfile p) => p.wireValue == prefs.modifierProfile,
      orElse: () => ZbModifierMappingProfile.cmdToAltSwap,
    );
    _streamConfig = _streamConfig.copyWith(
      width: prefs.width,
      height: prefs.height,
      fps: prefs.fps,
      useVirtualMonitor: prefs.superScreenEnabled,
      audioEnabled: prefs.remoteAudioEnabled,
    );
    final hudLib = HudProfileStore.instance.loadSync();
    _hudProfiles = List<HudLayoutProfile>.of(hudLib.profiles);
    _activeHudProfileId = hudLib.activeProfileId;
    _activeHudProfile = hudLib.activeProfile;
  }

  void _persistViewerPrefs() {
    ViewerPrefs(
      followHostResolution: _followHostResolution,
      width: _streamConfig.width,
      height: _streamConfig.height,
      fps: _streamConfig.fps,
      quality: _jpegQuality,
      fillViewport: _fillViewport,
      superScreenEnabled: _superScreenEnabled,
      autoHideTopBar: _autoHideTopBar,
      showStatsHud: _showStatsHud,
      autoStart: _autoStart,
      preventSleep: _preventSleep,
      closeToTray: _closeToTray,
      remoteAudioEnabled: _remoteAudioEnabled,
      modifierProfile: _modifierProfile.wireValue,
      vrrLowLatencyEnabled: _vrrLowLatencyEnabled,
    ).saveSync();
  }

  final ZbFfiBridge _ffi;
  late final NativeSurfaceChannel _surfaceChannel;
  late final CloudSignalClient _cloudSignal;
  ZbLinkBadge? _externalLinkBadgeOverride;

  SessionLifecycleState _lifecycle = SessionLifecycleState.idle;
  int _activeSessionId = 0;
  ZbStreamConfig _streamConfig = const ZbStreamConfig(
    hostId: 'lan-host-01',
    targetAddr: '127.0.0.1',
    port: 47990,
    width: 1920,
    height: 1080,
    fps: 120,
    bitrateKbps: 25000,
    preferCodec: ZbCodecType.auto,
    chroma444: false,
    useVirtualMonitor: false,
    audioEnabled: true,
  );
  ZbSessionMetrics _metrics = ZbSessionMetrics.initial(0);
  DaemonStatusSnapshot? _localDaemonStatus;
  bool _daemonConnected = false;
  bool _agentAutoLaunchAttempted = false;
  String _localLanIp = '127.0.0.1';
  final Set<String> _localAllIps = <String>{'127.0.0.1'};
  final List<String> _localPhysicalIps = <String>[];
  String? _lastError;
  RawDatagramSocket? _lanSocket;
  Timer? _lanScanTimer;
  int _lastLanScanSentUs = 0;
  final Map<String, int> _lanPeerLastSeenMs = <String, int>{};
  final Map<String, CloudAccountDevice> _latestCloudDevicesById = <String, CloudAccountDevice>{};

  // Live desktop stream over TCP (matched to MacLiveHost/MainFlutterWindowLive, live_host.rs & AndroidLiveClient).
  static const MethodChannel _macVideoChannel = MethodChannel('com.zerobound/live_video');
  static const MethodChannel _macPermChannel = MethodChannel('com.zerobound/permissions');
  static const MethodChannel _macSystemChannel = MethodChannel('com.zerobound/system');
  static const MethodChannel _androidVideoChannel = MethodChannel('com.zerobound/android_video');
  static const MethodChannel _androidUpdaterChannel = MethodChannel('com.zerobound/android_updater');
  bool _macScreenRecordingGranted = true;
  bool _macAccessibilityGranted = true;
  bool _winSuperScreenDriverInstalled = false;
  bool _superScreenEnabled = false;
  bool _followHostResolution = true;
  bool _autoStart = false;
  bool _preventSleep = true;
  bool _closeToTray = true;
  bool _viewOnlyMode = false;
  bool _remoteAudioEnabled = true;
  bool _micEnabled = false;
  String _micRouteKind = '';
  String _micDeviceName = '';
  void Function(String)? _onAudioNotice;
  bool _nativeMacVideoActive = false;
  bool _macVideoHandlerBound = false;
  bool _nativeAndroidVideoActive = false;
  bool _androidVideoHandlerBound = false;
  ClientP2pTunnel? _inWindowP2pTunnel;
  Timer? _inWindowP2pPollTimer;
  String _inWindowP2pStatus = '';
  int _inWindowP2pGen = 0;
  List<RecentConnectionEntry> _recentConnections = <RecentConnectionEntry>[];
  WinNativeViewer? _winNativeViewer;
  Timer? _winViewerPollTimer;
  VoidCallback? _onNativeVideoClicked;
  VoidCallback? _onWinTopEdgeHover;
  VoidCallback? _onWinCornerMenuRequested;
  String _decodeEngineBadge = '';
  bool _isFullscreen = false;
  bool _autoHideTopBar = false;
  bool _showStatsHud = true;
  bool _fileDropHovering = false;
  ActiveDragTransferStatus? _activeDragTransfer;
  Timer? _dragTransferHideTimer;
  int _lastWinTransferVersion = -1;
  WinH264Decoder? _winH264Decoder;
  Socket? _liveSocket;
  StreamSubscription<Uint8List>? _liveSub;
  Uint8List? _latestFrameBytes;
  ui.Image? _decodedFrame;
  int _inFlightDecodes = 0;
  int _decodeSeq = 0;
  int _appliedSeq = 0;
  int _remoteScreenWidth = 1920;
  int _remoteScreenHeight = 1080;
  Uint8List _rxPending = Uint8List(0);
  int _rxFramesInWindow = 0;
  int _rxBytesInWindow = 0;
  int _rxWindowStartMs = 0;
  int _lastMouseMoveSentMs = 0;
  Timer? _trailingMouseTimer;
  int? _pendingMouseX;
  int? _pendingMouseY;
  int _lastSentU16X = -1;
  int _lastSentU16Y = -1;
  double _liveRttMs = 1.0;
  int _jpegQuality = 85;
  bool _fillViewport = false;

  bool _relativePointerLocked = false;
  bool _vrrLowLatencyEnabled = true;
  HostPrivacyMode _hostPrivacyMode = HostPrivacyMode.disabled;
  PrivacyScreensaverConfig _privacyConfig = const PrivacyScreensaverConfig();
  Timer? _privacyHeartbeatTimer;
  void Function(String message)? onPrivacyNotice;
  bool _hudVisible = false;
  TouchInteractionMode _touchMode = Platform.isAndroid
      ? TouchInteractionMode.trackpadPointer
      : TouchInteractionMode.directTouch;
  ZbModifierMappingProfile _modifierProfile = ZbModifierMappingProfile.cmdToAltSwap;
  String _remoteOsHint = '';
  List<HudLayoutProfile> _hudProfiles = HudLayoutProfile.builtInPresets();
  String _activeHudProfileId = HudLayoutProfile.presetFpsShooter().profileId;
  HudLayoutProfile _activeHudProfile = HudLayoutProfile.presetFpsShooter();
  GyroAimSettings _gyroSettings = const GyroAimSettings();

  final List<DiscoveredHost> _discoveredHosts = <DiscoveredHost>[];
  Map<String, String> _deviceNotes = <String, String>{};
  final List<FileTransferItem> _transfers = <FileTransferItem>[];
  ClipboardSyncState _clipboardState = const ClipboardSyncState();

  /// Local 256-bit HID pressed-key tracker + 8-bit mouse button mask for anti-stuck-key flush.
  final Set<int> _pressedHidKeys = <int>{};
  final Set<int> _pressedMouseButtons = <int>{};

  Timer? _metricsTimer;
  bool _exitInProgress = false;
  bool _disposed = false;
  int _nextLocalSessionSeq = 1;
  int _nextTransferSeq = 1;

  SessionLifecycleState get lifecycle => _lifecycle;
  bool get isStreaming =>
      _lifecycle == SessionLifecycleState.streaming ||
      _lifecycle == SessionLifecycleState.migrating;
  int get activeSessionId => _activeSessionId;
  ZbStreamConfig get streamConfig => _streamConfig;
  ZbSessionMetrics get metrics => _metrics;
  DaemonStatusSnapshot? get localDaemonStatus => _localDaemonStatus;
  bool get daemonConnected => _daemonConnected;
  String get localLanIp => _localLanIp;
  String? get lastError => _lastError;
  Uint8List? get latestFrameBytes => _latestFrameBytes;
  ui.Image? get decodedFrame => _decodedFrame;
  bool get _hasLiveTransport =>
      _liveSocket != null ||
      _nativeMacVideoActive ||
      _nativeAndroidVideoActive ||
      _winNativeViewer != null;
  bool get isNativeVideoActive =>
      _nativeMacVideoActive || _nativeAndroidVideoActive || _winNativeViewer != null;
  bool get isAndroidNativeVideoActive => _nativeAndroidVideoActive;
  bool get isWinNativeViewerActive => _winNativeViewer != null;
  String get inWindowP2pStatus => _inWindowP2pStatus;
  List<RecentConnectionEntry> get recentConnections =>
      List<RecentConnectionEntry>.unmodifiable(_recentConnections);

  /// Computes all stable lookup/storage keys for [host]'s persistent remark.
  /// Strictly excludes the sentinel placeholder `deviceCode9 == 100000000` so multiple
  /// codeless LAN hosts never collide on the same remark key.
  static List<String> candidateNoteKeysForHost(DiscoveredHost host) {
    final keys = <String>[];
    final cid = host.cloudDeviceId?.trim() ?? '';
    if (cid.isNotEmpty) {
      keys.add('cloud:$cid');
    }
    if (host.deviceCode9 > 100000000) {
      keys.add('code:${host.deviceCode9}');
    }
    final hid = host.hostId.trim();
    if (hid.isNotEmpty) {
      keys.add('host:$hid');
    }
    return keys;
  }

  /// Returns the user-customized alias/remark for [host], or `null` when unset.
  String? deviceNoteForHost(DiscoveredHost host) {
    for (final key in candidateNoteKeysForHost(host)) {
      final val = _deviceNotes[key];
      if (val != null && val.trim().isNotEmpty) {
        return val.trim();
      }
    }
    return null;
  }

  /// Returns the custom remark when set, otherwise falls back to [host.displayName].
  String resolvedDisplayName(DiscoveredHost host) {
    return deviceNoteForHost(host) ?? host.displayName;
  }

  /// Persists or clears a custom device remark name for [host] across all stable keys
  /// so remarks survive restarts and Cloud <-> LAN discovery transitions.
  void setDeviceNoteForHost(DiscoveredHost host, String rawNote) {
    final keys = candidateNoteKeysForHost(host);
    if (keys.isEmpty) return;
    final cleaned = rawNote.trim();
    for (final k in keys) {
      if (cleaned.isEmpty) {
        _deviceNotes.remove(k);
      } else {
        _deviceNotes[k] = cleaned;
      }
    }
    ViewerPrefs.saveDeviceNotesSync(_deviceNotes);
    notifyListeners();
  }

  /// Returns live reference latency in milliseconds for [host] (measured LAN RTT or live signal RTT).
  double effectiveRttMsForHost(DiscoveredHost host) {
    if (!host.isOnline) return 0.0;
    if (host.isCloudPeer) {
      final sigRtt = _cloudSignal.signalRttMs;
      if (sigRtt > 0) return sigRtt.toDouble();
    }
    return host.rttHintMs;
  }

  void recordRecentConnection({
    required String targetKey,
    required String displayName,
    required String osTag,
    required String address,
    int port = 47990,
    int deviceCode9 = 0,
    bool isCloudPeer = false,
    String? cloudDeviceId,
  }) {
    try {
      final entry = RecentConnectionEntry(
        targetKey: targetKey,
        displayName: displayName,
        osTag: osTag,
        address: address,
        port: port,
        deviceCode9: deviceCode9,
        isCloudPeer: isCloudPeer,
        cloudDeviceId: cloudDeviceId,
        lastConnectedMs: DateTime.now().millisecondsSinceEpoch,
      );
      final updated = List<RecentConnectionEntry>.of(_recentConnections)
        ..removeWhere((RecentConnectionEntry e) => e.targetKey == targetKey)
        ..insert(0, entry);
      if (updated.length > 12) {
        updated.removeRange(12, updated.length);
      }
      _recentConnections = updated;
      ViewerPrefs.saveRecentConnectionsSync(_recentConnections);
      notifyListeners();
    } on Object {
      // Recording connection history must never block launching a remote session.
    }
  }

  Future<void> setAndroidOrientation(String mode) async {
    if (!Platform.isAndroid) return;
    try {
      await _androidVideoChannel.invokeMethod<void>(
        'setOrientation',
        <String, Object>{'mode': mode},
      );
    } on Object {
      // Ignore when channel unavailable in tests.
    }
  }

  Future<void> setAndroidVideoInsets({double rightDp = 0.0, double bottomDp = 0.0}) async {
    if (!Platform.isAndroid) return;
    try {
      await _androidVideoChannel.invokeMethod<void>(
        'setVideoInsets',
        <String, Object>{
          'rightDp': rightDp,
          'bottomDp': bottomDp,
        },
      );
    } on Object {
      // Ignore when channel unavailable in tests.
    }
  }
  String get decodeEngineBadge => _decodeEngineBadge;
  bool get isFullscreen => _isFullscreen;
  bool get autoHideTopBar => _autoHideTopBar;
  bool get showStatsHud => _showStatsHud;
  bool get autoStart => _autoStart;
  bool get preventSleep => _preventSleep;
  bool get closeToTray => _closeToTray;
  bool get viewOnlyMode => _viewOnlyMode;
  bool get remoteAudioEnabled => _remoteAudioEnabled;
  bool get micEnabled => _micEnabled;
  String get micRouteKind => _micRouteKind;
  String get micDeviceName => _micDeviceName;
  bool get fileDropHovering => _fileDropHovering;
  ActiveDragTransferStatus? get activeDragTransfer => _activeDragTransfer;
  set onNativeVideoClicked(VoidCallback? cb) => _onNativeVideoClicked = cb;
  set onWinTopEdgeHover(VoidCallback? cb) => _onWinTopEdgeHover = cb;
  set onWinCornerMenuRequested(VoidCallback? cb) => _onWinCornerMenuRequested = cb;
  set onAudioNotice(void Function(String)? cb) => _onAudioNotice = cb;

  void setWinPopoverHole({required bool open, int widthDip = 0, int heightDip = 0}) {
    _winNativeViewer?.setPopoverHole(open: open, widthDip: widthDip, heightDip: heightDip);
  }

  void setNativeTopInset(double topInsetDip) {
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>('setTopInset', <String, Object>{'topInset': topInsetDip}),
      );
    }
    _winNativeViewer?.setTopInset(topInsetDip.round());
  }

  void startMacWindowDrag() {
    if (Platform.isMacOS) {
      unawaited(_macVideoChannel.invokeMethod<void>('startWindowDrag'));
    }
  }

  void toggleMacWindowZoom() {
    if (Platform.isMacOS) {
      unawaited(_macVideoChannel.invokeMethod<void>('toggleZoom'));
    }
  }

  Future<void> setFullscreen(bool enable) async {
    if (_isFullscreen == enable) return;
    _isFullscreen = enable;
    if (Platform.isMacOS) {
      try {
        await _macVideoChannel.invokeMethod<bool>(
          'setFullScreen',
          <String, Object>{'fullScreen': enable},
        );
      } on Object {
        // Ignore if native channel absent in tests.
      }
    } else if (_winNativeViewer != null) {
      _winNativeViewer!.setFullscreen(enable);
    }
    notifyListeners();
  }

  Future<void> toggleFullscreen() => setFullscreen(!_isFullscreen);

  void setAutoHideTopBar(bool enable) {
    if (_autoHideTopBar == enable) return;
    _autoHideTopBar = enable;
    _persistViewerPrefs();
    notifyListeners();
  }

  void setShowStatsHud(bool visible) {
    if (_showStatsHud == visible) return;
    _showStatsHud = visible;
    _winNativeViewer?.setStatsHudVisible(visible);
    _persistViewerPrefs();
    notifyListeners();
  }

  Future<void> setAutoStart(bool enabled) async {
    if (_autoStart == enabled) return;
    _autoStart = enabled;
    _persistViewerPrefs();
    if (Platform.isWindows) {
      WinNativeViewer.setAutoStart(enabled);
    } else if (Platform.isMacOS) {
      try {
        await _macSystemChannel.invokeMethod<bool>(
          'setAutoStart',
          <String, Object>{'enabled': enabled},
        );
      } on Object {
        // Ignore if native channel is absent in tests.
      }
    }
    notifyListeners();
  }

  Future<void> setPreventSleep(bool enabled) async {
    if (_preventSleep == enabled) return;
    _preventSleep = enabled;
    _persistViewerPrefs();
    await _applyPreventSleepNative(enabled);
    notifyListeners();
  }

  Future<void> _applyPreventSleepNative(bool enabled) async {
    if (Platform.isWindows) {
      WinNativeViewer.setPreventSleep(enabled);
    } else if (Platform.isMacOS) {
      try {
        await _macSystemChannel.invokeMethod<bool>(
          'setPreventSleep',
          <String, Object>{'enabled': enabled},
        );
      } on Object {
        // Ignore in tests.
      }
    }
  }

  Future<void> setCloseToTray(bool enabled) async {
    if (_closeToTray == enabled) return;
    _closeToTray = enabled;
    _persistViewerPrefs();
    await _applyCloseBehaviorNative(closeToTray: enabled, startHidden: false);
    notifyListeners();
  }

  /// Hides the desktop main window into the macOS menu bar or Windows system tray
  /// while keeping unattended host services running in the background.
  Future<void> hideDesktopWindowToTray() async {
    if (Platform.isWindows) {
      WinNativeViewer.configureTray(closeToTray: true, startHidden: true);
    } else if (Platform.isMacOS) {
      try {
        await _macSystemChannel.invokeMethod<bool>('hideToTray');
      } on Object {
        await _applyCloseBehaviorNative(closeToTray: true, startHidden: true);
      }
    }
  }

  Future<void> _applyCloseBehaviorNative({
    required bool closeToTray,
    required bool startHidden,
  }) async {
    if (Platform.isWindows) {
      WinNativeViewer.configureTray(closeToTray: closeToTray, startHidden: startHidden);
    } else if (Platform.isMacOS) {
      try {
        await _macSystemChannel.invokeMethod<bool>(
          'configureCloseBehavior',
          <String, Object>{
            'closeToTray': closeToTray,
            'startHidden': startHidden,
          },
        );
      } on Object {
        // Ignore in tests.
      }
    }
  }

  Future<void> _syncMacViewOnly(bool enabled) async {
    if (!Platform.isMacOS) return;
    try {
      await _macSystemChannel.invokeMethod<void>(
        'setViewOnly',
        <String, Object>{'enabled': enabled},
      );
    } on Object {
      // Ignore if native channel is absent in tests.
    }
  }

  void setViewOnlyMode(bool enabled) {
    if (_viewOnlyMode == enabled) return;
    _viewOnlyMode = enabled;
    if (enabled) {
      releaseAllKeys();
      if (_micEnabled) {
        _micEnabled = false;
      }
    }
    _winNativeViewer?.setViewOnly(enabled);
    unawaited(_syncMacViewOnly(enabled));
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel.invokeMethod<void>(
          'setViewOnly',
          <String, Object>{'enabled': enabled},
        ),
      );
    }
    if (enabled) {
      _applyNativeAudioConfig();
    }
    notifyListeners();
  }

  void setRemoteAudioEnabled(bool enabled) {
    if (_remoteAudioEnabled == enabled) return;
    _remoteAudioEnabled = enabled;
    _streamConfig = _streamConfig.copyWith(audioEnabled: enabled);
    _persistViewerPrefs();
    _applyNativeAudioConfig();
    notifyListeners();
  }

  void setMicEnabled(bool enabled) {
    if (enabled && _viewOnlyMode) {
      _onAudioNotice?.call('纯观看模式下已禁止麦克风传音，请先关闭纯观看模式');
      return;
    }
    final eff = enabled && !_viewOnlyMode;
    if (_micEnabled == eff) return;
    _micEnabled = eff;
    _applyNativeAudioConfig();
    if (!eff) {
      _onAudioNotice?.call('本机麦克风已关闭');
    } else if (_micRouteKind == 'virtual' && _micDeviceName.isNotEmpty) {
      _onAudioNotice?.call('麦克风已开启 · 已注入远端虚拟麦克风 ($_micDeviceName)');
    } else if (_micRouteKind == 'none' || _micRouteKind == 'speaker') {
      _micEnabled = false;
      _applyNativeAudioConfig();
      _onAudioNotice?.call(
        '被控端未检测到虚拟麦克风（已禁止扬声器外放）。请在被控端安装免费 VB-Cable（Win）或 BlackHole 2ch（Mac）并在系统声音输入中选择',
      );
    }
    notifyListeners();
  }

  void _applyNativeAudioConfig() {
    if (!isStreaming) return;
    final effMic = _micEnabled && !_viewOnlyMode;
    final winV = _winNativeViewer;
    if (winV != null) {
      winV.setAudioConfig(remoteAudio: _remoteAudioEnabled, mic: effMic);
      return;
    }
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>(
          'setAudioConfig',
          <String, Object>{
            'remoteAudioEnabled': _remoteAudioEnabled,
            'micEnabled': effMic,
          },
        ),
      );
      return;
    }
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel.invokeMethod<void>(
          'setAudioConfig',
          <String, Object>{
            'remoteAudioEnabled': _remoteAudioEnabled,
            'micEnabled': effMic,
          },
        ),
      );
      return;
    }
    if (_liveSocket != null) {
      _sendLiveInput(9, _remoteAudioEnabled ? 1 : 0, effMic ? 1 : 0);
    }
  }

  void _handleAudioStatusEvent(Map<Object?, Object?> map) {
    if (_disposed) return;
    final denied = (map['micPermissionDenied'] as bool?) ?? false;
    if (denied) {
      _micEnabled = false;
      _applyNativeAudioConfig();
      final err = (map['error'] as String?) ?? '无法打开本机麦克风，请检查音频输入设备与权限';
      _onAudioNotice?.call(err);
      notifyListeners();
      return;
    }
    final audioSupported = map['audioSupported'];
    final micActive = map['micActive'];
    final micRequested = map['micRequested'];
    final route = (map['micRoute'] as String?) ?? '';
    final device = (map['micDevice'] as String?) ?? '';
    final prevRoute = _micRouteKind;
    final prevDev = _micDeviceName;
    if (route.isNotEmpty) _micRouteKind = route;
    if (device.isNotEmpty) _micDeviceName = device;

    if (_micEnabled && (route == 'none' || route == 'speaker' || (micActive == false && micRequested == true))) {
      _micEnabled = false;
      _applyNativeAudioConfig();
      _onAudioNotice?.call(
        '被控端未检测到虚拟麦克风（已禁止扬声器外放）。请在被控端安装免费 VB-Cable（Win）或 BlackHole 2ch（Mac），装完即自动识别为远端麦克风输入',
      );
      notifyListeners();
      return;
    }

    if (audioSupported == false && _remoteAudioEnabled) {
      _onAudioNotice?.call('被控端当前系统版本不支持系统音频采集（macOS 需 13.0+）');
    } else if (_micEnabled && (prevRoute != _micRouteKind || prevDev != _micDeviceName)) {
      if (_micRouteKind == 'virtual' && _micDeviceName.isNotEmpty) {
        _onAudioNotice?.call('麦克风已开启 · 已注入远端虚拟麦克风 ($_micDeviceName)');
      }
    }
    notifyListeners();
  }

  static int _linkBadgeToNativeInt(ZbLinkBadge badge) {
    switch (badge) {
      case ZbLinkBadge.lanDirect:
        return 0;
      case ZbLinkBadge.ipv6P2p:
        return 1;
      case ZbLinkBadge.natPunchP2p:
        return 2;
      case ZbLinkBadge.relayFallback:
        return 3;
    }
  }
  int get remoteScreenWidth => _remoteScreenWidth;
  int get remoteScreenHeight => _remoteScreenHeight;
  int get jpegQuality => _jpegQuality;
  bool get fillViewport => _fillViewport;
  bool get followHostResolution => _followHostResolution;
  bool get macScreenRecordingGranted => _macScreenRecordingGranted;
  bool get macAccessibilityGranted => _macAccessibilityGranted;
  bool get winSuperScreenDriverInstalled => _winSuperScreenDriverInstalled;
  bool get superScreenEnabled => _superScreenEnabled;

  bool get relativePointerLocked => _relativePointerLocked;
  bool get privacyScreenEnabled => _hostPrivacyMode.isActive;
  HostPrivacyMode get hostPrivacyMode => _hostPrivacyMode;
  PrivacyScreensaverConfig get privacyScreensaverConfig => _privacyConfig;
  bool get vrrLowLatencyEnabled => _vrrLowLatencyEnabled;
  bool get hudVisible => _hudVisible;
  TouchInteractionMode get touchMode => _touchMode;
  ZbModifierMappingProfile get modifierProfile => _modifierProfile;
  List<HudLayoutProfile> get hudProfiles => List<HudLayoutProfile>.unmodifiable(_hudProfiles);
  String get activeHudProfileId => _activeHudProfileId;
  HudLayoutProfile get activeHudProfile => _activeHudProfile;
  GyroAimSettings get gyroSettings => _gyroSettings;
  List<DiscoveredHost> get discoveredHosts => List<DiscoveredHost>.unmodifiable(_discoveredHosts);
  List<FileTransferItem> get transfers => List<FileTransferItem>.unmodifiable(_transfers);
  ClipboardSyncState get clipboardState => _clipboardState;
  bool get isNativeFfiLoaded => _ffi.isNativeLoaded;
  CloudSignalClient get cloudSignal => _cloudSignal;

  /// Updates live cross-network P2P badge & RTT (including 30s Relay -> P2P 0-RTT upgrades).
  void updateExternalP2pTelemetry(ZbLinkBadge badge, double rttMs) {
    if (_disposed) return;
    _externalLinkBadgeOverride = badge;
    if (rttMs > 0) _liveRttMs = rttMs;
    _metrics = ZbSessionMetrics(
      sessionId: _metrics.sessionId,
      linkBadge: badge,
      rttMs: _liveRttMs,
      pipelineLatencyMs: _liveRttMs + 2.5,
      fps: _metrics.fps,
      bitrateKbps: _metrics.bitrateKbps,
      packetLossPct: _metrics.packetLossPct,
    );
    _winNativeViewer?.setLinkInfo(_linkBadgeToNativeInt(badge), _liveRttMs);
    notifyListeners();
  }

  /// Refreshes local host status (`device_code_9`, `current_pin`, `active_sessions`) over
  /// strict 16-byte binary IPC (`GetStatusReq -> StatusSnapshot`).
  Future<void> refreshLocalDaemonStatus({String? customEndpoint}) async {
    if (Platform.isAndroid) return;
    LocalDaemonIpcClient? client;
    try {
      client = await LocalDaemonIpcClient.connectDefault(customEndpoint: customEndpoint);
      final status = await client.getStatus();
      _localDaemonStatus = status;
      _daemonConnected = true;
      _lastError = null;
      _cloudSignal.refreshRegistration();
    } on Object catch (err) {
      if (!_agentAutoLaunchAttempted && (Platform.isMacOS || Platform.isWindows)) {
        _agentAutoLaunchAttempted = true;
        final launched = await _tryLaunchBundledAgent();
        if (launched) {
          await Future<void>.delayed(const Duration(milliseconds: 500));
          try {
            await client?.close();
            client = await LocalDaemonIpcClient.connectDefault();
            _localDaemonStatus = await client.getStatus();
            _daemonConnected = true;
            _lastError = null;
            return;
          } on Object catch (retryErr) {
            _daemonConnected = false;
            _lastError = '已尝试启动 zb-agent，等待连接中 ($retryErr)';
            return;
          }
        }
      }
      _daemonConnected = false;
      _lastError = '本地守护进程未连接 ($err)';
    } finally {
      await client?.close();
      notifyListeners();
    }
  }

  /// Initializes desktop background services: local LAN IP detection, auto-launching bundled
  /// `zb-agent` (replacing any stale older `zb-agent` on macOS so TCC permissions are inherited),
  /// and starting UDP `47988` LAN broadcast discovery.
  Future<void> initializeDesktopServices({bool startHidden = false}) async {
    if (Platform.isAndroid) {
      try {
        final dirs = await _androidUpdaterChannel.invokeMapMethod<String, Object?>('getAppDirs');
        final filesDir = (dirs?['filesDir'] as String?)?.trim() ?? '';
        final deviceModel = (dirs?['deviceModel'] as String?)?.trim() ?? '';
        if (filesDir.isNotEmpty) {
          ViewerPrefs.setAndroidFilesDir(filesDir);
          _loadPersistedPrefs();
          _cloudSignal.reloadAccountFromDisk();
        }
        if (deviceModel.isNotEmpty) {
          _cloudSignal.setLocalDisplayName(deviceModel);
        }
      } on Object {
        // Non-fatal in widget tests.
      }
      await _detectLocalLanIp();
      await startLanDiscovery();
      await _cloudSignal.startIfConfigured();
      notifyListeners();
      return;
    }
    await _applyPreventSleepNative(_preventSleep);
    await _applyCloseBehaviorNative(closeToTray: _closeToTray, startHidden: startHidden);
    if (_autoStart) {
      if (Platform.isWindows) {
        WinNativeViewer.setAutoStart(true);
      } else if (Platform.isMacOS) {
        try {
          await _macSystemChannel.invokeMethod<bool>(
            'setAutoStart',
            <String, Object>{'enabled': true},
          );
        } on Object {
          // Ignore in tests.
        }
      }
    }
    await _detectLocalLanIp();
    if (Platform.isMacOS) {
      // Ensure the bundled zb-agent matches this ZeroBound.app build and inherits TCC permissions.
      await _restartBundledMacAgent();
      await refreshMacPermissions();
    } else if (Platform.isWindows) {
      // Ensure any stale/non-elevated zb-agent.exe is replaced by this elevated build's zb-agent.exe.
      await _restartBundledWinAgent();
      unawaited(_ensureWinFirewallRules());
      refreshWinSuperScreenStatus();
    }
    await refreshLocalDaemonStatus();
    await startLanDiscovery();
    await _cloudSignal.startIfConfigured();
  }

  void refreshWinSuperScreenStatus() {
    if (!Platform.isWindows || _disposed) return;
    _winSuperScreenDriverInstalled = WinNativeViewer.isSuperScreenDriverInstalled();
    notifyListeners();
  }

  Future<bool> installWinSuperScreenDriver() async {
    if (!Platform.isWindows) return false;
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final scriptPath = p.join(exeDir, 'install_super_screen.ps1');
      if (!File(scriptPath).existsSync()) {
        _lastError = '未找到安装脚本 install_super_screen.ps1';
        notifyListeners();
        return false;
      }
      final res = await Process.run(
        'powershell',
        <String>['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', scriptPath],
      );
      refreshWinSuperScreenStatus();
      if (res.exitCode != 0) {
        _lastError = '超级屏驱动安装未完成 (exit=${res.exitCode})';
        notifyListeners();
        return false;
      }
      _lastError = null;
      notifyListeners();
      return true;
    } on Object catch (err) {
      _lastError = '启动超级屏安装失败: $err';
      notifyListeners();
      return false;
    }
  }

  /// Toggles Windows Super Screen (Virtual Display) over `kind=8` (`SET_SUPER_SCREEN`).
  void setSuperScreen({
    required bool enabled,
    int? width,
    int? height,
    int? fps,
    bool? followHostResolution,
  }) {
    final targetW = width ?? (enabled ? 2560 : _remoteScreenWidth);
    final targetH = height ?? (enabled ? 1440 : _remoteScreenHeight);
    final targetFps = (fps ?? _streamConfig.fps).clamp(15, 240);
    _superScreenEnabled = enabled;
    if (enabled) {
      _followHostResolution = false;
    } else if (followHostResolution != null) {
      _followHostResolution = followHostResolution;
    }
    _streamConfig = _streamConfig.copyWith(
      useVirtualMonitor: enabled,
      width: targetW,
      height: targetH,
      fps: targetFps,
    );
    _persistViewerPrefs();
    unawaited(
      _notifyHighRefreshNative(
        targetFps: targetFps,
        vrrLowLatency: _vrrLowLatencyEnabled,
      ),
    );
    if (isStreaming && _hasLiveTransport) {
      if (enabled) {
        final packedB = ((targetH & 0xFFFF) << 16) | (targetFps & 0xFFFF);
        _sendLiveInput(8, targetW, packedB);
      } else {
        _sendLiveInput(8, 0, targetFps);
      }
    }
    notifyListeners();
  }

  /// Opens the native Win32 cascading Control Center menu over the live D3D11 SwapChain
  /// with zero black Flutter cutout artifacts.
  int openWinNativeMenu() {
    final v = _winNativeViewer;
    if (v == null) return 0;
    v.setMenuExtras(
      vrrLowLatency: _vrrLowLatencyEnabled,
      privacyMode: _hostPrivacyMode.wireValue,
    );
    return v.openNativeMenu(
      curWidth: _streamConfig.width,
      curHeight: _streamConfig.height,
      remoteWidth: _remoteScreenWidth,
      remoteHeight: _remoteScreenHeight,
      curFps: _streamConfig.fps,
      curQuality: _jpegQuality,
      fillViewport: _fillViewport,
      superScreenEnabled: _superScreenEnabled,
      isFullscreen: _isFullscreen,
      autoHideTopBar: _autoHideTopBar,
      statsHudVisible: _showStatsHud,
      followHostResolution: _followHostResolution,
    );
  }

  /// Read-only macOS TCC status check (`CGPreflightScreenCaptureAccess` + `AXIsProcessTrusted`).
  /// Never pops up system modal dialogs.
  Future<void> refreshMacPermissions() async {
    if (!Platform.isMacOS || _disposed) return;
    try {
      final res = await _macPermChannel.invokeMapMethod<String, Object?>('getStatus');
      if (res != null) {
        _macScreenRecordingGranted = (res['screenRecording'] as bool?) ?? true;
        _macAccessibilityGranted = (res['accessibility'] as bool?) ?? true;
        notifyListeners();
      }
    } on Object {
      // Non-fatal in widget tests where platform channel is absent.
    }
  }

  Future<void> requestMacScreenRecording() async {
    if (!Platform.isMacOS) return;
    try {
      await _macPermChannel.invokeMethod<bool>('requestScreenRecording');
      await refreshMacPermissions();
    } on Object {
      // Ignore if channel unavailable.
    }
  }

  Future<void> requestMacAccessibility() async {
    if (!Platform.isMacOS) return;
    try {
      await _macPermChannel.invokeMethod<bool>('requestAccessibility');
      await refreshMacPermissions();
    } on Object {
      // Ignore if channel unavailable.
    }
  }

  Future<void> _ensureWinFirewallRules() async {
    if (!Platform.isWindows) return;
    try {
      final uiExe = Platform.resolvedExecutable;
      final agentExe = p.join(p.dirname(uiExe), 'zb-agent.exe');
      final rules = <({String name, String dir, String program})>[
        (name: 'ZeroBound-UI-UDP-In', dir: 'in', program: uiExe),
        (name: 'ZeroBound-UI-UDP-Out', dir: 'out', program: uiExe),
        if (File(agentExe).existsSync()) ...<({String name, String dir, String program})>[
          (name: 'ZeroBound-Agent-UDP-In', dir: 'in', program: agentExe),
          (name: 'ZeroBound-Agent-UDP-Out', dir: 'out', program: agentExe),
        ],
      ];
      for (final r in rules) {
        await Process.run(
          'netsh',
          <String>['advfirewall', 'firewall', 'delete', 'rule', 'name=${r.name}'],
        );
        await Process.run(
          'netsh',
          <String>[
            'advfirewall',
            'firewall',
            'add',
            'rule',
            'name=${r.name}',
            'dir=${r.dir}',
            'action=allow',
            'protocol=UDP',
            'program=${r.program}',
            'profile=domain,private,public',
            'enable=yes',
          ],
        );
      }
    } on Object {
      // Non-fatal if user is running without Administrator privileges.
    }
  }

  Future<void> _restartBundledWinAgent() async {
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final svcExe = p.join(exeDir, 'zb-service.exe');
      final agentExe = p.join(exeDir, 'zb-agent.exe');

      // Prefer Session 0 `ZeroBoundService` (`NT AUTHORITY\SYSTEM`) so Windows UAC / Winlogon
      // secure desktop prompts are captured cleanly instead of black-screening!
      if (File(svcExe).existsSync()) {
        final expectedBin = '"$svcExe"';
        final qRes = await Process.run('sc.exe', const <String>['query', 'ZeroBoundService']);
        final qOut = '${qRes.stdout}\n${qRes.stderr}';
        final svcExists = qRes.exitCode == 0;
        var svcRunning = svcExists && qOut.toUpperCase().contains('RUNNING');

        if (!svcExists) {
          await Process.run('sc.exe', <String>[
            'create',
            'ZeroBoundService',
            'binPath=',
            expectedBin,
            'start=',
            'auto',
            'DisplayName=',
            'ZeroBound Remote Host Service',
          ]);
          await Process.run('sc.exe', const <String>['start', 'ZeroBoundService']);
        } else {
          final qcRes = await Process.run('sc.exe', const <String>['qc', 'ZeroBoundService']);
          final qcOut = '${qcRes.stdout}'.toLowerCase();
          final pathMatches = qcOut.contains(svcExe.toLowerCase());
          if (!pathMatches) {
            await Process.run('sc.exe', const <String>['stop', 'ZeroBoundService']);
            await Future<void>.delayed(const Duration(milliseconds: 350));
            await Process.run('sc.exe', <String>[
              'config',
              'ZeroBoundService',
              'binPath=',
              expectedBin,
              'start=',
              'auto',
            ]);
            await Process.run('sc.exe', const <String>['start', 'ZeroBoundService']);
          } else if (!svcRunning) {
            await Process.run('sc.exe', const <String>['start', 'ZeroBoundService']);
          }
        }

        for (var i = 0; i < 6; i++) {
          final check = await Process.run('sc.exe', const <String>['query', 'ZeroBoundService']);
          if (check.exitCode == 0 && '${check.stdout}'.toUpperCase().contains('RUNNING')) {
            svcRunning = true;
            break;
          }
          await Future<void>.delayed(const Duration(milliseconds: 250));
        }

        if (svcRunning) {
          // NEVER taskkill a SYSTEM zb-agent.exe managed by ZeroBoundService — killing and
          // relaunching from ZeroBound.exe would downgrade it from SYSTEM to plain Admin and
          // break UAC secure desktop capture!
          _agentAutoLaunchAttempted = true;
          await Future<void>.delayed(const Duration(milliseconds: 350));
          return;
        }
      }

      // Fallback when running without service privileges (e.g. non-admin dev environment).
      if (!File(agentExe).existsSync()) return;
      await Process.run('taskkill', const <String>['/F', '/IM', 'zb-agent.exe']);
      await Future<void>.delayed(const Duration(milliseconds: 200));
      await Process.start(
        agentExe,
        const <String>[],
        mode: ProcessStartMode.detached,
      );
      _agentAutoLaunchAttempted = true;
      await Future<void>.delayed(const Duration(milliseconds: 350));
    } on Object {
      // Non-fatal; refreshLocalDaemonStatus handles fallback.
    }
  }

  Future<void> _restartBundledMacAgent() async {
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final candidate = p.join(exeDir, 'zb-agent');
      if (!File(candidate).existsSync()) return;
      await Process.run('killall', const <String>['zb-agent']);
      await Future<void>.delayed(const Duration(milliseconds: 180));
      // Launch as normal child process so macOS TCC attributes Screen Recording & Accessibility
      // permissions directly to ZeroBound.app!
      await Process.start(
        candidate,
        const <String>[],
        mode: ProcessStartMode.normal,
      );
      _agentAutoLaunchAttempted = true;
      await Future<void>.delayed(const Duration(milliseconds: 350));
    } on Object {
      // Non-fatal; refreshLocalDaemonStatus handles fallback.
    }
  }

  /// Launches a dedicated separate desktop OS window (`--viewer`) for a remote session,
  /// matching UU Remote's multi-window UX where the device manager stays open independently.
  Future<bool> launchViewerWindow({
    required String hostAddr,
    required int port,
    required String displayName,
    String? pinCode,
    bool viewOnly = false,
    String remoteOs = '',
  }) async {
    if (!Platform.isMacOS && !Platform.isWindows) {
      return false;
    }
    try {
      // Reload latest disk prefs first in case user updated settings inside a viewer window!
      if (!isStreaming) {
        _loadPersistedPrefs();
      }
      final env = <String, String>{
        'ZB_VIEWER_MODE': '1',
        'ZB_VIEWER_HOST': hostAddr,
        'ZB_VIEWER_PORT': '$port',
        'ZB_VIEWER_NAME': displayName,
        if (pinCode != null && pinCode.trim().isNotEmpty) 'ZB_VIEWER_PIN': pinCode.trim(),
        'ZB_VIEWER_WIDTH': '${_streamConfig.width}',
        'ZB_VIEWER_HEIGHT': '${_streamConfig.height}',
        'ZB_VIEWER_FPS': '${_streamConfig.fps}',
        'ZB_VIEWER_QUALITY': '$_jpegQuality',
        'ZB_VIEWER_FOLLOW_HOST': _followHostResolution ? '1' : '0',
        'ZB_MODIFIER_PROFILE': '${_modifierProfile.wireValue}',
        if (remoteOs.trim().isNotEmpty) 'ZB_VIEWER_REMOTE_OS': remoteOs.trim(),
        if (_fillViewport) 'ZB_VIEWER_FILL': '1',
        if (viewOnly) 'ZB_VIEWER_VIEW_ONLY': '1',
      };
      await Process.start(
        Platform.resolvedExecutable,
        const <String>[],
        environment: env,
        mode: ProcessStartMode.detached,
      );
      return true;
    } on Object catch (err) {
      _lastError = '启动独立远控窗口失败: $err';
      notifyListeners();
      return false;
    }
  }

  /// Launches a standalone desktop Viewer window in Cross-Network P2P Hole-Punching mode
  /// targeting either a same-account `targetDeviceId` (UU Remote style 1-click auto-trust) or a
  /// 9-digit `targetCode9` via Cloudflare SignalHub.
  Future<bool> launchP2pViewerWindow({
    String targetDeviceId = '',
    int targetCode9 = 0,
    required String displayName,
    String? pinCode,
    bool viewOnly = false,
    String remoteOs = '',
  }) async {
    if (!Platform.isMacOS && !Platform.isWindows) {
      return false;
    }
    final signalUrl = _cloudSignal.account.signalUrl.trim();
    if (signalUrl.isEmpty) {
      _lastError = '未配置 Cloudflare 信令服务地址，请先点击左上角登录或配置信令地址';
      notifyListeners();
      return false;
    }
    try {
      if (!isStreaming) {
        _loadPersistedPrefs();
      }
      final env = <String, String>{
        'ZB_VIEWER_MODE': '1',
        'ZB_VIEWER_P2P': '1',
        'ZB_VIEWER_SIGNAL_URL': signalUrl,
        if (_cloudSignal.account.isSignedIn)
          'ZB_VIEWER_ACCOUNT_TOKEN': _cloudSignal.account.token,
        if (targetDeviceId.isNotEmpty) 'ZB_VIEWER_TARGET_DEVICE_ID': targetDeviceId,
        if (targetCode9 >= 100000000) 'ZB_VIEWER_TARGET_CODE9': '$targetCode9',
        'ZB_VIEWER_NAME': displayName,
        if (pinCode != null && pinCode.trim().isNotEmpty) 'ZB_VIEWER_PIN': pinCode.trim(),
        'ZB_VIEWER_WIDTH': '${_streamConfig.width}',
        'ZB_VIEWER_HEIGHT': '${_streamConfig.height}',
        'ZB_VIEWER_FPS': '${_streamConfig.fps}',
        'ZB_VIEWER_QUALITY': '$_jpegQuality',
        'ZB_VIEWER_FOLLOW_HOST': _followHostResolution ? '1' : '0',
        'ZB_MODIFIER_PROFILE': '${_modifierProfile.wireValue}',
        if (remoteOs.trim().isNotEmpty) 'ZB_VIEWER_REMOTE_OS': remoteOs.trim(),
        if (_fillViewport) 'ZB_VIEWER_FILL': '1',
        if (viewOnly) 'ZB_VIEWER_VIEW_ONLY': '1',
      };
      await Process.start(
        Platform.resolvedExecutable,
        const <String>[],
        environment: env,
        mode: ProcessStartMode.detached,
      );
      return true;
    } on Object catch (err) {
      _lastError = '启动跨网 P2P 远控窗口失败: $err';
      notifyListeners();
      return false;
    }
  }

  static bool _isVirtualAdapterName(String lowerName) {
    const virtualKeywords = <String>[
      'utun', 'awdl', 'llw', 'anpi', 'bridge', 'lo0', 'loopback',
      'docker', 'vethernet', 'wsl', 'hyper-v', 'vmware', 'virtual', '虚拟',
      'vbox', 'tailscale', 'zerotier', 'clash', 'mihomo', 'flclash', 'singbox',
      'sing-box', 'sing-tun', 'wintun', 'v2ray', 'xray', 'nekobox',
      'bluetooth', '蓝牙', 'teredo', 'isatap', 'pseudo',
      'tun', 'tap', 'wg', 'nordlynx', 'npcap', 'hamachi', 'radmin', 'meta',
    ];
    for (final kw in virtualKeywords) {
      if (lowerName.contains(kw)) return true;
    }
    return false;
  }

  static bool _isPhysicalAdapterName(String lowerName) {
    return lowerName == 'en0' ||
        lowerName == 'en1' ||
        lowerName.startsWith('eth') ||
        lowerName.startsWith('wlan') ||
        lowerName.contains('ethernet') ||
        lowerName.contains('以太网') ||
        lowerName.contains('wi-fi') ||
        lowerName.contains('wifi') ||
        lowerName.contains('无线');
  }

  static int _scoreLocalIpv4(String ifaceName, String ip) {
    if (ip == '127.0.0.1' || ip.startsWith('127.') || ip.startsWith('169.254.')) return -1000;
    // Clash FakeIP (198.18.0.0/15) & Tailscale/CGNAT (100.64.0.0/10)
    final octets = ip.split('.');
    if (octets.length != 4) return -1000;
    final o0 = int.tryParse(octets[0]) ?? -1;
    final o1 = int.tryParse(octets[1]) ?? -1;
    final o2 = int.tryParse(octets[2]) ?? -1;
    final o3 = int.tryParse(octets[3]) ?? -1;
    if (o0 < 0 || o1 < 0 || o2 < 0 || o3 < 0) return -1000;
    if (o0 == 198 && (o1 == 18 || o1 == 19)) return -900;
    if (o0 == 100 && o1 >= 64 && o1 <= 127) return -800;
    if (ip == '172.18.0.1' ||
        ip == '172.19.0.1' ||
        ip == '192.168.56.1' ||
        ip == '192.168.137.1') {
      return -500;
    }

    final lowerName = ifaceName.toLowerCase();
    if (_isVirtualAdapterName(lowerName)) return -500;

    var score = 0;
    if (_isPhysicalAdapterName(lowerName)) score += 100;
    if (o0 == 10 || (o0 == 192 && o1 == 168)) {
      score += 50;
    } else if (o0 == 172 && o1 >= 16 && o1 <= 31) {
      // Deprioritize WSL/Docker/Hyper-V virtual bridge gateways (e.g. 172.18.0.1)
      score += (o2 == 0 && o3 == 1) ? -120 : 15;
    } else {
      score += 5;
    }
    return score;
  }

  static String? _ipv4Prefix24(String ip) {
    final parts = ip.split('.');
    if (parts.length != 4) return null;
    return '${parts[0]}.${parts[1]}.${parts[2]}';
  }

  static String? _ipv4Prefix16(String ip) {
    final parts = ip.split('.');
    if (parts.length != 4) return null;
    return '${parts[0]}.${parts[1]}';
  }

  int _scorePeerAddress(String ip) {
    final p24 = _ipv4Prefix24(ip);
    final p16 = _ipv4Prefix16(ip);
    final local24 = _ipv4Prefix24(_localLanIp);
    final local16 = _ipv4Prefix16(_localLanIp);
    var score = 0;
    if (p24 != null && p24 == local24) {
      score += 1000;
    } else if (p24 != null && _localPhysicalIps.any((String lip) => _ipv4Prefix24(lip) == p24)) {
      score += 600;
    } else if (p16 != null && p16 == local16) {
      score += 400;
    }
    if (ip.startsWith('10.') || ip.startsWith('192.168.')) {
      score += 100;
    } else if (ip.startsWith('172.')) {
      score += 30;
    }
    return score;
  }

  Future<void> _detectLocalLanIp() async {
    try {
      final interfaces = await NetworkInterface.list(
        type: InternetAddressType.IPv4,
        includeLoopback: false,
      );
      String? bestIp;
      int bestScore = -9999;
      _localPhysicalIps.clear();
      for (final iface in interfaces) {
        for (final addr in iface.addresses) {
          _localAllIps.add(addr.address);
          if (addr.isLoopback) continue;
          final sc = _scoreLocalIpv4(iface.name, addr.address);
          if (sc >= 0) {
            _localPhysicalIps.add(addr.address);
          }
          if (sc > bestScore) {
            bestScore = sc;
            bestIp = addr.address;
          }
        }
      }
      if (bestIp != null) {
        _localLanIp = bestIp;
        notifyListeners();
      }
    } on Object {
      // Keep default 127.0.0.1 fallback if interface enumeration fails.
    }
  }

  Future<bool> _tryLaunchBundledAgent() async {
    try {
      final exeDir = p.dirname(Platform.resolvedExecutable);
      final agentName = Platform.isWindows ? 'zb-agent.exe' : 'zb-agent';
      final candidates = <String>[
        p.join(exeDir, agentName),
        p.join(exeDir, '..', 'MacOS', agentName),
      ];
      for (final candidate in candidates) {
        if (File(candidate).existsSync()) {
          await Process.start(
            candidate,
            const <String>[],
            mode: Platform.isMacOS ? ProcessStartMode.normal : ProcessStartMode.detached,
          );
          return true;
        }
      }
    } on Object {
      // Non-fatal: user may run zb-agent separately.
    }
    return false;
  }

  /// Starts UDP `47988` LAN broadcast discovery and responder so Mac/Windows peers on the same
  /// subnet automatically discover each other within seconds.
  /// Strictly skipped inside standalone viewer windows (`ZB_VIEWER_MODE=1`) so a viewer process
  /// never broadcasts duplicate discovery beacons for the same machine.
  Future<void> startLanDiscovery() async {
    if (Platform.environment['ZB_VIEWER_MODE'] == '1') return;
    if (_lanSocket != null || _disposed) return;
    try {
      RawDatagramSocket socket;
      try {
        socket = await RawDatagramSocket.bind(
          InternetAddress.anyIPv4,
          47988,
          reuseAddress: true,
        );
      } on Object {
        socket = await RawDatagramSocket.bind(InternetAddress.anyIPv4, 0);
      }
      socket.broadcastEnabled = true;
      _lanSocket = socket;
      socket.listen(
        (RawSocketEvent event) {
          if (event != RawSocketEvent.read) return;
          final dg = socket.receive();
          if (dg == null) return;
          _handleLanDiscoveryDatagram(dg.address, dg.port, dg.data);
        },
        onError: (_) {},
      );
      triggerLanScan();
      _lanScanTimer?.cancel();
      _lanScanTimer = Timer.periodic(const Duration(seconds: 3), (_) {
        _pruneStaleLanPeers();
        triggerLanScan();
      });
    } on Object {
      // Non-fatal if OS blocks UDP 47988.
    }
  }

  /// Refreshes LAN discovery, Cloudflare same-account live online status, local daemon status,
  /// and OS permissions in one unified action.
  Future<void> refreshAllDevices() async {
    _pruneStaleLanPeers();
    triggerLanScan();
    unawaited(_cloudSignal.requestDeviceListRefresh());
    unawaited(refreshLocalDaemonStatus());
    unawaited(refreshMacPermissions());
    refreshWinSuperScreenStatus();
  }

  /// Removes or transitions LAN peers that stopped replying to UDP `47988` discovery (> 10s),
  /// so powering off a LAN machine or switching it to cellular/WAN updates status in real time.
  void _pruneStaleLanPeers() {
    final nowMs = DateTime.now().millisecondsSinceEpoch;
    var changed = false;
    final next = <DiscoveredHost>[];
    for (final h in _discoveredHosts) {
      if (h.isCloudPeer) {
        next.add(h);
        continue;
      }
      final lastSeen = _lanPeerLastSeenMs[h.hostId];
      if (lastSeen != null && nowMs - lastSeen > 10000) {
        _lanPeerLastSeenMs.remove(h.hostId);
        changed = true;
        final cid = h.cloudDeviceId;
        final cloudDev = cid != null ? _latestCloudDevicesById[cid] : null;
        if (cloudDev != null) {
          next.add(
            DiscoveredHost(
              hostId: h.hostId,
              displayName: cloudDev.hostname,
              address: cloudDev.online ? '跨网 P2P' : '离线',
              port: 47990,
              osTag: cloudDev.osTag,
              deviceCode9: cloudDev.deviceCode9 >= 100000000 ? cloudDev.deviceCode9 : h.deviceCode9,
              rttHintMs: _cloudSignal.signalRttMs.toDouble(),
              hasIpv6: h.hasIpv6,
              isOnline: cloudDev.online,
              isCloudPeer: true,
              cloudDeviceId: cloudDev.deviceId,
              sameAccount: true,
              natType: cloudDev.natType,
            ),
          );
        }
        // LAN-only stale peer is dropped from the list.
      } else {
        next.add(h);
      }
    }
    if (changed) {
      _discoveredHosts
        ..clear()
        ..addAll(next);
      _sortDiscoveredHosts();
      notifyListeners();
    }
  }

  void _sortDiscoveredHosts() {
    _discoveredHosts.sort((DiscoveredHost a, DiscoveredHost b) {
      int rank(DiscoveredHost h) {
        if (!h.isOnline) return 2;
        return h.isCloudPeer ? 1 : 0;
      }

      final r = rank(a).compareTo(rank(b));
      if (r != 0) return r;
      return a.displayName.toLowerCase().compareTo(b.displayName.toLowerCase());
    });
  }

  /// Sends UDP `47988` LAN discovery probes across both global broadcast and each physical LAN
  /// subnet broadcast (prevents Windows virtual adapters from swallowing `255.255.255.255`).
  void triggerLanScan() {
    final socket = _lanSocket;
    if (socket == null || _disposed) return;
    _lastLanScanSentUs = DateTime.now().microsecondsSinceEpoch;
    final payload = utf8.encode(_buildLanPacket('ZB_DISCOVER'));
    final targets = <String>{'255.255.255.255'};
    for (final ip in _localPhysicalIps) {
      final p24 = _ipv4Prefix24(ip);
      if (p24 != null) targets.add('$p24.255');
    }
    for (final t in targets) {
      try {
        socket.send(payload, InternetAddress(t), 47988);
      } on Object {
        // Ignore transient broadcast failure on isolated interfaces.
      }
    }
  }

  String _buildLanPacket(String kind) {
    final code = _localDaemonStatus?.deviceCode9 ?? 0;
    final osTag = currentLocalOsTag();
    final preferredName = _cloudSignal.localDisplayName.trim();
    final rawName = preferredName.isNotEmpty ? preferredName : Platform.localHostname;
    final hostName = rawName.replaceAll('|', '_');
    return '$kind|$hostName|$osTag|$code|47990';
  }

  static bool _looksLikeIpv4(String s) {
    final parts = s.split('.');
    if (parts.length != 4) return false;
    for (final part in parts) {
      final n = int.tryParse(part);
      if (n == null || n < 0 || n > 255) return false;
    }
    return true;
  }

  static String _canonicalHostKey({
    required String hostName,
    required String osTag,
    required int deviceCode9,
    required String address,
  }) {
    if (deviceCode9 > 100000000) {
      return 'dev-$deviceCode9';
    }
    final normName = hostName.trim().toLowerCase();
    final normOs = osTag.trim().toLowerCase();
    if (normName.isNotEmpty && !_looksLikeIpv4(normName)) {
      return 'host-$normName-$normOs';
    }
    return 'lan-$address';
  }

  void _handleLanDiscoveryDatagram(InternetAddress src, int srcPort, List<int> data) {
    if (src.isLoopback || _localAllIps.contains(src.address)) return;
    final text = utf8.decode(data, allowMalformed: true).trim();
    final parts = text.split('|');
    if (parts.length < 5) return;
    final kind = parts[0];
    if (kind != 'ZB_DISCOVER' && kind != 'ZB_ANNOUNCE') return;

    final hostName = parts[1].isEmpty ? src.address : parts[1];
    final osTag = parts[2].trim().isEmpty ? 'Unknown' : parts[2].trim();
    final code = int.tryParse(parts[3]) ?? 0;
    final mediaPort = int.tryParse(parts[4]) ?? 47990;

    // Ignore packets from our own hostname + OS arriving over an undetected secondary/virtual NIC
    final localHostNorm = Platform.localHostname.trim().toLowerCase();
    final localDisplayNorm = _cloudSignal.localDisplayName.trim().toLowerCase();
    final localOsTag = currentLocalOsTag().toLowerCase();
    final localCode = _localDaemonStatus?.deviceCode9 ?? 0;
    final incomingNameNorm = hostName.trim().toLowerCase();
    if ((localCode > 100000000 && code == localCode) ||
        (osTag.toLowerCase() == localOsTag &&
            ((localHostNorm.isNotEmpty && incomingNameNorm == localHostNorm) ||
                (localDisplayNorm.isNotEmpty && incomingNameNorm == localDisplayNorm)))) {
      return;
    }

    final canonicalId = _canonicalHostKey(
      hostName: hostName,
      osTag: osTag,
      deviceCode9: code,
      address: src.address,
    );

    double measuredRttMs = 0.8;
    if (kind == 'ZB_ANNOUNCE' && _lastLanScanSentUs > 0) {
      final deltaUs = DateTime.now().microsecondsSinceEpoch - _lastLanScanSentUs;
      if (deltaUs > 0 && deltaUs <= 2000000) {
        measuredRttMs = (deltaUs / 1000.0).clamp(0.3, 199.9);
      }
    }

    upsertDiscoveredHost(
      DiscoveredHost(
        hostId: canonicalId,
        displayName: hostName,
        address: src.address,
        port: mediaPort,
        osTag: osTag,
        deviceCode9: code >= 100000000 ? code : 100000000,
        rttHintMs: measuredRttMs,
      ),
    );

    if (kind == 'ZB_DISCOVER') {
      final reply = utf8.encode(_buildLanPacket('ZB_ANNOUNCE'));
      try {
        _lanSocket?.send(reply, src, srcPort);
      } on Object {
        // Ignore transient reply error.
      }
    }
  }

  /// Sends 8-byte binary `StartHostCtrl` over local IPC and updates snapshot.
  Future<void> applyLocalHostConfig(DaemonHostConfig hostConfig) async {
    if (Platform.isAndroid) return;
    LocalDaemonIpcClient? client;
    try {
      client = await LocalDaemonIpcClient.connectDefault();
      _localDaemonStatus = await client.startHostCtrl(hostConfig);
      _daemonConnected = true;
      _lastError = null;
    } on Object catch (err) {
      _lastError = '更新被控配置失败: $err';
    } finally {
      await client?.close();
      notifyListeners();
    }
  }

  /// Responds to an incoming connection authorization prompt via 8-byte binary `SessionDecision`.
  Future<SessionDecisionAck?> sendIncomingSessionDecision({
    required int sessionId,
    required bool accepted,
    required bool enablePrivacyScreen,
  }) async {
    LocalDaemonIpcClient? client;
    try {
      client = await LocalDaemonIpcClient.connectDefault();
      return await client.sendSessionDecision(
        SessionDecisionPayload(
          sessionId: sessionId,
          accepted: accepted,
          enablePrivacyScreen: enablePrivacyScreen,
        ),
      );
    } on Object catch (err) {
      _lastError = '发送会话授权决策失败: $err';
      notifyListeners();
      return null;
    } finally {
      await client?.close();
    }
  }

  /// Registers or merges a LAN discovered host by canonical machine identity (deviceCode9 or
  /// normalized hostname+OS), preferring the best-matching local LAN subnet IP so multi-NIC
  /// hosts (e.g. Ethernet + Wi-Fi) or multi-window machines never appear twice!
  void upsertDiscoveredHost(DiscoveredHost host) {
    final normName = host.displayName.trim().toLowerCase();
    final normOs = host.osTag.trim().toLowerCase();
    final hasRealName = normName.isNotEmpty && !_looksLikeIpv4(normName);

    final idx = _discoveredHosts.indexWhere((DiscoveredHost h) {
      if (h.hostId == host.hostId) return true;
      if (host.deviceCode9 > 100000000 && h.deviceCode9 == host.deviceCode9) return true;
      if (hasRealName &&
          h.displayName.trim().toLowerCase() == normName &&
          h.osTag.trim().toLowerCase() == normOs) {
        return true;
      }
      return false;
    });

    if (idx >= 0) {
      final existing = _discoveredHosts[idx];
      final existingScore = existing.isCloudPeer ? -1000 : _scorePeerAddress(existing.address);
      final incomingScore = host.isCloudPeer ? -1000 : _scorePeerAddress(host.address);
      // LAN peers always override cloud-only placeholders (Tier 0 LAN direct priority).
      final useIncomingAddr =
          (existing.isCloudPeer && !host.isCloudPeer) ||
          (!host.isCloudPeer && (incomingScore > existingScore || existing.address == host.address));
      final bestCode = host.deviceCode9 > 100000000
          ? host.deviceCode9
          : existing.deviceCode9;
      final bestName = hasRealName ? host.displayName : existing.displayName;
      final mergedOsTag = mergeOsTags(host.osTag, existing.osTag, deviceName: bestName);
      final smoothedRtt = (!host.isCloudPeer && !existing.isCloudPeer && existing.rttHintMs > 0)
          ? (existing.rttHintMs * 0.6 + host.rttHintMs * 0.4)
          : host.rttHintMs;
      // Preserve existing.hostId when merging so sidebar selection stays stable across packets.
      _discoveredHosts[idx] = DiscoveredHost(
        hostId: existing.hostId,
        displayName: bestName,
        address: useIncomingAddr ? host.address : existing.address,
        port: useIncomingAddr ? host.port : existing.port,
        osTag: mergedOsTag,
        deviceCode9: bestCode,
        rttHintMs: smoothedRtt,
        hasIpv6: host.hasIpv6 || existing.hasIpv6,
        isOnline: host.isOnline || (!existing.isCloudPeer && existing.isOnline),
        isCloudPeer: existing.isCloudPeer && host.isCloudPeer,
        cloudDeviceId: host.cloudDeviceId ?? existing.cloudDeviceId,
        sameAccount: host.sameAccount || existing.sameAccount,
        natType: host.natType ?? existing.natType,
      );
      if (!host.isCloudPeer) {
        _lanPeerLastSeenMs[existing.hostId] = DateTime.now().millisecondsSinceEpoch;
      }
    } else {
      _discoveredHosts.add(host);
      if (!host.isCloudPeer) {
        _lanPeerLastSeenMs[host.hostId] = DateTime.now().millisecondsSinceEpoch;
      }
    }
    _sortDiscoveredHosts();
    notifyListeners();
  }

  /// Synchronizes same-account remote devices pushed by Cloudflare `SignalHub` while preserving
  /// Tier 0 LAN direct priority for devices reachable on the local subnet.
  void _mergeCloudAccountDevices(List<CloudAccountDevice> cloudDevices) {
    _latestCloudDevicesById
      ..clear()
      ..addEntries(
        cloudDevices.map((CloudAccountDevice d) => MapEntry<String, CloudAccountDevice>(d.deviceId, d)),
      );
    final activeCloudIds = _latestCloudDevicesById.keys.toSet();
    // Remove cloud-only entries that are no longer bound to the current account (e.g. logout).
    _discoveredHosts.removeWhere(
      (DiscoveredHost h) =>
          h.isCloudPeer && (h.cloudDeviceId == null || !activeCloudIds.contains(h.cloudDeviceId)),
    );

    for (final dev in cloudDevices) {
      final normName = dev.hostname.trim().toLowerCase();
      final normOs = dev.osTag.trim().toLowerCase();
      final idx = _discoveredHosts.indexWhere((DiscoveredHost existing) {
        if (existing.cloudDeviceId != null && existing.cloudDeviceId == dev.deviceId) return true;
        if (dev.deviceCode9 > 100000000 && existing.deviceCode9 == dev.deviceCode9) return true;
        if (normName.isNotEmpty &&
            existing.displayName.trim().toLowerCase() == normName &&
            existing.osTag.trim().toLowerCase() == normOs) {
          return true;
        }
        return false;
      });

      if (idx >= 0) {
        final existing = _discoveredHosts[idx];
        if (!existing.isCloudPeer) {
          // Device is ALSO on LAN: keep Tier 0 LAN address & tag as same-account.
          _discoveredHosts[idx] = DiscoveredHost(
            hostId: existing.hostId,
            displayName: existing.displayName,
            address: existing.address,
            port: existing.port,
            osTag: mergeOsTags(existing.osTag, dev.osTag, deviceName: existing.displayName),
            deviceCode9: dev.deviceCode9 > 100000000 ? dev.deviceCode9 : existing.deviceCode9,
            rttHintMs: existing.rttHintMs,
            hasIpv6: existing.hasIpv6,
            isOnline: true,
            isCloudPeer: false,
            cloudDeviceId: dev.deviceId,
            sameAccount: true,
            natType: dev.natType,
          );
        } else {
          // Pure cross-network device: update live online status & metadata.
          _discoveredHosts[idx] = DiscoveredHost(
            hostId: existing.hostId,
            displayName: dev.hostname,
            address: dev.online ? '跨网 P2P' : '离线',
            port: 47990,
            osTag: mergeOsTags(dev.osTag, existing.osTag, deviceName: dev.hostname),
            deviceCode9: dev.deviceCode9 > 100000000 ? dev.deviceCode9 : existing.deviceCode9,
            rttHintMs: _cloudSignal.signalRttMs.toDouble(),
            hasIpv6: existing.hasIpv6,
            isOnline: dev.online,
            isCloudPeer: true,
            cloudDeviceId: dev.deviceId,
            sameAccount: true,
            natType: dev.natType,
          );
        }
      } else {
        _discoveredHosts.add(
          DiscoveredHost(
            hostId: 'cloud-${dev.deviceId}',
            displayName: dev.hostname,
            address: dev.online ? '跨网 P2P' : '离线',
            port: 47990,
            osTag: dev.osTag,
            deviceCode9: dev.deviceCode9 >= 100000000 ? dev.deviceCode9 : 100000000,
            rttHintMs: _cloudSignal.signalRttMs.toDouble(),
            isOnline: dev.online,
            isCloudPeer: true,
            cloudDeviceId: dev.deviceId,
            sameAccount: true,
            natType: dev.natType,
          ),
        );
      }
    }
    _sortDiscoveredHosts();
    notifyListeners();
  }

  void setFollowHostResolution(bool follow) {
    _followHostResolution = follow;
    if (follow) {
      _superScreenEnabled = false;
      _streamConfig = _streamConfig.copyWith(
        useVirtualMonitor: false,
        width: _remoteScreenWidth,
        height: _remoteScreenHeight,
      );
      if (isStreaming && _hasLiveTransport) {
        _sendLiveInput(8, 0, _streamConfig.fps);
        _sendLiveInput(5, _remoteScreenWidth, _streamConfig.fps);
      }
    }
    _persistViewerPrefs();
    notifyListeners();
  }

  void updateStreamConfig(ZbStreamConfig next, {bool? followHost}) {
    final resChanged = next.width != _streamConfig.width || next.height != _streamConfig.height;
    final wasSuperScreen = _superScreenEnabled;
    if (followHost != null) {
      _followHostResolution = followHost;
    } else if (resChanged) {
      _followHostResolution = false;
    }
    var updated = next;
    // Explicitly picking a normal resolution preset exits Super Screen cleanly so
    // menu checkmarks and persisted prefs stay 100% consistent!
    if (followHost == false && _superScreenEnabled) {
      _superScreenEnabled = false;
      updated = next.copyWith(useVirtualMonitor: false);
    }
    _streamConfig = updated.copyWith(fps: updated.fps.clamp(15, 240));
    _persistViewerPrefs();
    unawaited(
      _notifyHighRefreshNative(
        targetFps: _streamConfig.fps,
        vrrLowLatency: _vrrLowLatencyEnabled,
      ),
    );
    if (isStreaming && _hasLiveTransport) {
      if (wasSuperScreen && !_superScreenEnabled) {
        _sendLiveInput(8, 0, _streamConfig.fps);
      }
      _sendLiveInput(5, _streamConfig.width, _streamConfig.fps);
    }
    notifyListeners();
  }

  /// Toggles VRR / ProMotion / DXGI `ALLOW_TEARING` low-latency presentation mode.
  void setVrrLowLatencyEnabled(bool enabled) {
    if (_vrrLowLatencyEnabled == enabled) return;
    _vrrLowLatencyEnabled = enabled;
    _persistViewerPrefs();
    _winNativeViewer?.setMenuExtras(
      vrrLowLatency: enabled,
      privacyMode: _hostPrivacyMode.wireValue,
    );
    unawaited(
      _notifyHighRefreshNative(
        targetFps: _streamConfig.fps,
        vrrLowLatency: enabled,
      ),
    );
    notifyListeners();
  }

  Future<void> _notifyHighRefreshNative({
    required int targetFps,
    required bool vrrLowLatency,
  }) async {
    final args = <String, Object>{
      'targetFps': targetFps.clamp(30, 240),
      'vrrLowLatency': vrrLowLatency,
    };
    if (Platform.isMacOS) {
      try {
        await _macVideoChannel.invokeMethod<void>('configureHighRefresh', args);
      } on MissingPluginException {
        // Fallback to native_surface channel below.
      } on Object {
        // Ignore transient channel error.
      }
    } else if (Platform.isAndroid) {
      try {
        await _androidVideoChannel.invokeMethod<void>('configureHighRefresh', args);
      } on MissingPluginException {
        // Fallback to native_surface channel below.
      } on Object {
        // Ignore transient channel error.
      }
    }
    await _surfaceChannel.configureHighRefresh(
      targetFps: targetFps,
      vrrLowLatency: vrrLowLatency,
    );
  }

  void setJpegQuality(int qualityPct) {
    _jpegQuality = qualityPct.clamp(35, 95);
    _persistViewerPrefs();
    if (isStreaming && _hasLiveTransport) {
      _sendLiveInput(6, _jpegQuality, 0);
    }
    notifyListeners();
  }

  void setFillViewport(bool fill) {
    if (_fillViewport == fill) return;
    _fillViewport = fill;
    _persistViewerPrefs();
    if (_nativeMacVideoActive) {
      unawaited(_macVideoChannel.invokeMethod<void>('setFillViewport', <String, Object>{'fill': fill}));
    }
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel.invokeMethod<void>('setFillViewport', <String, Object>{'fill': fill}),
      );
    }
    _winNativeViewer?.setFillViewport(fill);
    notifyListeners();
  }

  void setRemoteOsHint(String remoteOs) {
    _remoteOsHint = remoteOs.trim();
    if (Platform.isMacOS && _nativeMacVideoActive && _remoteOsHint.isNotEmpty) {
      unawaited(
        _macVideoChannel.invokeMethod<void>(
          'setModifierProfile',
          <String, Object>{
            'profile': _modifierProfile.wireValue,
            'remoteOs': _remoteOsHint,
          },
        ),
      );
    }
  }

  void setModifierProfile(ZbModifierMappingProfile profile) {
    _modifierProfile = profile;
    _persistViewerPrefs();
    if (Platform.isMacOS && _nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>(
          'setModifierProfile',
          <String, Object>{
            'profile': profile.wireValue,
            if (_remoteOsHint.isNotEmpty) 'remoteOs': _remoteOsHint,
          },
        ),
      );
    }
    notifyListeners();
  }

  void setTouchMode(TouchInteractionMode mode) {
    _touchMode = mode;
    notifyListeners();
  }

  void setHudVisible(bool visible) {
    _hudVisible = visible;
    notifyListeners();
  }

  void setActiveHudProfile(HudLayoutProfile profile) {
    profile.validate();
    final updated = HudProfileStore.instance.upsertProfile(profile, activate: true);
    _hudProfiles = List<HudLayoutProfile>.of(updated.profiles);
    _activeHudProfileId = updated.activeProfileId;
    _activeHudProfile = updated.activeProfile;
    notifyListeners();
  }

  void selectHudProfile(String profileId) {
    final updated = HudProfileStore.instance.setActiveProfileId(profileId);
    _hudProfiles = List<HudLayoutProfile>.of(updated.profiles);
    _activeHudProfileId = updated.activeProfileId;
    _activeHudProfile = updated.activeProfile;
    notifyListeners();
  }

  void saveHudProfiles(List<HudLayoutProfile> profiles, String activeProfileId) {
    final updated = HudProfileStore.instance.saveSync(profiles, activeProfileId);
    _hudProfiles = List<HudLayoutProfile>.of(updated.profiles);
    _activeHudProfileId = updated.activeProfileId;
    _activeHudProfile = updated.activeProfile;
    notifyListeners();
  }

  void resetBuiltInHudPresets({bool keepCustomProfiles = true}) {
    final updated = HudProfileStore.instance.resetBuiltInPresets(
      keepCustomProfiles: keepCustomProfiles,
    );
    _hudProfiles = List<HudLayoutProfile>.of(updated.profiles);
    _activeHudProfileId = updated.activeProfileId;
    _activeHudProfile = updated.activeProfile;
    notifyListeners();
  }

  void _handleNativeIdrRequested(String reason) {
    if (_disposed || !isStreaming) return;
    if (_hasLiveTransport) {
      _sendLiveInput(7, 0, 0);
    }
  }

  void _handleSurfaceLifecycleChanged(String state, int width, int height, bool valid) {
    if (_disposed || !isStreaming || !valid) return;
    if (state == 'created' || state == 'changed' || state == 'resumed') {
      requestKeyframe();
    }
  }

  /// Requests an immediate IDR keyframe refresh across the active live transport & Android surface.
  void requestKeyframe() {
    if (_disposed || !isStreaming) return;
    if (_hasLiveTransport) {
      _sendLiveInput(7, 0, 0);
    }
    if (Platform.isAndroid) {
      unawaited(_surfaceChannel.requestSurfaceIdr());
    }
  }

  /// Shows the Android native IME proxy (`EditText` + `InputConnectionWrapper`) for Chinese / CJK input.
  Future<bool> showAndroidNativeIme({bool directSend = false}) {
    return _surfaceChannel.showNativeIme(directSend: directSend);
  }

  /// Hides the Android native IME proxy and dismisses the soft keyboard.
  Future<void> hideAndroidNativeIme() {
    return _surfaceChannel.hideNativeIme();
  }

  /// Registers or clears Android native IME commit/special-key callbacks.
  void setAndroidImeCallback({
    void Function(String text, bool handledNatively)? onCommitText,
    void Function(String key, int hidCode, int repeat, bool handledNatively)? onSpecialKey,
  }) {
    _surfaceChannel.setImeCallback(
      onCommitText: onCommitText,
      onSpecialKey: onSpecialKey,
    );
  }

  void setGyroSettings(GyroAimSettings settings) {
    _gyroSettings = settings;
    notifyListeners();
  }

  /// Validates a 9-digit device code (`100000000..=999999999`) with optional spaces/dashes.
  static int? parseDeviceCode9(String raw) {
    final digits = raw.replaceAll(RegExp(r'[^0-9]'), '');
    if (digits.length != 9) return null;
    final parsed = int.tryParse(digits);
    if (parsed == null || parsed < 100000000 || parsed > 999999999) {
      return null;
    }
    return parsed;
  }

  /// Validates a 6-digit dynamic pairing PIN.
  static bool isValidPin6(String raw) => RegExp(r'^[0-9]{6}$').hasMatch(raw.trim());

  /// Single-window P2P connection path (used on Android and compact mobile shells) that
  /// performs Cloudflare SignalHub + Rust 6-tier P2P punch via `libzb_ffi.so`, then streams
  /// zero-copy directly inside the active Activity window.
  Future<bool> connectInWindowP2p({
    String targetDeviceId = '',
    int targetCode9 = 0,
    required String displayName,
    String? pinCode,
    bool viewOnly = false,
    void Function(String status)? onProgress,
  }) async {
    if (_lifecycle == SessionLifecycleState.connecting || isStreaming) {
      return false;
    }
    final acc = _cloudSignal.account;
    final signalUrl =
        acc.signalUrl.trim().isNotEmpty ? acc.signalUrl.trim() : kDefaultCloudSignalUrl;
    _lastError = null;
    _inWindowP2pStatus = '正在初始化跨网 P2P 打洞引擎...';
    _lifecycle = SessionLifecycleState.connecting;
    onProgress?.call(_inWindowP2pStatus);
    notifyListeners();

    await _closeInWindowP2pTunnel();
    final gen = ++_inWindowP2pGen;
    try {
      final tunnel = await CloudSignalClient.connectClientP2p(
        signalUrl: signalUrl,
        accountToken: acc.isSignedIn ? acc.token : '',
        targetDeviceId: targetDeviceId,
        targetCode9: targetCode9,
        pinCode: pinCode ?? '',
        fallbackDisplayName: displayName,
        onProgress: (String txt) {
          if (gen != _inWindowP2pGen || _disposed) return;
          _inWindowP2pStatus = txt;
          onProgress?.call(txt);
          notifyListeners();
        },
      );
      if (gen != _inWindowP2pGen || _disposed) {
        await tunnel.close();
        return false;
      }
      _inWindowP2pTunnel = tunnel;
      _inWindowP2pStatus = '加密直连已建立，正在启动零拷贝硬解画面...';
      onProgress?.call(_inWindowP2pStatus);
      // Reset to idle briefly so connectToHost acquires connecting state cleanly.
      _lifecycle = SessionLifecycleState.idle;
      setViewOnlyMode(viewOnly);
      final cfg = _streamConfig.copyWith(
        hostId: 'p2p-${targetDeviceId.isNotEmpty ? targetDeviceId : targetCode9}',
        targetAddr: '127.0.0.1',
        port: tunnel.localTunnelPort,
      );
      final ok = await connectToHost(
        config: cfg,
        pinCode: pinCode,
        linkBadgeOverride: tunnel.linkBadge,
      );
      if (!ok) {
        await _closeInWindowP2pTunnel();
        return false;
      }
      updateExternalP2pTelemetry(tunnel.linkBadge, tunnel.rttMs);
      String peerOsTag = 'Unknown';
      for (final h in _discoveredHosts) {
        if ((targetDeviceId.isNotEmpty && h.cloudDeviceId == targetDeviceId) ||
            (targetCode9 >= 100000000 && h.deviceCode9 == targetCode9)) {
          peerOsTag = h.osTag;
          break;
        }
      }
      recordRecentConnection(
        targetKey: targetDeviceId.isNotEmpty ? 'cloud-$targetDeviceId' : 'code-$targetCode9',
        displayName: tunnel.peerDisplayName,
        osTag: peerOsTag,
        address: '跨网 P2P',
        deviceCode9: targetCode9,
        isCloudPeer: true,
        cloudDeviceId: targetDeviceId.isNotEmpty ? targetDeviceId : null,
      );

      _inWindowP2pPollTimer?.cancel();
      _inWindowP2pPollTimer = Timer.periodic(const Duration(seconds: 1), (_) {
        final active = _inWindowP2pTunnel;
        if (active == null || _disposed || !isStreaming) return;
        final st = P2pFfi.pollStatus(active.sessionHandle);
        if (st.ok) {
          updateExternalP2pTelemetry(st.linkBadge, st.rttMs);
          if (st.upgradedToP2p && active.relayBridge != null) {
            unawaited(active.relayBridge!.close());
            active.relayBridge = null;
          }
        }
      });
      return true;
    } on Object catch (err) {
      final cancelled = gen != _inWindowP2pGen || _disposed;
      await _closeInWindowP2pTunnel();
      if (cancelled || _disposed) return false;
      _lifecycle = SessionLifecycleState.idle;
      _activeSessionId = 0;
      _lastError = err.toString().replaceFirst('Bad state: ', '');
      _inWindowP2pStatus = '';
      notifyListeners();
      return false;
    }
  }

  Future<void> _closeInWindowP2pTunnel() async {
    _inWindowP2pGen++;
    _inWindowP2pPollTimer?.cancel();
    _inWindowP2pPollTimer = null;
    final t = _inWindowP2pTunnel;
    _inWindowP2pTunnel = null;
    if (t != null) {
      await t.close();
    }
    _inWindowP2pStatus = '';
  }

  /// Initiates a zero-copy client session, binds the native rendering surface via
  /// `com.zerobound/native_surface`, and starts wait-free metrics polling.
  Future<bool> connectToHost({
    required ZbStreamConfig config,
    String? pinCode,
    ZbLinkBadge? linkBadgeOverride,
  }) async {
    if (_lifecycle == SessionLifecycleState.connecting || isStreaming) {
      return false;
    }
    _micEnabled = false;
    _micRouteKind = '';
    _micDeviceName = '';
    if (pinCode != null && pinCode.isNotEmpty && !isValidPin6(pinCode)) {
      _lastError = '动态配对 PIN 必须为 6 位数字';
      notifyListeners();
      return false;
    }

    _lastError = null;
    _externalLinkBadgeOverride = linkBadgeOverride;
    _streamConfig = config;
    _lifecycle = SessionLifecycleState.connecting;
    notifyListeners();

    final sessionId = _nextLocalSessionSeq++;
    _activeSessionId = sessionId;

    // 1A. macOS native zero-copy Hardware H.264 path (AVSampleBufferDisplayLayer @ 120Hz)
    if (Platform.isMacOS) {
      if (!_macVideoHandlerBound) {
        _macVideoHandlerBound = true;
        _macVideoChannel.setMethodCallHandler((MethodCall call) async {
          if (_disposed) return;
          if (call.method == 'onMetrics' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final fps = (map['fps'] as num?)?.toDouble() ?? _metrics.fps;
            final kbps = (map['bitrateKbps'] as num?)?.toInt() ?? _metrics.bitrateKbps;
            final rtt = (map['rttMs'] as num?)?.toDouble() ?? _liveRttMs;
            final rw = (map['remoteW'] as num?)?.toInt();
            final rh = (map['remoteH'] as num?)?.toInt();
            if (rw != null && rw > 0) _remoteScreenWidth = rw;
            if (rh != null && rh > 0) _remoteScreenHeight = rh;
            if (_externalLinkBadgeOverride == null) {
              _liveRttMs = rtt;
            }
            _metrics = ZbSessionMetrics(
              sessionId: _activeSessionId,
              linkBadge: _metrics.linkBadge,
              rttMs: _liveRttMs,
              pipelineLatencyMs: _liveRttMs + 2.5,
              fps: fps,
              bitrateKbps: kbps,
              packetLossPct: 0.0,
            );
            notifyListeners();
          } else if (call.method == 'onFullScreenChanged' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final fs = (map['fullScreen'] as bool?) ?? false;
            if (_isFullscreen != fs) {
              _isFullscreen = fs;
              notifyListeners();
            }
          } else if (call.method == 'onFileDropHover' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final hovering = (map['hovering'] as bool?) ?? false;
            if (_fileDropHovering != hovering) {
              _fileDropHovering = hovering;
              notifyListeners();
            }
          } else if (call.method == 'onFileTransferProgress' && call.arguments is Map) {
            _applyDragTransferEvent(call.arguments as Map<Object?, Object?>);
          } else if (call.method == 'onAudioStatus' && call.arguments is Map) {
            _handleAudioStatusEvent(call.arguments as Map<Object?, Object?>);
          } else if (call.method == 'onPrivacyStatus' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final mode = (map['mode'] as num?)?.toInt() ?? 0;
            final style = (map['style'] as num?)?.toInt() ?? 0;
            final reason = (map['reason'] as num?)?.toInt() ?? 0;
            _handleHostPrivacyStatusUpdate(mode, style, reason);
          } else if (call.method == 'onWindowBlur') {
            releaseAllKeys();
          } else if (call.method == 'onDisconnected') {
            if (isStreaming) {
              unawaited(disconnect());
            }
          }
        });
      }
      try {
        final pin6 = (pinCode != null && pinCode.trim().length == 6) ? pinCode.trim() : '000000';
        final requestedWidth = (_followHostResolution && !_superScreenEnabled) ? 0 : config.width;
        final res = await _macVideoChannel.invokeMapMethod<String, Object?>(
          'start',
          <String, Object>{
            'host': config.targetAddr,
            'port': config.port,
            'pin': pin6,
            'width': requestedWidth,
            'fps': config.fps,
            'quality': _jpegQuality,
            'fill': _fillViewport,
            'topInset': _autoHideTopBar ? 0.0 : 34.0,
            'remoteAudioEnabled': _remoteAudioEnabled,
            'vrrLowLatency': _vrrLowLatencyEnabled,
            'modifierProfile': _modifierProfile.wireValue,
            if (_remoteOsHint.isNotEmpty) 'remoteOs': _remoteOsHint,
          },
        );
        if (res != null && res['ok'] == true) {
          _nativeMacVideoActive = true;
          _decodeEngineBadge = 'VT硬解';
          _remoteScreenWidth = (res['width'] as num?)?.toInt() ?? 1920;
          _remoteScreenHeight = (res['height'] as num?)?.toInt() ?? 1080;
          if (_followHostResolution && !_superScreenEnabled) {
            _streamConfig = _streamConfig.copyWith(
              width: _remoteScreenWidth,
              height: _remoteScreenHeight,
            );
          }
          _liveRttMs = (res['rttMs'] as num?)?.toDouble() ?? 1.0;
          _lifecycle = SessionLifecycleState.streaming;
          _metrics = ZbSessionMetrics(
            sessionId: sessionId,
            linkBadge: _externalLinkBadgeOverride ?? _inferInitialLinkBadge(config.targetAddr),
            rttMs: _liveRttMs,
            pipelineLatencyMs: _liveRttMs + 2.5,
            fps: 0.0,
            bitrateKbps: 0,
            packetLossPct: 0.0,
          );
          if (_superScreenEnabled) {
            final packedB = ((_streamConfig.height & 0xFFFF) << 16) | (_streamConfig.fps & 0xFFFF);
            _sendLiveInput(8, _streamConfig.width, packedB);
          }
          unawaited(_syncMacViewOnly(_viewOnlyMode));
          notifyListeners();
          return true;
        }
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = (res?['error'] as String?) ?? '连接远端主机失败';
        notifyListeners();
        return false;
      } on MissingPluginException {
        // Fallback to Dart TCP path if native video channel is absent (e.g. widget tests).
      } on Object catch (err) {
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = '连接远端主机失败 ($err)';
        notifyListeners();
        return false;
      }
    }

    // 1A-Win. Windows Zero-Copy Native GPU Viewer (D3D11VA hardware H.264 + DXGI FLIP_DISCARD
    // SwapChain + native Win32 input on a dedicated C++ thread, zero Dart UI thread blocking!).
    if (Platform.isWindows) {
      final pin6 = (pinCode != null && pinCode.trim().length == 6) ? pinCode.trim() : '000000';
      final requestedWidth = (_followHostResolution && !_superScreenEnabled) ? 0 : config.width;
      final nativeViewer = WinNativeViewer.tryStart(
        host: config.targetAddr,
        port: config.port,
        pin: pin6,
        targetWidth: requestedWidth,
        fps: config.fps,
        quality: _jpegQuality,
        fillViewport: _fillViewport,
        topInsetDip: _autoHideTopBar ? 0 : 34,
      );
      if (nativeViewer != null) {
        final deadline = DateTime.now().add(const Duration(seconds: 6));
        WinViewerPollSnapshot snap = nativeViewer.poll();
        while (snap.state == 0 && DateTime.now().isBefore(deadline) && !_disposed) {
          await Future<void>.delayed(const Duration(milliseconds: 20));
          snap = nativeViewer.poll();
        }
        if (snap.state == 1 && !_disposed) {
          _winNativeViewer = nativeViewer;
          _decodeEngineBadge = snap.decodeBadge;
          _remoteScreenWidth = snap.remoteWidth;
          _remoteScreenHeight = snap.remoteHeight;
          if (_followHostResolution && !_superScreenEnabled) {
            _streamConfig = _streamConfig.copyWith(
              width: _remoteScreenWidth,
              height: _remoteScreenHeight,
            );
          }
          _liveRttMs = snap.rttMs > 0 ? snap.rttMs : 1.0;
          _lifecycle = SessionLifecycleState.streaming;
          _metrics = ZbSessionMetrics(
            sessionId: sessionId,
            linkBadge: _externalLinkBadgeOverride ?? _inferInitialLinkBadge(config.targetAddr),
            rttMs: _liveRttMs,
            pipelineLatencyMs: _liveRttMs + 2.0,
            fps: snap.fps,
            bitrateKbps: snap.bitrateKbps,
            packetLossPct: 0.0,
          );
          nativeViewer.setLinkInfo(
            _linkBadgeToNativeInt(_metrics.linkBadge),
            _externalLinkBadgeOverride != null ? _liveRttMs : 0.0,
          );
          nativeViewer.setViewOnly(_viewOnlyMode);
          nativeViewer.setAudioConfig(remoteAudio: _remoteAudioEnabled, mic: false);
          nativeViewer.setStatsHudVisible(_showStatsHud);
          nativeViewer.show();
          if (_superScreenEnabled) {
            final packedB = ((_streamConfig.height & 0xFFFF) << 16) | (_streamConfig.fps & 0xFFFF);
            _sendLiveInput(8, _streamConfig.width, packedB);
          }
          _startWinViewerPolling();
          notifyListeners();
          return true;
        }
        final errText = nativeViewer.getLastError();
        nativeViewer.dispose();
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = errText.isNotEmpty
            ? errText
            : '连接远端主机 ${config.targetAddr}:${config.port} 超时或失败';
        notifyListeners();
        return false;
      }
    }

    // 1A-Android. Android Zero-Copy Hardware MediaCodec -> SurfaceView path
    if (Platform.isAndroid) {
      if (!_androidVideoHandlerBound) {
        _androidVideoHandlerBound = true;
        _androidVideoChannel.setMethodCallHandler((MethodCall call) async {
          if (_disposed) return;
          if (call.method == 'onMetrics' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final fps = (map['fps'] as num?)?.toDouble() ?? _metrics.fps;
            final kbps = (map['bitrateKbps'] as num?)?.toInt() ?? _metrics.bitrateKbps;
            final rtt = (map['rttMs'] as num?)?.toDouble() ?? _liveRttMs;
            final rw = (map['remoteW'] as num?)?.toInt();
            final rh = (map['remoteH'] as num?)?.toInt();
            if (rw != null && rw > 0) _remoteScreenWidth = rw;
            if (rh != null && rh > 0) _remoteScreenHeight = rh;
            if (_externalLinkBadgeOverride == null) {
              _liveRttMs = rtt;
            }
            _metrics = ZbSessionMetrics(
              sessionId: _activeSessionId,
              linkBadge: _metrics.linkBadge,
              rttMs: _liveRttMs,
              pipelineLatencyMs: _liveRttMs + 3.0,
              fps: fps,
              bitrateKbps: kbps,
              packetLossPct: 0.0,
            );
            notifyListeners();
          } else if (call.method == 'onAudioStatus' && call.arguments is Map) {
            _handleAudioStatusEvent(call.arguments as Map<Object?, Object?>);
          } else if (call.method == 'onPrivacyStatus' && call.arguments is Map) {
            final map = call.arguments as Map<Object?, Object?>;
            final mode = (map['mode'] as num?)?.toInt() ?? 0;
            final style = (map['style'] as num?)?.toInt() ?? 0;
            final reason = (map['reason'] as num?)?.toInt() ?? 0;
            _handleHostPrivacyStatusUpdate(mode, style, reason);
          } else if (call.method == 'onDisconnected') {
            if (call.arguments is Map) {
              final reason = ((call.arguments as Map<Object?, Object?>)['reason'] as String?) ?? '';
              if (reason.isNotEmpty) _lastError = reason;
            }
            if (isStreaming) {
              unawaited(disconnect());
            }
          }
        });
      }
      try {
        final pin6 = (pinCode != null && pinCode.trim().length == 6) ? pinCode.trim() : '000000';
        final requestedWidth = (_followHostResolution && !_superScreenEnabled) ? 0 : config.width;
        final res = await _androidVideoChannel.invokeMapMethod<String, Object?>(
          'start',
          <String, Object>{
            'host': config.targetAddr,
            'port': config.port,
            'pin': pin6,
            'width': requestedWidth,
            'fps': config.fps,
            'quality': _jpegQuality,
            'fill': _fillViewport,
            'remoteAudioEnabled': _remoteAudioEnabled,
            'landscape': true,
          },
        );
        if (res != null && res['ok'] == true) {
          _nativeAndroidVideoActive = true;
          _decodeEngineBadge = 'MediaCodec硬解';
          _remoteScreenWidth = (res['width'] as num?)?.toInt() ?? 1920;
          _remoteScreenHeight = (res['height'] as num?)?.toInt() ?? 1080;
          if (_followHostResolution && !_superScreenEnabled) {
            _streamConfig = _streamConfig.copyWith(
              width: _remoteScreenWidth,
              height: _remoteScreenHeight,
            );
          }
          _liveRttMs = (res['rttMs'] as num?)?.toDouble() ?? 1.0;
          _lifecycle = SessionLifecycleState.streaming;
          _metrics = ZbSessionMetrics(
            sessionId: sessionId,
            linkBadge: _externalLinkBadgeOverride ?? _inferInitialLinkBadge(config.targetAddr),
            rttMs: _liveRttMs,
            pipelineLatencyMs: _liveRttMs + 3.0,
            fps: 0.0,
            bitrateKbps: 0,
            packetLossPct: 0.0,
          );
          if (_superScreenEnabled) {
            final packedB = ((_streamConfig.height & 0xFFFF) << 16) | (_streamConfig.fps & 0xFFFF);
            _sendLiveInput(8, _streamConfig.width, packedB);
          }
          if (_viewOnlyMode) {
            unawaited(
              _androidVideoChannel.invokeMethod<void>(
                'setViewOnly',
                <String, Object>{'enabled': true},
              ),
            );
          }
          unawaited(_surfaceChannel.setStreamActive(true));
          _sendLiveInput(7, 0, 0); // Request immediate first-frame IDR keyframe
          notifyListeners();
          return true;
        }
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = (res?['error'] as String?) ?? '连接远端主机失败';
        notifyListeners();
        return false;
      } on MissingPluginException {
        // Fallback to Dart path in unit/widget tests without Android platform channel.
      } on Object catch (err) {
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = '连接远端主机失败 ($err)';
        notifyListeners();
        return false;
      }
    }

    // 1B. Fallback TCP ZBH2 / ZBHI path (e.g. Linux / tests / missing DLL)
    _winH264Decoder?.dispose();
    _winH264Decoder = WinH264Decoder.tryOpen();
    _decodeEngineBadge = _winH264Decoder != null ? 'CPU软解回退' : 'JPEG';
    final helloMagic = _winH264Decoder != null ? 'ZBH2' : 'ZBHI';

    final connectSw = Stopwatch()..start();
    Socket? liveSock;
    try {
      liveSock = await Socket.connect(
        config.targetAddr,
        config.port,
        timeout: const Duration(seconds: 4),
      );
      liveSock.setOption(SocketOption.tcpNoDelay, true);
      final pin6 = (pinCode != null && pinCode.trim().length == 6)
          ? pinCode.trim()
          : '000000';
      liveSock.add(utf8.encode('$helloMagic$pin6'));
      await liveSock.flush();

      final handshakeCompleter = Completer<Uint8List>();
      final hsBuf = BytesBuilder(copy: false);
      late StreamSubscription<Uint8List> hsSub;
      hsSub = liveSock.listen(
        (Uint8List chunk) {
          if (!handshakeCompleter.isCompleted) {
            hsBuf.add(chunk);
            if (hsBuf.length >= 8) {
              final all = hsBuf.takeBytes();
              handshakeCompleter.complete(all.sublist(0, 8));
              if (all.length > 8) {
                _rxPending = Uint8List.fromList(all.sublist(8));
              }
            }
          } else {
            _onLiveStreamChunk(chunk);
          }
        },
        onError: (Object err) {
          if (!handshakeCompleter.isCompleted) {
            handshakeCompleter.completeError(err);
          } else {
            _lastError = '远端连接中断: $err';
            unawaited(disconnect());
          }
        },
        onDone: () {
          if (!handshakeCompleter.isCompleted) {
            handshakeCompleter.completeError(
              const FormatException('远端主机关闭了连接（请检查 6 位 PIN 或被控端是否运行）'),
            );
          } else if (isStreaming) {
            unawaited(disconnect());
          }
        },
      );

      final reply = await handshakeCompleter.future
          .timeout(const Duration(seconds: 4));
      connectSw.stop();
      _liveRttMs = (connectSw.elapsedMicroseconds / 1000.0).clamp(0.4, 200.0);

      if (reply.length >= 4 &&
          reply[0] == 0x5A &&
          reply[1] == 0x42 &&
          reply[2] == 0x50 &&
          reply[3] == 0x4D) {
        await hsSub.cancel();
        liveSock.destroy();
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = 'Mac 被控端尚未完成「录屏与系统录音」授权（请在 Mac 端 ZeroBound 主界面点击授权后重启）';
        notifyListeners();
        return false;
      }

      if (reply.length < 4 ||
          reply[0] != 0x5A ||
          reply[1] != 0x42 ||
          reply[2] != 0x4F ||
          reply[3] != 0x4B) {
        await hsSub.cancel();
        liveSock.destroy();
        _lifecycle = SessionLifecycleState.idle;
        _activeSessionId = 0;
        _lastError = '配对 PIN 校验失败或被控端拒绝连接';
        notifyListeners();
        return false;
      }

      final bd = ByteData.sublistView(reply);
      _remoteScreenWidth = bd.getUint16(4, Endian.little);
      _remoteScreenHeight = bd.getUint16(6, Endian.little);
      _streamConfig = _streamConfig.copyWith(
        width: _remoteScreenWidth,
        height: _remoteScreenHeight,
      );
      _liveSocket = liveSock;
      _liveSub = hsSub;
      _rxFramesInWindow = 0;
      _rxBytesInWindow = 0;
      _rxWindowStartMs = DateTime.now().millisecondsSinceEpoch;
      if (_rxPending.isNotEmpty) {
        _drainLiveFrames();
      }
    } on Object catch (err) {
      liveSock?.destroy();
      _lifecycle = SessionLifecycleState.idle;
      _activeSessionId = 0;
      _lastError = '连接远端主机 ${config.targetAddr}:${config.port} 失败 ($err)';
      notifyListeners();
      return false;
    }

    final attachStatus = await _surfaceChannel.attachNativeSurface(
      runtimeAddr: _ffi.runtimeHandleAddress,
      sessionId: sessionId,
      targetFps: config.fps.toDouble(),
    );
    if (attachStatus != ZbFfiStatus.ok && _ffi.isNativeLoaded) {
      await _closeLiveSocket();
      _lifecycle = SessionLifecycleState.idle;
      _activeSessionId = 0;
      _lastError = '原生零拷贝视频表面绑定失败 (status=$attachStatus)';
      notifyListeners();
      return false;
    }

    await _surfaceChannel.setStreamActive(true);
    _lifecycle = SessionLifecycleState.streaming;
    final initial = ZbSessionMetrics.initial(sessionId);
    _metrics = ZbSessionMetrics(
      sessionId: initial.sessionId,
      linkBadge: _externalLinkBadgeOverride ?? _inferInitialLinkBadge(config.targetAddr),
      rttMs: _liveRttMs,
      pipelineLatencyMs: _liveRttMs + 4.2,
      fps: initial.fps,
      bitrateKbps: initial.bitrateKbps,
      packetLossPct: 0.0,
    );
    _startMetricsPolling();
    // Follow host's real native resolution on connect instead of forcing 1080p!
    _sendLiveInput(5, _remoteScreenWidth, _streamConfig.fps);
    _sendLiveInput(6, _jpegQuality, 0);
    _sendLiveInput(7, 0, 0); // Request immediate IDR keyframe
    notifyListeners();
    return true;
  }

  void _onLiveStreamChunk(Uint8List chunk) {
    if (_disposed || chunk.isEmpty) return;
    if (_rxPending.isEmpty) {
      _rxPending = chunk;
    } else {
      final merged = Uint8List(_rxPending.length + chunk.length);
      merged.setRange(0, _rxPending.length, _rxPending);
      merged.setRange(_rxPending.length, merged.length, chunk);
      _rxPending = merged;
    }
    _drainLiveFrames();
  }

  void _drainLiveFrames() {
    var offset = 0;
    Uint8List? newestJpeg;
    final h264Frames = <Uint8List>[];
    final len = _rxPending.length;
    final bd = ByteData.sublistView(_rxPending);

    while (len - offset >= 13) {
      final ftype = _rxPending[offset];
      if (ftype != 0x01 &&
          ftype != 0x02 &&
          ftype != 0x04 &&
          ftype != 0x06 &&
          ftype != 0x07 &&
          ftype != 0x0A) {
        _rxPending = Uint8List(0);
        return;
      }
      final frameLen = bd.getUint32(offset + 1, Endian.little);
      final maxFrameLen = ftype == 0x06 ? 33 * 1024 * 1024 : 16 * 1024 * 1024;
      if (frameLen == 0 || frameLen > maxFrameLen) {
        _rxPending = Uint8List(0);
        return;
      }
      final totalNeed = 13 + frameLen;
      if (len - offset < totalNeed) {
        break;
      }
      if (ftype == 0x0A && frameLen >= 4) {
        final modeRaw = _rxPending[offset + 13];
        final styleRaw = _rxPending[offset + 14];
        final reasonRaw = _rxPending[offset + 16];
        _handleHostPrivacyStatusUpdate(modeRaw, styleRaw, reasonRaw);
      } else if (ftype == 0x01 || ftype == 0x02) {
        final payload = Uint8List.fromList(
          _rxPending.sublist(offset + 13, offset + totalNeed),
        );
        if (ftype == 0x02) {
          h264Frames.add(payload);
        } else {
          newestJpeg = payload;
        }
      }
      offset += totalNeed;
      _rxBytesInWindow += totalNeed;
    }

    if (offset > 0) {
      _rxPending = offset >= len
          ? Uint8List(0)
          : Uint8List.fromList(_rxPending.sublist(offset));
    }

    // Decode all incoming H.264 access units in order (P-frames depend on prior frames),
    // then upload only the latest decoded RGBA frame to GPU texture.
    if (h264Frames.isNotEmpty && _winH264Decoder != null) {
      ({Uint8List rgba, int width, int height})? lastRgba;
      for (final au in h264Frames) {
        final decoded = _winH264Decoder!.decodeAnnexB(au);
        if (decoded != null) {
          lastRgba = decoded;
        }
      }
      if (lastRgba != null && _inFlightDecodes < 2) {
        _inFlightDecodes++;
        final seq = ++_decodeSeq;
        final frame = lastRgba;
        ui.decodeImageFromPixels(
          frame.rgba,
          frame.width,
          frame.height,
          ui.PixelFormat.rgba8888,
          (ui.Image img) => _onDecodedImageReady(seq, img),
        );
      }
      return;
    }

    if (newestJpeg != null) {
      _latestFrameBytes = newestJpeg;
      if (_inFlightDecodes < 2) {
        _inFlightDecodes++;
        final seq = ++_decodeSeq;
        ui.decodeImageFromList(
          newestJpeg,
          (ui.Image img) => _onDecodedImageReady(seq, img),
        );
      }
    }
  }

  void _onDecodedImageReady(int seq, ui.Image img) {
    _inFlightDecodes = (_inFlightDecodes - 1).clamp(0, 8);
    if (_disposed || !isStreaming || seq < _appliedSeq) {
      img.dispose();
      return;
    }
    _appliedSeq = seq;
    final prev = _decodedFrame;
    _decodedFrame = img;
    prev?.dispose();
    _rxFramesInWindow++;

    final nowMs = DateTime.now().millisecondsSinceEpoch;
    final elapsedMs = nowMs - _rxWindowStartMs;
    if (elapsedMs >= 500) {
      final fps = (_rxFramesInWindow * 1000.0) / elapsedMs;
      final kbps = (_rxBytesInWindow * 8.0) / elapsedMs;
      _metrics = ZbSessionMetrics(
        sessionId: _activeSessionId,
        linkBadge: _metrics.linkBadge,
        rttMs: _liveRttMs,
        pipelineLatencyMs: _liveRttMs + 2.8,
        fps: fps,
        bitrateKbps: kbps.round(),
        packetLossPct: 0.0,
      );
      _rxFramesInWindow = 0;
      _rxBytesInWindow = 0;
      _rxWindowStartMs = nowMs;
    }
    notifyListeners();
  }

  void _startWinViewerPolling() {
    _winViewerPollTimer?.cancel();
    _winViewerPollTimer = Timer.periodic(const Duration(milliseconds: 80), (_) {
      final v = _winNativeViewer;
      if (_disposed || v == null || !isStreaming) return;
      final snap = v.poll();
      if (snap.videoClicked) {
        _onNativeVideoClicked?.call();
      }
      if (snap.topEdgeHovered) {
        _onWinTopEdgeHover?.call();
      }
      if (snap.cornerBtnClicked) {
        _onWinCornerMenuRequested?.call();
        // TrackPopupMenuEx blocks synchronously; discard pre-menu stale snapshot fields!
        return;
      }
      if (snap.isFullscreen != _isFullscreen) {
        _isFullscreen = snap.isFullscreen;
        notifyListeners();
      }
      if (snap.state != 1) {
        final errText = v.getLastError();
        if (errText.isNotEmpty) _lastError = errText;
        unawaited(disconnect());
        return;
      }
      final tr = v.pollTransferStatus();
      if (tr != null) {
        final ver = (tr['version'] as num?)?.toInt() ?? -1;
        if (ver != _lastWinTransferVersion) {
          _lastWinTransferVersion = ver;
          _applyDragTransferEvent(tr);
        }
      } else if (_activeDragTransfer != null && _activeDragTransfer!.completed) {
        _activeDragTransfer = null;
        notifyListeners();
      }
      final audSt = v.pollAudioStatus();
      if (audSt != null) {
        _handleAudioStatusEvent(audSt);
      }
      final privSt = v.pollPrivacyStatus();
      if (privSt != null) {
        _handleHostPrivacyStatusUpdate(privSt.mode, privSt.style, privSt.reason);
      }
      final nextBadge = snap.decodeBadge;
      final changed = snap.remoteWidth != _remoteScreenWidth ||
          snap.remoteHeight != _remoteScreenHeight ||
          nextBadge != _decodeEngineBadge ||
          (snap.fps - _metrics.fps).abs() >= 0.5 ||
          (snap.bitrateKbps - _metrics.bitrateKbps).abs() >= 50;
      if (changed) {
        _decodeEngineBadge = nextBadge;
        _remoteScreenWidth = snap.remoteWidth;
        _remoteScreenHeight = snap.remoteHeight;
        if (_externalLinkBadgeOverride == null && snap.rttMs > 0) {
          _liveRttMs = snap.rttMs;
        }
        _metrics = ZbSessionMetrics(
          sessionId: _activeSessionId,
          linkBadge: _metrics.linkBadge,
          rttMs: _liveRttMs,
          pipelineLatencyMs: _liveRttMs + snap.decodeMs,
          fps: snap.fps,
          bitrateKbps: snap.bitrateKbps,
          packetLossPct: 0.0,
        );
        notifyListeners();
      }
    });
  }

  void _sendLiveInput(int kind, int a, int b) {
    if (!isStreaming) return;
    final winV = _winNativeViewer;
    if (winV != null) {
      winV.sendInput(kind, a, b);
      return;
    }
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>(
          'sendInput',
          <String, Object>{'kind': kind, 'a': a, 'b': b},
        ),
      );
      return;
    }
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel.invokeMethod<void>(
          'sendInput',
          <String, Object>{'kind': kind, 'a': a, 'b': b},
        ),
      );
      return;
    }
    final sock = _liveSocket;
    if (sock == null) return;
    final pkt = Uint8List(10);
    final bd = ByteData.sublistView(pkt);
    pkt[0] = 0x03;
    pkt[1] = kind;
    bd.setInt32(2, a, Endian.little);
    bd.setInt32(6, b, Endian.little);
    try {
      sock.add(pkt);
    } on Object {
      // Ignore transient write error; onDone/onError handles disconnect.
    }
  }

  void pullRemoteSelectedFiles({bool fromEdgeDrag = false}) {
    if (!isStreaming || _viewOnlyMode) return;
    final winV = _winNativeViewer;
    if (winV != null) {
      winV.pullRemoteFiles();
      return;
    }
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>(
          'pullRemoteFiles',
          <String, Object>{'fromEdgeDrag': fromEdgeDrag},
        ),
      );
    }
  }

  void _applyDragTransferEvent(Map<Object?, Object?> map) {
    if (_disposed) return;
    final tid = (map['transferId'] as num?)?.toInt() ?? 0;
    final name = (map['name'] as String?) ?? '文件';
    final total = (map['totalBytes'] as num?)?.toInt() ?? 0;
    final sent = (map['sentBytes'] as num?)?.toInt() ?? 0;
    final isUpload = (map['isUpload'] as bool?) ?? true;
    final completed = (map['completed'] as bool?) ?? false;
    final ok = (map['ok'] as bool?) ?? false;
    final savedPath = (map['savedPath'] as String?) ?? '';
    final err = (map['error'] as String?) ?? '';

    final cur = _activeDragTransfer;
    if (cur != null &&
        !cur.completed &&
        cur.isUpload == isUpload &&
        tid > 0 &&
        cur.transferId > 0 &&
        tid != cur.transferId &&
        completed) {
      // Ignore late ACK for an earlier file while a newer file is already streaming.
      return;
    }

    _activeDragTransfer = ActiveDragTransferStatus(
      transferId: tid,
      fileName: name,
      totalBytes: total,
      sentBytes: sent,
      completed: completed,
      ok: ok,
      isUpload: isUpload,
      savedPath: savedPath,
      error: err,
    );

    if (tid > 0) {
      final item = FileTransferItem(
        transferId: tid,
        sanitizedName: name,
        totalBytes: total,
        transferredBytes: ok && completed ? total : sent,
        speedBytesPerSec: 0,
        isUpload: isUpload,
        resumedFromBitmap: false,
        completed: completed,
        errorMessage: (!ok && completed) ? (err.isNotEmpty ? err : '传输失败') : null,
      );
      final idx = _transfers.indexWhere((FileTransferItem t) => t.transferId == tid);
      if (idx >= 0) {
        _transfers[idx] = item;
      } else {
        _transfers.insert(0, item);
        if (_transfers.length > 50) _transfers.removeLast();
      }
    }

    _dragTransferHideTimer?.cancel();
    if (completed) {
      _dragTransferHideTimer = Timer(const Duration(seconds: 4), () {
        if (!_disposed && _activeDragTransfer?.transferId == tid && _activeDragTransfer?.completed == true) {
          _activeDragTransfer = null;
          notifyListeners();
        }
      });
    }
    notifyListeners();
  }

  Future<void> _closeLiveSocket() async {
    _trailingMouseTimer?.cancel();
    _trailingMouseTimer = null;
    _pendingMouseX = null;
    _pendingMouseY = null;
    _lastSentU16X = -1;
    _lastSentU16Y = -1;
    _micEnabled = false;
    _micRouteKind = '';
    _micDeviceName = '';
    _dragTransferHideTimer?.cancel();
    _dragTransferHideTimer = null;
    _fileDropHovering = false;
    _activeDragTransfer = null;
    _lastWinTransferVersion = -1;
    _winViewerPollTimer?.cancel();
    _winViewerPollTimer = null;
    final winV = _winNativeViewer;
    _winNativeViewer = null;
    winV?.dispose();
    if (_nativeMacVideoActive) {
      _nativeMacVideoActive = false;
      try {
        await _macVideoChannel.invokeMethod<void>('stop');
      } on Object {
        // Ignore if native channel is already detached.
      }
    }
    if (_nativeAndroidVideoActive) {
      _nativeAndroidVideoActive = false;
      try {
        await _androidVideoChannel.invokeMethod<void>('stop');
      } on Object {
        // Ignore if Android native channel is already detached.
      }
    }
    await _closeInWindowP2pTunnel();
    final sub = _liveSub;
    _liveSub = null;
    await sub?.cancel();
    final sock = _liveSocket;
    _liveSocket = null;
    sock?.destroy();
    _winH264Decoder?.dispose();
    _winH264Decoder = null;
    _rxPending = Uint8List(0);
    _latestFrameBytes = null;
    _decodedFrame?.dispose();
    _decodedFrame = null;
    _inFlightDecodes = 0;
  }

  ZbLinkBadge _inferInitialLinkBadge(String targetAddr) {
    if (targetAddr.contains(':')) {
      return ZbLinkBadge.ipv6P2p;
    }
    if (targetAddr.startsWith('10.') ||
        targetAddr.startsWith('192.168.') ||
        targetAddr.startsWith('127.') ||
        RegExp(r'^172\.(1[6-9]|2[0-9]|3[0-1])\.').hasMatch(targetAddr)) {
      return ZbLinkBadge.lanDirect;
    }
    return ZbLinkBadge.natPunchP2p;
  }

  void _startMetricsPolling() {
    _metricsTimer?.cancel();
    _metricsTimer = Timer.periodic(const Duration(milliseconds: 250), (_) {
      if (!isStreaming || _activeSessionId == 0 || _liveSocket != null) return;
      final live = _ffi.getSessionMetrics(_activeSessionId);
      if (live != null) {
        _metrics = live;
        notifyListeners();
      }
    });
  }

  /// Disconnects active session, releases all pressed keys (`releaseAllKeys`), detaches
  /// the native zero-copy surface, and returns to idle state.
  Future<void> disconnect() async {
    if (_lifecycle == SessionLifecycleState.idle) return;
    _lifecycle = SessionLifecycleState.disconnecting;
    notifyListeners();

    _metricsTimer?.cancel();
    _metricsTimer = null;

    final wasLiveTcp = _hasLiveTransport;
    releaseAllKeys();
    await _surfaceChannel.hideNativeIme();
    await _closeLiveSocket();
    await setRelativePointerLock(false);
    await _surfaceChannel.setAndroidGyroAim(enabled: false);
    await _surfaceChannel.detachNativeSurface();
    await _surfaceChannel.setStreamActive(false);

    if (_activeSessionId != 0 && !wasLiveTcp) {
      _ffi.disconnectHost(_activeSessionId);
      _ffi.detachNativeWindow(_activeSessionId);
    }

    _activeSessionId = 0;
    _privacyHeartbeatTimer?.cancel();
    _privacyHeartbeatTimer = null;
    _hostPrivacyMode = HostPrivacyMode.disabled;
    _isFullscreen = false;
    _lifecycle = SessionLifecycleState.idle;
    notifyListeners();
  }

  /// Toggles FPS raw relative mouse capture via native host MethodChannel.
  Future<void> setRelativePointerLock(bool enabled) async {
    if (_relativePointerLocked == enabled) return;
    _relativePointerLocked = enabled;
    await _surfaceChannel.setRelativePointerLock(enabled);
    notifyListeners();
  }

  void togglePrivacyScreen() {
    final next = _hostPrivacyMode.isActive
        ? HostPrivacyMode.disabled
        : HostPrivacyMode.blankDisplay;
    setHostPrivacyMode(next);
  }

  /// Switches the remote Host Privacy Mode (`不启用` / `关闭显示屏` / `隐私屏保`),
  /// dispatching the live config/command frames and maintaining a `1500 ms` watchdog heartbeat.
  void setHostPrivacyMode(HostPrivacyMode mode) {
    if (mode.isActive && _viewOnlyMode) {
      onPrivacyNotice?.call('纯观看模式下无法修改被控端防窥模式');
      return;
    }
    _hostPrivacyMode = mode;
    _winNativeViewer?.setMenuExtras(
      vrrLowLatency: _vrrLowLatencyEnabled,
      privacyMode: mode.wireValue,
    );

    if (isStreaming) {
      if (mode == HostPrivacyMode.screensaver) {
        _sendPrivacyConfigWire(_privacyConfig);
      }
      final packedA = _privacyConfig.packControlArgA(mode);
      if (_hasLiveTransport) {
        _sendLiveInput(13, packedA, 0);
      }
      if (_activeSessionId != 0 && !_hasLiveTransport) {
        _ffi.setPrivacyMode(
          sessionId: _activeSessionId,
          mode: mode.wireValue,
          style: _privacyConfig.preset.wireValue,
          blockLocalInput: _privacyConfig.blockLocalInput,
        );
      }
    }

    _syncPrivacyHeartbeatTimer();
    notifyListeners();
  }

  /// Persists custom privacy screensaver settings (`privacy_prefs.json`) and syncs live to host.
  void updatePrivacyScreensaverConfig(
    PrivacyScreensaverConfig next, {
    bool applyNow = false,
  }) {
    _privacyConfig = next;
    PrivacyPrefsStore.saveSync(next);
    if (isStreaming && _hasLiveTransport) {
      _sendPrivacyConfigWire(next);
      if (_hostPrivacyMode == HostPrivacyMode.screensaver && !applyNow) {
        _sendLiveInput(13, next.packControlArgA(HostPrivacyMode.screensaver), 0);
      }
    }
    if (applyNow) {
      setHostPrivacyMode(HostPrivacyMode.screensaver);
      return;
    }
    notifyListeners();
  }

  /// Opens the platform-native image file picker (Windows `GetOpenFileNameW` / macOS `NSOpenPanel`).
  Future<String?> pickPrivacyScreensaverImage() async {
    if (Platform.isWindows) {
      return WinNativeViewer.pickImageFile();
    }
    if (Platform.isMacOS) {
      try {
        final path = await _macVideoChannel.invokeMethod<String>('pickPrivacyImage');
        if (path != null && path.trim().isNotEmpty) {
          return path.trim();
        }
        return null;
      } on MissingPluginException {
        return _surfaceChannel.pickPrivacyImage();
      } on Object {
        return null;
      }
    }
    return null;
  }

  void _syncPrivacyHeartbeatTimer() {
    _privacyHeartbeatTimer?.cancel();
    _privacyHeartbeatTimer = null;
    if (!isStreaming || !_hostPrivacyMode.isActive) return;
    // Feed Host's 5000ms hard privacy watchdog every 1500ms so legitimate sessions stay alive
    // while abrupt network loss / process crash guarantees automatic restore <= 5.5s.
    _privacyHeartbeatTimer = Timer.periodic(
      const Duration(milliseconds: 1500),
      (_) {
        if (!isStreaming || !_hostPrivacyMode.isActive || _disposed) {
          _privacyHeartbeatTimer?.cancel();
          _privacyHeartbeatTimer = null;
          return;
        }
        _sendLivePing();
      },
    );
  }

  void _sendLivePing() {
    final winV = _winNativeViewer;
    if (winV != null) {
      winV.sendPing();
      return;
    }
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel.invokeMethod<void>('sendPing').catchError((Object _) {}),
      );
      return;
    }
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel.invokeMethod<void>('sendPing').catchError((Object _) {}),
      );
      return;
    }
    final sock = _liveSocket;
    if (sock == null) return;
    final pkt = Uint8List(10);
    pkt[0] = 0x05;
    try {
      sock.add(pkt);
    } on Object {
      // Ignore transient write error; disconnect handler will clean up.
    }
  }

  void _sendPrivacyConfigWire(PrivacyScreensaverConfig cfg) {
    final payload = cfg.encodeWireConfigPayload();
    if (payload.isEmpty) return;
    final winV = _winNativeViewer;
    if (winV != null) {
      winV.sendPrivacyConfig(payload);
      return;
    }
    if (_nativeMacVideoActive) {
      unawaited(
        _macVideoChannel
            .invokeMethod<void>(
              'sendPrivacyConfig',
              <String, Object>{'payload': payload},
            )
            .catchError((Object _) {}),
      );
      return;
    }
    if (_nativeAndroidVideoActive) {
      unawaited(
        _androidVideoChannel
            .invokeMethod<void>(
              'sendPrivacyConfig',
              <String, Object>{'payload': payload},
            )
            .catchError((Object _) {}),
      );
      return;
    }
    final sock = _liveSocket;
    if (sock == null) return;
    final hdr = Uint8List(10);
    final bd = ByteData.sublistView(hdr);
    hdr[0] = 0x09;
    bd.setUint32(6, payload.length, Endian.little);
    try {
      sock.add(hdr);
      sock.add(payload);
    } on Object {
      // Ignore transient socket error.
    }
  }

  void _handleHostPrivacyStatusUpdate(int modeRaw, int styleRaw, int reasonRaw) {
    final nextMode = HostPrivacyMode.fromWire(modeRaw);
    final wasActive = _hostPrivacyMode.isActive;
    _hostPrivacyMode = nextMode;
    _winNativeViewer?.setMenuExtras(
      vrrLowLatency: _vrrLowLatencyEnabled,
      privacyMode: nextMode.wireValue,
    );
    _syncPrivacyHeartbeatTimer();

    if (wasActive && !nextMode.isActive) {
      final msg = switch (reasonRaw) {
        2 => '被控端防窥模式已触发 5 秒心跳超时看门狗，已自动恢复物理显示与本地输入',
        3 => '被控端检测到 Ctrl+Alt+Del 安全桌面切换，防窥模式已自动退出',
        4 => '被控端触发本地紧急退出热键，防窥模式已恢复显示',
        5 => '被控端进入锁屏或 UAC 安全桌面，防窥模式已自动恢复显示',
        _ => null,
      };
      if (msg != null) {
        onPrivacyNotice?.call(msg);
      }
    }
    notifyListeners();
  }

  // --- Hot-Path Input Dispatch with Local Anti-Stuck-Key Bitset Tracking ---

  void sendMouseAbs(int normX, int normY, {bool immediate = false}) {
    if (!isStreaming || _viewOnlyMode) return;
    if (!_hasLiveTransport) {
      _ffi.pushMouseAbs(_activeSessionId, normX, normY);
      return;
    }
    final u16X = ((normX.clamp(0, 1000000) * 65535) ~/ 1000000).clamp(0, 65535);
    final u16Y = ((normY.clamp(0, 1000000) * 65535) ~/ 1000000).clamp(0, 65535);
    if (!immediate && u16X == _lastSentU16X && u16Y == _lastSentU16Y) {
      _trailingMouseTimer?.cancel();
      _trailingMouseTimer = null;
      _pendingMouseX = null;
      _pendingMouseY = null;
      return;
    }
    final nowMs = DateTime.now().millisecondsSinceEpoch;
    if (!immediate && nowMs - _lastMouseMoveSentMs < 6) {
      _pendingMouseX = u16X;
      _pendingMouseY = u16Y;
      _trailingMouseTimer ??= Timer(const Duration(milliseconds: 6), _flushPendingMouseMove);
      return;
    }
    _trailingMouseTimer?.cancel();
    _trailingMouseTimer = null;
    _pendingMouseX = null;
    _pendingMouseY = null;
    _lastMouseMoveSentMs = nowMs;
    _lastSentU16X = u16X;
    _lastSentU16Y = u16Y;
    _sendLiveInput(1, u16X, u16Y);
  }

  void _flushPendingMouseMove() {
    _trailingMouseTimer = null;
    if (_disposed || !isStreaming || _viewOnlyMode) {
      _pendingMouseX = null;
      _pendingMouseY = null;
      return;
    }
    final x = _pendingMouseX;
    final y = _pendingMouseY;
    _pendingMouseX = null;
    _pendingMouseY = null;
    if (x == null || y == null) return;
    if (x == _lastSentU16X && y == _lastSentU16Y) return;
    _lastMouseMoveSentMs = DateTime.now().millisecondsSinceEpoch;
    _lastSentU16X = x;
    _lastSentU16Y = y;
    _sendLiveInput(1, x, y);
  }

  void sendMouseRel(int dx, int dy) {
    if (!isStreaming || _viewOnlyMode) return;
    if (!_hasLiveTransport) {
      _ffi.pushMouseRel(_activeSessionId, dx, dy);
      return;
    }
    final curX = _lastSentU16X >= 0 ? _lastSentU16X : 32768;
    final curY = _lastSentU16Y >= 0 ? _lastSentU16Y : 32768;
    final stepX = ((dx * 65535) / _remoteScreenWidth.clamp(640, 3840)).round();
    final stepY = ((dy * 65535) / _remoteScreenHeight.clamp(480, 2160)).round();
    final nextX = (curX + stepX).clamp(0, 65535);
    final nextY = (curY + stepY).clamp(0, 65535);
    _lastSentU16X = nextX;
    _lastSentU16Y = nextY;
    _sendLiveInput(1, nextX, nextY);
  }

  void sendMouseButton(int button, bool pressed) {
    if (!isStreaming || _viewOnlyMode) return;
    if (_pendingMouseX != null && _pendingMouseY != null) {
      _trailingMouseTimer?.cancel();
      _flushPendingMouseMove();
    }
    if (pressed) {
      _pressedMouseButtons.add(button);
    } else {
      _pressedMouseButtons.remove(button);
    }
    if (!_hasLiveTransport) {
      _ffi.pushMouseButton(_activeSessionId, button, pressed);
    } else {
      _sendLiveInput(2, button, pressed ? 1 : 0);
    }
  }

  void sendMouseWheel(int dx, int dy) {
    if (!isStreaming || _viewOnlyMode) return;
    _sendLiveInput(3, dx, dy);
  }

  void sendKey(int hidScancode, bool pressed, {int modifiers = 0}) {
    if (!isStreaming || _viewOnlyMode) return;
    if (pressed) {
      _pressedHidKeys.add(hidScancode);
    } else {
      _pressedHidKeys.remove(hidScancode);
    }
    if (!_hasLiveTransport) {
      _ffi.pushKey(_activeSessionId, hidScancode, pressed, modifiers: modifiers);
    } else {
      _sendLiveInput(4, hidScancode, pressed ? 1 : 0);
    }
  }

  /// Sends a committed Unicode string (Chinese, CJK, full-width punctuation, emoji, or ASCII)
  /// to the remote host via the backward-compatible `kind == 12` live Unicode text channel.
  void sendUnicodeText(String text) {
    if (!isStreaming || _viewOnlyMode || text.isEmpty) return;
    if (Platform.isAndroid && _nativeAndroidVideoActive) {
      unawaited(_surfaceChannel.sendAndroidLiveUnicodeText(text));
      return;
    }
    if (!_hasLiveTransport) return;
    for (final rune in text.runes) {
      if (rune == 0x0A || rune == 0x0D) {
        sendKey(HidKey.enter, true);
        sendKey(HidKey.enter, false);
      } else if (rune == 0x09) {
        sendKey(HidKey.tab, true);
        sendKey(HidKey.tab, false);
      } else if (rune > 0 && rune <= 0x10FFFF) {
        _sendLiveInput(12, rune, 0);
      }
    }
  }

  void sendGamepad({
    required int slotIndex,
    required int buttons,
    required int lt,
    required int rt,
    required int lx,
    required int ly,
    required int rx,
    required int ry,
  }) {
    if (!isStreaming || _viewOnlyMode) return;
    _ffi.pushGamepad(
      sessionId: _activeSessionId,
      slotIndex: slotIndex,
      buttons: buttons,
      lt: lt,
      rt: rt,
      lx: lx,
      ly: ly,
      rx: rx,
      ry: ry,
    );
  }

  /// Sends `Ctrl+Alt+Del` SAS sequence or triggers remote shortcut via `0x03`/`0x04`.
  void sendShortcutCombo(List<int> hidCodes) {
    if (!isStreaming || _viewOnlyMode) return;
    for (final code in hidCodes) {
      sendKey(code, true);
    }
    for (final code in hidCodes.reversed) {
      sendKey(code, false);
    }
  }

  /// Sends privileged `INPUT_SEND_SAS (kind = 11)` so Windows Session 0 `zb-service.exe`
  /// executes `SendSAS(FALSE)` (`Ctrl+Alt+Del`) instead of a kernel-ignored `SendInput` combo.
  void sendSasCad() {
    if (!isStreaming || _viewOnlyMode) return;
    if (_hasLiveTransport) {
      _sendLiveInput(11, 0, 0);
      return;
    }
    sendShortcutCombo(const <int>[0xE0, 0xE2, 0x4C]);
  }

  void setGyroAimActive(bool enabled) {
    if (!Platform.isAndroid || !_gyroSettings.enabled) return;
    unawaited(
      _surfaceChannel.setAndroidGyroAim(
        enabled: enabled,
        sensitivityYaw: _gyroSettings.sensitivityYaw,
        sensitivityPitch: _gyroSettings.sensitivityPitch,
      ),
    );
  }

  /// Anti-stuck-key guarantee (AGENTS.md §4.5): immediately flushes KeyUp/MouseUp for every
  /// tracked pressed key/button upon focus loss, escape chord, or disconnect — over BOTH
  /// the live TCP / macOS native channel and the Rust FFI path so buttons NEVER stay stuck.
  void releaseAllKeys() {
    final keys = List<int>.from(_pressedHidKeys).reversed.toList();
    final buttons = List<int>.from(_pressedMouseButtons);
    _pressedHidKeys.clear();
    _pressedMouseButtons.clear();

    _winNativeViewer?.releaseAllHeld();

    if (isStreaming && _hasLiveTransport) {
      for (final hid in keys) {
        _sendLiveInput(4, hid, 0);
      }
      for (final btn in buttons) {
        _sendLiveInput(2, btn, 0);
      }
      return;
    }

    if (_activeSessionId != 0) {
      for (final hid in keys) {
        _ffi.pushKey(_activeSessionId, hid, false);
      }
      for (final btn in buttons) {
        _ffi.pushMouseButton(_activeSessionId, btn, false);
      }
    }
  }

  // --- File Transfer Path Sanitization & Clipboard State ---

  /// Sanitizes cross-platform filenames and blocks `../` path traversal per AGENTS.md §4.5.
  static String sanitizeTransferFilename(String rawName) {
    final trimmed = rawName.trim();
    if (trimmed.isEmpty ||
        trimmed.contains('..') ||
        trimmed.startsWith('/') ||
        trimmed.startsWith('\\') ||
        RegExp(r'^[a-zA-Z]:').hasMatch(trimmed)) {
      throw const FormatException('拦截非法路径穿越文件名');
    }
    final cleaned = trimmed.replaceAll(RegExp(r'[<>:"/\\|?*\x00-\x1F]'), '_');
    if (cleaned.isEmpty || cleaned == '.' || cleaned == '..') {
      throw const FormatException('文件名清洗后为空');
    }
    return cleaned;
  }

  void enqueueTransfer({
    required String rawFilename,
    required int totalBytes,
    required bool isUpload,
    bool resumedFromBitmap = false,
  }) {
    final safeName = sanitizeTransferFilename(rawFilename);
    final id = _nextTransferSeq++;
    _transfers.insert(
      0,
      FileTransferItem(
        transferId: id,
        sanitizedName: safeName,
        totalBytes: totalBytes,
        transferredBytes: resumedFromBitmap ? (totalBytes ~/ 2) : 0,
        speedBytesPerSec: 0,
        isUpload: isUpload,
        resumedFromBitmap: resumedFromBitmap,
        completed: false,
      ),
    );
    notifyListeners();
  }

  void setClipboardSyncEnabled(bool enabled) {
    _clipboardState = _clipboardState.copyWith(enabled: enabled);
    notifyListeners();
  }

  void recordClipboardOffer({
    required int seq,
    required String format,
    required int sizeBytes,
    required bool isImage,
  }) {
    if (seq <= _clipboardState.lastSeq) {
      _clipboardState = _clipboardState.copyWith(
        echoSuppressedCount: _clipboardState.echoSuppressedCount + 1,
      );
      notifyListeners();
      return;
    }
    if (isImage && sizeBytes > _clipboardState.imageLimitBytes) {
      _lastError = '剪贴板图片超过 32 MB 上限，已拦截同步';
      notifyListeners();
      return;
    }
    _clipboardState = _clipboardState.copyWith(
      lastSeq: seq,
      lastFormat: format,
      lastSizeBytes: sizeBytes,
      pendingLazyFetch: sizeBytes > 4096,
    );
    notifyListeners();
  }

  // --- Desktop Window-Close <= 1000 ms Exit Coordinator (AGENTS.md §1.3) ---

  Future<void> handleDesktopWindowClose({int exitDeadlineMs = 1000}) async {
    if (!Platform.isWindows && !Platform.isMacOS) return;
    if (_exitInProgress) return;
    _exitInProgress = true;

    final clampedDeadline = exitDeadlineMs.clamp(100, 1000);
    // Hard safety watchdog guaranteeing exit(0) <= 1000 ms under all conditions.
    Timer(Duration(milliseconds: clampedDeadline - 80), () {
      exit(0);
    });

    if (isStreaming) {
      await disconnect();
    }
    await _applyPreventSleepNative(false);
    if (Platform.isWindows) {
      WinNativeViewer.configureTray(closeToTray: false, startHidden: false);
    }

    LocalDaemonIpcClient? client;
    try {
      client = await LocalDaemonIpcClient.connectDefault()
          .timeout(const Duration(milliseconds: 250));
      await client
          .sendUiDetach(exitDeadlineMs: clampedDeadline)
          .timeout(const Duration(milliseconds: 250));
    } on Object {
      // Proceed to immediate process exit even if zb-agent is not running locally.
    } finally {
      await client?.close();
    }

    await _surfaceChannel.requestImmediateExit(exitDeadlineMs: clampedDeadline);
    dispose();
    exit(0);
  }

  @override
  void notifyListeners() {
    if (_disposed) return;
    super.notifyListeners();
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _trailingMouseTimer?.cancel();
    _trailingMouseTimer = null;
    _privacyHeartbeatTimer?.cancel();
    _privacyHeartbeatTimer = null;
    _dragTransferHideTimer?.cancel();
    _metricsTimer?.cancel();
    _lanScanTimer?.cancel();
    _lanSocket?.close();
    _lanSocket = null;
    _cloudSignal.removeListener(notifyListeners);
    _cloudSignal.dispose();
    unawaited(_closeLiveSocket());
    releaseAllKeys();
    _surfaceChannel.dispose();
    _ffi.dispose();
    super.dispose();
  }
}
