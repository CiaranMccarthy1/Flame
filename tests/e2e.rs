//! End-to-end: compile a small program, profile it with `flame record`, and check the
//! folded output blames the right functions. Needs ptrace; skips (loudly) where it's blocked.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workdir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("e2e");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Returns self-time samples per leaf function, or None if ptrace isn't permitted here.
fn profile(bin: &Path, tag: &str) -> Option<(u64, HashMap<String, u64>, String)> {
    let folded = workdir().join(format!("{tag}.folded"));
    let html = workdir().join(format!("{tag} report #1.html"));
    let out = Command::new(env!("CARGO_BIN_EXE_flame"))
        .args(["record", "-F", "199", "-d", "3", "-o"])
        .arg(&html)
        .arg("--folded")
        .arg(&folded)
        .arg("--")
        .arg(bin)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        if stderr.contains("ptrace") || stderr.contains("Operation not permitted") {
            assert!(
                std::env::var_os("FLAME_REQUIRE_PTRACE").is_none(),
                "{stderr}"
            );
            eprintln!("SKIPPED {tag}: ptrace not permitted here: {stderr}");
            return None;
        }
        panic!("flame record failed: {stderr}");
    }
    assert!(
        stderr.lines().any(|line| {
            line.starts_with("flame: wrote file:///")
                && line.ends_with(&format!("/{tag}%20report%20%231.html"))
        }),
        "missing report link: {stderr}"
    );
    let text = std::fs::read_to_string(&folded).unwrap();
    let mut total = 0;
    let mut leaf: HashMap<String, u64> = HashMap::new();
    for line in text.lines() {
        let (stack, n) = line.rsplit_once(' ').unwrap();
        let n: u64 = n.parse().unwrap();
        total += n;
        *leaf
            .entry(stack.rsplit(';').next().unwrap().to_string())
            .or_default() += n;
    }
    assert!(
        html.metadata().unwrap().len() > 5_000,
        "html report should be written"
    );
    // Every frame must resolve, and every stack must reach the program's entry point.
    assert!(
        !text.contains("[unknown]"),
        "unresolved frames (bad unwind / load bias?):\n{text}"
    );
    assert!(
        text.lines()
            .all(|l| l.starts_with("_start;") || l.starts_with("[")),
        "stacks should be rooted at _start:\n{text}"
    );
    Some((total, leaf, text))
}

fn self_matching(leaf: &HashMap<String, u64>, needle: &str) -> u64 {
    leaf.iter()
        .filter(|(k, _)| k.contains(needle))
        .map(|(_, v)| v)
        .sum()
}

#[test]
fn rust_program_hot_path_is_found() {
    let bin = workdir().join("busy_rs");
    let st = Command::new("rustc")
        // Deliberately WITHOUT frame pointers: unwinding must come from .eh_frame CFI.
        .args(["-C", "opt-level=1", "-C", "force-frame-pointers=no", "-o"])
        .arg(&bin)
        .arg(fixture("busy.rs"))
        .status()
        .unwrap();
    assert!(st.success(), "fixture failed to compile");
    let Some((total, leaf, text)) = profile(&bin, "rust") else {
        return;
    };

    assert!(
        total > 200,
        "expected ~600 samples in 3s at 199Hz, got {total}"
    );
    let hot = self_matching(&leaf, "hot_math");
    assert!(
        hot as f64 > 0.55 * total as f64,
        "hot_math should dominate (got {hot}/{total}):\n{text}"
    );
    // The caller chain must be intact: hot_math is called from run_batch, called from main.
    let chain = text
        .lines()
        .filter(|l| l.contains("run_batch;") && l.contains("hot_math"))
        .count();
    assert!(
        chain > 0,
        "caller chain run_batch -> hot_math missing:\n{text}"
    );
}

#[test]
fn c_program_hot_path_is_found() {
    if Command::new("cc").arg("--version").output().is_err() {
        eprintln!("SKIPPED c test: no C compiler");
        return;
    }
    let bin = workdir().join("busy_c");
    let st = Command::new("cc")
        // Deliberately WITHOUT frame pointers (leaf functions are frameless at -O2).
        .args(["-O2", "-fomit-frame-pointer", "-o"])
        .arg(&bin)
        .arg(fixture("busy.c"))
        .status()
        .unwrap();
    assert!(st.success(), "fixture failed to compile");
    let Some((total, leaf, text)) = profile(&bin, "c") else {
        return;
    };

    assert!(total > 200, "expected ~600 samples, got {total}");
    let crunch = self_matching(&leaf, "crunch");
    let shuffle = self_matching(&leaf, "shuffle");
    assert!(
        crunch > shuffle,
        "crunch ({crunch}) should outweigh shuffle ({shuffle}):\n{text}"
    );
    assert!(
        crunch as f64 > 0.5 * total as f64,
        "crunch should dominate ({crunch}/{total}):\n{text}"
    );
    assert!(
        text.lines().any(|l| l.contains("batch;crunch")),
        "caller chain batch -> crunch missing:\n{text}"
    );
}

