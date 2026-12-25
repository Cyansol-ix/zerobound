#!/usr/bin/env bash
# ZeroBound macOS Persistent Local Code-Signing & Install Helper
#
# Why this exists:
# macOS 15+ / 26 / 27 TCC (`ScreenCapture` and `Accessibility`) ties ad-hoc signed apps
# (`codesign --sign "-"`) to a per-build `cdhash` that changes on every rebuild, causing
# System Settings to show "enabled" while `tccd` rejects the new binary and repeatedly
# pops up `"ZeroBound.app" 想要录制此电脑的屏幕和音频`.
#
# This script creates (once) a persistent self-signed Code Signing certificate
# (`ZeroBound Local Signer`) in the user's Login Keychain and signs `/Applications/ZeroBound.app`
# with it, producing a stable `designated` requirement that survives every future rebuild.

set -euo pipefail

CERT_NAME="ZeroBound Local Signer"
DMG_PATH="${1:-dist/release/macos/dist/macos/ZeroBound-0.1.0-universal.dmg}"
APP_DEST="/Applications/ZeroBound.app"

if [ ! -f "${DMG_PATH}" ]; then
  echo "ERROR: DMG not found at ${DMG_PATH}" >&2
  exit 1
fi

# 1. Ensure a persistent Code Signing identity exists in the Login Keychain
if ! security find-identity -v -p codesigning | grep -q "\"${CERT_NAME}\""; then
  echo "[1/4] Creating persistent local Code Signing certificate '${CERT_NAME}'..."
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "${TMP_DIR}"' EXIT

  cat > "${TMP_DIR}/cert.cnf" <<EOF
[req]
distinguished_name = req_dn
x509_extensions = codesign_ext
prompt = no

[req_dn]
CN = ${CERT_NAME}
O = ZeroBound Local

[codesign_ext]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
EOF

  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "${TMP_DIR}/key.pem" \
    -out "${TMP_DIR}/cert.pem" \
    -days 3650 \
    -config "${TMP_DIR}/cert.cnf" >/dev/null 2>&1

  if openssl version 2>/dev/null | grep -q '^OpenSSL 3'; then
    openssl pkcs12 -export -legacy \
      -inkey "${TMP_DIR}/key.pem" \
      -in "${TMP_DIR}/cert.pem" \
      -out "${TMP_DIR}/signer.p12" \
      -passout pass:zerobound-local >/dev/null 2>&1
  else
    openssl pkcs12 -export \
      -inkey "${TMP_DIR}/key.pem" \
      -in "${TMP_DIR}/cert.pem" \
      -out "${TMP_DIR}/signer.p12" \
      -passout pass:zerobound-local >/dev/null 2>&1
  fi

  LOGIN_KEYCHAIN="$(security login-keychain | tr -d ' "')"
  security import "${TMP_DIR}/signer.p12" \
    -k "${LOGIN_KEYCHAIN}" \
    -P zerobound-local \
    -T /usr/bin/codesign \
    -T /usr/bin/security >/dev/null

  # Trust this self-signed cert for Code Signing in the current user's trust settings
  security add-trusted-cert -p codeSign -k "${LOGIN_KEYCHAIN}" "${TMP_DIR}/cert.pem" >/dev/null 2>&1 || true
else
  echo "[1/4] Reusing existing persistent certificate '${CERT_NAME}'."
fi

# 2. Stop any running ZeroBound instances cleanly
echo "[2/4] Stopping running ZeroBound processes..."
killall zb_ui zb-agent 2>/dev/null || true
sleep 0.4

# 3. Install fresh ZeroBound.app from DMG to /Applications/ZeroBound.app
echo "[3/4] Installing ${DMG_PATH} -> ${APP_DEST}..."
MOUNT_DIR="$(mktemp -d)"
hdiutil attach -nobrowse -readonly "${DMG_PATH}" -mountpoint "${MOUNT_DIR}" >/dev/null
rm -rf "${APP_DEST}"
cp -R "${MOUNT_DIR}/ZeroBound.app" "${APP_DEST}"
hdiutil detach "${MOUNT_DIR}" >/dev/null
rmdir "${MOUNT_DIR}" 2>/dev/null || true

# 4. Sign with persistent Code Signing certificate (stable designated requirement!)
echo "[4/4] Signing ${APP_DEST} with '${CERT_NAME}'..."
codesign --force --deep --sign "${CERT_NAME}" "${APP_DEST}"
codesign --verify --deep --strict "${APP_DEST}"
codesign -dr - "${APP_DEST}" 2>&1

echo "SUCCESS: ${APP_DEST} installed and signed with persistent identity '${CERT_NAME}'."
