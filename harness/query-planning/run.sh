#!/usr/bin/env bash
set -Eeuo pipefail

# Apollo Router query planning & plan-quality benchmark harness.
#
# Usage:
#   ./harness/query-planning/run.sh <profile|all> [planning|planning-large]
#
# Profiles:
#   classic        Classic query planner (incremental_planner.enabled: false)
#   incremental    Incremental (BULB) query planner (incremental_planner.enabled: true)
#   all            Run all built-in profiles and print a side-by-side comparison
#   <path.yaml>    Any custom Apollo Router YAML config file
#
# Modes:
#   planning        Paired cold - warm planning latency + plan quality (4 subgraphs, default)
#   planning-large  Paired cold - warm planning latency + plan quality (80 subgraphs)
#
# Environment variables:
#   ROUTER_BIN                 Path to router binary (default: <repo>/target/release/router)
#   PROFILE_LABEL              Optional output directory label (default: profile name)
#   DEDUPE                     on | off (default: on)
#   SUBGRAPH_DELAY_MS          Simulated per-request subgraph latency in ms (default: 0)
#   PLANNING_ITERATIONS        Measured iterations per query tier (default: 1000 / 200)
#   PLANNING_WARMUP_ITERATIONS Warmup iterations per query tier (default: 50)
#   PLAN_TRACE_DELAY_MS        Subgraph delay during plan tracing in ms (default: 50)
#   PLAN_TRACE_RUNS            Number of trace runs per tier, keeps shallowest (default: 3)
#   ROUTER_PORT                Apollo Router HTTP port (default: 4000)
#   SUBGRAPHS_PORT             Mock subgraphs HTTP port (default: 4200)
#   GATEWAY_CPUSET             Optional Linux taskset CPU list for router
#   LOAD_CPUSET                Optional Linux taskset CPU list for k6
#   RESULTS_DIR                Output directory (default: harness/query-planning/results/<run-id>)
#   REUSE_SUBGRAPHS            Set to 1 to reuse an already-running subgraphs server even with SUBGRAPH_DELAY_MS > 0
#   SKIP_BUILD                 Set to 1 to skip building harness binaries

usage() {
  sed -n '4,/^$/p' "$0" | sed 's/^# \{0,1\}//'
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" || $# -lt 1 ]]; then
  usage
  exit $([[ "${1:-}" == "-h" || "${1:-}" == "--help" ]] && echo 0 || echo 1)
fi

HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HARNESS_DIR/../.." && pwd)"

PROFILE_ARG="$1"
MODE_ARG="${2:-planning}"

case "$MODE_ARG" in
  planning|planning-large) ;;
  *)
    echo "Error: unknown mode '$MODE_ARG'. Expected: planning | planning-large" >&2
    exit 1
    ;;
esac

command -v k6 >/dev/null 2>&1 || { echo "Error: k6 is required (install via 'brew install k6')." >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "Error: curl is required." >&2; exit 1; }
command -v cargo >/dev/null 2>&1 || { echo "Error: cargo is required." >&2; exit 1; }

ROUTER_BIN="${ROUTER_BIN:-$REPO_ROOT/target/release/router}"
DEDUPE="${DEDUPE:-on}"
SUBGRAPH_DELAY_MS="${SUBGRAPH_DELAY_MS:-0}"
ROUTER_PORT="${ROUTER_PORT:-4000}"
SUBGRAPHS_PORT="${SUBGRAPHS_PORT:-4200}"

case "$DEDUPE" in
  on|true) DEDUPE_BOOL="true"; DEDUPE_LABEL="on" ;;
  off|false) DEDUPE_BOOL="false"; DEDUPE_LABEL="off" ;;
  *)
    echo "Error: DEDUPE must be 'on' or 'off' (got '$DEDUPE')." >&2
    exit 1
    ;;
esac

if [[ ! -x "$ROUTER_BIN" ]]; then
  echo "Router binary not found at $ROUTER_BIN; building release binary..."
  cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml" --bin router
fi

SUBGRAPHS_BIN="$HARNESS_DIR/target/release/subgraphs"
REPORT_BIN="$HARNESS_DIR/target/release/report"
if [[ "${SKIP_BUILD:-0}" != "1" || ! -x "$SUBGRAPHS_BIN" || ! -x "$REPORT_BIN" ]]; then
  echo "Building query-planning harness binaries (subgraphs, report)..."
  cargo build --release --manifest-path "$HARNESS_DIR/Cargo.toml"
