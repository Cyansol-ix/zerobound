/**
 * ZeroBound Cloudflare Workers + SQLite Durable Object Signaling & Account Hub (ZERO R2).
 *
 * Security & Architecture Guarantees (aligned with AGENTS.md):
 * - Zero R2, zero KV, zero external DB: uses SQLite-backed Durable Objects (Cloudflare Free tier).
 * - Password storage uses WebCrypto PBKDF2-SHA256 (100,000 iterations) + random 16-byte salt
 *   with constant-time digest comparison; plaintext passwords are never persisted.
 * - Auth tokens are HMAC-SHA256 signed (using `env.ZB_AUTH_SECRET` or a per-DO random 32B secret
 *   auto-generated once inside SQLite).
 * - Cloudflare media relay (`/relay`) is intentionally disabled (`410 relay_disabled`) so Workers
 *   strictly handles lightweight signaling, real-time presence, and P2P punch coordination.
 */

import { renderAdminHtml } from './admin_ui';

export interface Env {
  SIGNAL_HUB: DurableObjectNamespace;
  ZB_AUTH_SECRET?: string;
  STUN_SERVERS?: string;
  RESEND_API_KEY?: string;
  EMAIL_FROM?: string;
  ZB_ADMIN_PASSWORD?: string;
  GITHUB_TOKEN?: string;
}

export interface GeoInfo {
  country: string;
  region: string;
  city: string;
  isp: string;
  colo: string;
}

export interface NetCandidateWire {
  kind: 'lan' | 'ipv6' | 'port_mapped' | 'stun' | 'relay';
  addr: string; // "ip:port" or "[ipv6]:port"
  priority: number;
}

export interface DeviceSessionMeta {
  deviceId: string;
  deviceCode9: number;
  hostname: string;
  osTag: string;
  accountId: string | null;
  accountUsername: string | null;
  ed25519PubHex: string;
  x25519PubHex: string;
  lanIps: string[];
  natType: string;
  natPortDelta: number;
  candidates: NetCandidateWire[];
  allowUnattended: boolean;
  lastHeartbeatMs: number;
  geo?: GeoInfo;
  lastTelemetrySyncMs?: number;
}

interface PendingPunch {
  sessionId: number;
  sessionToken: number;
  punchKeyHex: string;
  relayToken: string;
  requesterDeviceId: string;
  targetDeviceId: string;
  sameAccount: boolean;
  createdAtMs: number;
  requesterCandidates: NetCandidateWire[];
  requesterNatType: string;
  requesterNatPortDelta: number;
  requesterEd25519PubHex: string;
  requesterX25519PubHex: string;
  requesterRttMs: number;
  punchPhase: number;
}

const MAX_USERNAME_LEN = 64;
const MAX_PASSWORD_LEN = 128;
const MAX_HOSTNAME_LEN = 64;
const MAX_CANDIDATES = 16;
const TOKEN_TTL_MS = 30 * 24 * 3600 * 1000; // 30 days
const STALE_DEVICE_MS = 95_000; // > 2 missed 45s heartbeats + leeway
const RELAY_ROOM_TTL_MS = 120_000; // unclaimed room expiry
const REG_RATE_LIMIT_WINDOW_MS = 60 * 60 * 1000; // 1 hour
const REG_RATE_LIMIT_MAX_PER_WINDOW = 5;
const OTP_TTL_MS = 10 * 60 * 1000; // 10 minutes
const OTP_RESEND_COOLDOWN_MS = 60 * 1000; // 60 seconds
const OTP_MAX_WRONG_ATTEMPTS = 5;
const OTP_IP_RATE_LIMIT_MAX = 10; // per hour per IP
const DEFAULT_EMAIL_FROM = 'ZeroBound <noreply@zerobound.cv>';
const ADMIN_TOKEN_TTL_MS = 12 * 60 * 60 * 1000; // 12 hours
const ADMIN_LOGIN_WINDOW_MS = 15 * 60 * 1000; // 15 minutes
const ADMIN_LOGIN_MAX_FAILS = 8;
const ADMIN_COOKIE_NAME = 'zb_admin_session';
const TELEMETRY_HEARTBEAT_SYNC_MS = 5 * 60 * 1000; // throttle SQLite writes to <=1 per 5m per device
const GITHUB_RELEASE_REPO = 'Cyansol-ix/zerobound';
const GITHUB_RELEASE_API_URL = `https://api.github.com/repos/${GITHUB_RELEASE_REPO}/releases/latest`;
const GITHUB_RELEASE_DOWNLOAD_PREFIX = `https://github.com/${GITHUB_RELEASE_REPO}/releases/download/`;
const RELEASE_TAG_RE = /^v[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?$/;
const RELEASE_ASSET_RE = /^[A-Za-z0-9._-]{3,128}\.(?:dmg|zip|apk|exe|sha256)$/;

const RESERVED_ACCOUNT_NAMES = new Set([
  'admin',
  'administrator',
  'root',
  'sysadmin',
  'superadmin',
  'system',
  'sys',
  'support',
  'security',
  'staff',
  'official',
  'zerobound',
  'zb',
  'postmaster',
  'hostmaster',
  'webmaster',
  'abuse',
  'noreply',
  'owner',
  'mod',
  'moderator',
  'operator',
  'service',
  'help',
  'helpdesk',
  'info',
  'contact',
  'billing',
  'finance',
  'legal',
  'privacy',
  'devops',
  'ops',
  'api',
  'bot',
  'daemon',
  'guest',
  'anonymous',
  'test',
  'testing',
  'demo',
  'null',
  'undefined',
  'superuser',
  'master',
  'ceo',
  'cto',
  'founder',
  'kefu',
  'guanliyuan',
  'guanli',
  'houtai',
]);

const RESERVED_ACCOUNT_PREFIXES = [
  'admin',
  'root',
  'sysadmin',
  'superadmin',
  'zerobound',
  'official',
  'support',
  'staff',
  'security',
  'moderator',
  'postmaster',
  'webmaster',
  'hostmaster',
  'noreply',
  'kefu',
  'guanliyuan',
];

const BLOCKED_EMAIL_DOMAINS = new Set([
  'localhost',
  'local',
  'invalid',
  'mailinator.com',
  'yopmail.com',
  'guerrillamail.com',
  '10minutemail.com',
  'tempmail.com',
  'sharklasers.com',
  'trashmail.com',
]);

const BLOCKED_EMAIL_TLDS = new Set(['local', 'localhost', 'invalid', 'internal', 'lan']);

// ---------------------------------------------------------------------------
// Pure WebCrypto helpers (exported for local Node unit tests too)
// ---------------------------------------------------------------------------

export function bytesToHex(bytes: Uint8Array): string {
  let out = '';
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, '0');
  }
  return out;
}

export function hexToBytes(hex: string): Uint8Array {
  if (hex.length % 2 !== 0) return new Uint8Array(0);
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    const v = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    if (Number.isNaN(v)) return new Uint8Array(0);
    out[i] = v;
  }
  return out;
}

export function constantTimeEqual(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length || a.length === 0) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a[i] ^ b[i];
  }
  return diff === 0;
}

export async function hashPasswordPbkdf2(password: string, saltHex?: string): Promise<{
  saltHex: string;
  hashHex: string;
}> {
  const salt = saltHex ? hexToBytes(saltHex) : crypto.getRandomValues(new Uint8Array(16));
  const keyMat = await crypto.subtle.importKey(
    'raw',
    new TextEncoder().encode(password),
    'PBKDF2',
    false,
    ['deriveBits'],
  );
  const bits = await crypto.subtle.deriveBits(
    {
      name: 'PBKDF2',
      hash: 'SHA-256',
      salt,
      iterations: 100_000,
    },
    keyMat,
    256,
  );
  return {
    saltHex: bytesToHex(salt),
    hashHex: bytesToHex(new Uint8Array(bits)),
  };
}

export async function verifyPasswordPbkdf2(
  password: string,
  saltHex: string,
  expectedHashHex: string,
): Promise<boolean> {
  const { hashHex } = await hashPasswordPbkdf2(password, saltHex);
  return constantTimeEqual(hexToBytes(hashHex), hexToBytes(expectedHashHex));
}

function base64UrlEncode(data: Uint8Array): string {
  let bin = '';
  for (let i = 0; i < data.length; i++) bin += String.fromCharCode(data[i]);
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function base64UrlDecode(str: string): Uint8Array {
  const norm = str.replace(/-/g, '+').replace(/_/g, '/');
  const pad = norm.length % 4 === 0 ? '' : '='.repeat(4 - (norm.length % 4));
  const bin = atob(norm + pad);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export interface AuthTokenClaims {
  sub: string; // accountId
  usr: string; // normalized username/email
  exp: number; // unix ms
}

export async function signAuthToken(claims: AuthTokenClaims, secretHex: string): Promise<string> {
  const payloadBytes = new TextEncoder().encode(JSON.stringify(claims));
  const payloadB64 = base64UrlEncode(payloadBytes);
  const key = await crypto.subtle.importKey(
    'raw',
    hexToBytes(secretHex),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  const sig = await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(payloadB64));
  return `${payloadB64}.${base64UrlEncode(new Uint8Array(sig))}`;
}

export async function verifyAuthToken(
  token: string,
  secretHex: string,
  nowMs: number = Date.now(),
): Promise<AuthTokenClaims | null> {
  const dot = token.indexOf('.');
  if (dot <= 0 || dot >= token.length - 1) return null;
  const payloadB64 = token.slice(0, dot);
  const sigB64 = token.slice(dot + 1);
  try {
    const key = await crypto.subtle.importKey(
      'raw',
      hexToBytes(secretHex),
      { name: 'HMAC', hash: 'SHA-256' },
      false,
      ['sign'],
    );
    const expectedSig = new Uint8Array(
      await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(payloadB64)),
    );
    const actualSig = base64UrlDecode(sigB64);
    if (!constantTimeEqual(expectedSig, actualSig)) return null;
    const claims = JSON.parse(new TextDecoder().decode(base64UrlDecode(payloadB64))) as AuthTokenClaims;
    if (
      typeof claims.sub !== 'string' ||
      typeof claims.usr !== 'string' ||
      typeof claims.exp !== 'number' ||
      claims.exp <= nowMs
    ) {
      return null;
    }
    return claims;
  } catch {
    return null;
  }
}

export function normalizeUsername(raw: string): string | null {
  const trimmed = raw.trim().toLowerCase();
  if (trimmed.length < 3 || trimmed.length > MAX_USERNAME_LEN) return null;
  if (!/^[a-z0-9._@+-]+$/.test(trimmed)) return null;
  return trimmed;
}

export function isReservedAccountLocalPart(localPart: string): boolean {
  const baseLocal = localPart.toLowerCase().split('+')[0];
  const baseCompact = baseLocal.replace(/[._-]/g, '');
  if (!baseCompact) return true;
  if (RESERVED_ACCOUNT_NAMES.has(baseLocal) || RESERVED_ACCOUNT_NAMES.has(baseCompact)) {
    return true;
  }
  if (baseCompact.endsWith('admin')) {
    return true;
  }
  for (const prefix of RESERVED_ACCOUNT_PREFIXES) {
    if (baseCompact.startsWith(prefix)) {
      return true;
    }
  }
  return false;
}

export type EmailRegistrationCheck =
  | { ok: true; email: string }
  | { ok: false; error: string; message: string };

export function validateRegistrationEmail(raw: string): EmailRegistrationCheck {
  const email = raw.trim().toLowerCase();
  if (email.length < 6 || email.length > MAX_USERNAME_LEN) {
    return {
      ok: false,
      error: 'invalid_email',
      message: '请使用有效的邮箱地址注册（6-64 位，例如 name@qq.com）',
    };
  }
  const atIdx = email.indexOf('@');
  if (atIdx <= 0 || atIdx !== email.lastIndexOf('@') || atIdx >= email.length - 1) {
    return {
      ok: false,
      error: 'invalid_email',
      message: '账号注册仅支持标准邮箱格式（例如 name@qq.com）',
    };
  }
  const local = email.slice(0, atIdx);
  const domain = email.slice(atIdx + 1);
  if (
    local.length < 2 ||
    local.length > 48 ||
    local.includes('..') ||
    !/^[a-z0-9](?:[a-z0-9._+-]*[a-z0-9])?$/.test(local)
  ) {
    return {
      ok: false,
      error: 'invalid_email',
      message: '邮箱前缀格式不正确，请使用字母、数字和常见符号',
    };
  }
  if (
    domain.length < 4 ||
    domain.length > 60 ||
    !domain.includes('.') ||
    !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$/.test(domain)
  ) {
    return {
      ok: false,
      error: 'invalid_email',
      message: '邮箱域名格式无效，请检查后重试',
    };
  }
  const tld = domain.slice(domain.lastIndexOf('.') + 1);
  if (!/^[a-z]{2,16}$/.test(tld) || BLOCKED_EMAIL_TLDS.has(tld) || BLOCKED_EMAIL_DOMAINS.has(domain)) {
    return {
      ok: false,
      error: 'blocked_email_domain',
      message: '暂不支持临时/本地域名邮箱，请使用常用个人邮箱注册',
    };
  }
  if (isReservedAccountLocalPart(local)) {
    return {
      ok: false,
      error: 'reserved_username',
      message: '该邮箱前缀属于系统保留或敏感名称（如 admin/root/system 等），请更换其他邮箱',
    };
  }
  return { ok: true, email };
}

async function hmacHex(secretHex: string, message: string): Promise<string> {
  const key = await crypto.subtle.importKey(
    'raw',
    hexToBytes(secretHex),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  const sig = await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(message));
  return bytesToHex(new Uint8Array(sig));
}

export function sanitizeCandidates(raw: unknown): NetCandidateWire[] {
  if (!Array.isArray(raw)) return [];
  const validKinds = new Set(['lan', 'ipv6', 'port_mapped', 'stun', 'relay']);
  const out: NetCandidateWire[] = [];
  for (const item of raw) {
    if (out.length >= MAX_CANDIDATES) break;
    if (!item || typeof item !== 'object') continue;
    const obj = item as Record<string, unknown>;
    const kind = typeof obj.kind === 'string' && validKinds.has(obj.kind) ? obj.kind : null;
    const addr = typeof obj.addr === 'string' ? obj.addr.trim() : '';
    const priority = typeof obj.priority === 'number' && Number.isFinite(obj.priority)
      ? Math.max(0, Math.min(100000, Math.trunc(obj.priority)))
      : 100;
    if (!kind || addr.length < 3 || addr.length > 80) continue;
    out.push({ kind: kind as NetCandidateWire['kind'], addr, priority });
  }
  return out;
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      'content-type': 'application/json; charset=utf-8',
      'cache-control': 'no-store',
      'access-control-allow-origin': '*',
      'access-control-allow-headers': 'content-type, authorization',
      'access-control-allow-methods': 'GET, POST, DELETE, OPTIONS',
    },
  });
}

