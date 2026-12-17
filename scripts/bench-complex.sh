#!/bin/bash
# Complex benchmark: original TS vs Rust — accuracy + speed on hard cases.
# Runs on the Cloudflare runner with both stacks deployed.
# Usage: bash bench-complex.sh <original_port> <rust_port> <fixture_port>

set -euo pipefail
O="${1:-3004}"   # original TS port
R="${2:-3092}"   # rust port
P="${3:-8099}"   # fixture port
FU="http://127.0.0.1:$P"  # fixture URL
ORIG="http://127.0.0.1:$O"
RUST="http://127.0.0.1:$R"

call() { # base method path [body]
  local base="$1" method="$2" path="$3" body="${4:-}"
  local args=(-s -m 300 -X "$method" "$base$path" -H 'content-type: application/json')
  [ -n "$body" ] && args+=(-d "$body")
  local out=$(curl "${args[@]}" 2>/dev/null)
  echo "$out"
}

poll_crawl() { # base kind body
  local base="$1" kind="$2" body="$3"
  local id=$(call "$base" POST "/v2/$kind" "$body" | python3 -c "import json,sys; print(json.load(sys.stdin).get('id',''))" 2>/dev/null)
  [ -z "$id" ] && echo '{"status":"failed","data":[]}' && return
  for i in $(seq 1 300); do
    local s=$(call "$base" GET "/v2/$kind/$id")
    local st=$(echo "$s" | python3 -c "import json,sys; print(json.load(sys.stdin).get('status',''))" 2>/dev/null)
    [ "$st" != "scraping" ] && echo "$s" && return
    sleep 0.4
  done
  echo '{"status":"timeout","data":[]}'
}

time_ms() { python3 -c "import time; print(int(time.time()*1000))"; }

bench() { # name base method path body
  local name="$1" base="$2" method="$3" path="$4" body="$5"
  local t0=$(time_ms)
  local out=$(call "$base" "$method" "$path" "$body")
  local t1=$(time_ms)
  local ms=$((t1 - t0))
  local ok=$(echo "$out" | python3 -c "import json,sys; d=json.load(sys.stdin); print('1' if d.get('success') else '0')" 2>/dev/null || echo "0")
  echo "  $name: ${ms}ms ok=$ok"
}

echo "=============== COMPLEX BENCHMARK ==============="
echo "Original: $ORIG  Rust: $RUST  Fixtures: $FU"
echo ""

echo "=== 1. COMPLEX PDF SCENARIOS ==="
# Single-chunk PDF (the regression fix)
bench "single-chunk pdf" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/pdf/single-chunk.pdf\",\"formats\":[\"markdown\"]}"
bench "single-chunk pdf" "$RUST" POST /v2/scrape "{\"url\":\"$FU/pdf/single-chunk.pdf\",\"formats\":[\"markdown\"]}"
# Multi-page PDF with tables
bench "tables pdf" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/pdf/tables.pdf\",\"formats\":[\"markdown\"]}"
bench "tables pdf" "$RUST" POST /v2/scrape "{\"url\":\"$FU/pdf/tables.pdf\",\"formats\":[\"markdown\"]}"
# Scanned PDF (OCR)
bench "scanned pdf" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/pdf/scanned.pdf\",\"formats\":[\"markdown\"]}"
bench "scanned pdf" "$RUST" POST /v2/scrape "{\"url\":\"$FU/pdf/scanned.pdf\",\"formats\":[\"markdown\"]}"
echo ""

echo "=== 2. COMPLEX HTML SCENARIOS ==="
# Deep nested page (500+ elements)
bench "deep nested 500+" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/deep.html\",\"formats\":[\"markdown\",\"html\",\"links\"]}"
bench "deep nested 500+" "$RUST" POST /v2/scrape "{\"url\":\"$FU/deep.html\",\"formats\":[\"markdown\",\"html\",\"links\"]}"
# Multi-language page
bench "multi-language" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/multilang.html\",\"formats\":[\"markdown\"]}"
bench "multi-language" "$RUST" POST /v2/scrape "{\"url\":\"$FU/multilang.html\",\"formats\":[\"markdown\"]}"
# Complex tables with rowspan/colspan
bench "complex tables" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/tables.html\",\"formats\":[\"markdown\"]}"
bench "complex tables" "$RUST" POST /v2/scrape "{\"url\":\"$FU/tables.html\",\"formats\":[\"markdown\"]}"
# Heavy JS page
bench "heavy js" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/js-heavy.html\",\"formats\":[\"markdown\"]}"
bench "heavy js" "$RUST" POST /v2/scrape "{\"url\":\"$FU/js-heavy.html\",\"formats\":[\"markdown\"]}"
# Meta tags page
bench "meta tags" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/meta.html\",\"formats\":[\"markdown\"]}"
bench "meta tags" "$RUST" POST /v2/scrape "{\"url\":\"$FU/meta.html\",\"formats\":[\"markdown\"]}"
echo ""

