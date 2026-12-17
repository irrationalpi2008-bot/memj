//! Reading memory state from /proc, and size parsing/formatting.

use anyhow::{Context, Result};
use std::fs;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
}

pub fn parse_meminfo(s: &str) -> Option<MemInfo> {
    let mut total = None;
    let mut available = None;
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(kb) = v.parse::<u64>() else { continue };
        match k {
            "MemTotal:" => total = Some(kb * 1024),
            "MemAvailable:" => available = Some(kb * 1024),
            _ => {}
        }
    }
    Some(MemInfo {
        total: total?,
        available: available?,
    })
}

pub fn read_meminfo() -> Result<MemInfo> {
    let s = fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
    parse_meminfo(&s).context("MemTotal/MemAvailable missing from /proc/meminfo")
}

/// Memory pressure stall info: % of the last 10s that some / all tasks
/// were stalled waiting on memory.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Psi {
    pub some10: f64,
    pub full10: f64,
}

pub fn parse_psi(s: &str) -> Option<Psi> {
    let mut p = Psi::default();
    let mut seen = false;
    for line in s.lines() {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        let Some(avg) = it
            .find_map(|f| f.strip_prefix("avg10="))
            .and_then(|v| v.parse().ok())
        else {
            continue;
        };
        match kind {
            "some" => {
                p.some10 = avg;
                seen = true;
            }
            "full" => p.full10 = avg,
            _ => {}
        }
    }
    seen.then_some(p)
}

/// Zeros if the kernel has no PSI support; memj then relies on MemAvailable.
pub fn read_psi() -> Psi {
    fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|s| parse_psi(&s))
        .unwrap_or_default()
}

/// "2G", "512M", "1.5GiB", "300k", "0". No suffix means bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().trim_end_matches(['B', 'b']).trim_end_matches('i');
    let (num, mult) = match t.chars().last() {
        Some(c) if c.is_ascii_alphabetic() => {
            let m: u64 = match c.to_ascii_uppercase() {
                'K' => 1 << 10,
                'M' => 1 << 20,
                'G' => 1 << 30,
                'T' => 1 << 40,
                _ => return Err(format!("unknown size suffix in {s:?}, try 2G or 512M")),
            };
            (&t[..t.len() - 1], m)
        }
        _ => (t, 1),
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("bad size {s:?}, try 2G or 512M"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("bad size {s:?}"));
    }
    Ok((n * mult as f64) as u64)
}

pub fn fmt_size(b: u64) -> String {
    let g = b as f64 / (1u64 << 30) as f64;
    if g >= 1.0 {
        format!("{g:.1}G")
    } else {
        format!("{}M", b >> 20)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEMINFO: &str = "MemTotal:       14680064 kB\nMemFree:         1782580 kB\nMemAvailable:    4194304 kB\nBuffers:            1024 kB\n";
    const PSI: &str = "some avg10=1.33 avg60=0.66 avg300=0.16 total=435680481\nfull avg10=1.29 avg60=0.63 avg300=0.15 total=405905257\n";

    #[test]
    fn meminfo() {
        let m = parse_meminfo(MEMINFO).unwrap();
        assert_eq!(m.total, 14680064 * 1024);
        assert_eq!(m.available, 4 << 30);
        assert_eq!(parse_meminfo("MemTotal: 5 kB\n"), None);
    }

    #[test]
    fn psi() {
        let p = parse_psi(PSI).unwrap();
        assert_eq!(p.some10, 1.33);
        assert_eq!(p.full10, 1.29);
        assert_eq!(parse_psi(""), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("2G"), Ok(2 << 30));
        assert_eq!(parse_size("512M"), Ok(512 << 20));
        assert_eq!(parse_size("1.5GiB"), Ok(3 << 29));
        assert_eq!(parse_size("300k"), Ok(300 << 10));
        assert_eq!(parse_size("0"), Ok(0));
        assert!(parse_size("2X").is_err());
        assert!(parse_size("lots").is_err());
        assert!(parse_size("-1G").is_err());
        assert_eq!(fmt_size(3 << 29), "1.5G");
        assert_eq!(fmt_size(300 << 20), "300M");
    }
}
