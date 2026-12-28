#!/usr/bin/env bash
# Benchmark memj on a real, memory-hungry Rust build.
#
#   bench/real.sh [JOBS]
#
# Builds a scratch crate that depends on $DEPS four times, from clean:
#   1. plain `cargo build -jJOBS`
#   2. under memj with no history (it has to guess job sizes)
#   3. under memj again, now that it knows each job's size
#   4. plain again, since earlier runs change what's in swap
#
# For each run it records:
#   wall        build time
#   low free    lowest MemAvailable during the build
#   swapped out how much was written to swap (zram) during the build
#   swapped in  how much was read back from swap: memory someone needed again
#               (swap in use at the peak minus at the start is also kept in
#               the CSV as swap_added_gib, but it depends on what earlier runs
#               already pushed out, so don't compare it across runs)
#   some stall  seconds that at least one task waited on memory
#   full stall  seconds that *every* task waited on memory: this is what you
#               feel as the desktop freezing
#
# Settings (environment):
#   DEPS     dependencies to build (default: polars with lazy, a heavy build)
#   PROFILE  cargo profile (default: release)
#   MEMJ_ARGS  extra memj flags for both memj runs, e.g. "--reserve 1G"
#   RUNS     which of the four runs to do, e.g. "memj-first memj-learned"
#   HOLD     memory to tie up for the whole benchmark, e.g. 5G, to act like
#            a browser and editor already using most of your RAM. Every run
#            gets the same squeeze. Pick it so that free RAM minus HOLD is
#            a bit less than the build needs.
#
# WARNING: run 1 is meant to overload memory, and may make your desktop lag
# or freeze for a while. Save your work first.
set -euo pipefail

# rustup's default install location, in case this shell doesn't have it on PATH.
command -v cargo > /dev/null || export PATH="$HOME/.cargo/bin:$PATH"
command -v cargo > /dev/null || { echo "cargo not found; install Rust from https://rustup.rs" >&2; exit 1; }

jobs=${1:-$(nproc)}
deps=${DEPS:-'polars = { version = "0.*", features = ["lazy"] }'}
profile=${PROFILE:-release}
hold=${HOLD:-}

# HOLD in MiB: accepts 5G, 1.5G, 800M.
hold_mib=0
if [[ -n $hold ]]; then
    hold_mib=$(awk -v s="$hold" 'BEGIN {
        n = s + 0; u = toupper(substr(s, length(s)))
        if (u == "G") n *= 1024; else if (u != "M") n = -1
        print (n > 0 ? int(n) : -1) }')
    [[ $hold_mib -gt 0 ]] || { echo "HOLD should look like 5G or 800M, got '$hold'" >&2; exit 1; }
fi

root=$(cd "$(dirname "$0")/.." && pwd)
cargo build --release --quiet --manifest-path "$root/Cargo.toml" --bin memj --example hog
memj="$root/target/release/memj"
hog="$root/target/release/examples/hog"

work=${XDG_CACHE_HOME:-$HOME/.cache}/memj-bench
mkdir -p "$work/src"
cat > "$work/Cargo.toml" <<EOF
[package]
name = "memj-bench-target"
version = "0.1.0"
edition = "2021"

[dependencies]
$deps

[workspace]
EOF
echo 'fn main() {}' > "$work/src/main.rs"
cd "$work"

echo "fetching dependencies (only slow the first time)..."
for try in 1 2 3; do cargo fetch --quiet && break || { [[ $try == 3 ]] && exit 1; sleep 5; }; done

state=$(mktemp -d)
watcher=
holder=
cleanup() {
    [[ -n $watcher ]] && kill "$watcher" 2>/dev/null
    [[ -n $holder ]] && kill "$holder" 2>/dev/null
    rm -rf "$state"
}
trap cleanup EXIT

# Cumulative stall time in microseconds, for "some" or "full".
psi_total() {
    awk -v k="$1" '$1 == k { for (i = 2; i <= NF; i++) if ($i ~ /^total=/) { sub("total=", "", $i); print $i } }' \
        /proc/pressure/memory 2>/dev/null || echo 0
}
# Pages moved to swap (out) or read back from it (in) since boot: "out in"
swap_pages() {
    awk '$1 == "pswpout" {o = $2} $1 == "pswpin" {i = $2} END {print o, i}' /proc/vmstat
}
page_kib=$(( $(getconf PAGESIZE) / 1024 ))

# "MemAvailable_kB SwapUsed_kB"
mem_now() {
    awk '/^MemAvailable:/ {a = $2} /^SwapTotal:/ {t = $2} /^SwapFree:/ {f = $2} END {print a, t - f}' /proc/meminfo
}

if [[ $profile == release ]]; then prof=(--release); else prof=(--profile "$profile"); fi
results="$work/results.csv"
header="date,run,jobs,exit,wall_s,low_free_gib,swap_added_gib,some_stall_s,full_stall_s,swapped_out_gib,swapped_in_gib"
if [[ ! -f $results ]]; then
    echo "$header" > "$results"
