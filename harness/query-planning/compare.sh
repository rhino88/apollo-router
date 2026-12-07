#!/usr/bin/env bash
set -Eeuo pipefail

# Interleaved A/B query-planning comparison harness for Apollo Router.
#
# Usage:
#   ./harness/query-planning/compare.sh <baseline-bin> <candidate-bin> [profile] [mode]
#
# Arguments:
#   baseline-bin   Path to baseline router binary, or label=/path/to/binary
#   candidate-bin  Path to candidate router binary, or label=/path/to/binary
#   profile        classic | incremental | <path.yaml> (default: classic)
#   mode           planning | planning-large (default: planning)
#
# Environment variables:
#   ROUNDS            Number of interleaved A/B rounds (default: 3)
#   ALTERNATE_ORDER   on | off — alternate A,B / B,A order per round to cancel drift (default: on)
#   COOLDOWN_SECONDS  Pause between runs to reduce thermal carryover (default: 3)
#   BASELINE_NAME     Override label for baseline (default: baseline, or label= prefix)
#   CANDIDATE_NAME    Override label for candidate (default: candidate, or label= prefix)
#   RESULTS_DIR       Output directory (default: harness/query-planning/results/ab-<timestamp>-...)
#   (All run.sh env vars — DEDUPE, SUBGRAPH_DELAY_MS, PLANNING_ITERATIONS,
#    PLANNING_WARMUP_ITERATIONS, PLAN_TRACE_DELAY_MS, PLAN_TRACE_RUNS,
#    ROUTER_PORT, SUBGRAPHS_PORT, etc. — are passed through.)

usage() {
  sed -n '4,/^$/p' "$0" | sed 's/^# \{0,1\}//'
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" || $# -lt 2 ]]; then
  usage
  exit $([[ "${1:-}" == "-h" || "${1:-}" == "--help" ]] && echo 0 || echo 1)
fi

HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

parse_arm() {
  local raw="$1"
  local default_label="$2"
  if [[ "$raw" == *"="* ]]; then
    echo "${raw%%=*}" "${raw#*=}"
  else
    echo "$default_label" "$raw"
  fi
}

read -r PARSED_BASE_NAME BASELINE_BIN <<< "$(parse_arm "$1" "baseline")"
read -r PARSED_CAND_NAME CANDIDATE_BIN <<< "$(parse_arm "$2" "candidate")"

BASELINE_NAME="${BASELINE_NAME:-$PARSED_BASE_NAME}"
CANDIDATE_NAME="${CANDIDATE_NAME:-$PARSED_CAND_NAME}"
PROFILE="${3:-classic}"
MODE="${4:-planning}"

ROUNDS="${ROUNDS:-3}"
ALTERNATE_ORDER="${ALTERNATE_ORDER:-on}"
COOLDOWN_SECONDS="${COOLDOWN_SECONDS:-3}"
DEDUPE="${DEDUPE:-on}"
SUBGRAPH_DELAY_MS="${SUBGRAPH_DELAY_MS:-0}"
SUBGRAPHS_PORT="${SUBGRAPHS_PORT:-4200}"

if [[ "$BASELINE_NAME" == "$CANDIDATE_NAME" ]]; then
  echo "Error: baseline and candidate labels must differ (both are '$BASELINE_NAME')." >&2
  exit 1
fi

for bin in "$BASELINE_BIN" "$CANDIDATE_BIN"; do
  if [[ ! -x "$bin" ]]; then
    echo "Error: router binary not found or not executable: $bin" >&2
    exit 1
  fi
done

case "$MODE" in
  planning|planning-large) ;;
  *)
    echo "Error: unknown mode '$MODE'. Expected: planning | planning-large" >&2
    exit 1
    ;;
esac

SUBGRAPHS_BIN="$HARNESS_DIR/target/release/subgraphs"
REPORT_BIN="$HARNESS_DIR/target/release/report"
if [[ "${SKIP_BUILD:-0}" != "1" || ! -x "$SUBGRAPHS_BIN" || ! -x "$REPORT_BIN" ]]; then
  echo "Building query-planning harness binaries (subgraphs, report)..."
  cargo build --release --manifest-path "$HARNESS_DIR/Cargo.toml"
fi

RUN_ID="ab-$(date +%Y%m%d-%H%M%S)-${PROFILE##*/}-${MODE}-dedupe-${DEDUPE}"
RUN_ID="${RUN_ID%.yaml}"
RESULTS_DIR="${RESULTS_DIR:-$HARNESS_DIR/results/$RUN_ID}"
mkdir -p "$RESULTS_DIR"

