// rattlegraph: a local, dependency-free code-knowledge-graph for Rattle (.rt) and AnTT (.antt)
// codebases, exposed as symbol lookup / search / an MCP stdio server.
//
// Written in Rattle's "Rust dialect" (these files have no contracts): ordinary Rust semantics,
// proved safe by Rattle's trusted desugaring and borrow checker, with no manual proof burden.

use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

mod cache;
mod exact;
mod graph;
mod intern;
mod json;
mod mcp;
mod parse;
mod resolve;
mod revindex;
mod scan;

use graph::Graph;

// `println!` panics once the reader has gone (`rattlegraph search x | head`); stop quietly instead.
macro_rules! out {
    ($($arg:tt)*) => {
        if write!(std::io::stdout(), $($arg)*).is_err() {
            std::process::exit(0);
        }
    };
}

macro_rules! outln {
    ($($arg:tt)*) => {{
        out!($($arg)*);
        out!("\n");
    }};
}

fn cmd_status(graph: &Graph) {
    outln!("symbols: {}", graph.symbols.len());
    outln!("distinct names: {}", graph.by_name.len());
    outln!("raw call sites: {}", graph.raw_call_count());
    outln!("functions with compiler-exact references: {}", graph.exact.covered_count());
}

fn cmd_search(graph: &Graph, query: &str) {
    let (found, truncated) = graph.search(query, 50);
    for &idx in &found {
        let sym = &graph.symbols[idx];
        outln!("{} [{}]  {}:{}", sym.name, sym.kind, sym.file, sym.line);
    }
    if truncated {
        outln!("... (more than 50 matches, truncated)");
    }
    if found.is_empty() {
        outln!("no matches for `{}`", query);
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
            out!("{}", mcp::explore_text(&root, &built, &positional[1]));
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
