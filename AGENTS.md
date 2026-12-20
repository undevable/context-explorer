# AGENTS.md - `context-explorer` (`cx`)

Guide for coding agents and contributors working in this repository.

## 1. Overview & Naming

`context-explorer` is a local code context engine for coding agents (Claude Code, Zed, `dsh`, ...). It answers *"Given this task, which code in this workspace matters, and how much of it do I need to see?"* in a single MCP call, returning exact code blocks read from disk as `full` or `skeleton` within a caller-supplied `token_budget`.

- **CLI / MCP bridge binary:** `cx` (`cx mcp`, `cx add`/`rm`/`list`, `cx config show|get|set|unset|path`, `cx reload`, `cx status`, `cx top`, `cx shutdown`, `cx config-init`). Do **not** use `clef-flash` or `ctxex` as a CLI, binary, config path, or protocol name.
- **Engine daemon binary:** `cxd` (one per user per machine, started on demand by `cx mcp`).
- **Config & runtime paths:**
  - Config file: `~/.config/cx/config.yaml` (override via `--config` or `CX_CONFIG`).
  - Use the checkout's `.gitignore` rules for both full walks and live updates. No separate ignore file is required.
  - Unix socket (when `daemon.socket: auto`): `$XDG_RUNTIME_DIR/cx-$UID/cxd.sock` (or `$TMPDIR/cx-$UID/cxd.sock`) with start lock `cxd.lock` adjacent to it.
- **Bridge <-> Daemon control RPCs:** `cx/hello`, `cx/status`, `cx/reload`, `cx/shutdown`.
- **Config hot reload:** `cxd` polls its config file (1s) and serves `cx/reload`; `EngineService::apply_config` swaps config/model/LSP settings atomically and clears the result cache. Only `daemon.socket`, `index.*`, `limits.max_concurrent_model_requests` need a restart. CLI edits go through `cx_core::config_edit::ConfigDocument` (validated, only user-set keys persisted, atomic `0600` write).
- **Decision model:** `Cloudflare/clef-flash` (9B, prefill-only decision model behind `DecisionModelPort`). `clef-flash` refers strictly to the upstream model weights name in config (`model.model: clef-flash:9b-mlx-bf16`), not the CLI or engine.

Full architecture specification: `docs/architecture.md`.

## 2. Workspace Layout

| Crate | Binary / Role | Responsibilities |
|---|---|---|
| `crates/cx-core` | library | `Block` & `symbol_id` grammar, LF/indent-normalised `block_hash`, YAML `Config`, `workspaces.allow` + `realpath` confinement (`CxError`), default secret/generated exclusions, JSON-RPC 2.0 & MCP tool schemas, observability `Metrics`. |
| `crates/cx-index` | library | Tree-sitter parsers (`CodeParser` plug-ins: Rust, TypeScript/TSX, JavaScript, Python, Go, Java), non-code chunkers (`NonCodeChunker` plug-ins: Markdown, YAML/JSON/TOML, SQL, Dockerfile, overlapping line windows), content-addressed `IndexStore`, **BM25S** eager CSC sparse lexical index (base + worktree delta + tombstones), `CodeGraph` (imports, calls, `interface → impls`, DI bindings, hub centrality), Git co-change & rename miner, debounced per-worktree `notify` file watcher. |
| `crates/cx-engine` | library | `QueryNormalizer`, `CandidateRetriever` (pluggable `RetrieverSignal`s + weighted RRF + soft scope boosts + exact-symbol pinning + body-match bypass), `DecisionModelPort` (Ollama `/v1/systemone`, remote `/v1/systemone`, SGLang, vLLM, `MockDecisionModel`), `RelevanceEngine` (coarse-to-fine scoring, 64-question cap, `[B00]…[/B00]` delimiters, keyword-centred windows, two-`noul` fallback, one-shot query widening, `low_confidence_hint`), `LspManager` (optional, deadline-bounded `Content-Length` JSON-RPC LSP enrichment for references & implementations), `ContextAssembler` (LSP + `called_by` + related defs, non-destructive DI groups, conservative budget packing, exact disk reads), `SymbolResolver`, and `EngineService` (deadline-aware machine-wide model queue, degraded fallback, shared result cache, session & worktree lifecycle). |
| `crates/cx-daemon` | `cxd` | Unix domain socket server (`0700` dir, `0600` socket, peer UID check via `peer_cred()`), `cx/hello` / `cx/status` / `cx/reload` / `cx/shutdown`, config hot reload (`ConfigWatcher`), full MCP JSON-RPC 2.0 server (`initialize`, `ping`, `tools/list`, `tools/call` for `explore_codebase`, `resolve_symbol`, optional `workspace_overview`), idle worktree eviction and idle daemon exit. |
| `crates/cx-cli` | `cx` | Stateless `cx mcp` stdio <-> Unix-socket bridge (exclusive start lock `fs2::FileExt`, double-check connect, detached `cxd` spawn, protocol version handshake, graceful upgrade restart, single crash retry, `ENGINE_UNAVAILABLE` fallback), plus `add`/`rm`/`list`, `config` (show/get/set/unset/path), `reload`, `status`, `top`, `shutdown`, `config-init`. |