elif [[ $(head -1 "$results") != "$header" ]]; then
    # Older file without the swap traffic columns: extend its header.
    sed -i "1s/.*/$header/" "$results"
fi

measure() {
    local name=$1; shift
    [[ -z ${RUNS:-} || " $RUNS " == *" ${name%%[+[]*} "* ]] || return 0
    rm -rf target
    sleep 10 # let memory settle after the last run
    local log="$work/$name.mem" swap0 some0 full0 out0 in0 start end status=0
    read -r _ swap0 < <(mem_now)
    read -r out0 in0 < <(swap_pages)
    some0=$(psi_total some); full0=$(psi_total full)
    ( while sleep 0.5; do mem_now; done ) > "$log" &
    watcher=$!
    start=$(date +%s.%N)
    "$@" > "$work/$name.log" 2>&1 || status=$?
    end=$(date +%s.%N)
    kill "$watcher" 2>/dev/null || true
    watcher=

    local wall low swap some full out1 in1 sout sin
    wall=$(echo "$end - $start" | bc)
    read -r out1 in1 < <(swap_pages)
    sout=$(echo "($out1 - $out0) * $page_kib / 1048576" | bc -l)
    sin=$(echo "($in1 - $in0) * $page_kib / 1048576" | bc -l)
    low=$(awk 'NR == 1 || $1 < m {m = $1} END {printf "%.2f", m / 1048576}' "$log")
    swap=$(awk -v s="$swap0" 'NR == 1 || $2 > m {m = $2} END {d = (m - s) / 1048576; printf "%.2f", d < 0 ? 0 : d}' "$log")
    some=$(echo "($(psi_total some) - $some0) / 1000000" | bc -l)
    full=$(echo "($(psi_total full) - $full0) / 1000000" | bc -l)
    printf '%-14s exit=%-3s wall=%7.1fs  low free=%5s GiB  swapped out=%5.2f in=%5.2f GiB  some stall=%6.1fs  full stall=%6.1fs\n' \
        "$name" "$status" "$wall" "$low" "$sout" "$sin" "$some" "$full"
    printf '%s,%s,%s,%s,%.1f,%s,%s,%.1f,%.1f,%.2f,%.2f\n' "$(date -Iseconds)" "$name" "$jobs" "$status" \
        "$wall" "$low" "$swap" "$some" "$full" "$sout" "$sin" >> "$results"
    [[ $status == 0 ]] || echo "  (build failed, see $work/$name.log)"
    # memj's own summary (jobs at once, pauses), if this was a memj run.
    grep -E '^memj: ([0-9]+ jobs|own CPU)' "$work/$name.log" | tail -2 | sed 's/^/  /' || true
}

gib() { echo "$1 / 1048576" | bc -l | cut -c1-4; }

read -r avail _ < <(mem_now)
echo "building with -j$jobs ($profile), free RAM now $(gib "$avail") GiB"
echo "deps: $deps"
[[ -n $hold ]] && echo "holding $hold for the whole benchmark, leaving about $(gib $((avail - hold_mib * 1024))) GiB"
read -r -p "Run 1 may overload memory and freeze your desktop for a while. Continue? [y/N] " ok
[[ $ok == [yY] ]] || exit 1

suffix=
if [[ -n $hold ]]; then
    suffix="+hold$hold"
    "$hog" "$hold_mib" 1000000000 &
    holder=$!
    # Wait until it has filled its memory.
    for _ in $(seq 120); do
        rss_mib=$(awk '{print int($2 * 4096 / 1048576)}' "/proc/$holder/statm" 2>/dev/null || echo 0)
        [[ $rss_mib -ge $((hold_mib * 95 / 100)) ]] && break
        sleep 0.5
    done
    read -r avail _ < <(mem_now)
    echo "holding ${rss_mib} MiB, free RAM now $(gib "$avail") GiB"
fi

measure "plain$suffix" cargo build "${prof[@]}" -j "$jobs"
read -r -a memj_args <<< "${MEMJ_ARGS:-}"
# Record the extra flags in the run name, e.g. memj-first+hold6G[--reserve 1G].
[[ -n ${MEMJ_ARGS:-} ]] && suffix="$suffix[${MEMJ_ARGS//,/ }]"
measure "memj-first$suffix" env XDG_STATE_HOME="$state" "$memj" -v -j "$jobs" "${memj_args[@]}" -- cargo build "${prof[@]}"
measure "memj-learned$suffix" env XDG_STATE_HOME="$state" "$memj" -v -j "$jobs" "${memj_args[@]}" -- cargo build "${prof[@]}"
# Plain again: the first run of a benchmark pushes the most idle memory (the
# HOLD block, open apps) into swap, so later runs start from a different
# state. A plain run before and after brackets the memj runs.
measure "plain-again${suffix%%\[*}" cargo build "${prof[@]}" -j "$jobs"
echo "results appended to $results"
