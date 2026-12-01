//! Stack sampler built on `ptrace(2)` (Linux, x86_64).
//!
//! How a sample is taken:
//!   1. Read scheduler state from `/proc` each tick.
//!   2. For runnable threads, seize and interrupt, snapshot registers and stack, then detach.
//!   3. For blocked threads, snapshot from procfs without stopping them.
//!   4. Unwind with DWARF CFI after taking the snapshot.
//!
//! The time each thread spends stopped is measured and reported as the profiler's overhead.

use crate::Mode;
use crate::symbols::{Cut, Resolver};
use anyhow::{Result, anyhow, bail};
use libc::{c_int, c_long, c_void, pid_t};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PTRACE_TRACEME: u32 = 0;
const PTRACE_DETACH: u32 = 17;
const PTRACE_GETREGSET: u32 = 0x4204;
const PTRACE_SEIZE: u32 = 0x4206;
const PTRACE_INTERRUPT: u32 = 0x4207;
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
    pub mode: Mode,
    pub exclude_wait: Vec<String>,
    pub min_wait: Duration,
    /// Prefix every stack with the thread's name.
    pub per_thread: bool,
    pub max_depth: usize,
}

#[derive(Hash, PartialEq, Eq)]
pub struct Stack {
    pub thread: String,
    /// Leaf-first lookup addresses.
    pub frames: Vec<u64>,
    pub wait: Option<String>,
    cut: bool,
}

#[derive(Default)]
pub struct Raw {
    pub stacks: HashMap<Rc<Stack>, u64>,
    pub wait_info_unavailable: bool,
    pub cpu_samples: u64,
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

fn read_proc<'a>(file: &File, buf: &'a mut [u8]) -> std::io::Result<&'a str> {
    let n = file.read_at(buf, 0)?;
    Ok(std::str::from_utf8(&buf[..n]).unwrap_or(""))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Syscall {
    number: i64,
    pc: u64,
    sp: u64,
}

fn parse_syscall(text: &str) -> Option<Syscall> {
    let mut fields = text.split_whitespace();
    let number = fields.next()?.parse().ok()?;
    // Outside a syscall the kernel prints "-1 SP PC", without the six arguments.
    if number != -1 {
        fields.nth(5)?;
    }
    let hex = |s: &str| u64::from_str_radix(s.strip_prefix("0x")?, 16).ok();
    Some(Syscall {
        number,
        sp: hex(fields.next()?)?,
        pc: hex(fields.next()?)?,
    })
}

#[derive(Default)]
struct WaitAge(Option<((i64, u64), Instant)>);

impl WaitAge {
    fn eligible(&mut self, call: Option<Syscall>, now: Instant, minimum: Duration) -> bool {
        let key = call
            .filter(|call| call.number >= 0)
            .map(|call| (call.number, call.pc));
        if self.0.map(|(key, _)| key) != key {
            self.0 = key.map(|key| (key, now));
        }
        minimum.is_zero() || self.0.is_some_and(|(_, since)| now - since >= minimum)
    }
}

fn excluded(category: &str, names: &[String]) -> bool {
    names.iter().any(|name| name.trim() == category)
}

struct Thr {
    pending: bool,
    name: Option<String>,
    state: char,
    seen: u64,
    stat: File,
    syscall: Option<File>,
    wchan: Option<File>,
    age: WaitAge,
    cached: Option<(Syscall, char, Option<Rc<Stack>>)>,
}

impl Thr {
    fn open(pid: pid_t, tid: pid_t, track_waits: bool) -> Option<Self> {
        let path = format!("/proc/{pid}/task/{tid}");
        Some(Self {
            pending: false,
            name: None,
            state: '?',
            seen: 0,
            stat: File::open(format!("{path}/stat")).ok()?,
            syscall: track_waits
                .then(|| File::open(format!("{path}/syscall")).ok())
                .flatten(),
            wchan: track_waits
                .then(|| File::open(format!("{path}/wchan")).ok())
                .flatten(),
            age: WaitAge::default(),
            cached: None,
        })
    }

    fn name(&mut self, pid: pid_t, tid: pid_t, per_thread: bool) -> String {
        if !per_thread {
            return String::new();
        }
        self.name
            .get_or_insert_with(|| {
                std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"))
                    .map(|s| s.trim().replace(';', "_"))
                    .unwrap_or_else(|_| format!("tid-{tid}"))
            })
            .clone()
    }
}

impl Raw {
    fn add(&mut self, tid: pid_t, sample: Rc<Stack>) {
        self.samples += 1;
        self.sampled.insert(tid);
        self.cpu_samples += u64::from(sample.wait.is_none());
        self.shallow += u64::from(sample.frames.len() <= 1);
        self.truncated += u64::from(sample.cut);
        *self.stacks.entry(sample).or_default() += 1;
    }
}

