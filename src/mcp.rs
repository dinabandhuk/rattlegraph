// A minimal MCP server over stdio (newline-delimited JSON-RPC), exposing the rattlegraph
// symbol index as tools for a coding agent. No SDK: hand-rolled, since Rattle has no crate
// registry to pull one from.
//
// The index is checked (cheaply -- see graph::is_unchanged) before every tool call and rebuilt
// only when something on disk actually changed, so there's no need for a file watcher: edits
// made between calls are always picked up, without paying a full rebuild when nothing moved.

use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::graph::{self, Graph};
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
        "Look up a Rattle/.rt or AnTT/.antt symbol by exact name: its definition location(s), raw signature, crate, and (scope-aware, best-effort) callers and callees.",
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

fn explore_text(graph: &Graph, name: &str) -> String {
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
            "{} symbols named `{}` -- showing the first {}; narrow the query (e.g. by crate or file) to see others\n\n",
            total, name, EXPLORE_CAP
        ));
    }
    for idx in idxs.into_iter().take(EXPLORE_CAP) {
        let sym = &graph.symbols[idx];
        out.push_str(&format!(
            "{} [{}]  {}:{}  (crate {})\n    {}\n",
            sym.name, sym.kind, sym.file, sym.line, sym.crate_name, sym.signature.trim()
        ));
        let callers = graph.callers_of(idx);
        if !callers.is_empty() {
            out.push_str("  called by:");
            for &c in callers.iter().take(20) {
                out.push_str(&format!(" {}({}:{})", graph.symbols[c].name, graph.symbols[c].file, graph.symbols[c].line));
            }
            out.push('\n');
        }
        let callees = graph.callees_of(idx);
        if !callees.is_empty() {
            out.push_str("  calls:");
            for &c in callees.iter().take(20) {
                out.push_str(&format!(" {}", graph.symbols[c].name));
            }
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn search_text(graph: &Graph, query: &str) -> String {
    let q = query.to_lowercase();
    let mut out = String::new();
    let mut count = 0;
    for sym in &graph.symbols {
        if sym.name_lower.contains(&q) || sym.signature.to_lowercase().contains(&q) {
            out.push_str(&format!("{} [{}]  {}:{}\n", sym.name, sym.kind, sym.file, sym.line));
            count += 1;
            if count >= 50 {
                out.push_str("... (more than 50 matches, truncated)\n");
                break;
            }
        }
    }
    if count == 0 {
        out.push_str(&format!("no matches for `{}`", query));
    }
    out
}

fn status_text(graph: &Graph) -> String {
    format!(
        "symbols: {}\ndistinct names: {}\nraw call sites: {}",
        graph.symbols.len(),
        graph.by_name.len(),
        graph.raw_call_count()
    )
}

fn call_tool(graph: &Graph, name: &str, arguments: &Json) -> Json {
    match name {
        "rattlegraph_explore" => {
            let sym = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
            text_result(explore_text(graph, sym))
        }
        "rattlegraph_search" => {
            let query = arguments.get("query").and_then(|v| v.as_str()).unwrap_or("");
            text_result(search_text(graph, query))
        }
        "rattlegraph_status" => text_result(status_text(graph)),
        other => text_result(format!("unknown tool `{}`", other)),
    }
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
                    respond(id, call_tool(fresh, name, arguments));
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
