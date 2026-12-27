import 'dart:async';
import 'dart:convert';
import 'dart:io' show ContentType, File, HttpClient, Platform, Process, WebSocket;

import 'package:flutter/foundation.dart';
import 'package:path/path.dart' as p;

import 'ffi_bridge.dart';
import 'p2p_ffi.dart';

/// Built-in default ZeroBound cross-network signaling endpoint (zero R2, Workers + SQLite DO).
const String kDefaultCloudSignalUrl = 'https://zb-signal.168211.xyz';

/// Dual-STUN defaults combining fast Mainland China and global RFC 5389 endpoints (probed concurrently).
const List<String> kDefaultStunServers = <String>[
  'stun.hitv.com:3478',
  'stun.chat.bilibili.com:3478',
  'stun.douyucdn.cn:18000',
  'stun.miwifi.com:3478',
  'stun.cloudflare.com:3478',
];

String _formatNatTypeLabel(String natType) {
  switch (natType.trim().toLowerCase()) {
    case 'open':
    case 'open_internet':
      return '公网直连';
    case 'full_cone':
      return '全锥形 NAT';
    case 'restricted_cone':
      return '受限锥形 NAT';
    case 'port_restricted_cone':
    case 'cone':
      return '端口受限锥形 NAT';
    case 'symmetric_linear':
      return '对称型 NAT · 步长预测';
    case 'symmetric_random':
    case 'symmetric':
      return '对称型 NAT';
    default:
      return '';
  }
}

/// Persisted signaling & same-account credentials (`account.json`, `0600` on macOS).
class CloudAccountStore {
  const CloudAccountStore({
    this.signalUrl = kDefaultCloudSignalUrl,
    this.accountId = '',
    this.username = '',
    this.token = '',
  });

  final String signalUrl;
  final String accountId;
  final String username;
  final String token;

  bool get isSignedIn => accountId.isNotEmpty && token.isNotEmpty;
  bool get hasSignalUrl => signalUrl.trim().isNotEmpty;

  CloudAccountStore copyWith({
    String? signalUrl,
    String? accountId,
    String? username,
    String? token,
  }) {
    return CloudAccountStore(
      signalUrl: signalUrl ?? this.signalUrl,
      accountId: accountId ?? this.accountId,
      username: username ?? this.username,
      token: token ?? this.token,
    );
  }

  static File _storeFile() {
    final String baseDir;
    if (Platform.isMacOS) {
      final home = Platform.environment['HOME'] ?? '/tmp';
      baseDir = p.join(home, 'Library', 'Application Support', 'ZeroBound');
    } else if (Platform.isWindows) {
      final appData = Platform.environment['APPDATA'] ?? p.dirname(Platform.resolvedExecutable);
      baseDir = p.join(appData, 'ZeroBound');
    } else {
      final home = Platform.environment['HOME'] ?? '/tmp';
      baseDir = p.join(home, '.config', 'zerobound');
    }
    return File(p.join(baseDir, 'account.json'));
  }

  static CloudAccountStore loadSync() {
    try {
      final f = _storeFile();
      if (!f.existsSync()) return const CloudAccountStore();
      final decoded = jsonDecode(f.readAsStringSync());
      if (decoded is! Map<String, Object?>) return const CloudAccountStore();
      final savedUrl = ((decoded['signalUrl'] as String?) ?? '').trim();
      return CloudAccountStore(
        signalUrl: savedUrl.isNotEmpty ? savedUrl : kDefaultCloudSignalUrl,
        accountId: (decoded['accountId'] as String?) ?? '',
        username: (decoded['username'] as String?) ?? '',
        token: (decoded['token'] as String?) ?? '',
      );
    } on Object {
      return const CloudAccountStore();
    }
  }

  void saveSync() {
    try {
      final f = _storeFile();
      final dir = f.parent;
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final tmp = File('${f.path}.tmp');
      tmp.writeAsStringSync(
        jsonEncode(<String, String>{
          'signalUrl': signalUrl.trim(),
          'accountId': accountId,
          'username': username,
          'token': token,
        }),
        flush: true,
      );
      tmp.renameSync(f.path);
      if (Platform.isMacOS || Platform.isLinux) {
        unawaited(Process.run('chmod', <String>['600', f.path]));
      }
    } on Object {
      // Non-fatal persistence failure.
    }
  }
}

