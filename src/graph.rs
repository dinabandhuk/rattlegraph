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
use crate::revindex::RevIndex;

#[derive(Clone)]
pub struct Symbol {
    pub name: String,
    pub name_lower: String,
    pub kind: String,
    pub file: String,
    pub crate_name: String,
    pub line: u32,
    pub signature: String,
    /// Position within `file`'s own anchor list -- matches `RawCall::caller_index` for calls
    /// found inside this symbol, so `callees_of` can pick this symbol's own calls straight out
    /// of `files[&self.file].calls` without a second, separately-stored copy of them.
    local_index: u32,
}

/// Resolves call edges on demand instead of materializing them for every symbol in the repo.
///
/// A repo of millions of lines can have tens of millions of call sites; resolving every one of
/// them into a scope-checked edge *for every symbol*, on every query, regardless of which symbol
/// the query actually asked about, is what previously made memory scale with the whole repo
/// instead of with the question being asked. `files` (needed anyway, to round-trip
/// `.rattlegraph/cache.bin`) answers "what does symbol X call" directly -- no second in-memory
/// copy of the same calls grouped a different way. `revindex` answers "who mentions this name
/// anywhere" from disk, built with only distinct-name-sized bookkeeping resident at build time,
/// read back later via one bounded seek per query -- never the rest of the repo's calls.
pub struct Graph {
    pub symbols: Vec<Symbol>,
    pub by_name: HashMap<String, Vec<usize>>,
    by_crate_name: HashMap<(String, String), Vec<usize>>,
    files: cache::Cache,
    revindex: RevIndex,
    interner: Interner,
}

impl Graph {
    /// Total raw call sites indexed -- cheap (summed vec lengths already resident for `files`),
    /// unlike a resolved edge count, which would require resolving every call site in the repo
    /// just to report a number.
    pub fn raw_call_count(&self) -> usize {
        self.files.values().map(|f| f.calls.len()).sum()
    }

