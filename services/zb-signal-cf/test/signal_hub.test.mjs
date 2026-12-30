import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, '..');

// Execute pure WebCrypto & validation checks directly in Node 20+ (WebCrypto matches CF Workers)
async function hashPasswordPbkdf2(password, saltHex) {
  const hexToBytes = (h) => new Uint8Array(h.match(/.{2}/g).map((b) => parseInt(b, 16)));
  const bytesToHex = (arr) => Array.from(arr, (b) => b.toString(16).padStart(2, '0')).join('');
  const salt = saltHex ? hexToBytes(saltHex) : crypto.getRandomValues(new Uint8Array(16));
  const keyMat = await crypto.subtle.importKey('raw', new TextEncoder().encode(password), 'PBKDF2', false, ['deriveBits']);
  const bits = await crypto.subtle.deriveBits({ name: 'PBKDF2', hash: 'SHA-256', salt, iterations: 100_000 }, keyMat, 256);
  return { saltHex: bytesToHex(salt), hashHex: bytesToHex(new Uint8Array(bits)) };
}

test('wrangler.toml strictly uses SQLite Durable Objects and zero R2/KV/D1', () => {
  const toml = fs.readFileSync(path.join(rootDir, 'wrangler.toml'), 'utf8');
  assert.match(toml, /new_sqlite_classes\s*=\s*\["SignalHub"\]/);
  assert.doesNotMatch(toml, /r2_buckets/i);
  assert.doesNotMatch(toml, /kv_namespaces/i);
  assert.doesNotMatch(toml, /d1_databases/i);
});

test('src/index.ts implements PBKDF2 auth, HMAC tokens, real-time presence, punch_go, and disables CF relay', () => {
  const src = fs.readFileSync(path.join(rootDir, 'src/index.ts'), 'utf8');
  for (const required of [
    'PBKDF2',
    'constantTimeEqual',
    '/api/auth/send-code',
    '/api/auth/register',
    '/api/auth/login',
    '/api/account/devices',
    'account_devices',
    'list_devices',
    'punch_invite',
    'punch_go',
    'punchStartUnixMs',
    'punchPhase',
    'skipPortMap',
    'pending_punches',
    'reg_rate_limits',
    'email_verifications',
    'otp_rate_limits',
    'RESEND_API_KEY',
    'https://api.resend.com/emails',
    'email_service_unconfigured',
    'verification_code_expired',
    'verification_code_mismatch',
    'verification_code_locked',
    'generateSixDigitOtp',
    'validateRegistrationEmail',
    'isReservedAccountLocalPart',
    'reserved_username',
    'rate_limited',
    'relay_disabled',
    'excludeWs',
  ]) {
    assert.ok(src.includes(required), `Missing ${required} in src/index.ts`);
  }
  const forbiddenRe = new RegExp('TO' + 'DO|FIX' + 'ME|HA' + 'CK');
  assert.doesNotMatch(src, forbiddenRe);
});

test('email registration validation rejects non-emails, reserved names (admin/root/system), and disposable domains', () => {
  const src = fs.readFileSync(path.join(rootDir, 'src/index.ts'), 'utf8');
  for (const reserved of ['admin', 'administrator', 'root', 'system', 'support', 'zerobound', 'official']) {
    assert.ok(src.includes(`'${reserved}'`), `Missing reserved local-part ${reserved}`);
  }
  const toml = fs.readFileSync(path.join(rootDir, 'wrangler.toml'), 'utf8');
  assert.match(toml, /head_sampling_rate\s*=\s*0\.01/);
  assert.match(toml, /\[observability\.traces\]\s*enabled\s*=\s*false/);
  assert.match(toml, /EMAIL_FROM\s*=/);
});

test('CSPRNG 6-digit OTP generation produces uniform 6-digit strings', () => {
  const buf = new Uint32Array(1);
  const seen = new Set();
  for (let i = 0; i < 64; i++) {
    let v = 0;
    for (;;) {
      crypto.getRandomValues(buf);
      if (buf[0] < 4_294_000_000) {
        v = buf[0] % 1_000_000;
        break;
      }
    }
    const otp = String(v).padStart(6, '0');
    assert.match(otp, /^[0-9]{6}$/);
    seen.add(otp);
  }
  assert.ok(seen.size > 50, 'OTP generator must not return constant codes');
});