function adminJsonResponse(body: unknown, status = 200, extraHeaders?: Record<string, string>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      'content-type': 'application/json; charset=utf-8',
      'cache-control': 'no-store',
      'x-content-type-options': 'nosniff',
      'x-frame-options': 'DENY',
      ...(extraHeaders ?? {}),
    },
  });
}

function sanitizeGeoText(raw: unknown): string {
  if (typeof raw !== 'string') return '';
  return raw.replace(/[\r\n\0\t]/g, ' ').trim().slice(0, 64);
}

function decodeGeoHeader(raw: string | null): string {
  if (!raw) return '';
  try {
    return sanitizeGeoText(decodeURIComponent(raw));
  } catch {
    return sanitizeGeoText(raw);
  }
}

function extractGeoFromRequestHeaders(request: Request): GeoInfo {
  return {
    country: decodeGeoHeader(request.headers.get('x-zb-cf-country')),
    region: decodeGeoHeader(request.headers.get('x-zb-cf-region')),
    city: decodeGeoHeader(request.headers.get('x-zb-cf-city')),
    isp: decodeGeoHeader(request.headers.get('x-zb-cf-isp')),
    colo: decodeGeoHeader(request.headers.get('x-zb-cf-colo')),
  };
}

function verifyAdminCsrf(request: Request): boolean {
  if (request.headers.get('x-zb-admin-csrf') !== '1') return false;
  const reqOrigin = new URL(request.url).origin;
  const origin = request.headers.get('origin');
  if (origin && origin !== reqOrigin) return false;
  const fetchSite = request.headers.get('sec-fetch-site');
  if (fetchSite && fetchSite !== 'same-origin' && fetchSite !== 'none') return false;
  return true;
}

function parseCookieValue(cookieHeader: string | null, name: string): string | null {
  if (!cookieHeader) return null;
  for (const part of cookieHeader.split(';')) {
    const idx = part.indexOf('=');
    if (idx <= 0) continue;
    const k = part.slice(0, idx).trim();
    if (k === name) return part.slice(idx + 1).trim();
  }
  return null;
}

export async function signAdminToken(expMs: number, secretHex: string): Promise<string> {
  const payloadB64 = base64UrlEncode(new TextEncoder().encode(JSON.stringify({ role: 'admin', exp: expMs })));
  const key = await crypto.subtle.importKey(
    'raw',
    hexToBytes(secretHex),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  const sig = await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(`admin:${payloadB64}`));
  return `${payloadB64}.${base64UrlEncode(new Uint8Array(sig))}`;
}

export async function verifyAdminToken(
  token: string,
  secretHex: string,
  nowMs: number = Date.now(),
): Promise<boolean> {
  const dot = token.indexOf('.');
  if (dot <= 0 || dot >= token.length - 1) return false;
  const payloadB64 = token.slice(0, dot);
  const sigB64 = token.slice(dot + 1);
  try {
    const key = await crypto.subtle.importKey(
      'raw',
      hexToBytes(secretHex),
      { name: 'HMAC', hash: 'SHA-256' },
      false,
      ['sign'],
    );
    const expectedSig = new Uint8Array(
      await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(`admin:${payloadB64}`)),
    );
    const actualSig = base64UrlDecode(sigB64);
    if (!constantTimeEqual(expectedSig, actualSig)) return false;
    const claims = JSON.parse(new TextDecoder().decode(base64UrlDecode(payloadB64))) as {
      role?: string;
      exp?: number;
    };
    return claims.role === 'admin' && typeof claims.exp === 'number' && claims.exp > nowMs;
  } catch {
    return false;
  }
}

function randomHex(byteLen: number): string {
  return bytesToHex(crypto.getRandomValues(new Uint8Array(byteLen)));
}

function randomU32NonZero(): number {
  const arr = crypto.getRandomValues(new Uint32Array(1));
  return arr[0] === 0 ? 1 : arr[0];
}

/** Generates a cryptographically uniform 6-digit numeric OTP using rejection sampling. */
export function generateSixDigitOtp(): string {
  const buf = new Uint32Array(1);
  // 4_294_000_000 is the largest multiple of 1_000_000 below 2^32 (eliminates modulo bias).
  for (;;) {
    crypto.getRandomValues(buf);
    if (buf[0] < 4_294_000_000) {
      return String(buf[0] % 1_000_000).padStart(6, '0');
    }
  }
}

export function isValidSixDigitOtp(raw: unknown): raw is string {
  return typeof raw === 'string' && /^[0-9]{6}$/.test(raw.trim());
}

export function isSafeReleaseTag(tag: string): boolean {
  return RELEASE_TAG_RE.test(tag) && !tag.includes('..');
}

export function isSafeReleaseAssetName(name: string): boolean {
  return (
    RELEASE_ASSET_RE.test(name) &&
    !name.includes('..') &&
    !name.includes('/') &&
    !name.includes('\\')
  );
}

interface NormalizedReleaseAsset {
  name: string;
  size: number;
  sha256?: string;
  url: string;
  proxyUrl: string;
}

function buildNormalizedReleaseAssets(
  rawAssets: unknown,
  tag: string,
  origin: string,
): Record<'macos' | 'windows' | 'android', NormalizedReleaseAsset | null> {
  const result: Record<'macos' | 'windows' | 'android', NormalizedReleaseAsset | null> = {
    macos: null,
    windows: null,
    android: null,
  };
  if (!Array.isArray(rawAssets) || !isSafeReleaseTag(tag)) return result;

  for (const item of rawAssets) {
    if (!item || typeof item !== 'object') continue;
    const obj = item as Record<string, unknown>;
    const name = typeof obj.name === 'string' ? obj.name.trim() : '';
    const size = typeof obj.size === 'number' && Number.isFinite(obj.size) ? Math.max(0, Math.trunc(obj.size)) : 0;
    const dlUrl = typeof obj.browser_download_url === 'string' ? obj.browser_download_url.trim() : '';
    if (!isSafeReleaseAssetName(name) || !dlUrl.startsWith(GITHUB_RELEASE_DOWNLOAD_PREFIX)) continue;

    let sha256: string | undefined;
    if (typeof obj.digest === 'string' && obj.digest.startsWith('sha256:')) {
      const candidate = obj.digest.slice('sha256:'.length).trim().toLowerCase();
      if (/^[0-9a-f]{64}$/.test(candidate)) sha256 = candidate;
    }

    const entry: NormalizedReleaseAsset = {
      name,
      size,
      ...(sha256 ? { sha256 } : {}),
      url: dlUrl,
      proxyUrl: `${origin}/api/v1/releases/download?tag=${encodeURIComponent(tag)}&asset=${encodeURIComponent(name)}`,
    };

    const lower = name.toLowerCase();
    if (lower.endsWith('.dmg')) {
      if (!result.macos || lower.includes('universal')) {
        result.macos = entry;
      }
    } else if ((lower.endsWith('.zip') && lower.includes('win')) || lower.endsWith('.exe')) {
      if (!result.windows || lower.endsWith('.zip')) {
        result.windows = entry;
      }
    } else if (lower.endsWith('.apk')) {
      if (!result.android || lower.includes('arm64')) {
        result.android = entry;
      }
    }
  }
  return result;
}

async function handleLatestReleaseRequest(request: Request, env: Env): Promise<Response> {
  const reqUrl = new URL(request.url);
  const origin = reqUrl.origin;
  const forceRefresh = reqUrl.searchParams.get('refresh') === '1';
  const cache = caches.default;
  const cacheKey = new Request(`${origin}/api/v1/releases/latest`, { method: 'GET' });

  if (!forceRefresh) {
    const cached = await cache.match(cacheKey);
    if (cached) return cached;
  }

  const ghHeaders: Record<string, string> = {
    Accept: 'application/vnd.github+json',
    'User-Agent': 'ZeroBound-Updater/0.1.0',
    'X-GitHub-Api-Version': '2022-11-28',
  };
  if (env.GITHUB_TOKEN && env.GITHUB_TOKEN.trim().length > 0) {
    ghHeaders.Authorization = `Bearer ${env.GITHUB_TOKEN.trim()}`;
  }

  let upstream: Response;
  try {
    upstream = await fetch(GITHUB_RELEASE_API_URL, {
      method: 'GET',
      headers: ghHeaders,
      cf: { cacheTtl: 60, cacheEverything: true } as RequestInitCfProperties,
    });
  } catch {
    return jsonResponse({ ok: false, error: 'release_fetch_failed', message: '暂时无法连接更新源，请稍后重试' }, 502);
  }

  if (upstream.status === 404) {
    return jsonResponse({
      ok: true,
      hasRelease: false,
      version: '0.1.0',
      tag: 'v0.1.0',
      name: 'ZeroBound V0.1.0',
      notes: '',
      publishedAt: '',
      htmlUrl: `https://github.com/${GITHUB_RELEASE_REPO}/releases`,
      assets: { macos: null, windows: null, android: null },
      checkedAtMs: Date.now(),
    });
  }

  if (!upstream.ok) {
    return jsonResponse(
      { ok: false, error: 'release_upstream_error', status: upstream.status, message: '更新元数据拉取失败' },
      502,
    );
  }

  const payload = (await upstream.json()) as Record<string, unknown>;
  const tag = typeof payload.tag_name === 'string' ? payload.tag_name.trim() : '';
  const version = tag.replace(/^v/i, '');
  const notes = typeof payload.body === 'string' ? payload.body.slice(0, 8192) : '';
  const name = typeof payload.name === 'string' && payload.name.trim() ? payload.name.trim() : `ZeroBound V${version}`;
  const publishedAt = typeof payload.published_at === 'string' ? payload.published_at : '';
  const htmlUrl =
    typeof payload.html_url === 'string' && payload.html_url.startsWith(`https://github.com/${GITHUB_RELEASE_REPO}/`)
      ? payload.html_url
      : `https://github.com/${GITHUB_RELEASE_REPO}/releases`;
  const assets = buildNormalizedReleaseAssets(payload.assets, tag, origin);

  const response = new Response(
    JSON.stringify({
      ok: true,
      hasRelease: Boolean(isSafeReleaseTag(tag)),
      version,
      tag,
      name,
      notes,
      publishedAt,
      htmlUrl,
      assets,
      checkedAtMs: Date.now(),
    }),
    {
      status: 200,
      headers: {
        'content-type': 'application/json; charset=utf-8',
        'cache-control': 'public, max-age=60',
        'access-control-allow-origin': '*',
        'access-control-allow-methods': 'GET, OPTIONS',
      },
    },
  );
  if (!forceRefresh) {
    await cache.put(cacheKey, response.clone());
  }
  return response;
}

