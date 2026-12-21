// Anchor-finding for Rattle's two surface syntaxes (`.rt`/`.rs`: Rust-like; `.antt`: AnTT), and
// a qualifier-aware call scanner used to disambiguate same-named symbols across crates.

use std::sync::Mutex;

use crate::intern::Interner;

#[derive(Clone)]
pub struct RawAnchor {
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub signature: String,
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// AnTT's own rule (antt/docs/surface-syntax.md): a name is any run of non-space characters
/// other than these, so `append-nil`, `is_valid-returns` and `ℕ?` are each one name.
fn is_antt_name_char(c: char) -> bool {
    !c.is_whitespace() && !matches!(c, '(' | ')' | '{' | '}' | '⦃' | '⦄' | '.' | ';' | ',' | '@' | '"' | '«' | '»')
}

fn antt_name_at(text: &str) -> Option<&str> {
    let end = text.find(|c: char| !is_antt_name_char(c)).unwrap_or(text.len());
    match text.get(..end) {
        Some(name) if !name.is_empty() => Some(name),
        _ => None,
    }
}

/// What a Rust-like line says past any modifiers: `fn NAME` for `pub(crate) const unsafe fn NAME`.
fn past_modifiers(trimmed: &str) -> Option<&str> {
    let mut rest = trimmed;
    if let Some(after) = rest.strip_prefix("pub(") {
        let close = after.find(')')?;
        rest = after.get(close + 1..)?.trim_start();
    }
    loop {
        let mut stripped = false;
        for modifier in ["pub ", "const ", "unsafe ", "async ", "ghost ", "extern \"C\" ", "extern \"Rust\" "] {
            if let Some(after) = rest.strip_prefix(modifier) {
                // `const` is a modifier only before a function; otherwise it is the item itself.
                let next = after.trim_start();
                if modifier == "const " && !["fn ", "unsafe ", "extern "].iter().any(|k| next.starts_with(k)) {
                    break;
                }
                rest = after.trim_start();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    Some(rest)
}

/// The name after `keyword` (`fn `, `struct `, ...) at the start of `rest`.
fn name_after_keyword(rest: &str, keyword: &str) -> Option<String> {
    let name = rest.strip_prefix(keyword)?.trim_start();
    let bytes = name.as_bytes();
    let mut end = 0;
    while end < bytes.len() && is_ident_char(bytes[end]) {
        end += 1;
    }
    match name.get(..end) {
        Some(n) if end > 0 => Some(n.to_string()),
        _ => None,
    }
}

/// The name and kind a `.antt` line defines: `[abbrev|unfoldable|axiom] pub NAME`. `pub from`,
/// `pub mod`, `pub use`, `pub open` and `pub import` bring names in rather than define one.
fn antt_definition(trimmed: &str) -> Option<(&str, &'static str)> {
    let mut rest = trimmed;
    let mut abbrev = false;
    loop {
        if let Some(after) = rest.strip_prefix("abbrev ") {
            abbrev = true;
            rest = after.trim_start();
        } else if let Some(after) = rest.strip_prefix("unfoldable ") {
            rest = after.trim_start();
        } else if let Some(after) = rest.strip_prefix("axiom ") {
            rest = after.trim_start();
        } else {
            break;
        }
    }
    let rest = rest.strip_prefix("pub ")?.trim_start();
    let word = antt_name_at(rest)?;
    if matches!(word, "from" | "mod" | "use" | "open" | "import") {
        return None;
    }
    let kind = match word {
        "ruleset" => "ruleset",
        "record" => "record",
        "data" => "data",
        _ => return Some((word, if abbrev { "spec" } else { "lemma" })),
    };
    let name = antt_name_at(rest.get(word.len()..)?.trim_start())?;
    Some((name, kind))
}

fn signature_at(lines: &[&str], line_idx: usize) -> String {
    let end = (line_idx + 3).min(lines.len());
    lines[line_idx..end].join(" ")
}

/// Finds `fn`, and top-level type and constant, anchors in a `.rt`/`.rs` file, tagged with any `#[attr]` written
/// directly above.
pub fn find_rt_anchors(text: &str) -> Vec<RawAnchor> {
    let lines: Vec<&str> = text.lines().collect();
    let mut anchors = Vec::new();
    let mut pending_attrs: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("#[") {
            if let Some(end) = trimmed.find(']') {
                pending_attrs.push(trimmed[2..end].to_string());
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        // Types only at top level: one declared inside a body would cut that function's calls short.
        let top_level = trimmed.len() == line.len();
        let found = past_modifiers(trimmed).and_then(|rest| {
            if let Some(name) = name_after_keyword(rest, "fn ") {
                return Some((name, "fn"));
            }
            if !top_level {
                return None;
            }
            name_after_keyword(rest, "struct ")
                .map(|n| (n, "struct"))
                .or_else(|| name_after_keyword(rest, "enum ").map(|n| (n, "enum")))
                .or_else(|| name_after_keyword(rest, "trait ").map(|n| (n, "trait")))
                .or_else(|| name_after_keyword(rest, "type ").map(|n| (n, "type")))
                .or_else(|| name_after_keyword(rest, "const ").map(|n| (n, "const")))
                .or_else(|| name_after_keyword(rest, "static mut ").map(|n| (n, "static")))
                .or_else(|| name_after_keyword(rest, "static ").map(|n| (n, "static")))
                .filter(|(name, _)| name != "_")
        });
        if let Some((name, keyword)) = found {
            let kind = if pending_attrs.is_empty() {
                keyword.to_string()
            } else {
                format!("{}[{}]", keyword, pending_attrs.join(","))
            };
            anchors.push(RawAnchor {
                name,
                kind,
                line: (i + 1) as u32,
                signature: signature_at(&lines, i),
            });
            pending_attrs = Vec::new();
        } else {
            pending_attrs = Vec::new();
        }
    }
    anchors
}

/// Finds the public definitions of a `.antt` file (see `antt_definition`).
pub fn find_antt_anchors(text: &str) -> Vec<RawAnchor> {
    let lines: Vec<&str> = text.lines().collect();
    let mut anchors = Vec::new();
    // Indent of the enclosing `record` line: `pub NAME : T` indented under it is a field.
    let mut record_indent: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        if let Some(outer) = record_indent {
            if indent > outer {
                continue;
            }
            record_indent = None;
        }
        if trimmed.strip_prefix("pub ").unwrap_or(trimmed).starts_with("record ") {
            record_indent = Some(indent);
        }
        if let Some((name, kind)) = antt_definition(trimmed) {
            anchors.push(RawAnchor {
                name: name.to_string(),
                kind: kind.to_string(),
                line: (i + 1) as u32,
                signature: signature_at(&lines, i),
            });
        }
    }
    anchors
}

/// The crate directory for a file: everything before its `src/`, `specs/`, `proofs/` or
/// `lemmas/` component, e.g. `messages/pain/pain.001` for `messages/pain/pain.001/src/lib.rt`.
/// Falls back to the file's own parent directory if none of those markers appear.
pub fn crate_of(relative_path: &str) -> &str {
    for marker in ["/src/", "/specs/", "/proofs/", "/lemmas/"] {
        if let Some(idx) = relative_path.find(marker) {
            return &relative_path[..idx];
        }
    }
    match relative_path.rfind('/') {
        Some(idx) => &relative_path[..idx],
        None => "",
    }
}

/// The last path component of a crate directory, used to match a call's qualifier (e.g. `bic`
/// in `bic::is_valid`, or `date` in `Rattle.date.specs.valid`) against the crate it names.
pub fn crate_leaf(crate_dir: &str) -> &str {
    match crate_dir.rfind('/') {
        Some(idx) => &crate_dir[idx + 1..],
        None => crate_dir,
    }
}

/// A call found in one file, already attributed to its caller (by index into that file's own
/// anchors list) at parse time -- computed once, cached, and never recomputed by re-reading the
/// file unless the file itself changes. Resolving it to an actual callee symbol still happens
/// fresh on every query (the index it resolves against can change even when this file doesn't),
/// but that's a cheap hashmap lookup, not a re-read-and-rescan of the file.
///
/// `name`/`qualifier` are ids into a shared `Interner`, not owned Strings: a large codebase's
/// calls are enormously repetitive (`new`, `fmt`, `check`, ...), and storing a fresh heap
/// allocation per occurrence -- potentially tens of millions of them -- rather than a 4-byte id
/// referencing one shared copy, was the dominant memory cost at that scale.
#[derive(Clone, Copy)]
pub struct RawCall {
    pub caller_index: u32,
    pub name: u32,
    pub qualifier: Option<u32>,
}

/// The end of the quoted literal that starts at `at`, if one does: a string, or a character such
/// as `'"'` (a lone `'` is a lifetime or part of an AnTT name).
fn literal_end(bytes: &[u8], at: usize) -> Option<usize> {
    let n = bytes.len();
    if bytes[at] == b'\'' {
        if at + 2 < n && bytes[at + 1] != b'\\' && bytes[at + 2] == b'\'' {
            return Some(at + 3);
        }
        if at + 3 < n && bytes[at + 1] == b'\\' && bytes[at + 3] == b'\'' {
            return Some(at + 4);
        }
        return None;
    }
    if bytes[at] != b'"' {
        return None;
    }
    // A raw string (`r"..."`, `r#"..."#`) has no escapes and ends at a quote with as many `#`.
    let mut hashes = 0;
    while hashes < at && bytes[at - 1 - hashes] == b'#' {
        hashes += 1;
    }
    let raw = at > hashes && bytes[at - 1 - hashes] == b'r';
    let mut i = at + 1;
    while i < n {
        if !raw && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            let mut closing = 0;
            while raw && closing < hashes && i + 1 + closing < n && bytes[i + 1 + closing] == b'#' {
                closing += 1;
            }
            if !raw || closing == hashes {
                return Some(i + 1 + closing);
            }
        }
        i += 1;
    }
    Some(n)
}

/// `text` without its comments, line for line: a name mentioned in a comment is not a call to it.
pub fn without_comments(text: &str, antt: bool) -> String {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let (open, close): (&[u8], &[u8]) = if antt { (b"{-", b"-}") } else { (b"/*", b"*/") };
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut depth = 0;
    let mut i = 0;
    while i < n {
        if bytes[i..].starts_with(open) {
            depth += 1;
            i += 2;
        } else if depth > 0 {
            if bytes[i..].starts_with(close) {
                depth -= 1;
                i += 2;
                out.push(b' ');
            } else {
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
        } else if (!antt && bytes[i..].starts_with(b"//"))
            || (antt
                && bytes[i..].starts_with(b"--")
                && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'(' | b')' | b'{' | b'}' | b'.' | b';' | b',' | b'@')))
        {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
        } else if let Some(end) = literal_end(bytes, i) {
            let end = end.min(n);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    match String::from_utf8(out) {
        Ok(stripped) => stripped,
        Err(_) => text.to_string(),
    }
}

/// For each anchor in `anchors` (already in line order), scans the text between its line and the
/// next anchor's line (or end of file) for calls, skipping references to the anchor's own name
/// (no self-recursion edges). Interns each call's name/qualifier into the shared `interner`
/// (locked briefly per call -- cheap relative to the scanning itself, and most calls reference an
/// already-interned common name rather than growing the table).
pub fn find_calls_per_anchor(text: &str, anchors: &[RawAnchor], antt: bool, interner: &Mutex<Interner>) -> Vec<RawCall> {
    let code = without_comments(text, antt);
    let lines: Vec<&str> = code.lines().collect();
    let mut out = Vec::new();
    for (pos, anchor) in anchors.iter().enumerate() {
        let start = (anchor.line - 1) as usize;
        let end = anchors
            .get(pos + 1)
            .map(|next| (next.line - 1) as usize)
            .unwrap_or(lines.len());
        if start >= end || end > lines.len() {
            continue;
        }
        let body = lines[start..end].join("\n");
        // One entry per distinct reference: queries dedup callers and callees anyway, so
        // repeats within one definition only cost memory and disk.
        let mut refs: Vec<(u32, Option<u32>)> = Vec::new();
        for call in find_calls(&body, antt) {
            if call.name == anchor.name {
                continue;
            }
            let (name_id, qualifier_id) = {
                let mut guard = interner.lock().unwrap();
                let name_id = guard.intern(&call.name);
                let qualifier_id = call.qualifier.as_deref().map(|q| guard.intern(q));
                (name_id, qualifier_id)
            };
            refs.push((name_id, qualifier_id));
        }
        refs.sort_unstable();
        refs.dedup();
        for (name, qualifier) in refs {
            out.push(RawCall {
                caller_index: pos as u32,
                name,
                qualifier,
            });
        }
    }
    out
}

pub struct CallRef {
    pub name: String,
    /// `Some(qualifier)` for `qualifier::name` or `Rattle.qualifier.specs.name` /
    /// `Rattle.qualifier.types.name` style fully-qualified references.
    pub qualifier: Option<String>,
}

/// Scans `body` for identifier occurrences, each with its qualifier if one precedes it.
pub fn find_calls(body: &str, antt: bool) -> Vec<CallRef> {
    let bytes = body.as_bytes();
    // In `.antt`, every byte of a name character counts, including each byte of a multi-byte one.
    let mut antt_mask: Vec<bool> = Vec::new();
    if antt {
        antt_mask = vec![false; bytes.len()];
        for (at, c) in body.char_indices() {
            if is_antt_name_char(c) {
                for k in at..at + c.len_utf8() {
                    antt_mask[k] = true;
                }
            }
        }
    }
    let part = |k: usize| if antt { antt_mask[k] } else { is_ident_char(bytes[k]) };
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if part(i) {
            let start = i;
            while i < bytes.len() && part(i) {
                i += 1;
            }
            // Both ends are ident-char-run boundaries (ASCII), so this is always valid UTF-8,
            // but `.get` (not indexing) keeps that a guarantee rather than an assumption: the
            // source has plenty of multi-byte characters (ℕ, ≡, λ, 𝓁, ...) elsewhere in the file.
            let name = match body.get(start..i) {
                Some(s) => s,
                None => continue,
            };

            // Walk backward over a `.`- or `::`-joined identifier chain immediately preceding
            // this token, collecting its segments closest-to-farthest, then reverse them. Byte
            // comparisons only (never a `&str` slice) while probing, since `j`/`k` aren't known
            // to be char boundaries until an ASCII `:` or `.` confirms one side of them.
            let mut j = start;
            let mut segments: Vec<&str> = Vec::new();
            loop {
                if j >= 2 && bytes[j - 2] == b':' && bytes[j - 1] == b':' {
                    let mut k = j - 2;
                    while k > 0 && part(k - 1) {
                        k -= 1;
                    }
                    if k < j - 2 {
                        match body.get(k..j - 2) {
                            Some(seg) => {
                                segments.push(seg);
                                j = k;
                                continue;
                            }
                            None => break,
                        }
                    }
                    break;
                }
                if j >= 1 && bytes[j - 1] == b'.' {
                    let mut k = j - 1;
                    while k > 0 && part(k - 1) {
                        k -= 1;
                    }
                    if k < j - 1 {
                        match body.get(k..j - 1) {
                            Some(seg) => {
                                segments.push(seg);
                                j = k;
                                continue;
                            }
                            None => break,
                        }
                    }
                    break;
                }
                break;
            }
            segments.reverse();

            let qualifier = if segments.first() == Some(&"Rattle") && segments.len() >= 2 {
                Some(segments[1].to_string())
            } else if segments.len() == 1 {
                Some(segments[0].to_string())
            } else {
                None
            };

            // Punctuation such as `:`, `=` or `→` is a name to AnTT, but never one to look up.
            if !name.bytes().any(|b| b.is_ascii_alphanumeric()) {
                continue;
            }

            out.push(CallRef {
                name: name.to_string(),
                qualifier,
            });
        } else {
            i += 1;
        }
    }
    out
}
