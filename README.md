# `cx` (`context-explorer`)

[![Rust](https://img.shields.io/badge/rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![CI](https://github.com/undevable/context-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/undevable/context-explorer/actions/workflows/ci.yml)
[![License: PolyForm Noncommercial](https://img.shields.io/badge/license-PolyForm%20Noncommercial%201.0.0-red.svg)](LICENSE.md)
[![MCP](https://img.shields.io/badge/MCP-stdio%20server-8A2BE2)](https://modelcontextprotocol.io/)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey)](#quick-start)
[![Languages](https://img.shields.io/badge/languages-Rust%20%7C%20TS%2FJS%20%7C%20Python%20%7C%20Go%20%7C%20Java-success)](#how-it-works)
[![Lexical](https://img.shields.io/badge/lexical-BM25S-informational)](crates/cx-index/src/lexical.rs)
[![Token savings](https://img.shields.io/badge/token%20savings-88%25--98%25%20vs%20grep%2Bread-brightgreen)](#benchmarks)
[![Latency](https://img.shields.io/badge/avg%20latency-%3C1s-brightgreen)](#benchmarks)

Local code context engine for coding agents (Claude Code, Zed, `dsh`, ...). Answers *"Given this task, which code in this workspace matters, and how much of it do I need to see?"* in a single MCP call, returning exact code blocks read from disk as `full` or `skeleton` within a token budget.

## What is it

Coding agents spend many turns and tokens exploring a repository: `grep`, read a file, follow an import, read another file, repeat. `cx` replaces that loop with one MCP tool call:

```jsonc
// explore_codebase
{ "workspace_root": "/code/my-repo", "intent": "fix: hidden files are listed even with --no-hidden", "token_budget": 6000 }
```

The answer is a ranked list of code blocks (functions, methods, types, config sections), each returned as:

- **`full`**: the exact body, ready to read or edit.
- **`skeleton`**: signature and types only, for supporting context.

Everything is local and read-only: `cx` never edits files, never returns secrets or generated code, and every byte of code in a response is read from disk, not produced by a model.

### The model is a decision model, not an LLM

`cx` does not use a generative LLM. Relevance is judged by a **decision model** (`clef-flash`, 9B) that runs a single prefill pass and outputs only **probabilities over a fixed set of options** (e.g. `drop` / `skeleton` / `full` for each candidate block). It never generates text, code, file paths or line numbers, so it cannot hallucinate content. It does not chat, explain or summarise code; your agent's own LLM does that with the context `cx` hands it.

## How it works

```text
agent ──MCP stdio──> cx mcp ──unix socket──> cxd ──HTTP──> decision model (Ollama / Workers AI / SGLang / vLLM)
```

1. **Index** (once per worktree, then incrementally on file change): Tree-sitter splits code into blocks; `cxd` builds a BM25S lexical index, a code graph (imports, calls, interface → implementations) and Git co-change history. Secrets, vendored and generated files are skipped.
2. **Retrieve:** the task `intent` is normalised, then candidates from lexical search, the graph and co-change are fused with weighted RRF. Symbols named exactly in the intent are pinned.
3. **Score (decision model):**
   - **Adaptive routing:** a direct, unique definition lookup such as `Find validate_workspace_root` can skip the model (`stats.exact_lookup: true`). Small candidate sets that fit the fine pass skip coarse scoring. Ambiguous or behavioral questions still use the model.
   - **Coarse pass:** one yes/no question per candidate, shown only its path, signature and first doc lines.
   - **Fine pass:** the top survivors (at most 12) are shown with keyword-centred bodies, and the model picks `drop`, `skeleton` or `full` for each.
   - Each call asks at most 64 questions, which keeps the model input and latency bounded.
4. **Assemble:** the chosen blocks are read from disk, related callers, definitions and DI implementations are added, and the result is packed into `token_budget`.
5. **Always answer:** if the model is slow, loading or unreachable, `cx` returns the retrieval-only ranking before the deadline with `degraded: true`.

`cx mcp` is a stateless bridge started by your agent; `cxd` is one daemon per user that keeps indexes in memory and is shared by all agents and worktrees. See [docs/architecture.md](docs/architecture.md) for the full design and [AGENTS.md](AGENTS.md) for the contributor/agent reference.

### Multiple worktrees and restarts

Pass the absolute path of the checkout you are working in as `workspace_root` on
each call, including `resolve_symbol`. One `cxd` can serve several checkouts with
the same relative paths and symbol names. Their graphs, edits and results stay separate.

On restart, `cxd` validates files against a private snapshot in `cx-index-cache`
under the OS cache directory (`~/Library/Caches` on macOS, `$XDG_CACHE_HOME` or
`~/.cache` on Linux). The snapshot includes filenames, signatures, documentation,
terms and search scores, not a separate copy of block bodies. Treat it as sensitive.
`cx status` reports how many complete indexes this daemon restored in `restored_indexes`.
To stop reading and writing snapshots, set `cx config set index.persist false` and
run `cx shutdown`. Existing cache files are not removed. To always use normal
scoring, run `cx config set limits.adaptive_reranking false` (applies live).

## Install

Supported platforms: Linux and macOS, `x86_64` and `arm64` (Windows via WSL2).

```bash
curl -fsSL https://raw.githubusercontent.com/undevable/context-explorer/main/install.sh | sh
```

The script downloads the prebuilt `cx` + `cxd` binaries for your platform from GitHub Releases (verifying the SHA-256), installs them to `~/.local/bin`, and creates `~/.config/cx/config.yaml`. If no prebuilt binary is available it builds from source with `cargo`.

| Option | Effect |
|---|---|
| `--version v1.0.0` / `CX_VERSION` | Install a specific release (default: latest) |
| `--dir /usr/local/bin` / `CX_INSTALL_DIR` | Change the install directory |
| `--from-source` | Build with `cargo` (from the local checkout if run inside one) |
| `--no-config` | Skip creating the config file |
| `--uninstall` | Stop `cxd` and remove both binaries |

### Update

Run `cx update --check` to check the latest stable release without changing anything.
Run `cx update` to upgrade both binaries in their current directory. It needs `tar`,
checks the release archive against its SHA-256 file and verifies both versions before
replacing either binary. It leaves the config and allowed workspaces alone. Reconnect
your MCP client after the upgrade so it starts the new daemon. If your version predates
`cx update`, run the installer above once instead.

## Quick Start

1. Allow the repositories `cx` may index and pick a decision-model backend:
   ```bash
   cd ~/code/my-repo && cx add          # or: cx add ~/code/a ~/code/b
   cx config set model.backend ollama   # ollama (default) | remote | sglang | vllm | mock
   ```
   For a hosted backend with no local GPU, see [Cloudflare Workers AI](#example-cloudflare-workers-ai-backend).
2. Register `cx mcp` as an MCP stdio server in your agent client. The bridge starts `cxd` on demand.
   ```bash
   claude mcp add cx -- cx mcp        # Claude Code
   ```
   Zed / other clients: command `cx`, args `["mcp"]`.
3. Check the daemon with `cx status`, or watch it live with `cx top`.

Pass the repository path directly as `workspace_root`. A folder containing just one
allowed root also works: use `resolved_workspace_root` to interpret relative paths.
If several roots match, choose one from the error message. MCP tool errors include
`error.suggestion` alongside the existing code and message. For degraded searches,
use the returned blocks and check the optional top-level `suggestion` before retrying.

### Managing config

Config changes apply to a running `cxd` immediately: no MCP server or agent restart needed. The CLI notifies the daemon after each edit, and `cxd` also watches `~/.config/cx/config.yaml`, so manual edits apply within about 1s. Invalid edits are rejected and the previous config stays active.

| Command | Effect |
|---|---|
| `cx add [PATH...]` / `cx rm [PATH...]` | Allow / remove workspace roots (default: current directory). Allowing a parent folder such as `~/code` covers every repository under it |
| `cx list` | List allowed workspaces |
| `cx config show` / `cx config get <key>` | Print the effective config or one value (secrets masked) |
| `cx config set <key> <value>` | Validate and set a value, e.g. `cx config set limits.deadline_ms 5000` |
| `cx config unset <key>` | Restore the default for a key |
| `cx config path` / `cx reload` | Print the config path / force the daemon to re-read it |

`daemon.socket`, `index.*` and `limits.max_concurrent_model_requests` only take effect after `cx shutdown`; the next MCP call restarts `cxd`. All other keys apply live. See [`config.example.yaml`](config.example.yaml) for every option.

### Example: Cloudflare Workers AI backend

The decision model is available on Workers AI as `@cf/cloudflare/clef-flash`. A small Worker exposes it as the `/v1/systemone` endpoint that `cx`'s `remote` backend calls. In our benchmarks this takes about 0.6–0.8s per `explore_codebase` call for both passes.

1. Deploy the gateway in [`examples/cloudflare/`](examples/cloudflare/) and give it an API key:
   ```bash
   cd examples/cloudflare
   npx wrangler deploy                      # prints https://cx-gateway.<subdomain>.workers.dev
   openssl rand -hex 32                     # generate a key
   npx wrangler secret put API_KEY          # paste the key
   ```
2. Point `cx` at it:
   ```bash
   cx config set model.backend remote
   cx config set model.url https://cx-gateway.<subdomain>.workers.dev
   cx config set model.model clef-flash
   cx config set model.api_key <key>        # stored in config.yaml (0600) and masked in `cx config show`
   cx config set limits.deadline_ms 5000    # allow for network round-trips
   ```
   Instead of storing the key in the config file, you can export `CX_API_KEY` in the environment that starts your agent, or name another variable with `cx config set model.api_key_env MY_VAR`.
3. Check it: `curl https://cx-gateway.<subdomain>.workers.dev/health` returns `{"ok":true}`, and `cx config get model.backend` prints `remote`. The change applies to a running `cxd` immediately; responses from `explore_codebase` should no longer carry `degraded: true`.

With this backend the task intent and candidate code previews are sent to Cloudflare; the example Worker does not store them. Use a local backend (`ollama`) if code must not leave the machine.

## Development

```bash
cargo build --workspace
cargo test --workspace
```

Crate overview: [docs/workspace-layout.md](docs/workspace-layout.md).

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

# Retrieval-only ranking check (no daemon, no model): rank of each ground-truth symbol in the
# candidate list plus R@5 / R@12 / R@64 and MRR. Pass SUITE WORKSPACE pairs; -v prints the top 8.
cargo run --release -p cx-engine --example retrieval_eval -- bench/suites/context_explorer.json .
```

To benchmark your own repository, add a JSON file under `bench/suites/` specifying either `"workspace": "path/to/repo"` or `"repo_url": "https://..."` along with ground-truth `tasks`.

## License

Licensed under the [PolyForm Noncommercial License 1.0.0](LICENSE.md). Personal, research, educational, and other noncommercial use is permitted; commercial use requires a separate license from the author.
