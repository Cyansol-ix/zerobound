import 'dart:async';
import 'dart:convert';
import 'dart:io'
    show
        ContentType,
        File,
        HttpClient,
        InternetAddressType,
        NetworkInterface,
        Platform,
        Process,
        WebSocket;

import 'package:flutter/foundation.dart';
import 'package:path/path.dart' as p;

import 'ffi_bridge.dart';
import 'p2p_ffi.dart';
import 'viewer_prefs.dart';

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

bool _isVirtualAdapterName(String name) {
  final n = name.trim().toLowerCase();
  if (n == 'lo' || n == 'lo0' || n.contains('loopback')) return true;
  const blocked = <String>[
    'utun',
    'tun',
    'tap',
    'clash',
    'mihomo',
    'flclash',
    'meta',
    'sing-box',
    'sing-tun',
    'wintun',
    'v2ray',
    'xray',
    'nekobox',
    'vethernet',
    'hyper-v',
    'wsl',
    'vmware',
    'vmnet',
    'virtualbox',
    'vbox',
    'docker',
    'tailscale',
    'zerotier',
    'wireguard',
    'radmin',
    'hamachi',
    'bluetooth',
    '蓝牙',
    'teredo',
    'isatap',
    'pseudo',
    'npcap',
    'virtual',
    '虚拟',
    'awdl',
    'llw',
    'anpi',
    'bridge',
  ];
  for (final k in blocked) {
    if (n.contains(k)) return true;
  }
  return false;
}

bool _isUsablePhysicalIpv4(String ip) {
  final parts = ip.split('.');
  if (parts.length != 4) return false;
  final a = int.tryParse(parts[0]) ?? -1;
  final b = int.tryParse(parts[1]) ?? -1;
  if (a < 1 || a > 223 || b < 0 || b > 255) return false;
  if (a == 127) return false;
  if (a == 169 && b == 254) return false;
  // Clash / proxy TUN FakeIP (RFC 2544: 198.18.0.0/15)
  if (a == 198 && (b == 18 || b == 19)) return false;
  // CGNAT / Tailscale overlay (100.64.0.0/10)
  if (a == 100 && (b & 0xC0) == 64) return false;
  // Exclude virtual host-only / sing-box / v2rayN / Docker / Windows ICS gateway IPs
  if (ip == '172.18.0.1' ||
      ip == '172.19.0.1' ||
      ip == '192.168.56.1' ||
      ip == '192.168.137.1') {
    return false;
  }
  return true;
}

bool _isGlobalUnicastIpv6(String rawIp) {
  final ip = rawIp.split('%').first.trim().toLowerCase();
  if (ip.isEmpty || ip == '::1' || ip == '::') return false;
  if (ip.startsWith('fe8') ||
      ip.startsWith('fe9') ||
      ip.startsWith('fea') ||
      ip.startsWith('feb') ||
      ip.startsWith('fc') ||
      ip.startsWith('fd') ||
      ip.startsWith('ff') ||
      ip.startsWith('2001:0:') ||
      ip.startsWith('2001:0000:') ||
      ip.startsWith('2001::') ||
      ip.startsWith('2002:')) {
    return false;
  }
  // RFC 4291 Global Unicast IPv6 (`2000::/3`: first hex digit `2` or `3`)
  final first = ip.codeUnitAt(0);
  return first == 0x32 || first == 0x33;
}

int _scorePhysicalIpv4(String ip) {
  if (ip.startsWith('192.168.')) return 90;
  if (ip.startsWith('10.')) return 85;
  if (ip.startsWith('172.')) {
    final parts = ip.split('.');
    final b = parts.length >= 2 ? (int.tryParse(parts[1]) ?? 0) : 0;
    if (b >= 16 && b <= 31) return 75;
  }
  return 60;
}

