//! Finds the build's jobs in /proc and measures their memory.
//!
//! A "job" is the first process below an orchestrator (make, cargo, ninja, a
//! shell...) that isn't itself an orchestrator: rustc, cc, ld, a build
//! script. Everything a job spawns (cc1, the linker under rustc) is counted
//! as part of that job.

use crate::history::History;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::rc::Rc;
use std::time::{Duration, Instant};

const ORCHESTRATORS: &[&str] = &[
    "make", "gmake", "ninja", "samu", "cargo", "cmake", "ctest", "meson", "sh", "bash", "dash",
    "zsh", "fish", "env", "xargs", "time", "nice", "ionice", "timeout", "rustup", "memj",
];

/// How long after pausing a job its state must show it stopped.
const RESUME_CHECK: Duration = Duration::from_secs(1);
/// RSS increase between two scans that counts as "still growing".
const GROWTH: u64 = 16 << 20;

pub struct Job {
    pub key: String,
    /// Directory the build was started in, for the history.
    pub project: String,
    comm: String,
    pub started: Instant,
    pub rss: u64,
    pub peak: u64,
    pub expected: u64,
    pub paused: bool,
    /// When it was last paused.
    pub paused_at: Option<Instant>,
    /// Set when a paused job was found running again without memj
    /// resuming it; the controller logs and clears it.
    pub resumed_elsewhere: bool,
    /// Last time the job's memory went up noticeably. Pausing a job that
    /// isn't growing frees nothing, so only growing jobs get paused.
    pub grew_at: Instant,
    grew_from: u64,
    /// The job's own pid plus every process under it, from the last scan.
    pub members: Vec<i32>,
}

/// Jobserver clients: the top of a build.
const CLIENTS: &[&str] = &["make", "gmake", "ninja", "samu", "cargo"];

/// Where to look for builds.
pub enum Source {
    /// Everything under this process (memj wrapping a command). The project
    /// is used if the build tool's directory can't be read.
    Children(String),
    /// Builds anywhere whose environment contains this jobserver path
    /// (memj --daemon).
    Env(String),
}

pub struct Tracker {
    me: i32,
    source: Source,
    /// Env mode: whether each client process uses our jobserver, keyed by
    /// pid, with its comm so an exec gets re-checked.
    uses_us: HashMap<i32, (String, bool)>,
    page: u64,
    pub jobs: HashMap<i32, Job>,
    /// Orchestrators seen, with their comm, so we only re-check them after exec.
    /// Processes that aren't jobs, with their comm (so they're re-checked
    /// after an exec) and whether to ignore everything under them too.
    skip: HashMap<i32, (String, bool)>,
    done: Vec<Done>,
    /// Jobs found since the last `take_started`, with their expected peak.
    started: Vec<(String, u64)>,
    /// Build clients (top-level processes) seen in the last scan.
    clients: usize,
}

/// A job that ended.
pub struct Done {
    pub project: String,
    pub key: String,
    pub peak: u64,
}

struct Stat {
    pid: i32,
    ppid: i32,
    comm: String,
    /// R, S, D, T (stopped), ...
    state: char,
}

fn read_stat(pid: i32) -> Option<Stat> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s.get(open + 1..close)?.to_string();
    let mut rest = s.get(close + 2..)?.split_whitespace();
    let state = rest.next()?.chars().next()?;
    let ppid = rest.next()?.parse().ok()?;
    Some(Stat {
        pid,
        ppid,
        comm,
        state,
    })
}

/// Every process on the machine.
fn read_all() -> HashMap<i32, Stat> {
    let mut all = HashMap::new();
    if let Ok(dir) = fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if let Some(st) = read_stat(pid) {
                all.insert(pid, st);
            }
        }
    }
    all
}

/// Direct children of `pid`, from every thread's `children` file (a child
/// is listed under the thread that forked it). None if the kernel doesn't
/// provide these files.
fn read_children(pid: i32) -> Option<Vec<i32>> {
    let mut out = Vec::new();
    let tasks = fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let mut any = false;
    for t in tasks.flatten() {
        let Ok(text) = fs::read_to_string(t.path().join("children")) else {
            continue;
        };
        any = true;
        out.extend(
            text.split_whitespace()
                .filter_map(|c| c.parse::<i32>().ok()),
        );
    }
    any.then_some(out)
}

