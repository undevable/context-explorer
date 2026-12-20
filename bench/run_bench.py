#!/usr/bin/env python3
"""
Reproducible token-savings and retrieval-accuracy benchmark for `cx` (`context-explorer`).

Compares `cx` (`explore_codebase`) against two baselines on ground-truth task suites:
  1. `grep_read`: Simulated coding agent running keyword search + reading top-K full files.
  2. `oracle_files`: Lower-bound full-file baseline assuming the agent already knew the exact
     ground-truth files and read them in full.

Metrics reported per task and aggregated across the suite:
  - Symbol Recall (Any / Full level)
  - File Recall & File Precision
  - MRR (Mean Reciprocal Rank of first ground-truth symbol)
  - Token Savings % vs `grep_read` and vs `oracle_files`
  - Latency (avg / p50 / p95 ms), Tool Calls, and Degraded Rate (%)
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent

STOPWORDS = {
    "a", "an", "and", "are", "as", "at", "be", "by", "do", "does", "for", "from",
    "how", "in", "into", "is", "it", "new", "not", "of", "on", "or", "that", "the",
    "this", "to", "where", "which", "with", "when", "why", "what", "add", "fix",
    "bug", "change", "explain", "inspect", "refactor", "update", "implement", "prevent",
    "ensure", "against", "during", "files", "file", "code", "work", "works",
}

SKIP_DIRS = {
    ".git", "target", "node_modules", "dist", "build", ".next", "__pycache__",
    ".venv", "venv", "vendor", ".idea", ".vscode",
}

CODE_EXTS = {
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".java",
    ".c", ".h", ".cpp", ".cc", ".hpp", ".swift", ".kt", ".rb", ".php", ".cs",
}


def make_token_counter(mode: str):
    if mode == "tiktoken":
        try:
            import tiktoken  # type: ignore

            enc = tiktoken.get_encoding("cl100k_base")
            return lambda s: len(enc.encode(s, disallowed_special=()))
        except Exception as e:
            print(f"[warn] tiktoken unavailable ({e}); falling back to est", file=sys.stderr)
    # Matches cx-core::hash::estimate_tokens (~3.3 chars/token)
    return lambda s: (len(s) * 10 + 32) // 33


def extract_query_terms(intent: str, keywords: list[str]) -> list[str]:
    terms: list[str] = []
    seen: set[str] = set()
    for kw in keywords:
        t = kw.strip().lower()
        if len(t) >= 2 and t not in seen:
            seen.add(t)
            terms.append(t)
    for tok in re.findall(r"[A-Za-z_][A-Za-z0-9_]{1,}", intent):
        t = tok.lower()
        if len(t) >= 3 and t not in STOPWORDS and t not in seen:
            seen.add(t)
            terms.append(t)
    return terms


def iter_source_files(repo: Path) -> list[Path]:
    out: list[Path] = []
    for root, dirs, files in os.walk(repo):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS and not d.startswith(".")]
        for fname in files:
            p = Path(root) / fname
            if p.suffix.lower() in CODE_EXTS:
                out.append(p)
    out.sort()
    return out


def run_grep_read_baseline(
    repo: Path,
    source_files: list[Path],
    terms: list[str],
    expected_files: list[str],
    top_k: int,
    count_tokens,
) -> dict[str, Any]:
    """
    Simulate an agent doing keyword grep over source files and reading top-K matching files.
    Scores each file by distinct query-term hits + capped term frequency.
    """
    scored: list[tuple[float, str, int, int]] = []
    grep_output_lines = 0
    for path in source_files:
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        low = text.lower()
        distinct = 0
        freq = 0
        for t in terms:
            c = low.count(t)
            if c > 0:
                distinct += 1
                freq += min(c, 8)
        if distinct > 0:
            rel = path.relative_to(repo).as_posix()
            scored.append((distinct * 3.0 + math.log1p(freq), rel, count_tokens(text), len(text)))
            grep_output_lines += min(distinct * 2, 10)

    scored.sort(key=lambda x: (-x[0], x[1]))
    chosen = scored[:top_k]
    chosen_files = [rel for _, rel, _, _ in chosen]
    # Include modest grep listing overhead (~14 tokens/line, capped at 40 lines).
    grep_tokens = min(grep_output_lines, 40) * 14
    read_tokens = sum(toks for _, _, toks, _ in chosen)
    total_tokens = grep_tokens + read_tokens

    exp_set = set(expected_files)
    file_hits = sum(1 for f in exp_set if f in chosen_files)
    file_recall = file_hits / max(1, len(exp_set))
    return {
        "tokens": total_tokens,
        "tool_calls": 1 + len(chosen),
        "files_read": chosen_files,
        "file_recall": file_recall,
    }


def resolve_cx_binaries(cx_arg: str | None, cxd_arg: str | None) -> tuple[str, str | None]:
    if cx_arg:
        cx_bin = cx_arg
    else:
        rel_cx = REPO_ROOT / "target" / "release" / "cx"
        dbg_cx = REPO_ROOT / "target" / "debug" / "cx"
        if rel_cx.exists():
            cx_bin = str(rel_cx)
        elif dbg_cx.exists():
            cx_bin = str(dbg_cx)
        elif shutil.which("cx"):
            cx_bin = shutil.which("cx") or "cx"
        else:
            raise RuntimeError("Could not find `cx` binary. Run `cargo build --release --workspace` first.")

    if cxd_arg:
        cxd_bin = cxd_arg
    else:
        cand = Path(cx_bin).with_name("cxd")
        cxd_bin = str(cand) if cand.exists() else shutil.which("cxd")

    return cx_bin, cxd_bin


def prepare_workspace(suite: dict[str, Any], suite_path: Path, clone_dir: Path) -> Path:
    if suite.get("workspace") == "self":
        return REPO_ROOT
    if suite.get("workspace"):
        return (suite_path.parent / suite["workspace"]).resolve()
    repo_url = suite.get("repo_url")
    if not repo_url:
        raise ValueError(f"Suite {suite_path} must define either `workspace` or `repo_url`")
    slug = suite.get("name") or Path(repo_url).stem
    target = clone_dir / slug
    if not (target / ".git").exists():
        target.parent.mkdir(parents=True, exist_ok=True)
        print(f"[setup] Cloning {repo_url} -> {target} ...", file=sys.stderr)
        subprocess.run(
            ["git", "clone", "--depth", "1", "--quiet", repo_url, str(target)],
            check=True,
        )
    return target.resolve()


def percentile(values: list[int], pct: float) -> int:
    if not values:
        return 0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(math.ceil((pct / 100.0) * len(s))) - 1))
    return s[idx]


def run_suite(
    suite_path: Path,
    cx_bin: str,
    cxd_bin: str | None,
    config_path: str | None,
    clone_dir: Path,
    grep_top_k: int,
    count_tokens,
    deadline_ms: int,
    backend_override: str | None,
) -> dict[str, Any]:
    suite = json.loads(suite_path.read_text(encoding="utf-8"))
    ws = prepare_workspace(suite, suite_path, clone_dir)
    source_files = iter_source_files(ws)
    repo_total_tokens = sum(
        count_tokens(p.read_text(encoding="utf-8", errors="ignore")) for p in source_files
    )

    tmp_dir: Path | None = None
    effective_cfg = config_path
    if effective_cfg is None:
        # Build an isolated temporary config allowing `ws` so running the benchmark
        # does not collide with any existing user daemon or config.
        tmp_dir = Path(tempfile.mkdtemp(prefix="cx-bench-"))
        sock_path = tmp_dir / "sock" / "cxd.sock"
        backend = backend_override or os.environ.get("CX_MODEL_BACKEND", "ollama")
        url = os.environ.get("CX_MODEL_URL", "http://127.0.0.1:11434")
        model = os.environ.get("CX_MODEL_NAME", "clef-flash:latest")
        cfg_file = tmp_dir / "config.yaml"
        cfg_file.write_text(
            f"""daemon:
  socket: {sock_path}
  idle_exit: 5m
  worktree_idle_evict: 10m
