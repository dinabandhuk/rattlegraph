// What one definition's body refers to: identifiers that could name another symbol, each with the
// path that qualifies it. Local variables, fields and module path segments are left out here, at
// parse time, so they never reach the cache.

use std::collections::{HashMap, HashSet};

/// The reference is a method call, `receiver.name(..)`.
pub const METHOD: u8 = 1;

pub struct CallRef {
    pub name: String,
    /// The path naming it (`crate::grow`, `Rattle.date.specs`, `Self`), or, for a bare name that a
    /// glob import might bring in, `*` and the globbed paths separated by `,`.
    pub qualifier: Option<String>,
    pub flags: u8,
}

/// A file's `use` declarations.
#[derive(Default)]
pub struct Imports {
    /// Local name -> (path it comes from, name it has there).
    names: HashMap<String, (String, String)>,
    globs: Vec<String>,
    /// `*` and `globs` joined: the qualifier of a name they might bring in.
    glob_qualifier: Option<String>,
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The identifiers of `text` with their byte ranges.
fn identifiers(text: &str) -> Vec<(usize, usize, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident(bytes[i]) {
                i += 1;
            }
            if let Some(word) = text.get(start..i) {
                out.push((start, i, word));
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Splits a `use` tree on the commas outside its braces.
fn split_tree(tree: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in tree.char_indices() {
        match c {
            '{' => depth = depth.saturating_add(1),
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(tree.get(start..i).unwrap_or(""));
                start = i.saturating_add(1);
            }
            _ => {}
        }
    }
    out.push(tree.get(start..).unwrap_or(""));
    out
}

fn join(prefix: &str, rest: &str) -> String {
    if prefix.is_empty() {
        rest.to_string()
    } else if rest.is_empty() {
        prefix.to_string()
    } else {
        format!("{}::{}", prefix, rest)
    }
}

fn add_tree(imports: &mut Imports, prefix: &str, tree: &str, depth: u32) {
    let tree = tree.trim();
    if tree.is_empty() || depth > 8 {
        return;
    }
    if let Some(open) = tree.find('{') {
        let head = tree.get(..open).unwrap_or("").trim().trim_end_matches("::");
        let inner = tree.get(open.saturating_add(1)..).unwrap_or("").trim_end().trim_end_matches('}');
        let prefix = join(prefix, head);
        for part in split_tree(inner) {
            add_tree(imports, &prefix, part, depth.saturating_add(1));
        }
        return;
    }
    let (path, alias) = match tree.find(" as ") {
        Some(at) => (tree.get(..at).unwrap_or("").trim(), Some(tree.get(at.saturating_add(4)..).unwrap_or("").trim())),
        None => (tree, None),
    };
    let full = join(prefix, path);
    let (parent, last) = match full.rfind("::") {
        Some(at) => (full.get(..at).unwrap_or(""), full.get(at.saturating_add(2)..).unwrap_or("")),
        None => ("", full.as_str()),
    };
    if last == "*" {
        imports.globs.push(parent.to_string());
    } else if last != "self" && !parent.is_empty() {
        let local = alias.unwrap_or(last);
        imports.names.insert(local.to_string(), (parent.to_string(), last.to_string()));
    }
}

/// Reads the `use` declarations of comment-free `.rt` code, and returns the code with them blanked
/// (their names are imports, not references), line for line.
pub fn take_imports(code: &str) -> (String, Imports) {
    let mut imports = Imports::default();
    let mut out = String::with_capacity(code.len());
    let mut pending = String::new();
    let mut inside = false;
    for line in code.lines() {
        let trimmed = line.trim_start();
        if !inside {
            let after_pub = match trimmed.strip_prefix("pub") {
                Some(rest) if rest.starts_with('(') => rest.find(')').and_then(|at| rest.get(at.saturating_add(1)..)).unwrap_or(rest),
                Some(rest) => rest,
                None => trimmed,
            };
            if let Some(rest) = after_pub.trim_start().strip_prefix("use ") {
                inside = true;
                pending.clear();
                pending.push_str(rest);
            } else {
                out.push_str(line);
            }
        } else {
            pending.push(' ');
            pending.push_str(trimmed);
        }
        if inside {
            if let Some(end) = pending.find(';') {
                add_tree(&mut imports, "", pending.get(..end).unwrap_or(""), 0);
                inside = false;
            }
        }
        out.push('\n');
    }
    if !imports.globs.is_empty() {
        imports.glob_qualifier = Some(format!("*{}", imports.globs.join(",")));
    }
    (out, imports)
}

/// Reads the `open` and `use` declarations of comment-free `.antt` code (`from M use a, b`,
/// `open M`), and returns the code with them blanked, line for line.
pub fn take_antt_imports(code: &str) -> (String, Imports) {
    let mut imports = Imports::default();
    let mut out = String::with_capacity(code.len());
    // The declaration being collected, if it goes on past its first line.
    let mut pending = String::new();
    for line in code.lines() {
        let mut trimmed = line.trim();
        // `ghost { from M use x };` inside `.rt`-style wrappers, and `pub from`.
        trimmed = trimmed.strip_prefix("pub ").unwrap_or(trimmed).trim_start();
        let starts = trimmed.starts_with("from ") || trimmed.starts_with("open ") || trimmed.starts_with("use ");
        let continues = !pending.is_empty() && line.starts_with(char::is_whitespace);
        if continues {
            pending.push(' ');
            pending.push_str(trimmed);
        } else {
            add_antt(&mut imports, &pending);
            pending.clear();
            if starts {
                pending.push_str(trimmed);
            } else {
                out.push_str(line);
            }
        }
        out.push('\n');
    }
    add_antt(&mut imports, &pending);
    if !imports.globs.is_empty() {
        imports.glob_qualifier = Some(format!("*{}", imports.globs.join(",")));
    }
    (out, imports)
}

fn add_antt(imports: &mut Imports, declaration: &str) {
    let mut words = declaration.split_whitespace();
    let (Some(head), Some(module)) = (words.next(), words.next()) else { return };
    if head == "open" && !declaration.contains(" use ") {
        imports.globs.push(module.to_string());
        return;
    }
    let Some(at) = declaration.find(" use ") else { return };
    for part in declaration.get(at.saturating_add(5)..).unwrap_or("").split([',', '(', ')']) {
        let mut words = part.split_whitespace();
        let Some(original) = words.next() else { continue };
        let local = match (words.next(), words.next()) {
            (Some("as"), Some(alias)) => alias,
            _ => original,
        };
        imports.names.insert(local.to_string(), (module.to_string(), original.to_string()));
    }
}

impl Imports {
    /// What a reference in `.antt` means once imports are applied: its name and qualifier.
    pub fn antt(&self, name: &str, qualifier: Option<String>) -> (String, Option<String>) {
        match qualifier {
            Some(path) => (name.to_string(), Some(spec_path(&path))),
            None => match self.names.get(name) {
                Some((module, original)) => (original.clone(), Some(module.clone())),
                None => (name.to_string(), self.glob_qualifier.clone()),
            },
        }
    }
}

/// Lowercase names in `pattern` that it binds: not paths, types, constructors or field names.
fn bind_pattern<'a>(pattern: &'a str, locals: &mut HashSet<&'a str>) {
    let bytes = pattern.as_bytes();
    for (start, end, word) in identifiers(pattern) {
        let lower = word.bytes().next().is_some_and(|c| c.is_ascii_lowercase() || c == b'_');
        let next = pattern.get(end..).unwrap_or("").trim_start();
        let after_path = start >= 1 && bytes[start - 1] == b'.';
        if lower && !after_path && !next.starts_with('(') && !next.starts_with('{') && !next.starts_with("::") && !next.starts_with(':') {
            locals.insert(word);
        }
    }
}

/// The names a `.rt` definition binds itself: parameters, and `let`, `for`, closure and match-arm
/// patterns. A reference to one of these is to the local, unless it is being called.
fn local_names(body: &str) -> HashSet<&str> {
    let mut locals = HashSet::new();
    let bytes = body.as_bytes();
    // Parameters: `name:` inside the first parentheses of the definition's header.
    let header_end = body.find('{').unwrap_or(body.len());
    let header = body.get(..header_end).unwrap_or(body);
    for (_, end, word) in identifiers(header) {
        let next = header.get(end..).unwrap_or("").trim_start();
        if next.starts_with(':') && !next.starts_with("::") {
            locals.insert(word);
        }
    }
    for (_, end, word) in identifiers(body) {
        let rest = body.get(end..).unwrap_or("");
        if word == "let" {
            let stop = rest.find(|c| c == '=' || c == ';').unwrap_or(0);
            let pattern = rest.get(..stop).unwrap_or("");
            // A type ascription starts at a lone `:`.
            let pattern = match pattern.find(": ") {
                Some(at) if !pattern.contains('{') => pattern.get(..at).unwrap_or(""),
                _ => pattern,
            };
            bind_pattern(pattern, &mut locals);
        } else if word == "for" {
            if let Some(stop) = rest.find(" in ") {
                if stop < 80 {
                    bind_pattern(rest.get(..stop).unwrap_or(""), &mut locals);
                }
            }
        }
    }
    for line in body.lines() {
        if let Some(arrow) = line.find("=>") {
            let arm = line.get(..arrow).unwrap_or("");
            // Only what a constructor or tuple wraps: a bare `name =>` may as well be a constant.
            if let (Some(open), Some(close)) = (arm.find('('), arm.rfind(')')) {
                bind_pattern(arm.get(open.saturating_add(1)..close).unwrap_or(""), &mut locals);
            }
        }
    }
    // Closure parameters: `|a, b|` where an expression starts.
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            let before = body.get(..i).unwrap_or("").trim_end();
            let starts = before.ends_with('(') || before.ends_with(',') || before.ends_with('=') || before.ends_with("move");
            if starts {
                if let Some(length) = body.get(i.saturating_add(1)..).and_then(|r| r.find('|')) {
                    let inner = body.get(i + 1..i + 1 + length).unwrap_or("");
                    for part in inner.split(',') {
                        bind_pattern(part.split(':').next().unwrap_or(""), &mut locals);
                    }
                    i = i.saturating_add(length).saturating_add(1);
                }
            }
        }
        i = i.saturating_add(1);
    }
    locals
}