/// Enumerates physical NIC LAN IPv4 and global public IPv6 directly via OS interfaces
/// (`NetworkInterface.list`), bypassing Clash/v2rayN/VPN TUN default routes.
Future<String> _buildPrepareSocketParamsJson(
  String stunCsv, {
  bool skipPortMap = false,
}) async {
  final v4Candidates = <MapEntry<int, String>>[];
  final v6Candidates = <String>[];
  try {
    final interfaces = await NetworkInterface.list(
      includeLoopback: false,
      includeLinkLocal: false,
    );
    for (final iface in interfaces) {
      if (_isVirtualAdapterName(iface.name)) continue;
      for (final addr in iface.addresses) {
        if (addr.type == InternetAddressType.IPv4) {
          final ip = addr.address;
          if (_isUsablePhysicalIpv4(ip) &&
              !v4Candidates.any((MapEntry<int, String> e) => e.value == ip)) {
            v4Candidates.add(MapEntry<int, String>(_scorePhysicalIpv4(ip), ip));
          }
        } else if (addr.type == InternetAddressType.IPv6) {
          final ip = addr.address.split('%').first.trim();
          if (_isGlobalUnicastIpv6(ip) && !v6Candidates.contains(ip) && v6Candidates.length < 4) {
            v6Candidates.add(ip);
          }
        }
      }
    }
  } on Object {
    // Non-fatal: Rust fallback route detection will still run.
  }
  v4Candidates.sort((MapEntry<int, String> a, MapEntry<int, String> b) => b.key.compareTo(a.key));
  final orderedV4 = v4Candidates.map((MapEntry<int, String> e) => e.value).toList();
  return jsonEncode(<String, Object>{
    'stunCsv': stunCsv,
    if (skipPortMap) 'skipPortMap': true,
    if (orderedV4.isNotEmpty) 'localIpv4': orderedV4.first,
    if (orderedV4.isNotEmpty) 'localIpv4s': orderedV4.join(','),
    if (v6Candidates.isNotEmpty) 'localIpv6': v6Candidates.first,
    if (v6Candidates.isNotEmpty) 'localIpv6s': v6Candidates.join(','),
  });
}

