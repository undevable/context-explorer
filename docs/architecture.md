# `cx` (`context-explorer`) - Local Code Context Engine

## Architecture Design · v1

| | |
|---|---|
| **Status** | Implemented (v1) |
| **Owner** | Thu |
| **Date** | 2026-12-06 |
| **Scope** | Architecture and runtime contracts for the `cx` CLI/MCP bridge and `cxd` engine daemon |

---

## 1. Purpose

Coding agents (Claude Code, Zed, `dsh`, ...) spend much of their time and tokens exploring a codebase: they run `grep`, read files, follow imports, and repeat. `cx` is a local service that answers one question for them in a single call:

> *Given this task, which code in this workspace matters, and how much of it do I need to see?*

It returns exact code blocks read from disk, each marked as **full** (core logic to read or edit) or **skeleton** (signature and types only), within a token budget the agent chooses.

`cx` uses no generative model. Retrieval and structure come from deterministic code analysis (Tree-sitter, BM25S lexical search, code graphs, Git history). Relevance judgement comes from a local **decision model**, `Cloudflare/clef-flash` (9B), which scores candidates in a single prefill pass and never generates text.

---

## 2. Goals and Non-Goals

### 2.1. Goals
1. **One call replaces an exploration loop.** A single request should return what an agent would otherwise gather through several `grep`/`read` turns.
2. **No hallucinated content.** Every byte of code returned is read from disk. The model only produces probabilities over a fixed set of options.
3. **Safe under concurrent edits.** Multiple agents and Git worktrees can work on the same repository; results stay addressable after files change.
4. **Fully local.** No source code leaves the machine.
5. **Always answers.** If the model is unavailable or slow, the service still returns useful results within its deadline.

### 2.2. Non-Goals
- Editing files. The service is read-only.
- Compiler-grade name resolution. No live language server is run.
- Natural-language explanation or summarisation of code.
- Search across multiple repositories in one request.

---

## 3. Quality Attributes

| Attribute | Target | Main architectural tactics |
|---|---|---|
| **Latency** | 1–3 s end-to-end per request; hard deadline 3 s | Deterministic retrieval in memory; model used only for prefill-only scoring; coarse-to-fine scoring keeps model input small; deadline-aware scheduler skips optional work |
| **Recall** | Relevant code reaches the agent even when the agent's wording differs from the code | Multiple independent retrieval signals fused together; exact-symbol pinning; body-match bypass of coarse filtering |
| **Token efficiency** | Response fits the agent's `token_budget` | Full vs skeleton levels; budget-aware assembly; keyword-centred windows for large blocks |
| **Correctness of content** | Zero generated code, paths or line numbers | Model outputs only option probabilities; all content read from disk by ID |
| **Consistency under concurrent edits** | Stale references detected, never silently wrong | Stable symbol IDs; block-level content hashes; resolver for re-location |
| **Availability** | A response for every valid request | Degraded mode serving retrieval-only results; bridge restarts the engine daemon if it is not running |
| **Privacy and isolation** | Limit workspace reads to allowed roots; keep scoring local when required | Workspace allowlist, canonical path checks, file exclusions and a configurable model endpoint |
| **Resource footprint** | Coexists with IDEs and agents on a 48 GB Mac | One daemon per user by default; per-worktree indexes; shared parsed blocks and model queue; idle worktree eviction |
| **Warm restarts** | Closing and reopening an agent session does not lose the index | Index lives in a long-running daemon, not in the per-session MCP process |
| **Extensibility** | New languages, retrieval signals and model backends without redesign | Parser plug-ins; retriever plug-ins behind a fusion step; model access behind a port |

---

## 4. Constraints and Assumptions

### 4.1. Decision Model Constraints (`clef-flash`)
- Input is a single **state** (text) plus a set of **typed questions**; at most **64 questions** per request, all reading the same state.
- Question types: `noul` (probability of yes), `choice` (one of N options with per-option probabilities), `score` (position on an ordered scale with per-level probabilities).
- Processing is **prefill-only**: one pass over the input, no token generation. Cost grows with the number of input tokens.
- Context window: 64K tokens in the reference configuration; the open weights support more when self-hosted.

### 4.2. Environment
- Target machine: Apple Silicon (M5 Pro, 48 GB unified memory).
- Clients launch MCP servers as stdio subprocesses, one per agent session. Claude Code is the first client.
- Several agent sessions, on one or more worktrees, run at the same time on the same machine.
- Initial language support: TypeScript/JavaScript, Python, Rust, Go, Java. Others are added through the parser plug-in interface.

### 4.3. Assumptions to Validate
These assumptions carry the design. Each must be verified on the target machine before the design is considered stable (§13).

| ID | Assumption |
|---|---|
| A1 | Local prefill throughput keeps two scoring passes over a few thousand tokens each inside the latency target |
| A2 | The local runtime exposes `noul` and `score` with per-option probabilities |
| A3 | Deterministic retrieval puts most relevant blocks into the candidate set (the recall ceiling) |
| A4 | The model reliably attributes a question to the right block when many blocks share one state |

---

## 5. System Context

```mermaid
flowchart LR
    Dev([Developer])
    Agent[Coding Agents<br/>Claude Code / Zed / dsh<br/>one or more sessions]
    subgraph CF[cx]
        BR[cx mcp<br/>bridge, per session]
        ENG[cxd<br/>engine daemon, per machine]
    end
    DM[(Decision Model Daemon<br/>clef-flash 9B)]
    FS[(Workspace files<br/>and Git repository)]

    Dev -->|instructs| Agent
    Agent -->|MCP over stdio:<br/>explore_codebase, resolve_symbol| BR
    BR -->|MCP over Unix socket| ENG
    ENG -->|read, watch| FS
    ENG -->|state + questions<br/>localhost HTTP| DM
    Agent -->|edits files| FS
```

