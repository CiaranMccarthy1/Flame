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
