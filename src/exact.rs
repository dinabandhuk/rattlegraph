// The compiler's own references, from `.rattlegraph/exact.tsv` (see `scripts/exact.sh`). They hold
// for a function while its file is as it was compiled; scope matching answers for everything else.
// A file is as compiled if it is no newer than the table says, or else if its content still hashes to
// what `.rattlegraph/exact.seen` noted while it was.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use crate::graph::Symbol;
use crate::resolve::{module_path, Edges};

/// A symbol at the other end of a reference, and whether the compiler meant exactly that one.
type Edge = (usize, bool);

#[derive(Default)]
pub struct Exact {
    /// Functions whose references are all known.
    covered: HashSet<usize>,
    /// Functions the table names, so that it can say whether a covered one refers to them.
    mapped: HashSet<usize>,
    callees: HashMap<usize, Vec<Edge>>,
    callers: HashMap<usize, Vec<Edge>>,
}

/// Letters and digits only: a crate in `pain.001/` is `pain001` to the compiler.
fn plain(segment: &str) -> String {
    segment.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// A compiler name such as `a::b::impl-Type-T::f::closure-1::Fn::call` as its module path, the
/// `impl`'s type and the function, here `[a, b]`, `Type` and `f`. A closure counts as the function
/// it is written in.
fn split_name(full: &str) -> Option<(Vec<String>, &str, &str)> {
    let mut parts: Vec<&str> = full.split("::").take_while(|part| !part.starts_with("closure-")).collect();
    let function = parts.pop()?;
    let mut owner = "";
    if let Some(of) = parts.last().and_then(|last| last.strip_prefix("impl-")) {
        let of = of.split_once("-for-").map_or(of, |(_, to)| to);
        owner = of.split('-').next().unwrap_or("");
        parts.pop();
    }
    Some((parts.into_iter().map(plain).collect(), owner, function))
}

/// The `.rt` functions by module path, `impl` type and name, as `split_name` gives them.
struct Names(HashMap<(String, String, String), Vec<usize>>);

impl Names {
    fn new(symbols: &[Symbol]) -> Names {
        let mut out: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
        for (idx, sym) in symbols.iter().enumerate() {
            if sym.kind.starts_with("fn") && sym.file.ends_with(".rt") {
                let path: Vec<String> = module_path(sym).into_iter().map(plain).collect();
                out.entry((path.join("::"), sym.owner.clone(), sym.name.clone())).or_default().push(idx);
            }
        }
        Names(out)
    }

    fn of(&self, full: &str) -> &[usize] {
        let Some((path, owner, function)) = split_name(full) else { return &[] };
        let key = (path.join("::"), owner.to_string(), function.to_string());
        self.0.get(&key).map_or(&[], Vec::as_slice)
    }
}

/// FNV-1a.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |sum, &byte| (sum ^ u64::from(byte)).wrapping_mul(0x100000001b3))
}

/// Each file's hash from when it was last known to be as compiled at a given time.
struct Seen<'a> {
    root: &'a Path,
    noted: HashMap<(String, u64), u64>,
    /// The entries this table still asks about, and whether any is new.
    kept: HashMap<(String, u64), u64>,
    answered: HashMap<(String, u64), bool>,
    grew: bool,
}