/// `root`'s descendants (not `root` itself). None if the kernel doesn't
/// list children in /proc.
fn read_tree(root: i32) -> Option<HashMap<i32, Stat>> {
    let mut all = HashMap::new();
    let mut queue = read_children(root)?;
    while let Some(pid) = queue.pop() {
        if all.contains_key(&pid) {
            continue;
        }
        // Gone already, or not readable: skip it and its children.
        let Some(st) = read_stat(pid) else { continue };
        all.insert(pid, st);
        queue.extend(read_children(pid).unwrap_or_default());
    }
    Some(all)
}

fn rss(page: u64, pid: i32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * page)
}

fn pss(pid: i32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    let line = s.lines().find_map(|l| l.strip_prefix("Pss:"))?;
    Some(line.split_whitespace().next()?.parse::<u64>().ok()? * 1024)
}

/// A forked child that hasn't exec'd still has its parent's command line.
fn forked_without_exec(pid: i32, ppid: i32) -> bool {
    let argv = read_cmdline(pid);
    !argv.is_empty() && argv == read_cmdline(ppid)
}

/// Memory used by the processes of one job. Summed RSS counts pages that
/// forked processes share once per process, so those jobs are summed by PSS,
/// which splits shared pages. PSS walks the page tables, so it isn't used
/// otherwise.
fn job_memory(page: u64, pids: &[i32], forked: bool) -> u64 {
    pids.iter()
        .map(|&pid| {
            forked
                .then(|| pss(pid))
                .flatten()
                .unwrap_or_else(|| rss(page, pid))
        })
        .sum()
}

fn read_cmdline(pid: i32) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            b.split(|&c| c == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn has_ancestor_in(pid: i32, set: &HashSet<i32>, all: &HashMap<i32, Stat>) -> bool {
    let mut p = all.get(&pid).map(|s| s.ppid);
    // Bounded walk, in case of a ppid loop from a racy read.
    for _ in 0..64 {
        match p {
            Some(pp) if pp > 1 => {
                if set.contains(&pp) {
                    return true;
                }
                p = all.get(&pp).map(|s| s.ppid);
            }
            _ => return false,
        }
    }
    false
}

enum Kind {
    /// A build job: count it and everything under it.
    Job,
    /// Not a job (make, a shell...); look at its children.
    Pass,
    /// Not part of the build at all; ignore it and everything under it.
    Prune,
}

/// A program the build produced, which cargo runs for `cargo run` or
/// `cargo test`: a server, a GUI, a test binary. Only asked about processes
/// cargo started itself; a make recipe running a tool it built is build
/// work. Build scripts are the exception: they are part of the build. (Tools
/// a build script compiled and runs have the build script as parent.)
fn is_built_program(argv0: &str) -> bool {
    let name = basename(argv0);
    // cargo passes a relative path (`target/debug/app`) when the target
    // dir is under the current directory.
    argv0.split('/').rev().skip(1).any(|p| p == "target")
        && !name.starts_with("build-script-")
        && !name.starts_with("build_script_")
}

/// Does this make or ninja command line start its own jobserver? `make -j8`
/// does, and ignores the one in MAKEFLAGS; so does ninja with `-j`.
pub fn overrides_jobserver(argv: &[String]) -> bool {
    let Some(argv0) = argv.first() else {
        return false;
    };
    if !matches!(basename(argv0), "make" | "gmake" | "ninja" | "samu") {
        return false;
    }
    argv[1..].iter().any(|a| {
        a == "--jobs"
            || a.starts_with("--jobs=")
            || a.strip_prefix("-j")
                .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
    })
}

/// Processes whose parent is in `parents`.
pub fn children_of(parents: &HashSet<i32>) -> Vec<i32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| read_stat(pid).is_some_and(|st| parents.contains(&st.ppid)))
        .collect()
}

