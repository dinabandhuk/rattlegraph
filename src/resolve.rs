// Which symbols a reference can mean. A match is "sure" when scoping picks out one definition
// (the path that names it, the same file, an import, or the only one in the crate), and "maybe"
// when only the name fits. There is no type checking, so a method call is never sure unless it is
// on `self`.

use std::collections::HashMap;

use crate::graph::Symbol;
use crate::parse::crate_leaf;

// Past this many candidates a "maybe" says nothing.
const MAYBE_CAP: usize = 40;

#[derive(Default)]
pub struct Edges {
    pub sure: Vec<usize>,
    pub maybe: Vec<usize>,
}

impl Edges {
    /// Sorts both lists, and drops from "maybe" what is already sure.
    pub fn tidy(&mut self) {
        self.sure.sort_unstable();
        self.sure.dedup();
        self.maybe.sort_unstable();
        self.maybe.dedup();
        let sure = &self.sure;
        self.maybe.retain(|c| sure.binary_search(c).is_err());
    }
}

fn is_antt(sym: &Symbol) -> bool {
    sym.file.ends_with(".antt")
}

fn same_name(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes().zip(b.bytes()).all(|(x, y)| x.eq_ignore_ascii_case(&y) || (x == b'-' && y == b'_') || (x == b'_' && y == b'-'))
}

/// The path a symbol is named by: its crate, then its modules (`a/src/x/y.rt` is `a, x, y`).
pub fn module_path(sym: &Symbol) -> Vec<&str> {
    let mut out = vec![crate_leaf(&sym.crate_name)];
    let inside = sym.file.get(sym.crate_name.len()..).unwrap_or("").trim_start_matches('/');
    let mut parts = inside.split('/');
    if matches!(parts.next(), Some("src" | "specs" | "lemmas" | "proofs")) {
        for part in parts {
            let stem = part.split('.').next().unwrap_or(part);
            if !matches!(stem, "lib" | "Lib" | "main" | "mod") {
                out.push(stem);
            }
        }
    }
    out
}

fn normal(name: &str) -> String {
    name.bytes().map(|c| if c == b'-' { '_' } else { c.to_ascii_lowercase() as char }).collect()
}

fn ends_with(path: &[&str], tail: &[&str]) -> bool {
    path.len() >= tail.len()
        && path.iter().rev().zip(tail.iter().rev()).all(|(a, b)| same_name(a, b))
}

fn shared_prefix(a: &str, b: &str) -> usize {
    a.split('/').zip(b.split('/')).take_while(|(x, y)| x == y).count()
}

/// The segments of a path that name crates, modules or types, and whether it starts in this crate.
fn segments(path: &str) -> (Vec<&str>, bool, bool) {
    let mut local = false;
    // Spec paths are written from `Rattle.` (see `scan::spec_path`); elsewhere `types` is just a
    // module's name.
    let spec = path == "Rattle" || path.starts_with("Rattle.");
    let mut out = Vec::new();
    for part in path.split(|c| c == ':' || c == '.') {
        match part {
            "" => {}
            "crate" | "self" | "super" => local = true,
            "Rattle" => {}
            "specs" | "types" if spec => {}
            _ => out.push(part),
        }
    }
    (out, local, spec)
}

// Method names the standard library uses widely: one of ours with such a name may well not be the
// one a receiver of unknown type means.
const COMMON_METHODS: [&str; 40] = [
    "len", "is_empty", "new", "get", "get_mut", "push", "pop", "insert", "remove", "iter", "iter_mut",
    "into_iter", "next", "map", "clone", "eq", "cmp", "fmt", "from", "into", "contains", "extend",
    "first", "last", "find", "take", "replace", "clear", "sort", "split", "join", "as_ref", "as_str",
    "unwrap", "count", "any", "all", "filter", "min", "max",
];

/// The symbols of one name, grouped once by the ways a reference can pick among them, so that
/// resolving each of many call sites doesn't rescan them all.
pub struct Candidates<'a> {
    symbols: &'a [Symbol],
    methods: Vec<usize>,
    /// Free functions and other items, `.rt`/`.rs` then `.antt`: what a bare name can mean.
    bare: [Vec<usize>; 2],
    bare_by_file: HashMap<&'a str, Vec<usize>>,
    bare_by_crate: [HashMap<&'a str, Vec<usize>>; 2],
    /// Last module segment or `impl` type -> symbols, for paths.
    by_tail: HashMap<String, Vec<usize>>,
    /// Every segment of a symbol's module path -> symbols, for re-exports.
    by_segment: HashMap<String, Vec<usize>>,
    all: Vec<usize>,
}