impl<'a> Seen<'a> {
    fn load(root: &'a Path) -> Seen<'a> {
        let text = fs::read_to_string(root.join(".rattlegraph").join("exact.seen")).unwrap_or_default();
        let noted = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let file = fields.next()?;
                let time = fields.next()?.parse().ok()?;
                let sum = fields.next()?.parse().ok()?;
                Some(((file.to_string(), time), sum))
            })
            .collect();
        Seen { root, noted, kept: HashMap::new(), answered: HashMap::new(), grew: false }
    }

    /// Whether `file` is as it was compiled at `compiled`. `modified` is its time now.
    fn unchanged(&mut self, file: &str, compiled: u64, modified: Option<u64>) -> bool {
        let key = (file.to_string(), compiled);
        if let Some(&answer) = self.answered.get(&key) {
            return answer;
        }
        let untouched = modified.is_some_and(|source| source <= compiled);
        let noted = self.noted.get(&key).copied();
        let sum = match noted {
            Some(sum) if untouched => Some(sum),
            _ => fs::read(self.root.join(file)).ok().map(|bytes| hash(&bytes)),
        };
        let answer = untouched || (noted.is_some() && noted == sum);
        if let Some(keep) = noted.or(if untouched { sum } else { None }) {
            self.grew |= noted.is_none();
            self.kept.insert(key.clone(), keep);
        }
        self.answered.insert(key, answer);
        answer
    }

    /// Failing to write only means that a later touch of a file can't be told from an edit.
    fn save(&self) {
        if !self.grew {
            return;
        }
        let mut text = String::new();
        for ((file, time), sum) in &self.kept {
            text.push_str(&format!("{file}\t{time}\t{sum}\n"));
        }
        let _ = fs::write(self.root.join(".rattlegraph").join("exact.seen"), text);
    }
}

impl Exact {
    /// Reads `root`'s table, if it has one. `modified` is a source file's time in seconds.
    pub fn load(
        root: &Path,
        symbols: &[Symbol],
        modified: impl Fn(&str) -> Option<u64>,
    ) -> Exact {
        let mut seen = Seen::load(root);
        let mut out = Exact::default();
        let Ok(table) = fs::read_to_string(path(root)) else { return out };
        let names = Names::new(symbols);
        for line in table.lines() {
            let mut fields = line.split('\t');
            let (Some(kind), Some(first), Some(second)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if kind == "has" {
                let Ok(compiled) = second.parse::<u64>() else { continue };
                for &idx in names.of(first) {
                    let Some(sym) = symbols.get(idx) else { continue };
                    out.mapped.insert(idx);
                    if seen.unchanged(&sym.file, compiled, modified(&sym.file)) {
                        out.covered.insert(idx);
                    }
                }
                continue;
            }
            let callers = names.of(first);
            let callees = names.of(second);
            // A name that several definitions answer to doesn't say which is meant.
            let sure = kind == "sure" && callers.len() == 1 && callees.len() == 1;
            for &callee in callees {
                out.mapped.insert(callee);
                for &caller in callers {
                    if caller != callee && out.covered.contains(&caller) {
                        out.callees.entry(caller).or_default().push((callee, sure));
                        out.callers.entry(callee).or_default().push((caller, sure));
                    }
                }
            }
        }
        seen.save();
        out
    }

    pub fn covered_count(&self) -> usize {
        self.covered.len()
    }

    /// Replaces what scope matching says `idx` calls, where the compiler knows better.
    pub fn correct_callees(&self, idx: usize, edges: &mut Edges) {
        if !self.covered.contains(&idx) {
            return;
        }
        edges.sure.retain(|callee| !self.mapped.contains(callee));
        edges.maybe.retain(|callee| !self.mapped.contains(callee));
        add(self.callees.get(&idx), edges);
    }

    /// Replaces what scope matching says calls `idx`, where the compiler knows better.
    pub fn correct_callers(&self, idx: usize, edges: &mut Edges) {
        if !self.mapped.contains(&idx) {
            return;
        }
        edges.sure.retain(|caller| !self.covered.contains(caller));
        edges.maybe.retain(|caller| !self.covered.contains(caller));
        add(self.callers.get(&idx), edges);
    }
}

fn add(found: Option<&Vec<Edge>>, edges: &mut Edges) {
    for &(other, sure) in found.into_iter().flatten() {
        if sure { edges.sure.push(other) } else { edges.maybe.push(other) }
    }
}

pub fn path(root: &Path) -> std::path::PathBuf {
    root.join(".rattlegraph").join("exact.tsv")
}
