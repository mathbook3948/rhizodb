#!/bin/sh
set -eu

seconds="${1:-300}"
if [ "$#" -gt 0 ]; then
  shift
fi
targets="${*:-parse value_decode graph_ops db_file engine_formats engine_file replication_changes snapshot_install dump_import engine_resealed graph_resealed parameters db_file_resealed snapshot_resealed}"
toolchain="nightly-2026-11-20"
jobs="${FUZZ_JOBS:-$(getconf _NPROCESSORS_ONLN)}"
cd "$(dirname "$0")"
limits="-timeout=20 -rss_limit_mb=3072 -detect_leaks=0"
logs="$(mktemp -d)"
trap 'rm -rf "$logs"' EXIT

rustup toolchain install "$toolchain" --profile minimal
cargo "+$toolchain" metadata --locked --format-version 1 > /dev/null
cargo "+$toolchain" fuzz build

export toolchain seconds limits logs
status=0
printf '%s\n' $targets | xargs -P "$jobs" -I '{}' sh -c '
  if cargo "+$toolchain" fuzz run "$1" -- -max_total_time="$seconds" -max_len=1024 $limits > "$logs/$1.log" 2>&1; then
    echo "fuzz $1: passed, $(grep -E "DONE|^Done [0-9]+ runs" "$logs/$1.log" | tr "\n" " ")"
  else
    echo "fuzz $1: FAILED"
    cat "$logs/$1.log"
    exit 1
  fi
' fuzz '{}' || status=$?

exit "$status"
