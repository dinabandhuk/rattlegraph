// The in-memory symbol graph: discovery, cached/incremental parsing (parallel across threads),
// and scope-aware call-edge resolution.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::UNIX_EPOCH;

use crate::cache::{self, CachedFile, FileStamp};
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

pub struct Graph {
    pub symbols: Vec<Symbol>,
    pub by_name: HashMap<String, Vec<usize>>,
    pub callers_of: HashMap<usize, Vec<usize>>,
    pub callees_of: HashMap<usize, Vec<usize>>,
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
fn parse_file(path: &Path) -> (Vec<RawAnchor>, Vec<RawCall>) {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return (Vec::new(), Vec::new()),
    };
    let anchors = if path.extension().and_then(|e| e.to_str()) == Some("antt") {
        find_antt_anchors(&text)
    } else {
        find_rt_anchors(&text)
    };
    let calls = find_calls_per_anchor(&text, &anchors);
    (anchors, calls)
}

fn worker_count(work: usize) -> usize {
    let available = thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    available.max(1).min(work.max(1))
}

/// Parses `files` (a slice of indices into `discovered`) across several threads.
fn parse_in_parallel(discovered: &[Discovered], to_parse: &[usize]) -> Vec<(usize, Vec<RawAnchor>, Vec<RawCall>)> {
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
                        let (anchors, calls) = parse_file(&discovered[idx].absolute);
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

/// One call site, already attributed to its (global) caller symbol index -- resolving it needs
/// no file access at all, only the indices built below. Borrows its strings (from the cache
/// entries that own them) rather than cloning: with calls potentially numbering in the tens of
/// millions on a large repo, cloning every name/qualifier String here (even once) was the actual
/// dominant cost of a cold run -- far more than the file I/O or scanning itself.
struct GlobalCall<'a> {
    caller_idx: usize,
    name: &'a str,
    qualifier: Option<&'a str>,
}

/// Resolves every call in `calls` against the current symbol index. Pure in-memory: by the time
/// this runs, every file has already contributed its calls (fresh or from cache), so nothing
/// here ever touches the filesystem -- a cache hit for a file means its calls are *never*
/// re-read or re-scanned, not just never re-parsed for anchors.
fn build_edges(
    symbols: &[Symbol],
    by_name: &HashMap<String, Vec<usize>>,
    calls: &[GlobalCall],
) -> (HashMap<usize, Vec<usize>>, HashMap<usize, Vec<usize>>) {
    // Secondary index for O(1) qualifier/same-crate lookups in `resolve_callees`, instead of a
    // linear filter over every same-named candidate per call site -- the latter is fine at this
    // repo's scale but turns into a multi-hour hang on a large one once a name as common as
    // `new` or `check` has thousands of candidates and thousands of call sites.
    let mut by_crate_name: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        let leaf = crate_leaf(&sym.crate_name).to_lowercase();
        by_crate_name.entry((leaf, sym.name.clone())).or_insert_with(Vec::new).push(idx);
    }
    let by_crate_name = &by_crate_name;

    let workers = worker_count(calls.len());
    let chunk_size = ((calls.len() + workers - 1) / workers.max(1)).max(1);

    let edge_lists: Vec<Vec<(usize, usize)>> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in calls.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut local_edges: Vec<(usize, usize)> = Vec::new();
                for call in chunk {
                    for callee in
                        resolve_callees(by_name, by_crate_name, symbols, call.caller_idx, call.name, call.qualifier)
                    {
                        local_edges.push((call.caller_idx, callee));
                    }
                }
                local_edges
            }));
        }
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let mut callees_of: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut callers_of: HashMap<usize, Vec<usize>> = HashMap::new();
    for local in edge_lists {
        for (caller, callee) in local {
            callees_of.entry(caller).or_insert_with(Vec::new).push(callee);
            callers_of.entry(callee).or_insert_with(Vec::new).push(caller);
        }
    }
    // Each (caller, callee) pair may have been pushed once per matching call site (e.g. the same
    // function called twice, or an ambiguous fallback contributing the same candidate from two
    // different call sites) -- dedup once here rather than per-caller during the parallel pass.
    for v in callees_of.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    for v in callers_of.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    (callers_of, callees_of)
}

/// Builds the graph for `root`, reusing `.rattlegraph/cache.bin` for any file whose mtime and
/// size haven't changed, re-parsing only what has (in parallel), and writing the cache back.
/// Cheap enough to call before every query, so the index is always fresh with no file watcher.
pub fn build_graph_cached(root: &Path) -> Graph {
    let mut discovered = Vec::new();
    discover(root, root, &mut discovered);

    let mut old_cache = cache::load(root);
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

    let freshly_parsed = parse_in_parallel(&discovered, &to_parse);
    let mut fresh_by_idx: HashMap<usize, (Vec<RawAnchor>, Vec<RawCall>)> =
        freshly_parsed.into_iter().map(|(idx, a, c)| (idx, (a, c))).collect();

    let mut new_cache: cache::Cache = HashMap::with_capacity(discovered.len());
    let mut symbols: Vec<Symbol> = Vec::new();
    // (file_relative, base global symbol index) per file, resolved in pass 2 below -- by then
    // `new_cache` owns every file's calls, so pass 2 only ever *borrows* their strings instead
    // of cloning them. With calls potentially in the tens of millions on a large repo, cloning
    // each one's name/qualifier String here was the actual dominant cost of a cold run.
    let mut file_bases: Vec<(String, usize)> = Vec::with_capacity(discovered.len());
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
        file_bases.push((file.relative.clone(), base));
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

    // Pass 2: borrow every call's strings straight out of `new_cache` -- zero clones. Safe
    // because `new_cache` outlives `global_calls` and `build_edges` below; nothing moves out of
    // it again before both are done with it.
    let mut global_calls: Vec<GlobalCall> = Vec::new();
    for (file, base) in &file_bases {
        let cached = new_cache.get(file).unwrap();
        for call in &cached.calls {
            global_calls.push(GlobalCall {
                caller_idx: base + call.caller_index as usize,
                name: &call.name,
                qualifier: call.qualifier.as_deref(),
            });
        }
    }

    if changed {
        cache::save(root, &new_cache);
    }

    let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(symbols.len());
    for (idx, sym) in symbols.iter().enumerate() {
        by_name.entry(sym.name.clone()).or_insert_with(Vec::new).push(idx);
    }

    let (callers_of, callees_of) = build_edges(&symbols, &by_name, &global_calls);

    Graph {
        symbols,
        by_name,
        callers_of,
        callees_of,
    }
}
