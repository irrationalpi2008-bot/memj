//! Peak memory of past jobs, per project, so memj can guess what the next
//! job will need before it starts.
//!
//! A project is the directory a build was started in. Wrapping one command
//! touches one project; the daemon sees builds from many.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

/// Peaks kept per job key.
const KEEP: usize = 5;
/// Keys kept per project, so the file can't grow without bound.
const MAX_KEYS: usize = 5000;
/// Guess for a job when its project has no history yet.
pub const DEFAULT_GUESS: u64 = 512 << 20;
/// Jobs smaller than this (shell helpers, compiler drivers) don't count
/// toward the guess for unknown jobs.
const TINY: u64 = 16 << 20;

type Peaks = HashMap<String, Vec<u64>>;

#[derive(Default, Serialize, Deserialize)]
struct Store {
    projects: HashMap<String, Peaks>,
    /// When each project last had a build, in seconds since the epoch.
    #[serde(default)]
    used: HashMap<String, u64>,
}

/// Projects kept in the file. The daemon sees every directory anything was
/// built in (scratch dirs included), so the least recently built are
/// dropped past this.
const MAX_PROJECTS: usize = 200;

impl Store {
    fn evict(&mut self) {
        if self.projects.len() <= MAX_PROJECTS {
            return;
        }
        let mut by_age: Vec<(u64, String)> = self
            .projects
            .keys()
            .map(|p| (self.used.get(p).copied().unwrap_or(0), p.clone()))
            .collect();
        by_age.sort();
        for (_, p) in by_age.into_iter().take(self.projects.len() - MAX_PROJECTS) {
            self.projects.remove(&p);
        }
        let projects = &self.projects;
        self.used.retain(|p, _| projects.contains_key(p));
    }
}

/// Adds a peak to a job's recent peaks, keeping the last KEEP, and at most
/// MAX_KEYS jobs per project.
fn push_peak(peaks: &mut Peaks, key: &str, peak: u64) {
    if peaks.len() >= MAX_KEYS && !peaks.contains_key(key) {
        return;
    }
    let e = peaks.entry(key.to_string()).or_default();
    e.push(peak);
    if e.len() > KEEP {
        e.remove(0);
    }
}

#[derive(Default)]
struct Project {
    peaks: Peaks,
    guess: u64,
}

impl Project {
    fn new(peaks: Peaks) -> Self {
        let mut p = Self { peaks, guess: 0 };
        p.update_guess();
        p
    }

    fn update_guess(&mut self) {
        let mut v: Vec<u64> = self
            .peaks
            .values()
            .filter_map(|p| p.iter().max().copied())
            .filter(|&x| x >= TINY)
            .collect();
        self.guess = if v.is_empty() {
            DEFAULT_GUESS
        } else {
            v.sort_unstable();
            v[(v.len() * 3 / 4).min(v.len() - 1)]
        };
    }
}

pub struct History {
    path: Option<PathBuf>,
    projects: HashMap<String, Project>,
    /// Peaks recorded since the last save, by project and key. `save`
    /// merges only these into the file, so two memj processes building the
    /// same project don't overwrite each other's results.
    added: HashMap<String, Peaks>,
}

fn store_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("memj/history.json"))
}