async function handleReleaseDownloadProxy(request: Request): Promise<Response> {
  const url = new URL(request.url);
  const tag = (url.searchParams.get('tag') ?? '').trim();
  const asset = (url.searchParams.get('asset') ?? '').trim();
  if (!isSafeReleaseTag(tag) || !isSafeReleaseAssetName(asset)) {
    return jsonResponse({ ok: false, error: 'invalid_release_asset', message: '非法的升级包参数' }, 400);
  }

  const upstreamUrl = `${GITHUB_RELEASE_DOWNLOAD_PREFIX}${tag}/${asset}`;
  const reqHeaders: Record<string, string> = {
    'User-Agent': 'ZeroBound-Updater/0.1.0',
  };
  const rangeHeader = request.headers.get('range');
  if (rangeHeader && /^bytes=\d*-\d*$/.test(rangeHeader.trim())) {
    reqHeaders.Range = rangeHeader.trim();
  }

  let upstream: Response;
  try {
    upstream = await fetch(upstreamUrl, {
      method: request.method === 'HEAD' ? 'HEAD' : 'GET',
      headers: reqHeaders,
      redirect: 'follow',
    });
  } catch {
    return jsonResponse({ ok: false, error: 'download_fetch_failed', message: '升级包拉取失败' }, 502);
  }

  if (!upstream.ok && upstream.status !== 206) {
    return jsonResponse(
      { ok: false, error: 'asset_not_found', status: upstream.status, message: '未找到指定版本的升级包' },
      upstream.status === 404 ? 404 : 502,
    );
  }

  const outHeaders = new Headers();
  outHeaders.set('content-type', upstream.headers.get('content-type') || 'application/octet-stream');
  const contentLength = upstream.headers.get('content-length');
  if (contentLength) outHeaders.set('content-length', contentLength);
  const contentRange = upstream.headers.get('content-range');
  if (contentRange) outHeaders.set('content-range', contentRange);
  const acceptRanges = upstream.headers.get('accept-ranges');
  if (acceptRanges) outHeaders.set('accept-ranges', acceptRanges);
  outHeaders.set('content-disposition', `attachment; filename="${asset}"`);
  outHeaders.set('cache-control', 'public, max-age=300');
  outHeaders.set('x-content-type-options', 'nosniff');
  outHeaders.set('access-control-allow-origin', '*');

  return new Response(request.method === 'HEAD' ? null : upstream.body, {
    status: upstream.status,
    headers: outHeaders,
  });
}

// ---------------------------------------------------------------------------
// Worker Fetch Entrypoint -> routes to global SQLite Durable Object SignalHub
// ---------------------------------------------------------------------------

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (request.method === 'OPTIONS') {
      if (url.pathname.startsWith('/api/admin/')) {
        return new Response(null, { status: 403 });
      }
      return jsonResponse({ ok: true }, 204);
    }
    if ((url.pathname === '/admin' || url.pathname === '/admin/') && request.method === 'GET') {
      const cspNonce = randomHex(16);
      return new Response(renderAdminHtml(cspNonce), {
        status: 200,
        headers: {
          'content-type': 'text/html; charset=utf-8',
          'cache-control': 'no-store',
          'x-frame-options': 'DENY',
          'x-content-type-options': 'nosniff',
          'referrer-policy': 'no-referrer',
          'content-security-policy':
            `default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-${cspNonce}'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`,
        },
      });
    }
    if (url.pathname === '/api/v1/releases/latest' && request.method === 'GET') {
      return handleLatestReleaseRequest(request, env);
    }
    if (
      url.pathname === '/api/v1/releases/download' &&
      (request.method === 'GET' || request.method === 'HEAD')
    ) {
      return handleReleaseDownloadProxy(request);
    }
    if (url.pathname === '/api/health' || url.pathname === '/') {
      const stuns = (
        env.STUN_SERVERS ??
        'stun.hitv.com:3478,stun.chat.bilibili.com:3478,stun.douyucdn.cn:18000,stun.miwifi.com:3478,stun.cloudflare.com:3478'
      )
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      return jsonResponse({
        ok: true,
        service: 'zerobound-signal-cf',
        storage: 'durable-object-sqlite',
        r2: false,
        relayEnabled: false,
        emailVerificationEnabled: Boolean(env.RESEND_API_KEY && env.RESEND_API_KEY.trim().length > 0),
        adminEnabled: Boolean(env.ZB_ADMIN_PASSWORD && env.ZB_ADMIN_PASSWORD.trim().length > 0),
        stunServers: stuns,
        serverUnixMs: Date.now(),
      });
    }
    // Forward trusted Cloudflare edge GeoIP metadata via stripped internal headers so DO
    // receives accurate, unspoofable country/region/city/ISP even across WebSocket upgrades.
    const cf = (request as Request & { cf?: Record<string, unknown> }).cf;
    const fwdHeaders = new Headers(request.headers);
    for (const h of [
      'x-zb-cf-country',
      'x-zb-cf-region',
      'x-zb-cf-city',
      'x-zb-cf-isp',
      'x-zb-cf-colo',
    ]) {
      fwdHeaders.delete(h);
    }
    if (cf) {
      const country = sanitizeGeoText(cf.country);
      const region = sanitizeGeoText(cf.region);
      const city = sanitizeGeoText(cf.city);
      const isp = sanitizeGeoText(cf.asOrganization);
      const colo = sanitizeGeoText(cf.colo);
      if (country) fwdHeaders.set('x-zb-cf-country', encodeURIComponent(country));
      if (region) fwdHeaders.set('x-zb-cf-region', encodeURIComponent(region));
      if (city) fwdHeaders.set('x-zb-cf-city', encodeURIComponent(city));
      if (isp) fwdHeaders.set('x-zb-cf-isp', encodeURIComponent(isp));
      if (colo) fwdHeaders.set('x-zb-cf-colo', encodeURIComponent(colo));
    }
    const forwardedReq = new Request(request, { headers: fwdHeaders });

    // Single global Durable Object hub keeps same-account device presence & cross-account
    // 9-digit device code routing atomic without KV/R2/D1.
    const hubId = env.SIGNAL_HUB.idFromName('global-hub-v1');
    const stub = env.SIGNAL_HUB.get(hubId);
    return stub.fetch(forwardedReq);
  },
};

// ---------------------------------------------------------------------------
// Durable Object: SignalHub (SQLite-backed accounts & bindings + WS Hibernation)
// ---------------------------------------------------------------------------

export class SignalHub implements DurableObject {
  private readonly state: DurableObjectState;
  private readonly env: Env;
  private readonly sql: SqlStorage;
  private authSecretHex: string | null = null;
  private readonly inFlightOtpEmails = new Set<string>();

  constructor(state: DurableObjectState, env: Env) {
    this.state = state;
    this.env = env;
    this.sql = state.storage.sql;
    this.initSchema();
  }

