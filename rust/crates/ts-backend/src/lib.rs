//! Embedded async TypeScript & Angular workspace backend for `semantic`.
//!
//! Combines:
//! - Instant `tree-sitter-typescript` outlining, skeletons, and Angular `@Component` ↔ `.html` pairing
//! - Warm `typescript-language-server` LSP (auto-binding project-local `tsserver.js` e.g. TS 6.x)
//! - Surgical semantic editing, atomic `.ts` + `.html` batch edits, auto-imports, Myers diffs, and `undo`
//! - Synchronous `ngc` / `tsc` / `ng` / `nx` / `jest` verification and build execution

mod affected;
pub mod backend;
pub mod build;
mod build_fmt_summary;
pub mod lsp;
pub(crate) mod lsp_docs;
pub(crate) mod lsp_resolve;
pub mod reads;
pub mod refactor;
pub(crate) mod refactor_edit_match;
pub(crate) mod refactor_symbol_edit;
pub(crate) mod symbol_search;
pub mod syntax;

pub use backend::TsWorkspaceBackend;
