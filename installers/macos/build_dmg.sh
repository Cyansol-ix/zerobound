#!/usr/bin/env bash
set -euo pipefail

# ZeroBound macOS Universal Binary (.app + .dmg) build, sign, notarize, and size-gate script.
# Enforces AGENTS.md §1.1 (arm64 + x86_64 Universal Binary, com.zerobound.app) and §2.3 (DMG <= 55 MB).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

VERSION="${ZB_VERSION:-0.1.0}"
OUT_DIR="${ZB_OUT_DIR:-${REPO_ROOT}/dist/macos}"
STAGE_DIR="${OUT_DIR}/stage"
APP_BUNDLE="${STAGE_DIR}/ZeroBound.app"
DMG_PATH="${OUT_DIR}/ZeroBound-${VERSION}-universal.dmg"
MAX_DMG_BYTES=$((55 * 1024 * 1024))

ARM64_DIR="${ZB_ARM64_DIR:-${REPO_ROOT}/target/aarch64-apple-darwin/release}"
X86_64_DIR="${ZB_X86_64_DIR:-${REPO_ROOT}/target/x86_64-apple-darwin/release}"
UI_ARM64_BIN="${ZB_UI_ARM64_BIN:-${ARM64_DIR}/zb-ui}"
UI_X86_64_BIN="${ZB_UI_X86_64_BIN:-${X86_64_DIR}/zb-ui}"

SIGN_IDENTITY="${MACOS_SIGN_IDENTITY:-}"
ALLOW_ADHOC_SIGN="${ALLOW_ADHOC_SIGN:-0}"
NOTARY_PROFILE="${NOTARY_KEYCHAIN_PROFILE:-}"

die() {
    echo "[build_dmg] ERROR: $*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "Required tool '$1' is not installed."
}

merge_universal_binary() {
    local arm_bin="$1"
    local x64_bin="$2"
    local out_bin="$3"

    [[ -f "${arm_bin}" ]] || die "Missing arm64 binary: ${arm_bin}"
    [[ -f "${x64_bin}" ]] || die "Missing x86_64 binary: ${x64_bin}"

    lipo -create -output "${out_bin}" "${arm_bin}" "${x64_bin}"
    chmod 755 "${out_bin}"

    local archs
    archs="$(lipo -archs "${out_bin}")"
    if [[ "${archs}" != *"arm64"* || "${archs}" != *"x86_64"* ]]; then
        die "Universal binary '${out_bin}' failed architecture verification (got: ${archs})."
    fi
    echo "[build_dmg] Merged universal binary: ${out_bin} (${archs})"
}