#[test]
fn render_roundtrip_from_folded() {
    let input = workdir().join("rt.folded");
    std::fs::write(
        &input,
        "main;parse;tokenize 70\nmain;parse;alloc 10\nmain;emit 20\n",
    )
    .unwrap();
    let html = workdir().join("rt.html");
    let st = Command::new(env!("CARGO_BIN_EXE_flame"))
        .args(["render"])
        .arg(&input)
        .arg("-o")
        .arg(&html)
        .status()
        .unwrap();
    assert!(st.success());
    let page = std::fs::read_to_string(&html).unwrap();
    assert!(page.contains("tokenize") && page.contains("\"v\":100"));

    let top = Command::new(env!("CARGO_BIN_EXE_flame"))
        .args(["top"])
        .arg(&input)
        .output()
        .unwrap();
    let top = String::from_utf8_lossy(&top.stdout);
    let first = top.lines().nth(1).unwrap();
    assert!(
        first.contains("tokenize") && first.contains("70.0%"),
        "{top}"
    );
}

fn wait_fixture() -> &'static Path {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let bin = workdir().join("wait-fixture");
        let status = Command::new("cc")
            .args([
                "-O2",
                "-fomit-frame-pointer",
                "-fno-optimize-sibling-calls",
                "-pthread",
                "-o",
            ])
            .arg(&bin)
            .arg(fixture("wait.c"))
            .status()
            .expect("C compiler is required for wait tests");
        assert!(status.success());
        bin
    })
}

struct WaitReport {
    folded: String,
    data: serde_json::Value,
    stderr: String,
    stdout: Vec<u8>,
}

fn record_wait(kind: &str, tag: &str, options: &[&str]) -> Option<WaitReport> {
    let path = workdir().join(tag);
    let html = path.with_extension("html");
    let folded = path.with_extension("folded");
    let out = Command::new(env!("CARGO_BIN_EXE_flame"))
        .args(["record", "-F", "99", "-d", "3"])
        .args(options)
        .arg("-o")
        .arg(&html)
        .arg("--folded")
        .arg(&folded)
        .arg("--")
        .arg(wait_fixture())
        .arg(kind)
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    if stderr.contains("failed to start") && stderr.contains("Operation not permitted") {
        assert!(
            std::env::var_os("FLAME_REQUIRE_PTRACE").is_none(),
            "{stderr}"
        );
        eprintln!("SKIPPED {tag}: ptrace not permitted here: {stderr}");
        return None;
    }
    assert!(out.status.success(), "flame record failed: {stderr}");
    let html = std::fs::read_to_string(html).unwrap();
    let json = html
        .split_once("const D = ")
        .unwrap()
        .1
        .split_once(";\n")
        .unwrap()
        .0;
    Some(WaitReport {
        folded: std::fs::read_to_string(folded).unwrap(),
        data: serde_json::from_str(json).unwrap(),
        stderr,
        stdout: out.stdout,
    })
}

fn result(stdout: &[u8]) -> (i64, u64) {
    let text = std::str::from_utf8(stdout).unwrap();
    let (rc, ms) = text.trim().split_once(' ').expect("fixture did not finish");
    (rc.parse().unwrap(), ms.parse().unwrap())
}

fn same_result(kind: &str, report: &WaitReport) {
    let baseline = Command::new(wait_fixture()).arg(kind).output().unwrap();
    assert!(baseline.status.success());
    let (expected, base_ms) = result(&baseline.stdout);
    let (actual, ms) = result(&report.stdout);
    assert_eq!(expected, actual, "{kind} return value");
    assert!(
        base_ms.abs_diff(ms) < 150,
        "{kind}: baseline {base_ms} ms, profiled {ms} ms"
    );
}

