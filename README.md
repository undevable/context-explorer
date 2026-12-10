# `cx` (`context-explorer`)

[![Rust](https://img.shields.io/badge/rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![CI](https://github.com/thuupx/context-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/thuupx/context-explorer/actions/workflows/ci.yml)
[![License: PolyForm Noncommercial](https://img.shields.io/badge/license-PolyForm%20Noncommercial%201.0.0-red.svg)](LICENSE.md)
[![MCP](https://img.shields.io/badge/MCP-stdio%20server-8A2BE2)](https://modelcontextprotocol.io/)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey)](#quick-start)
[![Languages](https://img.shields.io/badge/languages-Rust%20%7C%20TS%2FJS%20%7C%20Python%20%7C%20Go%20%7C%20Java-success)](#workspace-layout)
[![Lexical](https://img.shields.io/badge/lexical-BM25S-informational)](crates/cx-index/src/lexical.rs)
[![Token savings](https://img.shields.io/badge/token%20savings-88%25--98%25%20vs%20grep%2Bread-brightgreen)](#benchmarks)
[![Latency](https://img.shields.io/badge/avg%20latency-%3C1s-brightgreen)](#benchmarks)

Local code context engine for coding agents (Claude Code, Zed, `dsh`, ...). Answers *"Given this task, which code in this workspace matters, and how much of it do I need to see?"* in a single MCP call, returning exact code blocks read from disk as `full` or `skeleton` within a token budget.

See [docs/architecture.md](docs/architecture.md) for the v1 architecture design and [AGENTS.md](AGENTS.md) for the contributor/agent reference.

## Workspace Layout

- `crates/cx-core` — Block & Symbol ID data model, LF/indent-normalised `block_hash`, YAML config, allowlist/`realpath` security, secret/generated exclusions, MCP & bridge protocol contracts, metrics.
- `crates/cx-index` — Tree-sitter parsers (Rust, TypeScript/TSX, JavaScript, Python, Go, Java), non-code chunkers (Markdown, YAML/JSON/TOML, SQL, Dockerfile, overlapping windows), content-addressed block store, layered base+delta **BM25S** eager sparse lexical index with tombstones, code graph (imports, calls, interface→impls, DI bindings, hub centrality), Git co-change miner, and debounced file watcher.
- `crates/cx-engine` — Query normalizer, multi-signal candidate retriever (weighted RRF, exact-symbol pinning, body-match bypass), backend-neutral `DecisionModelPort` (Ollama `/v1/systemone`, remote `/v1/systemone`, SGLang, vLLM, Mock), coarse-to-fine relevance engine, optional deadline-bounded `LspManager` (`rust-analyzer`, `gopls`, `clangd`, etc.), context assembler (LSP + `called_by` + related definitions, non-destructive DI groups, conservative budget packing, exact disk reads), symbol resolver (`unchanged`/`modified`/`moved`/`ambiguous`/`deleted`), and deadline-aware scheduler with degraded fallback & shared cache.
- `crates/cx-daemon` (`cxd`) - Single per-machine engine daemon over a user-only Unix domain socket (`0700`/`0600` + peer UID check).
- `crates/cx-cli` (`cx`) - Stateless `cx mcp` stdio bridge with start-lock auto-spawn, protocol handshake, upgrade restart, crash retry, plus `status`, `shutdown`, and `config-init`.

## Build & Test

```bash
cargo build --workspace
cargo test --workspace
```

## Quick Start

1. Initialize config and add your workspace roots to `workspaces.allow`:
   ```bash
   cargo run -p cx-cli -- config-init
   ```
   See `config.example.yaml` for all options.
2. Register `cx mcp` as an MCP stdio server in your agent client (Claude Code, Zed, etc.). The bridge starts `cxd` on demand.

## Benchmarks (Token Savings & Accuracy)

The `bench/` directory contains a zero-dependency benchmark harness (`bench/run_bench.py`) and ground-truth task suites (`bench/suites/*.json`) to evaluate both **context compression (token savings)** and **retrieval accuracy**.

### Methodology

Each task provides an engineering `intent`, `task_type`, and ground-truth `expected_symbols` / `expected_files`. `bench/run_bench.py` runs each task through `cx mcp` (`explore_codebase`) and compares it against two reproducible baselines on the same repository:

1. **`grep+read` (realistic agent baseline):** Simulates a coding agent running keyword search over source files and reading the top-K matching files in full (`--grep-top-k 5`, `1 grep + 5 reads = 6 tool calls` vs `1` MCP call for `cx`).
2. **`oracle_files` (lower-bound full-file baseline):** Assumes an omniscient agent already knew the exact `expected_files` and read them in full with zero wasted reads.

**Metrics:**
- **Symbol Recall (Any / Full):** Fraction of ground-truth symbols returned at any level (`full` or `skeleton`) and at `full` (immediately editable without a follow-up read).
- **File Recall & MRR:** Fraction of ground-truth files covered, plus Mean Reciprocal Rank (`1 / rank`) of the first ground-truth symbol.
- **Token Savings vs `grep+read` / `oracle`:** `1 - (cx_tokens / baseline_tokens)` using the same estimator as `cx` (`~3.3 chars/token`, or `--tokenizer tiktoken` if installed).
- **Latency (avg / p95) & Degraded Rate:** Warm-index end-to-end latency per `explore_codebase` call (coarse + fine scoring + disk assembly).

### Reference Results (`@cf/cloudflare/clef-flash`, release build, LSP off, `grep-top-k=5`)

| Suite (Language) | Repo Size | Tasks | Sym Recall (Any / Full) | File Recall (`cx` vs `grep+read`) | MRR | Avg Tokens (`cx` vs `grep+read` / `oracle`) | Token Savings vs `grep+read` | Latency (avg / p95) | Degraded |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `context-explorer` (Rust) | 42 files, 124.6k tok | 8 | 100.0% / 91.7% | 100.0% vs 100.0% | 1.00 | 2,948 vs 25,312 / 4,837 | **+88.4%** (+39.1% vs oracle) | 720ms / 1309ms | 0.0% |
| `sharkdp/fd` (Rust) | 25 files, 91.8k tok | 5 | 100.0% / 92.9% | 90.9% vs 95.0% | 0.90 | 3,483 vs 55,396 / 12,159 | **+93.7%** (+71.4% vs oracle) | 750ms / 864ms | 0.0% |
| `gin-gonic/gin` (Go) | 99 files, 213.8k tok | 5 | 100.0% / 80.0% | 100.0% vs 100.0% | 1.00 | 2,205 vs 68,643 / 6,623 | **+96.8%** (+66.7% vs oracle) | 630ms / 727ms | 0.0% |
| `honojs/hono` (TypeScript) | 391 files, 919.9k tok | 5 | 75.0% / 62.5% | 100.0% vs 20.0% | 0.80 | 2,634 vs 61,284 / 2,915 | **+95.7%** (+9.6% vs oracle) | 809ms / 1137ms | 0.0% |
| `fastapi/fastapi` (Python) | 1,243 files, 1.46M tok | 5 | 85.7% / 57.1% | 100.0% vs 100.0% | 0.82 | 3,199 vs 131,750 / 24,483 | **+97.6%** (+86.9% vs oracle) | 759ms / 954ms | 0.0% |

### Running the Benchmark

```bash
# Build release binaries first
cargo build --release --workspace

# Run all suites (bench/suites/*.json) against local Ollama
python3 bench/run_bench.py

# Run against a remote /v1/systemone gateway (e.g. Cloudflare Workers AI)
CX_MODEL_BACKEND=remote \
CX_MODEL_URL=https://your-gateway.workers.dev \
CX_MODEL_NAME=clef-flash \
CX_API_KEY=... \
python3 bench/run_bench.py --deadline-ms 8000 --json-out /tmp/cx-bench.json

# Run a single suite offline with the built-in MockDecisionModel (CI / smoke check)
python3 bench/run_bench.py --backend mock --suite bench/suites/context_explorer.json
```

To benchmark your own repository, add a JSON file under `bench/suites/` specifying either `"workspace": "path/to/repo"` or `"repo_url": "https://..."` along with ground-truth `tasks`.

## License

Licensed under the [PolyForm Noncommercial License 1.0.0](LICENSE.md). Personal, research, educational, and other noncommercial use is permitted; commercial use requires a separate license from the author.
