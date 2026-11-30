//! Module bookkeeping for a running (or recently exited) process: stack unwinding and
//! address -> function name resolution.
//!
//! * Unwinding uses DWARF CFI from each module's `.eh_frame` (via `framehop`), so target
//!   programs do NOT need frame pointers. Where no CFI exists (JIT code, stripped modules)
//!   framehop falls back to walking frame pointers.
//! * Names come from the ELF `.symtab` / `.dynsym` of every executable file mapping in
//!   `/proc/<pid>/maps`, plus `/tmp/perf-<pid>.map` for JIT'd code (Node `--perf-basic-prof`,
//!   JVM perf-map-agent, ...).
//!
//! Mappings are snapshotted *while sampling*, so everything still works after the target exits.

use framehop::x86_64::{CacheX86_64, UnwindRegsX86_64, UnwinderX86_64};
use framehop::{Error as UnwindError, ExplicitModuleSectionInfo, Unwinder};
use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol, SymbolKind};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
pub struct Mapping {
    pub start: u64,
    pub end: u64,
    pub offset: u64,
    pub path: String,
    pub exec: bool,
}

pub fn parse_maps(text: &str) -> Vec<Mapping> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(range), Some(perms), Some(off)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let _dev = it.next();
        let _inode = it.next();
        let path = it.collect::<Vec<_>>().join(" ");
        let Some((s, e)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(offset)) = (
            u64::from_str_radix(s, 16),
            u64::from_str_radix(e, 16),
            u64::from_str_radix(off, 16),
        ) else {
            continue;
        };
        out.push(Mapping {
            start,
            end,
            offset,
            path,
            exec: perms.as_bytes().get(2) == Some(&b'x'),
        });
    }
    out
}

struct Segment {
    off: u64,
    vaddr: u64,
    size: u64,
}

struct Sym {
    start: u64,
    end: u64,
    name: String,
}

type Section = (Range<u64>, Vec<u8>);

struct UnwindSections {
    eh_frame: Option<Section>,
    eh_frame_hdr: Option<Section>,
    debug_frame: Option<Vec<u8>>,
}

struct Module {
    segs: Vec<Segment>,
    syms: Vec<Sym>,
    /// Taken by `Resolver::refresh` when the module is registered with the unwinder.
    unwind: Option<UnwindSections>,
}

impl Module {
    fn load(path: &str) -> Option<Module> {
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        let data = std::fs::read(path).ok()?;
        let file = object::File::parse(&*data).ok()?;

        let segs = file
            .segments()
            .map(|s| {
                let (off, size) = s.file_range();
                Segment {
                    off,
                    vaddr: s.address(),
                    size,
                }
            })
            .collect();

        let mut raw: Vec<(u64, u64, String)> = Vec::new();
        for s in file.symbols().chain(file.dynamic_symbols()) {
            if s.kind() != SymbolKind::Text || !s.is_definition() || s.address() == 0 {
                continue;
            }
            let Ok(name) = s.name() else { continue };
            if name.is_empty() {
                continue;
            }
            raw.push((s.address(), s.size(), name.to_string()));
        }
        // Same address: keep the one with the biggest size (then the longest name).
        raw.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.len().cmp(&a.2.len()))
        });
        raw.dedup_by_key(|r| r.0);

        let starts: Vec<u64> = raw.iter().map(|r| r.0).collect();
        let syms = raw
            .into_iter()
            .enumerate()
            .map(|(i, (start, size, name))| {
                let end = if size > 0 {
                    start + size
                } else {
                    // Sizeless labels (hand-written asm): extend to the next symbol, within reason.
                    starts
                        .get(i + 1)
                        .copied()
                        .unwrap_or(start + 1)
                        .min(start + 4096)
                };
                Sym { start, end, name }
            })
            .collect();

        let section = |name: &str| -> Option<Section> {
            let s = file.section_by_name(name)?;
            let data = s.data().ok()?;
            Some((s.address()..s.address() + s.size(), data.to_vec()))
        };
        let unwind = UnwindSections {
            eh_frame: section(".eh_frame"),
            eh_frame_hdr: section(".eh_frame_hdr"),
            debug_frame: file
                .section_by_name(".debug_frame")
                .and_then(|s| s.data().ok())
                .map(|d| d.to_vec()),
        };
        let has_unwind = unwind.eh_frame.is_some() || unwind.debug_frame.is_some();
        Some(Module {
            segs,
            syms,
            unwind: has_unwind.then_some(unwind),
        })
    }

    /// `file_off` is the offset within the ELF file.
    fn lookup(&self, file_off: u64) -> Option<&str> {
        let seg = self
            .segs
            .iter()
            .find(|s| file_off >= s.off && file_off < s.off + s.size)?;
        let vaddr = file_off - seg.off + seg.vaddr;
        let idx = self.syms.partition_point(|s| s.start <= vaddr);
        let s = self.syms.get(idx.checked_sub(1)?)?;
        (vaddr < s.end).then_some(s.name.as_str())
    }
}