fn wait_sample(
    t: &mut Thr,
    thread: (pid_t, pid_t),
    now: Instant,
    opts: &Options,
    unavailable: &mut bool,
    snapshot: impl FnOnce(Option<Syscall>, String, String) -> Rc<Stack>,
) -> Option<Rc<Stack>> {
    let mut buf = [0; 256];
    let status = t.syscall.as_ref().and_then(|f| read_proc(f, &mut buf).ok());
    if status.is_some_and(|s| s.trim() == "running") {
        t.age = WaitAge::default();
        t.cached = None;
        return None;
    }
    let call = status.and_then(parse_syscall);
    *unavailable |= status.is_none();
    if t.cached
        .as_ref()
        .is_some_and(|(old, state, _)| Some(*old) != call || *state != t.state)
    {
        t.cached = None;
    }
    if !t.age.eligible(call, now, opts.min_wait) {
        return None;
    }
    if let Some((_, _, sample)) = &t.cached {
        return sample.clone();
    }
    let category = match (t.state, call.filter(|call| call.number >= 0)) {
        ('D', _) => "disk (D)".into(),
        (_, Some(call)) => crate::syscalls::name(call.number)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("syscall_{}", call.number)),
        _ => {
            let channel = t
                .wchan
                .as_ref()
                .and_then(|f| read_proc(f, &mut buf).ok())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "0");
            *unavailable |= channel.is_none();
            channel.unwrap_or("blocked").replace(';', "_")
        }
    };
    let sample = (!excluded(&category, &opts.exclude_wait))
        .then(|| snapshot(call, category, t.name(thread.0, thread.1, opts.per_thread)));
    t.cached = call.map(|call| (call, t.state, sample.clone()));
    sample
}

fn unwind_snapshot(
    resolver: &mut Resolver,
    (ip, sp, bp): (u64, u64, u64),
    stack: &[u8],
    max_depth: usize,
) -> (Vec<u64>, bool) {
    let (frames, cut) = resolver.unwind(ip, sp, bp, stack, max_depth);
    (
        frames,
        cut == Cut::Depth || (cut == Cut::Dump && stack.len() == STACK_DUMP),
    )
}

fn detach(tid: pid_t, wait: Wait) -> Option<c_int> {
    match wait {
        Wait::Interrupt | Wait::Group | Wait::Other => ptrace(PTRACE_DETACH, tid, 0, 0),
        Wait::Signal(s) => ptrace(PTRACE_DETACH, tid, 0, s as usize),
        Wait::Gone(s) => return Some(s),
        Wait::Timeout => return None,
    };
    Some(-1)
}

