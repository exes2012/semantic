# Investigation views (v1 spec)

Status: approved plan 2026-12-16, implementation in progress. Owner of the spec: orchestrator session.

## Why

Agents send code scouts (LLM sub-agents) to answer factual questions about code: "how does A lead to B",
"which fields does this type have and who reads them", "do these two handlers read the same inputs",
"what happens before what". A labeled set of 62 real scout questions (16 runs, 52.5 min of scout time,
`C:\Users\vmnas\mcpbench\investigation\questions_v1.jsonl`) splits into:

| Category | Share | View |
|---|---:|---|
| Contract (type shape + who reads/writes fields) | 18 | `shape` |
| Connect (call / data chain between symbols) | 17 | `connect` |
| Location | 14 | existing `search` / `read` |
| Compare | 6 | `compare` |
| Timeline | 5 | `timeline` |
| Reasoning | 2 | none (LLM) |

Goal: answer the factual part deterministically in one `read` call with a compact answer (target <= 500
tokens for typical questions), each fact carrying evidence `path:line` and an honest confidence label.

## Architecture

All views are hub-synthesized (rust/crates/semantic/src/investigate/), intercepted in
`handle_read_single` before backend forwarding. They do NOT call rust-analyzer per symbol to build the
graph (too slow: hundreds of LSP requests); they use a **fact index** built with tree-sitter, and only
optionally confirm the edges of the final answer through the backend (`verify: true`).

### Fact index (`investigate/index.rs`, `extract_rust.rs`, `extract_csharp.rs`, `config_keys.rs`)

- Per workspace root, built lazily on the first investigation call, incrementally refreshed per file
  (mtime + size) on later calls. In memory in v1. Walk respects .gitignore (reuse the fast_search walker).
- Languages v1: Rust (tree-sitter-rust), C# (tree-sitter-c-sharp), config files (`.yaml/.yml/.json/.toml`)
  by key/token scan. TypeScript: not in v1 (reported as skipped).
