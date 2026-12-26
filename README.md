# aicodemem

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE)

A cross-AI-client **memory hub**, written in Rust as a single binary that runs
as a daemon, a CLI, and a local web server.

aicodemem polls the session history of your AI coding clients — **Claude Code**,
**Codex**, and **OpenCode** — distills durable engineering experience from it
(heuristic signal mining + LLM semantic summarization), and maintains a single
source-of-truth knowledge base built on the **LLM Wiki** architecture. It then
*projects* that knowledge back into each client's own memory format (a global
layer and a per-project layer), so lessons learned in one client and one project
become available across all of them.

A local web UI lets you browse and edit the wiki and configure LLM credentials.

Everything lives under `~/.aicodemem/`; the config file is
`~/.aicodemem/settings.toml`.

> Status: all 15 implementation plans complete. Rust `0.1.0`, 240+ tests green.
> The OpenCode adapter reads a private SQLite schema and is marked
> **experimental**.

## Why aicodemem

AI coding agents forget everything between sessions. You solve the same peer-dep
conflict, hit the same test flake, and re-explain the same project conventions
over and over. aicodemem closes that loop:

- **Zero-intrusion capture.** It only *reads* client history by polling — no
  hooks, no wrappers, no changes to how you use your tools. It can replay your
  entire history and naturally tells finished sessions apart from in-progress
  ones.
- **Learns from what went wrong.** User corrections, interrupts, and
  clarifications are treated as first-class *negative signals* — the
  highest-signal evidence of what the AI got wrong — and promoted into
  decay-exempt pitfall pages when they recur across sessions.
- **Single source of truth, controlled projection.** The wiki is the only place
  knowledge lives. Projections write only inside sentinel-marked managed blocks
  and **never touch content you wrote by hand**.
- **Cost-aware.** Most low-signal sessions are skipped without spending a single
  token; the full LLM budget is reserved for sessions with real experience worth
  keeping.

## How it works

```
┌──────────────────────────────────────────────────────────┐
│                      aicodemem daemon                      │
│  ┌─────────┐    ┌────────────┐    ┌──────────────┐         │
│  │ Scanner │──▶ │ Extractor  │──▶ │  LLM Wiki    │         │
│  │ (poll)  │    │(heuristics │    │  knowledge   │         │
│  └─────────┘    │  + LLM)    │    │  base        │         │
│  read-only      └────────────┘    └──────┬───────┘         │
│  session logs   signals + cursors         │                │
│                 (SQLite metadata)    ┌────┴─────┐          │
│                                      │Projector │          │
│                              global  │          │ project  │
│                            ~/.claude etc.  <root>/.aicodemem│
│  ┌──────────────────────────────────────────────────────┐ │
│  │ axum HTTP (127.0.0.1 + token) — web UI + REST API     │ │
│  └──────────────────────────────────────────────────────┘ │
└──────────────────────────────────────────────────────────┘
```

Four subsystems:

- **Scanner** — polls the three clients and reads incrementally. JSONL clients
  (Claude Code, Codex) use an `mtime + size + byte-offset` cursor; OpenCode uses
  a monotonic `session_message.seq` cursor over its SQLite store. A *quiet
  period* (default 4h without file growth) marks a session `complete` before it
  is ever ingested, so half-finished sessions are never summarized.
- **Extractor** — mines local, token-free signals (repeated commands,
  error-then-fix, retry storms, and the three negative signals), then tiers each
  session into **skip / light / full** and only calls the LLM when it is worth
  it. The LLM returns structured JSON file operations; the daemon validates and
  commits them through a crash-consistent `file_ops` journal.
- **LLM Wiki** — inter-linked markdown under `~/.aicodemem/wiki/`, owned and
  maintained by the LLM. Pages carry a `tier` (`working` / `episodic` /
  `semantic` / `procedural`); episodic pages decay by age and cold pages are
  soft-deleted into `.archive/` (recoverable). Retrieval is SQLite FTS5 (bm25)
  as the baseline, with **optional** sqlite-vec vector search fused via RRF
  (k=60) — vector is a soft dependency that silently degrades to pure FTS5.
- **Projector** — writes a global layer (`~/.claude/aicodemem.md` etc., imported
  from `CLAUDE.md`/`AGENTS.md` managed blocks) and a per-project layer
  (`<project>/.aicodemem/memory.md`). All writes are path-confined, atomic, and
  scoped to aicodemem's own managed blocks.

## Privacy & security

- **Redaction before send.** Every session-derived string is run through a
  secret/credential redactor before it is placed in any LLM prompt or embedding
  request (API keys, bearer tokens, private-key blocks, `.env`-style secrets,
  DB connection strings, …). This applies to ingest, lint, **and** embedding.
- **Privacy policy is configurable** via `[extract].llm_privacy`: `redact`
  (default), `local_only` (only send to a local endpoint), `confirm`, or
  `disabled` (heuristics only, no external LLM).
- **Credentials at rest.** The LLM API key is encrypted with AES-256-GCM under a
  local `master.key` (fresh random nonce per encryption). The web UI only ever
  shows a masked key. The threat model is honest: on-disk key + ciphertext
  protect against *the config being copied elsewhere*, not against an attacker
  who already has read access to your files as you.
- **Local-only web.** The server binds `127.0.0.1`, authenticates with a bearer
  token (never a cookie), enforces a `Host` allowlist and `Origin` checks
  (anti-CSRF / DNS-rebinding), ships a strict CSP, and sanitizes wiki markdown
  before rendering (anti-XSS).
- **Sensitive files** (`master.key`, `web.token`, `settings.toml`) are created
  `0600` under a `0700` parent, and logs never record credentials or payload
  bodies unless you explicitly opt in.

