# Marathon backlog (2026-11-25)

## Done
- [x] Step 1: fmt, build, clippy -D warnings, tests all pass (removed unused `Jobserver::path`)
- [x] Daemon tested by hand: live, stopped cleanly, SIGKILLed (stale FIFO hangs make), restart over stale FIFO
- [x] Daemon pid file + `kill -0` check in `--print-env`; `ExecStopPost` cleanup in memj.service; tests extended
- [x] README: daemon caveats (stale MAKEFLAGS, SIGKILL, `make -j12` alias)
- [x] Diagnosis from an unloaded `-v` trace: token reclaim on *predicted* growth starves rustc codegen of the big polars crates; pause victim was the biggest (critical-path) job
- [x] Tuning round 1: reclaim only on actual shortage, half-weight pending for all but the biggest grower, pause newest growing job, median prediction, reserve 5%/512M
- [x] `-v` timestamps, job start lines with expected size, hold reasons, average concurrency in summary; bench runs memj with `-v` and prints memj's summary line
- [x] Pause-victim choice is a pure function with a unit test (newest worth-pausing job, never the oldest)
- [x] Integration test: pausing happens, jobs resume, build finishes (seeded history, 4×120M hogs, reserve = available − 150M)
- [x] Daemon records history per project (client's cwd); History is now a multi-project store; daemon test checks `--history` in the build dir
- [x] Daemon ignores builds that run their own jobserver (`make -j12` alias); verified by hand (0 jobs tracked vs 5)
- [x] Don't pause jobs within 64M of their known peak, or fresh jobs that haven't grown yet
- [x] While memory is in danger, jobs that start while another is paused are queued behind it; idle tokens are reclaimed while anything is paused
- [x] PSI stalls only pause/hold/delay-resume once free memory is under 2× the reserve (unit-tested)
- [x] Independent code review, fixes: resume when no running job has grown for 10s (pipe halves, leftover servers could hang the build); SIGCONT a paused job before dropping it from tracking (daemon client died); daemon re-counts `out` after 5s with no build (leaked tokens); `out` saturating; resume all jobs if memj exits on an error; test races (pid file), daemon kill-on-drop guard, hog tests serialized
- [x] Programs cargo runs (`cargo run` execs them into cargo's pid; `cargo test` binaries, which cargo 1.100 keeps under target/debug/build/<crate>/<hash>/out/) are ignored with everything under them; build scripts and make recipes running built tools still count. Verified by hand with `memj -v -- cargo run` / `cargo test`
- [x] A paused job found running again (Ctrl-Z then `fg` sends SIGCONT to the group) is marked unpaused and logged; verified by hand with `kill -CONT`
- [x] Pausing stops the job's whole tree including children forked since the last scan; verified by hand (forking python jobs: all children of paused jobs in state T)
- [x] History save merges only new peaks under a file lock (two memj on one project no longer overwrite each other); unit-tested
- [x] Wrap mode names the project by the build tool's cwd, same as the daemon
- [x] History keeps the 200 most recently built projects (new `used` field, old files still load); unit-tested
- [x] CPU cost: wrap mode walks only its own process tree via /proc/<pid>/task/<tid>/children (falls back to a full scan); an idle daemon scans once a second. Measured over 19s: wrap 1.22s → 0.03s CPU, idle daemon 0.10s
- [x] Bench round 1 (HOLD=2.5G, ~2 GiB free, busy desktop): plain 184.0s, memj-first 184.6s, memj-learned 177.4s. memj never held back or paused. Old 28–76% slowdown gone. memj CPU 1.3s per build
- [x] Found the bench's swap+ metric is mostly run order: plain runs first and pushes the idle HOLD block and apps into zram; later runs start with swap nearly full (old HOLD=6G: plain started at 5.0 GiB swap, memj runs at 11.3–11.9). Bench now records swap traffic (pswpout/pswpin) and runs plain again at the end

## Backlog
- [ ] Tuning round 2 after the user's HOLD benchmark (read `~/.cache/memj-bench/memj-*.log`)
- [ ] Step 3: README benchmark numbers + Status section, from real results only
- [x] License: MIT OR Apache-2.0; PKGBUILD `url`/`license` and README install line filled in
- [x] README example output refreshed from a real run (4×700M hogs, current build)

- [x] bench/real.sh: `MEMJ_ARGS` env to pass extra flags (e.g. `--reserve 1G`) so tuning experiments don't need code changes
- [x] README: section explaining the `-v` log lines
- [x] Summary line: job-seconds spent paused, so a bench log shows how much pausing cost; `-slot` lines say why (short vs paused)
- [x] Integration test for the stuck path: a paused job feeding a pipe whose reader blocks must be resumed ("running jobs stopped growing"), not hang
- [x] `memj --status`: the daemon writes a small status file (tokens out, jobs, paused, free memory) every second; `--status` prints it
- [x] CI: an Arch Linux container job so the fifo/daemon/ninja tests (make 4.4, ninja 1.13) actually run in CI; Ubuntu skips them (YAML validated locally; not run, since that needs a push)
- [x] `--style pipe` with cargo verified by hand (tokens used, no jobserver warnings)
- [x] Warn at start when free memory is below reserve + one job; `-q` silences all warnings; `--help` lists `--daemon` in examples
- [x] README Limits: SIGKILLed memj leaves paused jobs stopped (and how to free them)
- [x] Jobs that fork without exec are summed by PSS (`smaps_rollup`), so shared copy-on-write pages count once; unit-tested

## Needs human
- Run `HOLD=… tools/memj/bench/real.sh` from ~/ME/Programming/projects after each tuning round (memory-pressure runs are not allowed from here). Pick HOLD so ~2 GiB stays free.
- Publishing: repo description and topics, a release tag, AUR or crates.io.
