use std::cmp::Reverse;
use std::collections::HashMap;

use tree_sitter::Node;

use super::body_summary_sets::{record_cs_set, record_rust_set, record_ts_set};
use super::normalize::{compact_ws, shorten_receiver_text};
use super::resolve::clip_chars;

pub(super) const MAX_WHEN_PER_SUMMARY: usize = 6;
pub(super) const MAX_SETS_PER_SUMMARY: usize = 6;
const MAX_WHEN_TEXT_CHARS: usize = 50;
pub(super) const MAX_SET_RHS_CHARS: usize = 40;
const MAX_CALL_GUARD_CHARS: usize = 30;

#[derive(Clone, Debug)]
pub(super) struct CondEntry {
    pub(super) line: usize,
    pub(super) seq: usize,
    pub(super) text: String,
    pub(super) is_switch: bool,
    pub(super) has_direct_action: bool,
    pub(super) has_transitive_action: bool,
}

#[derive(Clone, Debug)]
pub(super) struct SetEntry {
    pub(super) line: usize,
    pub(super) seq: usize,
    pub(super) dedup_key: String,
    pub(super) display: String,
    pub(super) tier: u8,
}

#[derive(Clone, Debug)]
pub(super) struct CallGuardEntry {
    pub(super) line: usize,
    pub(super) tail_name: String,
    pub(super) guard_cond: Option<String>,
}

#[derive(Default, Clone, Debug)]
pub(super) struct BodySummaryFacts {
    pub(super) conds: Vec<CondEntry>,
    pub(super) sets: Vec<SetEntry>,
    pub(super) call_guards: Vec<CallGuardEntry>,
    cond_stack: Vec<usize>,
    guard_stack: Vec<Option<String>>,
}

impl BodySummaryFacts {
    pub(super) fn push_cond(&mut self, line: usize, text: String, is_switch: bool) -> usize {
        let idx = self.conds.len();
        self.conds.push(CondEntry {
            line,
            seq: idx,
            text,
            is_switch,
            has_direct_action: false,
            has_transitive_action: false,
        });
        idx
    }

    pub(super) fn push_branch_cond(
        &mut self,
        line: usize,
        prefix: &str,
        raw_cond: &str,
        single_quote_strings: bool,
    ) -> (usize, String) {
        let clean = clean_cond_text(raw_cond, single_quote_strings);
        let id = self.push_cond(line, format_cond_display(prefix, &clean), false);
        (id, clean)
    }

    pub(super) fn push_switch_cond(
        &mut self,
        line: usize,
        prefix: &str,
        raw_val: &str,
        single_quote_strings: bool,
    ) -> usize {
        let clean = clean_cond_text(raw_val, single_quote_strings);
        self.push_cond(line, format_cond_display(prefix, &clean), true)
    }

    pub(super) fn enter_body(&mut self, cond_id: usize, guard_clean: Option<&str>) -> bool {
        self.cond_stack.push(cond_id);
        if let Some(raw) = guard_clean {
            self.guard_stack.push(guard_if_short(raw));
            true
        } else {
            false
        }
    }

    pub(super) fn leave_body(&mut self, pushed_guard: bool) {
        self.cond_stack.pop();
        if pushed_guard {
            self.guard_stack.pop();
        }
    }

    pub(super) fn mark_action(&mut self) {
        if let Some((&top, ancestors)) = self.cond_stack.split_last() {
            if let Some(c) = self.conds.get_mut(top) {
                c.has_direct_action = true;
            }
            for &anc in ancestors {
                if let Some(c) = self.conds.get_mut(anc) {
                    c.has_transitive_action = true;
                }
            }
        }
    }

    pub(super) fn record_call_guard(&mut self, line: usize, tail_name: String) {
        let guard_cond = self.guard_stack.last().and_then(|g| g.clone());
        self.call_guards.push(CallGuardEntry {
            line,
            tail_name,
            guard_cond,
        });
    }

    pub(super) fn record_rust_set(&mut self, node: Node<'_>, bytes: &[u8]) {
        let in_guard = !self.guard_stack.is_empty();
        record_rust_set(self, node, bytes, in_guard);
    }

    pub(super) fn record_cs_set(&mut self, node: Node<'_>, bytes: &[u8]) {
        let in_guard = !self.guard_stack.is_empty();
        record_cs_set(self, node, bytes, in_guard);
    }

    pub(super) fn record_ts_set(&mut self, node: Node<'_>, bytes: &[u8]) {
        let in_guard = !self.guard_stack.is_empty();
        record_ts_set(self, node, bytes, in_guard);
    }

    pub(super) fn take_call_guard(
        &self,
        used: &mut [bool],
        line: usize,
        tail_name: &str,
    ) -> Option<String> {
        if let Some(idx) = self
            .call_guards
            .iter()
            .enumerate()
            .position(|(i, cg)| !used[i] && cg.line == line && cg.tail_name == tail_name)
        {
            used[idx] = true;
            return self.call_guards[idx].guard_cond.clone();
        }
        None
    }

