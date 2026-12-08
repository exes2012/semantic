# Repository Design & Code Style Rules

This document outlines the architectural guidelines and coding standards for this repository.

## 1. Code Size & Class Responsibility
* **File Length Limit:** C# source files should not exceed 800 lines of code (target is 400 lines). Stable transport-model catalogs may keep related public contracts together when splitting them would fragment the wire contract (`AgentModels.cs` is the documented exception).
* **Single Responsibility Principle (SRP):** Each class must have a single, well-defined responsibility. Monolithic facade classes housing mixed concerns (e.g., compiler indexing combined with specific refactoring command implementations) are prohibited.
* **Partial Classes:** `partial` classes are allowed only when one coherent type is divided into clearly named responsibility facets (for example, `WorkspaceHost.Reads.cs` or `WorkspaceHost.Refactor.cs`). They must not combine unrelated responsibilities or conceal an unreviewed monolith; generated and platform-specific partials remain allowed.

## 2. Directory Structure & Namespaces
* **Folder-Namespace Alignment:** The C# project directory structure must mirror the namespace hierarchy (e.g., classes in `Semantic.Core.Operations` reside in `src/Semantic.Core/Operations/`).
* **Feature-Based Grouping:** Group related types and interfaces by feature or responsibility (e.g., analysis, indexing, operations, workspace) rather than generic `interfaces/` or `helpers/` folders.
* **Access Modifiers:** Keep the public API surface area minimal. Default to `internal` accessibility for classes, interfaces, and members unless explicitly consumed by other assemblies.
* **File-Scoped Namespaces:** All C# source files must use file-scoped namespaces (`namespace Semantic.Core;`).

## 3. Operations & Safety
* **Public Tools Budget:** The public MCP surface must remain exactly eight tools (`workspace`, `search`, `read`, `context`, `refactor`, `cleanup`, `verify`, `build`). Any new functionality must be introduced as a new `operation`, `action`, `view`, or `profile` within the existing tool set.
* **Preview Isolation:** No preview operation is allowed to modify canonical source files on disk.
* **No Swallowed Exceptions:** Empty `catch` blocks without diagnostic logging are prohibited. All exception blocks must log the failure or record it to diagnostics.
* **Zero Warnings:** Both C# (`TreatWarningsAsErrors`) and Rust (`cargo clippy --all-targets -- -D warnings`) must stay warning-free.
