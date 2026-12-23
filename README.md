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
directories, `bazel-*`, `target`, `node_modules`, and `build` when it holds
output: a `build` directory under `src/`, or with its own `BUILD.bazel`,
`BUILD` or `Cargo.toml`, is source and is indexed.

## MCP server

```sh
rattlegraph mcp [--root PATH]
```

`explore` lists callers and callees nearest first (same file, then same crate,
then shared folders), and names each callee once with how many symbols of that
name it may mean.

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

## How callers are resolved

`explore` separates what scoping settles from what only the name suggests.

- **called by / calls:** the reference picks out one definition, through a
  path (`grow::may_grow`, `Type::name`, `specs.name`), the same file, a
  `use` import or re-export, or being the only one of that name in the
  crate. A method call counts when it is on `self`, or when its crate has
  the only method of that name anywhere and the name isn't a common
  standard-library one.
- **possibly called by / possibly calls:** the name fits but nothing above
  settles it: most method calls across crates (receivers aren't typed),
  and paths through a crate known by another name than its directory's.
  Names with more than 40 candidates are left out altogether.

Local variables, parameters, fields and module path segments are not
references. There is no type checking or macro expansion, so check the call
site before relying on an edge. Against a text search on 120 uniquely named
functions of the Rattle compiler, 331 of 387 callers appeared under "called
by", with none the search didn't also find, 45 more under "possibly", and 11
were absent (some of those being the text search's own mistakes).

## Compiler-exact references

```bash
scripts/exact.sh WORKSPACE [PATTERN]     # PATTERN defaults to //...
```

writes `WORKSPACE/.rattlegraph/exact.tsv`: what each function refers to, read from
compiled MIR (`.rtb` files), so method calls and same-named functions are told
apart by type. The script first compiles every library under `PATTERN`, tests
included, without proving anything. The reader (`refs/`) uses the compiler's
private crates, so the script copies it into the Rattle checkout (`RATTLE`, by
default `../rattle`; the copy is `rattle/playground/rg_refs`, added to its
`.git/info/exclude`) and builds it there with `--check_visibility=false`.

A function gets exact answers only if it is in the table and its file is as it
was compiled: not newer, or with the same content as when rattlegraph last saw
it that way (noted in `.rattlegraph/exact.seen`). Everything else, including all
`.antt`, is matched by scope as above. Run the script again to cover edited
files.

`scripts/test_exact.sh` checks the reading of the table and the fall-back.

`status` reports how many functions are covered. On the Rattle compiler checkout
(with part of it built) that was 26,447, and over 40 sampled method names the
callers listed as certain went from 451 to 1,041. Loading the table added about
0.8s to startup there.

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
- **Parallel parsing** across `std::thread::available_parallelism()` via
  `std::thread::scope`.
- Byte-level scanning throughout (no regex), a compact binary cache (not
  JSON), and no external crates at all — nothing to fetch, nothing to
  version-pin, nothing to build but this.

## Status

Built and verified end-to-end against the real `iso20022` repo (CLI +
MCP smoke tests) and against the much larger `rattle/rattle` compiler
repo itself as a genuine stress test — not a toy benchmark: 266,542
symbols and 7.0 million distinct (definition, referenced name) pairs,
under active memory monitoring. Peak RSS is ~600MB cold and ~465MB warm.
A cold (re)index takes ~11 seconds; a warm one (nothing changed since last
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
- Caller resolution is by scope, not by type (see "How callers are
  resolved"); `.antt` `open`/`use` imports are not followed.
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
