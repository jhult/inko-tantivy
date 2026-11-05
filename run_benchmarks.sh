#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Enhanced benchmark script with regression detection
#
# Features:
# - Save results to timestamped JSON files
# - Compare against previous runs
# - Detect performance regressions
# - Output in machine-readable format (JSON)

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

# Default configuration
RESULTS_DIR="benchmarks/results"
COMPARE_FILE=""
TOLERANCE_PERCENT=10 # Alert if 10% slower
MIN_MS_DIFF=5        # Alert if at least 5ms slower (for small changes)

usage() {
	cat <<EOF
Usage: $0 [OPTIONS]

Run performance benchmarks with regression detection.

OPTIONS:
  --compare=FILE      Compare results against previous run (JSON file)
  --tolerance=PERC    Regression tolerance percentage (default: 10)
  --min-diff=MS       Minimum difference in ms for alert (default: 5)
  --results-dir=DIR   Results directory (default: benchmarks/results)
  -h, --help          Show this help message

EXAMPLES:
  $0                                  # Run benchmarks, save results
  $0 --compare=results/baseline.json  # Compare against baseline
  $0 --tolerance=20                   # 20% tolerance for regression
EOF
}

while [[ $# -gt 0 ]]; do
	case "$1" in
	--compare=*)
		COMPARE_FILE="${1#*=}"
		shift
		;;
	--tolerance=*)
		TOLERANCE_PERCENT="${1#*=}"
		shift
		;;
	--min-diff=*)
		MIN_MS_DIFF="${1#*=}"
		shift
		;;
	--results-dir=*)
		RESULTS_DIR="${1#*=}"
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		echo "Unknown option: $1"
		usage
		exit 1
		;;
	esac
done

readonly LIB_DIR="native/tantivy-c/target/release"
readonly INKO_RUN=(inko run -i src -i benches)

# Ensure the native library is built
if [[ ! -f "${LIB_DIR}/libtantivy_c.so" ]] &&
	[[ ! -f "${LIB_DIR}/libtantivy_c.dylib" ]] &&
	[[ ! -f "${LIB_DIR}/tantivy_c.dll" ]]; then
	echo -e "${YELLOW}Native library not found. Building...${NC}"
	./build.sh
	echo ""
fi

# Link the freshly built library, not a stale copy in the repo root.
export LIBRARY_PATH="${LIB_DIR}"
export LD_LIBRARY_PATH="${LIB_DIR}"
export DYLD_LIBRARY_PATH="${LIB_DIR}"
export TANTIVY_LOG_ERRORS=0

mkdir -p "$RESULTS_DIR"

TIMESTAMP=$(date +"%Y-%m-%d-%H-%M-%S")
RESULTS_FILE="$RESULTS_DIR/benchmark-$TIMESTAMP.json"

echo "==================================="
echo "Running Tantivy Performance Benchmarks"
echo "==================================="
echo -e "Timestamp: $TIMESTAMP${NC}"
echo -e "Results file: $RESULTS_FILE${NC}"
echo ""

# Extract a floating point millisecond statistic from benchmark output.
extract_stat() {
	local output="$1"
	local label="$2"
	echo "$output" | sed -n "s/.*${label}:[[:space:]]*\([0-9.]*\)ms.*/\1/p" | head -1
}

# Extract a "median_ms" value for a named benchmark from a results JSON file.
extract_baseline() {
	local file="$1"
	local benchmark="$2"
	sed -n "/\"${benchmark}\"/,/}/p" "$file" |
		sed -n 's/.*"median_ms": \([0-9.]*\).*/\1/p' | head -1
}

# Compare one metric and print a regression/improvement/OK line.
compare_metric() {
	local name="$1"
	local current="$2"
	local baseline="$3"

	if [[ -z "$current" || -z "$baseline" ]]; then
		return
	fi

	local verdict
	verdict=$(awk -v current="$current" -v baseline="$baseline" \
		-v tolerance="$TOLERANCE_PERCENT" -v min_diff="$MIN_MS_DIFF" 'BEGIN {
			diff = current - baseline
			pct = (baseline == 0) ? 0 : diff * 100 / baseline
			if (pct >= tolerance || diff >= min_diff) {
				printf "regression %.2f %.2f\n", pct, diff
			} else if (pct < 0) {
				printf "improvement %.2f %.2f\n", pct, diff
			} else {
				printf "ok %.2f %.2f\n", pct, diff
			}
		}')

	local kind pct diff
	read -r kind pct diff <<<"$verdict"

	case "$kind" in
	regression)
		echo -e "${RED}REGRESSION: ${name} median increased by ${pct}% (${diff}ms)${NC}"
		;;
	improvement)
		echo -e "${GREEN}IMPROVEMENT: ${name} median decreased by ${pct}%${NC}"
		;;
	*)
		echo -e "${GREEN}OK: ${name} median within tolerance (${diff}ms, ${pct}%)${NC}"
		;;
	esac
}

