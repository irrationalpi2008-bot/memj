# memj

**Parallel builds that don't freeze your machine.**

`make -j`, `cargo`, `ninja` and `rustc` pick how many jobs to run from your CPU
count. On a laptop with 8–16 GB of RAM, a handful of heavy compile or link
jobs running together push the system into swap, freeze the desktop, or get
the build OOM-killed. The usual fix is lowering `-j` by hand, which makes
every other build slower.

memj starts new jobs only when there's memory for them:

```sh
memj -- cargo build --release
memj -- make
memj -j 8 --reserve 2G -- ninja -C build
```

No plugins, patches or config for your build tool.

## How it works

make, cargo, rustc and ninja (1.13+) already share a way to coordinate
parallelism: the [GNU make jobserver](https://www.gnu.org/software/make/manual/html_node/Job-Slots.html).
It's a FIFO of tokens, and a tool must take a token before starting each
extra job. memj creates that FIFO, runs your build with it, and decides
moment to moment how many tokens exist:

- **It watches memory.** It reads `MemAvailable` and memory pressure
  (`/proc/pressure/memory`) every 100 ms and keeps `--reserve` free
  (default: 5% of RAM, at least 512 MB). Memory stalls only count once free
  memory is under twice the reserve: with plenty free, the stalls come from
  some other program, and holding the build back wouldn't help.
- **It knows how big jobs are before they start.** It records each job's
  peak memory (`rustc:serde:lib`, `cc:foo.o`, ...) in
  `~/.local/state/memj/history.json`, so the next build knows that
  `clap_builder` needs about 350 MB. Jobs it hasn't seen before are guessed
  from the project's other jobs.
- **It accounts for jobs still growing.** A job that's at 100 MB and
  expected to reach 1 GB still counts as needing 900 MB before memj starts
  another one. (Only the job with the most growth left counts in full; the
  rest count half, since compile jobs peak briefly and rarely all at once.)
- **It pauses instead of OOM-killing.** If a job outgrows its estimate and
  free memory drops below the reserve, memj pauses (`SIGSTOP`) the newest
  job that's still growing, and resumes it once there's room. The oldest job
  always keeps running, so the build can't deadlock. Jobs that start while
  another is paused wait behind it, so a finished job's slot doesn't go to
  new work while the paused job is still waiting for memory.
- **It takes slots back.** Unclaimed tokens are pulled back out of the FIFO
  when free memory is actually short. It doesn't take them back just
  because jobs are expected to grow: in a release build rustc uses those
  tokens for its parallel codegen threads.

## Example

Four jobs that each grow to 700 MB over 4 seconds, with 4.6 GB free and
`--reserve` set so only about 1.7 GB of it may be used. It's memj's first
run of this project, so it guesses 512 MB per job:

```
memj: [   0.0s] +slot (1/3 out, 0 jobs running, 4.6G available, 512M still to grow, headroom 1.2G)
memj: [   0.1s] start hog:4 (expect 512M)
memj: [   0.1s] start hog:4 (expect 512M)
memj: [   0.1s] +slot (2/3 out, 2 jobs running, 4.5G available, 738M still to grow, headroom 937M)
memj: [   0.2s] start hog:4 (expect 512M)
memj: [   0.2s] +slot (3/3 out, 3 jobs running, 4.5G available, 966M still to grow, headroom 664M)
memj: [   0.3s] start hog:4 (expect 512M)
memj: [   4.1s] paused hog:4 (632M), 2.9G available, stalled 2%
memj: [   5.1s] paused hog:4 (702M), 2.8G available, stalled 5%
memj: [   6.1s] paused hog:4 (702M), 2.8G available, stalled 5%
memj: [   6.4s] done hog:4 (peak 702M)
memj: [   6.4s] -slot (2/3 out, 3.5G available, a job is paused)
memj: [   7.1s] resumed hog:4 (nothing else running)
...
memj: 4 jobs, up to 4 at once (2.8 on average), peak RAM use 12.1G of 14.9G, held back 2.4s, paused 3 (9.1 job-seconds)
```

The jobs outgrew the guess, so memj paused three of them as free memory
reached the reserve, and resumed them one by one as others finished. The
build took 11.7s; the same four jobs at once take about 6.5s when they fit.
On the next run memj expects 702 MB per job and starts only as many as fit.

This keeps memory free at the cost of time. `bench/compare.sh 4 1500` on the
same machine, with an earlier version of memj: plain `make -j4` took 10.8s with free RAM down to 1.14 GB
(zram swap absorbed the rest); memj took 21.5s and kept 1.78 GB free. That
synthetic test doesn't show the cost memj avoids: real compilers keep touching
their memory, so swapping them makes the build and the whole desktop crawl.

## Reading `-v` output

`memj -v` logs every decision, stamped with seconds since it started:

| line | meaning |
| --- | --- |
| `start KEY (expect SIZE)` | a job appeared; SIZE is its peak from earlier builds, or the guess for unknown jobs |
| `done KEY (peak SIZE)` | a job ended; its peak goes into the history |
| `+slot (N/CAP out, ...)` | a token was added: there's room for another job of the guessed size |
| `-slot (N/CAP out, ...)` | an unused token was taken back: free memory is short, or a job is paused |
| `holding (...)` | every 2s while no token is being added, with the numbers behind it: free memory, growth still expected from running jobs, headroom left after the reserve, and memory stalls |
| `paused KEY (SIZE), ...` | free memory fell below the reserve, so the newest job that's still growing was stopped |
| `queued KEY behind paused jobs` | a job started while another was paused and memory was short, so it waits its turn |
| `resumed KEY (why)` | `room again`; `nothing else running`; or `running jobs stopped growing`, so waiting longer wouldn't free anything |
| `KEY was resumed by something else` | e.g. `fg` after Ctrl-Z; memj stops counting it as paused |

The last line sums up the build: how many jobs ran at most and on average,
peak memory use, how long jobs were held back, and how many were paused and
for how long in total.

## Benchmark on a real build

```sh
bench/real.sh          # -j = CPU count
bench/real.sh 8        # or pick a job count
```

It builds polars (334 crates, release) from clean three times: plain
`cargo build -jN`, memj with no history, and memj again with history. For
each run it records wall time, lowest free RAM, extra swap used, and memory
stall time from `/proc/pressure/memory`. **Full stall** is the number of
seconds every task was stuck waiting on memory, which is when the desktop
freezes. Results are appended to `~/.cache/memj-bench/results.csv`.
Set `DEPS` to build something else, and `PROFILE` for another cargo profile.

On a machine with plenty of free RAM the build never runs short, so nothing
is measured. `HOLD=6G bench/real.sh` ties up 6 GB of incompressible memory
for the whole benchmark, like a browser and editor already open, and every
run gets the same squeeze. Pick HOLD so free RAM minus HOLD is a bit less
than the build needs; the script prints what's left before it starts.

On a 15 GB laptop with about 7 GB free and no HOLD, the polars build peaked
at about 3 GB. All three runs took 153–167s with about 2s of full stall, so
memj adds no slowdown when memory is fine.

The plain run is meant to overload memory, so save your work first.

### Without swap

On GitHub's `ubuntu-24.04` runners (4 CPUs, 16 GB), with swap off and `HOLD`
leaving only a few GiB free (`.github/workflows/bench.yml`, one run of each):

| free RAM | jobs | plain `cargo build` | memj, no history | memj, with history |
| --- | --- | --- | --- | --- |
| ~3.7 GiB | 4 | 329s | 355s | 349s |
| ~3.7 GiB | 8 | 339s | 454s | 453s |
| ~2.5 GiB | 4 | 456s | 455s | 493s |
| ~2.5 GiB | 8 | VM shut down | 485s | 535s |
| ~1.9 GiB | 4 | VM shut down | VM shut down | VM shut down |
| ~1.9 GiB | 8 | VM shut down | 679s | 636s |

Plain cargo finished 3 of the 6 cases and memj 5. The shutdowns are what
running out of memory looks like on these runners, but a dead VM leaves no
log to confirm it. Plain and memj ran on separate VMs, whose speed varies a
lot, so don't read the differences in time as memj's cost.

With swap on, memj never held a job back or paused one: the idle `HOLD` memory
was swapped out, and every build had the room it needed.

## One budget for every build: `memj --daemon`

Two builds in two terminals each think they own the machine. Run memj as a
daemon and every `make`, `cargo build` and `ninja` shares one memory-aware
pool of job slots, without typing `memj`:

```sh
install -Dm644 contrib/memj.service ~/.config/systemd/user/memj.service
systemctl --user enable --now memj
```

Then add one line to your shell config:

```sh
memj --print-env fish | source        # ~/.config/fish/config.fish
eval "$(memj --print-env sh)"         # ~/.bashrc or ~/.zshrc
```

The line only sets `MAKEFLAGS` while the daemon is running (it checks the
daemon's pid, not just that the FIFO exists), so new shells never point
builds at a jobserver that isn't there. Shells opened before the daemon
started build as usual.

`memj --status` shows what the daemon is doing (updated every second):

```
memj daemon, pid 1225963, up 2s
slots: 1 of 2 handed out (0 unused), plus one free job per build
memory: 3.9G available, keeping 762M free
jobs: 2 running, 0 paused; 0 done, 0 paused so far
     52M hog:2  (/home/me/src/proj)
     52M hog:2  (/home/me/src/proj)
```

Three things to know:

- A shell that was opened while the daemon ran keeps its `MAKEFLAGS` after
  the daemon stops. In that shell make warns and builds with `-j1`, and cargo
  warns and uses its own default. Open a new shell, or run
  `set -e MAKEFLAGS CARGO_MAKEFLAGS` (fish) / `unset MAKEFLAGS CARGO_MAKEFLAGS`.
- If the daemon is killed with `SIGKILL` (for example by the OOM killer), its
  FIFO stays behind, and make blocks forever when it opens a FIFO nobody
  serves. The systemd unit removes it when the service stops, and new shells
  skip it because the pid is dead.
- An alias such as `alias make='make -j12'` overrides the daemon: make warns
  `-j12 forced in submake` and runs its own jobserver.

## What it has learned

```sh
memj --history
```

lists every job memj has seen in this directory's builds, biggest first,
with its peak memory.

## Install

Prebuilt static binaries for x86_64 and aarch64 are on the
[releases page](https://github.com/irrationalpi2008-bot/memj/releases):

```sh
curl -L https://github.com/irrationalpi2008-bot/memj/releases/latest/download/memj-$(uname -m)-unknown-linux-musl.tar.gz | tar xz
install -Dm755 memj-*/memj ~/.local/bin/memj
```

The included `memj.service` expects `~/.cargo/bin/memj`; edit its path if you
install elsewhere. Or build from source:

```sh
cargo install --git https://github.com/irrationalpi2008-bot/memj
```

Arch: `contrib/PKGBUILD` (also installs the systemd user service).

Linux only: memj reads `/proc` and uses Linux process control.

## Options

| flag | meaning |
| --- | --- |
| `-j, --jobs N` | never run more than N jobs (default: CPU count) |
| `-r, --reserve SIZE` | memory to keep free, e.g. `2G`, `512M` |
| `--no-pause` | only stop starting jobs, never pause running ones |
| `-v, --verbose` | log every decision |
| `-q, --quiet` | no summary line or warnings |
| `--style auto\|fifo\|pipe` | jobserver style (see below) |
| `--history` | show learned job sizes for this directory |
| `--daemon` | shared jobserver for every build |
| `--print-env fish\|sh` | shell lines that point builds at the daemon |
| `--status` | what the running daemon is doing: slots, memory, jobs |

Don't pass `-j` to the build command itself: `make -j8` makes its own
jobserver and ignores memj. memj warns if you do.

## Compatibility

| tool | works with |
| --- | --- |
| GNU Make 4.4+ | fifo and pipe |
| GNU Make 4.0–4.3 (Ubuntu 22.04/24.04, Debian 12) | pipe |
| cargo, rustc | fifo and pipe |
| ninja 1.13+ | fifo |

`--style auto` (the default) uses fifo unless the installed `make` is older
than 4.4, since a cargo build script may call make. The daemon always uses
fifo, so it needs make 4.4+ or ninja 1.13+; cargo works either way.

## Limits

- It controls new jobs per build. It can't make one job use less memory: a
  single 20 GB link step on a 16 GB machine is still too big.
- Build tools that don't use the jobserver protocol run as usual, without
  memj's limits.
- Paused jobs keep the memory they already have, and only stop growing.
- If memj itself is killed with `SIGKILL` while it has jobs paused, they stay
  stopped; `pkill -CONT -f <tool>` frees them. Any
  other way of stopping memj, Ctrl-C included, resumes them first.

## Status

Early. Tested with GNU Make 4.4, cargo 1.100 and ninja 1.13 on Linux 7.x. It
helps builds finish when memory is short, but it can't guarantee it (see the
benchmark without swap).

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.

Unless you say otherwise, any contribution you submit for inclusion in memj is
dual licensed as above, without any additional terms or conditions.