Future<WebSocket> _connectSignalWsWithRetry(String wsUrl) async {
  Object? lastErr;
  for (var attempt = 0; attempt < 2; attempt++) {
    try {
      final ws = await WebSocket.connect(wsUrl).timeout(const Duration(seconds: 6));
      ws.pingInterval = const Duration(seconds: 25);
      return ws;
    } on Object catch (err) {
      lastErr = err;
      if (attempt == 0) {
        await Future<void>.delayed(const Duration(milliseconds: 250));
      }
    }
  }
  throw StateError('连接 Cloudflare 信令服务器超时，请检查当前网络后重试 ($lastErr)');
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
    final baseDir = ViewerPrefs.resolveAppDataDir() ?? '/tmp/zerobound';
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
  String _localDisplayName = Platform.localHostname;
  bool _connected = false;
  bool _connecting = false;
  String? _lastError;
  List<String> _stunServers = kDefaultStunServers;
  List<CloudAccountDevice> _accountDevices = const <CloudAccountDevice>[];
  P2pIdentity? _identity;

  WebSocket? _ws;
  StreamSubscription<Object?>? _wsSub;
  Timer? _heartbeatTimer;
  Timer? _uiDeviceSyncTimer;
  Timer? _reconnectTimer;
  int _reconnectBackoffSec = 2;
  int _pingSeq = 1;
  int _lastPingSentMs = 0;
  int _lastWsRxMs = 0;
  int _signalRttMs = 35;
  bool _disposed = false;

  // Track active incoming Host P2P sessions, pending prepared sockets, & reusable Cone sockets
  final Map<int, P2pPreparedSocket> _hostPreparedBySession = <int, P2pPreparedSocket>{};
  final Map<int, String> _hostPeerBySession = <int, String>{};
  final Map<String, ({P2pPreparedSocket prep, int savedAtMs, int lastSessionId})> _hostReusableConeByPeer =
      <String, ({P2pPreparedSocket prep, int savedAtMs, int lastSessionId})>{};
  final Map<int, int> _activeHostSessionHandles = <int, int>{};
  final Map<int, Timer> _activeHostPollTimers = <int, Timer>{};

  static bool _isConeNatType(String natType) =>
      !natType.contains('symmetric') && natType != 'unknown';

  CloudAccountStore get account => _account;
  String get localDisplayName => _localDisplayName;
  bool get connected => _connected;
  bool get connecting => _connecting;
  String? get lastError => _lastError;
  String get stunCsv => _stunServers.join(',');
  List<CloudAccountDevice> get accountDevices => _accountDevices;
  P2pIdentity? get identity => _identity ??= P2pFfi.getIdentity();

  void setLocalDisplayName(String name) {
    final cleaned = name.trim();
    if (cleaned.isNotEmpty) {
      _localDisplayName = cleaned;
    }
  }

  void reloadAccountFromDisk() {
    _account = CloudAccountStore.loadSync();
    notifyListeners();
  }

  Future<void> startIfConfigured() async {
    if (Platform.environment['ZB_VIEWER_MODE'] == '1' || _disposed) return;
    _identity ??= P2pFfi.getIdentity();
    if (_account.hasSignalUrl) {
      await _connectWebSocket();
    }
  }

  /// Sends a 6-digit email verification code via Resend API on the Cloudflare SignalHub Worker.
  Future<({String? error, int cooldownSec})> sendRegisterCode({
    required String signalUrl,
    required String email,
  }) async {
    final httpBase = normalizeSignalHttpBase(signalUrl);
    if (httpBase.isEmpty) {
      return (error: '未配置信令服务地址', cooldownSec: 0);
    }
    final client = HttpClient()..connectionTimeout = const Duration(seconds: 8);
    try {
      final uri = Uri.parse('$httpBase/api/auth/send-code');
      final req = await client.postUrl(uri);
      req.headers.contentType = ContentType.json;
      req.write(jsonEncode(<String, String>{'email': email.trim()}));
      final resp = await req.close().timeout(const Duration(seconds: 12));
      final bodyText = await utf8.decoder.bind(resp).join();
      final decoded = jsonDecode(bodyText);
      if (decoded is! Map<String, Object?>) {
        return (error: '信令服务器返回格式异常 (HTTP ${resp.statusCode})', cooldownSec: 0);
      }
      if (resp.statusCode != 200 || decoded['ok'] != true) {
        final retrySec = (decoded['retryAfterSec'] as num?)?.toInt() ?? 0;
        final msg = (decoded['message'] as String?) ??
            (decoded['error'] as String?) ??
            '发送验证码失败 (HTTP ${resp.statusCode})';
        return (error: msg, cooldownSec: retrySec);
      }
      final cooldown = (decoded['cooldownSec'] as num?)?.toInt() ?? 60;
      return (error: null, cooldownSec: cooldown);
    } on Object catch (err) {
      return (error: '无法连接信令服务: $err', cooldownSec: 0);
    } finally {
      client.close(force: true);
    }
  }

  /// Registers a new ZeroBound account with a verified 6-digit email OTP and connects immediately.
  Future<String?> registerAccount({
    required String signalUrl,
    required String username,
    required String password,
    required String verificationCode,
  }) async {
    return _authenticate(
      path: '/api/auth/register',
      signalUrl: signalUrl,
      username: username,
      password: password,
      verificationCode: verificationCode,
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
    String? verificationCode,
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
        'email': username.trim(),
        'username': username.trim(),
        'password': password,
        if (verificationCode != null && verificationCode.trim().isNotEmpty)
          'code': verificationCode.trim(),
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

  /// Requests an immediate fresh same-account device online/offline snapshot from `SignalHub`.
  /// Reconnects automatically if the signaling WebSocket dropped.
  Future<void> requestDeviceListRefresh() async {
    if (_disposed || !_account.hasSignalUrl) return;
    final ws = _ws;
    if (ws != null && _connected) {
      try {
        ws.add(jsonEncode(<String, Object>{'type': 'list_devices'}));
        return;
      } on Object {
        _onWsClosed();
      }
    }
    await reconnectNow();
  }

  Future<void> _connectWebSocket() async {
    if (_connecting || _disposed || !_account.hasSignalUrl) return;
    final httpBase = normalizeSignalHttpBase(_account.signalUrl);
    final wsUrl = '${toSignalWsBase(httpBase)}/ws';

    _connecting = true;
    notifyListeners();
    try {
      final ws = await WebSocket.connect(wsUrl).timeout(const Duration(seconds: 8));
      ws.pingInterval = const Duration(seconds: 25);
      if (_disposed) {
        await ws.close();
        return;
      }
      _ws = ws;
      _connected = true;
      _connecting = false;
      _lastError = null;
      _reconnectBackoffSec = 2;
      _lastWsRxMs = DateTime.now().millisecondsSinceEpoch;
      notifyListeners();

      _wsSub = ws.listen(
        (Object? ev) {
          if (identical(_ws, ws)) _onWsMessage(ev);
        },
        onDone: () => _onWsClosed(ws),
        onError: (Object _) => _onWsClosed(ws),
      );

      _sendRegisterPayload(ws);

      // 45-second low-power heartbeat aligned with AGENTS.md §1.3 + half-open zombie watchdog
      _heartbeatTimer?.cancel();
      _heartbeatTimer = Timer.periodic(const Duration(seconds: 45), (_) {
        if (_ws != null && _connected) {
          final now = DateTime.now().millisecondsSinceEpoch;
          if (_lastWsRxMs > 0 && now - _lastWsRxMs > 95000) {
            final stale = _ws;
            _onWsClosed(stale);
            unawaited(stale?.close().then<void>((_) {}, onError: (Object _) {}));
            return;
          }
          _lastPingSentMs = now;
          try {
            _ws!.add(jsonEncode(<String, Object>{'type': 'ping', 'seq': _pingSeq++}));
          } on Object {
            _onWsClosed(_ws);
          }
        }
      });

      // Active-UI presence refresh every 15s (only runs while main desktop UI window is open)
      _uiDeviceSyncTimer?.cancel();
      _uiDeviceSyncTimer = Timer.periodic(const Duration(seconds: 15), (_) {
        if (_ws != null && _connected && _account.isSignedIn) {
          final now = DateTime.now().millisecondsSinceEpoch;
          if (_lastWsRxMs > 0 && now - _lastWsRxMs > 65000) {
            final stale = _ws;
            _onWsClosed(stale);
            unawaited(stale?.close().then<void>((_) {}, onError: (Object _) {}));
            return;
          }
          try {
            _ws!.add(jsonEncode(<String, Object>{'type': 'list_devices'}));
          } on Object {
            _onWsClosed(_ws);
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
    final hostName = _localDisplayName.isNotEmpty ? _localDisplayName : Platform.localHostname;
    final effectiveCode = (code >= 100000000 && code <= 999999999)
        ? code
        : (100000000 + (hostName.hashCode.abs() % 900000000));
    final osTag = Platform.isMacOS
        ? 'macOS'
        : (Platform.isWindows ? 'Windows' : (Platform.isAndroid ? 'Android' : 'Linux'));
    final deviceId = id?.deviceId ?? 'dev-$hostName-$osTag';
    final lanIps = localLanIpsProvider();

    try {
      ws.add(jsonEncode(<String, Object?>{
        'type': 'register',
        'deviceId': deviceId,
        'deviceCode9': effectiveCode,
        'hostname': hostName,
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
    _lastWsRxMs = DateTime.now().millisecondsSinceEpoch;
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
    final myHostNorm = _localDisplayName.trim().toLowerCase();
    final myOsNorm = Platform.isMacOS
        ? 'macos'
        : (Platform.isWindows ? 'windows' : (Platform.isAndroid ? 'android' : 'linux'));
    final parsed = <CloudAccountDevice>[];
    for (final item in rawList) {
      if (item is! Map<String, Object?>) continue;
      final devId = (item['deviceId'] as String?) ?? '';
      final code9 = (item['deviceCode9'] as num?)?.toInt() ?? 0;
      final hostname = (item['hostname'] as String?) ?? 'ZeroBound-Device';
      final osTag = (item['osTag'] as String?) ?? 'Desktop';
      if (devId.isEmpty) continue;
      if (myDeviceId.isNotEmpty && devId == myDeviceId) continue;
      if (myCode >= 100000000 && code9 == myCode) continue;
      if (myHostNorm.isNotEmpty &&
          hostname.trim().toLowerCase() == myHostNorm &&
          osTag.trim().toLowerCase() == myOsNorm) {
        continue;
      }

      final rawLan = item['lanIps'];
      final lanIps = rawLan is List<Object?> ? rawLan.whereType<String>().toList() : <String>[];
      parsed.add(
        CloudAccountDevice(
          deviceId: devId,
          deviceCode9: code9,
          hostname: hostname,
          osTag: osTag,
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

    final skipPortMap = msg['skipPortMap'] == true;
    final fromDeviceId = (msg['fromDeviceId'] as String?) ?? '';
    P2pPreparedSocket? prepared;

    // On sequential retry phases (`skipPortMap == true`), if this Host is behind Cone NAT (NAT1/2/3),
    // reuse the EXACT SAME warm socket & external port from Phase 0 so ALL prior 256*phase router
    // pinholes remain simultaneously open (cumulative 256 -> 512 -> ... -> 2048 pinholes, 0ms STUN)!
    if (skipPortMap && fromDeviceId.isNotEmpty) {
      final cached = _hostReusableConeByPeer[fromDeviceId];
      final nowMs = DateTime.now().millisecondsSinceEpoch;
      if (cached != null) {
        if (nowMs - cached.savedAtMs <= 18000 && _isConeNatType(cached.prep.natType)) {
          final prevHandle = _activeHostSessionHandles.remove(cached.lastSessionId);
          _activeHostPollTimers.remove(cached.lastSessionId)?.cancel();
          var prevConsumedSocket = false;
          if (prevHandle != null) {
            final preStop = P2pFfi.pollStatus(prevHandle);
            if (preStop.state == 'handshaking' || preStop.state == 'connected') {
              prevConsumedSocket = true;
            }
            P2pFfi.stopSession(prevHandle);
            if (!prevConsumedSocket) {
              // Wait briefly (< 120ms) for the stopped punching task to return v4_socket to warm_sockets.
              for (var w = 0; w < 12; w++) {
                final st = P2pFfi.pollStatus(prevHandle);
                if (!st.ok || st.state != 'punching') break;
                await Future<void>.delayed(const Duration(milliseconds: 10));
              }
            }
          }
          if (!prevConsumedSocket) {
            prepared = cached.prep;
          } else {
            _hostReusableConeByPeer.remove(fromDeviceId);
          }
        } else {
          _hostReusableConeByPeer.remove(fromDeviceId);
        }
      }
    }

    if (prepared == null) {
      final prepareParams = await _buildPrepareSocketParamsJson(
        stunCsv,
        skipPortMap: skipPortMap,
      );
      prepared = await P2pFfi.prepareSocketAsync(prepareParams);
    }
    if (prepared == null) {
      ws.add(jsonEncode(<String, Object>{
        'type': 'punch_reject',
        'sessionId': sessionId,
        'reason': '被控端无法初始化 P2P UDP 套接字',
      }));
      return;
    }
    _hostPreparedBySession[sessionId] = prepared;
    if (fromDeviceId.isNotEmpty) {
      _hostPeerBySession[sessionId] = fromDeviceId;
      if (_isConeNatType(prepared.natType)) {
        _hostReusableConeByPeer[fromDeviceId] = (
          prep: prepared,
          savedAtMs: DateTime.now().millisecondsSinceEpoch,
          lastSessionId: sessionId,
        );
      } else {
        _hostReusableConeByPeer.remove(fromDeviceId);
      }
    }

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

  /// Host-side `punch_go`: starts pure P2P punch (Tier 0 LAN / Tier 1 IPv6 / Tier 2 NAT-PMP /
  /// Tier 3 Cone / Tier 4 Asymmetric Symmetric) + Noise_IK + AEAD bridge to `127.0.0.1:47990`.
  /// Cloudflare Workers relay is intentionally disabled to prevent high-latency forwarding.
  Future<void> _handleHostPunchGo(Map<String, Object?> msg) async {
    final sessionId = (msg['sessionId'] as num?)?.toInt() ?? 0;
    final prepared = _hostPreparedBySession.remove(sessionId);
    final peerDevId = _hostPeerBySession.remove(sessionId) ?? '';
    if (sessionId == 0 || prepared == null) return;

    final punchPhase = (msg['punchPhase'] as num?)?.toInt() ?? 0;
    final started = P2pFfi.startSession(<String, Object?>{
      'preparedHandle': prepared.handle,
      'isHost': true,
      'sessionId': sessionId,
      'sessionToken': (msg['sessionToken'] as num?)?.toInt() ?? 1,
      'punchKeyHex': (msg['punchKeyHex'] as String?) ?? '',
      'punchStartUnixMs': (msg['punchStartUnixMs'] as num?)?.toInt() ?? 0,
      'serverUnixMs': (msg['serverUnixMs'] as num?)?.toInt() ?? 0,
      'punchDelayMs': (msg['punchDelayMs'] as num?)?.toInt() ?? -1,
      'punchPhase': punchPhase,
      'peerX25519PubHex': (msg['peerX25519PubHex'] as String?) ?? '',
      'peerEd25519PubHex': (msg['peerEd25519PubHex'] as String?) ?? '',
      'peerNatType': (msg['peerNatType'] as String?) ?? 'unknown',
      'peerNatPortDelta': (msg['peerNatPortDelta'] as num?)?.toInt() ?? 0,
      'peerCandidates': msg['peerCandidates'] ?? const <Object>[],
      'hostTargetPort': 47990,
      'allowRelay': false,
      'reuseWarmOnFail': _isConeNatType(prepared.natType) && punchPhase < 7,
    });
    if (started == null) return;

    final handle = started.sessionHandle;
    _activeHostSessionHandles[sessionId] = handle;

    _activeHostPollTimers[sessionId]?.cancel();
    _activeHostPollTimers[sessionId] = Timer.periodic(
      const Duration(milliseconds: 150),
      (Timer timer) {
        final st = P2pFfi.pollStatus(handle);
        if ((st.state == 'handshaking' || st.state == 'connected') && peerDevId.isNotEmpty) {
          _hostReusableConeByPeer.remove(peerDevId);
        }
        if (!st.ok || st.state == 'closed' || st.state == 'failed') {
          timer.cancel();
          _activeHostPollTimers.remove(sessionId);
          _activeHostSessionHandles.remove(sessionId);
          P2pFfi.stopSession(handle);
        }
      },
    );
  }

  void _onWsClosed([WebSocket? expectedWs]) {
    if (expectedWs != null && !identical(_ws, expectedWs)) {
      return;
    }
    _heartbeatTimer?.cancel();
    _heartbeatTimer = null;
    _uiDeviceSyncTimer?.cancel();
    _uiDeviceSyncTimer = null;
    final oldSub = _wsSub;
    _wsSub = null;
    if (oldSub != null) {
      unawaited(oldSub.cancel());
    }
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
    _uiDeviceSyncTimer?.cancel();
    _uiDeviceSyncTimer = null;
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
    _uiDeviceSyncTimer?.cancel();
    for (final t in _activeHostPollTimers.values) {
      t.cancel();
    }
    for (final h in _activeHostSessionHandles.values) {
      P2pFfi.stopSession(h);
    }
    _activeHostSessionHandles.clear();
    _hostPreparedBySession.clear();
    _hostPeerBySession.clear();
    _hostReusableConeByPeer.clear();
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

    onProgress?.call('正在并发探测公网 NAT 并连接信令服务器...');
    final stunCsv = kDefaultStunServers.join(',');
    final prepareParamsPhase0 = await _buildPrepareSocketParamsJson(stunCsv);
    final phase0Map = jsonDecode(prepareParamsPhase0) as Map<String, Object?>;
    final prepareParamsFast = jsonEncode(<String, Object?>{...phase0Map, 'skipPortMap': true});
    // Execute local STUN/UPnP socket preparation AND Cloudflare WS TLS handshake IN PARALLEL!
    final prepFuture = P2pFfi.prepareSocketAsync(prepareParamsPhase0);
    final WebSocket ws;
    try {
      ws = await _connectSignalWsWithRetry('$wsBase/ws');
    } catch (_) {
      unawaited(prepFuture.then<void>((_) {}, onError: (Object _) {}));
      rethrow;
    }
    final P2pPreparedSocket? prepared;
    try {
      prepared = await prepFuture;
    } catch (_) {
      await ws.close();
      rethrow;
    }
    if (prepared == null) {
      await ws.close();
      throw StateError('本地 UDP P2P 套接字初始化失败');
    }

    final registeredCompleter = Completer<void>();
    Completer<Map<String, Object?>>? pendingGoCompleter;
    int? activePendingSessionId;
    final staleSessionIds = <int>{};
    var rttMs = 35;
    final pingSentAt = DateTime.now().millisecondsSinceEpoch;

    final sub = ws.listen(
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
          if (!registeredCompleter.isCompleted) registeredCompleter.complete();
        } else if (type == 'punch_pending') {
          final sid = (msg['sessionId'] as num?)?.toInt();
          if (sid != null && sid > 0) activePendingSessionId = sid;
          onProgress?.call('已通知被控端，正在同步双端打洞时钟...');
        } else if (type == 'punch_go' && msg['role'] == 'client') {
          final sid = (msg['sessionId'] as num?)?.toInt() ?? 0;
          if (sid > 0 && staleSessionIds.contains(sid)) {
            return;
          }
          final c = pendingGoCompleter;
          if (c != null && !c.isCompleted) c.complete(msg);
        } else if (type == 'punch_error' || type == 'error') {
          final reason = (msg['message'] as String?) ?? (msg['code'] as String?) ?? '信令协调失败';
          final c = pendingGoCompleter;
          if (c != null && !c.isCompleted) c.completeError(StateError(reason));
          if (!registeredCompleter.isCompleted) {
            registeredCompleter.completeError(StateError(reason));
          }
        }
      },
      onError: (Object err) {
        final e = StateError('信令连接中断: $err');
        final c = pendingGoCompleter;
        if (c != null && !c.isCompleted) c.completeError(e);
        if (!registeredCompleter.isCompleted) registeredCompleter.completeError(e);
      },
      onDone: () {
        final e = StateError('信令连接已关闭');
        final c = pendingGoCompleter;
        if (c != null && !c.isCompleted) c.completeError(e);
        if (!registeredCompleter.isCompleted) registeredCompleter.completeError(e);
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

    try {
      await registeredCompleter.future.timeout(
        const Duration(seconds: 8),
        onTimeout: () => throw StateError('连接 Cloudflare 信令服务器超时'),
      );
    } catch (_) {
      await sub.cancel();
      await ws.close();
      rethrow;
    }

    // Fast sequential multi-phase pure P2P punching (up to 8 coprime-step phases for asymmetric
    // NAT4<->NAT3). Reuses the already-open signaling WS & cached physical NIC params with
    // `skipPortMap: true` on retries (~0.65s per retry round), strictly obeying per-session
    // Tier 4 budgets (<= 64 sockets, <= 256 ports, < 25 KB, <= 1.2s, immediate socket cleanup).
    const maxPhases = 8;
    String lastError = 'P2P 直连打洞失败';
    P2pPreparedSocket? currentPrepared = prepared;
    var connectedOk = false;

    try {
      for (var phase = 0; phase < maxPhases; phase++) {
        final activePrep = currentPrepared ?? await P2pFfi.prepareSocketAsync(prepareParamsFast);
        currentPrepared = null;
        if (activePrep == null) {
          lastError = '本地 UDP P2P 套接字初始化失败';
          break;
        }

        Map<String, Object?>? goMsg;
        for (var sigTry = 0; sigTry < 2; sigTry++) {
          final goCompleter = Completer<Map<String, Object?>>();
          pendingGoCompleter = goCompleter;
          ws.add(jsonEncode(<String, Object?>{
            'type': 'punch_request',
            if (targetDeviceId.isNotEmpty) 'targetDeviceId': targetDeviceId,
            if (targetCode9 >= 100000000) 'targetCode9': targetCode9,
            'pinCode': pinCode,
            'natType': activePrep.natType,
            'natPortDelta': activePrep.natPortDelta,
            'rttMs': rttMs,
            'punchPhase': phase,
            'skipPortMap': phase > 0 || sigTry > 0,
            'candidates': activePrep.candidates,
          }));

          try {
            goMsg = await goCompleter.future.timeout(const Duration(seconds: 8));
            activePendingSessionId = null;
            break;
          } on TimeoutException {
            if (activePendingSessionId != null) {
              staleSessionIds.add(activePendingSessionId!);
              activePendingSessionId = null;
            }
            if (sigTry == 0) {
              onProgress?.call('被控端响应较慢，正在自动重发打洞指令...');
              continue;
            }
            throw StateError('等待被控端响应超时，请确认对方设备在线');
          } finally {
            pendingGoCompleter = null;
          }
        }
        if (goMsg == null) {
          throw StateError('等待被控端响应超时，请确认对方设备在线');
        }

        final sessionId = (goMsg['sessionId'] as num?)?.toInt() ?? 1;
        final peerName = (goMsg['peerHostname'] as String?) ?? fallbackDisplayName;
        final peerNat = (goMsg['peerNatType'] as String?) ?? 'unknown';
        final hasLocalV6 = activePrep.candidates.any((Map<String, Object> c) => c['kind'] == 'ipv6');
        final natLabel = _formatNatTypeLabel(activePrep.natType);
        final hintParts = <String>[
          if (hasLocalV6) 'IPv6 直连',
          if (natLabel.isNotEmpty) natLabel,
          if (phase > 0) '第 ${phase + 1}/$maxPhases 轮',
        ];
        onProgress?.call(
          hintParts.isEmpty
              ? '正在执行纯 P2P 直连打洞...'
              : '正在执行纯 P2P 直连打洞 (${hintParts.join(' · ')})...',
        );

        final started = P2pFfi.startSession(<String, Object?>{
          'preparedHandle': activePrep.handle,
          'isHost': false,
          'sessionId': sessionId,
          'sessionToken': (goMsg['sessionToken'] as num?)?.toInt() ?? 1,
          'punchKeyHex': (goMsg['punchKeyHex'] as String?) ?? '',
          'punchStartUnixMs': (goMsg['punchStartUnixMs'] as num?)?.toInt() ?? 0,
          'serverUnixMs': (goMsg['serverUnixMs'] as num?)?.toInt() ?? 0,
          'punchDelayMs': (goMsg['punchDelayMs'] as num?)?.toInt() ?? -1,
          'punchPhase': (goMsg['punchPhase'] as num?)?.toInt() ?? phase,
          'peerX25519PubHex': (goMsg['peerX25519PubHex'] as String?) ?? '',
          'peerEd25519PubHex': (goMsg['peerEd25519PubHex'] as String?) ?? '',
          'peerNatType': peerNat,
          'peerNatPortDelta': (goMsg['peerNatPortDelta'] as num?)?.toInt() ?? 0,
          'peerCandidates': goMsg['peerCandidates'] ?? const <Object>[],
          'hostTargetPort': 47990,
          'allowRelay': false,
          'reuseWarmOnFail': _isConeNatType(activePrep.natType) && phase + 1 < maxPhases,
        });
        if (started == null) {
          lastError = '无法启动 P2P 加密通道';
          break;
        }

        final deadline = DateTime.now().add(const Duration(milliseconds: 4500));
        var phaseFailed = false;
        var reachedHandshaking = false;
        while (DateTime.now().isBefore(deadline)) {
          final st = P2pFfi.pollStatus(started.sessionHandle);
          if (st.state == 'handshaking') {
            reachedHandshaking = true;
            onProgress?.call('P2P 直连打通 (${st.linkBadge.label})，正在完成端到端加密握手...');
          } else if (st.state == 'connected') {
            connectedOk = true;
            await sub.cancel();
            return ClientP2pTunnel(
              sessionHandle: started.sessionHandle,
              localTunnelPort: started.localTunnelPort,
              linkBadge: st.linkBadge,
              rttMs: st.rttMs > 0 ? st.rttMs : rttMs.toDouble(),
              peerAddr: st.peerAddr,
              peerDisplayName: peerName,
              signalWs: ws,
            );
          } else if (st.state == 'failed' || st.state == 'closed') {
            lastError = st.error.isNotEmpty ? st.error : 'P2P 直连打洞失败';
            P2pFfi.stopSession(started.sessionHandle);
            phaseFailed = true;
            // Only reuse the Cone warm socket if it never entered `handshaking` (meaning
            // `v4_socket` was returned to `warm_sockets` before transitioning to `failed`).
            if (!reachedHandshaking &&
                st.state == 'failed' &&
                _isConeNatType(activePrep.natType) &&
                phase + 1 < maxPhases) {
              currentPrepared = activePrep;
            }
            break;
          }
          await Future<void>.delayed(const Duration(milliseconds: 40));
        }

        if (!phaseFailed) {
          P2pFfi.stopSession(started.sessionHandle);
          lastError = 'P2P 直连打洞与加密握手超时';
        }

        final involvesSymmetric =
            activePrep.natType.contains('symmetric') ||
            activePrep.natType == 'unknown' ||
            peerNat.contains('symmetric') ||
            peerNat == 'unknown';
        if (!involvesSymmetric && phase >= 1) {
          // Non-symmetric Cone<->Cone only needs 1 retry; stop early if UDP is blocked.
          break;
        }
        if (phase + 1 < maxPhases) {
          onProgress?.call('正在切换端口相位极速重试第 ${phase + 2}/$maxPhases 轮 P2P 穿洞...');
        }
      }

      throw StateError(lastError);
    } finally {
      if (!connectedOk) {
        await sub.cancel();
        await ws.close();
      }
    }
  }
}