/// The directory a build client runs in, which names its project.
fn project_of(pid: i32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.display().to_string())
}

fn basename(s: &str) -> &str {
    s.trim_end_matches('/').rsplit('/').next().unwrap_or(s)
}

/// `serde-1a2b3c4d5e6f7a8b` -> `serde`
fn strip_hash(s: &str) -> &str {
    match s.rsplit_once('-') {
        Some((a, h)) if h.len() >= 8 && h.chars().all(|c| c.is_ascii_hexdigit()) => a,
        _ => s,
    }
}

/// Crate a build-script path belongs to. Handles both cargo layouts:
/// `target/debug/build/libc-<hash>/...` and `target/debug/build/libc/<hash>/out/...`.
fn build_crate(path: &str) -> &str {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.iter().rposition(|&p| p == "build") {
        Some(i) if i + 1 < parts.len() => strip_hash(parts[i + 1]),
        _ => "",
    }
}

/// A name for the job that stays the same between builds of the same project.
pub fn job_key(argv: &[String]) -> String {
    let Some(argv0) = argv.first() else {
        return String::new();
    };
    let tool = basename(argv0);
    let val = |flag: &str| {
        argv.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    };
    if tool.starts_with("build-script-") || tool.starts_with("build_script_") {
        return format!("build-script-run:{}", build_crate(argv0));
    }
    if (tool.starts_with("rustc") || tool == "clippy-driver")
        && let Some(name) = val("--crate-name")
    {
        if name.starts_with("build_script")
            && let Some(out) = val("--out-dir")
        {
            return format!("rustc:build:{}", build_crate(out));
        }
        return format!("rustc:{name}:{}", val("--crate-type").unwrap_or(""));
    }
    if let Some(o) = val("-o") {
        return format!("{tool}:{o}");
    }
    if let Some(o) = argv[1..]
        .iter()
        .find_map(|a| a.strip_prefix("-o").filter(|s| !s.is_empty()))
    {
        return format!("{tool}:{o}");
    }
    match argv[1..].iter().rev().find(|a| !a.starts_with('-')) {
        Some(a) => format!("{tool}:{a}"),
        None => tool.to_string(),
    }
}

impl Tracker {
    pub fn new(source: Source) -> Self {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Self {
            me: std::process::id() as i32,
            source,
            uses_us: HashMap::new(),
            page: if page > 0 { page as u64 } else { 4096 },
            jobs: HashMap::new(),
            skip: HashMap::new(),
            done: Vec::new(),
            started: Vec::new(),
            clients: 0,
        }
    }