- **Coding agents:** ask for context and later edit files with their own tools. Each session spawns its own `cx mcp` subprocess.
- **`cx mcp` (bridge):** a thin stdio ↔ Unix-socket forwarder. Holds no index and no state.
- **`cxd` (engine daemon):** the only process that indexes, retrieves, scores and assembles context. One per machine, shared by every session and worktree. Read-only towards the workspace.
- **Decision model daemon:** a separate local inference process (Ollama, SGLang or vLLM), used only by `cxd`.
- **Workspace:** one or more Git worktrees of a repository.

---

## 6. Building Blocks

### 6.1. Component View

```mermaid
flowchart TB
    subgraph S1[cx mcp · per session]
        MB1[MCP Bridge]
    end
    subgraph S2[cx mcp · per session]
        MB2[MCP Bridge]
    end
    MB1 -->|Unix socket| GW
    MB2 -->|Unix socket| GW

    subgraph CF[cxd · one per machine]
        GW[MCP Gateway]
        SM[Session and Workspace Manager]
        SCH[Request Scheduler]
        QN[Query Normalizer]
        CR[Candidate Retriever]
        RE[Relevance Engine]
        CA[Context Assembler]
        SR[Symbol Resolver]
        subgraph IDX[Indexing]
            WI[Workspace Indexer]
            IS[(Index Store)]
        end
        DMP[Decision Model Port]
    end

    GW --> SM
    SM --> WI
    GW --> SCH
    SCH --> QN --> CR --> RE --> CA
    GW --> SR
    CR --> IS
    CA --> IS
    SR --> IS
    WI --> IS
    RE --> DMP
    DMP -->|HTTP| DMD[(Decision Model Daemon)]
    WI -->|watch / parse| FS[(Workspace)]
    CA -->|read blocks| FS
```

### 6.2. Responsibilities

| Component | Process | Responsibility | Owns |
|---|---|---|---|
| **MCP Bridge** | `cx mcp` | Forwards MCP JSON-RPC between stdio and the daemon socket without interpreting it; ensures the daemon is running and compatible; reconnects and retries idempotent requests after a daemon restart | Protocol version handshake, daemon start lock |
| **MCP Gateway** | `cxd` | Accepts socket connections, exposes the MCP tools, validates input and `workspace_root`, serialises responses | Tool schemas, workspace allowlist |
| **Session & Workspace Manager** | `cxd` | Tracks connected sessions and the worktrees each one uses; starts indexing and watching a worktree on first use; reference-counts worktrees and evicts their per-worktree state after an idle period; exits the daemon when no session has been connected for a configured time | Session registry, worktree reference counts |
| **Request Scheduler** | `cxd` | Assigns each request a deadline; queues access to the decision model **for the whole machine**; decides between full and degraded handling; caches recent results across sessions; sends model warm-up requests | Request queue, deadlines, result cache |
| **Query Normalizer** | `cxd` | Turns structured input into retrieval terms: identifier splitting, stop-word removal, abbreviation expansion, scope boosts | Abbreviation dictionary |
| **Workspace Indexer** | `cxd` | Watches files (one watcher per worktree, however many sessions use it), parses them into blocks, computes hashes, extracts graph edges and metadata, mines Git history | Parser and chunker plug-ins |
| **Index Store** | `cxd` | Holds blocks, lexical index, code graph and history signals in the daemon's memory; shares immutable data across worktrees | All index data |
| **Candidate Retriever** | `cxd` | Runs retrieval signals, fuses their rankings, applies pinning and bypass rules, emits a bounded candidate set | Retriever plug-ins, fusion weights |
| **Relevance Engine** | `cxd` | Builds model inputs, runs coarse-to-fine scoring, converts probabilities into levels, decides whether a retry is worth the remaining time | Scoring strategy, prompt formats |
| **Context Assembler** | `cxd` | Adds related definitions and DI implementations, packs blocks into the token budget, reads final content from disk | Packing policy |
| **Symbol Resolver** | `cxd` | Locates the current version of a block by ID, detects changes, re-locates moved blocks | Matching policy |
| **Decision Model Port** | `cxd` | Backend-neutral interface to the decision model; adapters per runtime | Runtime adapters |

All state lives in `cxd`. The bridge is stateless, so any number of sessions can come and go without affecting the index, the queue or the cache.

---

## 7. Data Model

### 7.1. Block
The unit of indexing, retrieval, scoring and response.

| Field | Description |
|---|---|
| `symbol_id` | Stable, human-readable ID (§7.2) |
| `id_stability` | `stable` (name-based) or `positional` (depends on ordinal or signature) |
| `kind` | `function`, `method`, `class`, `struct`, `interface`, `trait`, `impl`, `route`, `config_block`, `doc_block` |
| `file_path` | Path relative to the workspace root |
| `line_range` | 1-based, inclusive; valid for the file version in `file_hash` |
| `file_hash` | SHA-256 of the file's raw bytes |
| `block_hash` | SHA-256 of the block's normalised text (§7.3) |
| `signature` | Declaration line(s) and types |
| `doc` | Docstring and rationale comments (`WHY:`, `NOTE:`, `INVARIANT:`, `HACK:`) |
| `tags` | e.g. `hub` (high-centrality module), `test`, `generated` |