echo "=== 3. CRAWL COMPLEXITY ==="
# Deep crawl (many pages, deep links)
bench "crawl 50 pages" "$ORIG" POST /v2/crawl "{\"url\":\"$FU/crawl/index.html\",\"limit\":50}"
bench "crawl 50 pages" "$RUST" POST /v2/crawl "{\"url\":\"$FU/crawl/index.html\",\"limit\":50}"
# Batch of 20 URLs
bench "batch 20 urls" "$ORIG" POST /v2/batch/scrape "{\"urls\":[\"$FU/crawl/p1.html\",\"$FU/crawl/p2.html\",\"$FU/crawl/p3.html\",\"$FU/crawl/p4.html\",\"$FU/crawl/p5.html\",\"$FU/crawl/p6.html\",\"$FU/crawl/p7.html\",\"$FU/crawl/p8.html\",\"$FU/crawl/p9.html\",\"$FU/crawl/p10.html\",\"$FU/crawl/p11.html\",\"$FU/crawl/p12.html\",\"$FU/crawl/p13.html\",\"$FU/crawl/p14.html\",\"$FU/crawl/p15.html\",\"$FU/crawl/p16.html\",\"$FU/crawl/p17.html\",\"$FU/crawl/p18.html\",\"$FU/crawl/p19.html\",\"$FU/crawl/p20.html\"],\"formats\":[\"markdown\"]}"
bench "batch 20 urls" "$RUST" POST /v2/batch/scrape "{\"urls\":[\"$FU/crawl/p1.html\",\"$FU/crawl/p2.html\",\"$FU/crawl/p3.html\",\"$FU/crawl/p4.html\",\"$FU/crawl/p5.html\",\"$FU/crawl/p6.html\",\"$FU/crawl/p7.html\",\"$FU/crawl/p8.html\",\"$FU/crawl/p9.html\",\"$FU/crawl/p10.html\",\"$FU/crawl/p11.html\",\"$FU/crawl/p12.html\",\"$FU/crawl/p13.html\",\"$FU/crawl/p14.html\",\"$FU/crawl/p15.html\",\"$FU/crawl/p16.html\",\"$FU/crawl/p17.html\",\"$FU/crawl/p18.html\",\"$FU/crawl/p19.html\",\"$FU/crawl/p20.html\"],\"formats\":[\"markdown\"]}"
# Map with search
bench "map 200 urls" "$ORIG" POST /v2/map "{\"url\":\"$FU/crawl/index.html\",\"limit\":200}"
bench "map 200 urls" "$RUST" POST /v2/map "{\"url\":\"$FU/crawl/index.html\",\"limit\":200}"
echo ""

echo "=== 4. ERROR/EDGE CASES ==="
# Invalid JSON
bench "invalid json" "$ORIG" POST /v2/scrape '{bad json'
bench "invalid json" "$RUST" POST /v2/scrape '{bad json'
# Unknown fields
bench "unknown field" "$ORIG" POST /v2/scrape "{\"url\":\"$FU/a\",\"bogusField\":1}"
bench "unknown field" "$RUST" POST /v2/scrape "{\"url\":\"$FU/a\",\"bogusField\":1}"
# Empty body
bench "empty body" "$ORIG" POST /v2/scrape '{}'
bench "empty body" "$RUST" POST /v2/scrape '{}'
echo ""

echo "=== 5. CONCURRENCY (8 parallel) ==="
for engine in "$ORIG" "$RUST"; do
  echo "  Engine: $engine"
  t0=$(time_ms)
  for i in $(seq 1 8); do
    call "$engine" POST /v2/scrape "{\"url\":\"$FU/crawl/p$((i+1)).html\",\"formats\":[\"markdown\"]}" > /dev/null &
  done
  wait
  t1=$(time_ms)
  echo "  8 parallel scrapes: $((t1-t0))ms total, $(( 8000/(t1-t0) )) req/s"
done
echo ""

echo "=============== BENCHMARK DONE ==============="
