//! End-to-end tests: run real `make` builds under memj.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Tests that run memory hogs or watch MemAvailable run one at a time, so
/// they don't skew each other's memory readings.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Kills the daemon if a test fails before stopping it.
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn memj() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_memj"))
}

/// `cargo test` builds examples next to the binary's directory.
fn hog() -> PathBuf {
    memj().parent().unwrap().join("examples/hog")
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("memj-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn has(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().is_ok()
}

/// First "X.Y" in `tool --version`, e.g. (4, 4) for GNU Make 4.4.1.
fn version(tool: &str) -> Option<(u32, u32)> {
    let out = Command::new(tool).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|w| {
            let mut it = w.split('.');
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
}

/// ninja learned the jobserver in 1.13, make learned fifo in 4.4.
fn at_least(tool: &str, min: (u32, u32)) -> bool {
    version(tool).is_some_and(|v| v >= min)
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(memj())
        .args(args)
        .current_dir(dir)
        .env("HOG", hog())
        .env("HOG_DIR", dir.join("hd"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir)
        .output()
        .unwrap()
}

/// Most hogs that were alive at the same moment.
fn max_seen(dir: &Path) -> usize {
    fs::read_dir(dir.join("hd/seen"))
        .unwrap()
        .filter_map(|e| {
            fs::read_to_string(e.unwrap().path())
                .ok()?
                .trim()
                .parse()
                .ok()
        })
        .max()
        .unwrap_or(0)
}

fn hog_makefile(dir: &Path, n: usize, mib: usize, secs: f64) {
    let targets: Vec<String> = (1..=n).map(|i| format!("t{i}")).collect();
    fs::write(
        dir.join("Makefile"),
        format!(
            "all: {}\n%:\n\t@$(HOG) {mib} {secs}\n.PHONY: all\n",
            targets.join(" ")
        ),
    )
    .unwrap();
}

#[test]
fn make_respects_job_cap() {
    let _serial = serial();
    if !has("make") {
        return;
    }
    let d = scratch("cap");
    hog_makefile(&d, 8, 10, 1.0);
    let out = run(&d, &["-j", "3", "--reserve", "64M", "-q", "--", "make"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = max_seen(&d);
    assert!(seen <= 3, "ran {seen} jobs at once with -j 3");
    assert!(seen >= 2, "make never ran jobs in parallel (max {seen})");
    // The FIFO is cleaned up.
    let left: Vec<_> = fs::read_dir(&d)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("memj-")
        })
        .collect();
    assert!(left.is_empty(), "fifo left behind: {left:?}");
    // History was written.
    assert!(d.join("state/memj/history.json").exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn passes_through_exit_code() {
    if !has("make") {
        return;
    }
    let d = scratch("exit");
    fs::write(d.join("Makefile"), "all:\n\t@false\n").unwrap();
    let out = run(&d, &["-q", "--", "make"]);
    assert_eq!(out.status.code(), Some(2));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn reports_missing_command() {
    let d = scratch("missing");
    let out = run(&d, &["--", "memj-no-such-command"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("couldn't run"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn ninja_respects_job_cap() {
    let _serial = serial();
    if !at_least("ninja", (1, 13)) {
        return;
    }
    let d = scratch("ninja");
    let mut f = format!(
        "rule hog\n  command = {} 10 1 && touch $out\n",
        hog().display()
    );
    for i in 1..=6 {
        f += &format!("build o{i}: hog\n");
    }
    fs::write(d.join("build.ninja"), f).unwrap();
    let out = run(&d, &["-j", "2", "--reserve", "64M", "-q", "--", "ninja"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = max_seen(&d);
    assert!((1..=2).contains(&seen), "ran {seen} jobs at once with -j 2");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn make_respects_job_cap_with_pipe_style() {
    let _serial = serial();
    if !has("make") {
        return;
    }
    let d = scratch("pipe");
    hog_makefile(&d, 8, 10, 1.0);
    let out = run(
        &d,
        &[
            "-j",
            "3",
            "--reserve",
            "64M",
            "--style",
            "pipe",
            "-q",
            "--",
            "make",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = max_seen(&d);
    assert!(seen <= 3, "ran {seen} jobs at once with -j 3");
    assert!(seen >= 2, "make never ran jobs in parallel (max {seen})");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn history_shows_learned_jobs() {
    let _serial = serial();
    if !has("make") {
        return;
    }
    let d = scratch("history");
    hog_makefile(&d, 2, 40, 0.5);
    let out = run(&d, &["--reserve", "64M", "-q", "--", "make"]);
    assert!(out.status.success());
    let out = run(&d, &["--history"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("2 jobs") || text.contains("1 jobs"), "{text}");
    assert!(text.contains("hog:"), "{text}");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn daemon_limits_builds_started_outside_memj() {
    let _serial = serial();
    if !at_least("make", (4, 4)) {
        return;
    }
    let d = scratch("daemon");
    let fifo = d.join("memj/jobserver.fifo");
    let mut daemon = Daemon(
        Command::new(memj())
            .args(["--daemon", "-j", "3", "--reserve", "64M"])
            .env("XDG_RUNTIME_DIR", &d)
            .env("XDG_STATE_HOME", d.join("state"))
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    // The pid file is written after the FIFO, so wait for both.
    let pid_file = d.join("memj/daemon.pid");
    for _ in 0..50 {
        if fifo.exists() && pid_file.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(fifo.exists(), "daemon never created {}", fifo.display());
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap().trim(),
        daemon.0.id().to_string()
    );

    // --status shows the running daemon.
    let daemon_status = || {
        Command::new(memj())
            .arg("--status")
            .env("XDG_RUNTIME_DIR", &d)
            .output()
            .unwrap()
    };
    let mut shown = None;
    for _ in 0..30 {
        let out = daemon_status();
        if out.status.success() {
            shown = Some(String::from_utf8_lossy(&out.stdout).into_owned());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let shown = shown.expect("--status never succeeded");
    assert!(
        shown.contains("slots: 0 of 2") || shown.contains("of 2 handed out"),
        "{shown}"
    );

    // Only one daemon at a time.
    let second = Command::new(memj())
        .arg("--daemon")
        .env("XDG_RUNTIME_DIR", &d)
        .env("XDG_STATE_HOME", d.join("state"))
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));

    // A plain make, not started by memj, picks the daemon up from MAKEFLAGS.
    hog_makefile(&d, 8, 10, 1.0);
    let flags = format!("-j3 --jobserver-auth=fifo:{}", fifo.display());
    let out = Command::new("make")
        .current_dir(&d)
        .env("HOG", hog())
        .env("HOG_DIR", d.join("hd"))
        .env("MAKEFLAGS", &flags)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = max_seen(&d);
    assert!(seen <= 3, "ran {seen} jobs at once with a -j 3 daemon");
    assert!(seen >= 2, "make never ran jobs in parallel (max {seen})");

    unsafe { libc::kill(daemon.0.id() as i32, libc::SIGTERM) };
    let status = daemon.0.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(!fifo.exists(), "daemon left its fifo behind");
    assert!(!pid_file.exists(), "daemon left its pid file behind");
    assert_eq!(daemon_status().status.code(), Some(1));
    // The jobs were recorded under the directory make ran in.
    let out = Command::new(memj())
        .arg("--history")
        .current_dir(&d)
        .env("XDG_STATE_HOME", d.join("state"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("hog:"), "{text}");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn print_env_only_sets_flags_while_daemon_runs() {
    let d = scratch("env");
    let out = Command::new(memj())
        .args(["--print-env", "sh", "-j", "4"])
        .env("XDG_RUNTIME_DIR", &d)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("if [ -p "), "{text}");
    assert!(text.contains("kill -0"), "{text}");
    assert!(
        text.contains("export MAKEFLAGS='-j4 --jobserver-auth=fifo:"),
        "{text}"
    );
    let _ = fs::remove_dir_all(&d);
}

fn available() -> u64 {
    let s = fs::read_to_string("/proc/meminfo").unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap()
        * 1024
}

#[test]
fn pauses_growing_jobs_and_still_finishes() {
    let _serial = serial();
    if !has("make") {
        return;
    }
    let d = scratch("pause");
    // Teach memj that these jobs are tiny, so it starts several at once.
    let project = d.display().to_string();
    fs::create_dir_all(d.join("state/memj")).unwrap();
    fs::write(
        d.join("state/memj/history.json"),
        format!(r#"{{"projects":{{"{project}":{{"hog:2":[20971520]}}}}}}"#),
    )
    .unwrap();
    // Each job grows to 120 MiB over 2 s. Keep all but 150 MiB of the
    // memory available right now as the reserve, so four of them can't fit.
    fs::write(
        d.join("Makefile"),
        "all: t1 t2 t3 t4\n%:\n\t@$(HOG) 120 1 2\n.PHONY: all\n",
    )
    .unwrap();
    let reserve = available().saturating_sub(150 << 20);
    let reserve = format!("{}M", reserve >> 20);
    let out = run(&d, &["-j", "4", "--reserve", &reserve, "-v", "--", "make"]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("] paused hog:2"), "never paused:\n{log}");
    assert!(log.contains("] resumed hog:2"), "never resumed:\n{log}");
    let finished = fs::read_dir(d.join("hd/seen")).unwrap().count();
    assert_eq!(finished, 4, "{log}");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn resumes_a_paused_job_that_others_wait_on() {
    if !has("make") {
        return;
    }
    let _serial = serial();
    let d = scratch("stuck");
    let project = d.display().to_string();
    fs::create_dir_all(d.join("state/memj")).unwrap();
    // t2's hog is known as small, so memj starts it next to t1, then
    // pauses it when it outgrows that.
    fs::write(
        d.join("state/memj/history.json"),
        format!(r#"{{"projects":{{"{project}":{{"hog:3":[20971520],"hog:14":[10485760]}}}}}}"#),
    )
    .unwrap();
    // t1: the oldest job (t2 waits half a second so t1 is older), small and
    // steady for 14 s. t2: a hog piped into
    // cat; once the hog is paused, cat waits on it and nothing that's still
    // running grows. Memory never recovers (the reserve is just under what's
    // available), so only "nothing running is growing" can resume it.
    fs::write(
        d.join("Makefile"),
        "all: t1 t2\nt1:\n\t@$(HOG) 10 14\nt2:\n\t@sleep 0.5; $(HOG) 400 1 3 | cat\n.PHONY: all t1 t2\n",
    )
    .unwrap();
    let reserve = format!("{}M", available().saturating_sub(250 << 20) >> 20);
    let out = run(&d, &["-j", "2", "--reserve", &reserve, "-v", "--", "make"]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("] paused hog:3"), "never paused:\n{log}");
    assert!(
        log.contains("] resumed hog:3 (running jobs stopped growing)"),
        "{log}"
    );
    let _ = fs::remove_dir_all(&d);
}
