#!/usr/bin/env python3
"""Incremental transcript auditor for Antigravity / Gemini agent sessions.

Scans local Antigravity transcripts under `~/.gemini/antigravity-cli/brain/*/
.system_generated/logs/transcript*.jsonl`, measures client-side mcp-roslyn usage
and silent workarounds (read_file / edit_file / write_file on code files, shell
cargo/dotnet/rg bypasses, multi-turn range-paging chains, spill-to-file events),
and appends a compact JSONL summary to `%LOCALAPPDATA%/semantic/telemetry/
transcript_audit.jsonl` (surfaced automatically by `workspace(action="telemetry")`).
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

CODE_EXTS = {".rs", ".cs", ".ts", ".tsx", ".js", ".jsx", ".html"}
SHELL_BYPASS_RE = re.compile(
    r"\b(?:cargo\s+(?:check|clippy|test|build|fmt)|dotnet\s+(?:build|test|restore)|rg\s+)",
    re.IGNORECASE,
)


def default_brain_dir() -> Path:
    return Path.home() / ".gemini" / "antigravity-cli" / "brain"


def default_telemetry_dir() -> Path:
    local = os.environ.get("LOCALAPPDATA")
    if local:
        return Path(local) / "semantic" / "telemetry"
    xdg = os.environ.get("XDG_STATE_HOME")
    if xdg:
        return Path(xdg) / "semantic" / "telemetry"
    return Path.home() / ".local" / "state" / "semantic" / "telemetry"


def strip_step_header(text: str) -> str:
    lines = text.splitlines()
    idx = 0
    while idx < min(3, len(lines)) and (
        lines[idx].startswith("Created At:") or lines[idx].startswith("Completed At:")
    ):
        idx += 1
    return "\n".join(lines[idx:])


def parse_args_dict(tc: dict[str, Any]) -> dict[str, Any]:
    raw = tc.get("args") or {}
    if isinstance(raw, str):
        try:
            raw = json.loads(raw)
        except Exception:
            return {}
    return raw if isinstance(raw, dict) else {}


def unwrap_mcp_args(args: dict[str, Any]) -> dict[str, Any]:
    inner = args.get("Arguments") or args.get("arguments") or {}
    if isinstance(inner, str):
        try:
            inner = json.loads(inner)
        except Exception:
            return {}
    return inner if isinstance(inner, dict) else {}


# Newer Antigravity builds call MCP tools directly as `mcp_<server>_<tool>` (for example
# `mcp_mcp-roslyn_read`) instead of `call_mcp_tool`, and word the spill notice differently.
DIRECT_MCP_SERVERS = ("mcp-roslyn", "fastsh")
SPILL_MARKERS = (
    "The output was large and was saved to:",
    "output was truncated due to being too long",
)


def normalize_tool_call(tc: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    """Return (name, args) with direct `mcp_<server>_<tool>` calls mapped onto `call_mcp_tool`."""
    name = str(tc.get("name") or "")
    args = parse_args_dict(tc)
    for srv in DIRECT_MCP_SERVERS:
        prefix = f"mcp_{srv}_"
        if name.startswith(prefix):
            inner = {k: v for k, v in args.items() if k != "toolSummary"}
            return "call_mcp_tool", {"ServerName": srv, "ToolName": name[len(prefix):], "Arguments": inner}
    return name, args


def is_code_path(path_str: str) -> bool:
    if not path_str:
        return False
    p = path_str.replace("\\", "/").strip()
    if "output.txt" in p or "/.system_generated/" in p:
        return False
    ext = os.path.splitext(p)[1].lower()
    return ext in CODE_EXTS


def norm_abs_path(path_str: str) -> str:
    return path_str.replace("\\", "/").strip().lower()


def norm_rel_tail(path_str: str) -> str:
    p = path_str.replace("\\", "/").strip().lstrip("./").lower()
    if ":" in p and not (len(p) >= 2 and p[1] == ":"):
        p = p.split(":", 1)[0]
    return p


def path_was_seen(abs_norm: str, known_abs: set[str], known_rel: set[str]) -> bool:
    if abs_norm in known_abs:
        return True
    for rel in known_rel:
        if rel and (abs_norm == rel or abs_norm.endswith("/" + rel)):
            return True
    return False


def audit_transcript(path: Path) -> dict[str, Any]:
    rows: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            s = line.strip().strip("\x00")
            if not s:
                continue
            try:
                rows.append(json.loads(s))
            except Exception:
                continue

    stats = Counter()
    mcp_tool_counts = Counter()
    read_range_turns: dict[str, list[int]] = defaultdict(list)
    known_abs_code: set[str] = set()
    known_rel_code: set[str] = set()
    code_path_re = re.compile(
        r"([A-Za-z0-9_./\\-]+\.(?:rs|cs|ts|tsx|js|jsx|html))\b", re.IGNORECASE
    )

    i = 0
    turn_idx = 0
    while i < len(rows):
        r = rows[i]
        if r.get("type") != "PLANNER_RESPONSE":
            i += 1
            continue
        tcs = r.get("tool_calls") or []
        resps = []
        j = i + 1
        while j < len(rows) and rows[j].get("type") == "GENERIC":
            resps.append(rows[j])
            j += 1

        for k, tc in enumerate(tcs):
            name, args = normalize_tool_call(tc)
            resp = resps[k] if k < len(resps) else {}
            body = strip_step_header(str((resp or {}).get("content") or ""))
            err = str((resp or {}).get("error") or "")
            is_err = (
                bool(err)
                or "ERROR:" in body[:160]
                or "Encountered error" in body[:160]
            )

            if any(marker in body for marker in SPILL_MARKERS):
                stats["spills"] += 1

            if name == "call_mcp_tool":
                srv = str(args.get("ServerName") or "").strip()
                tname = str(args.get("ToolName") or "").strip()
                ia = unwrap_mcp_args(args)
                if srv == "mcp-roslyn":
                    stats["mcpCalls"] += 1
                    mcp_tool_counts[tname] += 1
                    if is_err:
                        stats["mcpErrors"] += 1
                    if "truncated at inline budget" in body or "budgetSkipped" in body:
                        stats["mcpTruncated"] += 1
                    if tname == "read":
                        view = str(ia.get("view") or "auto").lower()
                        tgt = str(ia.get("target") or "").split(":")[0].replace("\\", "/")
                        if is_code_path(tgt):
                            known_rel_code.add(norm_rel_tail(tgt))
                            if view in ("range", "content", "auto"):
                                read_range_turns[tgt].append(turn_idx)
                    elif tname in ("refactor", "cleanup", "verify"):
                        tgt = str(ia.get("target") or "").split(":")[0].replace("\\", "/")
                        if is_code_path(tgt):
                            known_rel_code.add(norm_rel_tail(tgt))
                    if tname in ("search", "workspace", "context", "read") and not is_err:
                        for m in code_path_re.findall(body):
                            if is_code_path(m):
                                known_rel_code.add(norm_rel_tail(m))
                elif srv == "fastsh" and tname in ("run", "run_batch"):
                    cmd = str(ia.get("cmd") or "") + " " + json.dumps(ia.get("cmds") or ia.get("jobs") or "")
                    if SHELL_BYPASS_RE.search(cmd):
                        stats["shellBuildBypasses"] += 1
                    if not is_err:
                        for m in code_path_re.findall(body):
                            if is_code_path(m):
                                known_rel_code.add(norm_rel_tail(m))
            elif name == "run_command":
                cmd = str(args.get("CommandLine") or "")
                if SHELL_BYPASS_RE.search(cmd):
                    stats["shellBuildBypasses"] += 1
                if not is_err:
                    for m in code_path_re.findall(body):
                        if is_code_path(m):
                            known_rel_code.add(norm_rel_tail(m))
            elif name == "read_file":
                p = str(args.get("Path") or args.get("AbsolutePath") or "")
                if is_code_path(p):
                    stats["codeReadFile"] += 1
                    known_abs_code.add(norm_abs_path(p))
            elif name == "write_file":
                p = str(args.get("Path") or args.get("TargetFile") or "")
                if is_code_path(p):
                    stats["codeWriteFile"] += 1
                    ap = norm_abs_path(p)
                    overwrite_flag = bool(args.get("Overwrite")) or bool(args.get("Append"))
                    seen_before = path_was_seen(ap, known_abs_code, known_rel_code)
                    if seen_before or (overwrite_flag and "Overwrote" in body):
                        stats["codeWriteOverwrite"] += 1
                    elif not overwrite_flag and not is_err:
                        stats["codeWriteNew"] += 1
                    elif seen_before:
                        stats["codeWriteOverwrite"] += 1
                    else:
                        stats["codeWriteNew"] += 1
                    known_abs_code.add(ap)
            elif name == "edit_file":
                p = str(args.get("Path") or "")
                if is_code_path(p):
                    stats["codeEditFile"] += 1
                    known_abs_code.add(norm_abs_path(p))

        turn_idx += 1
        i = j

    # Count multi-turn paging chains (>= 3 range/content reads on the same code file within 12 turns).
    paging_chains = 0
    for seq in read_range_turns.values():
        cur_len = 0
        prev = -999
        for t in seq:
            if t - prev <= 12:
                cur_len += 1
            else:
                if cur_len >= 3:
                    paging_chains += 1
                cur_len = 1
            prev = t
        if cur_len >= 3:
            paging_chains += 1
    stats["pagingChains"] = paging_chains
    stats["turns"] = turn_idx
    return {
        "stats": dict(stats),
        "mcpTools": dict(mcp_tool_counts),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="Audit Antigravity transcripts for mcp-roslyn friction & workarounds.")
    parser.add_argument("--brain-dir", type=Path, default=default_brain_dir())
    parser.add_argument("--telemetry-dir", type=Path, default=default_telemetry_dir())
    parser.add_argument("--since-hours", type=float, default=0.0, help="Only inspect transcripts modified in the last N hours (0 = all unseen).")
    parser.add_argument("--workspace-filter", type=str, default="", help="Only include transcripts whose first 32 KB mention this substring.")
    parser.add_argument("--reset-state", action="store_true", help="Ignore incremental watermark and re-audit matching transcripts.")
    parser.add_argument("--dry-run", action="store_true", help="Print summary without writing transcript_audit.jsonl or state.")
    args = parser.parse_args()

    if not args.brain_dir.is_dir():
        print(f"Brain directory not found: {args.brain_dir}", file=sys.stderr)
        return 1

    state_path = args.telemetry_dir / "audit_state.json"
    out_path = args.telemetry_dir / "transcript_audit.jsonl"

    seen: dict[str, float] = {}
    if not args.reset_state and state_path.exists():
        try:
            seen = json.loads(state_path.read_text(encoding="utf-8"))
        except Exception:
            seen = {}

    now_ts = datetime.datetime.now(datetime.timezone.utc).timestamp()
    min_mtime = (now_ts - args.since_hours * 3600.0) if args.since_hours > 0 else 0.0
    ws_needle = args.workspace_filter.strip().lower()

    agg = Counter()
    mcp_tools = Counter()
    audited_sessions = 0
    new_seen = dict(seen)

    for child in sorted(args.brain_dir.iterdir()):
        if not child.is_dir():
            continue
        logs = child / ".system_generated" / "logs"
        cand = logs / "transcript_full.jsonl"
        if not cand.exists():
            cand = logs / "transcript.jsonl"
        if not cand.exists():
            continue
        mtime = cand.stat().st_mtime
        if mtime < min_mtime:
            continue
        cid = child.name
        if not args.reset_state and seen.get(cid, 0.0) >= mtime:
            continue
        if ws_needle:
            try:
                head = cand.read_text(encoding="utf-8", errors="replace")[:32_768].lower()
            except Exception:
                continue
            if ws_needle not in head:
                continue

        res = audit_transcript(cand)
        for k, v in res["stats"].items():
            agg[k] += v
        for k, v in res["mcpTools"].items():
            mcp_tools[k] += v
        audited_sessions += 1
        new_seen[cid] = mtime

    if audited_sessions == 0:
        print("No new or modified transcripts to audit.")
        return 0

    record = {
        "ts": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "sessions": audited_sessions,
        "workspaceFilter": args.workspace_filter or "all",
        "turns": agg["turns"],
        "mcpCalls": agg["mcpCalls"],
        "mcpErrors": agg["mcpErrors"],
        "mcpTruncated": agg["mcpTruncated"],
        "spills": agg["spills"],
        "pagingChains": agg["pagingChains"],
        "codeReadFile": agg["codeReadFile"],
        "codeWriteFile": agg["codeWriteFile"],
        "codeWriteNew": agg["codeWriteNew"],
        "codeWriteOverwrite": agg["codeWriteOverwrite"],
        "codeEditFile": agg["codeEditFile"],
        "shellBuildBypasses": agg["shellBuildBypasses"],
        "mcpTools": dict(mcp_tools),
    }

    print(
        f"Audited {audited_sessions} session(s) ({record['turns']} turns): "
        f"mcp={record['mcpCalls']} (err={record['mcpErrors']}, trunc={record['mcpTruncated']}, "
        f"spills={record['spills']}, paging>=3={record['pagingChains']}) | "
        f"workarounds: read_file={record['codeReadFile']}, "
        f"write_file={record['codeWriteFile']}(new={record['codeWriteNew']},overwrite={record['codeWriteOverwrite']}), "
        f"edit_file={record['codeEditFile']}, shellBypass={record['shellBuildBypasses']}"
    )

    if not args.dry_run:
        args.telemetry_dir.mkdir(parents=True, exist_ok=True)
        with out_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(record, ensure_ascii=False) + "\n")
        state_path.write_text(json.dumps(new_seen, indent=2), encoding="utf-8")
        print(f"Wrote audit record to {out_path}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