workspaces:
  allow:
    - {ws.parent}
model:
  backend: {backend}
  url: {url}
  model: {model}
  warmup_on_start: false
limits:
  deadline_ms: {deadline_ms}
  default_token_budget: 6000
  client_max_output_tokens: 20000
  max_concurrent_model_requests: 2
index:
  extra_ignore_file: .cxignore
  max_file_bytes: 1048576
lsp:
  enabled: false
""",
            encoding="utf-8",
        )
        effective_cfg = str(cfg_file)

    cmd = [cx_bin, "--config", effective_cfg, "mcp"]
    if cxd_bin:
        cmd.extend(["--daemon-bin", cxd_bin])

    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=os.environ.copy(),
    )

    req_id = 0

    def rpc(method: str, params: dict[str, Any]) -> tuple[dict[str, Any], int]:
        nonlocal req_id
        req_id += 1
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
        t0 = time.perf_counter()
        assert proc.stdin is not None and proc.stdout is not None
        proc.stdin.write(json.dumps(payload) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        wall_ms = int((time.perf_counter() - t0) * 1000)
        if not line:
            err = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"cx mcp closed stdout unexpectedly: {err}")
        return json.loads(line), wall_ms

    try:
        rpc("initialize", {})
        # Warm index once via workspace_overview so task latencies reflect warm-index queries.
        _, cold_index_ms = rpc(
            "tools/call",
            {
                "name": "workspace_overview",
                "arguments": {"workspace_root": str(ws), "max_depth": 2, "max_entries": 20},
            },
        )

        task_results: list[dict[str, Any]] = []
        for task in suite["tasks"]:
            args = dict(task["input"])
            args["workspace_root"] = str(ws)
            resp, wall_ms = rpc(
                "tools/call",
                {"name": "explore_codebase", "arguments": args},
            )
            res = resp["result"]
            if res.get("isError"):
                raise RuntimeError(f"Task {task['id']} returned MCP error: {res}")

            out = json.loads(res["content"][0]["text"])
            stats = out["stats"]
            blocks = out["blocks"]

            by_sym = {b["symbol_id"]: b for b in blocks}
            returned_files = []
            seen_rf: set[str] = set()
            for b in blocks:
                fp = b["file_path"]
                if fp not in seen_rf:
                    seen_rf.add(fp)
                    returned_files.append(fp)

            expected_syms: list[str] = task["expected_symbols"]
            expected_files: list[str] = task["expected_files"]
            exp_sym_set = set(expected_syms)
            exp_file_set = set(expected_files)

            sym_any = sum(1 for s in expected_syms if s in by_sym)
            sym_full = sum(1 for s in expected_syms if s in by_sym and by_sym[s]["level"] == "full")
            file_hits = sum(1 for f in exp_file_set if f in seen_rf)
            file_prec = sum(1 for f in seen_rf if f in exp_file_set) / max(1, len(seen_rf))

            # MRR of first ground-truth symbol in ranked blocks
            rr = 0.0
            for rank_idx, b in enumerate(blocks, start=1):
                if b["symbol_id"] in exp_sym_set:
                    rr = 1.0 / rank_idx
                    break

            oracle_tokens = 0
            for rel_f in expected_files:
                p = ws / rel_f
                if p.exists():
                    oracle_tokens += count_tokens(p.read_text(encoding="utf-8", errors="ignore"))

            terms = extract_query_terms(
                task["input"].get("intent", ""),
                task["input"].get("keywords_or_symbols", []),
            )
            grep_base = run_grep_read_baseline(
                ws, source_files, terms, expected_files, grep_top_k, count_tokens
            )

            cx_tokens = stats["estimated_tokens"]
            save_vs_grep = (
                100.0 * (1.0 - cx_tokens / grep_base["tokens"])
                if grep_base["tokens"] > 0
                else 0.0
            )
            save_vs_oracle = (
                100.0 * (1.0 - cx_tokens / oracle_tokens) if oracle_tokens > 0 else 0.0
            )

            task_results.append(
                {
                    "id": task["id"],
                    "name": task["name"],
                    "task_type": task["input"].get("task_type", "explain"),
                    "latency_ms": stats["latency_ms"],
                    "wall_ms": wall_ms,
                    "degraded": stats["degraded"],
                    "exact_lookup": stats.get("exact_lookup", False),
                    "scored": stats["scored"],
                    "degraded_reason": stats["degraded_reason"],
                    "cx_tokens": cx_tokens,
                    "grep_tokens": grep_base["tokens"],
                    "grep_tool_calls": grep_base["tool_calls"],
                    "grep_file_recall": grep_base["file_recall"],
                    "oracle_tokens": oracle_tokens,
                    "savings_vs_grep_pct": round(save_vs_grep, 1),
                    "savings_vs_oracle_pct": round(save_vs_oracle, 1),
                    "sym_any_hits": sym_any,
                    "sym_full_hits": sym_full,
                    "sym_total": len(expected_syms),
                    "file_hits": file_hits,
                    "file_total": len(exp_file_set),
                    "file_precision": round(file_prec, 3),
                    "mrr": round(rr, 3),
                    "returned_blocks": len(blocks),
                    "top3": [
                        f"{b['symbol_id']} [{b['level']}] ({b['p_full']:.2f})"
                        for b in blocks[:3]
                    ],
                }
            )
    finally:
        if proc.stdin:
            proc.stdin.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        if tmp_dir is not None:
            subprocess.run(
                [cx_bin, "--config", effective_cfg, "shutdown"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            shutil.rmtree(tmp_dir, ignore_errors=True)

    tot_sym = sum(r["sym_total"] for r in task_results)
    tot_sym_any = sum(r["sym_any_hits"] for r in task_results)
    tot_sym_full = sum(r["sym_full_hits"] for r in task_results)
    tot_file = sum(r["file_total"] for r in task_results)
    tot_file_hits = sum(r["file_hits"] for r in task_results)
    tot_cx_tok = sum(r["cx_tokens"] for r in task_results)
    tot_grep_tok = sum(r["grep_tokens"] for r in task_results)
    tot_oracle_tok = sum(r["oracle_tokens"] for r in task_results)
    lats = [r["latency_ms"] for r in task_results]
    degraded_n = sum(1 for r in task_results if r["degraded"])
    n = max(1, len(task_results))

    summary = {
        "suite": suite["name"],
        "workspace": str(ws),
        "source_files": len(source_files),
        "repo_total_tokens": repo_total_tokens,
        "cold_index_ms": cold_index_ms,
        "tasks": len(task_results),
        "symbol_recall_any_pct": round(100.0 * tot_sym_any / max(1, tot_sym), 1),
        "symbol_recall_full_pct": round(100.0 * tot_sym_full / max(1, tot_sym), 1),
        "file_recall_pct": round(100.0 * tot_file_hits / max(1, tot_file), 1),
        "grep_file_recall_pct": round(
            100.0 * sum(r["grep_file_recall"] for r in task_results) / n, 1
        ),
        "avg_mrr": round(sum(r["mrr"] for r in task_results) / n, 3),
        "avg_cx_tokens": round(tot_cx_tok / n),
        "avg_grep_tokens": round(tot_grep_tok / n),
        "avg_oracle_tokens": round(tot_oracle_tok / n),
        "token_savings_vs_grep_pct": round(
            100.0 * (1.0 - tot_cx_tok / max(1, tot_grep_tok)), 1
        ),
        "token_savings_vs_oracle_pct": round(
            100.0 * (1.0 - tot_cx_tok / max(1, tot_oracle_tok)), 1
        ),
        "repo_compression_x": round(repo_total_tokens / max(1, tot_cx_tok / n), 1),
        "avg_latency_ms": round(sum(lats) / n),
        "p50_latency_ms": percentile(lats, 50),
        "p95_latency_ms": percentile(lats, 95),
        "degraded_rate_pct": round(100.0 * degraded_n / n, 1),
    }
    return {"summary": summary, "tasks": task_results}


def format_markdown(reports: list[dict[str, Any]]) -> str:
    lines: list[str] = []
    lines.append("## Benchmark Summary\n")
    lines.append(
        "| Suite | Tasks | Sym Recall (Any / Full) | File Recall (`cx` vs `grep+read`) | MRR | Avg Tokens (`cx` vs `grep+read` / `oracle`) | Token Savings vs `grep+read` | Latency (avg / p95) | Degraded |"
    )
    lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for rep in reports:
        s = rep["summary"]
        lines.append(
            f"| `{s['suite']}` | {s['tasks']} | "
            f"{s['symbol_recall_any_pct']}% / {s['symbol_recall_full_pct']}% | "
            f"{s['file_recall_pct']}% vs {s['grep_file_recall_pct']}% | "
            f"{s['avg_mrr']:.2f} | "
            f"{s['avg_cx_tokens']:,} vs {s['avg_grep_tokens']:,} / {s['avg_oracle_tokens']:,} | "
            f"**{s['token_savings_vs_grep_pct']:+.1f}%** | "
            f"{s['avg_latency_ms']}ms / {s['p95_latency_ms']}ms | "
            f"{s['degraded_rate_pct']}% |"
        )

    for rep in reports:
        s = rep["summary"]
        lines.append(
            f"\n### Suite: `{s['suite']}` ({s['source_files']} code files, "
            f"{s['repo_total_tokens']:,} repo tokens, cold index {s['cold_index_ms']}ms, "
            f"{s['repo_compression_x']}x repo compression)\n"
        )
        lines.append(
            "| ID | Task | Sym (Any/Full) | File | MRR | `cx` tok | `grep+read` tok | Savings | Latency |"
        )
        lines.append("|---|---|---:|---:|---:|---:|---:|---:|---:|")
        for t in rep["tasks"]:
            lines.append(
                f"| {t['id']} | {t['name']} | "
                f"{t['sym_any_hits']}/{t['sym_total']} ({t['sym_full_hits']} full) | "
                f"{t['file_hits']}/{t['file_total']} | "
                f"{t['mrr']:.2f} | "
                f"{t['cx_tokens']:,} | {t['grep_tokens']:,} | "
                f"{t['savings_vs_grep_pct']:+.1f}% | {t['latency_ms']}ms |"
            )
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description="Benchmark cx token savings and retrieval accuracy")
    ap.add_argument(
        "--suite",
        action="append",
        help="Path to suite JSON (repeatable). Defaults to all bench/suites/*.json",
    )
    ap.add_argument("--cx", help="Path to cx binary (auto-detected if omitted)")
    ap.add_argument("--cxd", help="Path to cxd binary (auto-detected if omitted)")
    ap.add_argument("--config", help="Path to cx YAML config (uses isolated temp config if omitted)")
    ap.add_argument(
        "--backend",
        help="Override model.backend in temp config (ollama|remote|mock|sglang|vllm)",
    )
    ap.add_argument("--deadline-ms", type=int, default=8000, help="Per-query deadline_ms (default: 8000)")
    ap.add_argument("--grep-top-k", type=int, default=5, help="Top-K files read by grep_read baseline (default: 5)")
    ap.add_argument(
        "--tokenizer",
        choices=["est", "tiktoken"],
        default="est",
        help="Token counter: est (~3.3 chars/tok, matches cx) or tiktoken",
    )
    ap.add_argument(
        "--clone-dir",
        default="/tmp/cx-bench-repos",
        help="Directory for auto-cloned external benchmark repos",
    )
    ap.add_argument("--json-out", help="Write raw JSON results to this file")
    ap.add_argument("--md-out", help="Write Markdown report to this file")
    args = ap.parse_args()

    cx_bin, cxd_bin = resolve_cx_binaries(args.cx, args.cxd)
    count_tokens = make_token_counter(args.tokenizer)
    clone_dir = Path(args.clone_dir)

    if args.suite:
        suite_paths = [Path(s).resolve() for s in args.suite]
    else:
        suite_paths = sorted((REPO_ROOT / "bench" / "suites").glob("*.json"))

    if not suite_paths:
        print("No benchmark suites found.", file=sys.stderr)
        return 1

    reports = []
    for sp in suite_paths:
        print(f"[bench] Running suite {sp.name} ...", file=sys.stderr)
        reports.append(
            run_suite(
                sp,
                cx_bin=cx_bin,
                cxd_bin=cxd_bin,
                config_path=args.config,
                clone_dir=clone_dir,
                grep_top_k=args.grep_top_k,
                count_tokens=count_tokens,
                deadline_ms=args.deadline_ms,
                backend_override=args.backend,
            )
        )

    md = format_markdown(reports)
    print(md)
    if args.md_out:
        Path(args.md_out).write_text(md, encoding="utf-8")
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(reports, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