- Definitions: functions/methods (qualified `Type::method`, trait methods, free fns with module path),
  structs/enums/unions/traits/classes/interfaces/records, fields/properties with declared type and
  attributes (`#[serde(...)]`, C# attributes), enum variants, consts/statics, macro_rules.
- Occurrences inside function bodies, each with file, line, enclosing definition:
  - `call` (path call, method call `.name(`, macro `name!`), with qualifier text when present;
  - `field_read`, `field_write` (LHS of `=`/compound assignment, `&mut x.f`), `construct`
    (struct literal / object creation with the listed field names), `pattern` (destructuring / match on
    `Type::Variant`), `type_use` (paths to types/consts/variants);
  - `literal`: identifier-like string literals (<= 64 chars), with a flag when they are the key argument of
    `.get/.get_mut/.contains_key/.remove/.insert/[...]`;
  - control events for `timeline` are NOT stored in the index; timeline parses the one function on demand.
- Config files: keys (dotted path) and identifier-like scalar tokens (e.g. `when: [has_wall_demo]`), with line.
- Stop list for hub nodes: very common names (`new`, `clone`, `unwrap`, `to_string`, `into`, `fmt`, `iter`,
  `map`, `len`, `push`, `get`, `as_str`, `default`, `from`, `ok`, `err` ...) plus any node whose degree
  exceeds a cutoff (default 60) are not traversed by `connect` unless they are terminals.

### Confidence vocabulary

`PROVEN` (confirmed by the compiler backend via `verify: true`), `SYNTACTIC` (unique name match),
`AMBIGUOUS(k)` (k candidate definitions share the name), `HEURISTIC` (string/config key matched to an
identifier by normalized form, e.g. `has_wall_demo` <-> `HasWallDemo`), `WEAK` (valley path crossing a
`DOWN -> UP` shared dependency such as a common callee or two readers of the same field; labeled
`via shared dependency <name>` with confidence capped at `WEAK`), `UNKNOWN`. A missing result says
what was searched ("no path within depth 4; index: 412 rust files, 37 config files; skipped: ts").
Never present a heuristic link as a fact.

## Views

All take `workspace`, `budget` (chars, default 2000) and return compact text; full evidence goes to an
artifact (below).

### `read(view="connect", targets=[...], depth?=4, verify?=false)`

Targets: symbol names (`handle_eval`, `CloudBridge::notify_local_mutation`), `file::symbol`, or quoted
string keys (`"has_wall_demo"`). Each target resolves to one or more nodes (all candidates kept, reported).
Graph: nodes = definitions + config keys; edges = call (caller -> callee), field read/write/construct
(fn -> Type.field), type_use, key match (HEURISTIC). Weights: SYNTACTIC 1, AMBIGUOUS 1 + log2(k),
HEURISTIC 3. Algorithm: bounded Dijkstra from each terminal over the undirected view (direction kept for
rendering) up to `depth` hops / 20k expanded nodes; metric closure over terminals; MST (Kruskal) = 2-approx
Steiner tree; expand closure edges back to paths; dedupe. Render as a tree from the first terminal:

```
eval -> notify_local_mutation   (3 hops, all SYNTACTIC)
handle_eval                       crates/dxf-mcp/src/handlers/edit.rs:46   [E1]
 └ calls session.replace          edit.rs:48                               SYNTACTIC [E2]
classify_mutating_mcp_call        crates/dxf-agent/src/server.rs:97        [E3]
 └ calls notify_local_mutation    cloud_live.rs:620                        AMBIGUOUS(2) [E4]
unreachable: LiveYaml (no path within depth 4)
```

`verify: true`: for each call edge in the answer, ask the backend `callers` of the callee and mark the
edge PROVEN if the caller is listed, otherwise drop it and re-run the tree once.

### `read(view="shape", targets=[TypeA, TypeB], include?)`

Per type: declared fields/properties (name, type, attributes such as serde rename/default/skip), then per
field counts and top sites: `constructs`, `reads`, `writes`, `patterns`; enums: variants with match/use
sites; then method names from impl blocks. Field occurrences are by field name; when several types declare
the same field name the counts are labeled AMBIGUOUS(k) unless the receiver/literal type is syntactically
known (struct literal `Type { .. }`, `Type::` path).

### `read(view="compare", targets=[fnA, fnB, ...], include?="diff"|"all")`

For each function: parameters, string keys read (literal key args), fields read/written, calls,
early-return/`?` count. Output one table of differences (`include: "all"` also shows shared items):

```
input key      parse_read_explicit_range        parse_read_request
startLine      top-level + arguments            top-level only
```

### `read(view="timeline", target=fn, events?=[names])`

Ordered events of one function body with nesting: `if/else`, `match` arms, loops, closures, `async`
blocks, `spawn`, `.await`, calls, field writes, `return`/`?`/`break`/`continue`, with line numbers. With
`events`, only matching events plus their enclosing control nodes are shown. Line order is reported, and
the answer states that execution order inside spawned tasks/closures is not guaranteed by line order.

### `read(questions=[...], budget?)`

Batch of independent investigation questions: `[{id, view, target|targets, depth?, events?, include?,
verify?}]`. One index pass, shared budget split by question count, results returned in order with their
`id`. Not merged with `targets` (the batch dedup key of `targets` does not distinguish question params).
Not cached by the session read cache.

### Evidence artifacts

Every answer stores its evidence (each edge/site with +-3 lines of code) as
`artifact://investigation/<id>` in the existing artifact store (same directory and id rules as
`artifact://build/<id>`). The compact answer references `[E<n>]`; `read(target="artifact://investigation/<id>/E3")`
returns only that evidence; `artifact://investigation/<id>` returns a map.

## Capabilities

`workspace(action="capabilities")` lists the investigation views, the languages indexed and the
confidence levels.

## Acceptance

1. Unit tests per extractor and view on small fixtures (Rust and C#), incl. ambiguity, stop list,
   unreachable targets, config key heuristic, budget truncation.
2. Bench: for the 62 labeled questions, run the engine call described by `engine_view`/`engine_inputs`
   against a `git archive` snapshot of the repo at `commit_used`; score = share of ground-truth evidence
   ranges hit by the answer's locations, answer size (tokens), latency. Report per category vs the scout
   (52.5 min, findings verdicts in the set). Target: >= 60% of non-Location/non-Reasoning questions get all
   ground-truth facts' locations in one call, median answer <= 500 tokens.
