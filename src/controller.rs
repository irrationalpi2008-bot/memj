//! The main loop: watch memory, hand out or take back tokens, pause jobs
//! when the system is about to run out.

use crate::history::History;
use crate::jobserver::Jobserver;
use crate::mem::{self, MemInfo, Psi, fmt_size};
use crate::tracker::{Source, Tracker};
use anyhow::Result;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(100);
/// How often the daemon rewrites its status file.
const STATUS_EVERY: Duration = Duration::from_secs(1);
/// How often an idle daemon looks for builds.
const IDLE_TICK: Duration = Duration::from_secs(1);
/// Don't start new jobs while tasks are stalled on memory more than this % of the time.
const PSI_ADMIT: f64 = 10.0;
/// Pause a job when everything is stalled on memory this % of the time.
const PSI_PAUSE: f64 = 10.0;
/// Resume once full stalls drop below this.
const PSI_RESUME: f64 = 2.0;
/// Minimum gap between pause/resume actions, so we don't thrash.
const PAUSE_GAP: Duration = Duration::from_secs(1);
/// Don't pause a job with less than this left to grow before its known peak.
const MIN_LEFT: u64 = 64 << 20;
/// Resume a paused job anyway once no running job has grown for this long.
const STUCK: Duration = Duration::from_secs(10);
/// A job counts as growing if its memory went up within this window.
const GROWING: Duration = Duration::from_secs(2);

pub struct Config {
    /// Tokens to hand out at most (the top-level client gets one job free).
    pub cap_tokens: usize,
    pub reserve: u64,
    pub pause: bool,
    pub verbose: bool,
}

#[derive(Default)]
pub struct Stats {
    pub jobs: usize,
    pub max_running: usize,
    pub peak_used: u64,
    pub held_back: Duration,
    pub pauses: usize,
    /// Job-seconds spent paused (two jobs paused for 3s = 6s).
    pub paused_time: Duration,
    /// Sum over ticks of running jobs, for the average.
    pub job_ticks: u64,
    pub ticks: u64,
}

impl Stats {
    /// Average number of jobs running, over the time any job was running.
    pub fn avg_running(&self) -> f64 {
        if self.ticks == 0 {
            0.0
        } else {
            self.job_ticks as f64 / self.ticks as f64
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Grant,
    Reclaim,
    Hold,
}

pub struct Snapshot {
    pub available: u64,
    pub reserve: u64,
    pub psi_some: f64,
    /// Memory running jobs are still expected to allocate.
    pub pending: u64,
    /// Tokens sitting unclaimed in the FIFO.
    pub idle: usize,
    /// Tokens in circulation (idle + held by clients).
    pub out: usize,
    pub cap: usize,
    /// Expected size of a job we know nothing about yet.
    pub guess: u64,
    pub paused: usize,
}

impl Snapshot {
    /// Free memory left once the reserve, growing jobs and unclaimed tokens
    /// are accounted for.
    pub fn headroom(&self) -> i64 {
        self.available as i64
            - self.reserve as i64
            - self.pending as i64
            - (self.idle as u64 * self.guess) as i64
    }
}

pub fn decide(s: &Snapshot) -> Action {
    // Take back unclaimed tokens only when memory is short right now. A
    // prediction that running jobs will grow is not a reason: in a release
    // build, rustc picks up idle tokens for its parallel codegen threads, and
    // those threads are part of the job's predicted size already. Taking
    // their tokens away serializes codegen of the build's biggest crates,
    // which are usually on the critical path.
    let free_now = s.available as i64 - s.reserve as i64;
    // While a job is paused, a token that comes back should stay with memj,
    // not start another job.
    if s.idle > 0 && (s.paused > 0 || free_now < (s.idle as u64 * s.guess) as i64) {
        return Action::Reclaim;
    }
    // Only add a token when none is waiting: an idle token means no client
    // currently wants one.
    if s.idle == 0
        && s.out < s.cap
        && s.paused == 0
        // Stalls only hold new jobs back once memory is getting short;
        // with plenty free, the pressure isn't coming from the build.
        && (s.psi_some < PSI_ADMIT || s.available >= s.reserve.saturating_mul(2))
        && s.headroom() >= s.guess as i64
    {
        return Action::Grant;
    }
    Action::Hold
}

static START: OnceLock<Instant> = OnceLock::new();

/// Verbose log line, stamped with seconds since memj started.
macro_rules! vlog {
    ($($a:tt)*) => {
        eprintln!(
            "memj: [{:6.1}s] {}",
            START.get_or_init(Instant::now).elapsed().as_secs_f64(),
            format_args!($($a)*)
        )
    };
}

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL.store(sig, Ordering::Relaxed);
}

pub fn install_signal_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
}

fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

/// Reaps every finished child (memj is a subreaper, so orphaned build
/// processes land here too). Returns the build command's exit code once it ends.
fn reap(root: i32) -> Option<i32> {
    let mut code = None;
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return code;
        }
        if pid == root {
            code = Some(exit_code(status));
        }
    }
}

fn signal_job(members: &[i32], sig: libc::c_int) {
    for &pid in members {
        unsafe { libc::kill(pid, sig) };
    }
}

/// Stops a job and everything under it, including processes it forked since
/// the last scan (which `members` doesn't know about yet). Returns the full
/// list, so a later SIGCONT reaches them all.
fn stop_job(members: &[i32]) -> Vec<i32> {
    signal_job(members, libc::SIGSTOP);
    let mut all: Vec<i32> = members.to_vec();
    // Stopped processes can't fork any more, so a couple of passes over
    // /proc catch everything that slipped through.
    for _ in 0..3 {
        let known: std::collections::HashSet<i32> = all.iter().copied().collect();
        let new: Vec<i32> = crate::tracker::children_of(&known)
            .into_iter()
            .filter(|p| !known.contains(p))
            .collect();
        if new.is_empty() {
            break;
        }
        signal_job(&new, libc::SIGSTOP);
        all.extend(new);
    }
    all
}

fn resume_all(tracker: &mut Tracker) {
    for j in tracker.jobs.values_mut().filter(|j| j.paused) {
        signal_job(&j.members, libc::SIGCONT);
        j.paused = false;
    }
}

/// Should memj pause a job? When free memory is below the reserve, yes.
/// When tasks are stalling on memory but there's still plenty free, the
/// pressure comes from somewhere else (another program swapping in), and
/// stopping build jobs wouldn't help, so only count stalls once free memory
/// is getting close to the reserve.
fn in_danger(available: u64, reserve: u64, full10: f64) -> bool {
    available < reserve || (full10 > PSI_PAUSE && available < reserve.saturating_mul(2))
}

/// Which running job to pause, from `(pid, started, worth pausing)`.
///
/// The oldest job always keeps running so the build makes progress. Of the
/// rest, the newest one that is still allocating is paused: older jobs are
/// closer to done, and other jobs are often waiting on them, since build
/// tools start the crates everything depends on first. Pausing the biggest
/// job instead tended to stall the build's critical path.
fn pick_victim(running: impl Iterator<Item = (i32, Instant, bool)>) -> Option<i32> {
    let running: Vec<_> = running.collect();
    let oldest = running.iter().min_by_key(|r| r.1)?.0;
    running
        .iter()
        .filter(|r| r.0 != oldest && r.2)
        .max_by_key(|r| r.1)
        .map(|r| r.0)
}

/// While a job is paused, the tokens of jobs that finish go straight back to
/// the build tool, which starts new jobs with them before memj can take them
/// back. Those new jobs would then hold the memory the paused job is waiting
/// for. So a job that starts while another is paused is paused right away
/// (before it has allocated much) and resumes after the jobs paused before it.
fn queue_newcomers(tracker: &mut Tracker, cfg: &Config, st: &mut Stats, danger: bool) {
    // With memory to spare, new jobs can run next to the paused one.
    if !danger {
        return;
    }
    let Some(first_pause) = tracker
        .jobs
        .values()
        .filter(|j| j.paused)
        .filter_map(|j| j.paused_at)
        .min()
    else {
        return;
    };
    // The oldest running job always runs, so the build keeps moving.
    let oldest = tracker
        .jobs
        .iter()
        .filter(|(_, j)| !j.paused)
        .min_by_key(|(_, j)| j.started)
        .map(|(&p, _)| p);
    for (&pid, j) in tracker.jobs.iter_mut() {
        if j.paused || Some(pid) == oldest || j.started <= first_pause {
            continue;
        }
        j.members = stop_job(&j.members);
        j.paused = true;
        j.paused_at = Some(Instant::now());
        st.pauses += 1;
        if cfg.verbose {
            vlog!("queued {} behind paused jobs", j.key);
        }
    }
}