/// Same-account device entry pushed in real time by Cloudflare `SignalHub`.
class CloudAccountDevice {
  const CloudAccountDevice({
    required this.deviceId,
    required this.deviceCode9,
    required this.hostname,
    required this.osTag,
    required this.ed25519PubHex,
    required this.x25519PubHex,
    required this.lanIps,
    required this.natType,
    required this.online,
    required this.lastSeenMs,
  });

  final String deviceId;
  final int deviceCode9;
  final String hostname;
  final String osTag;
  final String ed25519PubHex;
  final String x25519PubHex;
  final List<String> lanIps;
  final String natType;
  final bool online;
  final int lastSeenMs;
}

/// Established Client-side P2P (or Tier 5 encrypted Relay) tunnel ready for local Viewer attach.
class ClientP2pTunnel {
  ClientP2pTunnel({
    required this.sessionHandle,
    required this.localTunnelPort,
    required this.linkBadge,
    required this.rttMs,
    required this.peerAddr,
    required this.peerDisplayName,
    this.relayBridge,
    this.signalWs,
  });

  final int sessionHandle;
  final int localTunnelPort;
  ZbLinkBadge linkBadge;
  double rttMs;
  String peerAddr;
  final String peerDisplayName;
  RelayWebSocketBridge? relayBridge;
  WebSocket? signalWs;

  Future<void> close() async {
    P2pFfi.stopSession(sessionHandle);
    await relayBridge?.close();
    relayBridge = null;
    try {
      await signalWs?.close();
    } on Object {
      // Ignore close errors.
    }
    signalWs = null;
  }
}

/// Normalizes a user-entered Worker URL into HTTP (`https://...`) and WS (`wss://...`) base URLs.
String normalizeSignalHttpBase(String raw) {
  var s = raw.trim();
  if (s.isEmpty) return '';
  if (s.startsWith('wss://')) {
    s = 'https://${s.substring(6)}';
  } else if (s.startsWith('ws://')) {
    s = 'http://${s.substring(5)}';
  } else if (!s.startsWith('https://') && !s.startsWith('http://')) {
    s = 'https://$s';
  }
  while (s.endsWith('/')) {
    s = s.substring(0, s.length - 1);
  }
  if (s.endsWith('/ws')) {
    s = s.substring(0, s.length - 3);
  }
  return s;
}

String toSignalWsBase(String httpBase) {
  if (httpBase.startsWith('https://')) return 'wss://${httpBase.substring(8)}';
  if (httpBase.startsWith('http://')) return 'ws://${httpBase.substring(7)}';
  return httpBase;
}

/// Active Cloudflare signaling & same-account device sync client running in the main app window.
///
/// - Maintains one lightweight 45-second heartbeat WebSocket to Cloudflare Workers Durable Object.
/// - Synchronizes same-account devices (UU Remote style cross-network online list).
/// - Automatically answers incoming `punch_invite` requests on the Host side (auto-trusted for
///   same-account peers, or verified against PIN/unattended policy for 9-digit code guests).
class CloudSignalClient extends ChangeNotifier {
  CloudSignalClient({
    required this.localCodeProvider,
    required this.localPinProvider,
    required this.localLanIpsProvider,
    required this.onAccountDevicesUpdated,
  }) : _account = CloudAccountStore.loadSync();

  final int Function() localCodeProvider;
  final String Function() localPinProvider;
  final List<String> Function() localLanIpsProvider;
  final void Function(List<CloudAccountDevice> devices) onAccountDevicesUpdated;

  CloudAccountStore _account;
  bool _connected = false;
  bool _connecting = false;
  String? _lastError;
  List<String> _stunServers = kDefaultStunServers;
  List<CloudAccountDevice> _accountDevices = const <CloudAccountDevice>[];
  P2pIdentity? _identity;

  WebSocket? _ws;
  StreamSubscription<Object?>? _wsSub;
  Timer? _heartbeatTimer;
  Timer? _reconnectTimer;
  int _reconnectBackoffSec = 2;
  int _pingSeq = 1;
  int _lastPingSentMs = 0;
  int _signalRttMs = 35;
  bool _disposed = false;

  // Track active incoming Host P2P sessions & pending prepared sockets by sessionId
  final Map<int, P2pPreparedSocket> _hostPreparedBySession = <int, P2pPreparedSocket>{};
  final Map<int, int> _activeHostSessionHandles = <int, int>{};
  final Map<int, RelayWebSocketBridge> _activeHostRelays = <int, RelayWebSocketBridge>{};
  final Map<int, Timer> _activeHostPollTimers = <int, Timer>{};