pub fn run(pid: pid_t, opts: &Options, resolver: &mut Resolver) -> Result<Raw> {
    let mem = match File::open(format!("/proc/{pid}/mem")) {
        Ok(file) => Some(file),
        Err(_) if opts.mode == Mode::OffCpu => None,
        Err(e) => bail!("cannot open /proc/{pid}/mem: {e}"),
    };
    let mut stack = vec![0u8; STACK_DUMP];
    let mut threads: HashMap<pid_t, Thr> = HashMap::new();
    let mut raw = Raw {
        wait_info_unavailable: mem.is_none(),
        ..Raw::default()
    };
    let interval = Duration::from_secs_f64(1.0 / opts.hz as f64);
    let start = Instant::now();
    let mut next = start;
    let mut last_refresh = start;
    let task_dir = format!("/proc/{pid}/task");
    let track_waits = opts.mode != Mode::OnCpu;
    let mut targets = Vec::new();

    loop {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let elapsed = start.elapsed();
        if opts.duration.is_some_and(|d| elapsed >= d) {
            raw.timed_out = true;
            break;
        }
        // Catch libraries added by the dynamic loader or dlopen().
        if raw.ticks < 3 || last_refresh.elapsed() > Duration::from_millis(250) {
            resolver.refresh();
            last_refresh = Instant::now();
        }

        let Ok(entries) = std::fs::read_dir(&task_dir) else {
            break;
        };
        raw.ticks += 1;
        for entry in entries.flatten() {
            let Some(tid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<pid_t>().ok())
            else {
                continue;
            };
            let t = match threads.entry(tid) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let Some(t) = Thr::open(pid, tid, track_waits) else {
                        continue;
                    };
                    e.insert(t)
                }
            };
            t.seen = raw.ticks;
        }
        threads.retain(|_, t| t.seen == raw.ticks || t.pending);

        // Seize runnable threads only for this sample. Interrupt immediately after reading
        // their state to narrow the race with a thread entering a blocking syscall.
        let mut stat = [0; 1024];
        for (&tid, t) in &mut threads {
            t.state = read_proc(&t.stat, &mut stat)
                .ok()
                .and_then(|s| s.rsplit_once(')'))
                .and_then(|(_, tail)| tail.trim_start().chars().next())
                .unwrap_or('?');
            if t.pending {
                if let Some(status) = detach(tid, wait_tid(tid, Duration::ZERO)) {
                    t.pending = false;
                    if tid == pid && status != -1 {
                        raw.exit_status = Some(status);
                    }
                }
                continue;
            }
            if opts.mode == Mode::OffCpu || t.pending || t.state != 'R' {
                continue;
            }
            if ptrace(PTRACE_SEIZE, tid, 0, 0) < 0 {
                let e = std::io::Error::last_os_error();
                if tid == pid && e.raw_os_error() != Some(libc::ESRCH) {
                    bail!(
                        "ptrace(SEIZE, {pid}) failed: {e}; profile your own child with flame record -- <cmd>"
                    );
                }
                continue;
            }
            let started = Instant::now();
            let requested = ptrace(PTRACE_INTERRUPT, tid, 0, 0) == 0;
            t.pending = true;
            targets.push((tid, started, requested));
        }

        for (tid, started, requested) in targets.drain(..) {
            let outcome = wait_tid(
                tid,
                if requested {
                    Duration::from_millis(25)
                } else {
                    Duration::ZERO
                },
            );
            let snap = if matches!(outcome, Wait::Interrupt) {
                get_regs(tid).map(|(ip, sp, bp)| {
                    let n = mem
                        .as_ref()
                        .and_then(|f| f.read_at(&mut stack, sp).ok())
                        .unwrap_or(0);
                    (ip, sp, bp, n)
                })
            } else {
                None
            };
            let t = threads.get_mut(&tid).unwrap();
            let interrupted = matches!(outcome, Wait::Interrupt);
            if let Some(status) = detach(tid, outcome) {
                t.pending = false;
                if tid == pid && status != -1 {
                    raw.exit_status = Some(status);
                }
            } else {
                raw.timeouts += 1;
            }
            if let Some((ip, sp, bp, n)) = snap {
                raw.paused += started.elapsed();
                let (frames, cut) =
                    unwind_snapshot(resolver, (ip, sp, bp), &stack[..n], opts.max_depth);
                raw.add(
                    tid,
                    Rc::new(Stack {
                        thread: t.name(pid, tid, opts.per_thread),
                        frames,
                        wait: None,
                        cut,
                    }),
                );
            } else if interrupted {
                raw.paused += started.elapsed();
                raw.failed += 1;
            }
        }

        if threads
            .values()
            .all(|t| matches!(t.state, 'Z' | 'X' | '?') && !t.pending)
        {
            break;
        }

        let now = Instant::now();
        for (&tid, t) in &mut threads {
            if track_waits && !t.pending && matches!(t.state, 'S' | 'D') {
                // PTRACE_INTERRUPT can restart in-flight syscalls. Read sleepers without stopping
                // them, including at teardown. Procfs gives no rbp, so rbp-based CFA can stop CFI.
                let sample = wait_sample(
                    t,
                    (pid, tid),
                    now,
                    opts,
                    &mut raw.wait_info_unavailable,
                    |call, wait, thread| {
                        let (frames, cut) = call
                            .filter(|call| call.pc != 0 && call.sp != 0)
                            .map_or_else(
                                || (Vec::new(), false),
                                |call| {
                                    let n = mem
                                        .as_ref()
                                        .and_then(|f| f.read_at(&mut stack, call.sp).ok())
                                        .unwrap_or(0);
                                    unwind_snapshot(
                                        resolver,
                                        (call.pc, call.sp, 0),
                                        &stack[..n],
                                        opts.max_depth,
                                    )
                                },
                            );
                        Rc::new(Stack {
                            thread,
                            frames,
                            wait: Some(wait),
                            cut,
                        })
                    },
                );
                if let Some(sample) = sample {
                    raw.add(tid, sample);
                }
            } else {
                t.age = WaitAge::default();
                t.cached = None;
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
    for (&tid, t) in &threads {
        if t.pending
            && let Some(status) = detach(tid, wait_tid(tid, Duration::from_millis(50)))
            && tid == pid
            && status != -1
        {
            raw.exit_status = Some(status);
        }
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_wait_tracks_syscall_and_pc_but_not_sp() {
        let call = Syscall {
            number: 0,
            pc: 12,
            sp: 24,
        };
        let start = Instant::now();
        let minimum = Duration::from_millis(10);
        let mut age = WaitAge::default();
        assert!(!age.eligible(Some(call), start, minimum));
        assert!(!age.eligible(Some(call), start + minimum / 2, minimum));
        assert!(age.eligible(Some(Syscall { sp: 48, ..call }), start + minimum, minimum));
        assert!(!age.eligible(Some(Syscall { pc: 13, ..call }), start + minimum, minimum));
        assert!(!age.eligible(
            Some(Syscall {
                number: 1,
                pc: 13,
                ..call
            }),
            start + minimum * 2,
            minimum
        ));
        assert!(!age.eligible(None, start + minimum * 3, minimum));
    }

    #[test]
    fn excludes_exact_wait_categories() {
        let names = [" futex".into(), "epoll_wait".into()];
        assert!(excluded("futex", &names));
        assert!(excluded("epoll_wait", &names));
        assert!(!excluded("futex_wait", &names));
        assert!(!excluded("read", &names));
    }

    #[test]
    fn reads_syscall_registers() {
        let call = parse_syscall(
            "0 0x3 0x99 0x1 0x0 0x0 0x0 0x20 0x30
",
        )
        .unwrap();
        assert_eq!((call.number, call.sp, call.pc), (0, 0x20, 0x30));
        assert_eq!(parse_syscall("-1 0x20 0x30").unwrap().number, -1);
        assert!(parse_syscall("running").is_none());
    }
}
