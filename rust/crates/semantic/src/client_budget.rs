//! Client-adaptive inline output budgets derived from MCP `initialize` `clientInfo`
//! and/or the `SEMANTIC_INLINE_BUDGET` environment variable.
//!
//! Antigravity spills MCP tool outputs above ~10 KB to disk files, whereas Claude Code
//! tolerates larger inline payloads (~24 KB). Sizing inline caps per client avoids
//! penalizing Claude sessions with Antigravity's 8.5 KB limit while keeping Antigravity
//! safely below its 10 KB spill wall.

use std::sync::{OnceLock, RwLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientBudget {
    pub profile: &'static str,
    pub client_name: String,
    pub inline_read: usize,
    pub batch_read: usize,
    pub search: usize,
    pub outline: usize,
    pub graph: usize,
    pub near_spill: usize,
    pub max_explicit_budget: usize,
}

impl ClientBudget {
    pub fn antigravity_default() -> Self {
        Self {
            profile: "antigravity",
            client_name: "default".to_string(),
            inline_read: 8_500,
            batch_read: 9_000,
            search: 8_800,
            outline: 8_800,
            graph: 8_800,
            near_spill: 9_500,
            max_explicit_budget: 40_000,
        }
    }

    pub fn claude_code(client_name: &str) -> Self {
        Self {
            profile: "claude",
            client_name: client_name.to_string(),
            inline_read: 22_000,
            batch_read: 24_000,
            search: 20_000,
            outline: 20_000,
            graph: 20_000,
            near_spill: 24_000,
            max_explicit_budget: 64_000,
        }
    }

    pub fn from_env_override(chars: usize, client_name: &str) -> Self {
        let base = chars.clamp(4_000, 64_000);
        Self {
            profile: "env",
            client_name: client_name.to_string(),
            inline_read: base,
            batch_read: (base + 500).min(64_000),
            search: base,
            outline: base,
            graph: base,
            near_spill: base + 1_000,
            max_explicit_budget: base.clamp(40_000, 64_000),
        }
    }

    pub fn resolve(client_name: Option<&str>, env_override: Option<usize>) -> Self {
        let name = client_name.unwrap_or("default").trim();
        let effective_name = if name.is_empty() { "default" } else { name };
        if let Some(chars) = env_override {
            return Self::from_env_override(chars, effective_name);
        }
        let lower = effective_name.to_ascii_lowercase();
        if lower.contains("claude") {
            return Self::claude_code(effective_name);
        }
        let mut b = Self::antigravity_default();
        b.client_name = effective_name.to_string();
        if lower.contains("antigravity")
            || lower.contains("jetski")
            || lower.contains("cascade")
            || lower.contains("gemini")
        {
            b.profile = "antigravity";
        } else {
            b.profile = "default";
        }
        b
    }
}

fn budget_cell() -> &'static RwLock<ClientBudget> {
    static CELL: OnceLock<RwLock<ClientBudget>> = OnceLock::new();
    CELL.get_or_init(|| RwLock::new(ClientBudget::resolve(None, read_env_budget())))
}

fn read_env_budget() -> Option<usize> {
    std::env::var("SEMANTIC_INLINE_BUDGET")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Configures the active client budget from MCP `initialize` `params.clientInfo.name`.
pub fn configure_from_client(client_name: Option<&str>) -> ClientBudget {
    let resolved = ClientBudget::resolve(client_name, read_env_budget());
    let mut guard = budget_cell().write().unwrap_or_else(|e| e.into_inner());
    *guard = resolved.clone();
    resolved
}

/// Returns a snapshot of the active client budget.
pub fn current_budget() -> ClientBudget {
    budget_cell()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_claude_antigravity_and_env_override_profiles() {
        let claude = ClientBudget::resolve(Some("claude-code"), None);
        assert_eq!(claude.profile, "claude");
        assert_eq!(claude.inline_read, 22_000);
        assert_eq!(claude.batch_read, 24_000);
        assert_eq!(claude.near_spill, 24_000);

        let agy = ClientBudget::resolve(Some("antigravity-cli"), None);
        assert_eq!(agy.profile, "antigravity");
        assert_eq!(agy.inline_read, 8_500);
        assert_eq!(agy.batch_read, 9_000);
        assert_eq!(agy.near_spill, 9_500);

        let env = ClientBudget::resolve(Some("antigravity-cli"), Some(16_000));
        assert_eq!(env.profile, "env");
        assert_eq!(env.inline_read, 16_000);
        assert_eq!(env.batch_read, 16_500);
        assert_eq!(env.near_spill, 17_000);
    }
}
