// A tiny string interner. Calls in a large codebase are enormously repetitive (`new`, `fmt`,
// `check`, ... each called millions of times); storing a fresh heap-allocated String per
// occurrence, rather than a small integer id referencing one shared copy, is the actual
// dominant memory cost once a repo has tens of millions of call references.

use std::collections::HashMap;

pub struct Interner {
    map: HashMap<String, u32>,
    strings: Vec<String>,
}

impl Interner {
    pub fn new() -> Interner {
        Interner { map: HashMap::new(), strings: Vec::new() }
    }

    /// Rebuilds an interner from an ordered string table (e.g. loaded from the cache file) --
    /// ids are just positions in `strings`, so this must be called with the table in id order.
    pub fn from_strings(strings: Vec<String>) -> Interner {
        let mut map = HashMap::with_capacity(strings.len());
        for (id, s) in strings.iter().enumerate() {
            map.insert(s.clone(), id as u32);
        }
        Interner { map, strings }
    }

    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_string());
        self.map.insert(s.to_string(), id);
        id
    }

    pub fn resolve(&self, id: u32) -> &str {
        &self.strings[id as usize]
    }

    /// Reverse lookup: the id a string was interned as, if it was interned at all.
    pub fn lookup(&self, s: &str) -> Option<u32> {
        self.map.get(s).copied()
    }

    pub fn strings(&self) -> &[String] {
        &self.strings
    }
}
