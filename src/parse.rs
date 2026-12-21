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

fn fn_name_after(trimmed: &str, prefix: &str) -> Option<String> {
    let rest = trimmed.strip_prefix(prefix)?;
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

fn signature_at(lines: &[&str], line_idx: usize) -> String {
    let end = (line_idx + 3).min(lines.len());
    lines[line_idx..end].join(" ")
}

/// Finds `(pub )?fn NAME(` anchors in a `.rt`/`.rs` file, tagged with any `#[attr]` written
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
        if let Some(name) = fn_name_after(trimmed, "pub fn ").or_else(|| fn_name_after(trimmed, "fn ")) {
            let kind = if pending_attrs.is_empty() {
                "fn".to_string()
            } else {
                format!("fn[{}]", pending_attrs.join(","))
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

/// Finds `abbrev pub NAME`, `pub fn NAME(` and `pub ruleset NAME` anchors in a `.antt` file.
pub fn find_antt_anchors(text: &str) -> Vec<RawAnchor> {
    let lines: Vec<&str> = text.lines().collect();
    let mut anchors = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let found = fn_name_after(trimmed, "abbrev pub ")
            .map(|n| (n, "spec"))
            .or_else(|| fn_name_after(trimmed, "pub fn ").map(|n| (n, "fn")))
            .or_else(|| fn_name_after(trimmed, "pub ruleset ").map(|n| (n, "ruleset")));
        if let Some((name, kind)) = found {
            anchors.push(RawAnchor {
                name,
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

/// For each anchor in `anchors` (already in line order), scans the text between its line and the
/// next anchor's line (or end of file) for calls, skipping references to the anchor's own name
/// (no self-recursion edges). Interns each call's name/qualifier into the shared `interner`
/// (locked briefly per call -- cheap relative to the scanning itself, and most calls reference an
/// already-interned common name rather than growing the table).
pub fn find_calls_per_anchor(text: &str, anchors: &[RawAnchor], interner: &Mutex<Interner>) -> Vec<RawCall> {
    let lines: Vec<&str> = text.lines().collect();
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
        for call in find_calls(&body) {
            if call.name == anchor.name {
                continue;
            }
            let (name_id, qualifier_id) = {
                let mut guard = interner.lock().unwrap();
                let name_id = guard.intern(&call.name);
                let qualifier_id = call.qualifier.as_deref().map(|q| guard.intern(q));
                (name_id, qualifier_id)
            };
            out.push(RawCall {
                caller_index: pos as u32,
                name: name_id,
                qualifier: qualifier_id,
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
pub fn find_calls(body: &str) -> Vec<CallRef> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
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
                    while k > 0 && is_ident_char(bytes[k - 1]) {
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
                    while k > 0 && is_ident_char(bytes[k - 1]) {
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
