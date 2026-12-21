// The in-memory symbol graph: discovery, cached/incremental parsing (parallel across threads),
// and scope-aware call-edge resolution.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::UNIX_EPOCH;

use std::sync::Mutex;

use crate::cache::{self, CachedFile, FileStamp};
use crate::intern::Interner;
use crate::parse::{
    crate_leaf, crate_of, find_antt_anchors, find_calls_per_anchor, find_rt_anchors, RawAnchor, RawCall,
};

#[derive(Clone)]
pub struct Symbol {
    pub name: String,
    pub name_lower: String,
    pub kind: String,
    pub file: String,
    pub crate_name: String,
    pub line: u32,
    pub signature: String,
}

/// Holds every raw call site, grouped two ways, but resolves none of them up front.
///
/// A repo of millions of lines can have tens of millions of call sites; resolving every one of
/// them into a scope-checked edge *for every symbol in the repo*, on every query, regardless of
/// which symbol the query actually asked about, is what previously made memory scale with the
/// whole repo instead of with the question being asked. `callers_of`/`callees_of` below resolve
/// on demand, touching only the one symbol's own raw calls (`calls_by_caller`) or the raw calls
/// that merely *mention* its name anywhere (`calls_by_name`, still unresolved candidates) --
/// never the full cross product. Peak memory is bounded by the raw call count once (same data,
/// held twice, grouped two ways), not by resolved-edge count times repo size.
pub struct Graph {
    pub symbols: Vec<Symbol>,
    pub by_name: HashMap<String, Vec<usize>>,
    by_crate_name: HashMap<(String, String), Vec<usize>>,
    calls_by_caller: HashMap<usize, Vec<(u32, Option<u32>)>>,
    calls_by_name: HashMap<u32, Vec<(usize, Option<u32>)>>,
    interner: Interner,
}

impl Graph {
    /// Total raw call sites indexed -- cheap (just summed vec lengths), unlike a resolved edge
    /// count, which would require resolving every call site in the repo just to report a number.
    pub fn raw_call_count(&self) -> usize {
        self.calls_by_caller.values().map(|v| v.len()).sum()
    }

