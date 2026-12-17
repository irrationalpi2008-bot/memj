mod controller;
mod daemon;
mod history;
mod jobserver;
mod mem;
mod tracker;

use anyhow::{Context, Result};
use clap::Parser;
use std::process::Command;

/// Run a build with a jobserver that only starts new jobs when there is RAM for them.
///
/// Works with anything that speaks the GNU make jobserver protocol: make,
/// cargo, rustc, ninja 1.13+. Don't pass -j to the build command itself;
/// memj sets the parallelism.
#[derive(Parser)]
#[command(
    version,
    after_help = "Examples:\n  memj -- cargo build --release\n  memj -- make\n  memj -j 8 --reserve 2G -- ninja -C build\n  memj --daemon          # one budget for every build; see --print-env"
)]
struct Cli {
    /// Never run more than this many jobs at once [default: number of CPUs]
    #[arg(short, long)]
    jobs: Option<usize>,

    /// Memory to always keep free, e.g. 2G or 512M [default: 5% of RAM, at least 512M]
    #[arg(short, long, value_parser = mem::parse_size)]
    reserve: Option<u64>,

    /// Never pause jobs, only stop starting new ones
    #[arg(long)]
    no_pause: bool,

    /// Log every decision to stderr
    #[arg(short, long)]
    verbose: bool,

    /// No summary line at the end, and no warnings
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,

    /// Jobserver style. auto uses fifo unless the installed make is older
    /// than 4.4, which only understands pipe
    #[arg(long, value_enum, default_value = "auto")]
    style: jobserver::Style,

    /// Show what memj has learned about the jobs in this directory's builds,
    /// then exit
    #[arg(long, exclusive = true)]
    history: bool,

    /// Run as a shared jobserver for every build on this machine, instead of
    /// wrapping one command. Point shells at it with --print-env
    #[arg(long, conflicts_with_all = ["cmd", "style", "quiet"])]
    daemon: bool,

    /// Show what the running `memj --daemon` is doing, then exit
    #[arg(long, exclusive = true)]
    status: bool,

    /// Print shell config lines that send every build to `memj --daemon`
    /// while it's running, then exit
    #[arg(long, value_enum, value_name = "SHELL", conflicts_with_all = ["cmd", "daemon"])]
    print_env: Option<daemon::Shell>,

    /// The build command
    #[arg(
        required_unless_present_any = ["history", "daemon", "print_env", "status"],
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    cmd: Vec<String>,
}

fn show_history() -> Result<i32> {
    let project = std::env::current_dir()?.display().to_string();
    let hist = history::History::load();
    let entries = hist.entries(&project);
    if entries.is_empty() {
        println!("No builds recorded for {project}.");
        let projects = hist.projects();
        if !projects.is_empty() {
            println!("\nProjects memj knows about:");
            for (p, n) in projects {
                println!("  {p} ({n} jobs)");
            }
        }
        return Ok(0);
    }
    println!(
        "{project}: {} jobs, unknown jobs guessed at {}\n",
        entries.len(),
        mem::fmt_size(hist.guess(&project))
    );
    println!("{:>8}  {:>4}  job", "peak", "runs");
    for (key, peak, runs) in entries.iter().take(40) {
        println!("{:>8}  {runs:>4}  {key}", mem::fmt_size(*peak));
    }
    if entries.len() > 40 {
        println!("     ...  and {} smaller jobs", entries.len() - 40);
    }
    Ok(0)
}

fn warn_about_j(cmd: &[String]) {
    if tracker::overrides_jobserver(cmd) {
        let tool = cmd[0].rsplit('/').next().unwrap_or(&cmd[0]);
        eprintln!(
            "memj: warning: {tool} was given -j, so it may ignore memj. Use `memj -j N -- {tool}` instead."
        );
    }
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    if cli.history {
        return show_history();
    }
    if cli.status {
        return daemon::show_status();
    }
    let jobs = cli
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
        .max(1);
    if let Some(shell) = cli.print_env {
        daemon::print_env(shell, jobs);
        return Ok(0);
    }
    let mem = mem::read_meminfo()?;
    let reserve = cli
        .reserve
        .unwrap_or_else(|| (mem.total / 20).max(512 << 20));
    if mem.available < reserve + history::DEFAULT_GUESS && !cli.quiet {
        eprintln!(
            "memj: warning: only {} available and memj keeps {} free, so builds may run one job at a time until memory frees up",
            mem::fmt_size(mem.available),
            mem::fmt_size(reserve)
        );
    }
    if cli.daemon {
        controller::install_signal_handlers();
        return daemon::run(jobs, reserve, !cli.no_pause, cli.verbose);
    }
    if !cli.quiet {
        warn_about_j(&cli.cmd);
    }

    // Orphaned build processes get re-parented to us instead of init, so we
    // can keep tracking (and reaping) them.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    controller::install_signal_handlers();

    let tool = cli.cmd[0].rsplit('/').next().unwrap_or(&cli.cmd[0]);
    let style = jobserver::resolve(cli.style, tool);
    if !cli.quiet && style == jobserver::Style::Pipe && matches!(tool, "ninja" | "samu") {
        eprintln!("memj: warning: ninja only understands --style fifo");
    }
    let js = jobserver::Jobserver::create(style)?;
    let flags = js.makeflags(jobs);
    let child = Command::new(&cli.cmd[0])
        .args(&cli.cmd[1..])
        .env("MAKEFLAGS", &flags)
        .env("CARGO_MAKEFLAGS", &flags)
        .env_remove("MFLAGS")
        .spawn()
        .with_context(|| format!("couldn't run {}", cli.cmd[0]))?;

    let project = std::env::current_dir()?.display().to_string();
    let mut hist = history::History::load();
    if cli.verbose {
        eprintln!(
            "memj: up to {jobs} jobs ({:?} jobserver), keeping {} free ({} available now), unknown jobs guessed at {}",
            js.style(),
            mem::fmt_size(reserve),
            mem::fmt_size(mem.available),
            mem::fmt_size(hist.guess(&project))
        );
    }

    let cfg = controller::Config {
        cap_tokens: jobs - 1,
        reserve,
        pause: !cli.no_pause,
        verbose: cli.verbose,
    };
    let (code, st) = controller::run(
        controller::Mode::Wrap {
            root: child.id() as i32,
            project,
        },
        &js,
        &mut hist,
        &cfg,
    )?;
    if let Err(e) = hist.save() {
        eprintln!("memj: couldn't save job history: {e:#}");
    }
    if cli.verbose {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
        let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        eprintln!(
            "memj: own CPU time {:.2}s",
            secs(ru.ru_utime) + secs(ru.ru_stime)
        );
    }
    if !cli.quiet {
        eprintln!(
            "memj: {} jobs, up to {} at once ({:.1} on average), peak RAM use {} of {}, held back {:.1}s, paused {} ({:.1} job-seconds)",
            st.jobs,
            st.max_running,
            st.avg_running(),
            mem::fmt_size(st.peak_used),
            mem::fmt_size(mem.total),
            st.held_back.as_secs_f64(),
            st.pauses,
            st.paused_time.as_secs_f64()
        );
    }
    Ok(code)
}

fn main() {
    match real_main() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("memj: {e:#}");
            std::process::exit(1);
        }
    }
}
