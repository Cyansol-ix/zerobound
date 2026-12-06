#!/usr/bin/env bash
set -euo pipefail

# ZeroBound Android arm64-v8a Release APK build, 16 KB ELF page-alignment verifier, zipalign, and <= 25 MB size gate.
# Enforces AGENTS.md §1.1 (com.zerobound.client, arm64-v8a, API 29+) and §2.3 (APK <= 25 MB).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

ANDROID_API_LEVEL="${ANDROID_API_LEVEL:-29}"
OUT_DIR="${ZB_OUT_DIR:-${REPO_ROOT}/dist/android}"
JNI_LIBS_DIR="${REPO_ROOT}/apps/zb-ui/android/app/src/main/jniLibs"
DEBUG_SYMBOLS_DIR="${OUT_DIR}/debug-symbols"
MAX_APK_BYTES=$((25 * 1024 * 1024))
REQUIRED_PAGE_ALIGN=16384

die() {
    echo "[build_release_apk] ERROR: $*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "Required tool '$1' is not installed."
}

find_elf_inspector() {
    if command -v llvm-readobj >/dev/null 2>&1; then
        echo "llvm-readobj"
        return 0
    fi
    if [[ -n "${ANDROID_NDK_HOME:-}" ]]; then
        local ndk_readobj
        ndk_readobj="$(find "${ANDROID_NDK_HOME}/toolchains/llvm/prebuilt" -name "llvm-readobj" -type f 2>/dev/null | head -n 1 || true)"
        if [[ -n "${ndk_readobj}" ]]; then
            echo "${ndk_readobj}"
            return 0
        fi
    fi
    if command -v readelf >/dev/null 2>&1; then
        echo "readelf"
        return 0
    fi
    die "Neither llvm-readobj nor readelf found to verify 16 KB ELF page alignment."
}

verify_16kb_elf_alignment() {
    local so_file="$1"
    [[ -f "${so_file}" ]] || die "Shared library not found for alignment check: ${so_file}"

    local inspector
    inspector="$(find_elf_inspector)"

    echo "[build_release_apk] Checking 16 KB ELF LOAD alignment on ${so_file} using ${inspector}..."
    python3 - "${inspector}" "${so_file}" "${REQUIRED_PAGE_ALIGN}" <<'PY'
import re
import subprocess
import sys

inspector, so_file, required_str = sys.argv[1], sys.argv[2], sys.argv[3]
required = int(required_str)

if inspector.endswith("llvm-readobj"):
    out = subprocess.check_output([inspector, "--program-headers", so_file], text=True)
    blocks = out.split("ProgramHeader {")[1:]
    load_aligns = []
    for b in blocks:
        if "Type: PT_LOAD" in b:
            m = re.search(r"Alignment:\s*(0x[0-9a-fA-F]+|\d+)", b)
            if m:
                load_aligns.append(int(m.group(1), 0))
else:
    out = subprocess.check_output([inspector, "-lW", so_file], text=True)
    load_aligns = []
    for line in out.splitlines():
        parts = line.split()
        if parts and parts[0] == "LOAD":
            load_aligns.append(int(parts[-1], 0))

if not load_aligns:
    sys.exit(f"No PT_LOAD segments found in {so_file}")

for align in load_aligns:
    if align < required or (align % required) != 0:
        sys.exit(f"ELF LOAD alignment check failed for {so_file}: got {align}, required multiple of {required}")

print(f"[build_release_apk] Verified 16 KB ELF alignment for {so_file}: LOAD alignments = {[hex(a) for a in load_aligns]}")
PY
}

build_rust_android_ffi() {
    require_cmd cargo
    require_cmd cargo-ndk

    mkdir -p "${JNI_LIBS_DIR}/arm64-v8a" "${OUT_DIR}"

    echo "[build_release_apk] Cross-compiling zb-ffi for arm64-v8a (API ${ANDROID_API_LEVEL}) with 16 KB page alignment..."
    RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384" \
        cargo ndk \
            --target arm64-v8a \
            --platform "${ANDROID_API_LEVEL}" \
            --output-dir "${JNI_LIBS_DIR}" \
            build --release -p zb-ffi

    local ffi_so="${JNI_LIBS_DIR}/arm64-v8a/libzb_ffi.so"
    verify_16kb_elf_alignment "${ffi_so}"
}

build_and_verify_apk() {
    if [[ "${ZB_RUST_ONLY:-0}" == "1" ]]; then
        echo "[build_release_apk] ZB_RUST_ONLY=1 set; skipping Flutter APK packaging."
        return 0
    fi

    require_cmd flutter
    mkdir -p "${DEBUG_SYMBOLS_DIR}"

    echo "[build_release_apk] Building Flutter release APK (arm64-v8a)..."
    (
        cd "${REPO_ROOT}/apps/zb-ui"
        flutter pub get
        flutter build apk \
            --release \
            --target-platform android-arm64 \
            --obfuscate \
            --split-debug-info="${DEBUG_SYMBOLS_DIR}"
    )

    local raw_apk="${REPO_ROOT}/apps/zb-ui/build/app/outputs/flutter-apk/app-release.apk"
    [[ -f "${raw_apk}" ]] || die "Expected APK not found at ${raw_apk}"

    local final_apk="${OUT_DIR}/zerobound-arm64-v8a-release.apk"
    if command -v zipalign >/dev/null 2>&1; then
        echo "[build_release_apk] Running zipalign -p 4..."
        zipalign -f -p 4 "${raw_apk}" "${final_apk}"
        zipalign -c -v 4 "${final_apk}" >/dev/null
    else
        cp "${raw_apk}" "${final_apk}"
    fi

    local apk_bytes
    if stat -c%s "${final_apk}" >/dev/null 2>&1; then
        apk_bytes="$(stat -c%s "${final_apk}")"
    else
        apk_bytes="$(stat -f%z "${final_apk}")"
    fi

    local apk_mb
    apk_mb="$(awk "BEGIN { printf \"%.2f\", ${apk_bytes} / (1024 * 1024) }")"
    echo "[build_release_apk] APK size: ${apk_mb} MB (${apk_bytes} bytes; budget <= 25.00 MB)"

    if (( apk_bytes > MAX_APK_BYTES )); then
        die "APK size ${apk_mb} MB exceeds 25 MB SLA budget!"
    fi

    echo "[build_release_apk] SUCCESS: ${final_apk}"
}

main() {
    build_rust_android_ffi
    build_and_verify_apk
}

main "$@"
