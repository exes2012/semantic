# Architecture

`semantic` is a single Rust stdio MCP server (`rust/crates/semantic`) that owns workspace discovery, routing, caching, compact formatting, intent search, git-diff context, and session state, while delegating language-specific semantics to pluggable backends.

## Process Topology

```text
AI Client (Claude Code / Antigravity / Codex / CLI)
   │  JSON-RPC 2.0 over stdio (8 fixed tools)
   ▼
semantic (Rust hub: rust/crates/semantic)
   ├── Language-agnostic layer:
   │     discovery, polyglot routing, worktree registry,
   │     RAM file cache, session dedup, BM25 intent context,
   │     semantic git diff, program slicer, compact formatter,
   │     friction telemetry & indexed build logs
   │
   ├── C# / .NET  ──▶ Named Pipe NDJSON ──▶ Semantic.Daemon (src/Semantic.Daemon + src/Semantic.Core)
   │                                         Warm MSBuild/Roslyn compilation + disk index cache
   │
   ├── Rust       ──▶ In-process or shared --rust-daemon ──▶ rust-backend (rust/crates/rust-backend)
   │                                                          rust-analyzer LSP + tree-sitter + cargo/rustc
   │
   └── TypeScript ──▶ In-process ──────────────────────────▶ ts-backend (rust/crates/ts-backend)
       / Angular                                              typescript-language-server + tree-sitter + ngc/tsc
```

## Repository Layout

```text
Semantic.sln                  # .NET solution (Core, Daemon, Core.Tests)
src/
  Semantic.Core/              # Roslyn workspace host, symbol index, edit/refactor/verify/build
  Semantic.Daemon/            # Persistent Named Pipe daemon for warm C# solutions
tests/
  Semantic.Core.Tests/        # xUnit test suite for the C# Roslyn engine
rust/
  Cargo.toml                  # Rust workspace manifest
  crates/
    semantic/                 # Unified MCP server, CLI, router, slicer, BM25 context, formatter
    rust-backend/             # rust-analyzer LSP client, Cargo/rustc runner, shared LSP protocol/diff/process helpers
    ts-backend/               # TypeScript/Angular LSP + tree-sitter + ngc/tsc/jest runner
tools/
  install.ps1                 # Windows release build & install (%LOCALAPPDATA%\semantic\bin)
  install.sh                  # macOS / Linux release build & install (~/.local/bin)
```

## Shared Infrastructure in `rust-backend`

Despite its crate name, `rust-backend` currently also exports reusable primitives consumed by other backends (such as `ts-backend`):

* `protocol`: async LSP Content-Length framing, `publishDiagnostics` parsing, and diagnostic models.
* `uri`: cross-platform path normalization and `file://` URI conversion.
* `diff`: Myers unified diff generation for edit/refactor previews and receipts.
* `process_exec` & `job`: bounded external process execution with detached stdin, hard timeouts, hung-pipe cutoff, and Windows Job Object tree containment.
* `build_log`: durable indexed build log storage (`artifact://build/<id>`) and `LOG MAP` summaries.

## Adding a New Language Backend (e.g., Swift, Dart, Go, Python)

`ts-backend` (~5.5k LOC) is the cleanest reference template for adding an LSP-backed language:

1. **Create a new workspace crate** `rust/crates/<lang>-backend` implementing a `<Lang>WorkspaceBackend` with `handle_tool(tool, params) -> AgentResult`:
   * `lsp.rs`: spawn and communicate with the language server (`sourcekit-lsp`, `dart language-server`, `gopls`, `pyright`, etc.) using `rust_backend::protocol` and `rust_backend::uri`.
   * `syntax.rs`: fast offline AST outline/skeleton via `tree-sitter-<lang>` (works immediately while LSP warms up).
   * `reads.rs`: `search`, `read` (`outline`, `skeleton`, `body`, `callers`, `callees`, `references`, `implementations`, `diagnostics`).
   * `refactor.rs`: `edit`, `rename`, `safe_delete`, `auto_import`, `undo` with Myers diff and instant post-edit diagnostics.
   * `build.rs`: `verify` and `build` running the native CLI (`swift`, `xcodebuild`, `dart`/`flutter`, etc.) through `rust_backend::process_exec` and `rust_backend::build_log`.
2. **Wire it into `rust/crates/semantic`** (~300 lines across 6 files):
   * `types.rs`: add a variant to `WorkspaceUnitKind`.
   * `discovery.rs`: detect the project manifest (`Package.swift`, `pubspec.yaml`, etc.).
   * `routing.rs`: map file extensions and symbol handles to the new unit kind.
   * `hub.rs`: store the backend handle per unit and dispatch `search`/`read`/`refactor`/`cleanup`/`verify`/`build`.
   * `syntax.rs` / `intent_context.rs`: add file extension extraction for cold BM25/tree-sitter outlines.
   * `mcp.rs`: update `SERVER_INSTRUCTIONS` and capabilities.
