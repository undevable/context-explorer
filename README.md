# Clef-Flash (`context-explorer`)

Local code context engine for coding agents (Claude Code, Zed, `dsh`, ...). Answers *"Given this task, which code in this workspace matters, and how much of it do I need to see?"* in a single MCP call, returning exact code blocks read from disk as `full` or `skeleton` within a token budget.

See [docs/architecture.md](docs/architecture.md) for the full v1 architecture design.

## Workspace Layout

- `crates/clef-core` — Block & Symbol ID data model, LF/indent-normalised `block_hash`, YAML config, allowlist/`realpath` security, secret/generated exclusions, MCP & bridge protocol contracts, metrics.
- `crates/clef-index` — Tree-sitter parsers (Rust, TypeScript/TSX, JavaScript, Python, Go, Java), non-code chunkers (Markdown, YAML/JSON/TOML, SQL, Dockerfile, overlapping windows), content-addressed block store, layered base+delta BM25 lexical index with tombstones, code graph (imports, calls, interface→impls, DI bindings, hub centrality), Git co-change miner, and debounced file watcher.
- `crates/clef-engine` — Query normalizer, multi-signal candidate retriever (weighted RRF, exact-symbol pinning, body-match bypass), backend-neutral `DecisionModelPort` (Ollama `/v1/systemone`, SGLang, vLLM, Mock), coarse-to-fine relevance engine, context assembler (related definitions, non-destructive DI groups, conservative budget packing, exact disk reads), symbol resolver (`unchanged`/`modified`/`moved`/`ambiguous`/`deleted`), and deadline-aware scheduler with degraded fallback & shared cache.
- `crates/clef-daemon` (`clef-flashd`) — Single per-machine engine daemon over a user-only Unix domain socket (`0700`/`0600` + peer UID check).
- `crates/clef-cli` (`clef-flash`) — Stateless `clef-flash mcp` stdio bridge with start-lock auto-spawn, protocol handshake, upgrade restart, crash retry, plus `status`, `shutdown`, and `config-init`.

## Build & Test

```bash
cargo build --workspace
cargo test --workspace
```

## Quick Start

1. Initialize config and add your workspace roots to `workspaces.allow`:
   ```bash
   cargo run -p clef-cli -- config-init
   ```
   See `config.example.yaml` for all options.
2. Register `clef-flash mcp` as an MCP stdio server in your agent client (Claude Code, Zed, etc.). The bridge starts `clef-flashd` on demand.