  CloudAccountStore get account => _account;
  bool get connected => _connected;
  bool get connecting => _connecting;
  String? get lastError => _lastError;
  String get stunCsv => _stunServers.join(',');
  List<CloudAccountDevice> get accountDevices => _accountDevices;
  P2pIdentity? get identity => _identity ??= P2pFfi.getIdentity();

  Future<void> startIfConfigured() async {
    if (Platform.environment['ZB_VIEWER_MODE'] == '1' || _disposed) return;
    _identity ??= P2pFfi.getIdentity();
    if (_account.hasSignalUrl) {
      await _connectWebSocket();
    }
  }

  /// Registers a new ZeroBound account on the Cloudflare SignalHub Worker and connects immediately.
  Future<String?> registerAccount({
    required String signalUrl,
    required String username,
    required String password,
  }) async {
    return _authenticate(
      path: '/api/auth/register',
      signalUrl: signalUrl,
      username: username,
      password: password,
    );
  }

  /// Signs into an existing ZeroBound account and begins same-account cross-network device sync.
  Future<String?> loginAccount({
    required String signalUrl,
    required String username,
    required String password,
  }) async {
    return _authenticate(
      path: '/api/auth/login',
      signalUrl: signalUrl,
      username: username,
      password: password,
    );
  }

  Future<String?> _authenticate({
    required String path,
    required String signalUrl,
    required String username,
    required String password,
  }) async {
    final httpBase = normalizeSignalHttpBase(signalUrl);
    if (httpBase.isEmpty) {
      return '请输入 Cloudflare 信令服务地址（例如 https://zerobound-signal.xxx.workers.dev）';
    }
    final client = HttpClient()..connectionTimeout = const Duration(seconds: 8);
    try {
      final uri = Uri.parse('$httpBase$path');
      final req = await client.postUrl(uri);
      req.headers.contentType = ContentType.json;
      req.write(jsonEncode(<String, String>{
        'username': username.trim(),
        'password': password,
      }));
      final resp = await req.close().timeout(const Duration(seconds: 10));
      final bodyText = await utf8.decoder.bind(resp).join();
      final decoded = jsonDecode(bodyText);
      if (decoded is! Map<String, Object?>) {
        return '信令服务器返回格式异常 (HTTP ${resp.statusCode})';
      }
      if (resp.statusCode != 200 || decoded['ok'] != true) {
        return (decoded['message'] as String?) ??
            (decoded['error'] as String?) ??
            '登录失败 (HTTP ${resp.statusCode})';
      }
      final stuns = decoded['stunServers'];
      if (stuns is List<Object?>) {
        final parsed = stuns.whereType<String>().toList();
        if (parsed.isNotEmpty) _stunServers = parsed;
      }
      _account = CloudAccountStore(
        signalUrl: httpBase,
        accountId: (decoded['accountId'] as String?) ?? '',
        username: (decoded['username'] as String?) ?? username.trim(),
        token: (decoded['token'] as String?) ?? '',
      );
      _account.saveSync();
      _lastError = null;
      notifyListeners();
      await reconnectNow();
      return null;
    } on Object catch (err) {
      return '无法连接信令服务: $err';
    } finally {
      client.close(force: true);
    }
  }

  /// Updates the Cloudflare Worker signaling URL without requiring account login (supports 9-digit codes).
  Future<void> updateSignalUrl(String rawUrl) async {
    final httpBase = normalizeSignalHttpBase(rawUrl);
    _account = _account.copyWith(signalUrl: httpBase);
    _account.saveSync();
    notifyListeners();
    if (httpBase.isNotEmpty) {
      await reconnectNow();
    } else {
      await _disconnectWebSocket();
    }
  }

  Future<void> logout() async {
    _account = _account.copyWith(accountId: '', username: '', token: '');
    _account.saveSync();
    _accountDevices = const <CloudAccountDevice>[];
    onAccountDevicesUpdated(_accountDevices);
    notifyListeners();
    if (_account.hasSignalUrl) {
      await reconnectNow();
    } else {
      await _disconnectWebSocket();
    }
  }

  Future<void> reconnectNow() async {
    _reconnectTimer?.cancel();
    _reconnectBackoffSec = 2;
    await _disconnectWebSocket();
    if (_account.hasSignalUrl && !_disposed) {
      await _connectWebSocket();
    }
  }