#[test]
fn sleep_is_attributed_only_in_off_cpu_mode() {
    let Some(off) = record_wait("sleep", "sleep-off", &["--mode", "off-cpu"]) else {
        return;
    };
    same_result("sleep", &off);
    let hot = &off.data["hot"][0];
    assert!(
        matches!(
            hot["n"].as_str(),
            Some("[off-cpu: nanosleep]" | "[off-cpu: clock_nanosleep]")
        ),
        "{hot}"
    );
    assert!(hot["s"].as_u64().unwrap() * 10 > off.data["tree"]["v"].as_u64().unwrap() * 9);
    assert!(
        off.folded.contains("main;sleep_wait;") && !off.folded.contains("[unknown]"),
        "{}",
        off.folded
    );
    assert!(off.stderr.contains("pause 0µs") && off.stderr.contains("off-CPU waits"));

    let on = record_wait("sleep", "sleep-on", &[]).unwrap();
    assert!(!on.folded.is_empty() && !on.folded.contains("[off-cpu:"));
    let sleep_ticks: u64 = on
        .folded
        .lines()
        .filter(|line| line.contains("sleep_wait"))
        .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
        .sum();
    assert!(
        sleep_ticks <= 2,
        "blocked time leaked into the on-CPU report: {}",
        on.folded
    );
}

#[test]
fn contended_mutex_keeps_the_waiter_call_chain() {
    let Some(report) = record_wait(
        "lock",
        "lock-off",
        &["--mode", "off-cpu", "--min-wait-ms", "100"],
    ) else {
        return;
    };
    assert!(
        report.folded.lines().any(|line| {
            let (stack, count) = line.rsplit_once(' ').unwrap();
            stack.contains("waiter;lock_wait;")
                && stack.ends_with("[off-cpu: futex]")
                && count.parse::<u64>().unwrap() > 35
        }),
        "{}",
        report.folded
    );
    let filtered = record_wait(
        "lock",
        "lock-filtered",
        &[
            "--mode",
            "off-cpu",
            "--min-wait-ms",
            "100",
            "--exclude-wait",
            "futex,read",
        ],
    )
    .unwrap();
    assert!(!filtered.folded.is_empty() && !filtered.folded.contains("[off-cpu: futex]"));
}

#[test]
fn wait_filters_can_drop_a_wait_entirely() {
    let Some(report) = record_wait(
        "sleep",
        "wait-too-short",
        &["--mode", "off-cpu", "--min-wait-ms", "2000"],
    ) else {
        return;
    };
    assert!(report.folded.is_empty());
}

fn check_wait(kind: &str, category: &str) {
    let Some(report) = record_wait(kind, kind, &["--mode", "off-cpu"]) else {
        return;
    };
    same_result(kind, &report);
    assert_eq!(report.data["hot"][0]["n"], format!("[off-cpu: {category}]"));
    assert!(
        report
            .folded
            .lines()
            .any(|line| line.contains(&format!(";[off-cpu: {category}] ")))
    );
}

#[test]
fn blocking_read_is_unaffected() {
    check_wait("read", "read");
}

#[test]
fn timed_futex_is_unaffected() {
    check_wait("futex", "futex");
}

#[test]
fn epoll_wait_is_unaffected() {
    check_wait("epoll", "epoll_wait");
}

#[test]
fn poll_is_unaffected() {
    check_wait("poll", "poll");
}

#[test]
fn wall_report_combines_both_modes_in_thread_time() {
    let Some(report) = record_wait("sleep", "sleep-wall", &["--mode", "wall"]) else {
        return;
    };
    let tree = &report.data["tree"];
    let roots = tree["c"].as_array().unwrap();
    assert!(roots.iter().any(|n| n["n"] == "[on-cpu]"));
    assert!(
        roots
            .iter()
            .any(|n| n["n"].as_str().unwrap().starts_with("[off-cpu: "))
    );
    let total = tree["v"].as_u64().unwrap();
    assert_eq!(
        roots.iter().map(|n| n["v"].as_u64().unwrap()).sum::<u64>(),
        total
    );
    assert_eq!(report.data["meta"]["unit"], "seconds");
    assert_eq!(report.data["meta"]["mode"], "wall");
    let interval = report.data["meta"]["sample_interval"].as_f64().unwrap();
    assert!((interval * total as f64 - 1.18).abs() < 0.25, "{tree}");
    same_result("sleep", &report);

    let alias = record_wait("sleep", "sleep-alias", &["--all-states"]).unwrap();
    assert_eq!(alias.data["meta"]["mode"], "wall");
}