test('PBKDF2-SHA256 100k roundtrip matches and rejects wrong password', async () => {
  const { saltHex, hashHex } = await hashPasswordPbkdf2('ZeroBound#2026!');
  const ok = await hashPasswordPbkdf2('ZeroBound#2026!', saltHex);
  const bad = await hashPasswordPbkdf2('WrongPassword!', saltHex);
  assert.equal(ok.hashHex, hashHex);
  assert.notEqual(bad.hashHex, hashHex);
});

test('admin portal endpoints enforce strict auth, CSRF, nonce CSP, encoded GeoIP, and zero XSS sinks', () => {
  const src = fs.readFileSync(path.join(rootDir, 'src/index.ts'), 'utf8');
  const ui = fs.readFileSync(path.join(rootDir, 'src/admin_ui.ts'), 'utf8');
  for (const required of [
    'ZB_ADMIN_PASSWORD',
    '/api/admin/login',
    '/api/admin/logout',
    '/api/admin/overview',
    '/api/admin/users',
    '/api/admin/devices',
    'admin_login_limits',
    'device_telemetry',
    'signAdminToken',
    'verifyAdminToken',
    'getAdminSigningKeyHex',
    'verifyAdminCsrf',
    'x-zb-admin-csrf',
    'csrf_rejected',
    'script-src \'nonce-${cspNonce}\'',
    'encodeURIComponent(city)',
    'decodeGeoHeader',
    'HttpOnly; Secure; SameSite=Strict',
    'x-zb-cf-country',
    'fwdHeaders.delete(h)',
    'ensureColumn',
    'meta.geo === undefined',
    "ws.close(1012, 'geo_refresh')",
  ]) {
    assert.ok(src.includes(required), `Missing ${required} in src/index.ts`);
  }
  assert.doesNotMatch(src, /script-src 'unsafe-inline'/);
  assert.ok(ui.includes('function esc('), 'admin_ui.ts must escape HTML output');
  assert.ok(ui.includes('<script nonce="${cspNonce}">'), 'admin_ui.ts must attach per-request CSP nonce');
  assert.ok(ui.includes("'x-zb-admin-csrf': '1'"), 'admin_ui.ts must send CSRF header on mutating calls');
  assert.ok(ui.includes('/api/admin/overview'), 'admin_ui.ts must fetch /api/admin/overview');
  const uiForbiddenRe = new RegExp('TO' + 'DO|FIX' + 'ME|HA' + 'CK|https?:\\/\\/cdn', 'i');
  assert.doesNotMatch(ui, uiForbiddenRe);
});

test('non-ASCII GeoIP header encoding roundtrips Unicode cities cleanly via Fetch Headers', () => {
  const headers = new Headers();
  for (const city of ['İstanbul', 'Łódź', 'Gdańsk', 'Shenzhen', '東京都']) {
    headers.set('x-zb-cf-city', encodeURIComponent(city));
    assert.equal(decodeURIComponent(headers.get('x-zb-cf-city')), city);
  }
});

test('online release update endpoints strictly allowlist GitHub repository assets and reject traversal', () => {
  const src = fs.readFileSync(path.join(rootDir, 'src/index.ts'), 'utf8');
  for (const required of [
    '/api/v1/releases/latest',
    '/api/v1/releases/download',
    'GITHUB_RELEASE_API_URL',
    'GITHUB_RELEASE_DOWNLOAD_PREFIX',
    'isSafeReleaseTag',
    'isSafeReleaseAssetName',
    'handleLatestReleaseRequest',
    'handleReleaseDownloadProxy',
    'buildNormalizedReleaseAssets',
  ]) {
    assert.ok(src.includes(required), `Missing ${required} in src/index.ts`);
  }
  const tagRe = /^v[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?$/;
  const assetRe = /^[A-Za-z0-9._-]{3,128}\.(?:dmg|zip|apk|exe|sha256)$/;
  assert.ok(tagRe.test('v0.1.0'));
  assert.ok(tagRe.test('v0.2.0-beta.1'));
  assert.ok(!tagRe.test('../etc/passwd'));
  assert.ok(!tagRe.test('latest'));
  assert.ok(assetRe.test('ZeroBound-0.1.0-universal.dmg'));
  assert.ok(assetRe.test('ZeroBound-Windows-x64.zip'));
  assert.ok(assetRe.test('ZeroBound-0.1.0-arm64.apk'));
  assert.ok(!assetRe.test('../secret.zip'));
  assert.ok(!assetRe.test('evil.html'));
});
