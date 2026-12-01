//! Flame: a language-agnostic sampling profiler that turns CPU stacks into flame graphs.

mod profile;
mod render;
#[cfg(target_os = "linux")]
mod sampler;
#[cfg(target_os = "linux")]
mod symbols;
#[cfg(target_os = "linux")]
mod syscalls;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use profile::Profile;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "flame",
    version,
    about = "Sampling profiler that turns CPU stacks into interactive flame graphs",
    long_about = "Flame samples the call stacks of any native process (C, C++, Rust, Go, Zig, ...) \
                  and renders the hot paths as a self-contained, interactive HTML flame graph.\n\n\
                  It also renders folded stacks produced by other profilers (py-spy, perf, \
                  async-profiler, ...), so one viewer covers every language."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sample a process (existing PID, or a command to launch) and write a flame graph
    Record(RecordArgs),
    /// Render folded stacks (from `flame record --folded`, py-spy, perf, ...) as HTML
    Render(RenderArgs),
    /// Print the hottest functions from a folded-stacks file
    Top(TopArgs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    OnCpu,
    OffCpu,
    Wall,
}

#[derive(Args)]
struct RecordArgs {
    /// Attach to a running process
    #[arg(short, long)]
    pid: Option<i32>,
    /// Sampling frequency in Hz (an odd-ish default avoids lockstep with timers)
    #[arg(short = 'F', long, default_value_t = 99)]
    freq: u32,
    /// Stop after this many seconds (a launched command is terminated at that point)
    #[arg(short, long)]
    duration: Option<f64>,
    /// HTML output file
    #[arg(short, long, default_value = "flame.html")]
    output: PathBuf,
    /// Also save the raw folded stacks here
    #[arg(long)]
    folded: Option<PathBuf>,
    /// Title shown in the report
    #[arg(long)]
    title: Option<String>,
    /// Sample runnable threads, blocked threads, or both
    #[arg(long, value_enum, default_value = "on-cpu")]
    mode: Mode,
    #[arg(long, hide = true, conflicts_with = "mode")]
    all_states: bool,
    /// Exclude comma-separated off-CPU wait categories
    #[arg(long, value_delimiter = ',')]
    exclude_wait: Vec<String>,
    /// Ignore off-CPU waits until observed for this many milliseconds
    #[arg(long, default_value_t = 0)]
    min_wait_ms: u64,
    /// Start every stack with the thread name
    #[arg(long)]
    per_thread: bool,
    /// Maximum stack depth to unwind
    #[arg(long, default_value_t = 256)]
    max_depth: usize,
    /// Command to launch and profile (everything after `--`)
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct RenderArgs {
    /// Folded stacks file, or `-` for stdin
    input: String,
    #[arg(short, long, default_value = "flame.html")]
    output: PathBuf,
    #[arg(long)]
    title: Option<String>,
    /// Drop branches below this percentage of all samples (keeps the file small)
    #[arg(long, default_value_t = 0.02)]
    min_pct: f64,
}

#[derive(Args)]
struct TopArgs {
    /// Folded stacks file, or `-` for stdin
    input: String,
    /// Number of functions to show
    #[arg(short, default_value_t = 20)]
    n: usize,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("flame: error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    match Cli::parse().cmd {
        Cmd::Record(a) => record(a),
        Cmd::Render(a) => {
            let p = read_folded(&a.input)?;
            let title = a.title.unwrap_or_else(|| a.input.clone());
            let html = render::html(&p, &title, &render::Meta::default(), a.min_pct / 100.0);
            std::fs::write(&a.output, html)
                .with_context(|| format!("writing {}", a.output.display()))?;
            eprintln!(
                "flame: wrote {} ({} samples)",
                a.output.display(),
                p.total()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Top(a) => {
            let p = read_folded(&a.input)?;
            p.write_top(a.n, &mut std::io::stdout().lock())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn read_folded(path: &str) -> Result<Profile> {
    if path == "-" {
        Profile::parse(BufReader::new(std::io::stdin().lock()))
    } else {
        let f = std::fs::File::open(path).with_context(|| format!("opening {path}"))?;
        Profile::parse(BufReader::new(f)).with_context(|| format!("parsing {path}"))
    }
}

#[cfg(not(target_os = "linux"))]
fn record(_: RecordArgs) -> Result<ExitCode> {
    bail!(
        "`flame record` needs Linux (ptrace + /proc). `flame render` and `flame top` work everywhere, \
         so you can still visualize folded stacks produced elsewhere."
    )
}

#[cfg(target_os = "linux")]
fn record(a: RecordArgs) -> Result<ExitCode> {
    use std::collections::HashMap;
    use std::time::Duration;

    match (a.pid, a.command.is_empty()) {
        (Some(_), false) => bail!("use either --pid or a command after `--`, not both"),
        (None, true) => bail!(
            "nothing to profile: pass --pid <PID> or a command after `--`\n  e.g. flame record -- ./my-program"
        ),
        _ => {}
    }
    if a.freq == 0 || a.freq > 10_000 {
        bail!("--freq must be between 1 and 10000");
    }
    if a.duration.is_some_and(|d| !(d > 0.0)) {
        bail!("--duration must be positive");
    }
    if !cfg!(target_arch = "x86_64") {
        bail!(
            "`flame record` currently supports x86_64 Linux only (aarch64 is planned). \
             `flame render` and `flame top` work on any platform."
        );
    }

    sampler::install_signal_handlers();
    let spawned = a.pid.is_none();
    let pid = match a.pid {
        Some(p) => p,
        None => sampler::spawn_traced(&a.command)?,
    };
    let title = a.title.clone().unwrap_or_else(|| {
        if spawned {
            a.command.join(" ")
        } else {
            format!("pid {pid}")
        }
    });

    let mut resolver = symbols::Resolver::new(pid);
    resolver.refresh();

    let mode = if a.all_states { Mode::Wall } else { a.mode };
    let opts = sampler::Options {
        hz: a.freq,
        duration: a.duration.map(Duration::from_secs_f64),
        mode,
        exclude_wait: a.exclude_wait,
        min_wait: Duration::from_millis(a.min_wait_ms),
        per_thread: a.per_thread,
        max_depth: a.max_depth.max(1),
    };
    eprintln!(
        "flame: sampling pid {pid} at {} Hz ({}){}",
        a.freq,
        mode.to_possible_value().unwrap().get_name(),
        if spawned { "" } else { " — Ctrl-C to stop" }
    );

    let raw = sampler::run(pid, &opts, &mut resolver)?;

    // Stop a launched command we cut short, then collect its exit status.
    let mut exit_code = 0u8;
    if spawned {
        let mut st = raw.exit_status.unwrap_or(-1);
        if st == -1 {
            let exited = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) };
            if exited == 0 {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                    libc::waitpid(pid, &mut st, 0);
                }
            }
        }
        if !raw.timed_out {
            if libc::WIFEXITED(st) {
                exit_code = libc::WEXITSTATUS(st) as u8;
            } else if libc::WIFSIGNALED(st) {
                exit_code = 128 + libc::WTERMSIG(st) as u8;
            }
        }
    }

    resolver.refresh();
    resolver.load_perf_map();

    if symbols::debug_enabled() {
        for (stack, n) in raw.stacks.iter().take(6) {
            let v: Vec<String> = stack
                .frames
                .iter()
                .map(|a| format!("{a:#x}={}", resolver.resolve(*a)))
                .collect();
            eprintln!("DEBUG x{n}: {}", v.join(" < "));
        }
        eprintln!(
            "DEBUG maps:\n{}",
            std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default()
        );
    }
    let mut cache: HashMap<u64, String> = HashMap::new();
    let mut profile = Profile::default();
    for (stack, count) in &raw.stacks {
        let resolved: Vec<String> = stack
            .frames
            .iter()
            .rev()
            .map(|&addr| {
                cache
                    .entry(addr)
                    .or_insert_with(|| resolver.resolve(addr))
                    .clone()
            })
            .collect();
        let mut names = Vec::with_capacity(resolved.len() + 2);
        if !stack.thread.is_empty() {
            names.push(&*stack.thread);
        }
        // The dynamic loader's kernel-built initial stack can contain non-code addresses.
        names.extend(
            resolved
                .iter()
                .map(String::as_str)
                .skip_while(|name| *name == "[unknown]"),
        );
        let wait;
        if let Some(category) = &stack.wait {
            wait = format!("[off-cpu: {category}]");
            names.push(&wait);
        } else if names.is_empty() {
            names.push("[unknown]");
        }
        profile.add(&names.join(";"), *count);
    }

    let wall = raw.wall.as_secs_f64();
    // Overhead = share of a sampled thread's wall time spent stopped by the profiler.
    let sampled_threads = raw.sampled.len().max(1) as f64;
    let paused_pct = if wall > 0.0 {
        100.0 * raw.paused.as_secs_f64() / (wall * sampled_threads)
    } else {
        0.0
    };
    eprintln!(
        "flame: {} samples over {:.1}s at {} Hz · {} thread(s) sampled · on-CPU pause {:.0}µs per sample (≈{:.2}% of its time)",
        raw.samples,
        wall,
        a.freq,
        raw.sampled.len(),
        if raw.cpu_samples > 0 {
            raw.paused.as_secs_f64() * 1e6 / raw.cpu_samples as f64
        } else {
            0.0
        },
        paused_pct,
    );
    let achieved = raw.ticks as f64 / wall.max(1e-9);
    if achieved < 0.9 * a.freq as f64 {
        eprintln!(
            "flame: note: only sustained {achieved:.0} Hz of the requested {} Hz. The CPUs are saturated, so the profiler itself \
             was waiting to be scheduled; lower --freq or leave a core free.",
            a.freq
        );
    }
    if raw.failed + raw.timeouts > 0 {
        eprintln!(
            "flame: note: {} samples failed to read registers, {} threads did not stop in time",
            raw.failed, raw.timeouts
        );
    }
    if raw.truncated > 0 {
        eprintln!(
            "flame: note: {} stacks were cut short (hit --max-depth {} or the 64 KiB stack snapshot)",
            raw.truncated, opts.max_depth
        );
    }
    if raw.wait_info_unavailable {
        eprintln!(
            "flame: note: some /proc syscall, wchan or stack data was unavailable; wait labels or stacks may be incomplete"
        );
    }
    if raw.samples == 0 {
        eprintln!(
            "flame: no samples. The process may have ended quickly or had no threads matching the sampling mode and filters."
        );
    } else if raw.shallow * 2 > raw.samples {
        eprintln!(
            "flame: warning: {}% of stacks have a single frame: unwinding could not get past the leaf function.\n\
             \x20      The target probably has no .eh_frame section (stripped?) and no frame pointers.\n\
             \x20      Rust: RUSTFLAGS=\"-C force-frame-pointers=yes\"   C/C++: -fno-omit-frame-pointer",
            100 * raw.shallow / raw.samples
        );
    }

    if let Some(path) = &a.folded {
        let mut f = std::io::BufWriter::new(
            std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?,
        );
        profile.write_folded(&mut f)?;
        f.flush()?;
    }
    let sample_interval = 1.0 / f64::from(a.freq);
    let meta = render::Meta {
        unit: Some("seconds"),
        mode: Some(mode),
        sample_interval: Some(sample_interval),
        hz: Some(a.freq),
        secs: Some(wall),
        threads: Some(raw.sampled.len()),
        paused_pct: Some(paused_pct),
    };
    std::fs::write(&a.output, render::html(&profile, &title, &meta, 0.0002))
        .with_context(|| format!("writing {}", a.output.display()))?;

    if profile.total() > 0 {
        eprintln!("\nhottest functions:");
        profile.write_top(10, &mut std::io::stderr().lock())?;
    }
    if mode != Mode::OnCpu {
        eprintln!("\noff-CPU waits (share of sampled thread-time):");
        for (category, count) in profile.wait_totals().into_iter().take(5) {
            eprintln!(
                "  {:>8.3} s  {:>5.1}%  {category}",
                count as f64 * sample_interval,
                100.0 * count as f64 / profile.total() as f64
            );
        }
    }
    if let Ok(path) = a.output.canonicalize() {
        use std::fmt::Write as _;
        use std::io::IsTerminal;

        let mut url = String::from("file://");
        for &byte in path.as_os_str().as_encoded_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                url.push(char::from(byte));
            } else {
                let _ = write!(url, "%{byte:02X}");
            }
        }
        if std::io::stderr().is_terminal() {
            eprintln!("\nflame: wrote \x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\");
        } else {
            eprintln!("\nflame: wrote {url}");
        }
    } else {
        eprintln!("\nflame: wrote {}", a.output.display());
    }
    Ok(ExitCode::from(exit_code))
}