    /// Symbols `idx` calls, scope-resolved. Only ever looks at `idx`'s own call sites (typically
    /// a handful) -- never the rest of the repo.
    pub fn callees_of(&self, idx: usize) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(calls) = self.calls_by_caller.get(&idx) {
            for &(name_id, qualifier_id) in calls {
                let name = self.interner.resolve(name_id);
                let qualifier = qualifier_id.map(|q| self.interner.resolve(q));
                out.extend(resolve_callees(&self.by_name, &self.by_crate_name, &self.symbols, idx, name, qualifier));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Symbols that call `idx`, scope-resolved. Looks only at call sites that raw-reference
    /// `idx`'s own name (via `calls_by_name`) -- bounded by how common that one name is, not by
    /// the repo's total call count -- then applies the same scope check each candidate would get
    /// from `callees_of`, keeping only the ones that actually resolve to `idx`.
    pub fn callers_of(&self, idx: usize) -> Vec<usize> {
        let name = &self.symbols[idx].name;
        let name_id = match self.interner.lookup(name) {
            Some(id) => id,
            None => return Vec::new(),
        };
        let mut out = Vec::new();
        if let Some(candidates) = self.calls_by_name.get(&name_id) {
            for &(caller_idx, qualifier_id) in candidates {
                if caller_idx == idx {
                    continue;
                }
                let qualifier = qualifier_id.map(|q| self.interner.resolve(q));
                let resolved =
                    resolve_callees(&self.by_name, &self.by_crate_name, &self.symbols, caller_idx, name, qualifier);
                if resolved.contains(&idx) {
                    out.push(caller_idx);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

struct Discovered {
    relative: String,
    absolute: PathBuf,
    stamp: FileStamp,
}

fn discover(root: &Path, dir: &Path, out: &mut Vec<Discovered>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if name.starts_with("bazel-") || name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            discover(root, &path, out);
        } else if name.ends_with(".rt") || name.ends_with(".antt") || name.ends_with(".rs") {
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let modified = match metadata.modified() {
                Ok(t) => t,
                Err(_) => continue,
            };
            let (secs, nanos) = match modified.duration_since(UNIX_EPOCH) {
                Ok(d) => (d.as_secs(), d.subsec_nanos()),
                Err(_) => continue,
            };
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            out.push(Discovered {
                relative,
                absolute: path,
                stamp: FileStamp {
                    secs,
                    nanos,
                    size: metadata.len(),
                },
            });
        }
    }
}

fn stamp_matches(a: &FileStamp, b: &FileStamp) -> bool {
    a.secs == b.secs && a.nanos == b.nanos && a.size == b.size
}

/// Parses a file's anchors *and* their calls in one read -- both get cached together, so a
/// cache hit later means this file is never read or scanned again, not just never re-parsed
/// for anchors while still being re-scanned for calls.
fn parse_file(path: &Path, interner: &Mutex<Interner>) -> (Vec<RawAnchor>, Vec<RawCall>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return (Vec::new(), Vec::new()),
    };
    let anchors = if path.extension().and_then(|e| e.to_str()) == Some("antt") {
        find_antt_anchors(&text)
    } else {
        find_rt_anchors(&text)
    };
    let calls = find_calls_per_anchor(&text, &anchors, interner);
    (anchors, calls)
}

fn worker_count(work: usize) -> usize {
    let available = thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    available.max(1).min(work.max(1))
}

/// Parses `files` (a slice of indices into `discovered`) across several threads, interning
/// every call's name/qualifier into the shared `interner` as they're found.
fn parse_in_parallel(
    discovered: &[Discovered],
    to_parse: &[usize],
    interner: &Mutex<Interner>,
) -> Vec<(usize, Vec<RawAnchor>, Vec<RawCall>)> {
    if to_parse.is_empty() {
        return Vec::new();
    }
    let workers = worker_count(to_parse.len());
    let chunk_size = (to_parse.len() + workers - 1) / workers;

    thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in to_parse.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                chunk
                    .iter()
                    .map(|&idx| {
                        let (anchors, calls) = parse_file(&discovered[idx].absolute, interner);
                        (idx, anchors, calls)
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            if let Ok(part) = handle.join() {
                results.extend(part);
            }
        }
        results
    })
}

// Above this many same-named candidates, "all candidates" stops being useful signal and starts
// being pure cost: a bare, unqualified reference to a name this common (`new`, `fmt`, `check`, ...
// in a large codebase) is genuinely ambiguous, so it's left unresolved rather than attributed to
// every same-named symbol in the repo. Qualified and same-crate lookups below are unaffected --
// they're O(1) via `by_crate_name`, not subject to this cap, and resolve the common case cheaply
// regardless of how common the bare name is elsewhere.
const AMBIGUOUS_FALLBACK_CAP: usize = 40;

fn resolve_callees(
    by_name: &HashMap<String, Vec<usize>>,
    by_crate_name: &HashMap<(String, String), Vec<usize>>,
    symbols: &[Symbol],
    caller_idx: usize,
    name: &str,
    qualifier: Option<&str>,
) -> Vec<usize> {
    if let Some(q) = qualifier {
        if let Some(v) = by_crate_name.get(&(q.to_lowercase(), name.to_string())) {
            let filtered: Vec<usize> = v.iter().copied().filter(|&c| c != caller_idx).collect();
            if !filtered.is_empty() {
                return filtered;
            }
        }
    }
    let caller_leaf = crate_leaf(&symbols[caller_idx].crate_name).to_lowercase();
    if let Some(v) = by_crate_name.get(&(caller_leaf, name.to_string())) {
        let filtered: Vec<usize> = v.iter().copied().filter(|&c| c != caller_idx).collect();
        if !filtered.is_empty() {
            return filtered;
        }
    }
    match by_name.get(name) {
        Some(v) if v.len() <= AMBIGUOUS_FALLBACK_CAP => {
            v.iter().copied().filter(|&c| c != caller_idx).collect()
        }
        _ => Vec::new(),
    }
}

/// Builds the graph for `root`, reusing `.rattlegraph/cache.bin` for any file whose mtime and
/// size haven't changed, re-parsing only what has (in parallel), and writing the cache back.
/// Cheap enough to call before every query, so the index is always fresh with no file watcher.
pub fn build_graph_cached(root: &Path) -> Graph {
    let mut discovered = Vec::new();
    discover(root, root, &mut discovered);

    let (mut old_cache, old_interner) = cache::load(root);
    let mut to_parse: Vec<usize> = Vec::new();
    for (idx, file) in discovered.iter().enumerate() {
        let reuse = old_cache
            .get(&file.relative)
            .map(|cached| stamp_matches(&cached.stamp, &file.stamp))
            .unwrap_or(false);
        if !reuse {
            to_parse.push(idx);
        }
    }

    // Seeded from whatever's already in the loaded cache, so files reused as-is keep ids that
    // still mean the same thing; freshly (re)parsed files just append any genuinely new strings.
    let interner_lock = Mutex::new(old_interner);
    let freshly_parsed = parse_in_parallel(&discovered, &to_parse, &interner_lock);
    let interner = interner_lock.into_inner().unwrap();
    let mut fresh_by_idx: HashMap<usize, (Vec<RawAnchor>, Vec<RawCall>)> =
        freshly_parsed.into_iter().map(|(idx, a, c)| (idx, (a, c))).collect();

    let mut new_cache: cache::Cache = HashMap::with_capacity(discovered.len());
    let mut symbols: Vec<Symbol> = Vec::new();
    // Grouped two ways directly, instead of a flat list later resolved for every symbol in the
    // repo: `calls_by_caller` answers "what does symbol X call" (its own call sites only),
    // `calls_by_name` answers "what raw-references this name anywhere" (the unresolved
    // candidate set for "who calls X", still scope-checked lazily per query in `Graph::callers_of`).
    // Same total entries as a flat list would hold -- building them this way, instead of as a
    // flat Vec resolved into per-symbol edge maps for every symbol up front, is what lets a
    // query touch only the one symbol it's actually about.
    let mut calls_by_caller: HashMap<usize, Vec<(u32, Option<u32>)>> = HashMap::new();
    let mut calls_by_name: HashMap<u32, Vec<(usize, Option<u32>)>> = HashMap::new();
    let mut changed = false;

    for (idx, file) in discovered.iter().enumerate() {
        let (anchors, calls) = if let Some(pair) = fresh_by_idx.remove(&idx) {
            changed = true;
            pair
        } else {
            let cached = old_cache.remove(&file.relative).unwrap();
            (cached.anchors, cached.calls)
        };
        let crate_name = crate_of(&file.relative).to_string();
        let base = symbols.len();
        for anchor in &anchors {
            symbols.push(Symbol {
                name: anchor.name.clone(),
                name_lower: anchor.name.to_lowercase(),
                kind: anchor.kind.clone(),
                file: file.relative.clone(),
                crate_name: crate_name.clone(),
                line: anchor.line,
                signature: anchor.signature.clone(),
            });
        }
        for call in &calls {
            let caller_idx = base + call.caller_index as usize;
            calls_by_caller.entry(caller_idx).or_insert_with(Vec::new).push((call.name, call.qualifier));
            calls_by_name.entry(call.name).or_insert_with(Vec::new).push((caller_idx, call.qualifier));
        }
        new_cache.insert(
            file.relative.clone(),
            CachedFile {
                stamp: FileStamp {
                    secs: file.stamp.secs,
                    nanos: file.stamp.nanos,
                    size: file.stamp.size,
                },
                anchors,
                calls,
            },
        );
    }

    if new_cache.len() != old_cache.len() {
        changed = true;
    }
    if changed {
        cache::save(root, &new_cache, &interner);
    }

    let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(symbols.len());
    let mut by_crate_name: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        by_name.entry(sym.name.clone()).or_insert_with(Vec::new).push(idx);
        let leaf = crate_leaf(&sym.crate_name).to_lowercase();
        by_crate_name.entry((leaf, sym.name.clone())).or_insert_with(Vec::new).push(idx);
    }

    Graph {
        symbols,
        by_name,
        by_crate_name,
        calls_by_caller,
        calls_by_name,
        interner,
    }
}