fi

HAS_SETSID=false
command -v setsid >/dev/null 2>&1 && HAS_SETSID=true
HAS_TASKSET=false
command -v taskset >/dev/null 2>&1 && HAS_TASKSET=true

maybe_taskset() {
  local cpus="$1"
  shift
  if $HAS_TASKSET && [[ -n "${cpus:-}" ]]; then
    taskset -c "$cpus" "$@"
  else
    "$@"
  fi
}

RUN_ID="$(date +%Y%m%d-%H%M%S)-${MODE_ARG}-dedupe-${DEDUPE_LABEL}"
if [[ "$SUBGRAPH_DELAY_MS" != "0" ]]; then
  RUN_ID="${RUN_ID}-delay-${SUBGRAPH_DELAY_MS}ms"
fi
RESULTS_DIR="${RESULTS_DIR:-$HARNESS_DIR/results/$RUN_ID}"
mkdir -p "$RESULTS_DIR"

SUBGRAPHS_PID=""
ROUTER_PID=""
ROUTER_PGID=""

stop_router() {
  if [[ -n "${ROUTER_PID:-}" ]] && kill -0 "$ROUTER_PID" 2>/dev/null; then
    if [[ -n "${ROUTER_PGID:-}" ]]; then
      kill -TERM "-$ROUTER_PGID" 2>/dev/null || true
      sleep 1
      kill -KILL "-$ROUTER_PGID" 2>/dev/null || true
    else
      pkill -P "$ROUTER_PID" 2>/dev/null || true
      kill -TERM "$ROUTER_PID" 2>/dev/null || true
      sleep 1
      kill -KILL "$ROUTER_PID" 2>/dev/null || true
    fi
    wait "$ROUTER_PID" 2>/dev/null || true
  fi
  ROUTER_PID=""
  ROUTER_PGID=""
}

