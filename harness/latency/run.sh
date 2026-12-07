#!/usr/bin/env bash
set -Eeuo pipefail

# Apollo Router latency & resource-efficiency profiling harness.
#
# Usage:
#   ./harness/latency/run.sh <profile|all> <mode>
#
# Profiles:
#   classic        Classic query planner (incremental_planner.enabled: false)
#   incremental    Incremental (BULB) query planner (incremental_planner.enabled: true)
#   all            Run all built-in profiles and print a side-by-side comparison
#   <path.yaml>    Any custom Apollo Router YAML config file
#
# Modes:
#   constant       Constant load throughput & latency (4 subgraphs, default 50 VUs)
#   stress         Ramping load 0 -> 50 -> 500 -> 50 VUs (4 subgraphs)
#
# Environment variables:
#   ROUTER_BIN         Path to router binary (default: <repo>/target/release/router)
#   PROFILE_LABEL      Optional output directory label (default: profile name)
#   DEDUPE             on | off (default: on)
#   ALLOC_METRICS      on | off — enable Prometheus scrape for per-request alloc & jemalloc stats (default: on)
#   SUBGRAPH_DELAY_MS  Simulated per-request subgraph latency in ms (default: 0)
#   WARMUP_SECONDS     Warmup duration for constant/stress (default: 15)
#   MEASURE_SECONDS    Measurement duration for constant/stress (default: 60)
#   BENCH_VUS          VU count for constant/stress (default: 50 / 500)
#   ROUTER_PORT        Apollo Router HTTP port (default: 4000)
#   PROMETHEUS_PORT    Apollo Router Prometheus metrics port when ALLOC_METRICS=on (default: 9090)
#   SUBGRAPHS_PORT     Mock subgraphs HTTP port (default: 4200)
#   K6_API_PORT        k6 REST API port (default: 6565)
#   GATEWAY_CPUSET     Optional Linux taskset CPU list for router
#   LOAD_CPUSET        Optional Linux taskset CPU list for k6
#   RESULTS_DIR        Output directory (default: harness/latency/results/<run-id>)
#   REUSE_SUBGRAPHS    Set to 1 to reuse an already-running subgraphs server even with SUBGRAPH_DELAY_MS > 0
#   SKIP_BUILD         Set to 1 to skip building harness binaries

usage() {
  sed -n '4,/^$/p' "$0" | sed 's/^# \{0,1\}//'
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" || $# -lt 2 ]]; then
  usage
  exit $([[ "${1:-}" == "-h" || "${1:-}" == "--help" ]] && echo 0 || echo 1)
fi

HARNESS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HARNESS_DIR/../.." && pwd)"

PROFILE_ARG="$1"
MODE_ARG="$2"

case "$MODE_ARG" in
  constant|stress) ;;
  *)
    echo "Error: unknown mode '$MODE_ARG'. Expected: constant | stress" >&2
    exit 1
    ;;
esac

command -v k6 >/dev/null 2>&1 || { echo "Error: k6 is required (install via 'brew install k6')." >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "Error: curl is required." >&2; exit 1; }
command -v cargo >/dev/null 2>&1 || { echo "Error: cargo is required." >&2; exit 1; }

ROUTER_BIN="${ROUTER_BIN:-$REPO_ROOT/target/release/router}"
DEDUPE="${DEDUPE:-on}"
ALLOC_METRICS="${ALLOC_METRICS:-on}"
SUBGRAPH_DELAY_MS="${SUBGRAPH_DELAY_MS:-0}"
WARMUP_SECONDS="${WARMUP_SECONDS:-15}"
MEASURE_SECONDS="${MEASURE_SECONDS:-60}"
ROUTER_PORT="${ROUTER_PORT:-4000}"
PROMETHEUS_PORT="${PROMETHEUS_PORT:-9090}"
SUBGRAPHS_PORT="${SUBGRAPHS_PORT:-4200}"
K6_API_PORT="${K6_API_PORT:-6565}"
K6_API_ADDR="127.0.0.1:${K6_API_PORT}"

case "$DEDUPE" in
  on|true) DEDUPE_BOOL="true"; DEDUPE_LABEL="on" ;;
  off|false) DEDUPE_BOOL="false"; DEDUPE_LABEL="off" ;;
  *)
    echo "Error: DEDUPE must be 'on' or 'off' (got '$DEDUPE')." >&2
    exit 1
    ;;
