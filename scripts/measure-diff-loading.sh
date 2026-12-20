#!/usr/bin/env bash
# Measures what loading a Task's Changes costs, for one or more commits.
#
#   scripts/measure-diff-loading.sh [--runs N] [--scratch DIR] [--synthetic] REV[=label]...
#
# For each revision it reports, per run:
#   - git_show_ms   time for `git show --patch` (the diff text the backend reads)
#   - git_stat_ms   time for `git show --stat` (the diff statistics)
#   - bytes         size of the patch text, which is what crosses IPC
#   - parse_ms      time for the frontend's diff parse, on this host, in a
#                   release-free host test (`patch_file_parse_timing`)
#
# --synthetic adds the deterministic generated large-diff fixture
# (`large_synthetic_parse_timing`). Each invocation works in a fresh
# subdirectory it creates under --scratch and removes only that subdirectory
# when it ends, so a caller's directory and its contents are never deleted.
#
# Not measured here, and why: IPC transfer and deserialization inside the
# running app, DOM rendering and layout, time until the Drawer is interactive,
# and memory during load. They need a live desktop webview, which this
# sandbox cannot drive. The payload size in `bytes` is the IPC payload.
set -euo pipefail

runs=2
scratch=""
synthetic=0
specs=()
while [ $# -gt 0 ]; do
  case "$1" in
    --runs) runs="$2"; shift 2 ;;
    --scratch) scratch="$2"; shift 2 ;;
    --synthetic) synthetic=1; shift ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) specs+=("$1"); shift ;;
  esac
done

repo_root="$(git rev-parse --show-toplevel)"
scratch="${scratch:-$repo_root/.measure-scratch}"
mkdir -p -- "$scratch"
scratch="$(cd -- "$scratch" && pwd -P)"
# The invocation owns this subdirectory; only it is removed, on success or failure.
work="$(mktemp -d "$scratch/measure.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# The frontend host test binary is built once, so per-run timing is the parse only.
cargo test -p slashit-frontend --no-run -q >/dev/null 2>&1 || cargo test -p slashit-frontend --no-run

parse_ms_for() {
  local patch="$1"
  SLASHIT_MEASURE_PATCH="$patch" cargo test -q -p slashit-frontend patch_file_parse_timing -- --ignored --nocapture 2>/dev/null \
    | sed -n 's/^patch-file .*parse_ms=\([0-9.]*\)$/\1/p' | head -1
}

printf 'label\trun\tgit_show_ms\tgit_stat_ms\tbytes\tfiles_parsed\tparse_ms\n'

for spec in "${specs[@]}"; do
  rev="${spec%%=*}"
  label="${spec#*=}"
  [ "$label" = "$spec" ] && label="$rev"
  full="$(git rev-parse --verify "$rev^{commit}")"
  patch="$work/$full.patch"
  for run in $(seq 1 "$runs"); do
    t0=$(now_ms); git show --format= --patch "$full" > "$patch"; t1=$(now_ms)
    git show --stat --format= "$full" > /dev/null; t2=$(now_ms)
    bytes=$(wc -c < "$patch")
    parse=$(parse_ms_for "$patch")
    files=$(grep -c '^diff --git' "$patch" || true)
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$label" "$run" "$((t1 - t0))" "$((t2 - t1))" "$bytes" "$files" "${parse:-n/a}"
  done
  rm -f "$patch"
done

if [ "$synthetic" -eq 1 ]; then
  for run in $(seq 1 "$runs"); do
    out=$(cargo test -q -p slashit-frontend large_synthetic_parse_timing -- --ignored --nocapture 2>/dev/null | sed -n 's/^synthetic-large .*parse_ms=\([0-9.]*\)$/\1/p' | head -1)
    printf 'synthetic-large\t%s\tn/a\tn/a\tn/a\tn/a\t%s\n' "$run" "${out:-n/a}"
  done
fi