    /// Symbols `idx` calls, scope-resolved. Only ever looks at `idx`'s own call sites (typically
    /// a handful, picked out of its own file's calls by `local_index`) -- never the rest of the
    /// repo.
    pub fn callees_of(&self, idx: usize) -> Vec<usize> {
        let sym = &self.symbols[idx];
        let mut out = Vec::new();
        if let Some(cached) = self.files.get(&sym.file) {
            for call in &cached.calls {
                if call.caller_index != sym.local_index {
                    continue;
                }
                let name = self.interner.resolve(call.name);
                let qualifier = call.qualifier.map(|q| self.interner.resolve(q));
                out.extend(resolve_callees(&self.by_name, &self.by_crate_name, &self.symbols, idx, name, qualifier));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Up to `limit` symbols matching `query`, best first: exact name, name prefix, name
    /// substring, then signature text. The flag says whether matches were left out.
    pub fn search(&self, query: &str, limit: usize) -> (Vec<usize>, bool) {
        let q = query.to_lowercase();
        let mut ranked: [Vec<usize>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut truncated = false;
        for (idx, sym) in self.symbols.iter().enumerate() {
            let rank = if sym.name_lower == q {
                0
            } else if sym.name_lower.starts_with(&q) {
                1
            } else if sym.name_lower.contains(&q) {
                2
            } else if ranked[3].len() <= limit && sym.signature.to_lowercase().contains(&q) {
                3
            } else {
                continue;
            };
            if ranked[rank].len() < limit {
                ranked[rank].push(idx);
            } else {
                truncated = true;
            }
        }
        let mut out: Vec<usize> = Vec::new();
        for bucket in ranked {
            for idx in bucket {
                if out.len() < limit {
                    out.push(idx);
                } else {
                    truncated = true;
                }
            }
        }
        (out, truncated)
    }

    /// Symbols that call `idx`, scope-resolved. Looks only at call sites that raw-reference
    /// `idx`'s own name (one seek into `revindex`) -- bounded by how common that one name is,
    /// not by the repo's total call count -- then applies the same scope check each candidate
    /// would get from `callees_of`, keeping only the ones that actually resolve to `idx`.
    pub fn callers_of(&self, idx: usize) -> Vec<usize> {
        let name = &self.symbols[idx].name;
        let name_id = match self.interner.lookup(name) {
            Some(id) => id,
            None => return Vec::new(),
        };
        let mut out = Vec::new();
        for (caller_idx, qualifier_id) in self.revindex.lookup(name_id) {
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
        // "build" joins the other generated-output directory names already skipped here: for a
        // Rattle repo specifically, it's the compiler's own build/bootstrap output (per this
        // project's own README), not source -- and it can dwarf the real source tree. On
        // rattle/rattle itself, build/ held 1.1GB of generated .antt dumps against 199MB of
        // actual source: indexing it as if it were code, not a toolchain's build artifacts, was
        // the real reason memory scaled far past what the repo's genuine size would ever need.
        if name.starts_with("bazel-")
            || name.starts_with('.')
            || name == "target"
            || name == "node_modules"
            || name == "build"
        {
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

/// Identity of the file at `path` as (mtime secs, mtime nanos, size), if it can be read.
pub fn file_id(path: &Path) -> Option<(u64, u32, u64)> {
    let metadata = fs::metadata(path).ok()?;
    let since = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((since.as_secs(), since.subsec_nanos(), metadata.len()))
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
    let antt = path.extension().and_then(|e| e.to_str()) == Some("antt");
    let anchors = if antt {
        find_antt_anchors(&text)
    } else {
        find_rt_anchors(&text)
    };
    let calls = find_calls_per_anchor(&text, &anchors, antt, interner);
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

/// Cheap check for whether anything on disk has changed since `graph` was built: a `discover()`
/// walk (stat calls only, no parsing or deserialization) plus a stamp comparison against what's
/// already resident in `graph.files`. Lets a long-running server (see mcp.rs's `serve`) skip the
/// real cost of `build_graph_cached` -- reloading cache.bin from disk and reconstructing every
/// `Symbol` -- on a tool call where nothing actually changed, instead of paying it every time.
pub fn is_unchanged(root: &Path, graph: &Graph) -> bool {
    let mut discovered = Vec::new();
    discover(root, root, &mut discovered);
    if discovered.len() != graph.files.len() {
        return false;
    }
    discovered.iter().all(|file| {
        graph
            .files
            .get(&file.relative)
            .map(|cached| stamp_matches(&cached.stamp, &file.stamp))
            .unwrap_or(false)
    })
}

/// Builds the graph for `root`, reusing `.rattlegraph/cache.bin` for any file whose mtime and
/// size haven't changed, re-parsing only what has (in parallel), and writing the cache back.
/// Cheap enough to call before every query, so the index is always fresh with no file watcher.
pub fn build_graph_cached(root: &Path) -> Graph {
    let mut discovered = Vec::new();
    discover(root, root, &mut discovered);

    let (mut old_cache, old_interner) = cache::load(root);
    // Captured before the loop below removes each reused file's entry from `old_cache` as it
    // goes -- comparing against `old_cache.len()` afterward would compare "every file now" to
    // "whatever's left unmatched" (near zero whenever nothing changed), forcing `changed = true`
    // on every single run and paying for a full revindex rebuild + cache rewrite every time.
    let old_file_count = old_cache.len();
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
    // Each file's own global symbol-index base -- small (one entry per file), kept only so the
    // revindex build below can turn a call's file-local `caller_index` into a global one without
    // re-deriving file ordering from scratch.
    let mut file_bases: HashMap<String, u32> = HashMap::with_capacity(discovered.len());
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
        let base = symbols.len() as u32;
        file_bases.insert(file.relative.clone(), base);
        for (local_index, anchor) in anchors.iter().enumerate() {
            symbols.push(Symbol {
                name: anchor.name.clone(),
                name_lower: anchor.name.to_lowercase(),
                kind: anchor.kind.clone(),
                file: file.relative.clone(),
                crate_name: crate_name.clone(),
                line: anchor.line,
                signature: anchor.signature.clone(),
                local_index: local_index as u32,
            });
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

    if new_cache.len() != old_file_count {
        changed = true;
    }
    if changed {
        cache::save(root, &new_cache, &interner);
    }

    // Only rebuilt when something actually changed -- a cold full (re)index touches every call
    // once (like a `cargo build` touching every source file once), but a warm, unchanged repo
    // reuses the file written last time entirely, at zero cost beyond reading its small header.
    let revindex = if changed {
        RevIndex::build(root, || {
            new_cache.iter().flat_map(|(path, cached)| {
                let base = file_bases[path];
                cached.calls.iter().map(move |call| (call.name, base + call.caller_index, call.qualifier))
            })
        })
    } else {
        RevIndex::load(root)
    };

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
        files: new_cache,
        revindex,
        interner,
    }
}
