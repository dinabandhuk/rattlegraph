---
name: rattlegraph-dev
description: How to build, extend, and verify rattlegraph (this repo) - a local code-knowledge-graph MCP server for Rattle/.rt and AnTT/.antt codebases, itself written in Rattle. Use when adding a feature, fixing a bug, or re-verifying performance/correctness in this repo.
license: MIT
---

# Developing rattlegraph

## The one hard rule: stay in the Rust dialect

Every source file here is `.rs`, which puts it in Rattle's "Rust dialect"
(see `../rattle/rattle/tests/dialect/README.md`): ordinary Rust semantics,
no contracts, no `requires`/`ensures`, no AnTT. It's proved memory-safe
automatically by Rattle's trusted desugaring and borrow checker - that's
the entire reason this tool could be built fast. **Never introduce a `.rt`
file or a contract here** - that reopens the proof-burden this project
deliberately avoided. If a feature seems to need a correctness *proof*
rather than a *test*, it belongs in a different repo, not this one.

No external crates exist to depend on (Rattle has no crate registry) - by
design, not a gap to fill. Keep parsing, JSON, and the MCP wire format
hand-rolled, as they already are.

## Build / iterate loop

```sh
bazel build //:rattlegraph
```

Needs a sibling `../rattle` checkout with `rattle/build/rattle` already
built. First build after touching `../rattle` itself can take tens of
minutes (library proofs); this repo's own code is a few seconds once those
are cached (`.bazelrc` points at the shared disk cache).

There is no `.dev` fast-loop target here (that's a Rattle/AnTT contract
thing) - just rebuild and run directly:

```sh
./bazel-bin/rattlegraph status --root /home/spectra/repos/iso20022
```

## Architecture (as of the last rewrite)

- `src/parse.rs` - anchor-finding (`find_rt_anchors`, `find_antt_anchors`)
  and the qualifier-aware call scanner (`find_calls`, `crate_of`,
  `crate_leaf`). Operates on raw file text; **never slice a `&str` by raw
  byte index without `.get()`** - this codebase's own source (and every
  real target repo) is full of multi-byte characters (`ℕ`, `≡`, `λ`,
  `𝓁`, ...), and a direct `&body[i..j]` panics the instant `i`/`j` isn't a
  char boundary. This bit a real rewrite once; don't reintroduce it.
- `src/graph.rs` - `discover` (file walk + stat), `parse_in_parallel` /
  `build_edges` (both via `std::thread::scope` across
  `std::thread::available_parallelism()`), `resolve_callees` (qualifier
  match on `crate_leaf` first, then same-crate preference, then all
  candidates - never silently drop an edge), and the top-level
  `build_graph_cached`, which ties discovery + cache + parallel parse +
  edge-building together. This is the one function the CLI and the MCP
  server both call, fresh, on every request.
- `src/cache.rs` - the persistent binary cache
  (`.rattlegraph/cache.bin` in the *indexed* repo, not this one), keyed by
  `(path, mtime, size)`. Must self-heal: any read/parse failure returns an
  empty cache rather than erroring, since a corrupt or stale cache file
  should degrade to "slow and correct," never crash.
- `src/json.rs` - minimal hand-rolled JSON. `src/mcp.rs` - the stdio
  JSON-RPC loop; calls `graph::build_graph_cached` fresh on every
  `tools/call`, by design (no file-watcher - see README's "How it stays
  fast").

## Verifying a change

1. `bazel build //:rattlegraph` - must succeed (this is also your memory-
   safety proof, automatically, via the dialect's trusted desugaring).
2. Smoke-test against a real repo, not a synthetic fixture - `iso20022`
   (small, ~300 symbols, good for correctness checks) and `../rattle/rattle`
   (tens of thousands of files, the real performance/robustness stress
   test - it's the thing that first surfaced the UTF-8 boundary panic).
3. For call-edge changes specifically: `explore` a name that exists in
   multiple crates (e.g. `is_valid` across `common/bic`, `common/date`,
   `common/amount`, ... in `iso20022`) and confirm each crate's entry lists
   only its own real callers - that's the regression test for "scope-aware,
   not name-token fan-out."
4. Clear `.rattlegraph/cache.bin` in the target repo and re-run before
   trusting a timing number - a warm-cache run from a previous test looks
   identical to a correct cold run but proves nothing about parse cost.