esac

case "$ALLOC_METRICS" in
  on|true) ALLOC_METRICS_ON=true ;;
  off|false) ALLOC_METRICS_ON=false ;;
  *)
    echo "Error: ALLOC_METRICS must be 'on' or 'off' (got '$ALLOC_METRICS')." >&2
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
  echo "Building latency harness binaries (subgraphs, report)..."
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
MONITOR_PID=""

stop_router() {
  if [[ -n "${MONITOR_PID:-}" ]] && kill -0 "$MONITOR_PID" 2>/dev/null; then
    kill "$MONITOR_PID" 2>/dev/null || true
    wait "$MONITOR_PID" 2>/dev/null || true
  fi
  MONITOR_PID=""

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

  if $ALLOC_METRICS_ON; then
    if ! grep -q '^telemetry:' "$dst"; then
      cat >> "$dst" <<EOF
telemetry:
  exporters:
    metrics:
      prometheus:
        enabled: true
        listen: 127.0.0.1:${PROMETHEUS_PORT}
        path: /metrics
EOF
    fi
  fi
}

run_profile() {
  local profile_name="$1"
  local profile_cfg="$2"
  local out_name="${PROFILE_LABEL:-$profile_name}"
  local profile_dir="$RESULTS_DIR/$out_name"
  mkdir -p "$profile_dir"

  local supergraph_src="$HARNESS_DIR/fixtures/small/supergraph.graphql"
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

  if (( WARMUP_SECONDS > 0 )); then
    echo "Warmup (${WARMUP_SECONDS}s)..."
    maybe_taskset "${LOAD_CPUSET:-}" k6 run --quiet \
      -e GATEWAY_ENDPOINT="$gateway_endpoint" \
      -e MODE="constant" \
      -e BENCH_OVER_TIME="${WARMUP_SECONDS}s" \
      "$HARNESS_DIR/k6/throughput.js" >/dev/null
  fi

  local monitor_opts=()
  local proc_spec=""
  if [[ -n "$ROUTER_PGID" ]]; then
    monitor_opts=("-g" "$ROUTER_PGID")
    proc_spec="pgid:${ROUTER_PGID}"
  else
    monitor_opts=("-p" "$ROUTER_PID")
    proc_spec="pid:${ROUTER_PID}"
  fi

  if $ALLOC_METRICS_ON; then
    curl -fsS --max-time 2 "http://127.0.0.1:${PROMETHEUS_PORT}/metrics" >"$profile_dir/metrics_before.prom" 2>/dev/null || true
  fi

  "$REPORT_BIN" snapshot-proc "$proc_spec" "$profile_dir/proc_before.json"

  "$HARNESS_DIR/monitor.sh" "${monitor_opts[@]}" \
    -k "$K6_API_ADDR" -o "$profile_dir/data.csv" -i "0.2" >/dev/null 2>&1 &
  MONITOR_PID=$!

  echo "Measuring $MODE_ARG load (${MEASURE_SECONDS}s)..."
  maybe_taskset "${LOAD_CPUSET:-}" k6 run --quiet \
    --address "$K6_API_ADDR" \
    -e SUMMARY_PATH="$profile_dir" \
    -e GATEWAY_ENDPOINT="$gateway_endpoint" \
    -e MODE="$MODE_ARG" \
    -e BENCH_OVER_TIME="${MEASURE_SECONDS}s" \
    "$HARNESS_DIR/k6/throughput.js"

  "$REPORT_BIN" snapshot-proc "$proc_spec" "$profile_dir/proc_after.json"

  if $ALLOC_METRICS_ON; then
    # Allow jemalloc's 500ms epoch-advance loop to refresh gauges before scraping.
    sleep 0.6
    curl -fsS --max-time 2 "http://127.0.0.1:${PROMETHEUS_PORT}/metrics" >"$profile_dir/metrics_after.prom" 2>/dev/null || true
  fi

  stop_router
  echo ""
  "$REPORT_BIN" report "$profile_dir"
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
  "$REPORT_BIN" summary "$RESULTS_DIR"
fi

echo ""
echo "Results saved to: $RESULTS_DIR"