main() {
    require_cmd lipo
    require_cmd codesign
    require_cmd hdiutil
    require_cmd plutil

    for plist in \
        "${SCRIPT_DIR}/Info.plist" \
        "${SCRIPT_DIR}/Entitlements.plist" \
        "${SCRIPT_DIR}/com.zerobound.agent.plist" \
        "${SCRIPT_DIR}/com.zerobound.daemon.plist"; do
        plutil -lint "${plist}" >/dev/null || die "Invalid plist: ${plist}"
    done

    rm -rf "${STAGE_DIR}" "${DMG_PATH}"
    mkdir -p \
        "${APP_BUNDLE}/Contents/MacOS" \
        "${APP_BUNDLE}/Contents/Frameworks" \
        "${APP_BUNDLE}/Contents/Resources/LaunchAgents" \
        "${APP_BUNDLE}/Contents/Resources/LaunchDaemons"

    cp "${SCRIPT_DIR}/Info.plist" "${APP_BUNDLE}/Contents/Info.plist"
    cp "${SCRIPT_DIR}/com.zerobound.agent.plist" "${APP_BUNDLE}/Contents/Resources/LaunchAgents/"
    cp "${SCRIPT_DIR}/com.zerobound.daemon.plist" "${APP_BUNDLE}/Contents/Resources/LaunchDaemons/"

    merge_universal_binary \
        "${ARM64_DIR}/zb-agent" \
        "${X86_64_DIR}/zb-agent" \
        "${APP_BUNDLE}/Contents/MacOS/zb-agent"

    if [[ -f "${ARM64_DIR}/libzb_ffi.dylib" && -f "${X86_64_DIR}/libzb_ffi.dylib" ]]; then
        merge_universal_binary \
            "${ARM64_DIR}/libzb_ffi.dylib" \
            "${X86_64_DIR}/libzb_ffi.dylib" \
            "${APP_BUNDLE}/Contents/Frameworks/libzb_ffi.dylib"
    fi

    if [[ -f "${UI_ARM64_BIN}" && -f "${UI_X86_64_BIN}" ]]; then
        merge_universal_binary \
            "${UI_ARM64_BIN}" \
            "${UI_X86_64_BIN}" \
            "${APP_BUNDLE}/Contents/MacOS/zb-ui"
    else
        # Fallback to launching zb-agent entrypoint when building headless daemon-only CI artifacts
        cp "${APP_BUNDLE}/Contents/MacOS/zb-agent" "${APP_BUNDLE}/Contents/MacOS/zb-ui"
    fi

    # Code signing with Hardened Runtime
    if [[ -n "${SIGN_IDENTITY}" ]]; then
        echo "[build_dmg] Signing ZeroBound.app with Developer ID identity..."
        codesign --force --deep --timestamp --options runtime \
            --entitlements "${SCRIPT_DIR}/Entitlements.plist" \
            --sign "${SIGN_IDENTITY}" \
            "${APP_BUNDLE}"
        codesign --verify --deep --strict --verbose=2 "${APP_BUNDLE}"
    elif [[ "${ALLOW_ADHOC_SIGN}" == "1" ]]; then
        echo "[build_dmg] Performing ad-hoc Hardened Runtime codesign (ALLOW_ADHOC_SIGN=1)..."
        codesign --force --deep --options runtime \
            --entitlements "${SCRIPT_DIR}/Entitlements.plist" \
            --sign "-" \
            "${APP_BUNDLE}"
        codesign --verify --deep --strict "${APP_BUNDLE}"
    else
        die "MACOS_SIGN_IDENTITY is not set. Set MACOS_SIGN_IDENTITY or ALLOW_ADHOC_SIGN=1 for unsigned CI dry-runs."
    fi

    ln -sfn /Applications "${STAGE_DIR}/Applications"

    echo "[build_dmg] Creating compressed UDZO DMG at ${DMG_PATH}..."
    hdiutil create \
        -volname "ZeroBound ${VERSION}" \
        -srcfolder "${STAGE_DIR}" \
        -ov \
        -format UDZO \
        -imagekey zlib-level=9 \
        "${DMG_PATH}"

    # Optional Apple notarization + stapling when credentials are provided
    if [[ -n "${SIGN_IDENTITY}" && -n "${NOTARY_PROFILE}" ]]; then
        echo "[build_dmg] Signing DMG and submitting to Apple notarytool..."
        codesign --force --timestamp --sign "${SIGN_IDENTITY}" "${DMG_PATH}"
        xcrun notarytool submit "${DMG_PATH}" \
            --keychain-profile "${NOTARY_PROFILE}" \
            --wait
        xcrun stapler staple "${DMG_PATH}"
        xcrun stapler validate "${DMG_PATH}"
    elif [[ -n "${SIGN_IDENTITY}" && -n "${APPLE_ID:-}" && -n "${APPLE_TEAM_ID:-}" && -n "${APPLE_APP_SPECIFIC_PASSWORD:-}" ]]; then
        echo "[build_dmg] Signing DMG and submitting to Apple notarytool via Apple ID..."
        codesign --force --timestamp --sign "${SIGN_IDENTITY}" "${DMG_PATH}"
        xcrun notarytool submit "${DMG_PATH}" \
            --apple-id "${APPLE_ID}" \
            --team-id "${APPLE_TEAM_ID}" \
            --password "${APPLE_APP_SPECIFIC_PASSWORD}" \
            --wait
        xcrun stapler staple "${DMG_PATH}"
        xcrun stapler validate "${DMG_PATH}"
    else
        echo "[build_dmg] Skipping Apple notarization (no notary credentials configured)."
    fi

    local dmg_bytes
    dmg_bytes="$(stat -f%z "${DMG_PATH}")"
    local dmg_mb
    dmg_mb="$(awk "BEGIN { printf \"%.2f\", ${dmg_bytes} / (1024 * 1024) }")"
    echo "[build_dmg] DMG size: ${dmg_mb} MB (${dmg_bytes} bytes; budget <= 55.00 MB)"

    if (( dmg_bytes > MAX_DMG_BYTES )); then
        die "DMG size ${dmg_mb} MB exceeds 55 MB SLA budget!"
    fi

    echo "[build_dmg] SUCCESS: ${DMG_PATH}"
}

main "$@"
