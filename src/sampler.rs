//! Stack sampler built on `ptrace(2)` (Linux, x86_64).
//!
//! How a sample is taken:
//!   1. `PTRACE_SEIZE` every thread once (does not stop it).
//!   2. Every tick (1/hz s) look at each thread's scheduler state in `/proc`. By default only
//!      threads in state `R` (on-CPU / runnable) are sampled, so idle threads cost nothing.
//!   3. `PTRACE_INTERRUPT` those threads, read the registers plus a copy of the top of the
//!      stack, and `PTRACE_CONT` them again immediately.
//!   4. Unwinding (DWARF CFI) and symbolization happen *after* the thread is running again.
//!
//! The time each thread spends stopped is measured and reported as the profiler's overhead.

use crate::symbols::{Cut, Resolver};
use anyhow::{Result, anyhow, bail};
use libc::{c_int, c_long, c_void, pid_t};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PTRACE_TRACEME: u32 = 0;
const PTRACE_CONT: u32 = 7;
const PTRACE_DETACH: u32 = 17;
const PTRACE_GETREGSET: u32 = 0x4204;
const PTRACE_SEIZE: u32 = 0x4206;
const PTRACE_INTERRUPT: u32 = 0x4207;
const PTRACE_LISTEN: u32 = 0x4208;
const PTRACE_EVENT_STOP: c_int = 128;
const NT_PRSTATUS: usize = 1;

/// How much of the stack (from `sp` upwards) is copied per sample.
const STACK_DUMP: usize = 64 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Make Ctrl-C / SIGTERM end the recording gracefully (output is still written).
pub fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

pub struct Options {
    pub hz: u32,
    pub duration: Option<Duration>,
    /// Sample threads that are blocked/sleeping too (wall-clock profile) instead of on-CPU only.
    pub all_states: bool,
    /// Prefix every stack with the thread's name.
    pub per_thread: bool,
    pub max_depth: usize,
}

#[derive(Default)]
pub struct Raw {
    /// (thread name or "", leaf-first lookup addresses) -> samples
    pub stacks: HashMap<(String, Vec<u64>), u64>,
    pub samples: u64,
    /// samples where unwinding could not get past the leaf frame
    pub shallow: u64,
    pub truncated: u64,
    pub failed: u64,
    pub timeouts: u64,
    pub paused: Duration,
    pub wall: Duration,
    /// sampling rounds actually run (compare with `hz * wall` to detect falling behind)
    pub ticks: u64,
    pub threads_seen: HashSet<pid_t>,
    /// threads that produced at least one sample
    pub sampled: HashSet<pid_t>,
    pub exit_status: Option<c_int>,
    pub timed_out: bool,
}

fn ptrace(req: u32, tid: pid_t, addr: usize, data: usize) -> c_long {
    unsafe { libc::ptrace(req as _, tid, addr as *mut c_void, data as *mut c_void) }
}

fn errno() -> Option<i32> {
    std::io::Error::last_os_error().raw_os_error()
}

/// Start `cmd` under ptrace, let it get through `execve`, then release it so it can be
/// attached with SEIZE like any other process. (A child of ours may always be attached to,
/// even when `ptrace_scope` forbids attaching to unrelated processes.)
pub fn spawn_traced(cmd: &[String]) -> Result<pid_t> {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]);
    unsafe {
        c.pre_exec(|| {
            if libc::ptrace(
                PTRACE_TRACEME as _,
                0,
                std::ptr::null_mut::<c_void>(),
                std::ptr::null_mut::<c_void>(),
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = c
        .spawn()
        .map_err(|e| anyhow!("failed to start {:?}: {e}", cmd[0]))?;
    let pid = child.id() as pid_t;
    std::mem::forget(child); // we reap it ourselves with waitpid

    let mut st: c_int = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut st, libc::__WALL) };
        if r == pid {
            break;
        }
        if r < 0 && errno() == Some(libc::EINTR) {
            continue;
        }
        bail!("waitpid({pid}) failed: {}", std::io::Error::last_os_error());
    }
    if !libc::WIFSTOPPED(st) {
        bail!("{:?} exited before it could be profiled", cmd[0]);
    }
    ptrace(PTRACE_DETACH, pid, 0, 0);
    Ok(pid)
}

enum Wait {
    /// stopped by our PTRACE_INTERRUPT
    Interrupt,
    /// a real group-stop (SIGSTOP/SIGTSTP...)
    Group,
    /// signal-delivery-stop: the signal must be passed on
    Signal(c_int),
    Other,
    Gone(c_int),
    Timeout,
}