## 3. Core Design Invariants

Preserve these invariants when making changes:

1. **Zero hallucinated content:** Every byte of returned code is read directly from disk in `ContextAssembler` / `SymbolResolver`. The decision model only outputs option probabilities.
2. **BM25S eager sparse lexical search (`crates/cx-index/src/lexical.rs`):**
   - Uses BM25S (Lù 2024): field-weighted (`name > signature > doc > body`) BM25S scores (default `Bm25sMethod::Lucene`) are eagerly precomputed at index build/delta-update time (`LexicalIndex::compile()`) into a CSC sparse matrix (`vocab`, `indptr`, `indices`, `scores`, `body_scores`).
   - Query time (`search_layered`) does zero `ln` or division — only contiguous sparse slice gather + sum across base and delta while respecting `tombstones`, followed by `select_nth_unstable_by` top-k.
   - Always call `compile()` after mutating a `LexicalIndex` before publishing it into `WorktreeState`.
3. **Read-only & strictly confined:**
   - Never mutate workspace files.
   - Every `workspace_root` must pass `validate_workspace_root` against `workspaces.allow`. A parent folder of exactly one allowed root resolves to that root (reported as `resolved_workspace_root`); never resolve to anything outside the allowlist.
   - Every file read must pass `resolve_confined_path` (`canonicalize` / `realpath`).
   - Secrets (`.env*`, `*.pem`, `*.key`, `*.p12`, `id_rsa*`, `*.keystore`, `**/secrets/**`, `**/credentials*`), generated/vendored dirs, binary files, and oversized files are excluded at index time and must remain invisible to every tool.
4. **Always answers within deadline:** Model unavailability, loading, queue saturation, or timeout never fail an `explore_codebase` call — they return a degraded retrieval-only response with `degraded: true` and `degraded_reason`.
5. **Non-destructive DI disambiguation:** When a `full` block calls an interface with multiple implementations and static wiring does not uniquely resolve it, return **all** implementations as `skeleton` with `ambiguous_di: true` and a shared `di_group`.
6. **64-question model limit:** Both coarse and fine passes must enforce `<= 64` questions per model call (`<= 32` blocks when falling back to two-`noul` questions).
7. **Socket & process isolation:** `cxd` never listens on TCP; socket dir is `0700`, socket file is `0600`, and every connection verifies `peer_cred().uid() == geteuid()`.

## 4. Extension Points

- **Add a language:** Implement `CodeParser` in `crates/cx-index/src/parsers/` and register it in `ParserRegistry::new()`.
- **Add a non-code format:** Implement `NonCodeChunker` in `crates/cx-index/src/chunkers/` and register it in `ChunkerRegistry::new()` (before `FallbackWindowChunker`).
- **Add a retrieval signal:** Implement `RetrieverSignal` in `crates/cx-engine/src/retriever.rs` and register via `CandidateRetriever::register_signal()`.
- **Add a decision model runtime:** Implement `DecisionModelPort` in `crates/cx-engine/src/model_port.rs` and wire it in `build_model_adapter()`.

## 5. Build, Test & Verification

`cx update --check` checks the latest stable release. `cx update` stages and verifies
the matching `cx` and `cxd` before replacing them. To verify the public download path
without installing anything, run `cargo test -p cx-cli stage_published_binaries_in_isolation -- --ignored`.

```bash
# Build all crates and binaries (cx, cxd)
cargo build --workspace

# Run all unit and end-to-end tests
cargo test --workspace

# Run specific E2E test suites
cargo test -p cx-engine --test engine_e2e
cargo test -p cx-daemon --test daemon_mcp_e2e
cargo test -p cx-cli --test cli_bridge_e2e
```

After changing retrieval or normalization (`retriever.rs`, `normalizer.rs`, `lexical.rs`), compare ranking before and after with the deterministic retrieval-only harness (no daemon, no model), using the same workspaces for both runs:

```bash
cargo run --release -p cx-engine --example retrieval_eval -- [-v] bench/suites/context_explorer.json . [SUITE.json WORKSPACE ...]
```

After changing CLI/daemon protocol or MCP schemas, also verify the compiled `target/debug/cx mcp` binary against `target/debug/cxd` end-to-end over stdio.
