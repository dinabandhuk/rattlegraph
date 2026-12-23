// A minimal MCP server over stdio (newline-delimited JSON-RPC), exposing the rattlegraph
// symbol index as tools for a coding agent. No SDK: hand-rolled, since Rattle has no crate
// registry to pull one from.
//
// The index is checked (cheaply -- see graph::is_unchanged) before every tool call and rebuilt
// only when something on disk actually changed, so there's no need for a file watcher: edits
// made between calls are always picked up, without paying a full rebuild when nothing moved.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::graph::{self, Graph, Symbol};
use crate::json::Json;

fn tool_def(name: &str, description: &str, param_name: &str, param_description: &str) -> Json {
    Json::Object(vec![
        ("name".to_string(), Json::str(name)),
        ("description".to_string(), Json::str(description)),
        (
            "inputSchema".to_string(),
            Json::Object(vec![
                ("type".to_string(), Json::str("object")),
                (
                    "properties".to_string(),
                    Json::Object(vec![(
                        param_name.to_string(),
                        Json::Object(vec![
                            ("type".to_string(), Json::str("string")),
                            ("description".to_string(), Json::str(param_description)),
                        ]),
                    )]),
                ),
                (
                    "required".to_string(),
                    Json::Array(vec![Json::str(param_name)]),
                ),
            ]),
        ),
    ])
}

fn tools_list_result() -> Json {
    let explore = tool_def(
        "rattlegraph_explore",
        "Look up a Rattle/.rt or AnTT/.antt symbol by exact name: its definition location(s), crate, source (up to 60 lines) and callers and callees (resolved by scope and imports; uncertain ones are listed separately as \"possibly\"); for a name with more than 3 matches, the others are listed by location only.",
        "name",
        "exact symbol name",
    );
    let search = tool_def(
        "rattlegraph_search",
        "Substring search over symbol names and signatures across the indexed Rattle/AnTT codebase.",
        "query",
        "substring to search for",
    );
    let status = Json::Object(vec![
        ("name".to_string(), Json::str("rattlegraph_status")),
        (
            "description".to_string(),
            Json::str("Report how many symbols, distinct names, and raw call sites are currently indexed."),
        ),
        (
            "inputSchema".to_string(),
            Json::Object(vec![
                ("type".to_string(), Json::str("object")),
                ("properties".to_string(), Json::Object(vec![])),
            ]),
        ),
    ]);
    Json::Object(vec![(
        "tools".to_string(),
        Json::Array(vec![explore, search, status]),
    )])
}

fn text_result(text: String) -> Json {
    Json::Object(vec![(
        "content".to_string(),
        Json::Array(vec![Json::Object(vec![
            ("type".to_string(), Json::str("text")),
            ("text".to_string(), Json::String(text)),
        ])]),
    )])
}

// Only this many matches get source and call edges, each body cut off at this many lines; the
// rest are listed by location, so a common name doesn't bury the answer.
const DETAILED_MATCHES: usize = 3;
const BODY_LINES: usize = 60;

/// The source of symbol `idx`: from its own line up to the next indexed symbol in the same file,
/// minus the trailing blank, comment and attribute lines that introduce that next one.
fn body_of(root: &Path, graph: &Graph, idx: usize) -> String {
    let sym = &graph.symbols[idx];
    let text = match fs::read_to_string(root.join(&*sym.file)) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = (sym.line as usize).saturating_sub(1);
    let mut end = lines.len();
    for other in &graph.symbols {
        if other.file == sym.file && other.line > sym.line {
            end = end.min((other.line as usize).saturating_sub(1));
        }
    }
    while end > start {
        let last = lines.get(end - 1).map(|l| l.trim()).unwrap_or("");
        let introduces_next = last.is_empty()
            || last.starts_with("//")
            || last.starts_with("--")
            || last.starts_with("#[");
        if !introduces_next {
            break;
        }
        end -= 1;
    }
    let shown = end.min(start + BODY_LINES);
    let mut out = String::new();
    for i in start..shown {
        out.push_str(&format!("{:>6}  {}\n", i + 1, lines.get(i).copied().unwrap_or("")));
    }
    if end > shown {
        out.push_str(&format!("        ... {} more lines, through line {}\n", end - shown, end));
    }
    out
}

/// `list` with the symbols nearest to `from` first: those of its file, then of its crate, then by
/// how many directories they share with it. A guess is likelier the nearer it is.
fn nearest_first(graph: &Graph, from: &Symbol, list: &[usize]) -> Vec<usize> {
    let mut ranked: Vec<(bool, bool, Reverse<usize>, usize)> = list
        .iter()
        .map(|&c| {
            let sym = &graph.symbols[c];
            let shared = from.file.split('/').zip(sym.file.split('/')).take_while(|(a, b)| a == b).count();
            (sym.file != from.file, sym.crate_name != from.crate_name, Reverse(shared), c)
        })
        .collect();
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, _, _, c)| c).collect()
}