SUBGRAPHS_PID=""
cleanup() {
  if [[ -n "${SUBGRAPHS_PID:-}" ]] && kill -0 "$SUBGRAPHS_PID" 2>/dev/null; then
    kill -TERM "$SUBGRAPHS_PID" 2>/dev/null || true
    sleep 0.5
    kill -KILL "$SUBGRAPHS_PID" 2>/dev/null || true
    wait "$SUBGRAPHS_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

if ! curl -fsS --max-time 1 "http://127.0.0.1:${SUBGRAPHS_PORT}/health" >/dev/null 2>&1; then
  echo "Starting shared mock subgraphs server on http://127.0.0.1:${SUBGRAPHS_PORT} (delay=${SUBGRAPH_DELAY_MS}ms)..."
  HOST="127.0.0.1" \
  PORT="$SUBGRAPHS_PORT" \
  SUBGRAPH_DELAY_MS="$SUBGRAPH_DELAY_MS" \
  LARGE_GRAPH_SUBGRAPHS_DIR="$HARNESS_DIR/fixtures/large/subgraphs" \
    "$SUBGRAPHS_BIN" >"$RESULTS_DIR/subgraphs.log" 2>&1 &
  SUBGRAPHS_PID=$!

  for _ in $(seq 1 120); do
    if ! kill -0 "$SUBGRAPHS_PID" 2>/dev/null; then
      echo "Error: mock subgraphs server exited unexpectedly. Log:" >&2
      cat "$RESULTS_DIR/subgraphs.log" >&2
      exit 1
    fi
    if curl -fsS --max-time 1 "http://127.0.0.1:${SUBGRAPHS_PORT}/health" >/dev/null 2>&1; then
      break
    fi
    sleep 0.25
  done
fi

run_arm() {
  local round="$1"
  local arm_name="$2"
  local arm_bin="$3"
  local round_dir="$RESULTS_DIR/round-${round}"
  mkdir -p "$round_dir"

  echo ""
  echo ">>> Round ${round}/${ROUNDS} | Arm: ${arm_name} (${arm_bin})"
  ROUTER_BIN="$arm_bin" \
  PROFILE_LABEL="$arm_name" \
  RESULTS_DIR="$round_dir" \
  DEDUPE="$DEDUPE" \
  SUBGRAPH_DELAY_MS="$SUBGRAPH_DELAY_MS" \
  SUBGRAPHS_PORT="$SUBGRAPHS_PORT" \
  REUSE_SUBGRAPHS=1 \
  SKIP_BUILD=1 \
    "$HARNESS_DIR/run.sh" "$PROFILE" "$MODE"
}

for round in $(seq 1 "$ROUNDS"); do
  if [[ "$ALTERNATE_ORDER" == "on" && $((round % 2)) -eq 0 ]]; then
    run_arm "$round" "$CANDIDATE_NAME" "$CANDIDATE_BIN"
    (( COOLDOWN_SECONDS > 0 )) && sleep "$COOLDOWN_SECONDS"
    run_arm "$round" "$BASELINE_NAME" "$BASELINE_BIN"
  else
    run_arm "$round" "$BASELINE_NAME" "$BASELINE_BIN"
    (( COOLDOWN_SECONDS > 0 )) && sleep "$COOLDOWN_SECONDS"
    run_arm "$round" "$CANDIDATE_NAME" "$CANDIDATE_BIN"
  fi
  if (( round < ROUNDS && COOLDOWN_SECONDS > 0 )); then
    sleep "$COOLDOWN_SECONDS"
  fi
done

echo ""
echo "============================================================"
echo "A/B Query Planning Comparison (${PROFILE} | ${MODE} | dedupe=${DEDUPE} | rounds=${ROUNDS})"
echo "  ${BASELINE_NAME}: ${BASELINE_BIN}"
echo "  ${CANDIDATE_NAME}: ${CANDIDATE_BIN}"
echo "============================================================"
echo ""

if [[ "$MODE" == "planning-large" ]]; then
  "$REPORT_BIN" compare-planning "$RESULTS_DIR" "$BASELINE_NAME" "$CANDIDATE_NAME" large
else
  "$REPORT_BIN" compare-planning "$RESULTS_DIR" "$BASELINE_NAME" "$CANDIDATE_NAME" default
fi

echo ""
echo "Results saved to: $RESULTS_DIR"