  private initSchema(): void {
    this.sql.exec(`
      CREATE TABLE IF NOT EXISTS meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
      );
      CREATE TABLE IF NOT EXISTS accounts (
        account_id TEXT PRIMARY KEY,
        username TEXT UNIQUE NOT NULL,
        password_salt TEXT NOT NULL,
        password_hash TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS account_devices (
        account_id TEXT NOT NULL,
        device_id TEXT NOT NULL,
        device_code_9 INTEGER NOT NULL,
        hostname TEXT NOT NULL,
        os_tag TEXT NOT NULL,
        ed25519_pub_hex TEXT NOT NULL,
        lan_ips_json TEXT NOT NULL,
        last_seen_ms INTEGER NOT NULL,
        PRIMARY KEY (account_id, device_id)
      );
      CREATE TABLE IF NOT EXISTS relay_sessions (
        session_id INTEGER PRIMARY KEY,
        relay_token TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS pending_punches (
        session_id INTEGER PRIMARY KEY,
        target_device_id TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        created_at_ms INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS reg_rate_limits (
        ip_hash TEXT PRIMARY KEY,
        window_start_ms INTEGER NOT NULL,
        attempt_count INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS email_verifications (
        email TEXT PRIMARY KEY,
        code_hash TEXT NOT NULL,
        expires_at_ms INTEGER NOT NULL,
        last_sent_ms INTEGER NOT NULL,
        attempts INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS otp_rate_limits (
        ip_hash TEXT PRIMARY KEY,
        window_start_ms INTEGER NOT NULL,
        send_count INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS device_telemetry (
        device_id TEXT PRIMARY KEY,
        device_code_9 INTEGER NOT NULL,
        hostname TEXT NOT NULL,
        os_tag TEXT NOT NULL,
        account_id TEXT NOT NULL DEFAULT '',
        account_username TEXT NOT NULL DEFAULT '',
        nat_type TEXT NOT NULL DEFAULT '',
        country TEXT NOT NULL DEFAULT '',
        region TEXT NOT NULL DEFAULT '',
        city TEXT NOT NULL DEFAULT '',
        isp TEXT NOT NULL DEFAULT '',
        first_seen_ms INTEGER NOT NULL,
        last_seen_ms INTEGER NOT NULL
      );
      CREATE TABLE IF NOT EXISTS admin_login_limits (
        ip_hash TEXT PRIMARY KEY,
        window_start_ms INTEGER NOT NULL,
        fail_count INTEGER NOT NULL
      );
    `);

    // Non-destructive backward-compatible column upgrades on existing live DO tables
    this.ensureColumn('accounts', 'last_login_ms', 'INTEGER NOT NULL DEFAULT 0');
    this.ensureColumn('accounts', 'country', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('accounts', 'region', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('accounts', 'city', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('accounts', 'isp', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('account_devices', 'nat_type', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('account_devices', 'country', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('account_devices', 'region', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('account_devices', 'city', "TEXT NOT NULL DEFAULT ''");
    this.ensureColumn('account_devices', 'isp', "TEXT NOT NULL DEFAULT ''");
  }

  private ensureColumn(table: string, colName: string, colDef: string): void {
    const cols = this.sql
      .exec<{ name: string }>(`PRAGMA table_info(${table})`)
      .toArray()
      .map((r) => r.name);
    if (!cols.includes(colName)) {
      this.sql.exec(`ALTER TABLE ${table} ADD COLUMN ${colName} ${colDef}`);
    }
  }

  private getAuthSecretHex(): string {
    if (this.authSecretHex) return this.authSecretHex;
    if (this.env.ZB_AUTH_SECRET && this.env.ZB_AUTH_SECRET.length >= 32) {
      const raw = new TextEncoder().encode(this.env.ZB_AUTH_SECRET);
      this.authSecretHex = bytesToHex(raw.slice(0, 32));
      return this.authSecretHex;
    }
    const row = this.sql
      .exec<{ value: string }>(`SELECT value FROM meta WHERE key = 'auth_secret_hex' LIMIT 1`)
      .toArray()[0];
    if (row?.value) {
      this.authSecretHex = row.value;
      return row.value;
    }
    const generated = randomHex(32);
    this.sql.exec(
      `INSERT OR REPLACE INTO meta (key, value) VALUES ('auth_secret_hex', ?)`,
      generated,
    );
    this.authSecretHex = generated;
    return generated;
  }

  private getStunServers(): string[] {
    return (
      this.env.STUN_SERVERS ??
      'stun.hitv.com:3478,stun.chat.bilibili.com:3478,stun.douyucdn.cn:18000,stun.miwifi.com:3478,stun.cloudflare.com:3478'
    )
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
  }

  private extractBearer(request: Request): string | null {
    const auth = request.headers.get('authorization');
    if (auth && auth.toLowerCase().startsWith('bearer ')) {
      return auth.slice(7).trim();
    }
    const url = new URL(request.url);
    return url.searchParams.get('token');
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === '/api/auth/send-code' && request.method === 'POST') {
      return this.handleSendVerificationCode(request);
    }
    if (url.pathname === '/api/auth/register' && request.method === 'POST') {
      return this.handleRegister(request);
    }
    if (url.pathname === '/api/auth/login' && request.method === 'POST') {
      return this.handleLogin(request);
    }
    if (url.pathname === '/api/account/devices' && request.method === 'GET') {
      return this.handleListAccountDevices(request);
    }
    if (url.pathname === '/api/account/devices' && request.method === 'DELETE') {
      return this.handleUnbindDevice(request);
    }
    if (url.pathname === '/api/admin/login' && request.method === 'POST') {
      return this.handleAdminLogin(request);
    }
    if (url.pathname === '/api/admin/logout' && request.method === 'POST') {
      return this.handleAdminLogout(request);
    }
    if (url.pathname === '/api/admin/overview' && request.method === 'GET') {
      return this.handleAdminOverview(request);
    }
    if (url.pathname === '/api/admin/users' && request.method === 'DELETE') {
      return this.handleAdminDeleteUser(request);
    }
    if (url.pathname === '/api/admin/devices' && request.method === 'DELETE') {
      return this.handleAdminDeleteDevice(request);
    }
    if (url.pathname === '/ws') {
      return this.handleSignalWebSocket(request);
    }
    if (url.pathname === '/relay') {
      return this.handleRelayWebSocket(request);
    }
    return jsonResponse({ ok: false, error: 'not_found' }, 404);
  }

  // ---- Email Verification OTP (Resend API) & Account Registration/Login ----

  private async handleSendVerificationCode(request: Request): Promise<Response> {
    let body: Record<string, unknown>;
    try {
      body = (await request.json()) as Record<string, unknown>;
    } catch {
      return jsonResponse({ ok: false, error: 'invalid_json' }, 400);
    }
    const rawEmail = typeof body.email === 'string' && body.email.trim().length > 0
      ? body.email
      : (typeof body.username === 'string' ? body.username : '');
    const emailCheck = validateRegistrationEmail(rawEmail);
    if (!emailCheck.ok) {
      return jsonResponse({ ok: false, error: emailCheck.error, message: emailCheck.message }, 400);
    }
    const email = emailCheck.email;
    const resendKey = this.env.RESEND_API_KEY?.trim() ?? '';
    if (!resendKey) {
      return jsonResponse(
        {
          ok: false,
          error: 'email_service_unconfigured',
          message: '邮箱验证码服务尚未配置 Resend API Key，请先在服务端配置 RESEND_API_KEY 密钥',
        },
        503,
      );
    }

    // Compute per-IP hash BEFORE synchronous SQLite check+reservation so concurrent requests
    // cannot interleave across awaits and bypass either cooldown or hourly IP limits!
    const clientIp =
      request.headers.get('cf-connecting-ip')?.trim() ||
      request.headers.get('x-forwarded-for')?.split(',')[0]?.trim() ||
      'unknown';
    const ipHash = await hmacHex(this.getAuthSecretHex(), `otp-ip:${clientIp}`);
    const otp = generateSixDigitOtp();
    const codeHash = await hmacHex(this.getAuthSecretHex(), `otp:${email}:${otp}`);

    // Synchronous critical section (zero awaits): verify account/cooldown/IP quota & reserve slots
    const nowMs = Date.now();
    if (this.inFlightOtpEmails.has(email)) {
      return jsonResponse(
        {
          ok: false,
          error: 'cooldown',
          retryAfterSec: 60,
          message: '验证码正在发送中，请稍候再试',
        },
        429,
      );
    }

    const existingAccount = this.sql
      .exec<{ account_id: string }>(`SELECT account_id FROM accounts WHERE username = ? LIMIT 1`, email)
      .toArray()[0];
    if (existingAccount) {
      return jsonResponse({ ok: false, error: 'account_exists', message: '该邮箱已注册，请直接登录' }, 409);
    }

    const prevOtp = this.sql
      .exec<{ last_sent_ms: number }>(`SELECT last_sent_ms FROM email_verifications WHERE email = ? LIMIT 1`, email)
      .toArray()[0];
    if (prevOtp && nowMs - prevOtp.last_sent_ms < OTP_RESEND_COOLDOWN_MS) {
      const retryAfterSec = Math.max(1, Math.ceil((OTP_RESEND_COOLDOWN_MS - (nowMs - prevOtp.last_sent_ms)) / 1000));
      return jsonResponse(
        {
          ok: false,
          error: 'cooldown',
          retryAfterSec,
          message: `发送过于频繁，请 ${retryAfterSec} 秒后再重新获取验证码`,
        },
        429,
      );
    }

    const ipRl = this.sql
      .exec<{ window_start_ms: number; send_count: number }>(
        `SELECT window_start_ms, send_count FROM otp_rate_limits WHERE ip_hash = ? LIMIT 1`,
        ipHash,
      )
      .toArray()[0];
    if (
      ipRl &&
      nowMs - ipRl.window_start_ms < REG_RATE_LIMIT_WINDOW_MS &&
      ipRl.send_count >= OTP_IP_RATE_LIMIT_MAX
    ) {
      return jsonResponse(
        { ok: false, error: 'rate_limited', message: '当前网络获取验证码过于频繁，请 1 小时后再试' },
        429,
      );
    }

    // Reserve per-IP rate-limit slot & in-flight email guard synchronously BEFORE calling Resend
    this.inFlightOtpEmails.add(email);
    const nextWindowStart =
      ipRl && nowMs - ipRl.window_start_ms < REG_RATE_LIMIT_WINDOW_MS ? ipRl.window_start_ms : nowMs;
    const nextSendCount =
      ipRl && nowMs - ipRl.window_start_ms < REG_RATE_LIMIT_WINDOW_MS ? ipRl.send_count + 1 : 1;
    this.sql.exec(
      `INSERT OR REPLACE INTO otp_rate_limits (ip_hash, window_start_ms, send_count) VALUES (?, ?, ?)`,
      ipHash,
      nextWindowStart,
      nextSendCount,
    );

    const fromAddr = this.env.EMAIL_FROM?.trim() || DEFAULT_EMAIL_FROM;
    const htmlBody = [
      '<div style="font-family:-apple-system,BlinkMacSystemFont,Segoe UI,Roboto,sans-serif;max-width:480px;margin:0 auto;padding:24px;color:#0f172a;">',
      '<h2 style="margin:0 0 12px;font-size:18px;color:#0f172a;">ZeroBound 邮箱注册验证码</h2>',
      '<p style="margin:0 0 16px;font-size:14px;color:#475569;line-height:1.6;">您正在注册 ZeroBound 跨网远控账号，请在 10 分钟内输入以下 6 位数字验证码：</p>',
      `<div style="font-size:28px;font-weight:700;letter-spacing:8px;padding:14px 20px;background:#f1f5f9;border-radius:10px;text-align:center;color:#1677ff;">${otp}</div>`,
      '<p style="margin:16px 0 0;font-size:12px;color:#64748b;line-height:1.5;">如非本人操作，请忽略此邮件，请勿向他人泄露验证码。</p>',
      '</div>',
    ].join('');
    const textBody = `ZeroBound 邮箱注册验证码：${otp}\n\n验证码 10 分钟内有效。如非本人操作，请忽略此邮件。`;

    try {
      let resendResp: Response;
      try {
        resendResp = await fetch('https://api.resend.com/emails', {
          method: 'POST',
          headers: {
            authorization: `Bearer ${resendKey}`,
            'content-type': 'application/json',
          },
          body: JSON.stringify({
            from: fromAddr,
            to: [email],
            subject: 'ZeroBound 注册验证码',
            html: htmlBody,
            text: textBody,
          }),
        });
      } catch {
        this.sql.exec(
          `UPDATE otp_rate_limits SET send_count = CASE WHEN send_count > 0 THEN send_count - 1 ELSE 0 END WHERE ip_hash = ?`,
          ipHash,
        );
        return jsonResponse(
          { ok: false, error: 'email_delivery_failed', message: '连接邮件服务失败，请稍后重试' },
          502,
        );
      }

      if (!resendResp.ok) {
        this.sql.exec(
          `UPDATE otp_rate_limits SET send_count = CASE WHEN send_count > 0 THEN send_count - 1 ELSE 0 END WHERE ip_hash = ?`,
          ipHash,
        );
        let providerHint = '';
        try {
          const errJson = (await resendResp.json()) as Record<string, unknown>;
          if (typeof errJson.message === 'string' && errJson.message.length <= 160) {
            providerHint = errJson.message;
          }
        } catch {
          // Ignore body parse errors
        }
        const msg = resendResp.status === 403
          ? '发信域名尚未在 Resend 完成验证（请检查发信域名 DNS 记录）'
          : (providerHint ? `验证码发送失败：${providerHint}` : '验证码邮件发送失败，请稍后重试');
        return jsonResponse({ ok: false, error: 'email_delivery_failed', message: msg }, 502);
      }

      const sentAtMs = Date.now();
      this.sql.exec(
        `INSERT OR REPLACE INTO email_verifications (email, code_hash, expires_at_ms, last_sent_ms, attempts) VALUES (?, ?, ?, ?, 0)`,
        email,
        codeHash,
        sentAtMs + OTP_TTL_MS,
        sentAtMs,
      );
      this.sql.exec(`DELETE FROM email_verifications WHERE expires_at_ms < ?`, sentAtMs - OTP_TTL_MS);
      this.sql.exec(`DELETE FROM otp_rate_limits WHERE window_start_ms < ?`, sentAtMs - REG_RATE_LIMIT_WINDOW_MS * 2);

      return jsonResponse({
        ok: true,
        expiresInSec: Math.trunc(OTP_TTL_MS / 1000),
        cooldownSec: Math.trunc(OTP_RESEND_COOLDOWN_MS / 1000),
      });
    } finally {
      this.inFlightOtpEmails.delete(email);
    }
  }

  private async handleRegister(request: Request): Promise<Response> {
    let body: Record<string, unknown>;
    try {
      body = (await request.json()) as Record<string, unknown>;
    } catch {
      return jsonResponse({ ok: false, error: 'invalid_json' }, 400);
    }
    const rawUser = typeof body.email === 'string' && body.email.trim().length > 0
      ? body.email
      : (typeof body.username === 'string' ? body.username : '');
    const emailCheck = validateRegistrationEmail(rawUser);
    if (!emailCheck.ok) {
      return jsonResponse({ ok: false, error: emailCheck.error, message: emailCheck.message }, 400);
    }
    const username = emailCheck.email;
    const password = typeof body.password === 'string' ? body.password : '';
    if (password.length < 6 || password.length > MAX_PASSWORD_LEN) {
      return jsonResponse({ ok: false, error: 'invalid_password', message: '密码长度需在 6-128 位之间' }, 400);
    }
    const rawCode = typeof body.code === 'string'
      ? body.code.trim()
      : (typeof body.verificationCode === 'string' ? body.verificationCode.trim() : '');
    if (!isValidSixDigitOtp(rawCode)) {
      return jsonResponse(
        { ok: false, error: 'invalid_verification_code', message: '请输入 6 位邮箱验证码' },
        400,
      );
    }

    // Precompute all async WebCrypto digests BEFORE entering the synchronous SQLite verification
    // & consumption turn so concurrent requests CANNOT race attempts/consumption!
    const clientIp =
      request.headers.get('cf-connecting-ip')?.trim() ||
      request.headers.get('x-forwarded-for')?.split(',')[0]?.trim() ||
      'unknown';
    const ipHash = await hmacHex(this.getAuthSecretHex(), `reg-ip:${clientIp}`);
    const expectedCodeHash = await hmacHex(this.getAuthSecretHex(), `otp:${username}:${rawCode}`);

    // Synchronous atomic verification & OTP consumption (zero awaits in between!)
    const nowMs = Date.now();
    const rlRow = this.sql
      .exec<{ window_start_ms: number; attempt_count: number }>(
        `SELECT window_start_ms, attempt_count FROM reg_rate_limits WHERE ip_hash = ? LIMIT 1`,
        ipHash,
      )
      .toArray()[0];
    if (
      rlRow &&
      nowMs - rlRow.window_start_ms < REG_RATE_LIMIT_WINDOW_MS &&
      rlRow.attempt_count >= REG_RATE_LIMIT_MAX_PER_WINDOW
    ) {
      return jsonResponse(
        { ok: false, error: 'rate_limited', message: '当前网络注册过于频繁，请 1 小时后再试' },
        429,
      );
    }

    const existing = this.sql
      .exec<{ account_id: string }>(`SELECT account_id FROM accounts WHERE username = ? LIMIT 1`, username)
      .toArray()[0];
    if (existing) {
      return jsonResponse({ ok: false, error: 'account_exists', message: '该邮箱已注册，请直接登录' }, 409);
    }

    const otpRow = this.sql
      .exec<{ code_hash: string; expires_at_ms: number; attempts: number }>(
        `SELECT code_hash, expires_at_ms, attempts FROM email_verifications WHERE email = ? LIMIT 1`,
        username,
      )
      .toArray()[0];
    if (!otpRow || nowMs > otpRow.expires_at_ms) {
      return jsonResponse(
        {
          ok: false,
          error: 'verification_code_expired',
          message: '邮箱验证码已过期或尚未获取，请点击「获取验证码」',
        },
        400,
      );
    }
    if (otpRow.attempts >= OTP_MAX_WRONG_ATTEMPTS || otpRow.code_hash.length === 0) {
      return jsonResponse(
        {
          ok: false,
          error: 'verification_code_locked',
          message: '验证码错误次数过多，请等待冷却后重新获取验证码',
        },
        429,
      );
    }
    if (!constantTimeEqual(hexToBytes(expectedCodeHash), hexToBytes(otpRow.code_hash))) {
      const nextAttempts = otpRow.attempts + 1;
      if (nextAttempts >= OTP_MAX_WRONG_ATTEMPTS) {
        // Keep row (with last_sent_ms intact) while wiping code_hash so 60s resend cooldown cannot be bypassed!
        this.sql.exec(
          `UPDATE email_verifications SET attempts = ?, code_hash = '' WHERE email = ?`,
          nextAttempts,
          username,
        );
        return jsonResponse(
          {
            ok: false,
            error: 'verification_code_locked',
            message: '验证码错误次数过多，请等待冷却后重新获取验证码',
          },
          429,
        );
      }
      this.sql.exec(
        `UPDATE email_verifications SET attempts = ? WHERE email = ?`,
        nextAttempts,
        username,
      );
      return jsonResponse(
        { ok: false, error: 'verification_code_mismatch', message: '邮箱验证码错误，请核对后重试' },
        400,
      );
    }
    // Consume OTP atomically (preserving no active code) BEFORE async PBKDF2 hashing
    this.sql.exec(`DELETE FROM email_verifications WHERE email = ?`, username);

    const accountId = `acc_${randomHex(12)}`;
    const { saltHex, hashHex } = await hashPasswordPbkdf2(password);
    const createdAtMs = Date.now();
    const geo = extractGeoFromRequestHeaders(request);
    try {
      this.sql.exec(
        `INSERT INTO accounts (account_id, username, password_salt, password_hash, created_at_ms, last_login_ms, country, region, city, isp)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        accountId,
        username,
        saltHex,
        hashHex,
        createdAtMs,
        createdAtMs,
        geo.country,
        geo.region,
        geo.city,
        geo.isp,
      );
    } catch {
      return jsonResponse({ ok: false, error: 'account_exists', message: '该邮箱已注册，请直接登录' }, 409);
    }
    this.sql.exec(
      `INSERT INTO reg_rate_limits (ip_hash, window_start_ms, attempt_count) VALUES (?, ?, 1)
       ON CONFLICT(ip_hash) DO UPDATE SET
         attempt_count = CASE WHEN ? - window_start_ms < ? THEN attempt_count + 1 ELSE 1 END,
         window_start_ms = CASE WHEN ? - window_start_ms < ? THEN window_start_ms ELSE ? END`,
      ipHash,
      createdAtMs,
      createdAtMs,
      REG_RATE_LIMIT_WINDOW_MS,
      createdAtMs,
      REG_RATE_LIMIT_WINDOW_MS,
      createdAtMs,
    );
    this.sql.exec(
      `DELETE FROM reg_rate_limits WHERE window_start_ms < ?`,
      createdAtMs - REG_RATE_LIMIT_WINDOW_MS * 2,
    );

    const token = await signAuthToken(
      { sub: accountId, usr: username, exp: createdAtMs + TOKEN_TTL_MS },
      this.getAuthSecretHex(),
    );
    return jsonResponse({
      ok: true,
      accountId,
      username,
      token,
      expiresAtMs: createdAtMs + TOKEN_TTL_MS,
      stunServers: this.getStunServers(),
    });
  }

  private async handleLogin(request: Request): Promise<Response> {
    let body: Record<string, unknown>;
    try {
      body = (await request.json()) as Record<string, unknown>;
    } catch {
      return jsonResponse({ ok: false, error: 'invalid_json' }, 400);
    }
    const username = typeof body.username === 'string' ? normalizeUsername(body.username) : null;
    const password = typeof body.password === 'string' ? body.password : '';
    if (!username || password.length === 0) {
      return jsonResponse({ ok: false, error: 'invalid_credentials', message: '请输入正确的账号和密码' }, 400);
    }
    const row = this.sql
      .exec<{ account_id: string; password_salt: string; password_hash: string }>(
        `SELECT account_id, password_salt, password_hash FROM accounts WHERE username = ? LIMIT 1`,
        username,
      )
      .toArray()[0];
    if (!row) {
      return jsonResponse({ ok: false, error: 'invalid_credentials', message: '账号不存在或密码错误' }, 401);
    }
    const ok = await verifyPasswordPbkdf2(password, row.password_salt, row.password_hash);
    if (!ok) {
      return jsonResponse({ ok: false, error: 'invalid_credentials', message: '账号不存在或密码错误' }, 401);
    }
    const nowMs = Date.now();
    const geo = extractGeoFromRequestHeaders(request);
    this.sql.exec(
      `UPDATE accounts SET
         last_login_ms = ?,
         country = CASE WHEN ? != '' THEN ? ELSE country END,
         region = CASE WHEN ? != '' THEN ? ELSE region END,
         city = CASE WHEN ? != '' THEN ? ELSE city END,
         isp = CASE WHEN ? != '' THEN ? ELSE isp END
       WHERE account_id = ?`,
      nowMs,
      geo.country,
      geo.country,
      geo.region,
      geo.region,
      geo.city,
      geo.city,
      geo.isp,
      geo.isp,
      row.account_id,
    );
    const token = await signAuthToken(
      { sub: row.account_id, usr: username, exp: nowMs + TOKEN_TTL_MS },
      this.getAuthSecretHex(),
    );
    return jsonResponse({
      ok: true,
      accountId: row.account_id,
      username,
      token,
      expiresAtMs: nowMs + TOKEN_TTL_MS,
      stunServers: this.getStunServers(),
    });
  }

  private async handleListAccountDevices(request: Request): Promise<Response> {
    const token = this.extractBearer(request);
    if (!token) return jsonResponse({ ok: false, error: 'unauthorized' }, 401);
    const claims = await verifyAuthToken(token, this.getAuthSecretHex());
    if (!claims) return jsonResponse({ ok: false, error: 'unauthorized' }, 401);
    const geo = extractGeoFromRequestHeaders(request);
    if (geo.country || geo.region || geo.city || geo.isp) {
      this.sql.exec(
        `UPDATE accounts SET
           country = CASE WHEN ? != '' THEN ? ELSE country END,
           region = CASE WHEN ? != '' THEN ? ELSE region END,
           city = CASE WHEN ? != '' THEN ? ELSE city END,
           isp = CASE WHEN ? != '' THEN ? ELSE isp END
         WHERE account_id = ?`,
        geo.country,
        geo.country,
        geo.region,
        geo.region,
        geo.city,
        geo.city,
        geo.isp,
        geo.isp,
        claims.sub,
      );
    }
    return jsonResponse({
      ok: true,
      accountId: claims.sub,
      username: claims.usr,
      devices: this.buildAccountDeviceList(claims.sub),
    });
  }

  private async handleUnbindDevice(request: Request): Promise<Response> {
    const token = this.extractBearer(request);
    if (!token) return jsonResponse({ ok: false, error: 'unauthorized' }, 401);
    const claims = await verifyAuthToken(token, this.getAuthSecretHex());
    if (!claims) return jsonResponse({ ok: false, error: 'unauthorized' }, 401);
    const url = new URL(request.url);
    const deviceId = url.searchParams.get('deviceId')?.trim() ?? '';
    if (!deviceId) return jsonResponse({ ok: false, error: 'missing_device_id' }, 400);
    this.sql.exec(
      `DELETE FROM account_devices WHERE account_id = ? AND device_id = ?`,
      claims.sub,
      deviceId,
    );
    this.broadcastAccountDevices(claims.sub);
    return jsonResponse({ ok: true });
  }

  // ---- Admin Management Portal APIs (Constant-Time Auth + HttpOnly Cookie + CSRF) ----

  private async getAdminSigningKeyHex(adminPass: string): Promise<string> {
    // Bind admin session signatures to current ZB_ADMIN_PASSWORD so rotating the password
    // immediately invalidates all previously issued admin cookies.
    return hmacHex(this.getAuthSecretHex(), `admin-key:${adminPass}`);
  }

  private async isAdminAuthenticated(request: Request): Promise<boolean> {
    const adminPass = this.env.ZB_ADMIN_PASSWORD?.trim() ?? '';
    if (!adminPass) return false;
    const cookieToken = parseCookieValue(request.headers.get('cookie'), ADMIN_COOKIE_NAME);
    // Strictly read Authorization header only (NEVER accept admin tokens in URL query strings).
    const authHeader = request.headers.get('authorization');
    const bearerToken =
      authHeader && authHeader.toLowerCase().startsWith('bearer ')
        ? authHeader.slice(7).trim()
        : null;
    const candidate = cookieToken || bearerToken;
    if (!candidate) return false;
    const adminKeyHex = await this.getAdminSigningKeyHex(adminPass);
    return verifyAdminToken(candidate, adminKeyHex);
  }

  private async handleAdminLogin(request: Request): Promise<Response> {
    const adminPass = this.env.ZB_ADMIN_PASSWORD?.trim() ?? '';
    if (!adminPass) {
      return adminJsonResponse(
        {
          ok: false,
          error: 'admin_unconfigured',
          message: '后台管理员密码尚未配置，请先在 Cloudflare Worker 设置 ZB_ADMIN_PASSWORD 密钥',
        },
        503,
      );
    }
    let body: Record<string, unknown>;
    try {
      body = (await request.json()) as Record<string, unknown>;
    } catch {
      return adminJsonResponse({ ok: false, error: 'invalid_json' }, 400);
    }
    const submitted = typeof body.password === 'string' ? body.password : '';
    if (submitted.length === 0 || submitted.length > 256) {
      return adminJsonResponse({ ok: false, error: 'invalid_admin_password', message: '请输入管理员密码' }, 400);
    }

    const clientIp =
      request.headers.get('cf-connecting-ip')?.trim() ||
      request.headers.get('x-forwarded-for')?.split(',')[0]?.trim() ||
      'unknown';
    const secret = this.getAuthSecretHex();
    const ipHash = await hmacHex(secret, `admin-ip:${clientIp}`);
    const expectedHash = await hmacHex(secret, `admin-pw:${adminPass}`);
    const actualHash = await hmacHex(secret, `admin-pw:${submitted}`);

    // Synchronous critical section (zero awaits): verify rate limit + constant-time password match
    const nowMs = Date.now();
    const rl = this.sql
      .exec<{ window_start_ms: number; fail_count: number }>(
        `SELECT window_start_ms, fail_count FROM admin_login_limits WHERE ip_hash = ? LIMIT 1`,
        ipHash,
      )
      .toArray()[0];
    if (rl && nowMs - rl.window_start_ms < ADMIN_LOGIN_WINDOW_MS && rl.fail_count >= ADMIN_LOGIN_MAX_FAILS) {
      return adminJsonResponse(
        { ok: false, error: 'rate_limited', message: '密码错误次数过多，请 15 分钟后再试' },
        429,
      );
    }

    if (!constantTimeEqual(hexToBytes(expectedHash), hexToBytes(actualHash))) {
      this.sql.exec(
        `INSERT INTO admin_login_limits (ip_hash, window_start_ms, fail_count) VALUES (?, ?, 1)
         ON CONFLICT(ip_hash) DO UPDATE SET
           fail_count = CASE WHEN ? - window_start_ms < ? THEN fail_count + 1 ELSE 1 END,
           window_start_ms = CASE WHEN ? - window_start_ms < ? THEN window_start_ms ELSE ? END`,
        ipHash,
        nowMs,
        nowMs,
        ADMIN_LOGIN_WINDOW_MS,
        nowMs,
        ADMIN_LOGIN_WINDOW_MS,
        nowMs,
      );
      return adminJsonResponse({ ok: false, error: 'invalid_admin_password', message: '管理员密码错误' }, 401);
    }

    this.sql.exec(`DELETE FROM admin_login_limits WHERE ip_hash = ?`, ipHash);
    this.sql.exec(`DELETE FROM admin_login_limits WHERE window_start_ms < ?`, nowMs - ADMIN_LOGIN_WINDOW_MS * 2);

    const expMs = nowMs + ADMIN_TOKEN_TTL_MS;
    const adminKeyHex = await this.getAdminSigningKeyHex(adminPass);
    const token = await signAdminToken(expMs, adminKeyHex);
    const cookie = `${ADMIN_COOKIE_NAME}=${token}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=${Math.trunc(ADMIN_TOKEN_TTL_MS / 1000)}`;
    return adminJsonResponse({ ok: true, expiresAtMs: expMs }, 200, { 'set-cookie': cookie });
  }

  private handleAdminLogout(request: Request): Response {
    if (!verifyAdminCsrf(request)) {
      return adminJsonResponse({ ok: false, error: 'csrf_rejected', message: '非法跨站请求' }, 403);
    }
    return adminJsonResponse({ ok: true }, 200, {
      'set-cookie': `${ADMIN_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0`,
    });
  }

  private async handleAdminOverview(request: Request): Promise<Response> {
    const adminPass = this.env.ZB_ADMIN_PASSWORD?.trim() ?? '';
    if (!adminPass) {
      return adminJsonResponse(
        { ok: false, error: 'admin_unconfigured', message: '后台管理员密码尚未配置' },
        503,
      );
    }
    if (!(await this.isAdminAuthenticated(request))) {
      return adminJsonResponse({ ok: false, error: 'unauthorized', message: '未登录或会话已过期' }, 401);
    }

    const nowMs = Date.now();
    const onlineSockets = this.getOnlineDeviceSockets();
    const liveByDeviceId = new Map<string, DeviceSessionMeta>();
    for (const { ws, meta } of onlineSockets) {
      liveByDeviceId.set(meta.deviceId, meta);
      // Pre-upgrade hibernated WebSockets opened before GeoIP header injection lack `meta.geo`
      // altogether (`undefined`). Trigger a single graceful 1012 Service Restart so clients
      // auto-reconnect (~2s) through Cloudflare Edge and populate GeoIP. New sockets always
      // carry an object `meta.geo` (even if empty), so this never loops.
      if (meta.geo === undefined) {
        try {
          ws.close(1012, 'geo_refresh');
        } catch {
          // Ignore already closing socket
        }
      }
    }

    const accountRows = this.sql
      .exec<{
        account_id: string;
        username: string;
        created_at_ms: number;
        last_login_ms: number;
        country: string;
        region: string;
        city: string;
        isp: string;
      }>(
        `SELECT account_id, username, created_at_ms, last_login_ms, country, region, city, isp
         FROM accounts ORDER BY created_at_ms DESC LIMIT 500`,
      )
      .toArray();

    const totalUsersRow = this.sql
      .exec<{ cnt: number }>(`SELECT COUNT(*) AS cnt FROM accounts`)
      .toArray()[0];
    const new24hRow = this.sql
      .exec<{ cnt: number }>(`SELECT COUNT(*) AS cnt FROM accounts WHERE created_at_ms >= ?`, nowMs - 24 * 3600 * 1000)
      .toArray()[0];
    const new7dRow = this.sql
      .exec<{ cnt: number }>(`SELECT COUNT(*) AS cnt FROM accounts WHERE created_at_ms >= ?`, nowMs - 7 * 24 * 3600 * 1000)
      .toArray()[0];

    const acctDevRows = this.sql
      .exec<{
        account_id: string;
        device_id: string;
        device_code_9: number;
        hostname: string;
        os_tag: string;
        lan_ips_json: string;
        last_seen_ms: number;
        nat_type: string;
        country: string;
        region: string;
        city: string;
        isp: string;
      }>(
        `SELECT account_id, device_id, device_code_9, hostname, os_tag, lan_ips_json, last_seen_ms,
                nat_type, country, region, city, isp
         FROM account_devices ORDER BY last_seen_ms DESC LIMIT 1000`,
      )
      .toArray();

    const telemetryRows = this.sql
      .exec<{
        device_id: string;
        device_code_9: number;
        hostname: string;
        os_tag: string;
        account_id: string;
        account_username: string;
        nat_type: string;
        country: string;
        region: string;
        city: string;
        isp: string;
        first_seen_ms: number;
        last_seen_ms: number;
      }>(
        `SELECT device_id, device_code_9, hostname, os_tag, account_id, account_username,
                nat_type, country, region, city, isp, first_seen_ms, last_seen_ms
         FROM device_telemetry ORDER BY last_seen_ms DESC LIMIT 1000`,
      )
      .toArray();

    interface AdminDeviceView {
      deviceId: string;
      deviceCode9: number;
      hostname: string;
      osTag: string;
      accountId: string;
      accountUsername: string;
      natType: string;
      country: string;
      region: string;
      city: string;
      isp: string;
      online: boolean;
      lastSeenMs: number;
    }

    const usernameByAccountId = new Map<string, string>();
    for (const a of accountRows) usernameByAccountId.set(a.account_id, a.username);

    const allDevicesMap = new Map<string, AdminDeviceView>();
    for (const t of telemetryRows) {
      allDevicesMap.set(t.device_id, {
        deviceId: t.device_id,
        deviceCode9: t.device_code_9,
        hostname: t.hostname,
        osTag: t.os_tag,
        accountId: t.account_id,
        accountUsername: t.account_username || usernameByAccountId.get(t.account_id) || '',
        natType: t.nat_type || 'unknown',
        country: t.country,
        region: t.region,
        city: t.city,
        isp: t.isp,
        online: false,
        lastSeenMs: t.last_seen_ms,
      });
    }

    const devicesByAccount = new Map<string, AdminDeviceView[]>();
    for (const d of acctDevRows) {
      const live = liveByDeviceId.get(d.device_id);
      const existing = allDevicesMap.get(d.device_id);
      const view: AdminDeviceView = {
        deviceId: d.device_id,
        deviceCode9: live?.deviceCode9 ?? d.device_code_9,
        hostname: live?.hostname ?? d.hostname,
        osTag: live?.osTag ?? d.os_tag,
        accountId: d.account_id,
        accountUsername: live?.accountUsername ?? usernameByAccountId.get(d.account_id) ?? existing?.accountUsername ?? '',
        natType: live?.natType || d.nat_type || existing?.natType || 'unknown',
        country: live?.geo?.country || d.country || existing?.country || '',
        region: live?.geo?.region || d.region || existing?.region || '',
        city: live?.geo?.city || d.city || existing?.city || '',
        isp: live?.geo?.isp || d.isp || existing?.isp || '',
        online: Boolean(live),
        lastSeenMs: Math.max(live?.lastHeartbeatMs ?? 0, d.last_seen_ms, existing?.lastSeenMs ?? 0),
      };
      allDevicesMap.set(d.device_id, view);
      const list = devicesByAccount.get(d.account_id) ?? [];
      list.push(view);
      devicesByAccount.set(d.account_id, list);
    }

    // Merge live online sockets (captures guest devices & live updates even before DB flush)
    for (const [deviceId, live] of liveByDeviceId.entries()) {
      const existing = allDevicesMap.get(deviceId);
      const merged: AdminDeviceView = {
        deviceId,
        deviceCode9: live.deviceCode9,
        hostname: live.hostname,
        osTag: live.osTag,
        accountId: live.accountId ?? existing?.accountId ?? '',
        accountUsername:
          live.accountUsername ??
          (live.accountId ? usernameByAccountId.get(live.accountId) : undefined) ??
          existing?.accountUsername ??
          '',
        natType: live.natType || existing?.natType || 'unknown',
        country: live.geo?.country || existing?.country || '',
        region: live.geo?.region || existing?.region || '',
        city: live.geo?.city || existing?.city || '',
        isp: live.geo?.isp || existing?.isp || '',
        online: true,
        lastSeenMs: live.lastHeartbeatMs,
      };
      allDevicesMap.set(deviceId, merged);
    }

    const users = accountRows.map((a) => {
      const devs = (devicesByAccount.get(a.account_id) ?? []).sort((x, y) =>
        x.online !== y.online ? (x.online ? -1 : 1) : y.lastSeenMs - x.lastSeenMs,
      );
      const onlineDeviceCount = devs.filter((d) => d.online).length;
      const latestDev = devs[0];
      const geoDev = devs.find((d) => d.country || d.region || d.city || d.isp);
      const lastActiveMs = Math.max(a.last_login_ms, a.created_at_ms, latestDev?.lastSeenMs ?? 0);
      return {
        accountId: a.account_id,
        username: a.username,
        createdAtMs: a.created_at_ms,
        lastLoginMs: a.last_login_ms,
        lastActiveMs,
        online: onlineDeviceCount > 0,
        country: geoDev?.country || a.country,
        region: geoDev?.region || a.region,
        city: geoDev?.city || a.city,
        isp: geoDev?.isp || a.isp,
        deviceCount: devs.length,
        onlineDeviceCount,
        devices: devs,
      };
    });
    users.sort((a, b) => (a.online !== b.online ? (a.online ? -1 : 1) : b.lastActiveMs - a.lastActiveMs));

    const allDevices = Array.from(allDevicesMap.values())
      .sort((a, b) => (a.online !== b.online ? (a.online ? -1 : 1) : b.lastSeenMs - a.lastSeenMs))
      .slice(0, 500);

    // Aggregate Geo, OS, and NAT distributions
    const geoMap = new Map<
      string,
      { country: string; region: string; city: string; users: Set<string>; deviceCount: number; onlineDeviceCount: number }
    >();
    const osStats: Record<string, number> = {};
    const natStats: Record<string, number> = {};

    for (const d of allDevices) {
      const osNorm = /mac|darwin/i.test(d.osTag)
        ? 'macOS'
        : /win/i.test(d.osTag)
          ? 'Windows'
          : /android|harmony/i.test(d.osTag)
            ? 'Android'
            : /ios|iphone|ipad/i.test(d.osTag)
              ? 'iOS'
              : /linux/i.test(d.osTag)
                ? 'Linux'
                : d.osTag && d.osTag !== 'Desktop'
                  ? d.osTag
                  : 'Unknown';
      osStats[osNorm] = (osStats[osNorm] ?? 0) + 1;
      const natKey = d.natType || 'unknown';
      natStats[natKey] = (natStats[natKey] ?? 0) + 1;

      if (d.country || d.region || d.city) {
        const key = `${d.country}|${d.region}|${d.city}`;
        let g = geoMap.get(key);
        if (!g) {
          g = { country: d.country, region: d.region, city: d.city, users: new Set(), deviceCount: 0, onlineDeviceCount: 0 };
          geoMap.set(key, g);
        }
        g.deviceCount += 1;
        if (d.online) g.onlineDeviceCount += 1;
        if (d.accountId) g.users.add(d.accountId);
      }
    }
    for (const u of users) {
      if (u.country || u.region || u.city) {
        const key = `${u.country}|${u.region}|${u.city}`;
        let g = geoMap.get(key);
        if (!g) {
          g = { country: u.country, region: u.region, city: u.city, users: new Set(), deviceCount: 0, onlineDeviceCount: 0 };
          geoMap.set(key, g);
        }
        g.users.add(u.accountId);
      }
    }

    const geoStats = Array.from(geoMap.values())
      .map((g) => ({
        country: g.country,
        region: g.region,
        city: g.city,
        userCount: g.users.size,
        deviceCount: g.deviceCount,
        onlineDeviceCount: g.onlineDeviceCount,
      }))
      .sort((a, b) => b.deviceCount - a.deviceCount || b.userCount - a.userCount);

    const onlineUsers = users.filter((u) => u.online).length;
    const onlineDevices = allDevices.filter((d) => d.online).length;
    const guestOnlineDevices = allDevices.filter((d) => d.online && !d.accountId).length;

    return adminJsonResponse({
      ok: true,
      serverUnixMs: nowMs,
      summary: {
        totalUsers: totalUsersRow?.cnt ?? users.length,
        newUsers24h: new24hRow?.cnt ?? 0,
        newUsers7d: new7dRow?.cnt ?? 0,
        onlineUsers,
        totalDevices: allDevicesMap.size,
        onlineDevices,
        guestOnlineDevices,
      },
      users,
      devices: allDevices,
      geoStats,
      osStats,
      natStats,
    });
  }

  private async handleAdminDeleteUser(request: Request): Promise<Response> {
    if (!(this.env.ZB_ADMIN_PASSWORD?.trim())) {
      return adminJsonResponse({ ok: false, error: 'admin_unconfigured', message: '后台管理员密码尚未配置' }, 503);
    }
    if (!verifyAdminCsrf(request)) {
      return adminJsonResponse({ ok: false, error: 'csrf_rejected', message: '非法跨站请求' }, 403);
    }
    if (!(await this.isAdminAuthenticated(request))) {
      return adminJsonResponse({ ok: false, error: 'unauthorized' }, 401);
    }
    const url = new URL(request.url);
    const accountId = url.searchParams.get('accountId')?.trim() ?? '';
    if (!accountId) return adminJsonResponse({ ok: false, error: 'missing_account_id' }, 400);
    this.sql.exec(`DELETE FROM account_devices WHERE account_id = ?`, accountId);
    this.sql.exec(`DELETE FROM accounts WHERE account_id = ?`, accountId);
    this.sql.exec(
      `UPDATE device_telemetry SET account_id = '', account_username = '' WHERE account_id = ?`,
      accountId,
    );
    for (const { ws, meta } of this.getOnlineDeviceSockets()) {
      if (meta.accountId === accountId) {
        try {
          ws.close(1000, 'account_removed');
        } catch {
          // Ignore closed socket
        }
      }
    }
    return adminJsonResponse({ ok: true });
  }

  private async handleAdminDeleteDevice(request: Request): Promise<Response> {
    if (!(this.env.ZB_ADMIN_PASSWORD?.trim())) {
      return adminJsonResponse({ ok: false, error: 'admin_unconfigured', message: '后台管理员密码尚未配置' }, 503);
    }
    if (!verifyAdminCsrf(request)) {
      return adminJsonResponse({ ok: false, error: 'csrf_rejected', message: '非法跨站请求' }, 403);
    }
    if (!(await this.isAdminAuthenticated(request))) {
      return adminJsonResponse({ ok: false, error: 'unauthorized' }, 401);
    }
    const url = new URL(request.url);
    const deviceId = url.searchParams.get('deviceId')?.trim() ?? '';
    if (!deviceId) return adminJsonResponse({ ok: false, error: 'missing_device_id' }, 400);
    const owners = this.sql
      .exec<{ account_id: string }>(`SELECT account_id FROM account_devices WHERE device_id = ?`, deviceId)
      .toArray();
    this.sql.exec(`DELETE FROM account_devices WHERE device_id = ?`, deviceId);
    this.sql.exec(`DELETE FROM device_telemetry WHERE device_id = ?`, deviceId);
    for (const o of owners) {
      this.broadcastAccountDevices(o.account_id);
    }
    return adminJsonResponse({ ok: true });
  }

  // ---- Signaling WebSocket (Hibernation API for low-cost 45s standby) ----

  private async handleSignalWebSocket(request: Request): Promise<Response> {
    if (request.headers.get('upgrade')?.toLowerCase() !== 'websocket') {
      return jsonResponse({ ok: false, error: 'expected_websocket' }, 426);
    }
    const geo = extractGeoFromRequestHeaders(request);
    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    this.state.acceptWebSocket(server, ['signal']);
    server.serializeAttachment({ geo });
    return new Response(null, { status: 101, webSocket: client });
  }

  private getOnlineDeviceSockets(excludeWs?: WebSocket): Array<{ ws: WebSocket; meta: DeviceSessionMeta }> {
    const now = Date.now();
    const out: Array<{ ws: WebSocket; meta: DeviceSessionMeta }> = [];
    for (const ws of this.state.getWebSockets('signal')) {
      if (excludeWs && ws === excludeWs) continue;
      // Exclude sockets that are already CLOSING (2) or CLOSED (3) so disconnect broadcasts
      // immediately reflect `online: false` in real time!
      if (ws.readyState !== 1) continue;
      const att = ws.deserializeAttachment() as DeviceSessionMeta | null;
      if (att && att.deviceId && now - att.lastHeartbeatMs <= STALE_DEVICE_MS) {
        out.push({ ws, meta: att });
      }
    }
    return out;
  }

  private findOnlineByDeviceId(deviceId: string): { ws: WebSocket; meta: DeviceSessionMeta } | null {
    for (const entry of this.getOnlineDeviceSockets()) {
      if (entry.meta.deviceId === deviceId) return entry;
    }
    return null;
  }

  private findOnlineByCode9(code9: number): { ws: WebSocket; meta: DeviceSessionMeta } | null {
    if (code9 < 100_000_000 || code9 > 999_999_999) return null;
    for (const entry of this.getOnlineDeviceSockets()) {
      if (entry.meta.deviceCode9 === code9) return entry;
    }
    return null;
  }

  private buildAccountDeviceList(
    accountId: string,
    excludeWs?: WebSocket,
  ): Array<Record<string, unknown>> {
    const onlineMap = new Map<string, DeviceSessionMeta>();
    for (const { meta } of this.getOnlineDeviceSockets(excludeWs)) {
      if (meta.accountId === accountId) {
        onlineMap.set(meta.deviceId, meta);
      }
    }
    const rows = this.sql
      .exec<{
        device_id: string;
        device_code_9: number;
        hostname: string;
        os_tag: string;
        ed25519_pub_hex: string;
        lan_ips_json: string;
        last_seen_ms: number;
      }>(
        `SELECT device_id, device_code_9, hostname, os_tag, ed25519_pub_hex, lan_ips_json, last_seen_ms
         FROM account_devices WHERE account_id = ? ORDER BY last_seen_ms DESC LIMIT 64`,
        accountId,
      )
      .toArray();

    return rows.map((r) => {
      const live = onlineMap.get(r.device_id);
      let lanIps: string[] = [];
      try {
        lanIps = JSON.parse(r.lan_ips_json) as string[];
      } catch {
        lanIps = [];
      }
      return {
        deviceId: r.device_id,
        deviceCode9: live?.deviceCode9 ?? r.device_code_9,
        hostname: live?.hostname ?? r.hostname,
        osTag: live?.osTag ?? r.os_tag,
        ed25519PubHex: live?.ed25519PubHex ?? r.ed25519_pub_hex,
        x25519PubHex: live?.x25519PubHex ?? '',
        lanIps: live?.lanIps ?? lanIps,
        natType: live?.natType ?? 'unknown',
        online: Boolean(live),
        lastSeenMs: live?.lastHeartbeatMs ?? r.last_seen_ms,
      };
    });
  }

  private broadcastAccountDevices(accountId: string, excludeWs?: WebSocket): void {
    const devices = this.buildAccountDeviceList(accountId, excludeWs);
    const payload = JSON.stringify({
      type: 'account_devices',
      accountId,
      devices,
      serverUnixMs: Date.now(),
    });
    for (const { ws, meta } of this.getOnlineDeviceSockets(excludeWs)) {
      if (meta.accountId === accountId) {
        try {
          ws.send(payload);
        } catch {
          // Ignore closed socket; cleaned up on webSocketClose.
        }
      }
    }
  }

  private savePendingPunch(pending: PendingPunch): void {
    this.sql.exec(
      `INSERT OR REPLACE INTO pending_punches (session_id, target_device_id, payload_json, created_at_ms)
       VALUES (?, ?, ?, ?)`,
      pending.sessionId,
      pending.targetDeviceId,
      JSON.stringify(pending),
      pending.createdAtMs,
    );
  }

  private takePendingPunch(sessionId: number, targetDeviceId: string): PendingPunch | null {
    const row = this.sql
      .exec<{ payload_json: string; created_at_ms: number }>(
        `SELECT payload_json, created_at_ms FROM pending_punches
         WHERE session_id = ? AND target_device_id = ? LIMIT 1`,
        sessionId,
        targetDeviceId,
      )
      .toArray()[0];
    if (!row) return null;
    this.sql.exec(`DELETE FROM pending_punches WHERE session_id = ?`, sessionId);
    if (Date.now() - row.created_at_ms > 30_000) return null;
    try {
      return JSON.parse(row.payload_json) as PendingPunch;
    } catch {
      return null;
    }
  }

  private pruneExpiredPunchesAndRelays(): void {
    const now = Date.now();
    this.sql.exec(`DELETE FROM pending_punches WHERE created_at_ms < ?`, now - 30_000);
    this.sql.exec(`DELETE FROM relay_sessions WHERE created_at_ms < ?`, now - RELAY_ROOM_TTL_MS);
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const tags = this.state.getTags(ws);
    if (tags.includes('relay')) {
      this.handleRelayFrame(ws, message);
      return;
    }

    if (typeof message !== 'string') {
      // Binary 16-byte standby ping/pong support (0x5A53) for low-overhead heartbeat
      const buf = new Uint8Array(message);
      if (buf.length === 16 && buf[0] === 0x53 && buf[1] === 0x5a && buf[2] === 0x01 && buf[3] === 0x01) {
        const meta = ws.deserializeAttachment() as DeviceSessionMeta | null;
        if (meta) {
          meta.lastHeartbeatMs = Date.now();
          ws.serializeAttachment(meta);
        }
        const pong = new Uint8Array(buf);
        pong[3] = 0x02; // Pong
        ws.send(pong);
      }
      return;
    }

    let msg: Record<string, unknown>;
    try {
      msg = JSON.parse(message) as Record<string, unknown>;
    } catch {
      ws.send(JSON.stringify({ type: 'error', code: 'invalid_json' }));
      return;
    }

    const kind = typeof msg.type === 'string' ? msg.type : '';
    switch (kind) {
      case 'ping': {
        const meta = ws.deserializeAttachment() as DeviceSessionMeta | null;
        if (meta && meta.deviceId) {
          const nowMs = Date.now();
          meta.lastHeartbeatMs = nowMs;
          if (!meta.lastTelemetrySyncMs || nowMs - meta.lastTelemetrySyncMs >= TELEMETRY_HEARTBEAT_SYNC_MS) {
            meta.lastTelemetrySyncMs = nowMs;
            this.sql.exec(
              `UPDATE device_telemetry SET last_seen_ms = ? WHERE device_id = ?`,
              nowMs,
              meta.deviceId,
            );
            if (meta.accountId) {
              this.sql.exec(
                `UPDATE account_devices SET last_seen_ms = ? WHERE account_id = ? AND device_id = ?`,
                nowMs,
                meta.accountId,
                meta.deviceId,
              );
            }
          }
          ws.serializeAttachment(meta);
        }
        ws.send(JSON.stringify({ type: 'pong', seq: msg.seq ?? 0, serverUnixMs: Date.now() }));
        if (meta?.accountId) {
          ws.send(
            JSON.stringify({
              type: 'account_devices',
              accountId: meta.accountId,
              devices: this.buildAccountDeviceList(meta.accountId),
              serverUnixMs: Date.now(),
            }),
          );
        }
        // Gracefully recycle pre-upgrade hibernated sockets that lack `meta.geo` so they
        // reconnect through Cloudflare Edge once and capture GeoIP without waiting for a reboot.
        if (meta && meta.deviceId && meta.geo === undefined) {
          try {
            ws.close(1012, 'geo_refresh');
          } catch {
            // Ignore already closing socket
          }
        }
        return;
      }
      case 'list_devices': {
        const meta = ws.deserializeAttachment() as DeviceSessionMeta | null;
        if (meta) {
          meta.lastHeartbeatMs = Date.now();
          ws.serializeAttachment(meta);
          if (meta.accountId) {
            ws.send(
              JSON.stringify({
                type: 'account_devices',
                accountId: meta.accountId,
                devices: this.buildAccountDeviceList(meta.accountId),
                serverUnixMs: Date.now(),
              }),
            );
          }
        }
        return;
      }
      case 'register':
        await this.onWsRegister(ws, msg);
        return;
      case 'update_candidates':
        this.onWsUpdateCandidates(ws, msg);
        return;
      case 'punch_request':
        this.onWsPunchRequest(ws, msg);
        return;
      case 'punch_accept':
        this.onWsPunchAccept(ws, msg);
        return;
      case 'punch_reject':
        this.onWsPunchReject(ws, msg);
        return;
      default:
        ws.send(JSON.stringify({ type: 'error', code: 'unknown_type', received: kind }));
    }
  }

  private async onWsRegister(ws: WebSocket, msg: Record<string, unknown>): Promise<void> {
    const deviceId = typeof msg.deviceId === 'string' ? msg.deviceId.trim().slice(0, 64) : '';
    const deviceCode9 = typeof msg.deviceCode9 === 'number' ? Math.trunc(msg.deviceCode9) : 0;
    if (!deviceId || deviceCode9 < 100_000_000 || deviceCode9 > 999_999_999) {
      ws.send(JSON.stringify({ type: 'error', code: 'invalid_registration' }));
      return;
    }

    let accountId: string | null = null;
    let accountUsername: string | null = null;
    if (typeof msg.token === 'string' && msg.token.trim().length > 0) {
      const claims = await verifyAuthToken(msg.token.trim(), this.getAuthSecretHex());
      if (claims) {
        accountId = claims.sub;
        accountUsername = claims.usr;
      } else {
        ws.send(JSON.stringify({ type: 'auth_expired' }));
      }
    }

    const hostname = (typeof msg.hostname === 'string' ? msg.hostname.trim() : 'ZeroBound-Device').slice(
      0,
      MAX_HOSTNAME_LEN,
    );
    const rawOsTag = typeof msg.osTag === 'string' ? msg.osTag.trim() : '';
    const osTag = (rawOsTag.length > 0 ? rawOsTag : 'Unknown').slice(0, 24);
    const ed25519PubHex = typeof msg.ed25519PubHex === 'string' ? msg.ed25519PubHex.trim().slice(0, 128) : '';
    const x25519PubHex = typeof msg.x25519PubHex === 'string' ? msg.x25519PubHex.trim().slice(0, 128) : '';
    const lanIps = Array.isArray(msg.lanIps)
      ? msg.lanIps.filter((x): x is string => typeof x === 'string').slice(0, 8)
      : [];
    const natType = typeof msg.natType === 'string' ? msg.natType.slice(0, 32) : 'unknown';
    const natPortDelta = typeof msg.natPortDelta === 'number' ? Math.trunc(msg.natPortDelta) : 0;
    const candidates = sanitizeCandidates(msg.candidates);
    const allowUnattended = msg.allowUnattended !== false;
    const isViewer = msg.isViewer === true;
    const nowMs = Date.now();

    // Evict any previous duplicate socket for the same deviceId
    for (const existing of this.state.getWebSockets('signal')) {
      if (existing === ws) continue;
      const oldMeta = existing.deserializeAttachment() as DeviceSessionMeta | null;
      if (oldMeta?.deviceId === deviceId) {
        try {
          existing.close(1000, 'superseded');
        } catch {
          // Ignore already closed
        }
      }
    }

    const prevAtt = ws.deserializeAttachment() as { geo?: GeoInfo } | null;
    const geo: GeoInfo = prevAtt?.geo ?? { country: '', region: '', city: '', isp: '', colo: '' };

    const meta: DeviceSessionMeta = {
      deviceId,
      deviceCode9,
      hostname,
      osTag,
      accountId,
      accountUsername,
      ed25519PubHex,
      x25519PubHex,
      lanIps,
      natType,
      natPortDelta,
      candidates,
      allowUnattended,
      lastHeartbeatMs: nowMs,
      geo,
      lastTelemetrySyncMs: nowMs,
    };
    ws.serializeAttachment(meta);

    if (!isViewer) {
      this.sql.exec(
        `INSERT INTO device_telemetry
          (device_id, device_code_9, hostname, os_tag, account_id, account_username, nat_type,
           country, region, city, isp, first_seen_ms, last_seen_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(device_id) DO UPDATE SET
           device_code_9 = excluded.device_code_9,
           hostname = excluded.hostname,
           os_tag = excluded.os_tag,
           account_id = CASE WHEN excluded.account_id != '' THEN excluded.account_id ELSE device_telemetry.account_id END,
           account_username = CASE WHEN excluded.account_username != '' THEN excluded.account_username ELSE device_telemetry.account_username END,
           nat_type = CASE WHEN excluded.nat_type != '' AND excluded.nat_type != 'unknown' THEN excluded.nat_type ELSE device_telemetry.nat_type END,
           country = CASE WHEN excluded.country != '' THEN excluded.country ELSE device_telemetry.country END,
           region = CASE WHEN excluded.region != '' THEN excluded.region ELSE device_telemetry.region END,
           city = CASE WHEN excluded.city != '' THEN excluded.city ELSE device_telemetry.city END,
           isp = CASE WHEN excluded.isp != '' THEN excluded.isp ELSE device_telemetry.isp END,
           last_seen_ms = excluded.last_seen_ms`,
        deviceId,
        deviceCode9,
        hostname,
        osTag,
        accountId ?? '',
        accountUsername ?? '',
        natType,
        geo.country,
        geo.region,
        geo.city,
        geo.isp,
        nowMs,
        nowMs,
      );
    }

    if (accountId && !isViewer) {
      // Remove stale offline ghost rows for the same machine (hostname + os_tag) from earlier
      // ephemeral deviceId runs so the same host never appears twice in the account list!
      const liveIds = new Set(
        this.getOnlineDeviceSockets()
          .filter((e) => e.meta.accountId === accountId)
          .map((e) => e.meta.deviceId),
      );
      const dupes = this.sql
        .exec<{ device_id: string }>(
          `SELECT device_id FROM account_devices
           WHERE account_id = ? AND lower(hostname) = lower(?) AND lower(os_tag) = lower(?) AND device_id != ?`,
          accountId,
          hostname,
          osTag,
          deviceId,
        )
        .toArray();
      for (const d of dupes) {
        if (!liveIds.has(d.device_id)) {
          this.sql.exec(
            `DELETE FROM account_devices WHERE account_id = ? AND device_id = ?`,
            accountId,
            d.device_id,
          );
        }
      }

      this.sql.exec(
        `INSERT OR REPLACE INTO account_devices
          (account_id, device_id, device_code_9, hostname, os_tag, ed25519_pub_hex, lan_ips_json, last_seen_ms,
           nat_type, country, region, city, isp)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        accountId,
        deviceId,
        deviceCode9,
        hostname,
        osTag,
        ed25519PubHex,
        JSON.stringify(lanIps),
        nowMs,
        natType,
        geo.country,
        geo.region,
        geo.city,
        geo.isp,
      );
      if (geo.country || geo.region || geo.city || geo.isp) {
        this.sql.exec(
          `UPDATE accounts SET
             country = CASE WHEN ? != '' THEN ? ELSE country END,
             region = CASE WHEN ? != '' THEN ? ELSE region END,
             city = CASE WHEN ? != '' THEN ? ELSE city END,
             isp = CASE WHEN ? != '' THEN ? ELSE isp END
           WHERE account_id = ?`,
          geo.country,
          geo.country,
          geo.region,
          geo.region,
          geo.city,
          geo.city,
          geo.isp,
          geo.isp,
          accountId,
        );
      }
    }

    ws.send(
      JSON.stringify({
        type: 'registered',
        deviceId,
        deviceCode9,
        accountId,
        accountUsername,
        stunServers: this.getStunServers(),
        serverUnixMs: nowMs,
      }),
    );

    if (accountId && !isViewer) {
      this.broadcastAccountDevices(accountId);
    }
  }

  private onWsUpdateCandidates(ws: WebSocket, msg: Record<string, unknown>): void {
    const meta = ws.deserializeAttachment() as DeviceSessionMeta | null;
    if (!meta) return;
    meta.candidates = sanitizeCandidates(msg.candidates);
    if (typeof msg.natType === 'string') meta.natType = msg.natType.slice(0, 32);
    if (typeof msg.natPortDelta === 'number') meta.natPortDelta = Math.trunc(msg.natPortDelta);
    if (Array.isArray(msg.lanIps)) {
      meta.lanIps = msg.lanIps.filter((x): x is string => typeof x === 'string').slice(0, 8);
    }
    meta.lastHeartbeatMs = Date.now();
    ws.serializeAttachment(meta);
    if (meta.deviceId && meta.natType && meta.natType !== 'unknown') {
      this.sql.exec(
        `UPDATE device_telemetry SET nat_type = ?, last_seen_ms = ? WHERE device_id = ?`,
        meta.natType,
        meta.lastHeartbeatMs,
        meta.deviceId,
      );
      if (meta.accountId) {
        this.sql.exec(
          `UPDATE account_devices SET nat_type = ?, last_seen_ms = ? WHERE account_id = ? AND device_id = ?`,
          meta.natType,
          meta.lastHeartbeatMs,
          meta.accountId,
          meta.deviceId,
        );
      }
    }
  }

  private onWsPunchRequest(ws: WebSocket, msg: Record<string, unknown>): void {
    this.pruneExpiredPunchesAndRelays();
    const requesterMeta = ws.deserializeAttachment() as DeviceSessionMeta | null;
    if (!requesterMeta) {
      ws.send(JSON.stringify({ type: 'punch_error', code: 'not_registered' }));
      return;
    }

    const targetDeviceId = typeof msg.targetDeviceId === 'string' ? msg.targetDeviceId.trim() : '';
    const targetCode9 = typeof msg.targetCode9 === 'number' ? Math.trunc(msg.targetCode9) : 0;
    const target = targetDeviceId
      ? this.findOnlineByDeviceId(targetDeviceId)
      : this.findOnlineByCode9(targetCode9);

    if (!target) {
      ws.send(
        JSON.stringify({
          type: 'punch_error',
          code: 'target_offline',
          message: '目标设备当前不在线或未连接信令服务',
        }),
      );
      return;
    }
    if (target.meta.deviceId === requesterMeta.deviceId) {
      ws.send(JSON.stringify({ type: 'punch_error', code: 'cannot_connect_self', message: '不能连接本机' }));
      return;
    }

    const sameAccount = Boolean(
      requesterMeta.accountId &&
        target.meta.accountId &&
        requesterMeta.accountId === target.meta.accountId,
    );
    const reqCandidates = sanitizeCandidates(msg.candidates);
    const reqNatType = typeof msg.natType === 'string' ? msg.natType.slice(0, 32) : requesterMeta.natType;
    const reqNatDelta =
      typeof msg.natPortDelta === 'number' ? Math.trunc(msg.natPortDelta) : requesterMeta.natPortDelta;
    const reqRttMs =
      typeof msg.rttMs === 'number' && Number.isFinite(msg.rttMs)
        ? Math.max(5, Math.min(500, Math.trunc(msg.rttMs)))
        : 35;
    const punchPhase =
      typeof msg.punchPhase === 'number' && Number.isFinite(msg.punchPhase)
        ? Math.max(0, Math.min(7, Math.trunc(msg.punchPhase)))
        : 0;
    const skipPortMap = msg.skipPortMap === true || punchPhase > 0;

    const sessionId = randomU32NonZero();
    const sessionToken = randomU32NonZero();
    const punchKeyHex = randomHex(32);
    const relayToken = randomHex(24);
    const pinCode = typeof msg.pinCode === 'string' ? msg.pinCode.trim().slice(0, 12) : '';

    // Persist pending punch in DO SQLite so `punch_request -> punch_accept` NEVER loses state
    // when Cloudflare Hibernatable WebSockets puts this Durable Object to sleep between frames!
    this.savePendingPunch({
      sessionId,
      sessionToken,
      punchKeyHex,
      relayToken,
      requesterDeviceId: requesterMeta.deviceId,
      targetDeviceId: target.meta.deviceId,
      sameAccount,
      createdAtMs: Date.now(),
      requesterCandidates: reqCandidates.length > 0 ? reqCandidates : requesterMeta.candidates,
      requesterNatType: reqNatType,
      requesterNatPortDelta: reqNatDelta,
      requesterEd25519PubHex: requesterMeta.ed25519PubHex,
      requesterX25519PubHex: requesterMeta.x25519PubHex,
      requesterRttMs: reqRttMs,
      punchPhase,
    });

    // Notify Host (`target`) with `punch_invite` so Host gathers fresh STUN/IPv6 candidates
    // and replies with `punch_accept`. If target WS is broken, fail fast instead of stalling 6s!
    try {
      target.ws.send(
        JSON.stringify({
          type: 'punch_invite',
          sessionId,
          sameAccount,
          pinCode,
          skipPortMap,
          fromDeviceId: requesterMeta.deviceId,
          fromHostname: requesterMeta.hostname,
          fromOsTag: requesterMeta.osTag,
          fromEd25519PubHex: requesterMeta.ed25519PubHex,
          serverUnixMs: Date.now(),
        }),
      );
    } catch {
      this.sql.exec(`DELETE FROM pending_punches WHERE session_id = ?`, sessionId);
      try {
        target.ws.close(1011, 'send_failed');
      } catch {
        // Ignore already closed
      }
      if (target.meta.accountId) {
        this.broadcastAccountDevices(target.meta.accountId, target.ws);
      }
      ws.send(
        JSON.stringify({
          type: 'punch_error',
          code: 'target_offline',
          message: '目标设备信令连接已断开，请确认对方已打开 ZeroBound',
        }),
      );
      return;
    }

    ws.send(
      JSON.stringify({
        type: 'punch_pending',
        sessionId,
        targetDeviceId: target.meta.deviceId,
        targetHostname: target.meta.hostname,
        targetOsTag: target.meta.osTag,
        sameAccount,
      }),
    );
  }

  private onWsPunchAccept(ws: WebSocket, msg: Record<string, unknown>): void {
    const hostMeta = ws.deserializeAttachment() as DeviceSessionMeta | null;
    if (!hostMeta) return;
    const sessionId = typeof msg.sessionId === 'number' ? Math.trunc(msg.sessionId) : 0;
    const pending = this.takePendingPunch(sessionId, hostMeta.deviceId);
    if (!pending) return;

    const requester = this.findOnlineByDeviceId(pending.requesterDeviceId);
    if (!requester) return;

    const hostCandidates = sanitizeCandidates(msg.candidates);
    const hostNatType = typeof msg.natType === 'string' ? msg.natType.slice(0, 32) : hostMeta.natType;
    const hostNatDelta =
      typeof msg.natPortDelta === 'number' ? Math.trunc(msg.natPortDelta) : hostMeta.natPortDelta;
    const hostRttMs =
      typeof msg.rttMs === 'number' && Number.isFinite(msg.rttMs)
        ? Math.max(5, Math.min(500, Math.trunc(msg.rttMs)))
        : 35;

    // Synchronize both peers to fire 0xF1 probes simultaneously within <10ms alignment window,
    // compensating for each peer's one-way propagation delay (rtt/2).
    const nowMs = Date.now();
    const maxOwdMs = Math.ceil(Math.max(pending.requesterRttMs, hostRttMs) / 2);
    const punchStartUnixMs = nowMs + maxOwdMs + 70;
    const hostDelayMs = Math.max(0, Math.min(250, Math.round(punchStartUnixMs - nowMs - hostRttMs / 2)));
    const clientDelayMs = Math.max(0, Math.min(250, Math.round(punchStartUnixMs - nowMs - pending.requesterRttMs / 2)));

    // Persist relay token in DO SQLite so Tier 5 blind relay survives DO Hibernation cleanly (zero R2)
    this.sql.exec(
      `INSERT OR REPLACE INTO relay_sessions (session_id, relay_token, created_at_ms) VALUES (?, ?, ?)`,
      sessionId,
      pending.relayToken,
      nowMs,
    );

    const hostGo = {
      type: 'punch_go',
      role: 'host',
      sessionId,
      sessionToken: pending.sessionToken,
      punchKeyHex: pending.punchKeyHex,
      relayToken: pending.relayToken,
      punchStartUnixMs,
      punchDelayMs: hostDelayMs,
      punchPhase: pending.punchPhase,
      serverUnixMs: nowMs,
      sameAccount: pending.sameAccount,
      peerDeviceId: requester.meta.deviceId,
      peerHostname: requester.meta.hostname,
      peerOsTag: requester.meta.osTag,
      peerEd25519PubHex: pending.requesterEd25519PubHex,
      peerX25519PubHex: pending.requesterX25519PubHex,
      peerNatType: pending.requesterNatType,
      peerNatPortDelta: pending.requesterNatPortDelta,
      peerCandidates: pending.requesterCandidates,
    };

    const clientGo = {
      type: 'punch_go',
      role: 'client',
      sessionId,
      sessionToken: pending.sessionToken,
      punchKeyHex: pending.punchKeyHex,
      relayToken: pending.relayToken,
      punchStartUnixMs,
      punchDelayMs: clientDelayMs,
      punchPhase: pending.punchPhase,
      serverUnixMs: nowMs,
      sameAccount: pending.sameAccount,
      peerDeviceId: hostMeta.deviceId,
      peerHostname: hostMeta.hostname,
      peerOsTag: hostMeta.osTag,
      peerEd25519PubHex: hostMeta.ed25519PubHex,
      peerX25519PubHex: hostMeta.x25519PubHex,
      peerNatType: hostNatType,
      peerNatPortDelta: hostNatDelta,
      peerCandidates: hostCandidates.length > 0 ? hostCandidates : hostMeta.candidates,
    };

    // Dispatch both `punch_go` messages back-to-back in the same microtask turn
    try {
      ws.send(JSON.stringify(hostGo));
    } catch {
      // Ignore closed host socket
    }
    try {
      requester.ws.send(JSON.stringify(clientGo));
    } catch {
      // Ignore closed requester socket
    }
  }

  private onWsPunchReject(ws: WebSocket, msg: Record<string, unknown>): void {
    const hostMeta = ws.deserializeAttachment() as DeviceSessionMeta | null;
    if (!hostMeta) return;
    const sessionId = typeof msg.sessionId === 'number' ? Math.trunc(msg.sessionId) : 0;
    const pending = this.takePendingPunch(sessionId, hostMeta.deviceId);
    if (!pending) return;

    const requester = this.findOnlineByDeviceId(pending.requesterDeviceId);
    if (!requester) return;
    const reason = typeof msg.reason === 'string' ? msg.reason.slice(0, 120) : '被控端拒绝连接（密码错误或未授权）';
    try {
      requester.ws.send(JSON.stringify({ type: 'punch_error', sessionId, code: 'rejected', message: reason }));
    } catch {
      // Ignore closed requester socket
    }
  }

  // ---- Cloudflare Media Relay Disabled (Signaling & P2P Coordination Only) ----

  private async handleRelayWebSocket(_request: Request): Promise<Response> {
    return jsonResponse(
      {
        ok: false,
        error: 'relay_disabled',
        message: '已禁用 Cloudflare 中继转发（仅用于 P2P 信令与设备状态同步）',
      },
      410,
    );
  }

  private handleRelayFrame(_ws: WebSocket, _message: string | ArrayBuffer): void {
    // Media relay intentionally disabled on Cloudflare Workers.
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    const tags = this.state.getTags(ws);
    if (tags.includes('relay')) {
      return;
    }

    const meta = ws.deserializeAttachment() as DeviceSessionMeta | null;
    if (meta?.accountId) {
      // Pass `ws` as `excludeWs` so `buildAccountDeviceList` immediately marks this device offline!
      this.broadcastAccountDevices(meta.accountId, ws);
    }
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    await this.webSocketClose(ws);
  }
}
