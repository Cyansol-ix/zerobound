#!/usr/bin/env bash
set -euo pipefail

# ZeroBound Contract Lock, Isolation, Zero-Copy View, and Zero-Placeholder Verification Gate.
# Enforces AGENTS.md §1.2, §1.3, §4.1, §4.6, §4.7, §4.8.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

cd "${REPO_ROOT}"

die() {
    echo "[verify] FAIL: $*" >&2
    exit 1
}

step() {
    echo "[verify] ==> $*"
}

# 1. Verify Milestone 0 contract lock SHA256
step "Checking Milestone 0 locked contract integrity (.contract-lock.sha256)..."
if [[ ! -f ".contract-lock.sha256" ]]; then
    die "Missing .contract-lock.sha256"
fi
shasum -a 256 -c .contract-lock.sha256

# 2. Verify zb-proto no_std compatibility
step "Checking crates/zb-proto no_std compilation..."
cargo check -p zb-proto --no-default-features

# 3. Verify zb-daemon dependency isolation (AGENTS.md §1.3 & §4.6)
step "Checking crates/zb-daemon dependency tree isolation..."
DAEMON_TREE="$(cargo tree -p zb-daemon --edges normal)"
FORBIDDEN_DEPS='(zb-ffi|flutter|dart|skia|impeller|webview|wry|tao)'
if echo "${DAEMON_TREE}" | grep -Eiq "${FORBIDDEN_DEPS}"; then
    echo "${DAEMON_TREE}" | grep -Ein "${FORBIDDEN_DEPS}" >&2
    die "zb-daemon dependency tree violates Zero-Overhead isolation boundary!"
fi
echo "[verify] OK: zb-daemon has zero UI/FFI/Flutter/WebView dependencies."

# 4. Verify zero forbidden video views in Flutter UI and Android native layers (AGENTS.md §1.2 & §4.1)
step "Checking for forbidden non-zero-copy video views (FlutterTexture / AndroidView / TextureView / VirtualDisplay)..."
FORBIDDEN_VIEWS_PATTERN='(FlutterTexture|AndroidView|TextureView|VirtualDisplay)'
VIEW_SCAN_DIRS=()
[[ -d "apps/zb-ui/lib" ]] && VIEW_SCAN_DIRS+=("apps/zb-ui/lib")
[[ -d "apps/zb-ui/android/app/src" ]] && VIEW_SCAN_DIRS+=("apps/zb-ui/android/app/src")
[[ -d "native/android/src" ]] && VIEW_SCAN_DIRS+=("native/android/src")

if (( ${#VIEW_SCAN_DIRS[@]} > 0 )); then
    if grep -rnE "${FORBIDDEN_VIEWS_PATTERN}" "${VIEW_SCAN_DIRS[@]}" >/tmp/zb_view_hits.txt 2>/dev/null; then
        cat /tmp/zb_view_hits.txt >&2
        rm -f /tmp/zb_view_hits.txt
        die "Forbidden non-zero-copy video view detected!"
    fi
    rm -f /tmp/zb_view_hits.txt
fi
echo "[verify] OK: Zero forbidden FlutterTexture/AndroidView/TextureView/VirtualDisplay usages."

# 5. Verify zero placeholder markers across code, scripts, installers, and workflows (AGENTS.md §4.7)
step "Checking for forbidden placeholder markers across source directories..."
P_T="TO""DO"
P_F="FIX""ME"
P_H="HA""CK"
P_M1="to""do!\("
P_M2="un""implemented!\("
PLACEHOLDER_PATTERN="(\\b(${P_T}|${P_F}|${P_H})\\b|${P_M1}|${P_M2})"

SCAN_DIRS=()
for d in crates services native drivers apps/zb-ui/lib installers scripts .github/workflows; do
    [[ -d "${d}" ]] && SCAN_DIRS+=("${d}")
done

if (( ${#SCAN_DIRS[@]} > 0 )); then
    if grep -rnE "${PLACEHOLDER_PATTERN}" "${SCAN_DIRS[@]}" >/tmp/zb_placeholder_hits.txt 2>/dev/null; then
        cat /tmp/zb_placeholder_hits.txt >&2
        rm -f /tmp/zb_placeholder_hits.txt
        die "Placeholder markers detected in codebase!"
    fi
    rm -f /tmp/zb_placeholder_hits.txt
fi
echo "[verify] OK: Zero placeholder markers found."

echo "[verify] ALL CONTRACT AND ISOLATION CHECKS PASSED."
