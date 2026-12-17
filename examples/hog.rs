//! Test job: `hog MiB SECONDS [RAMP]` fills MiB of memory with random data
//! (optionally over RAMP seconds), then sleeps.
//!
//! If HOG_DIR is set, it also records how many hogs were running at once:
//! each hog drops a file in HOG_DIR/run while alive and writes the count it
//! saw to HOG_DIR/seen/<pid>.

use std::{env, fs, thread, time::Duration};

fn main() {
    let args: Vec<String> = env::args().collect();
    let mib: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(100);
    let secs: f64 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(1.0);
    let pid = std::process::id();

    let dir = env::var_os("HOG_DIR").map(std::path::PathBuf::from);
    if let Some(d) = &dir {
        let _ = fs::create_dir_all(d.join("run"));
        let _ = fs::create_dir_all(d.join("seen"));
        let _ = fs::write(d.join("run").join(pid.to_string()), "");
    }

    // Optional third arg: spread the allocation over this many seconds,
    // like a compiler that grows as it works.
    let ramp: f64 = args.get(3).and_then(|a| a.parse().ok()).unwrap_or(0.0);
    let steps = if ramp > 0.0 {
        (ramp * 10.0).ceil() as usize
    } else {
        1
    };
    let chunk = (mib << 20) / steps / 8;
    let mut held: Vec<Vec<u64>> = Vec::new();
    // Fill with pseudo-random data, not zeros: compressed swap (zram) would
    // squeeze near-empty pages down to almost nothing and hide the load.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ pid as u64;
    for _ in 0..steps {
        let mut v = vec![0u64; chunk];
        for w in v.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *w = x;
        }
        held.push(v);
        if ramp > 0.0 {
            thread::sleep(Duration::from_secs_f64(ramp / steps as f64));
        }
    }
    std::hint::black_box(&held);

    if let Some(d) = &dir {
        let n = fs::read_dir(d.join("run")).map(|r| r.count()).unwrap_or(0);
        let _ = fs::write(d.join("seen").join(pid.to_string()), n.to_string());
    }
    thread::sleep(Duration::from_secs_f64(secs));
    if let Some(d) = &dir {
        let _ = fs::remove_file(d.join("run").join(pid.to_string()));
    }
}