fn read_store(path: &Option<PathBuf>) -> Store {
    path.as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

impl History {
    /// Every project in the history file.
    pub fn load() -> Self {
        let path = store_path();
        let projects = read_store(&path)
            .projects
            .into_iter()
            .map(|(name, peaks)| (name, Project::new(peaks)))
            .collect();
        Self {
            path,
            projects,
            added: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            projects: HashMap::new(),
            added: HashMap::new(),
        }
    }

    /// Every job this project has run: (key, largest recent peak, runs kept),
    /// biggest first.
    pub fn entries(&self, project: &str) -> Vec<(&str, u64, usize)> {
        let Some(p) = self.projects.get(project) else {
            return Vec::new();
        };
        let mut v: Vec<_> = p
            .peaks
            .iter()
            .map(|(k, p)| (k.as_str(), p.iter().copied().max().unwrap_or(0), p.len()))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v
    }

    /// All projects, with how many jobs each has.
    pub fn projects(&self) -> Vec<(&str, usize)> {
        let mut v: Vec<_> = self
            .projects
            .iter()
            .map(|(name, p)| (name.as_str(), p.peaks.len()))
            .collect();
        v.sort();
        v
    }

    /// Expected peak for this exact job, if it ran before: the median of
    /// its recent peaks. The largest one was too pessimistic: one run under
    /// unusual conditions kept the job's estimate high for the next five
    /// builds. Jobs that outgrow their estimate get paused, so a low guess
    /// is cheaper than a high one.
    pub fn predict(&self, project: &str, key: &str) -> Option<u64> {
        let mut v = self.projects.get(project)?.peaks.get(key)?.clone();
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        Some(v[v.len() / 2])
    }

    /// Guess for a job we know nothing about: 75th percentile of the
    /// non-trivial jobs this project has run.
    pub fn guess(&self, project: &str) -> u64 {
        self.projects
            .get(project)
            .map_or(DEFAULT_GUESS, |p| p.guess)
    }

    pub fn record(&mut self, project: &str, key: &str, peak: u64) {
        let p = self.projects.entry(project.to_string()).or_default();
        if p.peaks.is_empty() {
            p.guess = DEFAULT_GUESS;
        }
        push_peak(&mut p.peaks, key, peak);
        if peak >= TINY {
            p.update_guess();
        }
        self.added
            .entry(project.to_string())
            .or_default()
            .entry(key.to_string())
            .or_default()
            .push(peak);
    }

    /// Re-reads the file and adds the peaks recorded since the last save,
    /// so concurrent memj runs don't lose each other's entries.
    pub fn save(&mut self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if self.added.is_empty() {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        // Held until the end of this function, so another memj can't read
        // the file between our read and our rename.
        let lock = fs::File::create(path.with_extension("lock"))
            .with_context(|| format!("locking {}", path.display()))?;
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
        let mut store = read_store(&self.path);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for (name, keys) in &self.added {
            store.used.insert(name.clone(), now);
            let peaks = store.projects.entry(name.clone()).or_default();
            for (key, new) in keys {
                for &peak in new {
                    push_peak(peaks, key, peak);
                }
            }
        }
        store.evict();
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&store)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
        self.added.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1 << 20;

    #[test]
    fn empty_uses_default() {
        let mut h = History::in_memory();
        assert_eq!(h.guess("p"), DEFAULT_GUESS);
        h.record("p", "sh", 1 << 20);
        assert_eq!(h.guess("p"), DEFAULT_GUESS);
        assert_eq!(h.predict("p", "x"), None);
    }

    #[test]
    fn predict_is_median_of_recent() {
        let mut h = History::in_memory();
        h.record("p", "rustc:serde:lib", 100 * M);
        assert_eq!(h.predict("p", "rustc:serde:lib"), Some(100 * M));
        for p in [900, 200] {
            h.record("p", "rustc:serde:lib", p * M);
        }
        assert_eq!(h.predict("p", "rustc:serde:lib"), Some(200 * M));
        for _ in 0..KEEP {
            h.record("p", "rustc:serde:lib", 50 * M);
        }
        assert_eq!(h.predict("p", "rustc:serde:lib"), Some(50 * M));
    }

    #[test]
    fn projects_are_separate() {
        let mut h = History::in_memory();
        h.record("a", "rustc:x:lib", 900 * M);
        h.record("b", "rustc:y:lib", 100 * M);
        assert_eq!(h.predict("a", "rustc:x:lib"), Some(900 * M));
        assert_eq!(h.predict("b", "rustc:x:lib"), None);
        assert_eq!(h.guess("a"), 900 * M);
        assert_eq!(h.guess("b"), 100 * M);
        assert_eq!(h.guess("c"), DEFAULT_GUESS);
        assert_eq!(h.projects(), vec![("a", 1), ("b", 1)]);
    }

    #[test]
    fn concurrent_saves_merge() {
        let dir = std::env::temp_dir().join(format!("memj-hist-{}", std::process::id()));
        let path = Some(dir.join("history.json"));
        let open = || History {
            path: path.clone(),
            projects: HashMap::new(),
            added: HashMap::new(),
        };
        let (mut a, mut b) = (open(), open());
        a.record("p", "rustc:x:lib", 100 * M);
        b.record("p", "rustc:y:lib", 200 * M);
        a.save().unwrap();
        b.save().unwrap();
        // Saving again adds nothing twice.
        b.save().unwrap();
        let store = read_store(&path);
        let p = &store.projects["p"];
        assert_eq!(p["rustc:x:lib"], vec![100 * M]);
        assert_eq!(p["rustc:y:lib"], vec![200 * M]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn evicts_least_recently_built_projects() {
        let mut store = Store::default();
        for i in 0..MAX_PROJECTS + 3 {
            let name = format!("p{i}");
            store.projects.insert(name.clone(), Peaks::new());
            store.used.insert(name, i as u64);
        }
        // An old file without `used`: counts as oldest.
        store.projects.insert("legacy".into(), Peaks::new());
        store.evict();
        assert_eq!(store.projects.len(), MAX_PROJECTS);
        for gone in ["legacy", "p0", "p1", "p2"] {
            assert!(!store.projects.contains_key(gone), "{gone}");
        }
        assert!(store.projects.contains_key("p3"));
        assert_eq!(store.used.len(), MAX_PROJECTS);
    }

    #[test]
    fn entries_biggest_first() {
        let mut h = History::in_memory();
        h.record("p", "small", 20 * M);
        h.record("p", "big", 900 * M);
        h.record("p", "big", 800 * M);
        let e = h.entries("p");
        assert_eq!(e[0], ("big", 900 * M, 2));
        assert_eq!(e[1], ("small", 20 * M, 1));
    }

    #[test]
    fn guess_is_p75_ignoring_tiny() {
        let mut h = History::in_memory();
        for (i, p) in [100, 200, 300, 400].iter().enumerate() {
            h.record("p", &format!("job{i}"), p * M);
        }
        h.record("p", "sh-helper", M);
        assert_eq!(h.guess("p"), 400 * M);
        h.record("p", "job4", 500 * M);
        h.record("p", "job5", 600 * M);
        h.record("p", "job6", 700 * M);
        h.record("p", "job7", 800 * M);
        assert_eq!(h.guess("p"), 700 * M);
    }
}
