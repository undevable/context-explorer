# Context Explorer (`cx`)

[![Rust](https://img.shields.io/badge/rust-2021-orange?logo=rust)](https://www.rust-lang.org/)
[![CI](https://github.com/undevable/context-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/undevable/context-explorer/actions/workflows/ci.yml)
[![License: PolyForm Noncommercial](https://img.shields.io/badge/license-PolyForm%20Noncommercial%201.0.0-red.svg)](LICENSE.md)
[![MCP](https://img.shields.io/badge/MCP-stdio%20server-8A2BE2)](https://modelcontextprotocol.io/)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey)](#quick-start)
[![Languages](https://img.shields.io/badge/languages-Rust%20%7C%20TS%2FJS%20%7C%20Python%20%7C%20Go%20%7C%20Java-success)](#how-it-works)
[![Lexical](https://img.shields.io/badge/lexical-BM25S-informational)](crates/cx-index/src/lexical.rs)

**One local daemon for all your coding agents and Git worktrees.** `cx` finds the
code an agent needs for a task and returns full definitions or supporting
signatures within a token budget. It reads your checkout without editing it.

Claude Code can investigate a bug in `/code/app` while Codex edits the same
function in `/code/app-fix`. Both use the same `cxd`, but each gets code from
the checkout it names, including uncommitted changes.

```text
Antigravity  -> cx mcp --+
Claude Code  -> cx mcp --+--> cxd (one per user by default)
Codex        -> cx mcp --+     |-- /code/app      index, graph, watcher
                               |-- /code/app-fix  index, graph, watcher
                               +-- shared parsed blocks and model queue
```

Each client starts a small `cx mcp` bridge over stdio. The first bridge starts
`cxd` on demand; subsequent bridges connect over the same per-user Unix socket.
Register the bridge once per client, **not once per worktree**.

[Quick start](#quick-start) | [MCP clients](#connect-an-mcp-client) | [Worktrees](#working-with-multiple-worktrees) | [Security](#security-and-privacy) | [How it works](#how-it-works) | [Benchmarks](#benchmarks)

## Quick start

### 1. Install the CLI and daemon

Linux and macOS, `x86_64` and `arm64`. On Windows, run both the client and `cx` inside WSL2.

```bash
curl -fsSL https://raw.githubusercontent.com/undevable/context-explorer/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
cx --version
cxd --version
```

The script places `cx` and `cxd` side by side in `~/.local/bin` and creates
`~/.config/cx/config.yaml` if missing. It checks the archive's SHA-256 when the
checksum file and a local hashing tool are available.
It falls back to a Cargo build if no prebuilt binary is available. Add the `export`
line to your shell profile if the directory is not already on `PATH`.

### 2. Allow the checkout

Run these commands from the repository or worktree root. Check the path **before**
granting access: `cx add` allows the current directory and its descendants.

```bash
pwd -P
cx add
cx list
```

Use the absolute path printed by `pwd -P` as `workspace_root`. Only connect
clients you trust with [all roots allowed by this daemon](#security-and-privacy).

`cx` reads the checkout's **`.gitignore`** automatically, including rules in
subdirectories and `!` exceptions. Saving or removing a `.gitignore` refreshes
the worktree index without restarting `cxd`. You do not need a separate ignore
file. Existing `.cxignore` files and `index.extra_ignore_file` settings remain
supported for compatibility.

### 3. Choose how to score results

You can try `cx` without a running model. The default backend expects a local
Ollama server with a compatible `clef-flash` model and `/v1/systemone` endpoint. The installer does
not install the model. If scoring is unavailable, `cx` still returns retrieval
results with `stats.degraded: true`. A unique definition lookup can skip scoring entirely.

For hosted scoring, see [Cloudflare Workers AI](#example-cloudflare-workers-ai-backend).
**A remote backend receives the task and candidate code excerpts.** Use a local
endpoint if these must stay on your machine.

## Connect an MCP client

Choose your client below. The transport is **stdio**, the executable is **`cx`**,
and the argument is **`mcp`**. Do not register `cxd`, a socket path, or the model URL.
The commands use `command -v cx` to save the absolute executable path so the
client does not need to inherit your shell's `PATH`.

### Antigravity CLI (`agy`)

```bash
agy mcp add --type stdio cx "$(command -v cx)" mcp
agy mcp list
```

### Claude Code

```bash
claude mcp add --transport stdio --scope user cx -- "$(command -v cx)" mcp
claude mcp get cx
```

`--scope user` makes the registration available across projects. Use `--scope local`
instead if it should only be available to you in the current project.

### OpenAI Codex

```bash
codex mcp add cx -- "$(command -v cx)" mcp
codex mcp get cx
```

### Gemini CLI

```bash
gemini mcp add --scope user --transport stdio cx "$(command -v cx)" mcp
gemini mcp list
```

### Cursor, Claude Desktop, VS Code and Zed

Run `command -v cx` in a terminal. In the matching example below, replace
`/absolute/path/to/cx` with its output. Merge the `cx` entry into your existing
configuration. Do not overwrite other servers or assume that JSON expands `~` or `$HOME`.

**Cursor** (`~/.cursor/mcp.json`) and **Claude Desktop** (Settings > Developer >
Edit Config) use `mcpServers`:

```json
{
  "mcpServers": {
    "cx": { "command": "/absolute/path/to/cx", "args": ["mcp"] }
  }
}
```

**VS Code**: run `MCP: Open User Configuration` from the Command Palette.
Use `servers` in the MCP configuration, not `mcpServers` in editor settings:

```json
{
  "servers": {
    "cx": { "type": "stdio", "command": "/absolute/path/to/cx", "args": ["mcp"] }
  }
}
```

**Zed**: add the entry under `context_servers` in your user settings:

```json
{
  "context_servers": {
    "cx": { "command": "/absolute/path/to/cx", "args": ["mcp"] }
  }
}
```

### Verify the connection

Start a new agent session or reload the client's MCP servers. Approve the local
server if prompted. Ask your agent to try this, substituting the path from `pwd -P`:

> Use the `cx` tool `explore_codebase` with `workspace_root` set to `/code/app`.
> Find where this app handles incoming requests. Show the file paths and symbol IDs.

Once the client has connected, run `cx status` to check `daemon_version`,
`sessions` and `worktrees`, or `cx top` to watch requests live. A registration
listed by the client does not by itself mean the bridge has started.

| Symptom | What to check |
|---|---|
| Client cannot launch `cx` | Use the absolute path to `cx` and keep `cxd` next to it. `mcp` is a separate argument. |
| Server listed but disabled | Check the client's server permissions and project trust. Only trust folders you recognize. |
| `WORKSPACE_NOT_ALLOWED` | Check `cx list` and the requested checkout. Ask the owner before allowing another root. |
| `PATH_OUTSIDE_ROOT` | Check the checkout and use the symbol ID returned for that root. Do not broaden the allowlist to silence the error. |
| `stats.degraded: true` | Use the returned blocks and inspect `stats.degraded_reason` and `suggestion`. Check the model backend and deadline. |
| `stats.exact_lookup: true`, `stats.scored: 0` | Expected for a direct lookup. No model scoring was needed. |

## Working with multiple worktrees

Allow the checkout paths you actually use. For example, with two sibling worktrees:

```bash
git worktree list
cx add /code/app /code/app-fix
```

The client configuration stays the same. **The absolute `workspace_root` on each
tool call selects the worktree**, not the branch name, the client's working
directory, or the previous call. Allowing a common parent grants access to all
its descendants, so prefer individual paths when only some checkouts should be visible.

Suggested instruction for your agent:

> Start code searches with `explore_codebase`. Use the absolute root of the
> current checkout as `workspace_root` on every call. Pass known identifiers in
> `keywords_or_symbols`. Use `resolve_symbol` to expand a signature or recheck a
> definition before editing. Never reuse a symbol from another checkout without
> resolving it in the current one.

For example, call `explore_codebase` in the fix worktree:

```json
{
  "workspace_root": "/code/app-fix",
  "intent": "Find validate_token",
  "keywords_or_symbols": ["validate_token"],
  "token_budget": 4000
}
```

If the result contains `src/auth.py::validate_token`, use that same root with
`resolve_symbol` to read the current definition. Include the previous `block_hash`
when checking whether it changed:

```json
{
  "workspace_root": "/code/app-fix",
  "symbol_id": "src/auth.py::validate_token"
}
```

The same `symbol_id` can refer to different code in `/code/app`. Keep the root
and symbol ID together. `workspace_overview` also takes `workspace_root` and
returns a directory and language summary when you need a map of a checkout.

If an editor passes a parent that is not itself allowed and contains exactly one
allowed root, `cx` returns that root in `resolved_workspace_root`. If several
match, choose one of the paths in the error. Tool errors include `error.suggestion`.

## Security and privacy

**Worktrees separate code, not permissions.** Every client connected to the same
`cxd` can request any checkout on its allowlist. The daemon uses a per-user Unix
socket and checks the connecting user's ID. It does not authenticate individual
agents. Use separate OS accounts or isolated environments for clients that must
not share access. The allowlist does not restrict an agent's own shell or file tools.

### Workspace paths and traversal

The intended boundary for a code read is the **resolved workspace root** for
that request. `workspace_root` must be absolute. The path policy uses canonical
paths, not a string prefix: a relative file path that resolves outside the selected
root through `..` or a symbolic link is out of scope, even if the destination
is another allowed checkout. `scope_hints` affect ranking, not permissions.

Allow individual checkouts rather than your home directory or a common parent.
When retiring a worktree, remove its entry and check the remaining roots:

```bash
cx list
cx remove /code/app-fix
cx list
```

Removing a child entry does not revoke access granted by an allowed parent.
Removing a root also does not erase existing snapshots, traces or client history.

### What can contain source code?

| Location | What to consider |
|---|---|
| Indexed files | Built-in exclusions cover common paths such as `.env*`, `*.pem` and `secrets/`. Use `.gitignore` for additional project-specific paths. These are path filters, not secret detection or redaction. Keep credentials out of source files. |
| MCP client | The client receives code blocks and may forward them to its own model provider. Local scoring does not control the client's data policy. |
| Scoring endpoint | A remote endpoint receives the task and candidate excerpts, including candidates not returned to the client. Check the actual endpoint and the environment of the process starting `cxd`, not just the backend name. |
| Local storage | [Index snapshots](#restarts-and-privacy) contain source-derived metadata. `observability.trace_dir`, if enabled, records exact model inputs. Leave tracing off unless needed and keep traces outside indexed or synced directories. |

To check the selected configuration file and its defaults without changing them:

```bash
cx config path
cx list
cx config get model.backend
cx config get model.url
cx config get index.persist
cx config get observability.trace_dir
cx config get lsp.enabled
```

Keep these outputs private. `cx config get` and `cx config show` read the file
and defaults, **not the running daemon**. Check `cx status` for the daemon's
`config_path` and account for `CX_MODEL_BACKEND`, `CX_MODEL_URL` and
`CX_MODEL_NAME` in its launch environment. Changes to `index.*` require a restart.
Only enable language servers you trust to run against the checkout.
See the [architecture security section](docs/architecture.md#111-security).

## How it works

1. **Index each checkout.** Tree-sitter and file chunkers extract blocks. Files with the same relative path and content hash can share parsed data. Each canonical root has its own BM25S index, graph, watcher and edit history.
2. **Rank candidates.** `cx` combines lexical matches, symbol names, code relationships and Git co-change signals. A direct `Find`, `Show` or `Locate` request for one uniquely pinned definition can bypass the shared model queue.
3. **Score when needed.** Small candidate sets go straight to fine scoring. For larger sets, the decision model first filters signatures, then scores body excerpts as `drop`, `skeleton` or `full`. Each call asks at most 64 questions.
4. **Assemble context.** `cx` reads selected code from disk, adds related definitions where useful, and packs full bodies and supporting signatures into `token_budget`. The model scores relevance; it does not generate the returned code.

### Restarts and privacy

On restart, `cxd` checks exclusions and file hashes before reusing parsed metadata.
It restores the compiled search index only if the file set and hashes still match.
`cx status` reports complete restores in `restored_indexes`. Missing or corrupt
snapshots are rebuilt.

Snapshots live in `cx-index-cache` under `~/Library/Caches` on macOS or
`$XDG_CACHE_HOME` (default `~/.cache`) on Linux. They contain filenames, signatures,
documentation, terms and scores, not a separate copy of block bodies. Treat them as
sensitive. To disable snapshots, run `cx config set index.persist false` followed
by `cx shutdown`. This does not remove existing snapshots. To disable adaptive
scoring, run `cx config set limits.adaptive_reranking false` (applies live).

See the [architecture](docs/architecture.md) and [contributor guide](AGENTS.md).

## Installation and configuration

### Installer options

Pass flags to the installer with `sh -s --`, for example:

```bash
curl -fsSL https://raw.githubusercontent.com/undevable/context-explorer/main/install.sh | sh -s -- --version v1.3.0
```

| Option | Effect |
|---|---|
| `--version v1.3.0` / `CX_VERSION` | Install a specific release (default: latest) |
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

### Managing config

Most config changes apply to a running `cxd` without a restart. The CLI notifies the daemon after each edit, and `cxd` also watches `~/.config/cx/config.yaml`, so manual edits apply within about 1s. Invalid edits are rejected and the previous config stays active.

| Command | Effect |
|---|---|
| `cx add [PATH...]` / `cx rm [PATH...]` | Allow / remove workspace roots (default: current directory). Allowing a parent folder such as `~/code` covers every repository under it |
| `cx list` | List allowed workspaces |
| `cx config show` / `cx config get <key>` | Print file values with defaults, before environment overrides (API key masked) |
| `cx config set <key> <value>` | Validate and set a value, e.g. `cx config set limits.deadline_ms 5000` |
| `cx config unset <key>` | Restore the default for a key |
| `cx config path` / `cx reload` | Print the config path / force the daemon to re-read it |

`daemon.socket`, `index.*` and `limits.max_concurrent_model_requests` only take effect after `cx shutdown`; the next MCP call restarts `cxd`. All other keys apply live. See [`config.example.yaml`](config.example.yaml) for every option.

### Example: Cloudflare Workers AI backend

The decision model is available on Workers AI as `@cf/cloudflare/clef-flash`. A small Worker exposes it as the `/v1/systemone` endpoint that `cx`'s `remote` backend calls.

1. Deploy the gateway in [`examples/cloudflare/`](examples/cloudflare/) and give it an API key:
   ```bash
   cd examples/cloudflare
   npx wrangler deploy                      # prints https://cx-gateway.<subdomain>.workers.dev
   openssl rand -hex 32                     # generate a key
   npx wrangler secret put API_KEY          # paste the key
   ```
2. Set `CX_API_KEY` to the same key in the environment of the client that starts
   `cxd`. An already running daemon will not inherit new environment variables:
   run `cx shutdown` and reconnect from the updated environment. For a GUI client
   that cannot pass environment variables, set `model.api_key` in your private
   `cx` config instead (`cx config path`). Do not put the key in a project file.
3. Replace the example URL with the Worker URL from step 1, then configure `cx`:
   ```bash
   cx config set model.url https://cx-gateway.your-subdomain.workers.dev
   cx config set model.model clef-flash
   cx config set limits.deadline_ms 5000    # allow for network round-trips
   cx config set model.backend remote
   ```
4. Check that `cx config get model.backend` prints `remote`. Ask a behavioral
   question with `explore_codebase` and check for `stats.scored > 0` and
   `stats.degraded: false`. An exact lookup alone does not test the backend.

With this backend the task intent and candidate code previews are sent to Cloudflare; the example Worker does not store them. Use a local backend (`ollama`) if code must not leave the machine.

## Development

```bash
cargo build --workspace
cargo test --workspace
```

Crate overview: [docs/workspace-layout.md](docs/workspace-layout.md).

## Benchmarks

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

These are results from one benchmark run, not latency guarantees. They measure
warm searches, not index creation or restart time.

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

# Run against a remote /v1/systemone gateway with CX_API_KEY already exported
CX_MODEL_BACKEND=remote \
CX_MODEL_URL=https://your-gateway.workers.dev \
CX_MODEL_NAME=clef-flash \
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