    /// Re-reads the process tree. Returns the jobs that ended.
    pub fn scan(&mut self, hist: &History) -> Vec<Done> {
        // Wrapping a command, only memj's own descendants matter, and
        // walking down to them is much cheaper than reading every process
        // on the machine ten times a second.
        let all = match self.source {
            Source::Children(_) => read_tree(self.me),
            Source::Env(_) => None,
        }
        .unwrap_or_else(read_all);
        let mut children: HashMap<i32, Vec<&Stat>> = HashMap::new();
        for st in all.values() {
            children.entry(st.ppid).or_default().push(st);
        }

        // Where builds start: memj's own children, or the top-most client
        // processes that use our jobserver.
        let tops: Vec<(&Stat, String)> = match &self.source {
            // Named by the build tool's own directory, like in daemon mode,
            // so `memj -- make -C dir` and a daemon-served `make -C dir`
            // share their history.
            Source::Children(fallback) => children
                .get(&self.me)
                .into_iter()
                .flatten()
                .map(|&st| (st, project_of(st.pid).unwrap_or_else(|| fallback.clone())))
                .collect(),
            Source::Env(needle) => {
                let needle = needle.clone();
                let ours: HashSet<i32> = all
                    .values()
                    .filter(|st| CLIENTS.contains(&st.comm.as_str()))
                    .filter(|st| self.check_env(st, &needle))
                    .map(|st| st.pid)
                    .collect();
                self.uses_us.retain(|pid, _| all.contains_key(pid));
                ours.iter()
                    .filter(|&&pid| !has_ancestor_in(pid, &ours, &all))
                    .map(|pid| {
                        let project = project_of(*pid).unwrap_or_else(|| "(unknown)".into());
                        (&all[pid], project)
                    })
                    .collect()
            }
        };

        self.clients = tops.len();
        let mut live = HashSet::new();
        // Per job: whether it forked without exec, and its processes.
        let mut usage: HashMap<i32, (bool, Vec<i32>)> = HashMap::new();
        let mut queue: Vec<(&Stat, Option<i32>, Rc<str>)> = tops
            .into_iter()
            .map(|(s, p)| (s, None, Rc::from(p)))
            .collect();
        while let Some((st, parent_owner, project)) = queue.pop() {
            if !live.insert(st.pid) {
                continue;
            }
            let owner = match parent_owner {
                Some(o) => Some(o),
                None => match self.classify(
                    st,
                    st.ppid == self.me || all.get(&st.ppid).is_some_and(|p| p.comm == "cargo"),
                    &project,
                    hist,
                ) {
                    Kind::Job => Some(st.pid),
                    Kind::Pass => None,
                    Kind::Prune => continue,
                },
            };
            if let Some(o) = owner {
                let u = usage.entry(o).or_default();
                u.0 |= st.pid != o && forked_without_exec(st.pid, st.ppid);
                u.1.push(st.pid);
            }
            for c in children.get(&st.pid).into_iter().flatten() {
                queue.push((c, owner, project.clone()));
            }
        }

        for (pid, j) in self.jobs.iter_mut() {
            if let Some((forked, members)) = usage.remove(pid) {
                let rss = job_memory(self.page, &members, forked);
                // Measured from the last time it counted as growing, so slow
                // steady growth adds up instead of slipping under the bar.
                if rss > j.grew_from + GROWTH {
                    j.grew_at = Instant::now();
                    j.grew_from = rss;
                }
                j.rss = rss;
                j.peak = j.peak.max(rss);
                j.members = members;
            }
            // Something else sent SIGCONT (`fg` after Ctrl-Z resumes the
            // whole process group): the job is running again, whatever we
            // think. Give the stop a moment to land before checking.
            if j.paused
                && j.paused_at.is_some_and(|t| t.elapsed() >= RESUME_CHECK)
                && all.get(pid).is_some_and(|st| matches!(st.state, 'R' | 'S'))
            {
                j.paused = false;
                j.resumed_elsewhere = true;
            }
        }
        let done = &mut self.done;
        self.jobs.retain(|pid, j| {
            live.contains(pid) || {
                // Gone from the build's process tree but maybe still alive:
                // in daemon mode, a job whose client died is re-parented to
                // init. Never leave it stopped.
                if j.paused {
                    for &m in &j.members {
                        unsafe { libc::kill(m, libc::SIGCONT) };
                    }
                }
                done.push(Done {
                    project: std::mem::take(&mut j.project),
                    key: std::mem::take(&mut j.key),
                    peak: j.peak,
                });
                false
            }
        });
        self.skip.retain(|pid, _| live.contains(pid));
        std::mem::take(&mut self.done)
    }

    /// Does this client process have our jobserver in its environment?
    /// Cached per pid; re-read only after an exec changes its comm.
    fn check_env(&mut self, st: &Stat, needle: &str) -> bool {
        if let Some((comm, ours)) = self.uses_us.get(&st.pid)
            && *comm == st.comm
        {
            return *ours;
        }
        // `make -j12` (often an alias) inherits our MAKEFLAGS but runs its
        // own jobserver: its jobs aren't ours to count or pause.
        let ours = !overrides_jobserver(&read_cmdline(st.pid))
            && fs::read(format!("/proc/{}/environ", st.pid)).is_ok_and(|env| {
                env.split(|&b| b == 0).any(|var| {
                    (var.starts_with(b"MAKEFLAGS=") || var.starts_with(b"CARGO_MAKEFLAGS="))
                        && var.windows(needle.len()).any(|w| w == needle.as_bytes())
                })
            });
        self.uses_us.insert(st.pid, (st.comm.clone(), ours));
        ours
    }