    pub(super) fn format_when_items(&self) -> (Vec<String>, bool) {
        let mut deduped: Vec<&CondEntry> = Vec::with_capacity(self.conds.len());
        for c in &self.conds {
            if c.text.is_empty() {
                continue;
            }
            if !deduped.iter().any(|prev| prev.line == c.line && prev.text == c.text) {
                deduped.push(c);
            }
        }
        deduped.sort_by_key(|c| {
            let action_score = if c.has_direct_action {
                2u8
            } else if c.has_transitive_action {
                1u8
            } else {
                0u8
            };
            let branch_bonus = u8::from(!c.is_switch);
            (Reverse(action_score * 2 + branch_bonus), c.line, c.seq)
        });
        let overflow = deduped.len() > MAX_WHEN_PER_SUMMARY;
        deduped.truncate(MAX_WHEN_PER_SUMMARY);
        deduped.sort_by_key(|c| (c.line, c.seq));
        let formatted = deduped
            .into_iter()
            .map(|c| format!("{} :{}", c.text, c.line))
            .collect();
        (formatted, overflow)
    }

    pub(super) fn format_sets_items(&self) -> (Vec<String>, bool) {
        let mut by_key: HashMap<&str, &SetEntry> = HashMap::new();
        for s in &self.sets {
            by_key
                .entry(s.dedup_key.as_str())
                .and_modify(|cur| {
                    if s.tier > cur.tier || (s.tier == cur.tier && (s.line, s.seq) < (cur.line, cur.seq)) {
                        *cur = s;
                    }
                })
                .or_insert(s);
        }
        let mut chosen: Vec<&SetEntry> = by_key.into_values().collect();
        chosen.sort_by_key(|s| (Reverse(s.tier), s.line, s.seq));
        let overflow = chosen.len() > MAX_SETS_PER_SUMMARY;
        chosen.truncate(MAX_SETS_PER_SUMMARY);
        chosen.sort_by_key(|s| (s.line, s.seq));
        let formatted = chosen
            .into_iter()
            .map(|s| format!("{} :{}", s.display, s.line))
            .collect();
        (formatted, overflow)
    }
}

pub(super) fn strip_outer_parens(mut s: &str, single_quote_strings: bool) -> &str {
    loop {
        let trimmed = s.trim();
        if !(trimmed.starts_with('(') && trimmed.ends_with(')')) || trimmed.len() < 2 {
            return trimmed;
        }
        let mut depth = 0usize;
        let mut in_double = false;
        let mut in_single = false;
        let mut esc = false;
        let mut closes_at_end = true;
        for (idx, ch) in trimmed.char_indices() {
            if esc {
                esc = false;
                continue;
            }
            if in_double {
                match ch {
                    '\\' => esc = true,
                    '"' => in_double = false,
                    _ => {}
                }
                continue;
            }
            if in_single {
                match ch {
                    '\\' => esc = true,
                    '\'' => in_single = false,
                    _ => {}
                }
                continue;
            }
            match ch {
                '"' => in_double = true,
                '\'' if single_quote_strings => in_single = true,
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && idx + 1 < trimmed.len() {
                        closes_at_end = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if closes_at_end && depth == 0 {
            s = &trimmed[1..trimmed.len() - 1];
        } else {
            return trimmed;
        }
    }
}

pub(super) fn clean_cond_text(raw: &str, single_quote_strings: bool) -> String {
    strip_outer_parens(&compact_ws(raw), single_quote_strings).to_string()
}

pub(super) fn format_cond_display(prefix: &str, clean_cond: &str) -> String {
    clip_chars(&format!("{prefix}{clean_cond}"), MAX_WHEN_TEXT_CHARS)
}

pub(super) fn format_arm_guard_when(pat_raw: &str, guard_clean: &str, kw: &str) -> String {
    let pat_clean = pat_raw
        .trim()
        .trim_end_matches("=>")
        .trim_end_matches(':')
        .trim();
    let full = if pat_clean.is_empty() {
        format!("{kw} {guard_clean}")
    } else {
        format!("{pat_clean} {kw} {guard_clean}")
    };
    if full.chars().count() <= MAX_WHEN_TEXT_CHARS {
        full
    } else {
        clip_chars(&format!("{kw} {guard_clean}"), MAX_WHEN_TEXT_CHARS)
    }
}

pub(super) fn guard_if_short(clean_cond: &str) -> Option<String> {
    (!clean_cond.is_empty() && clean_cond.chars().count() <= MAX_CALL_GUARD_CHARS)
        .then(|| clean_cond.to_string())
}

pub(super) fn format_chain_call_text(
    raw_chosen: String,
    root_raw: Option<&str>,
    max_chars: usize,
) -> String {
    if raw_chosen.chars().count() <= max_chars {
        return raw_chosen;
    }
    if let Some(root) = root_raw {
        let short = shorten_receiver_text(root);
        if short != root {
            if let Some(rest) = raw_chosen.strip_prefix(root) {
                return clip_chars(&format!("{short}{rest}"), max_chars);
            }
        }
    }
    clip_chars(&raw_chosen, max_chars)
}
