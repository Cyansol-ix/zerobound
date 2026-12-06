#!/usr/bin/env bash
set -euo pipefail

# ZeroBound macOS / Linux Standby SLA Footprint Inspector
# Enforces AGENTS.md §1.3 & §2.3:
#   - Standby RAM (RSS / Physical Footprint) <= 15.0 MB (15360 KB)
#   - Standby CPU < 0.1%
#   - Standby Thread Count <= 2
#   - Standby Wakeups < 3.0 wakeups/s
#   - Optional macOS leaks(1) zero-leak verification
#
# Usage:
#   scripts/check_sla_footprint.sh --self-test
#   scripts/check_sla_footprint.sh --pid <PID> [--sample-seconds 5] [--check-leaks]
#   scripts/check_sla_footprint.sh --process zb-agent [--sample-seconds 5]

MAX_RAM_MB="15.0"
MAX_CPU_PCT="0.1"
MAX_THREADS="2"
MAX_WAKEUPS_PER_SEC="3.0"

MODE="live"
TARGET_PID=""
PROCESS_NAME="zb-agent"
SAMPLE_SECONDS="5"
CHECK_LEAKS="0"

usage() {
    cat <<'EOF'
Usage: check_sla_footprint.sh [OPTIONS]
  --self-test              Run deterministic parser and SLA threshold self-tests
  --pid <PID>              Inspect specific process ID
  --process <NAME>         Inspect process by exact name (default: zb-agent)
  --sample-seconds <SEC>   Sampling window for wakeups/CPU (default: 5)
  --check-leaks            Run macOS leaks(1) check if available
  -h, --help               Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --self-test)
            MODE="self-test"
            shift
            ;;
        --pid)
            TARGET_PID="$2"
            shift 2
            ;;
        --process)
            PROCESS_NAME="$2"
            shift 2
            ;;
        --sample-seconds)
            SAMPLE_SECONDS="$2"
            shift 2
            ;;
        --check-leaks)
            CHECK_LEAKS="1"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "[sla] ERROR: Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

evaluate_sla() {
    local ram_mb="$1"
    local cpu_pct="$2"
    local threads="$3"
    local wakeups_per_sec="$4"
    local leaks_count="${5:-0}"

    python3 - "${ram_mb}" "${cpu_pct}" "${threads}" "${wakeups_per_sec}" "${leaks_count}" \
        "${MAX_RAM_MB}" "${MAX_CPU_PCT}" "${MAX_THREADS}" "${MAX_WAKEUPS_PER_SEC}" <<'PY'
import sys

ram_mb = float(sys.argv[1])
cpu_pct = float(sys.argv[2])
threads = int(sys.argv[3])
wakeups = float(sys.argv[4])
leaks = int(sys.argv[5])

max_ram = float(sys.argv[6])
max_cpu = float(sys.argv[7])
max_threads = int(sys.argv[8])
max_wakeups = float(sys.argv[9])

failures = []
if ram_mb > max_ram:
    failures.append(f"RAM {ram_mb:.2f} MB > {max_ram:.2f} MB")
if cpu_pct >= max_cpu:
    failures.append(f"CPU {cpu_pct:.3f}% >= {max_cpu:.3f}%")
if threads > max_threads:
    failures.append(f"Threads {threads} > {max_threads}")
if wakeups >= max_wakeups:
    failures.append(f"Wakeups {wakeups:.2f}/s >= {max_wakeups:.2f}/s")
if leaks > 0:
    failures.append(f"Memory leaks detected: {leaks}")

status = "PASS" if not failures else "FAIL"
print(
    f"[sla] {status} | RAM={ram_mb:.2f}MB (<={max_ram:.1f}MB) | "
    f"CPU={cpu_pct:.3f}% (<{max_cpu:.1f}%) | "
    f"Threads={threads} (<={max_threads}) | "
    f"Wakeups={wakeups:.2f}/s (<{max_wakeups:.1f}/s) | "
    f"Leaks={leaks}"
)
if failures:
    for item in failures:
        print(f"[sla] VIOLATION: {item}", file=sys.stderr)
    sys.exit(1)
PY
}

parse_footprint_phys_mb() {
    local text="$1"
    python3 - "${text}" <<'PY'
import re
import sys

text = sys.argv[1]
m = re.search(r"phys_footprint:\s*([0-9]+(?:\.[0-9]+)?)\s*([KMG]?B)", text, re.IGNORECASE)
if not m:
    sys.exit(1)
val = float(m.group(1))
unit = m.group(2).upper()
scale = {"B": 1.0 / (1024 * 1024), "KB": 1.0 / 1024.0, "MB": 1.0, "GB": 1024.0}
print(f"{val * scale[unit]:.3f}")
PY
}