cleanup() {
  stop_router
  if [[ -n "${SUBGRAPHS_PID:-}" ]] && kill -0 "$SUBGRAPHS_PID" 2>/dev/null; then
    kill -TERM "$SUBGRAPHS_PID" 2>/dev/null || true
    sleep 0.5
    kill -KILL "$SUBGRAPHS_PID" 2>/dev/null || true
    wait "$SUBGRAPHS_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

ensure_subgraphs() {
  if curl -fsS --max-time 1 "http://127.0.0.1:${SUBGRAPHS_PORT}/health" >/dev/null 2>&1; then
    if [[ "$SUBGRAPH_DELAY_MS" != "0" && "${REUSE_SUBGRAPHS:-0}" != "1" ]]; then
      echo "Error: a server is already listening on port $SUBGRAPHS_PORT; stop it or pick another SUBGRAPHS_PORT to apply SUBGRAPH_DELAY_MS=$SUBGRAPH_DELAY_MS." >&2
      exit 1
    fi
    echo "Using existing mock subgraphs server on http://127.0.0.1:${SUBGRAPHS_PORT}"
    return
  fi

  echo "Starting mock subgraphs server on http://127.0.0.1:${SUBGRAPHS_PORT} (delay=${SUBGRAPH_DELAY_MS}ms)..."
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
      return
    fi
    sleep 0.25
  done

  echo "Error: mock subgraphs server did not become ready in time." >&2
  cat "$RESULTS_DIR/subgraphs.log" >&2
  exit 1
}

render_supergraph() {
  local src="$1"
  local dst="$2"
  sed "s|http://127\.0\.0\.1:4200|http://127.0.0.1:${SUBGRAPHS_PORT}|g" "$src" > "$dst"
}

render_router_config() {
  local src="$1"
  local dst="$2"
  sed -e "s|listen: .*|listen: 127.0.0.1:${ROUTER_PORT}|g" \
      -e "s|deduplicate_query: .*|deduplicate_query: ${DEDUPE_BOOL}|g" \
      "$src" > "$dst"
}

run_profile() {
  local profile_name="$1"
  local profile_cfg="$2"
  local out_name="${PROFILE_LABEL:-$profile_name}"
  local profile_dir="$RESULTS_DIR/$out_name"
  mkdir -p "$profile_dir"

  local supergraph_src="$HARNESS_DIR/fixtures/small/supergraph.graphql"
  local planning_scenario="default"
  if [[ "$MODE_ARG" == "planning-large" ]]; then
    supergraph_src="$HARNESS_DIR/fixtures/large/supergraph.graphql"
    planning_scenario="large"
  fi

  local supergraph_file="$profile_dir/supergraph.graphql"
  local config_file="$profile_dir/router.yaml"
  render_supergraph "$supergraph_src" "$supergraph_file"
  render_router_config "$profile_cfg" "$config_file"

  echo ""
  echo "============================================================"
  echo "Profile: $profile_name | Mode: $MODE_ARG | Dedupe: $DEDUPE_LABEL | Subgraph delay: ${SUBGRAPH_DELAY_MS}ms"
  echo "============================================================"

  local start_cmd=("$ROUTER_BIN" "-s" "$supergraph_file" "-c" "$config_file" "--log" "warn")
  if $HAS_TASKSET && [[ -n "${GATEWAY_CPUSET:-}" ]]; then
    start_cmd=("taskset" "-c" "$GATEWAY_CPUSET" "${start_cmd[@]}")
  fi
  if $HAS_SETSID; then
    start_cmd=("setsid" "${start_cmd[@]}")
  fi

  "${start_cmd[@]}" >"$profile_dir/router.log" 2>&1 &
  ROUTER_PID=$!
  if $HAS_SETSID; then
    ROUTER_PGID="$(ps -o pgid= -p "$ROUTER_PID" 2>/dev/null | tr -d ' ' || true)"
  fi

  local ready=false
  for _ in $(seq 1 120); do
    if ! kill -0 "$ROUTER_PID" 2>/dev/null; then
      echo "Error: Apollo Router exited unexpectedly for profile '$profile_name'. Log:" >&2
      cat "$profile_dir/router.log" >&2
      exit 1
    fi
    if curl -fsS --max-time 1 -H 'Content-Type: application/json' \
      -d '{"query":"{ __typename }"}' "http://127.0.0.1:${ROUTER_PORT}/graphql" >/dev/null 2>&1; then
      ready=true
      break
    fi
    sleep 0.25
  done

  if ! $ready; then
    echo "Error: Apollo Router did not become ready in time for profile '$profile_name'. Log:" >&2
    cat "$profile_dir/router.log" >&2
    exit 1
  fi

  local gateway_endpoint="http://127.0.0.1:${ROUTER_PORT}/graphql"
  local subgraphs_endpoint="http://127.0.0.1:${SUBGRAPHS_PORT}"

  echo "Running k6 planning benchmark ($planning_scenario)..."
  maybe_taskset "${LOAD_CPUSET:-}" k6 run --quiet \
    -e SUMMARY_PATH="$profile_dir" \
    -e GATEWAY_ENDPOINT="$gateway_endpoint" \
    -e SUBGRAPHS_ENDPOINT="$subgraphs_endpoint" \
    -e PLANNING_SCENARIO="$planning_scenario" \
    "$HARNESS_DIR/k6/planning.js"

  stop_router
  echo ""
  "$REPORT_BIN" planning-report "$profile_dir" "$planning_scenario"
}

ensure_subgraphs

PROFILES=()
if [[ "$PROFILE_ARG" == "all" ]]; then
  PROFILES=("classic" "incremental")
else
  PROFILES=("$PROFILE_ARG")
fi

for p in "${PROFILES[@]}"; do
  if [[ -f "$p" ]]; then
    name="$(basename "$p" .yaml)"
    run_profile "$name" "$p"
  elif [[ -f "$HARNESS_DIR/profiles/${p}.yaml" ]]; then
    run_profile "$p" "$HARNESS_DIR/profiles/${p}.yaml"
  else
    echo "Error: unknown profile '$p'. Expected one of: classic, incremental, all, or a YAML file path." >&2
    exit 1
  fi
done

if (( ${#PROFILES[@]} > 1 )); then
  echo ""
  echo "============================================================"
  echo "Combined summary ($MODE_ARG | dedupe=$DEDUPE_LABEL | delay=${SUBGRAPH_DELAY_MS}ms)"
  echo "============================================================"
  echo ""
  if [[ "$MODE_ARG" == "planning-large" ]]; then
    "$REPORT_BIN" planning-summary "$RESULTS_DIR" large
  else
    "$REPORT_BIN" planning-summary "$RESULTS_DIR" default
  fi
fi

echo ""
echo "Results saved to: $RESULTS_DIR"
