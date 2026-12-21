// A minimal MCP server over stdio (newline-delimited JSON-RPC), exposing the rattlegraph
// symbol index as tools for a coding agent. No SDK: hand-rolled, since Rattle has no crate
// registry to pull one from.
//
// The index is rebuilt (cheaply -- see graph::build_graph_cached) before every tool call, so
// there's no need for a file watcher: edits made between calls are always picked up.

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
            Json::str("Report how many symbols, distinct names, and call edges are currently indexed."),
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
        Some(v) => v,
        None => return format!("no symbol named `{}`", name),
    };
    let mut out = String::new();
    for &idx in idxs {
        let sym = &graph.symbols[idx];
        out.push_str(&format!(
            "{} [{}]  {}:{}  (crate {})\n    {}\n",
            sym.name, sym.kind, sym.file, sym.line, sym.crate_name, sym.signature.trim()
        ));
        if let Some(callers) = graph.callers_of.get(&idx) {
            out.push_str("  called by:");
            for &c in callers.iter().take(20) {
                out.push_str(&format!(" {}({}:{})", graph.symbols[c].name, graph.symbols[c].file, graph.symbols[c].line));
            }
            out.push('\n');
        }
        if let Some(callees) = graph.callees_of.get(&idx) {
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
    let edge_count: usize = graph.callees_of.values().map(|v| v.len()).sum();
    format!(
        "symbols: {}\ndistinct names: {}\ncall edges: {}",
        graph.symbols.len(),
        graph.by_name.len(),
        edge_count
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

fn respond(id: &Json, result: Json) {
    let message = Json::Object(vec![
        ("jsonrpc".to_string(), Json::str("2.0")),
        ("id".to_string(), id.clone()),
        ("result".to_string(), result),
    ]);
    let line = message.to_string();
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let _ = handle.write_all(line.as_bytes());
    let _ = handle.write_all(b"\n");
    let _ = handle.flush();
}

pub fn serve(root: &Path) {
    let stdin = io::stdin();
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
            None => continue,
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
                    // Cheap: unchanged files are served from .rattlegraph/cache.bin, so this
                    // is not a full re-parse. Keeps the index fresh without a file watcher.
                    let fresh = graph::build_graph_cached(root);
                    respond(id, call_tool(&fresh, name, arguments));
                }
            }
            _ => {
                // Unhandled methods (including notifications like `notifications/initialized`)
                // get no response, per the JSON-RPC/MCP convention for notifications.
            }
        }
    }
}
