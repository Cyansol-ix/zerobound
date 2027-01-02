/// Canonical ZeroBound application version & release endpoints (starting at V0.1.0).
const String kAppVersion = '0.1.6';
const String kAppVersionLabel = 'V$kAppVersion';
const int kAppBuildNumber = 7;

/// Primary update metadata endpoint hosted on ZeroBound Cloudflare Signal Worker.
const String kUpdateManifestUrl = 'https://zb-signal.zerobound.cv/api/v1/releases/latest';

/// Direct GitHub Releases API fallback when the primary worker endpoint is unreachable.
const String kGitHubLatestReleaseUrl =
    'https://api.github.com/repos/Cyansol-ix/zerobound/releases/latest';

/// Compares two semantic version strings (e.g. `0.1.0`, `v0.1.2`, `0.2.0-beta.1`).
/// Returns `< 0` if `a < b`, `0` if equal, `> 0` if `a > b`.
int compareSemver(String rawA, String rawB) {
  final a = _parseSemver(rawA);
  final b = _parseSemver(rawB);
  for (var i = 0; i < 3; i++) {
    if (a.core[i] != b.core[i]) {
      return a.core[i].compareTo(b.core[i]);
    }
  }
  if (a.pre.isEmpty && b.pre.isEmpty) return 0;
  if (a.pre.isEmpty) return 1; // stable > prerelease
  if (b.pre.isEmpty) return -1;
  return a.pre.compareTo(b.pre);
}

({List<int> core, String pre}) _parseSemver(String raw) {
  var cleaned = raw.trim();
  if (cleaned.startsWith('v') || cleaned.startsWith('V')) {
    cleaned = cleaned.substring(1);
  }
  final plusIdx = cleaned.indexOf('+');
  if (plusIdx >= 0) cleaned = cleaned.substring(0, plusIdx);
  String pre = '';
  final dashIdx = cleaned.indexOf('-');
  if (dashIdx >= 0) {
    pre = cleaned.substring(dashIdx + 1).toLowerCase();
    cleaned = cleaned.substring(0, dashIdx);
  }
  final parts = cleaned.split('.');
  int partAt(int idx) => idx < parts.length ? (int.tryParse(parts[idx]) ?? 0) : 0;
  return (core: <int>[partAt(0), partAt(1), partAt(2)], pre: pre);
}