/// Appends `  label: name ...`, saying how many are left out past the first 20. A located list
/// names each symbol with its place; the others name each name once, with how many symbols of
/// that name it stands for.
fn push_list(out: &mut String, graph: &Graph, label: &str, list: &[usize], located: bool) {
    const SHOWN: usize = 20;
    if list.is_empty() {
        return;
    }
    let mut entries: Vec<String> = Vec::new();
    if located {
        for &c in list {
            let sym = &graph.symbols[c];
            entries.push(format!("{}({}:{})", sym.name, sym.file, sym.line));
        }
    } else {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for &c in list {
            *counts.entry(graph.symbols[c].name.as_str()).or_insert(0) += 1;
        }
        for &c in list {
            let name = graph.symbols[c].name.as_str();
            match counts.remove(name) {
                Some(1) => entries.push(name.to_string()),
                Some(n) => entries.push(format!("{}(\u{d7}{})", name, n)),
                None => {}
            }
        }
    }
    out.push_str(&format!("  {}:", label));
    for entry in entries.iter().take(SHOWN) {
        out.push(' ');
        out.push_str(entry);
    }
    if entries.len() > SHOWN {
        out.push_str(&format!(" (+{} more)", entries.len() - SHOWN));
    }
    out.push('\n');
}

pub fn explore_text(root: &Path, graph: &Graph, name: &str) -> String {
    let idxs = match graph.by_name.get(name) {
        Some(v) => v.clone(),
        None => return format!("no symbol named `{}`", name),
    };
    let mut out = String::new();
    // A common bare name (constructors named `new`, say) can match hundreds of symbols across a
    // large repo; each one costs a full caller+callee resolution, so an unbounded loop here turns
    // one query into minutes of work the caller never even sees past the first handful of results.
    let total = idxs.len();
    const EXPLORE_CAP: usize = 20;
    if total > EXPLORE_CAP {
        out.push_str(&format!(
            "{} symbols named `{}` -- listing the first {}, in detail for the first {}\n\n",
            total, name, EXPLORE_CAP, DETAILED_MATCHES
        ));
    }
    for (nth, idx) in idxs.into_iter().take(EXPLORE_CAP).enumerate() {
        let sym = &graph.symbols[idx];
        out.push_str(&format!(
            "{} [{}]  {}:{}  (crate {})\n",
            sym.name, sym.kind, sym.file, sym.line, sym.crate_name
        ));
        if nth >= DETAILED_MATCHES {
            continue;
        }
        let body = body_of(root, graph, idx);
        if body.is_empty() {
            out.push_str(&format!("    {}\n", sym.signature.trim()));
        } else {
            out.push_str(&body);
        }
        let callers = graph.callers_of(idx);
        push_list(&mut out, graph, "called by", &nearest_first(graph, sym, &callers.sure), true);
        push_list(&mut out, graph, "possibly called by", &nearest_first(graph, sym, &callers.maybe), true);
        let callees = graph.callees_of(idx);
        push_list(&mut out, graph, "calls", &nearest_first(graph, sym, &callees.sure), false);
        push_list(&mut out, graph, "possibly calls", &nearest_first(graph, sym, &callees.maybe), false);
        out.push('\n');
    }
    out
}

fn search_text(graph: &Graph, query: &str) -> String {
    let (found, truncated) = graph.search(query, 50);
    let mut out = String::new();
    for &idx in &found {
        let sym = &graph.symbols[idx];
        out.push_str(&format!("{} [{}]  {}:{}\n", sym.name, sym.kind, sym.file, sym.line));
    }
    if truncated {
        out.push_str("... (more than 50 matches, truncated)\n");
    }
    if found.is_empty() {
        out.push_str(&format!("no matches for `{}`", query));
    }
    out
}

fn status_text(graph: &Graph) -> String {
    format!(
        "symbols: {}\ndistinct names: {}\nraw call sites: {}\nfunctions with compiler-exact references: {}",
        graph.symbols.len(),
        graph.by_name.len(),
        graph.raw_call_count(),
        graph.exact.covered_count()
    )
}