    /// `run_by_cargo`: the process's parent is cargo, or memj itself.
    fn classify(&mut self, st: &Stat, run_by_cargo: bool, project: &str, hist: &History) -> Kind {
        // `cargo run` execs the program, which takes over cargo's pid.
        let run_by_cargo =
            run_by_cargo || self.skip.get(&st.pid).is_some_and(|(c, _)| c == "cargo");
        if let Some(j) = self.jobs.get(&st.pid) {
            if j.comm == st.comm {
                return Kind::Job;
            }
            // The process exec'd into something else: close the old job.
            let j = self.jobs.remove(&st.pid).unwrap();
            self.done.push(Done {
                project: j.project,
                key: j.key,
                peak: j.peak,
            });
        }
        if let Some((comm, prune)) = self.skip.get(&st.pid)
            && *comm == st.comm
        {
            return if *prune { Kind::Prune } else { Kind::Pass };
        }
        let argv = read_cmdline(st.pid);
        let orchestrator = ORCHESTRATORS.contains(&st.comm.as_str())
            || argv
                .first()
                .is_some_and(|a| ORCHESTRATORS.contains(&basename(a)));
        if orchestrator || argv.is_empty() {
            self.skip.insert(st.pid, (st.comm.clone(), false));
            return Kind::Pass;
        }
        if run_by_cargo && is_built_program(&argv[0]) {
            self.skip.insert(st.pid, (st.comm.clone(), true));
            return Kind::Prune;
        }
        let key = job_key(&argv);
        let expected = hist
            .predict(project, &key)
            .unwrap_or_else(|| hist.guess(project));
        self.started.push((key.clone(), expected));
        self.jobs.insert(
            st.pid,
            Job {
                key,
                project: project.to_string(),
                comm: st.comm.clone(),
                started: Instant::now(),
                rss: 0,
                peak: 0,
                expected,
                paused: false,
                paused_at: None,
                resumed_elsewhere: false,
                // Not growing until it actually grows: a fresh 5 MB process
                // is the wrong thing to pause.
                grew_at: Instant::now()
                    .checked_sub(Duration::from_secs(60))
                    .unwrap_or_else(Instant::now),
                grew_from: 0,
                members: vec![st.pid],
            },
        );
        Kind::Job
    }

    /// Guess for the next unknown job: the largest guess among the projects
    /// building right now, or `fallback`'s when nothing is running.
    pub fn guess(&self, hist: &History, fallback: &str) -> u64 {
        self.jobs
            .values()
            .map(|j| hist.guess(&j.project))
            .max()
            .unwrap_or_else(|| hist.guess(fallback))
    }

    /// Build clients (make, cargo, ...) seen in the last scan.
    pub fn clients(&self) -> usize {
        self.clients
    }

    /// Jobs that started since the last call, with their expected peak.
    pub fn take_started(&mut self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.started)
    }

    /// Memory that running jobs are expected to still allocate.
    ///
    /// The job with the most growth left counts in full, the rest at half:
    /// a compile job's peak is short (rustc peaks during codegen), so peaks
    /// of jobs running side by side rarely line up. Counting every job's
    /// full peak at once held back far more than the build ever used.
    pub fn pending(&self) -> u64 {
        pending_of(
            self.jobs
                .values()
                .filter(|j| !j.paused)
                .map(|j| j.expected.saturating_sub(j.rss)),
        )
    }
}

