// The in-memory symbol graph: discovery, cached/incremental parsing (parallel across threads),
// and scope-aware call-edge resolution.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::UNIX_EPOCH;

use crate::cache::{self, CachedFile, FileStamp};
use crate::parse::{crate_leaf, crate_of, find_antt_anchors, find_calls, find_rt_anchors, RawAnchor};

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

fn parse_file(path: &Path) -> Vec<RawAnchor> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    if path.extension().and_then(|e| e.to_str()) == Some("antt") {
        find_antt_anchors(&text)
    } else {
        find_rt_anchors(&text)
    }
}

fn worker_count(work: usize) -> usize {
    let available = thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    available.max(1).min(work.max(1))
}

/// Parses `files` (a slice of indices into `discovered`) across several threads.
fn parse_in_parallel(discovered: &[Discovered], to_parse: &[usize]) -> Vec<(usize, Vec<RawAnchor>)> {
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
                    .map(|&idx| (idx, parse_file(&discovered[idx].absolute)))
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

fn resolve_callees(
    by_name: &HashMap<String, Vec<usize>>,
    symbols: &[Symbol],
    caller_idx: usize,
    name: &str,
    qualifier: &Option<String>,
) -> Vec<usize> {
    let candidates = match by_name.get(name) {
        Some(v) => v,
        None => return Vec::new(),
    };
    let candidates: Vec<usize> = candidates.iter().copied().filter(|&c| c != caller_idx).collect();
    if candidates.is_empty() {
        return candidates;
    }
    if let Some(q) = qualifier {
        let ql = q.to_lowercase();
        let matched: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&c| crate_leaf(&symbols[c].crate_name).to_lowercase() == ql)
            .collect();
        if !matched.is_empty() {
            return matched;
        }
    }
    let caller_crate = &symbols[caller_idx].crate_name;
    let same_crate: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&c| &symbols[c].crate_name == caller_crate)
        .collect();
    if !same_crate.is_empty() {
        return same_crate;
    }
    candidates
}

fn build_edges(symbols: &[Symbol], by_name: &HashMap<String, Vec<usize>>, root: &Path) -> (HashMap<usize, Vec<usize>>, HashMap<usize, Vec<usize>>) {
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        by_file.entry(sym.file.as_str()).or_insert_with(Vec::new).push(idx);
    }

    // One unit of work per file: read its text once, sort its symbols by line, compute edges.
    let files: Vec<(&str, Vec<usize>)> = by_file
        .into_iter()
        .map(|(file, mut idxs)| {
            idxs.sort_by_key(|&i| symbols[i].line);
            (file, idxs)
        })
        .collect();

    let workers = worker_count(files.len());
    let chunk_size = (files.len() + workers - 1) / workers.max(1);

    let edge_lists: Vec<Vec<(usize, usize)>> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in files.chunks(chunk_size.max(1)) {
            handles.push(scope.spawn(move || {
                let mut local_edges: Vec<(usize, usize)> = Vec::new();
                for entry in chunk {
                    let file: &str = entry.0;
                    let idxs: &Vec<usize> = &entry.1;
                    let text = match fs::read_to_string(root.join(file)) {
                        Ok(t) => t,
                        Err(_) => continue,
                    };
                    let lines: Vec<&str> = text.lines().collect();
                    for (pos, &idx) in idxs.iter().enumerate() {
                        let start = (symbols[idx].line - 1) as usize;
                        let end = idxs
                            .get(pos + 1)
                            .map(|&next| (symbols[next].line - 1) as usize)
                            .unwrap_or(lines.len());
                        if start >= end || end > lines.len() {
                            continue;
                        }
                        let body = lines[start..end].join("\n");
                        let mut seen: Vec<usize> = Vec::new();
                        for call in find_calls(&body) {
                            if call.name == symbols[idx].name {
                                continue;
                            }
                            for callee in resolve_callees(by_name, symbols, idx, &call.name, &call.qualifier) {
                                if !seen.contains(&callee) {
                                    seen.push(callee);
                                }
                            }
                        }
                        for callee in seen {
                            local_edges.push((idx, callee));
                        }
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
    (callers_of, callees_of)
}

/// Builds the graph for `root`, reusing `.rattlegraph/cache.bin` for any file whose mtime and
/// size haven't changed, re-parsing only what has (in parallel), and writing the cache back.
/// Cheap enough to call before every query, so the index is always fresh with no file watcher.
pub fn build_graph_cached(root: &Path) -> Graph {
    let mut discovered = Vec::new();
    discover(root, root, &mut discovered);

    let old_cache = cache::load(root);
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
    let mut fresh_by_idx: HashMap<usize, Vec<RawAnchor>> = freshly_parsed.into_iter().collect();

    let mut new_cache: cache::Cache = HashMap::with_capacity(discovered.len());
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut changed = false;

    for (idx, file) in discovered.iter().enumerate() {
        let anchors = if let Some(anchors) = fresh_by_idx.remove(&idx) {
            changed = true;
            anchors
        } else {
            old_cache.get(&file.relative).unwrap().anchors.clone()
        };
        let crate_name = crate_of(&file.relative).to_string();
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
        new_cache.insert(
            file.relative.clone(),
            CachedFile {
                stamp: FileStamp {
                    secs: file.stamp.secs,
                    nanos: file.stamp.nanos,
                    size: file.stamp.size,
                },
                anchors,
            },
        );
    }

    if new_cache.len() != old_cache.len() {
        changed = true;
    }
    if changed {
        cache::save(root, &new_cache);
    }

    let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(symbols.len());
    for (idx, sym) in symbols.iter().enumerate() {
        by_name.entry(sym.name.clone()).or_insert_with(Vec::new).push(idx);
    }

    let (callers_of, callees_of) = build_edges(&symbols, &by_name, root);

    Graph {
        symbols,
        by_name,
        callers_of,
        callees_of,
    }
}