fn call_tool(root: &Path, graph: &Graph, name: &str, arguments: &Json) -> Json {
    match name {
        "rattlegraph_explore" => {
            let sym = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
            text_result(explore_text(root, graph, sym))
        }
        "rattlegraph_search" => {
            let query = arguments.get("query").and_then(|v| v.as_str()).unwrap_or("");
            text_result(search_text(graph, query))
        }
        "rattlegraph_status" => text_result(status_text(graph)),
        other => text_result(format!("unknown tool `{}`", other)),
    }
}

/// Prefixes every text block of a tool result with `warning`.
fn with_warning(result: Json, warning: &str) -> Json {
    let text = result
        .get("content")
        .and_then(|c| match c {
            Json::Array(items) => items.first(),
            _ => None,
        })
        .and_then(|item| item.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    text_result(format!("{}\n\n{}", warning, text))
}

fn send(id: &Json, field: &str, value: Json) {
    let message = Json::Object(vec![
        ("jsonrpc".to_string(), Json::str("2.0")),
        ("id".to_string(), id.clone()),
        (field.to_string(), value),
    ]);
    let line = message.to_string();
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let _ = handle.write_all(line.as_bytes());
    let _ = handle.write_all(b"\n");
    let _ = handle.flush();
}

fn respond(id: &Json, result: Json) {
    send(id, "result", result);
}

fn respond_error(id: &Json, code: i32, message: &str) {
    let error = Json::Object(vec![
        ("code".to_string(), Json::Number(f64::from(code))),
        ("message".to_string(), Json::str(message)),
    ]);
    send(id, "error", error);
}

pub fn serve(root: &Path) {
    let stdin = io::stdin();
    // A rebuild replaces the binary on disk, but this process keeps running the old code.
    let exe = std::env::current_exe().ok();
    let started_as = exe.as_deref().and_then(graph::file_id);
    // Kept across calls within this process and reused as-is whenever `graph::is_unchanged`
    // says nothing on disk moved -- a stat-only walk, versus `build_graph_cached`'s real cost
    // (reloading cache.bin, reconstructing every Symbol) which a long session would otherwise
    // pay on every single tool call, not just the first.
    let mut cached_graph: Option<graph::Graph> = None;
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = match crate::json::parse(&line) {
            Some(v) => v,
            None => {
                respond_error(&Json::Null, -32700, "parse error");
                continue;
            }
        };
        let method = match request.get("method").and_then(|v| v.as_str()) {
            Some(m) => m.to_string(),
            None => continue,
        };
        let id = request.get("id").cloned();

        match method.as_str() {
            "initialize" => {
                if let Some(id) = &id {
                    let result = Json::Object(vec![
                        ("protocolVersion".to_string(), Json::str("2024-11-05")),
                        (
                            "capabilities".to_string(),
                            Json::Object(vec![("tools".to_string(), Json::Object(vec![]))]),
                        ),
                        (
                            "serverInfo".to_string(),
                            Json::Object(vec![
                                ("name".to_string(), Json::str("rattlegraph")),
                                ("version".to_string(), Json::str("0.2.0")),
                            ]),
                        ),
                    ]);
                    respond(id, result);
                }
            }
            "tools/list" => {
                if let Some(id) = &id {
                    respond(id, tools_list_result());
                }
            }
            "tools/call" => {
                if let Some(id) = &id {
                    let params = request.get("params").cloned().unwrap_or(Json::Object(vec![]));
                    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let empty_args = Json::Object(vec![]);
                    let arguments = params.get("arguments").unwrap_or(&empty_args);
                    // Rebuild only when something on disk actually changed (checked cheaply by
                    // `is_unchanged`); otherwise reuse the graph already held from a previous
                    // call. Keeps the index fresh with no file watcher, without paying a full
                    // cache.bin reload + Symbol reconstruction on every single tool call.
                    let needs_rebuild = match &cached_graph {
                        Some(g) => !graph::is_unchanged(root, g),
                        None => true,
                    };
                    if needs_rebuild {
                        cached_graph = Some(graph::build_graph_cached(root));
                    }
                    let fresh = cached_graph.as_ref().unwrap();
                    let mut result = call_tool(root, fresh, name, arguments);
                    let on_disk = exe.as_deref().and_then(graph::file_id);
                    if started_as.is_some() && on_disk != started_as {
                        result = with_warning(
                            result,
                            "WARNING: this rattlegraph server is older than its binary on disk, so \
                             answers may be wrong. Reconnect it with /mcp.",
                        );
                    }
                    respond(id, result);
                }
            }
            "ping" => {
                if let Some(id) = &id {
                    respond(id, Json::Object(vec![]));
                }
            }
            // A request (it has an id) must be answered; a notification must not be.
            _ => {
                if let Some(id) = &id {
                    respond_error(id, -32601, "method not found");
                }
            }
        }
    }
}
