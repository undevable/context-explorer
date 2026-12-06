#!/usr/bin/env python3
"""
End-to-end context quality & performance evaluation harness for `cx` (`cx mcp`).
Compares `explore_codebase` output against known ground-truth symbols and files
on the `context-explorer` repository.
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent

TASKS = [
    {
        "id": "T1",
        "name": "QueueGuard cancellation leak (no keywords)",
        "input": {
            "intent": "Fix bug where cancelled explore_codebase requests leak queued_requests and permanently trigger QueueTimeout",
            "task_type": "bugfix",
            "token_budget": 5000,
        },
        "expected_symbols": [
            "crates/cx-engine/src/scheduler.rs::EngineService::explore_codebase",
        ],
        "expected_files": [
            "crates/cx-engine/src/scheduler.rs",
        ],
    },
    {
        "id": "T2",
        "name": "BM25S delta IDF parity (with keywords)",
        "input": {
            "intent": "Explain how BM25S delta index avoids IDF penalty compared to base index",
            "keywords_or_symbols": ["compile_with_corpus_stats", "search_layered"],
            "task_type": "explain",
            "token_budget": 5000,
        },
        "expected_symbols": [
            "crates/cx-index/src/lexical.rs::LexicalIndex::compile_with_corpus_stats",
            "crates/cx-index/src/lexical.rs::LexicalIndex::search_layered",
        ],
        "expected_files": [
            "crates/cx-index/src/lexical.rs",
        ],
    },
    {
        "id": "T3",
        "name": "Secret exclusions case-insensitivity (scope_hints)",
        "input": {
            "intent": "Add a new secret exclusion pattern and ensure case-insensitive matching on macOS",
            "scope_hints": ["crates/cx-core"],
            "task_type": "feature",
            "token_budget": 5000,
        },
        "expected_symbols": [
            "crates/cx-core/src/exclusions.rs::ExclusionFilter::is_excluded_path",
            "crates/cx-core/src/exclusions.rs::build_globset",
        ],
        "expected_files": [
            "crates/cx-core/src/exclusions.rs",
        ],
    },
    {
        "id": "T4",
        "name": "Detached cxd spawn & ENGINE_UNAVAILABLE fallback (no hints)",
        "input": {
            "intent": "Prevent cx mcp bridge from killing cxd when parent process group receives SIGINT and handle ENGINE_UNAVAILABLE fallback",
            "task_type": "bugfix",
            "token_budget": 5000,
        },
        "expected_symbols": [
            "crates/cx-cli/src/bridge.rs::ensure_daemon_started",
            "crates/cx-cli/src/bridge.rs::run_mcp_bridge",
            "crates/cx-cli/src/bridge.rs::emit_engine_unavailable",
        ],
        "expected_files": [
            "crates/cx-cli/src/bridge.rs",
        ],
    },
    {
        "id": "T5",
        "name": "Non-destructive DI disambiguation packing (no hints)",
        "input": {
            "intent": "Change how non-destructive DI disambiguation packs interface implementations into token budget",
            "task_type": "refactor",
            "token_budget": 5000,
        },
        "expected_symbols": [
            "crates/cx-engine/src/assembler.rs::ContextAssembler::assemble",
        ],
        "expected_files": [
            "crates/cx-engine/src/assembler.rs",
        ],
    },
]


def est_tokens(text: str) -> int:
    return (len(text) * 10 + 32) // 33


def main() -> int:
    proc = subprocess.Popen(
        ["cx", "mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    def rpc(method: str, params: dict, req_id: int) -> dict:
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
        proc.stdin.write(json.dumps(payload) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError("cx mcp closed stdout unexpectedly")
        return json.loads(line)

    rpc("initialize", {}, 1)
    # Small pause so warmup_on_start can finish if model was unloaded.
    time.sleep(1.0)

    total_expected = 0
    total_any_hits = 0
    total_full_hits = 0
    latencies = []
    token_ratios = []
    full_mode_count = 0

    for idx, task in enumerate(TASKS, start=2):
        args = dict(task["input"])
        args["workspace_root"] = str(REPO)
        t0 = time.time()
        resp = rpc("tools/call", {"name": "explore_codebase", "arguments": args}, idx)
        wall_ms = int((time.time() - t0) * 1000)

        result = resp["result"]
        if result.get("isError"):
            print(f"[{task['id']}] ERROR: {result}")
            continue

        out = json.loads(result["content"][0]["text"])
        stats = out["stats"]
        blocks = out["blocks"]
        by_sym = {b["symbol_id"]: b for b in blocks}

        baseline_tokens = sum(
            est_tokens((REPO / f).read_text()) for f in task["expected_files"]
        )
        ratio = stats["estimated_tokens"] / max(1, baseline_tokens)
        token_ratios.append(ratio)
        latencies.append(stats["latency_ms"])
        if not stats["degraded"]:
            full_mode_count += 1

        print(f"\n=== {task['id']}: {task['name']} ===")
        print(
            f"  degraded={stats['degraded']} ({stats['degraded_reason']}) | "
            f"scored={stats['scored']}/{stats['candidates']} | widened={stats['widened_query']} | "
            f"latency={stats['latency_ms']}ms (wall={wall_ms}ms) | "
            f"tokens={stats['estimated_tokens']} vs full-file={baseline_tokens} ({ratio:.2f}x)"
        )
        if out.get("low_confidence_hint"):
            print(f"  low_confidence_hint: {out['low_confidence_hint']['message']}")

        print("  Ground-truth symbols:")
        for sym in task["expected_symbols"]:
            total_expected += 1
            b = by_sym.get(sym)
            if b is None:
                status = "MISSED"
            elif b["level"] == "full":
                status = f"FULL (p_full={b['p_full']:.3f})"
                total_any_hits += 1
                total_full_hits += 1
            else:
                status = f"SKELETON (p_full={b['p_full']:.3f})"
                total_any_hits += 1
            print(f"    - {sym}: {status}")

        print(f"  Returned top 6 of {len(blocks)} blocks:")
        for b in blocks[:6]:
            print(
                f"    * {b['symbol_id']} [{b['level']}] "
                f"p_full={b['p_full']:.3f} lines={b['line_range']} pinned={b['pinned']}"
            )

    proc.stdin.close()
    proc.wait(timeout=5)

    n = len(TASKS)
    avg_lat = sum(latencies) / max(1, len(latencies))
    avg_ratio = sum(token_ratios) / max(1, len(token_ratios))
    print("\n=== SUMMARY ===")
    print(f"Tasks: {n} | Full-mode (non-degraded): {full_mode_count}/{n}")
    print(f"Avg latency: {avg_lat:.0f}ms (min={min(latencies)}ms, max={max(latencies)}ms)")
    print(f"Ground-truth recall (any level): {total_any_hits}/{total_expected} ({100*total_any_hits/max(1,total_expected):.1f}%)")
    print(f"Ground-truth recall (FULL level): {total_full_hits}/{total_expected} ({100*total_full_hits/max(1,total_expected):.1f}%)")
    print(f"Avg tokens vs full-file baseline: {avg_ratio:.2f}x")
    return 0


if __name__ == "__main__":
    sys.exit(main())