run_self_test() {
    echo "[sla] Running standby SLA footprint self-test..."

    # Test 1: footprint output parser
    local parsed_mb
    parsed_mb="$(parse_footprint_phys_mb "zb-agent [1234]: 64-bit    phys_footprint: 11264 KB")"
    if [[ "${parsed_mb}" != "11.000" ]]; then
        echo "[sla] SELF-TEST FAILED: expected 11.000 MB from footprint parser, got ${parsed_mb}" >&2
        exit 1
    fi

    # Test 2: Passing standby metrics (within all AGENTS.md §2.3 budgets)
    evaluate_sla "12.40" "0.04" "2" "1.20" "0"

    # Test 3: RAM breach (> 15 MB) must fail
    if evaluate_sla "15.80" "0.04" "2" "1.20" "0" >/dev/null 2>&1; then
        echo "[sla] SELF-TEST FAILED: RAM breach was not rejected" >&2
        exit 1
    fi

    # Test 4: CPU breach (>= 0.1%) must fail
    if evaluate_sla "11.00" "0.15" "2" "1.20" "0" >/dev/null 2>&1; then
        echo "[sla] SELF-TEST FAILED: CPU breach was not rejected" >&2
        exit 1
    fi

    # Test 5: Thread count breach (> 2) must fail
    if evaluate_sla "11.00" "0.02" "4" "1.20" "0" >/dev/null 2>&1; then
        echo "[sla] SELF-TEST FAILED: Thread breach was not rejected" >&2
        exit 1
    fi

    # Test 6: Wakeups breach (>= 3/s) must fail
    if evaluate_sla "11.00" "0.02" "2" "3.50" "0" >/dev/null 2>&1; then
        echo "[sla] SELF-TEST FAILED: Wakeup breach was not rejected" >&2
        exit 1
    fi

    # Test 7: Leak breach (> 0) must fail
    if evaluate_sla "11.00" "0.02" "2" "1.00" "1" >/dev/null 2>&1; then
        echo "[sla] SELF-TEST FAILED: Leak breach was not rejected" >&2
        exit 1
    fi

    echo "[sla] SELF-TEST PASSED: all parser and threshold assertions verified."
}

inspect_live_process() {
    local pid="${TARGET_PID}"
    if [[ -z "${pid}" ]]; then
        pid="$(pgrep -x "${PROCESS_NAME}" | head -n 1 || true)"
    fi
    if [[ -z "${pid}" ]]; then
        echo "[sla] ERROR: Target process '${PROCESS_NAME}' is not running." >&2
        exit 1
    fi
    if ! kill -0 "${pid}" 2>/dev/null; then
        echo "[sla] ERROR: PID ${pid} does not exist or is not accessible." >&2
        exit 1
    fi

    local os_name
    os_name="$(uname -s)"

    local ram_mb="0.0"
    local cpu_pct="0.0"
    local threads="1"
    local wakeups="0.0"
    local leaks_count="0"

    if [[ "${os_name}" == "Darwin" ]]; then
        local rss_kb
        rss_kb="$(ps -o rss= -p "${pid}" | tr -d ' ')"
        cpu_pct="$(ps -o %cpu= -p "${pid}" | tr -d ' ')"
        threads="$(ps -M -p "${pid}" | tail -n +2 | wc -l | tr -d ' ')"

        if command -v footprint >/dev/null 2>&1; then
            local fp_out
            fp_out="$(footprint -p "${pid}" 2>/dev/null || true)"
            if [[ -n "${fp_out}" ]]; then
                ram_mb="$(parse_footprint_phys_mb "${fp_out}" 2>/dev/null || awk "BEGIN { printf \"%.3f\", ${rss_kb} / 1024.0 }")"
            else
                ram_mb="$(awk "BEGIN { printf \"%.3f\", ${rss_kb} / 1024.0 }")"
            fi
        else
            ram_mb="$(awk "BEGIN { printf \"%.3f\", ${rss_kb} / 1024.0 }")"
        fi

        if command -v top >/dev/null 2>&1; then
            local top_line
            top_line="$(top -l 2 -s "${SAMPLE_SECONDS}" -pid "${pid}" -stats pid,idlew 2>/dev/null | grep -E "^[[:space:]]*${pid}[[:space:]]+" | tail -n 1 || true)"
            local idlew
            idlew="$(echo "${top_line}" | awk '{print $2}' | tr -dc '0-9.' || true)"
            if [[ -n "${idlew}" ]]; then
                wakeups="$(awk "BEGIN { printf \"%.2f\", ${idlew} / ${SAMPLE_SECONDS}.0 }")"
            fi
        fi

        if [[ "${CHECK_LEAKS}" == "1" ]] && command -v leaks >/dev/null 2>&1; then
            local leaks_out
            leaks_out="$(leaks "${pid}" 2>&1 || true)"
            if echo "${leaks_out}" | grep -qE "0 leaks for 0 total leaked bytes"; then
                leaks_count="0"
            else
                leaks_count="$(echo "${leaks_out}" | grep -oE "[0-9]+ leaks for" | head -n 1 | awk '{print $1}' || echo "1")"
            fi
        fi
    else
        local rss_kb
        rss_kb="$(awk '/^VmRSS:/ {print $2}' "/proc/${pid}/status")"
        threads="$(awk '/^Threads:/ {print $2}' "/proc/${pid}/status")"
        cpu_pct="$(ps -o %cpu= -p "${pid}" | tr -d ' ')"
        ram_mb="$(awk "BEGIN { printf \"%.3f\", ${rss_kb} / 1024.0 }")"

        local csw1 csw2
        csw1="$(awk '/^voluntary_ctxt_switches:/ {print $2}' "/proc/${pid}/status")"
        sleep "${SAMPLE_SECONDS}"
        csw2="$(awk '/^voluntary_ctxt_switches:/ {print $2}' "/proc/${pid}/status")"
        wakeups="$(awk "BEGIN { printf \"%.2f\", (${csw2} - ${csw1}) / ${SAMPLE_SECONDS}.0 }")"
    fi

    evaluate_sla "${ram_mb}" "${cpu_pct}" "${threads}" "${wakeups}" "${leaks_count}"
}

if [[ "${MODE}" == "self-test" ]]; then
    run_self_test
else
    inspect_live_process
fi
