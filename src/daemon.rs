//! `memj --daemon`: one shared jobserver for every build on the machine.
//!
//! The daemon owns a FIFO at a fixed path. Shells export MAKEFLAGS pointing at
//! it (see `memj --print-env`), so every `make`, `cargo build` or `ninja` takes
//! its job slots from the same memory-aware pool, without typing `memj`.

use crate::controller::{self, Config, Mode};
use crate::history::History;
use crate::jobserver::{Jobserver, runtime_dir};
use crate::mem::{self, fmt_size};
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

pub fn dir() -> PathBuf {
    runtime_dir().join("memj")
}

pub fn fifo_path() -> PathBuf {
    dir().join("jobserver.fifo")
}

/// Holds the running daemon's pid. Shells check it before using the FIFO:
/// a FIFO left behind by a daemon that was SIGKILLed would make `make` block
/// forever when it opens it.
pub fn pid_path() -> PathBuf {
    dir().join("daemon.pid")
}

/// What the daemon is doing, rewritten every second, for `memj --status`.
pub fn status_path() -> PathBuf {
    dir().join("status")
}

/// Prints the running daemon's status. Exit code 1 if it isn't running.
pub fn show_status() -> Result<i32> {
    let alive = fs::read_to_string(pid_path())
        .ok()
        .and_then(|p| p.trim().parse::<i32>().ok())
        .is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
    match fs::read_to_string(status_path()) {
        Ok(text) if alive => {
            print!("{text}");
            Ok(0)
        }
        _ => {
            eprintln!("memj daemon is not running");
            Ok(1)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Shell {
    Fish,
    /// bash, zsh and other POSIX shells
    Sh,
}

/// Lines for a shell config that point builds at the daemon, but only while
/// it's running, so builds never wait on a FIFO nobody serves.
pub fn print_env(shell: Shell, jobs: usize) {
    let fifo = fifo_path();
    let pid = pid_path();
    let flags = format!("-j{jobs} --jobserver-auth=fifo:{}", fifo.display());
    match shell {
        Shell::Fish => {
            println!(
                "if test -p '{}'; and kill -0 (cat '{}' 2>/dev/null) 2>/dev/null",
                fifo.display(),
                pid.display()
            );
            println!("    set -gx MAKEFLAGS '{flags}'");
            println!("    set -gx CARGO_MAKEFLAGS '{flags}'");
            println!("end");
        }
        Shell::Sh => {
            println!(
                "if [ -p '{}' ] && kill -0 \"$(cat '{}' 2>/dev/null)\" 2>/dev/null; then",
                fifo.display(),
                pid.display()
            );
            println!("    export MAKEFLAGS='{flags}'");
            println!("    export CARGO_MAKEFLAGS='{flags}'");
            println!("fi");
        }
    }
}

/// Holds an exclusive lock for as long as the daemon runs.
fn lock() -> Result<File> {
    let d = dir();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&d)
        .with_context(|| format!("creating {}", d.display()))?;
    let path = d.join("daemon.lock");
    let f = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another memj daemon is already running");
    }
    Ok(f)
}

/// Removes a file (the pid or status file) when the daemon stops.
struct PidFile(PathBuf);

impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn run(jobs: usize, reserve: u64, pause: bool, verbose: bool) -> Result<i32> {
    let _lock = lock()?;
    let js = Jobserver::create_fifo_at(fifo_path())?;
    // Written after the FIFO exists, so a shell that sees a live pid can use it.
    let _status = PidFile(status_path());
    let pid = PidFile(pid_path());
    fs::write(&pid.0, format!("{}\n", std::process::id()))
        .with_context(|| format!("writing {}", pid.0.display()))?;
    let fifo = fifo_path().display().to_string();
    let mut hist = History::load();
    let mem = mem::read_meminfo()?;
    eprintln!(
        "memj daemon: serving {fifo}\n  up to {jobs} jobs, keeping {} free ({} available now)\n  \
         point your shells at it with: memj --print-env fish | source   (or: eval \"$(memj --print-env sh)\")",
        fmt_size(reserve),
        fmt_size(mem.available)
    );
    let cfg = Config {
        cap_tokens: jobs.saturating_sub(1),
        reserve,
        pause,
        verbose,
    };
    let (_, st) = controller::run(
        Mode::Daemon {
            needle: fifo,
            status: status_path(),
        },
        &js,
        &mut hist,
        &cfg,
    )?;
    if let Err(e) = hist.save() {
        eprintln!("memj: couldn't save job history: {e:#}");
    }
    eprintln!(
        "memj daemon: stopped after {} jobs, paused {}",
        st.jobs, st.pauses
    );
    Ok(0)
}