/// Why an unwind stopped before reaching the bottom of the stack.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Cut {
    /// reached the end of the stack (or unwinding simply could not continue)
    No,
    /// hit `--max-depth`
    Depth,
    /// needed stack memory beyond the captured dump
    Dump,
}

pub struct Resolver {
    pid: i32,
    maps: Vec<Mapping>,
    seen: HashSet<(u64, u64, u64, String)>,
    modules: HashMap<String, Option<Module>>,
    perf: Vec<(u64, u64, String)>,
    unwinder: UnwinderX86_64<Vec<u8>>,
    cache: CacheX86_64,
}

impl Resolver {
    pub fn new(pid: i32) -> Self {
        Resolver {
            pid,
            maps: Vec::new(),
            seen: HashSet::new(),
            modules: HashMap::new(),
            perf: Vec::new(),
            unwinder: UnwinderX86_64::new(),
            cache: CacheX86_64::new(),
        }
    }

    /// Re-read `/proc/<pid>/maps`; register any new executable mappings (symbols + unwind info).
    pub fn refresh(&mut self) {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{}/maps", self.pid)) else {
            return;
        };
        let all = parse_maps(&text);
        for m in all.iter().filter(|m| m.exec) {
            if !self.seen.insert((m.start, m.end, m.offset, m.path.clone())) {
                continue;
            }
            if m.path.starts_with('/') && !self.modules.contains_key(&m.path) {
                let mut module = Module::load(&m.path);
                if let Some(md) = module.as_mut() {
                    if let Some(u) = md.unwind.take() {
                        self.register_unwind(m, &all, &md.segs, u);
                    }
                }
                self.modules.insert(m.path.clone(), module);
            }
            self.maps.push(m.clone());
        }
    }

    fn register_unwind(
        &mut self,
        m: &Mapping,
        all: &[Mapping],
        segs: &[Segment],
        u: UnwindSections,
    ) {
        // Load bias: runtime address minus the address stated in the ELF, taken from the segment
        // that backs this mapping (vaddr - file offset is constant within a segment).
        // A mapping starts on a page boundary, which is the page start of the segment it maps.
        // Prefer an exact page-start match: an earlier segment can *contain* the mapping's file
        // offset (e.g. a read-only segment ending mid-page just before the text segment) and
        // would give a bias that is a page off, silently corrupting every unwound frame.
        let page = |x: u64| x & !0xfff;
        let seg = segs.iter().find(|s| page(s.off) == m.offset).or_else(|| {
            segs.iter()
                .rev()
                .find(|s| m.offset >= page(s.off) && m.offset < s.off + s.size)
        });
        let Some(seg) = seg else { return };
        let svma = if page(seg.off) == m.offset {
            page(seg.vaddr)
        } else {
            m.offset.wrapping_add(seg.vaddr.wrapping_sub(seg.off))
        };
        let bias = m.start.wrapping_sub(svma);
        let (lo, hi) = all
            .iter()
            .filter(|x| x.exec && x.path == m.path)
            .fold((u64::MAX, 0), |(lo, hi), x| {
                (lo.min(x.start), hi.max(x.end))
            });

        let info = ExplicitModuleSectionInfo {
            base_svma: 0,
            eh_frame_svma: u.eh_frame.as_ref().map(|s| s.0.clone()),
            eh_frame: u.eh_frame.map(|s| s.1),
            eh_frame_hdr_svma: u.eh_frame_hdr.as_ref().map(|s| s.0.clone()),
            eh_frame_hdr: u.eh_frame_hdr.map(|s| s.1),
            debug_frame: u.debug_frame,
            ..Default::default()
        };
        self.unwinder
            .add_module(framehop::Module::new(m.path.clone(), lo..hi, bias, info));
    }

    /// Unwind from captured registers and a copy of the stack memory starting at `sp`.
    /// Returns *lookup* addresses, leaf first (return addresses already have 1 subtracted so
    /// they fall inside the calling function even when the call was its last instruction).
    pub fn unwind(
        &mut self,
        ip: u64,
        sp: u64,
        bp: u64,
        stack: &[u8],
        max: usize,
    ) -> (Vec<u64>, Cut) {
        let mut read = |addr: u64| -> Result<u64, ()> {
            let off = usize::try_from(addr.checked_sub(sp).ok_or(())?).map_err(|_| ())?;
            let bytes = stack.get(off..).and_then(|s| s.get(..8)).ok_or(())?;
            Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
        };
        let mut it = self.unwinder.iter_frames(
            ip,
            UnwindRegsX86_64::new(ip, sp, bp),
            &mut self.cache,
            &mut read,
        );
        let mut frames = Vec::new();
        let mut cut = Cut::No;
        loop {
            match it.next() {
                Ok(Some(f)) => {
                    frames.push(f.address_for_lookup());
                    if frames.len() >= max {
                        cut = Cut::Depth;
                        break;
                    }
                }
                Ok(None) => break,
                Err(UnwindError::CouldNotReadStack(_)) => {
                    cut = Cut::Dump;
                    break;
                }
                Err(_) => break,
            }
        }
        if frames.is_empty() {
            frames.push(ip);
        }
        (frames, cut)
    }

    /// Load `/tmp/perf-<pid>.map` (lines of `START SIZE name`, hex, no 0x).
    pub fn load_perf_map(&mut self) {
        let Ok(text) = std::fs::read_to_string(format!("/tmp/perf-{}.map", self.pid)) else {
            return;
        };
        for line in text.lines() {
            let mut it = line.splitn(3, ' ');
            let (Some(a), Some(s), Some(name)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let (Ok(a), Ok(s)) = (u64::from_str_radix(a, 16), u64::from_str_radix(s, 16)) else {
                continue;
            };
            self.perf.push((a, a + s, name.trim().to_string()));
        }
        self.perf.sort();
    }

    fn perf_lookup(&self, addr: u64) -> Option<&str> {
        let idx = self.perf.partition_point(|p| p.0 <= addr);
        let p = self.perf.get(idx.checked_sub(1)?)?;
        (addr < p.1).then_some(p.2.as_str())
    }

    /// `addr` must be a lookup address as returned by [`Resolver::unwind`].
    pub fn resolve(&self, addr: u64) -> String {
        let mapping = self
            .maps
            .iter()
            .rev()
            .find(|m| addr >= m.start && addr < m.end);
        if let Some(m) = mapping {
            if m.path.starts_with('/') {
                if let Some(Some(module)) = self.modules.get(&m.path) {
                    if let Some(name) = module.lookup(addr - m.start + m.offset) {
                        return sanitize(&demangle(name));
                    }
                }
                return format!("[{}]", basename(&m.path));
            }
        }
        if let Some(n) = self.perf_lookup(addr) {
            return sanitize(n);
        }
        match mapping {
            Some(m) if m.path.starts_with('[') => m.path.clone(),
            _ => "[unknown]".to_string(),
        }
    }
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Folded format uses ';' as separator and '\n' as record terminator.
fn sanitize(s: &str) -> String {
    s.replace(';', ",").replace('\n', " ")
}

pub fn demangle(raw: &str) -> String {
    if let Ok(d) = rustc_demangle::try_demangle(raw) {
        return format!("{d:#}");
    }
    if raw.starts_with("_Z") {
        if let Ok(sym) = cpp_demangle::Symbol::new(raw) {
            if let Ok(s) = sym.demangle() {
                return s;
            }
        }
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_maps() {
        let text = "\
55d0c8a00000-55d0c8a21000 r-xp 00001000 fd:01 1234  /usr/bin/my prog
7f1c00000000-7f1c00021000 rw-p 00000000 00:00 0
7ffd1e5f0000-7ffd1e611000 rw-p 00000000 00:00 0                          [stack]
";
        let m = parse_maps(text);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].start, 0x55d0c8a00000);
        assert_eq!(m[0].offset, 0x1000);
        assert_eq!(m[0].path, "/usr/bin/my prog");
        assert!(m[0].exec);
        assert!(!m[1].exec);
        assert_eq!(m[2].path, "[stack]");
    }

    #[test]
    fn demangles_rust_and_cpp() {
        assert_eq!(
            demangle("_ZN4core3fmt5write17h0123456789abcdefE"),
            "core::fmt::write"
        );
        assert_eq!(demangle("_ZN3foo3barEv"), "foo::bar()");
        assert_eq!(demangle("plain_c_symbol"), "plain_c_symbol");
    }

    #[test]
    fn module_lookup_respects_sizes() {
        let m = Module {
            segs: vec![Segment {
                off: 0,
                vaddr: 0x1000,
                size: 0x2000,
            }],
            syms: vec![
                Sym {
                    start: 0x1100,
                    end: 0x1200,
                    name: "a".into(),
                },
                Sym {
                    start: 0x1200,
                    end: 0x1280,
                    name: "b".into(),
                },
            ],
            unwind: None,
        };
        // file offset 0x100 maps to vaddr 0x1100
        assert_eq!(m.lookup(0x100), Some("a"));
        assert_eq!(m.lookup(0x1ff), Some("a"));
        assert_eq!(m.lookup(0x200), Some("b"));
        assert_eq!(m.lookup(0x280), None); // past b's end
        assert_eq!(m.lookup(0x50), None); // before the first symbol
        assert_eq!(m.lookup(0x5000), None); // outside any segment
    }

    #[test]
    fn unwind_falls_back_to_frame_pointers_without_modules() {
        // Fake stack: [saved_fp, ret] pairs forming a 2-deep frame-pointer chain.
        // sp = 0x1000; fp = 0x1010 -> [0x1030, 0xAAAA]; 0x1030 -> [0, 0xBBBB]
        let mut stack = vec![0u8; 0x60];
        let put = |s: &mut Vec<u8>, addr: u64, v: u64| {
            let o = (addr - 0x1000) as usize;
            s[o..o + 8].copy_from_slice(&v.to_le_bytes());
        };
        put(&mut stack, 0x1010, 0x1030);
        put(&mut stack, 0x1018, 0xAAAA);
        put(&mut stack, 0x1030, 0);
        put(&mut stack, 0x1038, 0xBBBB);
        let mut r = Resolver::new(0);
        let (frames, _) = r.unwind(0x5555, 0x1000, 0x1010, &stack, 64);
        assert_eq!(frames[0], 0x5555);
        assert_eq!(&frames[1..3], &[0xAAAA - 1, 0xBBBB - 1]);
    }
}

/// Debug aid: set FLAME_DEBUG=1 to print unresolved addresses and the module table.
pub fn debug_enabled() -> bool {
    std::env::var_os("FLAME_DEBUG").is_some()
}