  /// Re-publishes updated 9-digit device code or LAN IPs once local daemon becomes ready.
  void refreshRegistration() {
    if (_ws != null && _connected) {
      _sendRegisterPayload(_ws!);
    }
  }

  Future<void> _connectWebSocket() async {
    if (_connecting || _disposed || !_account.hasSignalUrl) return;
    final httpBase = normalizeSignalHttpBase(_account.signalUrl);
    final wsUrl = '${toSignalWsBase(httpBase)}/ws';

    _connecting = true;
    notifyListeners();
    try {
      final ws = await WebSocket.connect(wsUrl).timeout(const Duration(seconds: 8));
      if (_disposed) {
        await ws.close();
        return;
      }
      _ws = ws;
      _connected = true;
      _connecting = false;
      _lastError = null;
      _reconnectBackoffSec = 2;
      notifyListeners();

      _wsSub = ws.listen(
        _onWsMessage,
        onDone: _onWsClosed,
        onError: (Object _) => _onWsClosed(),
      );

      _sendRegisterPayload(ws);

      // 45-second low-power standby heartbeat aligned with AGENTS.md §1.3
      _heartbeatTimer?.cancel();
      _heartbeatTimer = Timer.periodic(const Duration(seconds: 45), (_) {
        if (_ws != null && _connected) {
          _lastPingSentMs = DateTime.now().millisecondsSinceEpoch;
          try {
            _ws!.add(jsonEncode(<String, Object>{'type': 'ping', 'seq': _pingSeq++}));
          } on Object {
            _onWsClosed();
          }
        }
      });
    } on Object catch (err) {
      _connected = false;
      _connecting = false;
      _lastError = '信令连接失败: $err';
      notifyListeners();
      _scheduleReconnect();
    }
  }

  void _sendRegisterPayload(WebSocket ws) {
    final id = identity;
    final code = localCodeProvider();
    final effectiveCode = (code >= 100000000 && code <= 999999999)
        ? code
        : (100000000 + (Platform.localHostname.hashCode.abs() % 900000000));
    final osTag = Platform.isMacOS
        ? 'macOS'
        : (Platform.isWindows ? 'Windows' : (Platform.isAndroid ? 'Android' : 'Linux'));
    final deviceId = id?.deviceId ?? 'dev-${Platform.localHostname}-$osTag';
    final lanIps = localLanIpsProvider();

    try {
      ws.add(jsonEncode(<String, Object?>{
        'type': 'register',
        'deviceId': deviceId,
        'deviceCode9': effectiveCode,
        'hostname': Platform.localHostname,
        'osTag': osTag,
        'ed25519PubHex': id?.ed25519PubHex ?? '',
        'x25519PubHex': id?.x25519PubHex ?? '',
        'lanIps': lanIps,
        'token': _account.isSignedIn ? _account.token : '',
        'allowUnattended': true,
      }));
    } on Object {
      // Handled by socket onDone/onError.
    }
  }

  void _onWsMessage(Object? event) {
    if (event is! String || _disposed) return;
    final Map<String, Object?> msg;
    try {
      final decoded = jsonDecode(event);
      if (decoded is! Map<String, Object?>) return;
      msg = decoded;
    } on Object {
      return;
    }

    final type = msg['type'] as String? ?? '';
    switch (type) {
      case 'pong':
        if (_lastPingSentMs > 0) {
          final rtt = DateTime.now().millisecondsSinceEpoch - _lastPingSentMs;
          if (rtt > 0 && rtt < 2000) _signalRttMs = rtt;
        }
        return;
      case 'registered':
        final stuns = msg['stunServers'];
        if (stuns is List<Object?>) {
          final parsed = stuns.whereType<String>().toList();
          if (parsed.isNotEmpty) _stunServers = parsed;
        }
        return;
      case 'auth_expired':
        _account = _account.copyWith(accountId: '', username: '', token: '');
        _account.saveSync();
        _accountDevices = const <CloudAccountDevice>[];
        onAccountDevicesUpdated(_accountDevices);
        notifyListeners();
        return;
      case 'account_devices':
        _handleAccountDevicesPush(msg);
        return;
      case 'punch_invite':
        unawaited(_handleHostPunchInvite(msg));
        return;
      case 'punch_go':
        if (msg['role'] == 'host') {
          unawaited(_handleHostPunchGo(msg));
        }
        return;
    }
  }