/// Writes a path that starts `specs.` or `types.` from `Rattle.`, which marks it as one into the
/// specs rather than a module of that name.
pub fn spec_path(chain: &str) -> String {
    match chain.split('.').next() {
        Some("specs" | "types") => format!("Rattle.{}", chain),
        _ => chain.to_string(),
    }
}

/// Heads of a dotted chain that make it a path to a definition rather than field accesses.
fn is_path_head(word: &str) -> bool {
    word == "specs" || word == "types" || word.bytes().next().is_some_and(|c| c.is_ascii_uppercase())
}

/// The references in one definition of a `.rt`/`.rs` file. `owner` is the type of the enclosing
/// `impl`, or empty.
pub fn rt_references(body: &str, imports: &Imports, owner: &str) -> Vec<CallRef> {
    let locals = local_names(body);
    let bytes = body.as_bytes();
    let words = identifiers(body);
    let mut out = Vec::new();
    for (nth, &(start, end, word)) in words.iter().enumerate() {
        if !word.bytes().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let next = body.get(end..).unwrap_or("").trim_start();
        // A module in a path (`turns::all`); a type there (`Plan::new`) is still a use of it.
        let lower = word.bytes().next().is_some_and(|c| c.is_ascii_lowercase());
        if next.starts_with("::") && !next.starts_with("::<") && lower {
            continue;
        }
        // A field, parameter or binder being declared or initialised.
        if next.starts_with(':') && !next.starts_with("::") {
            continue;
        }
        let dotted = start >= 1 && bytes[start - 1] == b'.' && !(start >= 2 && bytes[start - 2] == b'.');
        // Walk back over the `a::b.` chain that leads here.
        let mut first = start;
        let mut at = nth;
        while at > 0 {
            let (s, e, _) = words[at - 1];
            let between = body.get(e..first).unwrap_or("");
            if between != "::" && between != "." {
                break;
            }
            first = s;
            at -= 1;
        }
        let called = next.starts_with('(') || next.starts_with("::<");
        let chain = body.get(first..start).unwrap_or("").trim_end_matches(|c| c == ':' || c == '.');
        let head = words.get(at).map(|w| w.2).unwrap_or("");
        if dotted && !(at < nth && is_path_head(head)) {
            // `receiver.name`: a method call if called, otherwise a field.
            if called {
                let on_self = head == "self" && chain == "self";
                let qualifier = if on_self && !owner.is_empty() { Some("Self".to_string()) } else { None };
                out.push(CallRef { name: word.to_string(), qualifier, flags: METHOD });
            }
            continue;
        }
        if !chain.is_empty() {
            // Expand a leading `Self` or imported name, so the path says where to look.
            let qualifier = if chain == "Self" && !owner.is_empty() {
                owner.to_string()
            } else {
                match imports.names.get(head) {
                    Some((parent, original)) => {
                        let tail = chain.get(head.len()..).unwrap_or("");
                        format!("{}::{}{}", parent, original, tail)
                    }
                    None if dotted => spec_path(chain),
                    None => chain.to_string(),
                }
            };
            out.push(CallRef { name: word.to_string(), qualifier: Some(qualifier), flags: 0 });
            continue;
        }
        if !called && locals.contains(word) {
            continue;
        }
        let (name, qualifier) = match imports.names.get(word) {
            Some((parent, original)) => (original.clone(), Some(parent.clone())),
            None => (word.to_string(), imports.glob_qualifier.clone()),
        };
        out.push(CallRef { name, qualifier, flags: 0 });
    }
    out
}
