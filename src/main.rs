// rattlegraph: a local, dependency-free code-knowledge-graph for Rattle (.rt) and AnTT (.antt)
// codebases, exposed as symbol lookup / search / an MCP stdio server.
//
// Written in Rattle's "Rust dialect" (these files have no contracts): ordinary Rust semantics,
// proved safe by Rattle's trusted desugaring and borrow checker, with no manual proof burden.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

mod cache;
mod graph;
mod intern;
mod json;
mod mcp;
mod parse;
mod revindex;

use graph::Graph;

fn cmd_status(graph: &Graph) {
    println!("symbols: {}", graph.symbols.len());
    println!("distinct names: {}", graph.by_name.len());
    println!("raw call sites: {}", graph.raw_call_count());
}

fn cmd_explore(graph: &Graph, name: &str) {
    let idxs = match graph.by_name.get(name) {
        Some(v) => v.clone(),
        None => {
            println!("no symbol named `{}`", name);
            return;
        }
    };
    // See mcp.rs's explore_text for why this is capped: an unbounded loop here turns one query
    // for a common bare name into a full caller+callee resolution per match, which can be
    // hundreds of them in a large repo.
    let total = idxs.len();
    const EXPLORE_CAP: usize = 20;
    if total > EXPLORE_CAP {
        println!(
            "{} symbols named `{}` -- showing the first {}; narrow the query to see others\n",
            total, name, EXPLORE_CAP
        );
    }
    for idx in idxs.into_iter().take(EXPLORE_CAP) {
        let sym = &graph.symbols[idx];
        println!("{} [{}]  {}:{}  (crate {})", sym.name, sym.kind, sym.file, sym.line, sym.crate_name);
        println!("    {}", sym.signature.trim());
        let callers = graph.callers_of(idx);
        if !callers.is_empty() {
            print!("  called by:");
            for &c in callers.iter().take(20) {
                print!(" {}({}:{})", graph.symbols[c].name, graph.symbols[c].file, graph.symbols[c].line);
            }
            println!();
        }
        let callees = graph.callees_of(idx);
        if !callees.is_empty() {
            print!("  calls:");
            for &c in callees.iter().take(20) {
                print!(" {}", graph.symbols[c].name);
            }
            println!();
        }
        println!();
    }
}

fn cmd_search(graph: &Graph, query: &str) {
    let q = query.to_lowercase();
    let mut count = 0;
    for sym in &graph.symbols {
        if sym.name_lower.contains(&q) || sym.signature.to_lowercase().contains(&q) {
            println!("{} [{}]  {}:{}", sym.name, sym.kind, sym.file, sym.line);
            count += 1;
            if count >= 50 {
                println!("... (more than 50 matches, truncated)");
                break;
            }
        }
    }
    if count == 0 {
        println!("no matches for `{}`", query);
    }
}

fn usage() {
    eprintln!("usage: rattlegraph <status|explore NAME|search QUERY|mcp> [--root PATH]");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
        return ExitCode::FAILURE;
    }

    let mut root = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut positional: Vec<String> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--root" {
            if i + 1 >= args.len() {
                usage();
                return ExitCode::FAILURE;
            }
            root = PathBuf::from(&args[i + 1]);
            i += 2;
        } else {
            positional.push(args[i].clone());
            i += 1;
        }
    }

    if positional.is_empty() {
        usage();
        return ExitCode::FAILURE;
    }

    let command = positional[0].as_str();

    if command == "mcp" {
        mcp::serve(&root);
        return ExitCode::SUCCESS;
    }

    let built = graph::build_graph_cached(&root);

    match command {
        "status" => cmd_status(&built),
        "explore" => {
            if positional.len() < 2 {
                usage();
                return ExitCode::FAILURE;
            }
            cmd_explore(&built, &positional[1]);
        }
        "search" => {
            if positional.len() < 2 {
                usage();
                return ExitCode::FAILURE;
            }
            cmd_search(&built, &positional[1]);
        }
        _ => {
            usage();
            return ExitCode::FAILURE;
        }
    }

    ExitCode::SUCCESS
}