  void _handleAccountDevicesPush(Map<String, Object?> msg) {
    final rawList = msg['devices'];
    if (rawList is! List<Object?>) return;
    final myDeviceId = identity?.deviceId ?? '';
    final myCode = localCodeProvider();
    final parsed = <CloudAccountDevice>[];
    for (final item in rawList) {
      if (item is! Map<String, Object?>) continue;
      final devId = (item['deviceId'] as String?) ?? '';
      final code9 = (item['deviceCode9'] as num?)?.toInt() ?? 0;
      if (devId.isEmpty) continue;
      if (myDeviceId.isNotEmpty && devId == myDeviceId) continue;
      if (myCode >= 100000000 && code9 == myCode) continue;

      final rawLan = item['lanIps'];
      final lanIps = rawLan is List<Object?> ? rawLan.whereType<String>().toList() : <String>[];
      parsed.add(
        CloudAccountDevice(
          deviceId: devId,
          deviceCode9: code9,
          hostname: (item['hostname'] as String?) ?? 'ZeroBound-Device',
          osTag: (item['osTag'] as String?) ?? 'Desktop',
          ed25519PubHex: (item['ed25519PubHex'] as String?) ?? '',
          x25519PubHex: (item['x25519PubHex'] as String?) ?? '',
          lanIps: lanIps,
          natType: (item['natType'] as String?) ?? 'unknown',
          online: item['online'] == true,
          lastSeenMs: (item['lastSeenMs'] as num?)?.toInt() ?? 0,
        ),
      );
    }
    _accountDevices = parsed;
    onAccountDevicesUpdated(parsed);
    notifyListeners();
  }

  /// Host-side incoming `punch_invite`: validates same-account trust or PIN/unattended policy,
  /// runs dual-STUN + IPv6 candidate gathering on a warm UDP socket, and sends `punch_accept`.
  Future<void> _handleHostPunchInvite(Map<String, Object?> msg) async {
    final ws = _ws;
    if (ws == null || !_connected) return;
    final sessionId = (msg['sessionId'] as num?)?.toInt() ?? 0;
    if (sessionId == 0) return;

    final sameAccount = msg['sameAccount'] == true;
    final pinCode = (msg['pinCode'] as String?)?.trim() ?? '';
    final localPin = localPinProvider().trim();

    // Same-account peers are automatically trusted (UU Remote style passwordless cross-network).
    // Cross-account WAN guests using a 9-digit code MUST provide the matching active 6-digit PIN.
    if (!sameAccount && localPin.isNotEmpty && pinCode != localPin) {
      ws.add(jsonEncode(<String, Object>{
        'type': 'punch_reject',
        'sessionId': sessionId,
        'reason': pinCode.isEmpty ? '跨网协助需要输入对方 6 位临时密码' : '6 位连接密码不正确',
      }));
      return;
    }

    final prepared = await P2pFfi.prepareSocketAsync(stunCsv);
    if (prepared == null) {
      ws.add(jsonEncode(<String, Object>{
        'type': 'punch_reject',
        'sessionId': sessionId,
        'reason': '被控端无法初始化 P2P UDP 套接字',
      }));
      return;
    }
    _hostPreparedBySession[sessionId] = prepared;

    try {
      ws.add(jsonEncode(<String, Object>{
        'type': 'punch_accept',
        'sessionId': sessionId,
        'natType': prepared.natType,
        'natPortDelta': prepared.natPortDelta,
        'rttMs': _signalRttMs,
        'candidates': prepared.candidates,
      }));
    } on Object {
      // Ignore closed socket.
    }
  }