fn classify(st: c_int) -> Wait {
    if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
        return Wait::Gone(st);
    }
    if libc::WIFSTOPPED(st) {
        let sig = libc::WSTOPSIG(st);
        let event = (st >> 16) & 0xff;
        return if event == PTRACE_EVENT_STOP {
            if sig == libc::SIGTRAP {
                Wait::Interrupt
            } else {
                Wait::Group
            }
        } else if event == 0 {
            Wait::Signal(sig)
        } else {
            Wait::Other
        };
    }
    Wait::Other
}

fn wait_tid(tid: pid_t, timeout: Duration) -> Wait {
    let start = Instant::now();
    let mut spins = 0u32;
    loop {
        let mut st: c_int = 0;
        let r = unsafe { libc::waitpid(tid, &mut st, libc::__WALL | libc::WNOHANG) };
        if r == tid {
            return classify(st);
        }
        if r < 0 {
            if errno() == Some(libc::EINTR) {
                continue;
            }
            return Wait::Gone(-1);
        }
        if start.elapsed() >= timeout {
            return Wait::Timeout;
        }
        spins += 1;
        if spins < 200 {
            std::hint::spin_loop();
        } else {
            std::thread::sleep(Duration::from_micros(20));
        }
    }
}

/// Wait for the stop requested with PTRACE_INTERRUPT, forwarding any real signals that
/// arrive first.
fn stop_thread(tid: pid_t, timeout: Duration) -> Wait {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match wait_tid(tid, left) {
            Wait::Signal(s) => {
                ptrace(PTRACE_CONT, tid, 0, s as usize);
            }
            other => return other,
        }
    }
}

/// (ip, sp, bp) of a stopped thread.
#[cfg(target_arch = "x86_64")]
fn get_regs(tid: pid_t) -> Option<(u64, u64, u64)> {
    unsafe {
        let mut r: libc::user_regs_struct = std::mem::zeroed();
        let mut iov = libc::iovec {
            iov_base: &mut r as *mut _ as *mut c_void,
            iov_len: std::mem::size_of::<libc::user_regs_struct>(),
        };
        if ptrace(
            PTRACE_GETREGSET,
            tid,
            NT_PRSTATUS,
            &mut iov as *mut _ as usize,
        ) < 0
        {
            return None;
        }
        Some((r.rip, r.rsp, r.rbp))
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn get_regs(_tid: pid_t) -> Option<(u64, u64, u64)> {
    None
}

fn list_threads(pid: pid_t) -> Option<Vec<(pid_t, char)>> {
    let rd = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let mut v = Vec::new();
    for e in rd.flatten() {
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<pid_t>().ok()) else {
            continue;
        };
        v.push((tid, thread_state(pid, tid).unwrap_or('?')));
    }
    Some(v)
}

fn thread_state(pid: pid_t, tid: pid_t) -> Option<char> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    let i = s.rfind(')')?;
    s[i + 1..].trim_start().chars().next()
}

struct Thr {
    /// A PTRACE_INTERRUPT is outstanding / the thread may be in a stop we haven't resumed.
    pending: bool,
    name: Option<String>,
}