fn pause_step(
    tracker: &mut Tracker,
    mem: MemInfo,
    psi: Psi,
    cfg: &Config,
    st: &mut Stats,
    last: &mut Instant,
) {
    let danger = in_danger(mem.available, cfg.reserve, psi.full10);
    queue_newcomers(tracker, cfg, st, danger);
    if last.elapsed() < PAUSE_GAP {
        return;
    }
    let running: Vec<i32> = tracker
        .jobs
        .iter()
        .filter(|(_, j)| !j.paused)
        .map(|(&p, _)| p)
        .collect();
    let victim = || {
        pick_victim(running.iter().map(|p| {
            let j = &tracker.jobs[p];
            // Pausing a job that isn't growing, or that is about to reach
            // its known peak, saves nothing. One past its estimate might
            // keep growing, so it counts.
            let left = j.expected.saturating_sub(j.rss);
            let overrun = j.rss > j.expected + MIN_LEFT / 4;
            let worth = j.grew_at.elapsed() < GROWING && (overrun || left >= MIN_LEFT);
            (*p, j.started, worth)
        }))
    };
    if let Some(victim) = danger.then(victim).flatten() {
        let j = tracker.jobs.get_mut(&victim).unwrap();
        j.members = stop_job(&j.members);
        j.paused = true;
        j.paused_at = Some(Instant::now());
        st.pauses += 1;
        *last = Instant::now();
        if cfg.verbose {
            vlog!(
                "paused {} ({}), {} available, stalled {:.0}%",
                j.key,
                fmt_size(j.rss),
                fmt_size(mem.available),
                psi.full10
            );
        }
        return;
    }
    let Some(&pid) = tracker
        .jobs
        .iter()
        .filter(|(_, j)| j.paused)
        .min_by_key(|(_, j)| j.started)
        .map(|(p, _)| p)
    else {
        return;
    };
    // If nothing still running is allocating, waiting won't free anything:
    // the running jobs may be stuck on the paused one (two halves of a
    // pipe), or never end (a server the build left behind). Resume rather
    // than hang the build.
    let stuck = running
        .iter()
        .all(|p| tracker.jobs[p].grew_at.elapsed() >= STUCK);
    let j = tracker.jobs.get_mut(&pid).unwrap();
    // Room for the job to keep growing. If it's already past its guess,
    // assume it has another quarter to go, so we don't resume it only to
    // pause it again a second later.
    let needs = cfg.reserve + j.expected.saturating_sub(j.rss).max(j.rss / 4);
    let quiet = psi.full10 < PSI_RESUME || mem.available >= cfg.reserve.saturating_mul(2);
    let calm = quiet && mem.available > needs;
    if calm || running.is_empty() || stuck {
        signal_job(&j.members, libc::SIGCONT);
        j.paused = false;
        *last = Instant::now();
        if cfg.verbose {
            let why = if calm {
                "room again"
            } else if running.is_empty() {
                "nothing else running"
            } else {
                "running jobs stopped growing"
            };
            vlog!("resumed {} ({why})", j.key);
        }
    }
}

pub enum Mode {
    /// Wrapping one build command: run until it exits.
    Wrap { root: i32, project: String },
    /// Shared jobserver for every build that has it in its environment:
    /// run until signalled, writing a status file for `memj --status`.
    Daemon {
        needle: String,
        status: std::path::PathBuf,
    },
}

const SAVE_EVERY: Duration = Duration::from_secs(60);
/// Daemon: re-count tokens after no build has run for this long.
const RESYNC_AFTER: Duration = Duration::from_secs(5);
/// How often -v explains why no slot is being added.
const HOLD_LOG_EVERY: Duration = Duration::from_secs(2);

