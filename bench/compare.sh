#!/usr/bin/env bash
# Compare a memory-hungry parallel build with and without memj.
#
#   bench/compare.sh JOBS MIB [RAMP_SECS]
#
# Runs JOBS test jobs that each grow to MIB MiB over RAMP_SECS seconds,
# first with plain `make -jJOBS`, then under `memj -j JOBS`. Prints wall time
# and the lowest MemAvailable seen during each run.
#
# WARNING: the plain run is *meant* to overload memory. Pick JOBS*MIB a bit
# above your free RAM, not far above it, or the baseline run may freeze your
# machine or wake the OOM killer. Save your work first.
set -euo pipefail

command -v cargo > /dev/null || export PATH="$HOME/.cargo/bin:$PATH"

jobs=${1:?usage: compare.sh JOBS MIB [RAMP_SECS]}
mib=${2:?usage: compare.sh JOBS MIB [RAMP_SECS]}
ramp=${3:-8}

root=$(cd "$(dirname "$0")/.." && pwd)
cargo build --release --quiet --manifest-path "$root/Cargo.toml" --example hog
memj="$root/target/release/memj"
export HOG="$root/target/release/examples/hog"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
{
    printf 'all:'
    for i in $(seq "$jobs"); do printf ' t%s' "$i"; done
    printf '\n%%:\n\t@$(HOG) %s 2 %s\n.PHONY: all\n' "$mib" "$ramp"
} > Makefile

avail_kib() { awk '/MemAvailable/ {print $2}' /proc/meminfo; }

measure() {
    local name=$1; shift
    local log="$work/$name.mem"
    ( while sleep 0.2; do avail_kib; done ) > "$log" &
    local watcher=$!
    local start end status=0
    start=$(date +%s.%N)
    "$@" > /dev/null 2>&1 || status=$?
    end=$(date +%s.%N)
    kill "$watcher" 2>/dev/null || true
    local low
    low=$(sort -n "$log" | head -1)
    printf '%-8s exit=%-3s wall=%6.1fs  lowest free RAM=%5.2f GiB\n' \
        "$name" "$status" "$(echo "$end - $start" | bc)" "$(echo "${low:-0} / 1048576" | bc -l)"
}

echo "free RAM now: $(echo "$(avail_kib) / 1048576" | bc -l | cut -c1-4) GiB; $jobs jobs x ${mib} MiB"
read -r -p "The plain run may overload memory. Continue? [y/N] " ok
[[ $ok == [yY] ]] || exit 1

measure plain make -j"$jobs"
sleep 5
measure memj "$memj" -q -j "$jobs" -- make
