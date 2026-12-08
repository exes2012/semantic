# semantic

Fast, compiler-exact Model Context Protocol (MCP) server and CLI giving AI coding agents symbol-level navigation, surgical refactoring, and indexed build/test verification across **C# / .NET**, **Rust**, and **TypeScript / Angular** workspaces.

## Why `semantic`?

Text search and raw whole-file edits waste context windows and break easily across large codebases. `semantic` puts an 8-tool unified Rust MCP server in front of language-native compiler/LSP engines:

* **Compiler-exact navigation:** symbol search, outlines (`prodLines` excluding tests), skeletons, definitions, callers/callees, implementations, references, and cross-file program slicing in one bounded call.
* **Surgical edits with instant verification:** create/edit/batch-edit symbols or files with automatic namespace/`pub mod` inference, auto-imports (`using` / `use` / `import`), indentation-tolerant matching, rename, safe delete, Myers diffs, undo, and live compiler diagnostics + signature hints.
* **Intent context & semantic git diff:** hybrid BM25 + tree-sitter + graph intent mapping (`context(task="...")`) and symbol-level git diffs (`context(target="changed")`).
* **Token-efficient compact output:** dense text responses by default (optional `format="json"`), session read deduplication, RAM file cache, and bounded process runners with indexed build logs (`artifact://build/<id>`).
* **Multi-agent & polyglot ready:** stateless per-call `workspace` routing, per-workspace mutation locking, and automatic unit discovery across monorepos and git worktrees.

## Supported Languages & Engines

| Ecosystem | Engine | Highlights |
|---|---|---|
| **C# / .NET** | Warm Roslyn daemon (`Semantic.Daemon`) over Named Pipes + disk index cache | `.sln`, `.slnx`, `.csproj`, multi-TFM/configuration switching, partial types, Roslyn code actions, `dotnet build`/`test` |
| **Rust** | Embedded `rust-analyzer` LSP + `tree-sitter-rust` + `cargo` / `rustc` | Shared warm daemon, `clippy_test` / `check_test`, module ops (`split_to_dir_mod`, `move_file`, `rewrite_use_path`), `#[cfg(test)]` awareness |
| **TypeScript / Angular** | Embedded `typescript-language-server` (`tsserver.js`) + `tree-sitter-typescript` + `ngc` / `tsc` | Paired `.component.ts` <-> `.component.html` outlines/context, atomic TS+HTML edits, template-guarded `safe_delete`, `typecheck` / `lint` / `test` |

## The 8 MCP Tools

| Tool | Role |
|---|---|
| `workspace` | Status, unit discovery (`solutions`), git worktrees (`worktrees`, `open`, `switch`, `close`), compact `tree`, `projects`, `crates`, `capabilities`, `reload`, `feedback`, `telemetry`. |
| `search` | Single or parallel batch (`queries=[...]`) search for `symbol`, `text`, `regex`, or `file`, plus searching indexed build logs (`scope="artifact://build/<id>"`). |
| `read` | Single or batch (`targets=[...]`) reads: `auto`, `outline`, `skeleton`, `range`, `signature`, `body`, `callers`, `callees`, `references`, `implementations`, `hierarchy`, `impact`, `diagnostics`. |
| `context` | Task intent map (`task`), semantic git diff (`target="changed"`), or compiler-exact multi-symbol program slice (`targets=[...]`). |
| `refactor` | Transactional `edit` (single, create, or multi-file batch), `rename`, `change_signature`, `safe_delete`, Rust module ops, `auto_import`, `code_action`, `commit`, `undo`. |
| `cleanup` | Code formatting, import cleanup (`auto_import`), Roslyn code actions, and safe cleanup profiles. |
| `verify` | Fast diagnostics on edited files (`scope="changed"`), targets, or workspace (`semantic`, `syntax`, `analyzers`, `cargo`, `ngc`, `tsc`). |
| `build` | Bounded synchronous check/build/lint/test (`build_test`, `clippy_test`, `check_test`, `typecheck`, `lint`, `test`) storing full logs in `artifact://build/<id>`. |

## Installation

### Prerequisites

* **Rust toolchain** (`cargo`, 1.80+) — required to build the `semantic` binary.
* **.NET SDK** (10.0+ recommended) — required for C# / .NET workspaces (`Semantic.Daemon`).
* **`rust-analyzer`** on `PATH` — required for Rust semantic navigation.
* **Node.js + `typescript-language-server`** (global or in project `node_modules`) — required for TypeScript / Angular semantic navigation.

### Windows

```powershell
powershell -ExecutionPolicy Bypass -File tools/install.ps1
```

Installs `semantic.exe` and `daemon/Semantic.Daemon.exe` into `%LOCALAPPDATA%\semantic\bin` and adds it to your user `PATH`.

### macOS / Linux

```bash
./tools/install.sh
```

Builds `semantic` into `~/.local/bin/semantic` (and publishes `Semantic.Daemon` alongside it if `dotnet` is installed).

## MCP Client Configuration

Point your MCP client (Claude Code, Antigravity, Codex, Cursor, etc.) at the installed `semantic` binary over stdio:

```json
{
  "mcpServers": {
    "semantic": {
      "command": "semantic"
    }
  }
}
```

### Multi-unit Monorepo Manifest (optional)

Place `semantic.workspace.json` at a monorepo root to configure explicit aliases, build configurations, exclusions, or frontend roots:

```json
{
  "solutions": ["src/Api/Api.sln"],
  "aliases": {
    "api": "src/Api/Api.sln"
  },
  "configurations": {
    "api": "Debug"
  },
  "exclude": ["**/Installer/**"],
  "frontends": [
    { "path": "web/package.json" }
  ]
}
```

## Development & Tests

```bash
# Rust workspace (hub + rust-backend + ts-backend)
cargo clippy --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml

# C# Roslyn daemon & core tests
dotnet test Semantic.sln
```

See [docs/architecture.md](docs/architecture.md) for the internal topology and how to add a new language backend (e.g., Swift, Dart, Go, Python).

## License

[MIT](LICENSE)