/// What `memj --status` shows.
fn status_text(
    tracker: &Tracker,
    mem: MemInfo,
    cfg: &Config,
    out: usize,
    idle: usize,
    st: &Stats,
) -> String {
    let paused = tracker.jobs.values().filter(|j| j.paused).count();
    let mut t = format!(
        "memj daemon, pid {}, up {}s\n\
         slots: {} of {} handed out ({} unused), plus one free job per build\n\
         memory: {} available, keeping {} free\n\
         jobs: {} running, {} paused; {} done, {} paused so far\n",
        std::process::id(),
        START.get_or_init(Instant::now).elapsed().as_secs(),
        out,
        cfg.cap_tokens,
        idle,
        fmt_size(mem.available),
        fmt_size(cfg.reserve),
        tracker.jobs.len() - paused,
        paused,
        st.jobs,
        st.pauses,
    );
    let mut jobs: Vec<_> = tracker.jobs.values().collect();
    jobs.sort_by_key(|j| j.started);
    for j in jobs {
        t += &format!(
            "  {:>6} {}{}  ({})\n",
            fmt_size(j.rss),
            j.key,
            if j.paused { " [paused]" } else { "" },
            j.project
        );
    }
    t
}

fn fmt_headroom(h: i64) -> String {
    if h < 0 {
        format!("-{}", fmt_size(h.unsigned_abs()))
    } else {
        fmt_size(h as u64)
    }
}

/// Wrap mode returns the build's exit code; daemon mode returns 0 once stopped.
pub fn run(mode: Mode, js: &Jobserver, hist: &mut History, cfg: &Config) -> Result<(i32, Stats)> {
    let mut status = None;
    let (root, fallback, mut tracker) = match mode {
        Mode::Wrap { root, project } => (
            Some(root),
            project.clone(),
            Tracker::new(Source::Children(project)),
        ),
        // Nothing building: a project nobody has seen gets the default guess.
        Mode::Daemon {
            needle,
            status: path,
        } => {
            status = Some(path);
            (None, String::new(), Tracker::new(Source::Env(needle)))
        }
    };
    let r = run_loop(
        &mut tracker,
        root,
        &fallback,
        status.as_deref(),
        js,
        hist,
        cfg,
    );
    if r.is_err() {
        // Don't leave the build's jobs stopped behind us.
        resume_all(&mut tracker);
    }
    r
}

