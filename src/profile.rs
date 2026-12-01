//! Folded-stack profile model: parsing, aggregation, call tree, hot-function table.
//!
//! The on-disk format is the de-facto standard "folded stacks" format used by
//! Brendan Gregg's FlameGraph, py-spy, perf script collapsers, async-profiler, etc.:
//!
//! ```text
//! main;parse;tokenize 42
//! main;parse;alloc 7
//! ```

use crate::Mode;
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Write};

#[derive(Default, Debug)]
pub struct Profile {
    /// "root;...;leaf" -> sample count
    stacks: HashMap<String, u64>,
    total: u64,
}

/// A node of the call tree, serialized compactly for the HTML viewer.
#[derive(Serialize, Debug)]
pub struct Node {
    pub n: String,
    pub v: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub c: Vec<Node>,
}

/// Per-function totals.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Hot {
    pub n: String,
    /// samples where this function was the leaf (self time)
    pub s: u64,
    /// samples where this function appeared anywhere in the stack (counted once per stack)
    pub t: u64,
}

#[derive(Default)]
struct Builder {
    v: u64,
    kids: BTreeMap<String, Builder>,
}

impl Profile {
    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn add(&mut self, stack: &str, n: u64) {
        if n == 0 || stack.is_empty() {
            return;
        }
        *self.stacks.entry(stack.to_string()).or_default() += n;
        self.total += n;
    }

    pub fn parse<R: BufRead>(r: R) -> Result<Self> {
        let mut p = Profile::default();
        for (i, raw) in r.split(b'\n').enumerate() {
            let raw = raw.map_err(|e| anyhow!("reading line {}: {e}", i + 1))?;
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((stack, count)) = line.rsplit_once(' ') else {
                return Err(anyhow!(
                    "line {}: expected '<frame;frame;...> <count>'",
                    i + 1
                ));
            };
            let n = match count.parse::<u64>() {
                Ok(n) => n,
                Err(_) => count
                    .parse::<f64>()
                    .map(|f| f.round() as u64)
                    .map_err(|_| anyhow!("line {}: bad sample count {:?}", i + 1, count))?,
            };
            p.add(stack.trim_end(), n);
        }
        Ok(p)
    }

    pub fn write_folded<W: Write>(&self, w: &mut W) -> std::io::Result<()> {
        let mut keys: Vec<_> = self.stacks.iter().collect();
        keys.sort();
        for (stack, n) in keys {
            writeln!(w, "{stack} {n}")?;
        }
        Ok(())
    }

    /// Build the call tree. Branches holding less than `min_frac` of all samples are
    /// dropped (their time stays attributed to the parent as self time), which keeps
    /// the HTML small without hiding anything visible at normal zoom levels.
    pub fn tree(&self, min_frac: f64, mode: Option<Mode>) -> Node {
        let has_waits = self
            .stacks
            .keys()
            .any(|stack| wait_category(stack).is_some());
        let mut root = Builder::default();
        for (stack, &n) in &self.stacks {
            let mut cur = &mut root;
            cur.v += n;
            let tag = wait_category(stack)
                .map(|wait| format!("[off-cpu: {wait}]"))
                .or_else(|| {
                    (has_waits || mode == Some(Mode::Wall)).then(|| "[on-cpu]".to_string())
                });
            if let Some(tag) = tag {
                cur = cur.kids.entry(tag).or_default();
                cur.v += n;
            }
            for f in stack.split(';') {
                cur = cur.kids.entry(f.to_string()).or_default();
                cur.v += n;
            }
        }
        let min = (min_frac * self.total as f64).ceil() as u64;
        convert(root, "all".to_string(), min)
    }

    #[cfg(target_os = "linux")]
    pub fn wait_totals(&self) -> Vec<(&str, u64)> {
        let mut totals: HashMap<&str, u64> = HashMap::new();
        for (stack, &count) in &self.stacks {
            if let Some(wait) = wait_category(stack) {
                *totals.entry(wait).or_default() += count;
            }
        }
        let mut totals: Vec<_> = totals.into_iter().collect();
        totals.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        totals
    }

