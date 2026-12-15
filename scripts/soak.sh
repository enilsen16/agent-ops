#!/usr/bin/env bash
# Soak test: runs agent-ops on spare ports with synthetic Claude Code load and dashboard polling,
# and samples memory every INTERVAL seconds into a CSV.
#   DURATION=24h INTERVAL=60 SESSIONS=30 RATE=3 DASH_EVERY=60s scripts/soak.sh
set -euo pipefail
cd "$(dirname "$0")/.."

DURATION=${DURATION:-24h}
INTERVAL=${INTERVAL:-60}
SESSIONS=${SESSIONS:-30}
RATE=${RATE:-3}
DASH_EVERY=${DASH_EVERY:-60s}
OUT=${OUT:-soak-out/$(date +%Y%m%d-%H%M%S)}
mkdir -p "$OUT"

mise x rust@stable -- cargo build --release -j 4 --bins >/dev/null
BIN="${CARGO_TARGET_DIR:-target}/release"

"$BIN/agent-ops" serve --db "$OUT/soak.db" --grpc 127.0.0.1:14317 --http 127.0.0.1:14318 --ui 127.0.0.1:14319 \
  --dashboards "$OUT/no-user-dashboards" >"$OUT/server.log" 2>&1 &
SERVER=$!
LOADGEN=""
trap 'kill $SERVER $LOADGEN 2>/dev/null || true' EXIT
sleep 1

"$BIN/loadgen" --http 127.0.0.1:14318 --ui 127.0.0.1:14319 --sessions "$SESSIONS" --rate "$RATE" \
  --duration "$DURATION" --dash-every "$DASH_EVERY" >"$OUT/loadgen.json" 2>"$OUT/loadgen.err" &
LOADGEN=$!

echo "elapsed_s,rss_mb,footprint_mb,cpu_pct,db_mb,wal_mb" >"$OUT/memory.csv"
start=$(date +%s)
while kill -0 "$LOADGEN" 2>/dev/null; do
  rss_kb=$(ps -o rss= -p "$SERVER" | tr -d ' ')
  cpu=$(ps -o %cpu= -p "$SERVER" | tr -d ' ')
  fp=$(footprint -p "$SERVER" -f bytes --noCategories 2>/dev/null | awk '/phys_footprint:/ {print $2; exit}')
  db=$(stat -f %z "$OUT/soak.db" 2>/dev/null || echo 0)
  wal=$(stat -f %z "$OUT/soak.db-wal" 2>/dev/null || echo 0)
  awk -v e=$(( $(date +%s) - start )) -v r="$rss_kb" -v f="${fp:-0}" -v c="$cpu" -v d="$db" -v w="$wal" \
    'BEGIN { printf "%d,%.1f,%.1f,%s,%.1f,%.1f\n", e, r/1024, f/1048576, c, d/1048576, w/1048576 }' >>"$OUT/memory.csv"
  sleep "$INTERVAL"
done
wait "$LOADGEN" || true
curl -s -H 'Host: 127.0.0.1' http://127.0.0.1:14319/api/stats >"$OUT/stats.json" || true

echo "== $OUT"
cat "$OUT/loadgen.json"
awk -F, 'NR>1 { if ($2>mr) mr=$2; if ($3>mf) mf=$3; lr=$2; lf=$3; ld=$5 }
  END { printf "rss max %.1f MB, last %.1f MB | footprint max %.1f MB, last %.1f MB | db %.1f MB\n", mr, lr, mf, lf, ld }' "$OUT/memory.csv"
