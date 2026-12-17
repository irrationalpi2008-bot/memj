//! The token pool that make, cargo, ninja and rustc take job slots from.
//!
//! Protocol (GNU make jobserver): every client may run one job for free, and
//! must read one byte from the pool before starting each extra job. It writes
//! the byte back when that job ends. memj owns the pool, so it decides how
//! many tokens exist at any moment.
//!
//! Two styles exist:
//! - fifo: a named pipe, passed as `--jobserver-auth=fifo:PATH`. GNU make 4.4+,
//!   ninja 1.13+, cargo, rustc.
//! - pipe: an anonymous pipe whose two fds the build inherits, passed as
//!   `--jobserver-auth=R,W`. Every GNU make since 4.0 (Ubuntu 22.04 and
//!   Debian 12 ship 4.3), cargo, rustc. Not ninja.

use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Style {
    /// fifo if every tool involved supports it, otherwise pipe
    Auto,
    Fifo,
    Pipe,
}

enum Kind {
    Fifo(PathBuf),
    /// The read and write ends the build inherits. Kept open so they stay
    /// valid until memj exits.
    Pipe(OwnedFd, OwnedFd),
}

pub struct Jobserver {
    kind: Kind,
    /// memj's own handle, non-blocking. For a pipe this is a separate open of
    /// the same pipe, so making it non-blocking doesn't affect the build's fds.
    file: File,
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// `GNU Make 4.3` -> (4, 3)
pub fn parse_make_version(out: &str) -> Option<(u32, u32)> {
    let line = out.lines().next()?;
    let v = line.strip_prefix("GNU Make ")?;
    let mut it = v.split(|c: char| !c.is_ascii_digit());
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn installed_make_version() -> Option<(u32, u32)> {
    let out = Command::new("make").arg("--version").output().ok()?;
    parse_make_version(&String::from_utf8_lossy(&out.stdout))
}

/// Pick the style for running `tool`.
pub fn resolve(style: Style, tool: &str) -> Style {
    if style != Style::Auto {
        return style;
    }
    // ninja only speaks fifo.
    if matches!(tool, "ninja" | "samu") {
        return Style::Fifo;
    }
    // Any build may call make somewhere (cargo build scripts often do), and
    // make before 4.4 doesn't understand fifo.
    match installed_make_version() {
        Some(v) if v < (4, 4) => Style::Pipe,
        _ => Style::Fifo,
    }
}

impl Jobserver {
    pub fn create(style: Style) -> Result<Self> {
        match style {
            Style::Pipe => Self::create_pipe(),
            _ => Self::create_fifo(),
        }
    }

    fn create_fifo() -> Result<Self> {
        Self::create_fifo_at(runtime_dir().join(format!("memj-{}", std::process::id())))
    }

    /// A FIFO at a fixed path, for the shared daemon. The caller must hold
    /// the daemon lock, since an existing FIFO there is replaced.
    pub fn create_fifo_at(path: PathBuf) -> Result<Self> {
        let _ = std::fs::remove_file(&path);
        let c = CString::new(path.as_os_str().as_bytes())?;
        if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
            let e = io::Error::last_os_error();
            bail!("creating jobserver fifo {}: {e}", path.display());
        }
        // Opening read+write never blocks on Linux and keeps the FIFO alive
        // even when no client has it open.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self {
            kind: Kind::Fifo(path),
            file,
        })
    }

    fn create_pipe() -> Result<Self> {
        let mut fds = [0; 2];
        // No O_CLOEXEC: the build has to inherit both ends.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            bail!("creating jobserver pipe: {}", io::Error::last_os_error());
        }
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // Re-opening through /proc gives memj its own open file description,
        // so O_NONBLOCK here doesn't leak into the build's blocking reads.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", r.as_raw_fd()))
            .context("opening jobserver pipe")?;
        Ok(Self {
            kind: Kind::Pipe(r, w),
            file,
        })
    }

    /// Value for MAKEFLAGS / CARGO_MAKEFLAGS.
    pub fn makeflags(&self, jobs: usize) -> String {
        match &self.kind {
            Kind::Fifo(path) => format!("-j{jobs} --jobserver-auth=fifo:{}", path.display()),
            Kind::Pipe(r, w) => {
                let (r, w) = (r.as_raw_fd(), w.as_raw_fd());
                // make 4.0/4.1 only know --jobserver-fds; later versions
                // and cargo's jobserver crate accept both.
                format!("-j{jobs} --jobserver-fds={r},{w} --jobserver-auth={r},{w}")
            }
        }
    }

    pub fn style(&self) -> Style {
        match self.kind {
            Kind::Fifo(_) => Style::Fifo,
            Kind::Pipe(..) => Style::Pipe,
        }
    }

    /// Put one token into circulation.
    pub fn put(&self) -> Result<()> {
        (&self.file)
            .write_all(b"+")
            .context("writing jobserver token")
    }

    /// Take back one idle token. Returns false if none was sitting in the pool.
    pub fn take(&self) -> bool {
        let mut b = [0u8; 1];
        matches!((&self.file).read(&mut b), Ok(1))
    }

    /// Tokens sitting in the pool that no client has picked up.
    pub fn idle(&self) -> usize {
        let mut n: libc::c_int = 0;
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), libc::FIONREAD, &mut n) };
        if r == 0 { n.max(0) as usize } else { 0 }
    }
}

impl Drop for Jobserver {
    fn drop(&mut self) {
        if let Kind::Fifo(path) = &self.kind {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_versions() {
        assert_eq!(
            parse_make_version("GNU Make 4.4.1\nBuilt for x86_64-pc-linux-gnu\n"),
            Some((4, 4))
        );
        assert_eq!(parse_make_version("GNU Make 4.3\n"), Some((4, 3)));
        assert_eq!(parse_make_version("bmake 20240711\n"), None);
        assert!((4, 3) < (4, 4) && (5, 0) > (4, 4));
    }

    #[test]
    fn explicit_style_wins() {
        assert_eq!(resolve(Style::Pipe, "ninja"), Style::Pipe);
        assert_eq!(resolve(Style::Fifo, "make"), Style::Fifo);
        assert_eq!(resolve(Style::Auto, "ninja"), Style::Fifo);
    }

    fn round_trip(style: Style) {
        let js = Jobserver::create(style).unwrap();
        assert_eq!(js.style(), style);
        assert_eq!(js.idle(), 0);
        js.put().unwrap();
        js.put().unwrap();
        assert_eq!(js.idle(), 2);
        assert!(js.take());
        assert_eq!(js.idle(), 1);
        assert!(js.take());
        assert!(!js.take());
    }

    #[test]
    fn fifo_tokens() {
        round_trip(Style::Fifo);
    }

    #[test]
    fn pipe_tokens() {
        round_trip(Style::Pipe);
        let js = Jobserver::create(Style::Pipe).unwrap();
        let flags = js.makeflags(4);
        assert!(flags.starts_with("-j4 --jobserver-fds="), "{flags}");
        // The build's end of the pipe must stay blocking.
        if let Kind::Pipe(r, _) = &js.kind {
            let fl = unsafe { libc::fcntl(r.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(fl & libc::O_NONBLOCK, 0);
        }
    }
}
