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
  `find_calls_per_anchor` interns every call's name/qualifier into a
  shared `Mutex<Interner>` as it scans (see `src/intern.rs`) - `RawCall`
  holds small `u32` ids, not Strings.
- `src/intern.rs` - a tiny string interner (`intern`/`resolve`/`lookup`).
  Exists because storing a fresh String per call occurrence, not a shared
  4-byte id, was the dominant memory cost once a repo has millions of
  calls - caught only by actually stress-testing at that scale, not by
  reasoning about it in advance.
- `src/revindex.rs` - the on-disk reverse-by-name call index
  (`.rattlegraph/revindex.bin`), answering "every raw call site that
  mentions this name anywhere" - the one lookup direction that can't be
  served from a single file's own data. Built with only distinct-name-
  sized bookkeeping resident (a count and a write cursor per name, not a
  second copy of every call); the actual record data is written in one
  bounded buffered write (`write_at` once, not once per record - doing it
  per-record cost 11.8M syscalls on the `rattle/rattle` stress test and
  dwarfed every other cost). A query reads back only the one name's own
  slice via a single seek, never the rest of the file. Rebuilt in full
  whenever anything changes (not incrementally per changed file) - a
  known, documented limitation, not yet revisited.
- `src/graph.rs` - `discover` (file walk + stat; skips `bazel-*`,
  `target`, `node_modules`, hidden dirs, and **`build`** - a Rattle repo's
  own compiler/bootstrap output, not source; on `rattle/rattle` itself
  `build/` held 1.1GB of generated `.antt` dumps against 199MB of real
  source, and indexing it as if it were code was the actual reason memory
  once scaled to 6+GB), `parse_in_parallel` (threads a `&Mutex<Interner>`
  through), `resolve_callees` (qualifier match on `crate_leaf` first, then
  same-crate preference, then all candidates under `AMBIGUOUS_FALLBACK_CAP`
  - never silently drop an edge, but never blow up on a name as common as
  `new` either), and the top-level `build_graph_cached`, which ties
  discovery + cache + parallel parse + the interner + the revindex
  together. **`Graph` does not precompute edges for every symbol** -
  `callees_of(idx)`/`callers_of(idx)` resolve lazily, touching only `idx`'s
  own call sites (straight out of the resident per-file cache, via each
  `Symbol`'s `local_index`) or `revindex`'s bounded slice for its name.
  Materializing a resolved edge map for every symbol on every query - the
  original design - is exactly the mistake that made memory scale with
  total repo size instead of the question being asked; don't reintroduce
  it when adding a new query.
- `src/cache.rs` - the persistent binary cache
  (`.rattlegraph/cache.bin` in the *indexed* repo, not this one), keyed by
  `(path, mtime, size)`, now also carrying the interner's string table
  (written/read once, not per file - see `MAGIC = "RGC6"`). Must self-heal:
  any read/parse failure returns an empty cache rather than erroring, since
  a corrupt or stale cache file should degrade to "slow and correct,"
  never crash. **A `File` handle you intend to read back from in the same
  process must be opened with `OpenOptions { read: true, write: true, .. }`,
  not `File::create`** - `File::create` is write-only (`O_WRONLY`) on Unix,
  and a `read_exact_at` on that handle fails with `EBADF` silently
  swallowed into "no results," not a visible error. This exact mistake in
  `revindex.rs` once made every `callers_of` query return empty with no
  error anywhere - caught only by noticing `called by:` had vanished from
  known-good output, not by any build or type error.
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
5. For memory-sensitive changes specifically, don't trust reasoning about
   expected memory use - run the real `rattle/rattle` stress test and
   watch actual RSS. A bug that looked fixed by inspection (fewer copies
   of a structure, smaller records) turned out to make no measurable
   difference once, because the real cost was `discover()` walking into
   `build/`'s generated artifacts, not the structure being optimized.
   Measure, don't just reason.
6. "Warm" isn't a label, it's a claim -- verify `changed` actually came
   out `false` (add a temporary print if the code doesn't already surface
   it) before trusting a "warm" timing number. A past bug compared
   `new_cache.len()` against `old_cache.len()` *after* a loop had already
   drained `old_cache` down to its unmatched leftovers (near zero on an
   unchanged run), so `changed` was `true` on literally every single
   invocation -- revindex got fully rebuilt and the whole cache rewritten
   to disk every time, and two consecutive "warm" runs still took nearly
   as long as the real cold one, which is exactly what made it look
   plausible instead of broken.
7. For any query keyed by a bare name (`explore`, and anything like it
   added later): test it against a name that's extremely common in a
   large repo (`new`, `is_valid`, ...), not just a distinctive one. A cap
   on how many results get *displayed* does nothing for cost if the loop
   computing them isn't capped at the same point -- `explore new` against
   `rattle/rattle` (877 exact matches) cost a full caller+callee
   resolution per match and took 30+ seconds, while `explore` of a
   one-off name stayed instant. Bound the outer loop itself, not just the
   printout.
8. For any "pre-size this buffer" claim, don't just trust the arithmetic
   -- add a temporary `eprintln!` comparing the predicted size to the
   buffer's actual final `len()`/`capacity()` after writing, on both a
   small repo and the `rattle/rattle` stress repo, then remove it once
   confirmed. Mutate the prediction (off by a byte or two) and confirm
   that *does* show up as a capacity jump (a doubling reallocation),
   so you know the check would have caught a real miscalculation and
   isn't just passing by construction. `cache.rs`'s `measure()` was
   checked this way before being trusted.

## Stress-testing against `rattle/rattle` safely

This machine has 11GB RAM. A real cold index of `rattle/rattle` (even
correctly, at ~500MB peak) is not free, and a *regressed* version can
reach several GB and swap-thrash the whole machine - this has actually
happened in this repo's history. Never run it unsupervised:

- Watch `free -h` / the process's RSS at a short interval (5-10s), not a
  blind `sleep` + single check at the end.
- Kill immediately if available memory drops dangerously (a floor around
  1.5GB has been used successfully) or if the process shows no CPU
  progress for several checks in a row (stuck/thrashing, not working).
- Don't use `ulimit -v` to cap it "safely" - it was tried once and caused
  a stuck, non-progressing process (pinned at the cap, ~0 CPU accrued)
  instead of a clean abort, which is worse than no cap at all.
- `/home/spectra/.claude/jobs/*/tmp/watch_stress.sh` (session-scoped, may
  not exist in a fresh session) is a worked example of this pattern: run
  the command in the background, poll RSS/available-memory/CPU-ticks
  every 5s, kill on either threshold.
