# rattlegraph

A local, dependency-free code-knowledge-graph MCP server for Rattle (`.rt`)
and AnTT (`.antt`) codebases — symbol lookup, search, and (scope-aware,
best-effort) call-graph exploration, with no cloud account, no daemon, and
no language-server setup.

Written entirely in Rattle's own ["Rust dialect"][dialect] (every file is
`.rs`): ordinary Rust semantics, proved memory-safe automatically by
Rattle's trusted desugaring and borrow checker, with zero contracts or
proofs to write by hand. That's what makes a from-scratch tool like this
fast to build and iterate on in Rattle itself.

[dialect]: https://github.com/anthropics/rattle (see `tests/dialect/README.md`)

## Why

Generic code-graph tools (e.g. CodeGraph, SpannerCG) don't know Rattle or
AnTT — they're built on tree-sitter grammars or language servers that don't
exist for this language pair yet. This is a minimal, purpose-built
equivalent: fast indexing, a persistent incremental cache, and an MCP
server so an agent can look up a symbol or its callers/callees in
milliseconds instead of grepping a whole tree.

## Build

Requires a sibling `../rattle` checkout with the compiler already built
(`rattle/build/rattle` present). See `MODULE.bazel` / `.bazelversion` for
the exact dependency.

```sh
bazel build //:rattlegraph
# binary at ./bazel-bin/rattlegraph
```

## CLI usage

```sh
rattlegraph status  [--root PATH]          # symbol/edge counts for a repo
rattlegraph explore NAME [--root PATH]     # a symbol's definition(s), source, callers, callees
rattlegraph search QUERY [--root PATH]     # substring search over names and signatures
```

`--root` defaults to the current directory. Discovery skips hidden
directories, `bazel-*`, `target`, `node_modules`, and `build` (a Rattle
repo's own compiler/bootstrap output, not source — see "How it stays
fast" below).

## MCP server

```sh
rattlegraph mcp [--root PATH]
```

Speaks newline-delimited JSON-RPC over stdio (`initialize`, `tools/list`,
`tools/call`). Exposes three tools: `rattlegraph_explore`,
`rattlegraph_search`, `rattlegraph_status`. The index is checked (a cheap
stat-only walk) before every `tools/call` and only rebuilt when something
on disk actually changed; the rest of the time the graph already held in
memory from the previous call is reused directly — no file-watcher, no
stale-index risk between calls, and no full cache reload paid on every
single query either.

`explore` shows source (up to 60 lines) and call edges for the first 3
matches and only the location of the others. If
the server's binary is rebuilt while it is running, every answer starts with
a warning to reconnect it (`/mcp` in Claude Code).

Register it with Claude Code:

```sh
claude mcp add-json -s user rattlegraph \
  '{"type":"stdio","command":"/path/to/rattlegraph/bazel-bin/rattlegraph","args":["mcp"],"alwaysLoad":true}'
```

User scope makes it available in any project on this machine; the server
indexes whatever directory Claude Code launches it from (no fixed `--root`
needed). See `scripts/install.sh` for a one-line build-and-register.

## How it stays fast — and light

- **Persistent, incremental cache** (`.rattlegraph/cache.bin` in the
  indexed repo, gitignored): a hand-rolled binary format keyed by each
  file's `(path, mtime, size)`. Unchanged files are never re-parsed.
- **No file-watcher needed**: every CLI command and every MCP tool call
  re-validates file stamps and rebuilds incrementally before answering, so
  the index is always fresh without a background daemon.
- **String interning**: call names/qualifiers are stored as small integer
  ids (one shared copy per distinct string), not a fresh heap string per
  occurrence — the dominant memory cost once a repo has millions of calls.
- **Pre-sized cache writes**: `cache.bin`'s save path computes the exact
  serialized byte count up front and allocates its write buffer once,
  instead of growing it by doubling as it writes — at hundreds of MB (and
  more as a repo grows), the tail reallocations of a doubling-growth
  buffer each copy everything written so far, which is pure waste when
  the final size is cheap to compute exactly.
- **Call edges resolved lazily, per query, not materialized for the whole
  repo.** Earlier designs here resolved and stored a scope-checked edge
  for *every* symbol in the repo on *every* query, which made memory scale
  with total repo size instead of the question being asked — the same
  mistake every production code-intelligence tool (Glean, SCIP-based
  indexers, rust-analyzer's Salsa queries) avoids by resolving from
  storage per query instead. `callees_of`/`callers_of` now touch only the
  one symbol's own call sites, or a bounded on-disk slice
  (`.rattlegraph/revindex.bin`) of raw candidates mentioning its name —
  built once per change with only distinct-name-sized bookkeeping
  resident, read back later via a single seek, never the rest of the
  repo's calls.
- **Scope-aware call edges**: a qualifier-chain scanner recognizes
  `mod::name` and `Rattle.mod.specs.name`/`types.name`-style references and
  resolves them to the crate they actually name, preferring same-crate
  candidates before falling back to "all candidates with this name" —
  avoiding the false cross-crate fan-out a bare name-token match produces
  (e.g. every crate's own `is_valid` no longer looks like it calls every
  other crate's `is_valid`).
- **Parallel parsing** across `std::thread::available_parallelism()` via
  `std::thread::scope`.
- Byte-level scanning throughout (no regex), a compact binary cache (not
  JSON), and no external crates at all — nothing to fetch, nothing to
  version-pin, nothing to build but this.

## Status

Built and verified end-to-end against the real `iso20022` repo (CLI +
MCP smoke tests) and against the much larger `rattle/rattle` compiler
repo itself as a genuine stress test — not a toy benchmark: 264,634
symbols and 7.4 million distinct (definition, referenced name) pairs,
under active memory monitoring. Peak RSS is ~565MB cold and ~450MB warm.
A cold (re)index takes ~10 seconds; a warm one (nothing changed since last
run) ~2 seconds — `revindex.bin` is loaded (its small header only), not
rebuilt, and `cache.bin` isn't rewritten either. Hand-rolled
JSON parser/serializer and MCP implementation (no SDK — Rattle has no
crate registry to pull one from).

What counts as a definition: in `.rt`/`.rs`, any `fn`, past modifiers such
as `pub(crate)`, `const` and `unsafe`, plus top-level `struct`, `enum`,
`trait`, `type`, `const` and `static`; in `.antt`, `pub NAME` with optional
`abbrev`/`unfoldable`/`axiom`, plus rulesets, records and data types, with
AnTT's own name characters (`append-nil` is one name). Record fields are not
indexed.

Known imprecisions, by design, not yet fixed:
- A local variable that shares its name with a definition reads as a call
  to it.
- Call-edge resolution is still a best-effort heuristic, not real
  scope/import resolution — it can still be wrong across files that
  genuinely shadow a qualifier.
- No multi-root / workspace support — one `--root` per process.
- `.rattlegraph/revindex.bin` is rebuilt in full whenever a file's
  content actually changes, not incrementally per changed file — a
  correctness-first choice, not yet revisited for repos where edits are
  frequent and huge. (Distinct from the "rebuilds on every run even when
  nothing changed" bug fixed below — that was never intentional.)
- `explore` caps the number of exact-name matches it fully resolves (20):
  past that, narrow the query. Without this, a name as common as `new`
  (877 exact matches in `rattle/rattle`) cost a full caller+callee
  resolution per match — 30+ seconds for one query — because the display
  truncation only capped what was *printed*, not what was computed.