**Code** is split into blocks with Tree-sitter. **Non-code** uses structure-aware chunking: Markdown by heading, YAML/JSON/TOML by key, SQL by statement, Dockerfile by stage, and fixed overlapping windows for anything else.

### 7.2. Symbol ID Grammar

```
symbol_id     := relative_path "::" scope_chain "::" symbol_name [ disambiguator ]
disambiguator := "#" sig_hash | "#ord" N
```

| Case | Rule | Example |
|---|---|---|
| Plain function / method | Scope chain + name | `src/auth/jwt.rs::JwtService::verify_token` |
| Rust trait implementation | Trait in angle brackets | `src/foo.rs::Foo::<Display>::fmt` |
| Rust impl on a concrete generic | Type arguments in angle brackets | `src/foo.rs::Foo::<String>::new` |
| Overloads (Java, C#, Kotlin) | Short hash of normalised parameter types | `src/UserRepo.java::UserRepo::save#a1b2c3` |
| TypeScript overloads | One block; declaration signatures belong to the implementation | `src/api.ts::Client::get` |
| Function bound to a name | Binding name | `src/routes.ts::handler` |
| Anonymous closure / default export | Parent + ordinal | `src/app.ts::setup::closure#ord2` |
| Markdown section | Heading slug path | `docs/auth.md::#authentication/refresh-tokens` |
| YAML / JSON / TOML key | JSONPath | `config/app.yaml::$.database.pool` |
| SQL statement | Statement kind and object | `migrations/003.sql::create_table:users` |
| Unstructured window | Ordinal | `scripts/deploy.sh::lines#ord3` |

IDs with a `#sig_hash` or `#ord` disambiguator are `positional`: they can change when a signature changes or a sibling is inserted. The Symbol Resolver handles this (§8.3).

### 7.3. Hashes
- **`file_hash`** detects whether anything in a file changed.
- **`block_hash`** is the unit of optimistic concurrency. Normalisation: line endings to LF, trailing whitespace removed, common indentation removed. Comments and blank lines inside the block are kept, because agents edit by exact text.
- Two agents editing different blocks of the same file never conflict at block level.

### 7.4. Index Store Contents

All structures below live in the memory of `cxd`, so there is exactly one copy per machine regardless of how many sessions are open. No cross-process sharing, locking or IPC over index data is needed.

| Structure | Scope | Notes |
|---|---|---|
| **Block store** | Shared by file hash and relative path | Identical files at the same relative path can share immutable parsed blocks |
| **Lexical index** | Base and delta per canonical worktree root | Eager **BM25S** CSC sparse matrix (Lù 2024); delta holds recently changed files with corpus-aware IDF; tombstones mask deleted or renamed blocks |
| **Code graph** | Per worktree, derived from blocks | Import edges, call sites, `interface → implementations`, DI bindings, module centrality |
| **History signals** | Per repository | Co-change between files from Git history, excluding bulk commits (formatting, renames, dependency updates); recent-edit set from the watcher |
| **Path map** | Per worktree | `relative_path → blob hash` |

With `index.persist` enabled, each canonical root has one versioned, checksummed
snapshot of parsed metadata and compiled postings in a private OS cache directory.
Snapshots are written by atomic rename and capped at 128 MiB each. On a full walk,
current exclusions and content hashes determine which metadata can be reused.
Block bodies come from current files. Only an exact file set and hash match permits
reuse of the compiled base. Changes rebuild corpus statistics; graphs and Git history
are always reconstructed. A corrupt or inaccessible cache is a cache miss.

The in-memory result key includes the canonical root and an internal generation,
so rebuilding at the same HEAD cannot revive old results. Linked worktrees also
check HEAD on access, since their Git metadata lies outside the watched directory.

### 7.5. Indexing Exclusions
The indexer uses path and content filters to skip the following files:
- Paths matched by `.gitignore`, including nested rules and negations. The full scan and watcher use the same `ignore::WalkBuilder` settings. Each watcher batch gets a fresh incremental matcher. Changes to an ignore file trigger a full walk for that worktree, including files that did not change. Existing `.cxignore` files remain supported through `index.extra_ignore_file`.
- Common secret-bearing paths by default: `.env*`, `*.pem`, `*.key`, `*.p12`, `id_rsa*`, `*.keystore`, `**/secrets/**`, `**/credentials*`.
- Generated or vendored code: `node_modules/`, `vendor/`, `dist/`, `build/`, `target/`, lockfiles, minified files, source maps.
- Binary files and files above a size limit.

---

## 8. Runtime Views

Views 8.1–8.4 run inside `cxd`. The MCP Bridge forwards messages unchanged and is omitted from them; its own behaviour is shown in §8.5.

### 8.1. `explore_codebase`

```mermaid
sequenceDiagram
    autonumber
    participant AG as Agent
    participant GW as MCP Gateway
    participant SCH as Scheduler
    participant CR as Candidate Retriever
    participant RE as Relevance Engine
    participant DM as Decision Model
    participant CA as Context Assembler

    AG->>GW: explore_codebase(intent, symbols, scope, root, budget)
    GW->>GW: validate root (allowlist, realpath)
    GW->>SCH: submit (deadline = now + 3 s)
    SCH->>CR: normalized query
    CR->>CR: retrieval signals → fusion → pin / bypass
    CR-->>SCH: candidate set
    alt model available and time allows
        SCH->>RE: candidates + remaining time
        RE->>DM: coarse pass (signatures)
        DM-->>RE: relevance probabilities
        RE->>DM: fine pass (bodies of survivors + pinned + bypass)
        DM-->>RE: level probabilities
        opt low confidence and time left
            RE->>CR: widen query from top files' symbols and imports
            CR-->>RE: new candidates
            RE->>DM: coarse pass on new candidates
            DM-->>RE: relevance probabilities
        end
        RE-->>CA: scored blocks
    else model down, loading, busy or out of time
        SCH-->>CA: candidates ranked by retrieval only (degraded)
    end
    CA->>CA: related definitions, DI groups, budget packing
    CA->>CA: read content from disk, compute hashes
    CA-->>AG: blocks + stats (+ low_confidence_hint)
```

#### Candidate Retrieval
Retrieval signals are plug-ins behind a common interface. They run in two groups:
- **Seed signals** work from the query alone: lexical search over symbol names, signatures, rationale comments and bodies (field-weighted); fuzzy matching on paths and symbol names.
- **Expansion signals** work from the top seeds: Git co-change, recent edits, import-graph neighbours, and hub modules when the task is architectural.

Before searching, intent words are matched to identifiers in their base form: an inflected word ("dispatches", "dependencies", "parsing") also queries its base form when that form exists in the index vocabulary. Task verbs (`explain`, `add`, `refactor`, ...) are not search terms unless the agent passes them in `keywords_or_symbols`. A body-only lexical ranking is fused as its own seed signal, so long implementations whose names do not repeat the query words can still rise.

Rankings are merged with **weighted Reciprocal Rank Fusion**, and scope hints apply a soft boost. Prose sections (Markdown and other doc chunks) are demoted, more strongly for non-`explain` tasks, and at most 12 of them enter the candidate set so translated or duplicated docs cannot crowd out code. Two rules override the fused ranking:
- **Pinning:** blocks whose *name* exactly matches a symbol the agent supplied bypass coarse filtering and are never returned below `skeleton`. Identifier-shaped words written in the intent itself (`jsonable_encoder`, `getCookie`, `OAuth2PasswordBearer`) also pin, but only on a case-sensitive match against a code block. Pinning never applies to body text, and the number of pinned blocks is capped.
- **Body-match bypass:** blocks with a strong lexical match *in the body* skip the coarse pass, so functions with generic names (`handle`, `process`) are judged on their content. The number of bypassed blocks is capped. Bypass only decides which pass scores a block; it does not move the block up the candidate order, which is also the degraded ranking.

For caller and reference queries, a pinned symbol also contributes up to 32 reverse call candidates per name (`related`). These are name-based hints, not verified type resolutions. Both model passes see explicit identifiers, preferred paths and scoped method names. When too few blocks survive the coarse pass, retrieval fills the fine pass up to six candidates, subject to the model limit. After packing, pinned full definitions appear first without displacing other blocks from the budget.

A further retrieval signal (for example, a small code-embedding retriever) can be added later behind the same interface without changing other components.

#### Relevance Scoring
By default, `limits.adaptive_reranking` answers a literal `Find`, `Show` or
`Locate` request for one uniquely pinned definition without entering the model queue.
This is not a degraded result: `stats.exact_lookup` is true and `stats.scored` is zero.
Other queries skip coarse filtering only when all candidates fit the fine-pass count limit.

The Relevance Engine uses a **coarse-to-fine** strategy to keep model input small:
- **Coarse pass:** the state contains the query and the *signatures* of all candidates; one `noul` question per block asks whether it is likely needed.
- **Fine pass:** the state contains the query and the *bodies* of the coarse survivors, pinned and bypassed blocks; one `score` question per block places it on the ordered scale `drop < skeleton < full`. If the runtime lacks `score`, two `noul` questions per block (relevant? needs full body?) are used instead.

Both passes respect the 64-question limit by construction. Bodies longer than a line limit are shown as **keyword-centred windows**: signature, rationale comments, a few lines around each query-term match, then head and tail lines with omission markers. A block judged `full` is always returned complete from disk.

Each block in a state is wrapped with a short request-local ID and a closing tag (`[B07] … [/B07]`); the mapping to `symbol_id` never leaves the server.

Probabilities become levels through configurable thresholds calibrated on evaluation data. When the best `full` probability is low across the board, the engine treats the query as a vocabulary mismatch: it widens the query once if time remains, otherwise it returns a `low_confidence_hint` (likely modules and symbol names) so the agent can refine its request.

#### Context Assembly
- **Related definitions:** for each `full` block, called symbols are resolved locally first, then through the file's imports, then repo-wide only when exactly one candidate exists. A small, capped number of definitions is added as `skeleton`.
- **Dependency injection:** when a `full` block calls an interface with several implementations and static wiring (`@Injectable`, `@Bean`, `fx.Provide`, `Depends(...)`, constructor wiring) does not resolve it to one, **all** implementations are returned as `skeleton` with `ambiguous_di: true` and a shared `di_group`. The model may reorder them but never removes any.
- **Budget packing:** `token_budget` covers the whole response including metadata. Order of inclusion: `full` blocks by probability (demoted to `skeleton` if they do not fit), pinned blocks, other `skeleton` blocks, DI group members, related definitions. Token estimates are deliberately conservative.

### 8.2. Degraded Path
The Scheduler takes the degraded path when the model daemon is unreachable, is still loading, the queue wait would exceed the deadline, or a scoring pass would not finish in time. The response then contains candidates ranked by retrieval only, levels assigned by rank, pinning rules still applied, and `degraded: true` with a reason. The agent always gets an answer within the deadline.

### 8.3. `resolve_symbol`

```mermaid
sequenceDiagram
    autonumber
    participant AG as Agent
    participant GW as MCP Gateway
    participant SR as Symbol Resolver
    participant IS as Index Store

    AG->>GW: resolve_symbol(root, symbol_id, block_hash?)
    GW->>SR: validated request
    SR->>IS: exact lookup (base + delta − tombstones)
    alt found
        SR->>SR: compare block_hash → unchanged / modified
    else not found
        SR->>IS: same file, name without disambiguator
        SR->>IS: renamed file (Git rename detection)
        SR->>IS: repo-wide by name
        SR->>SR: rank by content similarity → moved / ambiguous / deleted
    end
    SR-->>AG: status + current block (+ candidates if ambiguous)
```

The tool serves three purposes, because MCP cannot force an agent to call a check before editing:
- **Recovery** for clients that edit by exact text (Claude Code): when an edit fails because the text changed, the agent gets the block's current content and location in one call.
- **Optimistic concurrency check** for clients that edit by line numbers.
- **Expansion** of a `skeleton` block to its full body.

### 8.4. File Change

```mermaid
sequenceDiagram
    autonumber
    participant FS as Workspace
    participant WI as Workspace Indexer
    participant IS as Index Store

    FS-->>WI: file changed / created / deleted / renamed
    WI->>WI: debounce, coalesce per file
    WI->>WI: full-file re-parse → blocks, hashes, edges
    WI->>IS: upsert into worktree delta; tombstone removed blocks
    WI->>IS: update graph edges and recent-edit set
    opt delta too large, or branch switch
        WI->>IS: rebuild base index in background (old base + delta served meanwhile)
    end
```

### 8.5. Session Start and Daemon Lifecycle

```mermaid
sequenceDiagram
    autonumber
    participant AG as Agent
    participant BR as cx mcp (bridge)
    participant LK as Start lock file
    participant D as cxd
    participant DM as Decision Model

    AG->>BR: spawn (stdio)
    BR->>D: connect to socket
    alt daemon not running
        BR->>LK: acquire exclusive lock
        BR->>D: connect again (another bridge may have started it)
        opt still not running
            BR->>D: start detached daemon
            BR->>D: wait until socket is ready
        end
        BR->>LK: release lock
    end
    BR->>D: handshake (protocol version, client name)
    alt versions incompatible
        BR->>D: request graceful restart (drain in-flight requests)
        BR->>D: start new daemon, handshake again
    end
    D->>D: register session
    D->>DM: warm-up request (if model idle-unloaded)
    loop session lifetime
        AG->>BR: MCP request (stdio)
        BR->>D: forward (socket)
        D-->>BR: MCP response
        BR-->>AG: forward (stdio)
    end
    AG->>BR: exit
    BR->>D: disconnect
    D->>D: unregister session; release worktree references
    Note over D: worktree state evicted after idle period;<br/>daemon exits after no sessions for a configured time
```

- **Single instance:** the start lock and the re-check after acquiring it guarantee that concurrent bridges start at most one daemon.
- **Version safety:** bridge and daemon exchange a protocol version before any MCP traffic; an upgrade replaces the old daemon instead of mixing versions.
- **Crash recovery:** if the socket closes unexpectedly, the bridge restarts the daemon through the same lock procedure and retries the in-flight request once (both tools are read-only, so retries are safe). The first requests after a restart may report `index_state: "warming"`.
- **First workspace use:** the first request for a new `workspace_root` registers it with the Session & Workspace Manager, which starts indexing and watching. Later sessions on the same worktree reuse it immediately.

---

## 9. Interface Contracts

### 9.1. MCP Tool: `explore_codebase`

**Description shown to agents**
> Find the code relevant to a task in this workspace. Returns full bodies for core logic and signatures for related code, read directly from disk. Put exact identifiers you already know in `keywords_or_symbols`. Use `resolve_symbol` to get the current version of a block, to expand a skeleton, or after an edit fails.

**Input**

```json
{
  "type": "object",
  "required": ["intent", "workspace_root"],
  "properties": {
    "intent": {
      "type": "string",
      "maxLength": 500,
      "description": "One or two sentences on what you need to understand or change."
    },
    "keywords_or_symbols": {
      "type": "array", "items": { "type": "string" }, "maxItems": 20,
      "description": "Exact identifiers, error codes, routes or file names you already know."
    },
    "task_type": {
      "type": "string",
      "enum": ["bugfix", "feature", "refactor", "architecture", "explain", "test"],
      "default": "explain"
    },
    "scope_hints": {
      "type": "array", "items": { "type": "string" }, "maxItems": 10,
      "description": "Paths likely involved. Boosts ranking; does not filter."
    },
    "workspace_root": {
      "type": "string",
      "description": "Absolute path of the repository or worktree root."
    },
    "token_budget": {
      "type": "integer", "minimum": 1000, "maximum": 20000, "default": 6000
    }
  }
}
```

**Output**

```json
{
  "stats": {
    "index_version": "base:3f2a9c1+delta:17",
    "index_state": "ready",
    "candidates": 50,
    "scored": 38,
    "pinned": 2,
    "degraded": false,
    "degraded_reason": null,
    "widened_query": false,
    "latency_ms": 1584,
    "estimated_tokens": 5420,
    "budget_exhausted": false,
    "max_p_full": 0.82
  },
  "blocks": [
    {
      "symbol_id": "src/auth/jwt.rs::JwtService::verify_token",
      "id_stability": "stable",
      "kind": "method",
      "file_path": "src/auth/jwt.rs",
      "file_hash": "a3f9c2e1…",
      "block_hash": "7be0d4f2…",
      "line_range": [45, 98],
      "level": "full",
      "p_full": 0.82,
      "reasons": ["lexical", "pinned"],
      "pinned": true,
      "ambiguous_di": false,
      "di_group": null,
      "related_to": null,
      "content": "pub fn verify_token(&self, token: &str) -> Result<Claims, AuthError> { … }"
    }
  ],
  "low_confidence_hint": null
}
```

| Field | Values |
|---|---|
| `index_state` | `ready`, `warming` (first build), `rebuilding` (background rebuild) |
| `degraded_reason` | `model_unavailable`, `model_loading`, `queue_timeout`, `deadline`, `index_warming` |
| `reasons` | `lexical`, `fuzzy`, `cochange`, `recent`, `import`, `hub`, `pinned`, `body_match`, `widened`, `related`, `di_impl` |
| `level` | `full`, `skeleton` |
| `low_confidence_hint` | `{ suggested_scopes[], suggested_symbols[], message }` |

### 9.2. MCP Tool: `resolve_symbol`

**Description shown to agents**
> Get the current version of a code block by `symbol_id`. Use it when an edit fails because the text no longer matches, to get the full body of a block returned as a skeleton, or before line-based edits. Pass the `block_hash` you last saw to learn whether the block changed.

**Input**

```json
{
  "type": "object",
  "required": ["workspace_root", "symbol_id"],
  "properties": {
    "workspace_root": { "type": "string" },
    "symbol_id": { "type": "string" },
    "block_hash": { "type": "string" },
    "include_content": { "type": "boolean", "default": true }
  }
}
```

**Output**

```json
{
  "status": "modified",
  "symbol_id": "src/auth/jwt.rs::JwtService::verify_token",
  "file_path": "src/auth/jwt.rs",
  "file_hash": "d04b…",
  "block_hash": "91c3…",
  "line_range": [52, 105],
  "content": "pub fn verify_token(…) { … }",
  "candidates": null
}
```

| `status` | Meaning |
|---|---|
| `unchanged` | Same ID and `block_hash`; location may have moved |
| `modified` | Same ID, different `block_hash` |
| `moved` | Found under a new ID or file; response carries the new `symbol_id` |
| `ambiguous` | Several plausible matches; `candidates` lists them with similarity |
| `deleted` | No acceptable match |

### 9.3. Decision Model Port
Backend-neutral contract between the Relevance Engine and any runtime.

```
score(state: Text, questions: Map<QuestionId, Question>, deadline) -> Map<QuestionId, Answer>

Question := Noul(instructions)
          | Score(instructions, levels: [drop, skeleton, full])

Answer   := { probabilities: Map<Option, Float>, confidence: Float }

capabilities() -> { question_types, max_questions, context_window }
```

Adapters exist per runtime (Ollama `/v1/systemone`, SGLang, vLLM). The Relevance Engine selects its question formulation from `capabilities()`, so switching runtimes requires no change elsewhere.

### 9.4. Error Contract
MCP tool errors include `error.code`, `error.message` and `error.suggestion`.
Degraded or empty searches and ambiguous or deleted symbols can return a top-level
`suggestion` on a successful response. These hints do not change the error or status codes.

| Code | When |
|---|---|
| `WORKSPACE_NOT_ALLOWED` | `workspace_root` not in the allowlist; the message names the `cx add` command to allow it, or lists the allowed repositories when the path is a parent of several |
| `PATH_OUTSIDE_ROOT` | Resolved path escapes the root |
| `WORKSPACE_NOT_INDEXED` | First request for a workspace while indexing has not produced any blocks yet |
| `INVALID_INPUT` | Schema violation |
| `ENGINE_UNAVAILABLE` | Returned by the bridge when it cannot start or reach `cxd` after one restart attempt |

Model problems are never errors; they produce degraded responses.

### 9.5. Bridge ↔ Daemon Protocol
- **Transport:** Unix domain socket, newline-delimited JSON-RPC 2.0.
- **Handshake:** the first message from the bridge is `cx/hello { protocol_version, bridge_version, client_name, pid }`; the daemon answers with its own versions and a `session_id`.
- **Payload:** after the handshake, MCP messages are forwarded verbatim in both directions. The daemon is a complete MCP server; the bridge does not parse tool calls.
- **Control messages** (bridge -> daemon only): `cx/hello`, `cx/status`, `cx/shutdown` (graceful restart for upgrades or CLI `cx shutdown`).

---

## 10. Deployment View

```mermaid
flowchart TB
    subgraph Mac[Developer Mac · Apple Silicon · 48 GB]
        subgraph A1[Agent session 1]
            CC1[Claude Code]
            BR1[cx mcp<br/>stdio bridge]
        end
        subgraph A2[Agent session 2]
            CC2[Zed / dsh]
            BR2[cx mcp<br/>stdio bridge]
        end
        D[cxd<br/>engine daemon<br/>index · watchers · scheduler · cache]
        SOCK{{Unix socket<br/>0600, per user}}
        DMD[(Decision model daemon<br/>Ollama or SGLang/vLLM<br/>localhost)]
        WT1[(Worktree A)]
        WT2[(Worktree B)]
    end

    CC1 ---|stdio| BR1
    CC2 ---|stdio| BR2
    BR1 --> SOCK
    BR2 --> SOCK
    SOCK --> D
    D -->|HTTP| DMD
    D -->|read, watch| WT1
    D -->|read, watch| WT2
```

| Process | Instances | Lifetime | Holds |
|---|---|---|---|
| `cx mcp` (bridge) | One per agent session | Spawned and killed by the agent | Nothing beyond the open connection |
| `cxd` (engine) | One per user per machine | Started on demand by the first bridge; exits after no sessions for a configured idle time | Index Store, watchers, scheduler queue, result cache, session registry |
| Decision model daemon | One per machine | Managed by its runtime (Ollama service, or a launch agent for SGLang/vLLM) | Model weights and KV cache |

- **Warm restarts:** closing and reopening an agent session reconnects to the running `cxd`; the index, watchers and cache are still warm.
- **Model lifecycle:** the model loads once and unloads after an idle period. `cxd` sends a warm-up request when a session connects and the model is unloaded; requests during loading take the degraded path.
- **Memory:** dominated by the model weights (about 18 GB in bf16) plus a small KV cache for short states. Index memory scales with repository size and exists once per machine; per-worktree state is evicted when a worktree has been unused for a while.
- **Socket location:** a per-user runtime directory (for example `$TMPDIR/cx-$UID/cxd.sock` on macOS), with the start lock file next to it.

**Configuration** (single file, read at start):

```yaml
daemon:
  socket: auto                 # per-user runtime directory
  idle_exit: 30m               # exit when no session has been connected this long
  worktree_idle_evict: 60m     # drop per-worktree state when unused this long
workspaces:
  allow: [/Users/thu/code, /Users/thu/worktrees]
model:
  backend: ollama              # ollama | remote | sglang | vllm | mock
  url: http://127.0.0.1:11434  # or remote endpoint (env: CX_MODEL_URL)
  model: clef-flash:latest     # decision model name (env: CX_MODEL_NAME)
  # api_key_env: CX_API_KEY    # optional env var for Bearer token
  idle_unload: 15m
  warmup_on_start: true
limits:
  deadline_ms: 3000
  default_token_budget: 6000
  client_max_output_tokens: 20000   # keep below the client's MCP output limit
  max_concurrent_model_requests: 1
index:
  max_file_bytes: 1048576
lsp:
  enabled: true                # optional LSP enrichment (references/implementations)
  request_timeout_ms: 800
```

---

## 11. Cross-Cutting Concerns

### 11.1. Security
- The workspace policy checks the canonical `workspace_root` against the allowlist. Workspace file paths must resolve inside the selected root, including when a path contains parent components or symlinks.
- A parent folder that is not itself allowed but contains exactly one allowed root resolves to that root. The response carries `resolved_workspace_root`. Multiple matches require the caller to choose a root. A subdirectory of an allowed root keeps its own scope.
- Worktree indexes are separate, but sessions on the same daemon share the allowlist. There are no per-agent grants.
- The exclusions in section 7.5 filter files. They do not redact sensitive values embedded in otherwise eligible code.
- The three MCP tools are read-only with respect to workspace code. Index snapshots and optional model traces are local data. Remote scoring sends task and candidate excerpts to the configured endpoint. Clients control how they handle returned code. See [Security and privacy](../README.md#security-and-privacy).
- The engine socket lives in a per-user directory with mode `0700`, the socket itself `0600`. The daemon checks the peer's user ID using `UnixStream::peer_cred()` and rejects other users.
- The engine does not listen on any TCP port.

### 11.2. Concurrency and Consistency
- **Model access** is serialised through a single, machine-wide queue in `cxd`, so requests from all sessions are ordered against each other. Each request carries a deadline; if the expected wait plus its own scoring would exceed it, the request takes the degraded path instead of waiting.
- **Result cache:** shared by all sessions. Identical requests against the same index version within a short window return the cached response, even if they come from different agents.
- **One watcher per worktree:** sessions on the same worktree share one watcher and one delta, so they always see the same index version.
- **Index updates** are copy-on-write per worktree delta; a request sees one consistent index version, reported as `index_version`.
- **Edits by agents** are detected at block level through `block_hash`; `line_range` is advisory and tied to `file_hash`.

### 11.3. Performance
- All retrieval and graph work runs in memory against precomputed structures; the model is the only expensive step.
- Model input size is bounded by design: candidate count, coarse signatures, capped fine-pass set, line-limited windows.
- Every optional step (query widening, DI reordering) is skipped when the remaining time does not allow it.

### 11.4. Observability
- One structured log record per request: normalised query, candidate list with per-signal ranks, model probabilities, final levels, timings per component, degraded reason.
- Optional trace mode stores the exact model inputs for offline analysis.
- Counters: latency percentiles per component, degraded rate by reason, query-widening rate, budget exhaustion rate, `resolve_symbol` status distribution.
- Logs and traces stay on the machine.

### 11.5. Extensibility
| Extension point | Interface |
|---|---|
| New language | Parser plug-in: Tree-sitter grammar + queries for blocks, imports, calls, DI patterns + ID rules |
| New non-code format | Chunker plug-in |
| New retrieval signal | Retriever plug-in returning a ranked list; added to fusion with a weight |
| New model runtime | Decision Model Port adapter |
| New MCP client | No change; only `client_max_output_tokens` in config |

---

## 12. Architecture Decisions

| # | Decision | Alternatives considered | Rationale |
|---|---|---|---|
| AD-1 | Use a **decision model** for relevance, never a generative model | Small LLM ranking or pointing | Fixed option set rules out invented content; prefill-only is cheaper and more predictable |
| AD-2 | **Deterministic retrieval with signal fusion** as the candidate source; embeddings optional later | Embedding-first retrieval | Exact identifiers dominate code queries; no embedding model to host or re-index; fusion keeps the door open |
| AD-3 | **Tree-sitter heuristics** for structure, imports, calls and DI | Live LSP per language | Fast, uniform across languages, no daemons per language; ambiguity handled non-destructively |
| AD-4 | Address code by **`symbol_id` + `block_hash`**, line numbers advisory | Line ranges | Survives concurrent edits; block-level conflict detection |
| AD-5 | **Coarse-to-fine scoring** | One pass over all candidate bodies | Keeps prefill size, and therefore latency, bounded |
| AD-6 | **Shared model daemon** behind a port | Model loaded inside each MCP server | One copy of the weights for all sessions; runtime replaceable |
| AD-7 | **Degraded mode** instead of errors when the model is unavailable | Fail the request | Agents always get context within the deadline |
| AD-8 | **Non-destructive DI disambiguation** | Let the model pick one implementation | Runtime configuration often decides; dropping a real implementation is worse than an extra skeleton |
| AD-9 | **Read-only tools**; recovery via `resolve_symbol` | Server-side edits with OCC | MCP cannot enforce pre-edit checks; agents already have edit tools |
| AD-10 | **Thin stdio bridge per session + one engine daemon per machine** over a Unix socket | (a) Full MCP server per session; (b) per-session servers sharing an on-disk index (SQLite/LMDB/mmap); (c) daemon exposing MCP over localhost HTTP only | (a) cannot share a scheduler, cache or index and loses the index when a session closes; (b) adds locking and IPC complexity and still duplicates watchers and queues; (c) not every client supports HTTP MCP, and a TCP port is reachable by any local process. A Unix socket with user-only permissions keeps all state in one place and works with stdio-only clients |

---

## 13. Architecture Verification

The design rests on assumptions A1–A4 (§4.3). Each has a measurement that confirms it or triggers a design change.

| Assumption | Measurement | If it does not hold |
|---|---|---|
| **A1 latency** | Model request latency vs state size on the target Mac, warm and cold; latency under 2–3 concurrent requests | Smaller fine-pass set and windows; quantised weights if available; or a higher deadline |
| **A2 schema** | Runtime support for `noul` and `score` with per-option probabilities | Two-`noul` formulation; or a different runtime behind the port |
| **A3 recall** | Share of ground-truth blocks in the candidate set, with and without exact symbols in the query | Add an embedding retriever to fusion; adjust signal weights |
| **A4 attribution** | Agreement of block levels when block order and ID format are shuffled | Smaller states per request; stronger delimiters |

**End-to-end value** is checked against agent-native exploration (for example Claude Code with its Explore subagent and `grep`/`read`) on tasks taken from real repository history: agent turns and tokens until the first edit, wall-clock time, and task success. `cx` is worth adopting only if it reduces turns or tokens without lowering task success.

---

## 14. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| Local prefill slower than assumed | Latency target missed; frequent degraded responses | Bounded model input (AD-5); deadline-aware skipping; runtime and quantisation swappable behind the port |
| Candidate retrieval misses code with unfamiliar wording | Relevant code never reaches the model | Multiple signals; query widening; `low_confidence_hint`; optional embedding retriever |
| Model mis-attributes questions in long states | Wrong levels for some blocks | Delimited blocks with closing tags; verification (A4); smaller states if needed |
| Positional IDs change after edits | Agents hold stale IDs | `id_stability` flag; resolver falls back to name and content similarity |
| Name-based call resolution over-expands | Budget spent on irrelevant definitions | Import-scoped resolution; repo-wide only when unique; capped expansion |
| Several agents share one model | Queueing delays | Machine-wide deadline-aware queue; degraded path; shared result cache |
| Engine daemon crashes | All sessions lose context service at once | Bridge restarts the daemon and retries once; read-only requests are safe to retry; requests answered from a warming index until rebuilt |
| Stale daemon after an upgrade | Old engine serves new bridges | Protocol version handshake; graceful restart on mismatch |
| Two bridges start simultaneously | Two daemons competing for the socket | Start lock with re-check after acquiring it |
| Index includes sensitive files | Secrets exposed to agents | Default exclusions; `.gitignore`; allowlisted roots |
| Large monorepos exceed in-memory index capacity | Memory pressure; slow rebuilds | Content-addressed sharing; persisted base index; native indexer if needed (open question) |

---

## 15. Open Questions

1. **Quantisation:** is a 4-bit or 8-bit build of `clef-flash` available for the chosen runtime, and how close is its judgement to bf16?
2. **Language set:** confirm the initial five languages, or prioritise Kotlin/Swift for work repositories.
3. **Index persistence:** memory-only, or persisted base index per commit for faster restarts?
4. **Scale limit:** at what repository size should the Rust BM25S in-memory index persist or shard base commit trees on disk?
5. **Hub modules:** keep the `hub` signal for architecture tasks, or drop it if it adds noise in practice?
6. **Daemon start-up:** keep on-demand start by the bridge only, or also offer a `launchd` agent so `cxd` is warm at login?
7. **HTTP transport:** additionally expose MCP over a local HTTP transport for clients that support it, so they can skip the bridge? (Would need origin checks and a token, see AD-10.)
