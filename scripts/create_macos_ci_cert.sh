#!/usr/bin/env bash
set -euo pipefail

# Generates a persistent 10-year X.509 Code Signing certificate (.p12) locally so GitHub Actions
# signs every macOS DMG release with a constant Designated Requirement. This guarantees ALL Mac
# users retain Screen Recording & Accessibility permissions across upgrades without re-granting.
#
# NEVER commit the generated .p12 or password to git! Upload them as GitHub Actions Secrets:
#   - MACOS_CERT_P12
#   - MACOS_CERT_PASSWORD
#   - MACOS_CERT_IDENTITY

CN="${1:-ZeroBound Release Signer}"
OUT_DIR="${2:-/tmp/zerobound-macos-cert}"
PASS="$(openssl rand -base64 24 | tr -dc 'A-Za-z0-9' | head -c 24)"

mkdir -p "${OUT_DIR}"
chmod 700 "${OUT_DIR}"

cat > "${OUT_DIR}/cert.cfg" <<EOF
[req]
distinguished_name = req_distinguished_name
x509_extensions = v3_codesign
prompt = no

[req_distinguished_name]
CN = ${CN}
O = ZeroBound

[v3_codesign]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
EOF

openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "${OUT_DIR}/key.pem" \
  -out "${OUT_DIR}/cert.pem" \
  -days 3650 \
  -config "${OUT_DIR}/cert.cfg" >/dev/null 2>&1

openssl pkcs12 -export \
  -inkey "${OUT_DIR}/key.pem" \
  -in "${OUT_DIR}/cert.pem" \
  -out "${OUT_DIR}/zerobound-macos-signing.p12" \
  -passout "pass:${PASS}" \
  -legacy 2>/dev/null || \
openssl pkcs12 -export \
  -inkey "${OUT_DIR}/key.pem" \
  -in "${OUT_DIR}/cert.pem" \
  -out "${OUT_DIR}/zerobound-macos-signing.p12" \
  -passout "pass:${PASS}"

B64_FILE="${OUT_DIR}/MACOS_CERT_P12.b64"
base64 < "${OUT_DIR}/zerobound-macos-signing.p12" | tr -d '\n' > "${B64_FILE}"

echo "Generated persistent macOS signing certificate in ${OUT_DIR}:"
echo "  MACOS_CERT_IDENTITY = ${CN}"
echo "  MACOS_CERT_PASSWORD = ${PASS}"
echo "  MACOS_CERT_P12      = contents of ${B64_FILE}"
echo ""
echo "Add these 3 values under GitHub Repo -> Settings -> Secrets and variables -> Actions."
echo "After uploading, delete ${OUT_DIR} cleanly: rm -rf '${OUT_DIR}'"