impl<'a> Candidates<'a> {
    pub fn new(symbols: &'a [Symbol], by_name: &HashMap<String, Vec<usize>>, name: &str) -> Candidates<'a> {
        let mut out = Candidates {
            symbols,
            methods: Vec::new(),
            bare: [Vec::new(), Vec::new()],
            bare_by_file: HashMap::new(),
            bare_by_crate: [HashMap::new(), HashMap::new()],
            by_tail: HashMap::new(),
            by_segment: HashMap::new(),
            all: by_name.get(name).cloned().unwrap_or_default(),
        };
        for &c in &out.all {
            let sym = &symbols[c];
            let language = usize::from(is_antt(sym));
            if sym.has_self {
                out.methods.push(c);
            } else if sym.owner.is_empty() {
                out.bare[language].push(c);
                out.bare_by_file.entry(sym.file.as_str()).or_insert_with(Vec::new).push(c);
                out.bare_by_crate[language].entry(sym.crate_name.as_str()).or_insert_with(Vec::new).push(c);
            }
            let path = module_path(sym);
            if let Some(last) = path.last() {
                out.by_tail.entry(normal(last)).or_insert_with(Vec::new).push(c);
            }
            if !sym.owner.is_empty() {
                out.by_tail.entry(normal(&sym.owner)).or_insert_with(Vec::new).push(c);
            }
            for segment in path {
                out.by_segment.entry(normal(segment)).or_insert_with(Vec::new).push(c);
            }
        }
        out
    }

    /// Sure if `found` narrows to one, preferring the closest to the caller in the tree.
    fn settle(&self, caller: &Symbol, found: Vec<usize>) -> Edges {
        let distance = |c: usize| shared_prefix(&self.symbols[c].file, &caller.file);
        let closest = found.iter().map(|&c| distance(c)).max().unwrap_or(0);
        let near: Vec<usize> = found.into_iter().filter(|&c| distance(c) == closest).collect();
        if near.len() == 1 {
            Edges { sure: near, maybe: Vec::new() }
        } else {
            maybe(near.into_iter())
        }
    }

    fn method(&self, caller: &Symbol, name: &str, on_self: bool) -> Edges {
        if on_self {
            let own: Vec<usize> = self
                .methods
                .iter()
                .copied()
                .filter(|&c| self.symbols[c].owner == caller.owner && self.symbols[c].crate_name == caller.crate_name)
                .collect();
            if !own.is_empty() {
                return self.settle(caller, own);
            }
        }
        match self.methods.as_slice() {
            &[only] if self.symbols[only].crate_name == caller.crate_name && !COMMON_METHODS.contains(&name) => {
                Edges { sure: vec![only], maybe: Vec::new() }
            }
            _ => maybe(self.methods.iter().copied()),
        }
    }

    fn path(&self, caller: &Symbol, path: &str) -> Edges {
        let (tail, local, spec) = segments(path);
        let from_antt = is_antt(caller);
        // Code reaches a proof only through a spec path, and a proof reaches code only through
        // `Rattle.`.
        let allowed = |c: &usize| {
            let sym = &self.symbols[*c];
            let language = if from_antt { is_antt(sym) || spec } else { is_antt(sym) == spec };
            language && (!local || sym.crate_name == caller.crate_name)
        };
        let Some(last) = tail.last() else {
            let found = self.all.iter().copied().filter(|c| allowed(c) && self.symbols[*c].crate_name == caller.crate_name);
            return self.settle(caller, found.collect());
        };
        let exact: Vec<usize> = self
            .by_tail
            .get(&normal(last))
            .into_iter()
            .flatten()
            .copied()
            .filter(allowed)
            .filter(|&c| {
                let sym = &self.symbols[c];
                sym.owner == *last || ends_with(&module_path(sym), &tail)
            })
            .collect();
        if !exact.is_empty() {
            return self.settle(caller, exact);
        }
        // Re-exported (`pub use`): defined somewhere beneath the module the path names.
        let beneath: Vec<usize> = self
            .by_segment
            .get(&normal(last))
            .into_iter()
            .flatten()
            .copied()
            .filter(allowed)
            .filter(|&c| {
                let path = module_path(&self.symbols[c]);
                (tail.len()..path.len()).any(|end| path.get(..end).is_some_and(|p| ends_with(p, &tail)))
            })
            .collect();
        if !beneath.is_empty() {
            return self.settle(caller, beneath);
        }
        // A crate may go by another name than its directory's, so only the standard library is
        // certainly outside the repo.
        if !from_antt && tail.first().is_some_and(|head| matches!(*head, "std" | "core" | "alloc")) {
            Edges::default()
        } else {
            maybe(self.all.iter().copied().filter(allowed))
        }
    }

    fn bare_name(&self, caller: &Symbol, globs: Option<&str>) -> Edges {
        let language = usize::from(is_antt(caller));
        if let Some(here) = self.bare_by_file.get(caller.file.as_str()) {
            return Edges { sure: here.clone(), maybe: Vec::new() };
        }
        if let Some(globs) = globs {
            let mut globbed = Vec::new();
            for glob in globs.split(',') {
                let (tail, local, _) = segments(glob);
                let Some(last) = tail.last() else { continue };
                globbed.extend(self.by_tail.get(&normal(last)).into_iter().flatten().copied().filter(|&c| {
                    let sym = &self.symbols[c];
                    is_antt(sym) == is_antt(caller)
                        && !sym.has_self
                        && sym.owner.is_empty()
                        && (!local || sym.crate_name == caller.crate_name)
                        && ends_with(&module_path(sym), &tail)
                }));
            }
            globbed.sort_unstable();
            globbed.dedup();
            if !globbed.is_empty() {
                return self.settle(caller, globbed);
            }
        }
        match self.bare_by_crate[language].get(caller.crate_name.as_str()).map(|v| v.as_slice()) {
            Some(&[only]) => Edges { sure: vec![only], maybe: Vec::new() },
            Some(near) => maybe(near.iter().copied()),
            None => maybe(self.bare[language].iter().copied()),
        }
    }

    /// What one reference from `caller` can mean. The caller itself may be among the answers.
    pub fn resolve(&self, caller: &Symbol, name: &str, qualifier: Option<&str>, method: bool) -> Edges {
        if method {
            return self.method(caller, name, qualifier == Some("Self"));
        }
        match qualifier {
            Some(path) if !path.starts_with('*') => self.path(caller, path),
            _ => self.bare_name(caller, qualifier.and_then(|q| q.strip_prefix('*'))),
        }
    }
}

fn maybe(found: impl Iterator<Item = usize>) -> Edges {
    let found: Vec<usize> = found.take(MAYBE_CAP + 1).collect();
    if found.len() > MAYBE_CAP {
        Edges::default()
    } else {
        Edges { sure: Vec::new(), maybe: found }
    }
}
