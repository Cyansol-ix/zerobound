#!/usr/bin/env bash
set -euo pipefail

# ZeroBound Local Desktop Build Script (Rust workspace + native CMake library + artifact size gate).
# Enforces AGENTS.md §1.1 (Rust 1.100.1) and §2.3 (compact desktop binary footprint).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

cd "${REPO_ROOT}"

OS_NAME="$(uname -s)"
PROFILE="${ZB_BUILD_PROFILE:-release}"
CARGO_FLAG="--release"
TARGET_SUBDIR="release"
if [[ "${PROFILE}" == "debug" ]]; then
    CARGO_FLAG=""
    TARGET_SUBDIR="debug"
fi

MAX_DAEMON_BYTES=$((20 * 1024 * 1024))

die() {
    echo "[build_desktop] ERROR: $*" >&2
    exit 1
}

file_size_bytes() {
    local f="$1"
    if stat -c%s "${f}" >/dev/null 2>&1; then
        stat -c%s "${f}"
    else
        stat -f%z "${f}"
    fi
}

check_binary_size() {
    local bin_path="$1"
    local max_bytes="$2"
    [[ -f "${bin_path}" ]] || return 0
    local bytes
    bytes="$(file_size_bytes "${bin_path}")"
    local mb
    mb="$(awk "BEGIN { printf \"%.2f\", ${bytes} / (1024 * 1024) }")"
    echo "[build_desktop] Artifact ${bin_path}: ${mb} MB (${bytes} bytes)"
    if [[ "${PROFILE}" == "release" ]] && (( bytes > max_bytes )); then
        die "Artifact ${bin_path} (${mb} MB) exceeds release budget (${max_bytes} bytes)."
    fi
}

echo "[build_desktop] Verifying Rust toolchain..."
rustc --version
cargo --version

echo "[build_desktop] Running contract & isolation preflight..."
bash "${SCRIPT_DIR}/verify_contracts_and_isolation.sh"

echo "[build_desktop] Building Rust workspace (${PROFILE})..."
# shellcheck disable=SC2086
cargo build --workspace ${CARGO_FLAG}

if [[ "${OS_NAME}" == "Darwin" ]]; then
    if command -v cmake >/dev/null 2>&1; then
        echo "[build_desktop] Building native/macos via CMake..."
        cmake -S "${REPO_ROOT}/native/macos" \
            -B "${REPO_ROOT}/native/macos/build" \
            -DCMAKE_BUILD_TYPE=Release
        cmake --build "${REPO_ROOT}/native/macos/build" --parallel
    else
        echo "[build_desktop] Skipping native/macos CMake build (cmake not installed)."
    fi
elif [[ "${OS_NAME}" == MINGW* || "${OS_NAME}" == MSYS* || "${OS_NAME}" == CYGWIN* ]]; then
    if command -v cmake >/dev/null 2>&1; then
        echo "[build_desktop] Building native/windows via CMake..."
        cmake -S "${REPO_ROOT}/native/windows" \
            -B "${REPO_ROOT}/native/windows/build" \
            -A x64
        cmake --build "${REPO_ROOT}/native/windows/build" --config Release --parallel
    else
        echo "[build_desktop] Skipping native/windows CMake build (cmake not installed)."
    fi
fi

echo "[build_desktop] Checking desktop artifact sizes..."
for bin in \
    "${REPO_ROOT}/target/${TARGET_SUBDIR}/zb-agent" \
    "${REPO_ROOT}/target/${TARGET_SUBDIR}/zb-service" \
    "${REPO_ROOT}/target/${TARGET_SUBDIR}/zb-agent.exe" \
    "${REPO_ROOT}/target/${TARGET_SUBDIR}/zb-service.exe" \
    "${REPO_ROOT}/target/${TARGET_SUBDIR}/zb-signal"; do
    check_binary_size "${bin}" "${MAX_DAEMON_BYTES}"
done

echo "[build_desktop] Desktop build completed successfully."