    pub fn hot(&self) -> Vec<Hot> {
        let mut m: HashMap<&str, (u64, u64)> = HashMap::new();
        for (stack, &n) in &self.stacks {
            let mut seen: HashSet<&str> = HashSet::new();
            let mut last = "";
            for f in stack.split(';') {
                last = f;
                if seen.insert(f) {
                    m.entry(f).or_default().1 += n;
                }
            }
            m.entry(last).or_default().0 += n;
        }
        let mut v: Vec<Hot> = m
            .into_iter()
            .map(|(n, (s, t))| Hot {
                n: n.to_string(),
                s,
                t,
            })
            .collect();
        v.sort_by(|a, b| b.s.cmp(&a.s).then(b.t.cmp(&a.t)).then(a.n.cmp(&b.n)));
        v
    }

    pub fn write_top<W: Write>(&self, n: usize, w: &mut W) -> std::io::Result<()> {
        let total = self.total.max(1) as f64;
        writeln!(w, "  {:>6}  {:>6}  {}", "self%", "total%", "function")?;
        for h in self.hot().into_iter().take(n) {
            writeln!(
                w,
                "  {:>5.1}%  {:>5.1}%  {}",
                100.0 * h.s as f64 / total,
                100.0 * h.t as f64 / total,
                shorten(&h.n, 100)
            )?;
        }
        Ok(())
    }
}

fn wait_category(stack: &str) -> Option<&str> {
    stack
        .rsplit(';')
        .next()?
        .strip_prefix("[off-cpu: ")?
        .strip_suffix(']')
}

fn convert(b: Builder, name: String, min: u64) -> Node {
    let c = b
        .kids
        .into_iter()
        .filter(|(name, k)| k.v >= min || name == "[on-cpu]" || name.starts_with("[off-cpu: "))
        .map(|(n, k)| convert(k, n, min))
        .collect();
    Node { n: name, v: b.v, c }
}

pub fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut o: String = s.chars().take(max.saturating_sub(1)).collect();
        o.push('…');
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Profile {
        Profile::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn parses_and_merges() {
        let pr = p("a;b 3\na;b 2\n# comment\n\na;c 5\n");
        assert_eq!(pr.total(), 10);
        let mut out = Vec::new();
        pr.write_folded(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a;b 5\na;c 5\n");
    }

    #[test]
    fn frame_names_may_contain_spaces() {
        let pr = p("main;std::vec::Vec<u8>::push (inlined) 4\n");
        assert_eq!(pr.hot()[0].n, "std::vec::Vec<u8>::push (inlined)");
    }

    #[test]
    fn rejects_garbage() {
        assert!(Profile::parse("nocount\n".as_bytes()).is_err());
        assert!(Profile::parse("a;b x\n".as_bytes()).is_err());
    }

    #[test]
    fn tree_values_add_up() {
        let t = p("a;b 3\na;c 1\nd 6\n").tree(0.0, None);
        assert_eq!(t.v, 10);
        let a = t.c.iter().find(|n| n.n == "a").unwrap();
        assert_eq!(a.v, 4);
        assert_eq!(a.c.iter().map(|n| n.v).sum::<u64>(), 4);
    }

    #[test]
    fn tree_prunes_tiny_branches() {
        let t = p("a 999\nb 1\n").tree(0.01, None);
        assert_eq!(t.c.len(), 1);
        assert_eq!(t.v, 1000);
    }

    #[test]
    fn hot_counts_recursion_once() {
        let h = p("f;f;f;g 10\nf 5\n").hot();
        let f = h.iter().find(|x| x.n == "f").unwrap();
        assert_eq!((f.s, f.t), (5, 15));
        let g = h.iter().find(|x| x.n == "g").unwrap();
        assert_eq!((g.s, g.t), (10, 10));
        assert_eq!(h[0].n, "g");
    }
}
