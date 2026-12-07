#!/usr/bin/env bash
set -Eeuo pipefail

# Samples CPU (%) and RSS (KB) for a router process (or process group),
# plus optional k6 API metrics if jq is installed.
# Usage: ./monitor.sh [-g <pgid> | -p <pid>] [-o data.csv] [-i 0.2] [-k k6_api_addr]

PGID=""
LEADER_PID=""
OUTPUT_FILE="data.csv"
INTERVAL="0.5"
K6_API=""

while getopts ":g:p:o:i:k:" opt; do
  case "$opt" in
    g) PGID="$OPTARG" ;;
    p) LEADER_PID="$OPTARG" ;;
    o) OUTPUT_FILE="$OPTARG" ;;
    i) INTERVAL="$OPTARG" ;;
    k) K6_API="$OPTARG" ;;
    *)
      echo "Usage: $0 [-g <pgid> | -p <pid>] [-o output.csv] [-i interval] [-k k6_api]" >&2
      exit 1
      ;;
  esac
done

if [[ -z "$PGID" && -z "$LEADER_PID" ]]; then
  echo "Error: Either -g <pgid> or -p <pid> is required." >&2
  exit 1
fi

HAS_JQ=false
if command -v jq >/dev/null 2>&1; then
  HAS_JQ=true
fi

echo "Seconds,VUs,RPS,P95_ms,Req_success_rate,Total_CPU,Total_RSS_KB" > "$OUTPUT_FILE"

get_target_pids() {
  local pids=""
  if [[ -n "$PGID" ]]; then
    pids="$(pgrep -g "$PGID" 2>/dev/null || true)"
  elif [[ -n "$LEADER_PID" ]]; then
    if kill -0 "$LEADER_PID" 2>/dev/null; then
      local children
      children="$(pgrep -P "$LEADER_PID" 2>/dev/null || true)"
      pids="$LEADER_PID $children"
    fi
  fi
  echo "$pids" | tr '\n' ' ' | xargs
}

get_k6_metrics() {
  if [[ -z "$K6_API" ]] || ! $HAS_JQ; then
    printf "0,0.00,0.00,1.00\n"
    return
  fi

  local metrics_json
  metrics_json="$(curl -fsS --max-time 1 "http://$K6_API/v1/metrics" 2>/dev/null || echo "{}")"

  local result
  result="$(echo "$metrics_json" | jq -r '
    ((.data // []) | map({key: .id, value: .}) | from_entries) as $m |
    ($m.vus.attributes.sample.value // 0) as $vus |
    ($m.http_reqs.attributes.sample.rate // 0) as $rps |
    ($m.http_req_duration.attributes.sample."p(95)" // 0) as $p95 |
    ($m.success_rate.attributes.sample.rate // 1) as $sr |
    "\($vus),\($rps),\($p95),\($sr)"
  ' 2>/dev/null || printf "0,0.00,0.00,1.00\n")"

  if [[ -z "$result" ]]; then
    printf "0,0.00,0.00,1.00\n"
  else
    echo "$result"
  fi
}

sum_cpu_rss() {
  local pids="$1"
  if [[ -z "$pids" ]]; then
    printf "0.00,0\n"
    return
  fi
  local ps_args=()
  for pid in $pids; do
    ps_args+=(-p "$pid")
  done
  ps "${ps_args[@]}" -o %cpu,rss 2>/dev/null | awk '
    NR > 1 { cpu += $1; rss += $2 }
    END { printf("%.2f,%d\n", cpu, rss) }
  ' || printf "0.00,0\n"
}

START_TIME="$(date +%s)"
while true; do
  PIDS="$(get_target_pids)"
  if [[ -z "$PIDS" ]]; then
    break
  fi

  k6_metrics="$(get_k6_metrics)"
  IFS=',' read -r VUS RPS P95_MS REQ_SUCCESS_RATE <<< "$k6_metrics"

  CPU_RSS="$(sum_cpu_rss "$PIDS")"
  CPU="${CPU_RSS%,*}"
  RSS_KB="${CPU_RSS#*,}"

  NOW="$(date +%s)"
  ELAPSED=$((NOW - START_TIME))
  echo "$ELAPSED,$VUS,$RPS,$P95_MS,$REQ_SUCCESS_RATE,$CPU,$RSS_KB" >> "$OUTPUT_FILE"

  sleep "$INTERVAL"
done