fn pending_of(growth: impl Iterator<Item = u64>) -> u64 {
    let (mut sum, mut max) = (0, 0);
    for g in growth {
        sum += g;
        max = max.max(g);
    }
    max + (sum - max) / 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> String {
        job_key(&s.split(' ').map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn keys() {
        assert_eq!(
            key(
                "/home/u/.rustup/toolchains/x/bin/rustc --crate-name serde --edition=2021 src/lib.rs --crate-type lib"
            ),
            "rustc:serde:lib"
        );
        assert_eq!(
            key(
                "rustc --crate-name build_script_build build.rs --crate-type bin --out-dir /p/target/debug/build/serde-0123456789abcdef"
            ),
            "rustc:build:serde"
        );
        assert_eq!(
            key(
                "rustc --crate-name build_script_build build.rs --out-dir /p/target/debug/build/serde/0123456789abcdef/out"
            ),
            "rustc:build:serde"
        );
        assert_eq!(
            key("/p/target/debug/build/libc-0123456789abcdef/build-script-build"),
            "build-script-run:libc"
        );
        assert_eq!(
            key("/p/target/debug/build/libc/84bdf72167c49bce/out/build_script_build"),
            "build-script-run:libc"
        );
        assert_eq!(key("/usr/bin/cc -O2 -c foo.c -o foo.o"), "cc:foo.o");
        assert_eq!(key("ld -obar a.o b.o"), "ld:bar");
        assert_eq!(key("hog 300 2"), "hog:2");
        assert_eq!(key("true"), "true");
    }

    #[test]
    fn pending_counts_biggest_in_full() {
        const M: u64 = 1 << 20;
        assert_eq!(pending_of([].into_iter()), 0);
        assert_eq!(pending_of([800 * M].into_iter()), 800 * M);
        assert_eq!(
            pending_of([200 * M, 800 * M, 400 * M].into_iter()),
            1100 * M
        );
    }

    #[test]
    fn jobserver_overrides() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(overrides_jobserver(&v("make -j12")));
        assert!(overrides_jobserver(&v("/usr/bin/ninja -j 4")));
        assert!(overrides_jobserver(&v("make --jobs=3 all")));
        assert!(!overrides_jobserver(&v("make all")));
        assert!(!overrides_jobserver(&v("make -junk")));
        assert!(!overrides_jobserver(&v("cargo build -j4")));
    }

    #[test]
    fn built_programs() {
        assert!(is_built_program("/p/target/debug/myserver"));
        assert!(is_built_program("target/debug/myserver"));
        assert!(is_built_program(
            "/p/target/debug/deps/mylib-0123456789abcdef"
        ));
        // cargo 1.9x+ build-dir layout puts test binaries here.
        assert!(is_built_program(
            "/p/target/debug/build/srv/f3702a675cf909bb/out/srv-f3702a675cf909bb"
        ));
        assert!(!is_built_program(
            "/p/target/debug/build/libc-0123456789abcdef/build-script-build"
        ));
        assert!(!is_built_program(
            "/p/target/debug/build/libc/84bdf72167c49bce/out/build_script_build"
        ));
        assert!(!is_built_program("target"));
        assert!(!is_built_program("/usr/bin/cc"));
        assert!(!is_built_program("rustc"));
    }

    #[test]
    fn tree_walk_finds_grandchildren() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 5 & wait"])
            .spawn()
            .unwrap();
        let me = std::process::id() as i32;
        let mut found = false;
        for _ in 0..50 {
            let tree = read_tree(me).expect("kernel lists /proc children");
            let sh = child.id() as i32;
            if tree.contains_key(&sh) && tree.values().any(|st| st.ppid == sh) {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(found, "sleep under sh not found");
    }

    #[test]
    fn forked_jobs_count_shared_pages_once() {
        let buf = std::hint::black_box(vec![1u8; 64 << 20]);
        // SAFETY: the child only calls pause(), which is async-signal-safe.
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            loop {
                unsafe { libc::pause() };
            }
        }
        let me = std::process::id() as i32;
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let is_fork = forked_without_exec(child, me);
        let summed = job_memory(page, &[me, child], false);
        let shared = job_memory(page, &[me, child], true);
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
        drop(buf);
        assert!(is_fork);
        assert!(summed >= 128 << 20, "{summed}");
        assert!(shared < summed - (48 << 20), "{shared} of {summed}");
    }

    #[test]
    fn hashes() {
        assert_eq!(strip_hash("serde-0123456789abcdef"), "serde");
        assert_eq!(strip_hash("proc-macro2"), "proc-macro2");
        assert_eq!(strip_hash("foo-bar"), "foo-bar");
    }
}