  /// Host-side `punch_go`: starts Rust 6-tier P2P punch + Noise_IK + AEAD bridge to `127.0.0.1:47990`.
  Future<void> _handleHostPunchGo(Map<String, Object?> msg) async {
    final sessionId = (msg['sessionId'] as num?)?.toInt() ?? 0;
    final prepared = _hostPreparedBySession.remove(sessionId);
    if (sessionId == 0 || prepared == null) return;

    final relayToken = (msg['relayToken'] as String?) ?? '';
    final started = P2pFfi.startSession(<String, Object?>{
      'preparedHandle': prepared.handle,
      'isHost': true,
      'sessionId': sessionId,
      'sessionToken': (msg['sessionToken'] as num?)?.toInt() ?? 1,
      'punchKeyHex': (msg['punchKeyHex'] as String?) ?? '',
      'punchStartUnixMs': (msg['punchStartUnixMs'] as num?)?.toInt() ?? 0,
      'serverUnixMs': (msg['serverUnixMs'] as num?)?.toInt() ?? 0,
      'punchDelayMs': (msg['punchDelayMs'] as num?)?.toInt() ?? -1,
      'peerX25519PubHex': (msg['peerX25519PubHex'] as String?) ?? '',
      'peerEd25519PubHex': (msg['peerEd25519PubHex'] as String?) ?? '',
      'peerNatType': (msg['peerNatType'] as String?) ?? 'unknown',
      'peerNatPortDelta': (msg['peerNatPortDelta'] as num?)?.toInt() ?? 0,
      'peerCandidates': msg['peerCandidates'] ?? const <Object>[],
      'hostTargetPort': 47990,
    });
    if (started == null) return;

    final handle = started.sessionHandle;
    _activeHostSessionHandles[sessionId] = handle;

    var relayAttached = false;
    final httpBase = normalizeSignalHttpBase(_account.signalUrl);
    final wsBase = toSignalWsBase(httpBase);

    _activeHostPollTimers[sessionId]?.cancel();
    _activeHostPollTimers[sessionId] = Timer.periodic(
      const Duration(milliseconds: 120),
      (Timer timer) {
        final st = P2pFfi.pollStatus(handle);
        if (st.needRelay && !relayAttached && relayToken.isNotEmpty) {
          relayAttached = true;
          final relayUrl = '$wsBase/relay?session=$sessionId&token=$relayToken&role=host';
          unawaited(
            RelayWebSocketBridge.connect(
              wsRelayUrl: relayUrl,
              localRelayBridgePort: started.relayBridgePort,
            ).then((RelayWebSocketBridge? bridge) {
              if (bridge == null) return;
              if (_disposed || !_activeHostSessionHandles.containsKey(sessionId)) {
                unawaited(bridge.close());
                return;
              }
              _activeHostRelays[sessionId] = bridge;
            }),
          );
        }
        if (st.upgradedToP2p && _activeHostRelays.containsKey(sessionId)) {
          final oldRelay = _activeHostRelays.remove(sessionId);
          unawaited(oldRelay?.close());
        }
        if (!st.ok || st.state == 'closed' || st.state == 'failed') {
          timer.cancel();
          _activeHostPollTimers.remove(sessionId);
          _activeHostSessionHandles.remove(sessionId);
          P2pFfi.stopSession(handle);
          final oldRelay = _activeHostRelays.remove(sessionId);
          unawaited(oldRelay?.close());
        }
      },
    );
  }

  void _onWsClosed() {
    _heartbeatTimer?.cancel();
    _heartbeatTimer = null;
    _wsSub = null;
    _ws = null;
    _connected = false;
    _connecting = false;
    if (!_disposed) {
      notifyListeners();
      _scheduleReconnect();
    }
  }

  void _scheduleReconnect() {
    if (_disposed || !_account.hasSignalUrl) return;
    _reconnectTimer?.cancel();
    final delay = _reconnectBackoffSec;
    _reconnectBackoffSec = (_reconnectBackoffSec * 2).clamp(2, 30);
    _reconnectTimer = Timer(Duration(seconds: delay), () {
      unawaited(_connectWebSocket());
    });
  }

