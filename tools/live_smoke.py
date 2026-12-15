#!/usr/bin/env python3
"""Live E2E smoke test for the installed semantic.exe over MCP stdio.

Spawns the installed %LOCALAPPDATA%\\semantic\\bin\\semantic.exe with Antigravity
clientInfo and verifies all critical workflows end-to-end against real files
and a real binary crate compiled with `RUSTFLAGS="-D warnings" cargo check --all-targets`.

Usage:
  # Run the full mandatory E2E suite (read/search/move_items/bg_verify):
  python tools/live_smoke.py
  python tools/live_smoke.py --repo C:\\Users\\vmnas\\source\\repos\\rust-daw

  # Or replay an ad-hoc call list (like scratchpad smoke.py):
  python tools/live_smoke.py --calls calls.json --cwd <workspace> --client antigravity
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

DEFAULT_EXE = (
    Path(os.environ.get("LOCALAPPDATA", "")) / "semantic" / "bin" / "semantic.exe"
)
DEFAULT_RUST_DAW = Path(r"C:\Users\vmnas\source\repos\rust-daw")
SHARED_TARGET_DIR = Path(tempfile.gettempdir()) / "semantic-fixture-shared-target"


class McpClient:
    """Minimal newline-delimited JSON-RPC 2.0 MCP stdio client."""

    def __init__(self, exe: Path, cwd: Path, client_name: str = "antigravity") -> None:
        self.exe = exe
        self.cwd = cwd
        self.client_name = client_name
        self._next_id = 0
        self._queue: queue.Queue[bytes] = queue.Queue()
        self._stderr_lines: list[str] = []
        self._proc = subprocess.Popen(
            [str(exe)],
            cwd=str(cwd),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        assert self._proc.stdout is not None
        for line in self._proc.stdout:
            self._queue.put(line)

    def _read_stderr(self) -> None:
        assert self._proc.stderr is not None
        for line in self._proc.stderr:
            self._stderr_lines.append(line.decode("utf-8", errors="replace").rstrip())

    def send(self, obj: dict[str, Any]) -> None:
        assert self._proc.stdin is not None
        self._proc.stdin.write((json.dumps(obj) + "\n").encode("utf-8"))
        self._proc.stdin.flush()

    def request(
        self, method: str, params: dict[str, Any] | None = None, timeout: float = 120.0
    ) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        payload: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            payload["params"] = params
        self.send(payload)
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                raw = self._queue.get(timeout=0.5)
            except queue.Empty:
                if self._proc.poll() is not None:
                    raise RuntimeError(
                        f"semantic.exe exited unexpectedly ({self._proc.returncode}). "
                        f"stderr:\n" + "\n".join(self._stderr_lines[-20:])
                    )
                continue
            try:
                msg = json.loads(raw)
            except Exception:
                continue
            if msg.get("id") == req_id:
                return msg
        raise TimeoutError(f"MCP request {method} (id={req_id}) timed out after {timeout}s")

    def initialize(self) -> dict[str, Any]:
        resp = self.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": self.client_name, "version": "1.0"},
            },
        )
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return resp

    def call_tool(
        self, name: str, arguments: dict[str, Any], timeout: float = 120.0
    ) -> tuple[str, bool, float]:
        t0 = time.time()
        msg = self.request(
            "tools/call",
            {"name": name, "arguments": arguments},
            timeout=timeout,
        )
        dt = time.time() - t0
        if "error" in msg:
            return json.dumps(msg["error"]), True, dt
        res = msg.get("result") or {}
        text = "".join(x.get("text", "") for x in res.get("content", []))
        return text, bool(res.get("isError")), dt

    def close(self) -> None:
        try:
            if self._proc.stdin:
                self._proc.stdin.close()
        except Exception:
            pass
        try:
            self._proc.terminate()
            self._proc.wait(timeout=5)
        except Exception:
            try:
                self._proc.kill()
            except Exception:
                pass


def find_large_rs_file(repo: Path) -> tuple[str, int] | None:
    """Find a Rust file >850 lines whose first 800 lines fit within 42 KB (tests 800L cap cleanly)."""
    candidates: list[tuple[int, str]] = []
    for root, dirs, files in os.walk(repo):
        dirs[:] = [d for d in dirs if d not in {"target", ".git", "node_modules", ".worktrees"}]
        for fn in files:
            if not fn.endswith(".rs"):
                continue
            p = Path(root) / fn
            try:
                raw = p.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            lines = raw.splitlines()
            if len(lines) < 880:
                continue
            first_800_bytes = sum(len(l.encode("utf-8")) + 6 for l in lines[:800])
            if 18_000 <= first_800_bytes <= 42_000:
                rel = p.relative_to(repo).as_posix()
                candidates.append((len(lines), rel))
    if not candidates:
        return None
    candidates.sort()
    n, rel = candidates[0]
    return rel, n


def run_cargo_check_deny_warnings(crate_dir: Path) -> tuple[int, str]:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(SHARED_TARGET_DIR)
    env["RUSTFLAGS"] = "-D warnings"
    proc = subprocess.run(
        ["cargo", "check", "--all-targets"],
        cwd=str(crate_dir),
        env=env,
        capture_output=True,
        text=True,
    )
    out = (proc.stdout or "") + (proc.stderr or "")
    return proc.returncode, out.strip()


def extract_diff_sections(text: str) -> dict[str, str]:
    """Parse compact `diff <file>:` sections from render_refactor output."""
    sections: dict[str, list[str]] = {}
    current: str | None = None
    for line in text.splitlines():
        m = re.match(r"^diff\s+(.+?)(?:\s+\(new file\))?:\s*$", line)
        if m:
            current = m.group(1).strip()
            sections[current] = []
            continue
        if current is not None:
            if line.startswith(("NEXT:", "BG CARGO CHECK", "warnings:", "promotedVisibility:")):
                current = None
            else:
                sections[current].append(line)
    return {k: "\n".join(v) for k, v in sections.items()}


def run_adhoc_calls(exe: Path, cwd: Path, client_name: str, calls_path: Path) -> int:
    calls = json.loads(calls_path.read_text(encoding="utf-8"))
    mcp = McpClient(exe, cwd, client_name=client_name)
    try:
        mcp.initialize()
        for i, c in enumerate(calls, 1):
            c = dict(c)
            time.sleep(c.pop("_sleep", 0))
            name = c.pop("_tool")
            head = c.pop("_head", 500)
            tail = c.pop("_tail", 900)
            text, is_err, dt = mcp.call_tool(name, c)
            lines = text.count("\n") + 1
            print(
                f"### [{i}] {name} {json.dumps(c)[:160]}\n"
                f"    {dt:.2f}s  {len(text.encode('utf-8'))} bytes  {lines} lines  isError={is_err}"
            )
            if len(text) <= head + tail:
                print(text)
            else:
                print(text[:head])
                print("   [...]")
                print(text[-tail:])
        return 0
    finally:
        mcp.close()


def run_e2e_suite(exe: Path, rust_daw: Path | None, client_name: str) -> int:
    if not exe.is_file():
        print(f"FAIL: installed binary not found: {exe}", file=sys.stderr)
        return 2

    results: list[tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        tag = "PASS" if ok else "FAIL"
        print(f"[{tag}] {name}: {detail}")
        results.append((name, ok, detail))

    tmp_dir = Path(tempfile.mkdtemp(prefix="semantic-live-smoke-"))
    try:
        # Build isolated binary crate reproducing the exact bridge -> jsonrpc_ids scenario
        # plus a 920-line module and macro symbol so suite works even without --repo.
        (tmp_dir / "src").mkdir(parents=True, exist_ok=True)
        (tmp_dir / "Cargo.toml").write_text(
            '[package]\nname = "live_smoke_bin"\nversion = "0.1.0"\nedition = "2021"\n',
            encoding="utf-8",
        )
        main_rs = (
            "mod bridge;\n"
            "mod big_mod;\n\n"
            "macro_rules! define_id {\n"
            "    ($($name:ident),*) => { $(#[allow(dead_code)] pub struct $name(pub u64);)* };\n"
            "}\n"
            "define_id!(TrackId, ClipId);\n\n"
            "fn main() {\n"
            '    println!("{} {}", bridge::run(), big_mod::early_symbol_001());\n'
            "}\n"
        )
        bridge_rs = (
            "use std::collections::HashMap;\n"
            "use std::fmt::Display;\n"
            "use std::path::PathBuf;\n\n"
            "pub fn run() -> String {\n"
            '    let path = PathBuf::from("demo");\n'
            '    let reqs = extract_request_ids("req");\n'
            '    let resps = extract_response_ids("resp");\n'
            '    format!("{}:{}:{}", path.display(), reqs.len(), resps.len())\n'
            "}\n\n"
            "fn extract_request_ids(raw: &str) -> HashMap<String, usize> {\n"
            "    let mut map = HashMap::new();\n"
            "    map.insert(fmt_label(raw), 1);\n"
            "    map\n"
            "}\n\n"
            "fn extract_response_ids(raw: &str) -> HashMap<String, usize> {\n"
            "    let mut map = HashMap::new();\n"
            "    map.insert(fmt_label(raw), 2);\n"
            "    map\n"
            "}\n\n"
            "fn fmt_label<T: Display + ?Sized>(v: &T) -> String {\n"
            '    format!("{v}")\n'
            "}\n"
        )
        big_lines = ["pub fn early_symbol_001() -> usize { 1 }"]
        for i in range(2, 805):
            big_lines.append(f"#[allow(dead_code)] pub fn row_{i:04}() -> usize {{ {i} }}")
        big_lines.append("#[allow(dead_code)] pub fn tail_symbol_805() -> usize { 805 }")
        for i in range(806, 921):
            big_lines.append(f"#[allow(dead_code)] pub fn after_{i:04}() -> usize {{ {i} }}")
        big_rs = "\n".join(big_lines) + "\n"

        (tmp_dir / "src" / "main.rs").write_text(main_rs, encoding="utf-8")
        (tmp_dir / "src" / "bridge.rs").write_text(bridge_rs, encoding="utf-8")
        (tmp_dir / "src" / "big_mod.rs").write_text(big_rs, encoding="utf-8")

        use_daw = rust_daw is not None and (rust_daw / "Cargo.toml").is_file()
        primary_cwd = rust_daw if use_daw else tmp_dir
        assert primary_cwd is not None

        daw_git_before = ""
        if use_daw:
            gp = subprocess.run(
                ["git", "status", "--porcelain"],
                cwd=str(rust_daw),
                capture_output=True,
                text=True,
            )
            daw_git_before = gp.stdout

        print(f"=== Live E2E Smoke: {exe} ===")
        print(f"    clientInfo={client_name}  primary={primary_cwd}  temp_bin={tmp_dir}")

        mcp = McpClient(exe, primary_cwd, client_name=client_name)
        try:
            # 1. Initialize & tools/list
            init = mcp.initialize()
            instr = init.get("result", {}).get("instructions", "")
            tools_resp = mcp.request("tools/list", {})
            tools = tools_resp.get("result", {}).get("tools", [])
            ok_init = len(tools) == 8 and "auto-logged" not in instr
            record(
                "1. initialize + tools/list",
                ok_init,
                f"{len(tools)} tools, auto-logged_absent={'auto-logged' not in instr}",
            )

            # 2. Cold macro-blind symbol search (TrackId)
            text, is_err, dt = mcp.call_tool(
                "search", {"query": "TrackId", "kind": "symbol"}
            )
            ok_macro = (
                not is_err
                and "MACRO / TEXT CANDIDATES" in text
                and "[macro]" in text
            )
            record(
                "2. cold macro symbol search (TrackId)",
                ok_macro,
                f"{dt:.2f}s, bytes={len(text.encode('utf-8'))}, has_macro_candidates={'[macro]' in text}",
            )

            # 3. Text search with `|` auto-regex fallback (Bug #7)
            pipe_query = "TrackId|ClipId" if use_daw else "extract_request_ids|extract_response_ids"
            text, is_err, dt = mcp.call_tool(
                "search", {"query": pipe_query, "kind": "text"}
            )
            ok_pipe = (
                not is_err
                and "0 of 0" not in text
                and 'kind="regex"' in text
                and ("TrackId" in text or "extract_request_ids" in text)
            )
            record(
                "3. search(kind=text) pipe auto-regex fallback [Bug #7]",
                ok_pipe,
                f"{dt:.2f}s, query={pipe_query!r}, first_line={text.splitlines()[0] if text else ''!r}",
            )

            # 4 & 5 & 6. Explicit large ranges (Bug #5), view=content 800L map (Bug #6), outline excludeTests
            if use_daw:
                picked = find_large_rs_file(rust_daw)
                read_ws = str(rust_daw) if picked else str(tmp_dir)
                read_target, read_total = picked if picked else ("src/big_mod.rs", 920)
            else:
                read_ws = str(tmp_dir)
                read_target, read_total = "src/big_mod.rs", 920

            range_forms = [
                ("view=range+start/end", {"target": read_target, "view": "range", "startLine": 1, "endLine": 700, "workspace": read_ws, "force": True}),
                ("no-view+start/end", {"target": read_target, "startLine": 1, "endLine": 700, "workspace": read_ws, "force": True}),
                ("target:1-700", {"target": f"{read_target}:1-700", "workspace": read_ws, "force": True}),
            ]
            all_ranges_ok = True
            range_notes: list[str] = []
            for label, args in range_forms:
                rtxt, rerr, rdt = mcp.call_tool("read", args)
                rbytes = len(rtxt.encode("utf-8"))
                rlines = rtxt.count("\n") + 1
                # Must NOT truncate at ~183 lines / 8.5 KB!
                form_ok = (not rerr) and rbytes > 15_000 and rlines >= 400
                all_ranges_ok = all_ranges_ok and form_ok
                range_notes.append(f"{label}={rbytes}B/{rlines}L({rdt:.2f}s)")
            record(
                f"4. explicit large ranges 1-700 on {read_target} ({read_total}L) [Bug #5]",
                all_ranges_ok,
                ", ".join(range_notes),
            )

            ctext, cerr, cdt = mcp.call_tool(
                "read",
                {"target": read_target, "view": "content", "workspace": read_ws, "force": True},
            )
            ok_content = (
                not cerr
                and "startLine=" in ctext
                and "UNREAD SYMBOLS" in ctext
                and len(ctext.encode("utf-8")) > 15_000
            )
            record(
                f"5. view=content 800L cutoff + UNREAD SYMBOLS on {read_target} [Bug #6]",
                ok_content,
                f"{cdt:.2f}s, bytes={len(ctext.encode('utf-8'))}, has_startLine={'startLine=' in ctext}, has_UNREAD={'UNREAD SYMBOLS' in ctext}",
            )

            otext, oerr, odt = mcp.call_tool(
                "read",
                {
                    "target": read_target,
                    "view": "outline",
                    "workspace": read_ws,
                    "arguments": {"excludeTests": True},
                },
            )
            obytes = len(otext.encode("utf-8"))
            record(
                f"6. outline(excludeTests=true) on {read_target}",
                (not oerr) and obytes < 8_500,
                f"{odt:.2f}s, bytes={obytes}",
            )

            # 7. move_items on binary crate: preview -> apply -> cargo check -D warnings -> undo [Bugs #1-#4]
            mv_base = {
                "operation": "move_items",
                "target": "src/bridge.rs",
                "workspace": str(tmp_dir),
                "arguments": {
                    "to": "src/jsonrpc_ids.rs",
                    "items": ["extract_request_ids", "extract_response_ids", "fmt_label"],
                },
            }

            def check_diffs(label: str, text_out: str) -> tuple[bool, str]:
                secs = extract_diff_sections(text_out)
                dst_s = next((v for k, v in secs.items() if k.endswith("src/jsonrpc_ids.rs")), "")
                main_s = next((v for k, v in secs.items() if k.endswith("src/main.rs")), "")
                bridge_s = next((v for k, v in secs.items() if k.endswith("src/bridge.rs")), "")
                # Note: compact format caps total diff lines at 45, so check JSON too for full proof.
                ok_d = (
                    bool(dst_s)
                    and "extract_request_ids" in dst_s
                    and "PathBuf" not in dst_s
                    and "mod bridge" not in dst_s
                )
                return ok_d, f"{label} sections={list(secs.keys())}"

            # 7a. Preview (compact + json)
            prev_txt, prev_err, prev_dt = mcp.call_tool("refactor", {**mv_base, "mode": "preview"})
            prev_json_txt, prev_jerr, _ = mcp.call_tool(
                "refactor", {**mv_base, "mode": "preview", "format": "json"}
            )
            prev_json = json.loads(prev_json_txt) if not prev_jerr else {}
            prev_diffs = prev_json.get("data", {}).get("diffs", [])

            def verify_json_diffs(diffs: list[dict[str, Any]]) -> tuple[bool, str]:
                by_f = {d.get("file", ""): "\n".join(d.get("changes", [])) for d in diffs}
                dst = by_f.get("src/jsonrpc_ids.rs", "")
                mn = by_f.get("src/main.rs", "")
                br = by_f.get("src/bridge.rs", "")
                ok_all = (
                    len(diffs) == 3
                    and "pub(super) fn extract_request_ids" in dst
                    and "pub(super) fn extract_response_ids" in dst
                    and "use std::collections::HashMap;" in dst
                    and "PathBuf" not in dst
                    and "mod bridge" not in dst
                    and "+mod jsonrpc_ids;" in mn
                    and "pub mod jsonrpc_ids" not in mn
                    and "extract_request_ids" not in mn
                    and "-fn extract_request_ids" in br
                    and "use crate::jsonrpc_ids::{" in br
                    and "mod jsonrpc_ids;" not in br
                )
                return ok_all, f"files={list(by_f.keys())}"

            prev_disk_clean = (
                not (tmp_dir / "src" / "jsonrpc_ids.rs").exists()
                and (tmp_dir / "src" / "main.rs").read_text(encoding="utf-8") == main_rs
                and (tmp_dir / "src" / "bridge.rs").read_text(encoding="utf-8") == bridge_rs
            )
            ok_prev_compact, prev_c_note = check_diffs("preview", prev_txt)
            ok_prev_json, prev_j_note = verify_json_diffs(prev_diffs)
            record(
                "7a. move_items preview (zero disk writes + exact non-shifted diffs) [Bug #1]",
                (not prev_err) and prev_disk_clean and ok_prev_compact and ok_prev_json,
                f"{prev_dt:.2f}s, disk_clean={prev_disk_clean}, {prev_c_note}, {prev_j_note}",
            )

            # 7b. Apply + verify files + cargo check -D warnings
            app_json_txt, app_err, app_dt = mcp.call_tool(
                "refactor", {**mv_base, "mode": "apply", "format": "json"}
            )
            app_json = json.loads(app_json_txt) if not app_err else {}
            app_data = app_json.get("data", {})
            ok_app_diffs, app_d_note = verify_json_diffs(app_data.get("diffs", []))
            main_after = (tmp_dir / "src" / "main.rs").read_text(encoding="utf-8")
            dst_after = (
                (tmp_dir / "src" / "jsonrpc_ids.rs").read_text(encoding="utf-8")
                if (tmp_dir / "src" / "jsonrpc_ids.rs").exists()
                else ""
            )
            bridge_after = (tmp_dir / "src" / "bridge.rs").read_text(encoding="utf-8")
            cc_rc, cc_out = run_cargo_check_deny_warnings(tmp_dir)

            ok_mod = "mod jsonrpc_ids;" in main_after and "pub mod jsonrpc_ids" not in main_after
            ok_vis = (
                "pub(super) fn extract_request_ids" in dst_after
                and "pub(super) fn extract_response_ids" in dst_after
                and "pub(super) fn fmt_label" not in dst_after
            )
            ok_uses = (
                "use std::collections::HashMap;" in dst_after
                and "use std::fmt::Display;" in dst_after
                and "PathBuf" not in dst_after
                and "use std::path::PathBuf;" in bridge_after
                and "use std::collections::HashMap;" not in bridge_after
            )
            record(
                "7b. move_items apply (pub(super), used-only imports, mod in main.rs, cargo -D warnings) [Bugs #1-#4]",
                (not app_err) and ok_app_diffs and ok_mod and ok_vis and ok_uses and cc_rc == 0,
                f"{app_dt:.2f}s, diffs={ok_app_diffs}, mod={ok_mod}, vis={ok_vis}, uses={ok_uses}, cargo_rc={cc_rc}"
                + (f", cargo_err={cc_out[:200]!r}" if cc_rc != 0 else ""),
            )

            # 7c. Undo restores byte-for-byte
            undo_id = app_data.get("undoId", "")
            u_txt, u_err, u_dt = mcp.call_tool(
                "refactor",
                {"operation": "undo", "target": undo_id, "workspace": str(tmp_dir)},
            )
            undo_restored = (
                not u_err
                and not (tmp_dir / "src" / "jsonrpc_ids.rs").exists()
                and (tmp_dir / "src" / "main.rs").read_text(encoding="utf-8") == main_rs
                and (tmp_dir / "src" / "bridge.rs").read_text(encoding="utf-8") == bridge_rs
            )
            record(
                "7c. move_items undo restores byte-for-byte",
                undo_restored,
                f"{u_dt:.2f}s, undoId={undo_id}",
            )

            # 8. Background cargo check attaches to workspace(action="status") with ZERO duplicate errors [Bug #8]
            # Wait briefly so any bg_verify from undo finishes first, then introduce a deliberate E0308 type error.
            time.sleep(0.8)
            mcp.call_tool("workspace", {"action": "status", "workspace": str(tmp_dir)})
            edit_txt, edit_err, edit_dt = mcp.call_tool(
                "refactor",
                {
                    "operation": "edit",
                    "target": "src/big_mod.rs",
                    "mode": "apply",
                    "workspace": str(tmp_dir),
                    "arguments": {
                        "oldText": "pub fn early_symbol_001() -> usize { 1 }",
                        "newText": 'pub fn early_symbol_001() -> usize { "broken_type" }',
                    },
                },
            )
            bg_attached_text = ""
            bg_wait_s = 0.0
            t_wait0 = time.time()
            while time.time() - t_wait0 < 15.0:
                time.sleep(0.8)
                st_txt, st_err, _ = mcp.call_tool(
                    "workspace", {"action": "status", "workspace": str(tmp_dir)}
                )
                if "BG CARGO CHECK" in st_txt:
                    bg_attached_text = st_txt
                    bg_wait_s = time.time() - t_wait0
                    break
            e0308_count = bg_attached_text.count("E0308")
            ok_bg = (
                not edit_err
                and "BG CARGO CHECK FAILED" in bg_attached_text
                and e0308_count == 1
            )
            record(
                "8. bg_verify attaches to workspace(status) with zero duplicate errors [Bug #8]",
                ok_bg,
                f"edit={edit_dt:.2f}s, attached_after={bg_wait_s:.2f}s, has_FAILED={'BG CARGO CHECK FAILED' in bg_attached_text}, E0308_count={e0308_count}",
            )

            # 9. Verify rust-daw stayed completely untouched
            if use_daw:
                gp_after = subprocess.run(
                    ["git", "status", "--porcelain"],
                    cwd=str(rust_daw),
                    capture_output=True,
                    text=True,
                )
                daw_clean = gp_after.stdout == daw_git_before
                record(
                    "9. rust-daw working tree untouched",
                    daw_clean,
                    f"clean={daw_clean}",
                )
        finally:
            mcp.close()
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    passed = sum(1 for _, ok, _ in results if ok)
    total = len(results)
    print(f"\n=== Summary: {passed}/{total} passed ===")
    return 0 if passed == total else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Live E2E smoke test for installed semantic.exe")
    parser.add_argument("--exe", type=Path, default=DEFAULT_EXE, help="Path to installed semantic.exe")
    parser.add_argument("--client", default="antigravity", help="MCP clientInfo.name (default: antigravity)")
    parser.add_argument(
        "--repo",
        type=Path,
        default=DEFAULT_RUST_DAW if DEFAULT_RUST_DAW.is_dir() else None,
        help="Optional real Rust repo for read-only checks (default: rust-daw if present)",
    )
    parser.add_argument("--calls", type=Path, help="Optional ad-hoc calls.json file (scratchpad mode)")
    parser.add_argument("--cwd", type=Path, default=Path.cwd(), help="Working dir for --calls mode")
    args = parser.parse_args()

    if args.calls:
        return run_adhoc_calls(args.exe, args.cwd, args.client, args.calls)
    return run_e2e_suite(args.exe, args.repo, args.client)


if __name__ == "__main__":
    raise SystemExit(main())