echo "Running indexing benchmarks..."
INDEXING_OUTPUT=$("${INKO_RUN[@]}" benches/bench_indexing.inko 2>&1)
echo "$INDEXING_OUTPUT" | tee "$RESULTS_DIR/indexing-$TIMESTAMP.log"

INDEXING_MEDIAN=$(extract_stat "$INDEXING_OUTPUT" "Median")
INDEXING_P95=$(extract_stat "$INDEXING_OUTPUT" "P95")
INDEXING_P99=$(extract_stat "$INDEXING_OUTPUT" "P99")

echo ""
echo "Running search benchmarks..."
SEARCH_OUTPUT=$("${INKO_RUN[@]}" benches/bench_search.inko 2>&1)
echo "$SEARCH_OUTPUT" | tee "$RESULTS_DIR/search-$TIMESTAMP.log"

SEARCH_MEDIAN=$(extract_stat "$SEARCH_OUTPUT" "Median")
SEARCH_P95=$(extract_stat "$SEARCH_OUTPUT" "P95")
SEARCH_P99=$(extract_stat "$SEARCH_OUTPUT" "P99")

echo ""
echo "Running aggregation benchmarks..."
AGG_OUTPUT=$("${INKO_RUN[@]}" benches/bench_aggregations.inko 2>&1)
echo "$AGG_OUTPUT" | tee "$RESULTS_DIR/aggregations-$TIMESTAMP.log"

AGG_MEDIAN=$(extract_stat "$AGG_OUTPUT" "Median")
AGG_P95=$(extract_stat "$AGG_OUTPUT" "P95")
AGG_P99=$(extract_stat "$AGG_OUTPUT" "P99")

cat >"$RESULTS_FILE" <<EOF
{
  "timestamp": "$TIMESTAMP",
  "benchmarks": {
    "indexing": {
      "median_ms": ${INDEXING_MEDIAN:-0},
      "p95_ms": ${INDEXING_P95:-0},
      "p99_ms": ${INDEXING_P99:-0}
    },
    "search": {
      "median_ms": ${SEARCH_MEDIAN:-0},
      "p95_ms": ${SEARCH_P95:-0},
      "p99_ms": ${SEARCH_P99:-0}
    },
    "aggregations": {
      "median_ms": ${AGG_MEDIAN:-0},
      "p95_ms": ${AGG_P95:-0},
      "p99_ms": ${AGG_P99:-0}
    }
  },
  "config": {
    "tolerance_percent": $TOLERANCE_PERCENT,
    "min_diff_ms": $MIN_MS_DIFF
  }
}
EOF

echo ""
echo -e "${GREEN}Results saved to: $RESULTS_FILE${NC}"

if [[ -n "$COMPARE_FILE" ]]; then
	echo ""
	echo "==================================="
	echo -e "${YELLOW}Comparing with: $COMPARE_FILE${NC}"
	echo "==================================="

	compare_metric "Indexing" "$INDEXING_MEDIAN" "$(extract_baseline "$COMPARE_FILE" indexing)"
	compare_metric "Search" "$SEARCH_MEDIAN" "$(extract_baseline "$COMPARE_FILE" search)"
	compare_metric "Aggregations" "$AGG_MEDIAN" "$(extract_baseline "$COMPARE_FILE" aggregations)"
fi

echo ""
echo "==================================="
echo -e "${GREEN}All benchmarks completed!${NC}"
echo "==================================="
echo ""
echo "Summary:"
echo -e "  Indexing:     Median=${INDEXING_MEDIAN:-0}ms, P95=${INDEXING_P95:-0}ms, P99=${INDEXING_P99:-0}ms${NC}"
echo -e "  Search:       Median=${SEARCH_MEDIAN:-0}ms, P95=${SEARCH_P95:-0}ms, P99=${SEARCH_P99:-0}ms${NC}"
echo -e "  Aggregations: Median=${AGG_MEDIAN:-0}ms, P95=${AGG_P95:-0}ms, P99=${AGG_P99:-0}ms${NC}"
if [[ -n "$COMPARE_FILE" ]]; then
	echo ""
	echo -e "Baseline: $COMPARE_FILE${NC}"
	echo -e "Tolerance: ${TOLERANCE_PERCENT}% or ${MIN_MS_DIFF}ms minimum${NC}"
fi