pub fn run(pid: pid_t, opts: &Options, resolver: &mut Resolver) -> Result<Raw> {
    let mem = File::open(format!("/proc/{pid}/mem"))
        .map_err(|e| anyhow!("cannot open /proc/{pid}/mem: {e}"))?;
    let mut stack = vec![0u8; STACK_DUMP];
    let mut threads: HashMap<pid_t, Thr> = HashMap::new();
    let mut raw = Raw::default();
    let interval = Duration::from_secs_f64(1.0 / opts.hz as f64);
    let start = Instant::now();
    let mut next = start;
    let mut first = true;
    // Re-read the memory map often at first (the dynamic loader is still mapping libraries),
    // then every 250ms to catch dlopen().
    let mut last_refresh = start;

    loop {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let elapsed = start.elapsed();
        if opts.duration.is_some_and(|d| elapsed >= d) {
            raw.timed_out = true;
            break;
        }
        if elapsed < Duration::from_secs(1) || last_refresh.elapsed() > Duration::from_millis(250) {
            resolver.refresh();
            last_refresh = Instant::now();
        }

        let Some(list) = list_threads(pid) else { break };
        if list.iter().all(|(_, s)| matches!(s, 'Z' | 'X')) {
            break;
        }
        raw.ticks += 1;

        // Attach to new threads, forget exited ones.
        for (tid, st) in &list {
            if threads.contains_key(tid) || matches!(st, 'Z' | 'X') {
                continue;
            }
            if ptrace(PTRACE_SEIZE, *tid, 0, 0) == 0 {
                threads.insert(
                    *tid,
                    Thr {
                        pending: false,
                        name: None,
                    },
                );
                raw.threads_seen.insert(*tid);
            } else if *tid == pid && first {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ESRCH) {
                    bail!("process {pid} exited before sampling began");
                }
                bail!(
                    "ptrace(SEIZE, {pid}) failed: {e}\n\
                     hint: profile your own child with `flame record -- <cmd>`, run as root, or set \
                     /proc/sys/kernel/yama/ptrace_scope to 0"
                );
            }
        }
        first = false;
        let alive: HashSet<pid_t> = list.iter().map(|(t, _)| *t).collect();
        threads.retain(|t, _| alive.contains(t));

        // Phase 1: ask the threads we want to sample to stop.
        let mut targets: Vec<(pid_t, Instant)> = Vec::new();
        let mut gone: Vec<(pid_t, c_int)> = Vec::new();
        for (tid, st) in &list {
            let Some(t) = threads.get_mut(tid) else {
                continue;
            };
            if t.pending {
                // Finish off a stop left over from an earlier tick.
                match wait_tid(*tid, Duration::ZERO) {
                    Wait::Interrupt | Wait::Other => {
                        ptrace(PTRACE_CONT, *tid, 0, 0);
                        t.pending = false;
                    }
                    Wait::Group => {
                        ptrace(PTRACE_LISTEN, *tid, 0, 0);
                    }
                    Wait::Signal(s) => {
                        ptrace(PTRACE_CONT, *tid, 0, s as usize);
                    }
                    Wait::Gone(s) => gone.push((*tid, s)),
                    Wait::Timeout => {}
                }
                continue;
            }
            if matches!(st, 'Z' | 'X' | 'T' | 't') {
                continue;
            }
            if !opts.all_states && *st != 'R' {
                continue;
            }
            if ptrace(PTRACE_INTERRUPT, *tid, 0, 0) == 0 {
                t.pending = true;
                targets.push((*tid, Instant::now()));
            }
        }

        // Phase 2: snapshot each stopped thread, let it run again, then unwind the snapshot.
        for (tid, t0) in targets {
            match stop_thread(tid, Duration::from_millis(25)) {
                Wait::Interrupt => {
                    let snap = get_regs(tid).map(|(ip, sp, bp)| {
                        let n = mem.read_at(&mut stack, sp).unwrap_or(0);
                        (ip, sp, bp, n)
                    });
                    ptrace(PTRACE_CONT, tid, 0, 0);
                    raw.paused += t0.elapsed();
                    let Some(t) = threads.get_mut(&tid) else {
                        continue;
                    };
                    t.pending = false;
                    let Some((ip, sp, bp, n)) = snap else {
                        raw.failed += 1;
                        continue;
                    };
                    let (frames, cut) = resolver.unwind(ip, sp, bp, &stack[..n], opts.max_depth);
                    raw.samples += 1;
                    raw.sampled.insert(tid);
                    if frames.len() <= 1 {
                        raw.shallow += 1;
                    }
                    if cut == Cut::Depth || (cut == Cut::Dump && n == STACK_DUMP) {
                        raw.truncated += 1;
                    }
                    let name = if opts.per_thread {
                        t.name
                            .get_or_insert_with(|| {
                                std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"))
                                    .map(|s| s.trim().replace(';', "_"))
                                    .unwrap_or_else(|_| format!("tid-{tid}"))
                            })
                            .clone()
                    } else {
                        String::new()
                    };
                    *raw.stacks.entry((name, frames)).or_insert(0) += 1;
                }
                Wait::Group => {
                    ptrace(PTRACE_LISTEN, tid, 0, 0);
                }
                Wait::Other => {
                    ptrace(PTRACE_CONT, tid, 0, 0);
                    if let Some(t) = threads.get_mut(&tid) {
                        t.pending = false;
                    }
                }
                Wait::Gone(s) => gone.push((tid, s)),
                Wait::Timeout | Wait::Signal(_) => raw.timeouts += 1,
            }
        }

        for (tid, st) in gone {
            threads.remove(&tid);
            if tid == pid && st != -1 {
                raw.exit_status = Some(st);
            }
        }

        next += interval;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now; // fell behind: don't burst to catch up
        }
    }

    raw.wall = start.elapsed();

    // Let everything go.
    for (tid, t) in &threads {
        if !t.pending {
            ptrace(PTRACE_INTERRUPT, *tid, 0, 0);
        }
        if matches!(stop_thread(*tid, Duration::from_millis(50)), Wait::Gone(_)) {
            continue;
        }
        ptrace(PTRACE_DETACH, *tid, 0, 0);
    }
    Ok(raw)
}