  Future<void> _disconnectWebSocket() async {
    _heartbeatTimer?.cancel();
    _heartbeatTimer = null;
    await _wsSub?.cancel();
    _wsSub = null;
    final ws = _ws;
    _ws = null;
    _connected = false;
    _connecting = false;
    if (ws != null) {
      try {
        await ws.close();
      } on Object {
        // Ignore close errors.
      }
    }
    if (!_disposed) {
      notifyListeners();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    _reconnectTimer?.cancel();
    _heartbeatTimer?.cancel();
    for (final t in _activeHostPollTimers.values) {
      t.cancel();
    }
    for (final h in _activeHostSessionHandles.values) {
      P2pFfi.stopSession(h);
    }
    _activeHostSessionHandles.clear();
    _hostPreparedBySession.clear();
    for (final r in _activeHostRelays.values) {
      unawaited(r.close());
    }
    _activeHostRelays.clear();
    unawaited(_disconnectWebSocket());
    super.dispose();
  }

  /// Standalone Client-side P2P punch coordinator (executed inside Viewer window `ZB_VIEWER_MODE=1`).
  ///
  /// 1. Prepares warm UDP socket + dual-STUN (`stun.cloudflare.com:3478` + secondary) + IPv6.
  /// 2. Connects to Cloudflare SignalHub `/ws` with user's account token (for same-account auto-trust)
  ///    or guest mode (for 9-digit device code).
  /// 3. Exchanges candidates, waits for synchronized `punch_go`, executes 6-tier P2P waterfall +
  ///    1-RTT `Noise_IK` + `ChaCha20-Poly1305` AEAD tunnel (auto-attaching Tier 5 encrypted Relay
  ///    if `2000ms` punch budget expires).
  static Future<ClientP2pTunnel> connectClientP2p({
    required String signalUrl,
    String accountToken = '',
    String targetDeviceId = '',
    int targetCode9 = 0,
    String pinCode = '',
    String fallbackDisplayName = '跨网设备',
    void Function(String statusText)? onProgress,
  }) async {
    final httpBase = normalizeSignalHttpBase(signalUrl);
    if (httpBase.isEmpty) {
      throw StateError('未配置 Cloudflare 信令服务地址，请先在主界面登录或设置信令地址');
    }
    final wsBase = toSignalWsBase(httpBase);
    final identity = P2pFfi.getIdentity();
    if (identity == null) {
      throw StateError('无法加载本地 zb_ffi P2P 加密引擎');
    }

    onProgress?.call('正在探测公网 NAT 类型与候选地址...');
    final prepared = await P2pFfi.prepareSocketAsync(kDefaultStunServers.join(','));
    if (prepared == null) {
      throw StateError('本地 UDP P2P 套接字初始化失败');
    }

    onProgress?.call('正在连接 Cloudflare 信令服务器协调打洞...');
    final ws = await WebSocket.connect('$wsBase/ws').timeout(const Duration(seconds: 8));
    final completer = Completer<Map<String, Object?>>();
    late final StreamSubscription<Object?> sub;
    var rttMs = 35;
    final pingSentAt = DateTime.now().millisecondsSinceEpoch;

    sub = ws.listen(
      (Object? event) {
        if (event is! String) return;
        final Map<String, Object?> msg;
        try {
          final d = jsonDecode(event);
          if (d is! Map<String, Object?>) return;
          msg = d;
        } on Object {
          return;
        }
        final type = msg['type'] as String? ?? '';
        if (type == 'registered') {
          rttMs = (DateTime.now().millisecondsSinceEpoch - pingSentAt).clamp(8, 400);
          // Immediately dispatch `punch_request` targeting same-account deviceId OR 9-digit code
          ws.add(jsonEncode(<String, Object?>{
            'type': 'punch_request',
            if (targetDeviceId.isNotEmpty) 'targetDeviceId': targetDeviceId,
            if (targetCode9 >= 100000000) 'targetCode9': targetCode9,
            'pinCode': pinCode,
            'natType': prepared.natType,
            'natPortDelta': prepared.natPortDelta,
            'rttMs': rttMs,
            'candidates': prepared.candidates,
          }));
        } else if (type == 'punch_pending') {
          onProgress?.call('已通知被控端，正在同步双端打洞时钟...');
        } else if (type == 'punch_go' && msg['role'] == 'client') {
          if (!completer.isCompleted) completer.complete(msg);
        } else if (type == 'punch_error' || type == 'error') {
          final reason = (msg['message'] as String?) ?? (msg['code'] as String?) ?? '信令协调失败';
          if (!completer.isCompleted) completer.completeError(StateError(reason));
        }
      },
      onError: (Object err) {
        if (!completer.isCompleted) completer.completeError(StateError('信令连接中断: $err'));
      },
      onDone: () {
        if (!completer.isCompleted) completer.completeError(StateError('信令连接已关闭'));
      },
    );

    final osTag = Platform.isMacOS
        ? 'macOS'
        : (Platform.isWindows ? 'Windows' : (Platform.isAndroid ? 'Android' : 'Linux'));
    final viewerCode = 100000000 + (DateTime.now().microsecondsSinceEpoch % 899999999);
    ws.add(jsonEncode(<String, Object?>{
      'type': 'register',
      'deviceId': '${identity.deviceId}-viewer-${DateTime.now().millisecondsSinceEpoch % 100000}',
      'deviceCode9': viewerCode,
      'hostname': '${Platform.localHostname} (Viewer)',
      'osTag': osTag,
      'ed25519PubHex': identity.ed25519PubHex,
      'x25519PubHex': identity.x25519PubHex,
      'lanIps': const <String>[],
      'token': accountToken,
      'allowUnattended': false,
      'isViewer': true,
    }));

    final Map<String, Object?> goMsg;
    try {
      goMsg = await completer.future.timeout(
        const Duration(seconds: 10),
        onTimeout: () => throw StateError('等待被控端响应超时，请确认对方设备在线'),
      );
    } catch (_) {
      await sub.cancel();
      await ws.close();
      rethrow;
    }
    await sub.cancel();

    final sessionId = (goMsg['sessionId'] as num?)?.toInt() ?? 1;
    final relayToken = (goMsg['relayToken'] as String?) ?? '';
    final peerName = (goMsg['peerHostname'] as String?) ?? fallbackDisplayName;

    final natLabel = _formatNatTypeLabel(prepared.natType);
    onProgress?.call(
      natLabel.isEmpty ? '正在执行 P2P 打洞直连...' : '正在执行 P2P 打洞直连 ($natLabel)...',
    );
    final started = P2pFfi.startSession(<String, Object?>{
      'preparedHandle': prepared.handle,
      'isHost': false,
      'sessionId': sessionId,
      'sessionToken': (goMsg['sessionToken'] as num?)?.toInt() ?? 1,
      'punchKeyHex': (goMsg['punchKeyHex'] as String?) ?? '',
      'punchStartUnixMs': (goMsg['punchStartUnixMs'] as num?)?.toInt() ?? 0,
      'serverUnixMs': (goMsg['serverUnixMs'] as num?)?.toInt() ?? 0,
      'punchDelayMs': (goMsg['punchDelayMs'] as num?)?.toInt() ?? -1,
      'peerX25519PubHex': (goMsg['peerX25519PubHex'] as String?) ?? '',
      'peerEd25519PubHex': (goMsg['peerEd25519PubHex'] as String?) ?? '',
      'peerNatType': (goMsg['peerNatType'] as String?) ?? 'unknown',
      'peerNatPortDelta': (goMsg['peerNatPortDelta'] as num?)?.toInt() ?? 0,
      'peerCandidates': goMsg['peerCandidates'] ?? const <Object>[],
      'hostTargetPort': 47990,
    });
    if (started == null) {
      await ws.close();
      throw StateError('无法启动 P2P 加密通道');
    }

    RelayWebSocketBridge? relayBridge;
    var relayAttempted = false;
    final deadline = DateTime.now().add(const Duration(seconds: 12));

    while (DateTime.now().isBefore(deadline)) {
      final st = P2pFfi.pollStatus(started.sessionHandle);
      if (st.state == 'handshaking') {
        onProgress?.call(
          st.linkBadge == ZbLinkBadge.relayFallback
              ? '已切入加密微中继，正在完成 Noise_IK 端到端加密握手...'
              : 'P2P 直连打通 (${st.linkBadge.label})，正在完成 Noise_IK 加密握手...',
        );
      } else if (st.needRelay && !relayAttempted) {
        relayAttempted = true;
        onProgress?.call('双端对称 NAT 穿透超时，正在切入 Cloudflare 端到端加密中继...');
        final relayUrl = '$wsBase/relay?session=$sessionId&token=$relayToken&role=client';
        relayBridge = await RelayWebSocketBridge.connect(
          wsRelayUrl: relayUrl,
          localRelayBridgePort: started.relayBridgePort,
        );
        if (relayBridge == null) {
          P2pFfi.stopSession(started.sessionHandle);
          await ws.close();
          throw StateError('无法建立加密中继通道');
        }
      } else if (st.state == 'connected') {
        return ClientP2pTunnel(
          sessionHandle: started.sessionHandle,
          localTunnelPort: started.localTunnelPort,
          linkBadge: st.linkBadge,
          rttMs: st.rttMs > 0 ? st.rttMs : rttMs.toDouble(),
          peerAddr: st.peerAddr,
          peerDisplayName: peerName,
          relayBridge: relayBridge,
          signalWs: ws,
        );
      } else if (st.state == 'failed' || st.state == 'closed') {
        P2pFfi.stopSession(started.sessionHandle);
        await relayBridge?.close();
        await ws.close();
        throw StateError(st.error.isNotEmpty ? st.error : 'P2P 建连失败');
      }
      await Future<void>.delayed(const Duration(milliseconds: 80));
    }

    P2pFfi.stopSession(started.sessionHandle);
    await relayBridge?.close();
    await ws.close();
    throw StateError('P2P 打洞与 Noise_IK 加密握手超时');
  }
}