fn run_loop(
    tracker: &mut Tracker,
    root: Option<i32>,
    fallback: &str,
    status: Option<&std::path::Path>,
    js: &Jobserver,
    hist: &mut History,
    cfg: &Config,
) -> Result<(i32, Stats)> {
    START.get_or_init(Instant::now);
    let mut st = Stats::default();
    let mut out = 0usize;
    let mut last_pause = Instant::now() - PAUSE_GAP;
    let mut last_save = Instant::now();
    let mut forwarded = false;
    let mut last_hold_log = Instant::now();
    let mut idle_since = Instant::now();
    let mut last_tick = Instant::now();
    let mut last_status = Instant::now() - STATUS_EVERY;

    loop {
        let finish = |tracker: &mut Tracker, hist: &mut History, st: &mut Stats| {
            resume_all(tracker);
            for d in tracker.scan(hist) {
                st.jobs += 1;
                hist.record(&d.project, &d.key, d.peak);
            }
        };
        let sig = SIGNAL.load(Ordering::Relaxed);
        match root {
            Some(root) => {
                if let Some(code) = reap(root) {
                    finish(tracker, hist, &mut st);
                    return Ok((code, st));
                }
                if sig != 0 && !forwarded {
                    resume_all(tracker);
                    unsafe { libc::kill(root, sig) };
                    forwarded = true;
                }
            }
            None => {
                if sig != 0 {
                    finish(tracker, hist, &mut st);
                    return Ok((0, st));
                }
                // A client killed while holding tokens (Ctrl-C, OOM) takes
                // them with it, and `out` would count them forever. Once no
                // build has run for a while, every token out is in the pool.
                if tracker.jobs.is_empty() && tracker.clients() == 0 {
                    if idle_since.elapsed() >= RESYNC_AFTER {
                        out = js.idle();
                    }
                } else {
                    idle_since = Instant::now();
                }
                if last_save.elapsed() >= SAVE_EVERY {
                    if let Err(e) = hist.save() {
                        eprintln!("memj: couldn't save job history: {e:#}");
                    }
                    last_save = Instant::now();
                }
            }
        }

        let mem = mem::read_meminfo()?;
        let psi = mem::read_psi();
        for d in tracker.scan(hist) {
            st.jobs += 1;
            if cfg.verbose {
                vlog!("done {} (peak {})", d.key, fmt_size(d.peak));
            }
            hist.record(&d.project, &d.key, d.peak);
        }
        for j in tracker.jobs.values_mut().filter(|j| j.resumed_elsewhere) {
            j.resumed_elsewhere = false;
            if cfg.verbose {
                vlog!("{} was resumed by something else", j.key);
            }
        }
        if cfg.verbose {
            for (key, expected) in tracker.take_started() {
                vlog!("start {key} (expect {})", fmt_size(expected));
            }
        }
        let now = Instant::now();
        let paused_now = tracker.jobs.values().filter(|j| j.paused).count() as u32;
        st.paused_time += (now - last_tick) * paused_now;
        last_tick = now;
        st.max_running = st.max_running.max(tracker.jobs.len());
        if !tracker.jobs.is_empty() {
            st.ticks += 1;
            st.job_ticks += tracker.jobs.len() as u64;
        }
        st.peak_used = st.peak_used.max(mem.total.saturating_sub(mem.available));

        if cfg.pause && !forwarded {
            pause_step(tracker, mem, psi, cfg, &mut st, &mut last_pause);
        }

        if let Some(path) = status
            && last_status.elapsed() >= STATUS_EVERY
        {
            last_status = Instant::now();
            let text = status_text(tracker, mem, cfg, out, js.idle(), &st);
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }

        let guess = tracker.guess(hist, fallback);
        let snap = Snapshot {
            available: mem.available,
            reserve: cfg.reserve,
            psi_some: psi.some10,
            // Before any job shows up, the build's first job (the one every
            // client gets without a token) is still on its way: count it.
            // A daemon has no build of its own, so nothing is on its way.
            pending: tracker.pending()
                + if tracker.jobs.is_empty() && root.is_some() {
                    guess
                } else {
                    0
                },
            idle: js.idle(),
            out,
            cap: cfg.cap_tokens,
            guess,
            paused: tracker.jobs.values().filter(|j| j.paused).count(),
        };
        match decide(&snap) {
            Action::Grant => {
                js.put()?;
                out += 1;
                if cfg.verbose {
                    vlog!(
                        "+slot ({}/{} out, {} jobs running, {} available, {} still to grow, headroom {})",
                        out,
                        cfg.cap_tokens,
                        tracker.jobs.len(),
                        fmt_size(mem.available),
                        fmt_size(snap.pending),
                        fmt_size(snap.headroom().max(0) as u64)
                    );
                }
            }
            Action::Reclaim => {
                if js.take() {
                    out = out.saturating_sub(1);
                    if cfg.verbose {
                        vlog!(
                            "-slot ({out}/{} out, {} available, {})",
                            cfg.cap_tokens,
                            fmt_size(mem.available),
                            if snap.paused > 0 {
                                "a job is paused"
                            } else {
                                "memory short"
                            }
                        );
                    }
                }
            }
            Action::Hold => {
                if snap.idle == 0 && snap.out < snap.cap {
                    st.held_back += TICK;
                    if cfg.verbose && last_hold_log.elapsed() >= HOLD_LOG_EVERY {
                        last_hold_log = Instant::now();
                        vlog!(
                            "holding ({}/{} out, {} jobs running, {} paused, {} available, {} still to grow, headroom {}, next job guessed {}, stalled some {:.0}% full {:.0}%)",
                            out,
                            cfg.cap_tokens,
                            tracker.jobs.len(),
                            snap.paused,
                            fmt_size(mem.available),
                            fmt_size(snap.pending),
                            fmt_headroom(snap.headroom()),
                            fmt_size(snap.guess),
                            psi.some10,
                            psi.full10
                        );
                    }
                }
            }
        }
        // A daemon with no build to watch only needs to notice the next
        // one: its first job doesn't wait on memj (the token is already in
        // the pool), so look ten times less often and save the CPU.
        let idle_daemon = root.is_none() && tracker.jobs.is_empty() && tracker.clients() == 0;
        std::thread::sleep(if idle_daemon { IDLE_TICK } else { TICK });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    fn snap() -> Snapshot {
        Snapshot {
            available: 8 * G,
            reserve: G,
            psi_some: 0.0,
            pending: 0,
            idle: 0,
            out: 0,
            cap: 11,
            guess: G,
            paused: 0,
        }
    }

    #[test]
    fn grants_when_there_is_room() {
        assert_eq!(decide(&snap()), Action::Grant);
    }

    #[test]
    fn holds_at_cap() {
        assert_eq!(decide(&Snapshot { out: 11, ..snap() }), Action::Hold);
    }

    #[test]
    fn holds_when_a_token_is_waiting() {
        assert_eq!(
            decide(&Snapshot {
                idle: 1,
                out: 1,
                ..snap()
            }),
            Action::Hold
        );
    }

    #[test]
    fn holds_when_jobs_will_fill_memory() {
        // 8G available, 1G reserve, running jobs still growing by 6.5G.
        let s = Snapshot {
            pending: 6 * G + G / 2,
            out: 3,
            ..snap()
        };
        assert_eq!(decide(&s), Action::Hold);
    }

    #[test]
    fn holds_under_pressure_or_while_paused() {
        let tight = Snapshot {
            available: G + 3 * G / 4,
            guess: G / 2,
            ..snap()
        };
        assert_eq!(
            decide(&Snapshot {
                psi_some: 25.0,
                ..tight
            }),
            Action::Hold
        );
        assert_eq!(decide(&Snapshot { ..tight }), Action::Grant);
        // Plenty free: stalls are someone else's.
        assert_eq!(
            decide(&Snapshot {
                psi_some: 25.0,
                ..snap()
            }),
            Action::Grant
        );
        assert_eq!(
            decide(&Snapshot {
                paused: 1,
                ..snap()
            }),
            Action::Hold
        );
    }

    #[test]
    fn keeps_idle_tokens_when_only_predicted_short() {
        // Running jobs are expected to grow past free memory, but memory is
        // fine right now: leave the idle token for rustc's codegen threads,
        // and don't add more.
        let s = Snapshot {
            pending: 7 * G,
            idle: 1,
            out: 4,
            ..snap()
        };
        assert_eq!(decide(&s), Action::Hold);
        assert_eq!(decide(&Snapshot { idle: 0, ..s }), Action::Hold);
    }

    #[test]
    fn reclaims_idle_tokens_while_a_job_is_paused() {
        let s = Snapshot {
            idle: 1,
            out: 3,
            paused: 1,
            ..snap()
        };
        assert_eq!(decide(&s), Action::Reclaim);
    }

    #[test]
    fn reclaims_idle_tokens_when_short() {
        let s = Snapshot {
            available: 2 * G,
            idle: 2,
            out: 4,
            ..snap()
        };
        assert_eq!(decide(&s), Action::Reclaim);
    }

    #[test]
    fn pauses_newest_growing_job_but_never_the_oldest() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Oldest (1) is growing but protected; 4 is newest but not growing.
        let jobs = [
            (1, at(0), true),
            (2, at(1), true),
            (3, at(2), true),
            (4, at(3), false),
        ];
        assert_eq!(pick_victim(jobs.into_iter()), Some(3));
        // Only the oldest is growing: nothing to pause.
        let jobs = [(1, at(0), true), (2, at(1), false)];
        assert_eq!(pick_victim(jobs.into_iter()), None);
        assert_eq!(pick_victim([(1, at(0), true)].into_iter()), None);
        assert_eq!(pick_victim([].into_iter()), None);
    }

    #[test]
    fn danger_needs_low_memory() {
        assert!(in_danger(G / 2, G, 0.0));
        assert!(in_danger(G + G / 2, G, 30.0));
        assert!(!in_danger(G + G / 2, G, 5.0));
        // Stalls with plenty free are someone else's problem.
        assert!(!in_danger(4 * G, G, 50.0));
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(2 << 8), 2);
        assert_eq!(exit_code(libc::SIGKILL), 128 + 9);
    }
}