> Redaction is best-effort, not absolute. For highly sensitive projects prefer
> `local_only` or `disabled`.

## Requirements

- **Rust** 1.75+ (SQLite is bundled via `rusqlite`; no system SQLite needed).
- **An LLM endpoint** — any OpenAI-compatible `/chat/completions` provider
  (OpenAI, OpenRouter, DeepSeek, Kimi, local ollama/vLLM, …) or Anthropic's
  native `/v1/messages`. Fully optional: with no LLM configured, the daemon
  still scans and mines signals, just without semantic ingest.
- **pnpm + Node** — only if you want the web UI embedded in the binary (the
  `embed-web` feature). A plain build needs no Node at all.

## Install

Clone and build the binary:

```bash
git clone https://github.com/dfbb/AiCodeMem.git
cd AiCodeMem

# Plain build — no web UI embedded, no Node required.
cargo build --release

# Or: build with the web UI embedded into the binary (needs pnpm + Node).
cargo build --release --features embed-web
```

The binary is at `target/release/aicodemem`.

## Getting started

```bash
# 1. Store your LLM API key (encrypted into settings.toml).
aicodemem key-set "sk-..." --provider openai

# 2. Run a single scan in the foreground with live colored progress.
aicodemem scan --once

# 3. Or run the resident daemon (scheduled scan/ingest/lint/project + web).
aicodemem daemon
```

On first run aicodemem creates `~/.aicodemem/`, generates a `master.key` and a
web login token (printed once to the terminal), and initializes the wiki.

To open the web UI, start the daemon and browse to `http://127.0.0.1:7420`, then
log in with the printed token. Reset the token any time with
`aicodemem web reset-key`.

## Commands

| Command | What it does |
|---------|--------------|
| `aicodemem daemon` | Resident loop: scheduled scan → ingest → lint → project, plus the web server. Logs to a file at `info` level. |
| `aicodemem debug` | Same full loop in the foreground with forced `debug` logging to stdout. For development and troubleshooting. |
| `aicodemem scan --once` | Trigger one scan pass, printing colored ASCII progress. |
| `aicodemem scan --reset` | Wipe the entire memory store and rebuild from scratch. High-risk: prompts for confirmation (`--yes` in non-interactive mode) and auto-backs-up `wiki/` to `~/.aicodemem/backups/` first (`--no-backup` to skip). |
| `aicodemem key-set <KEY>` | Encrypt and store the LLM API key (`--provider openai\|anthropic`). |
| `aicodemem web reset-key` | Regenerate and print the web login token. |
| `aicodemem status` | Show daemon status, per-client cursors, and active projects. |

All commands accept `--log-level crit\|info\|debug` to override the configured
level.

## Configuration

Settings live in `~/.aicodemem/settings.toml` and can also be edited from the web
UI. Key sections:

```toml
[llm]
provider = "openai"                     # openai | anthropic
base_url = "https://api.openai.com/v1"
model    = "gpt-4o"
# api_key_enc is written by `key-set` — AES-GCM, never plaintext.

[scan]
interval_secs     = 300                  # poll interval
quiet_period_secs = 14400                # 4h; a session must be idle this long before ingest
clients           = ["claude_code", "codex", "opencode"]

[extract]
llm_privacy                       = "redact"  # redact | local_only | confirm | disabled
negative_signal_promote_threshold = 3         # recurring negative signal → procedural pitfall
ingest_tier_skip_max_signals      = 0         # ≤ this many signals → skip (no LLM)
ingest_tier_full_min_signals      = 4         # ≥ this or any negative signal → full ingest

[retrieval]
vector_enabled     = true                # sqlite-vec; degrades to pure FTS5 if unavailable
embedding_provider = "openrouter"        # openrouter (remote) | local (on-device)
rrf_k              = 60

[decay]
lambda              = 0.02               # ~35-day half-life
cold_threshold      = 0.20               # below this an episodic page is archived
forget_mode         = "archive"          # archive (soft-delete) | hard
sweep_interval_secs = 86400

[web]
bind = "127.0.0.1"
port = 7420

[logging]
level = "info"                           # crit | info | debug
```

Every field has a sensible default; edit only what you need. The knowledge-base
architecture is described in [`docs/llm-wiki.md`](docs/llm-wiki.md).

## Client coverage

| Client | Source | Format | Status |
|--------|--------|--------|--------|
| Claude Code | `~/.claude/projects/<encoded>/*.jsonl` | message-level JSONL | stable |
| Codex | `~/.codex/sessions/**/rollout-*.jsonl` | event-level JSONL | stable |
| OpenCode | `$XDG_DATA_HOME/opencode/opencode.db` | SQLite (read-only) | experimental |

## Development

```bash
cargo test            # Rust test suite
cargo clippy          # lints
cargo build           # plain binary (no web UI)

# Web UI (React 19 + TypeScript + Vite):
pnpm -C web install
pnpm -C web dev       # dev server
pnpm -C web build     # production build into web/dist
pnpm -C web test      # vitest (headless browser)
```

The web frontend is a React + TypeScript + Vite single-page app. Building the
Rust binary with `--features embed-web` runs the web build automatically and
embeds `web/dist` into the binary; the plain build serves nothing and needs no
Node toolchain.

## Non-goals

- No real-time hook capture — polling only.
- No hard dependency on an external vector database; vector search is an optional
  enhancement over sqlite-vec that degrades to FTS5.
- No full agent runtime inside aicodemem — the LLM only returns structured file
  operations that the daemon executes.
- No multi-user or remote access — `127.0.0.1` only.

## License

MIT + No Capture License (MITNC-1.1). See [LICENSE](LICENSE).
