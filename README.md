# Conduit

**Conduit** is a lightweight, high-performance **Global Meta-MCP Router** written in Rust.

Instead of registering dozens of MCP servers in every AI CLI (Claude Code, Gemini CLI, OpenCode, Codex, Cursor, etc.) — which bloats the initial system prompt with thousands of tokens and keeps idle child processes consuming RAM — you register **one single binary (`conduit`)** exposing compact meta-tools (~600 tokens).

Conduit discovers and loads Markdown skills on demand, lazy-spawns stdio/HTTP/SSE MCP servers only when needed, multiplexes JSON-RPC 2.0 requests safely, enforces security policies & secret redaction, tracks latency & token FinOps savings, and automatically shuts down idle MCP servers via per-server TTL timers.

---

## Features (`v0.5.0`)

- **100% Global by Default**: Global config (`~/.config/conduit/config.toml`), skills catalog, SQLite FTS5 cache (`~/.local/share/conduit/catalog.db`), and file logs (`~/.local/state/conduit/conduit.log`).
- **Optional Project Link (`conduit.md` / `.conduit.md` / `conduit.local.md`)**: Hierarchical discovery up to `.git` root, `.env`/`.env.local` loading, `strict: true` isolation, stack auto-detection (`conduit init --detect`), and virtual `project` skill.
- **Multi-Transport MCP Support**: Stdio (`npx`, `uvx`, native binaries), Streamable HTTP (`transport = "http"`), and classic SSE (`transport = "sse"`) with `${VAR}` header expansion, plus full **MCP Resources** (`resources/list`, `resources/read`) and **MCP Prompts** (`prompts/list`, `prompts/get`).
- **Resilient Process Supervisor**: Dedicated process groups (`setpgid`), Linux `PR_SET_PDEATHSIG`, 100-line `stderr` ring buffer, auto-restart with exponential backoff, Circuit Breaker, `max_inflight` semaphore, `eager` pre-warming, keep-alive (`idle_timeout_secs = 0`), healthcheck `ping`, `cwd`, and `env_clear`.
- **Hybrid Search & Live Watch Mode**: SQLite FTS5 + `nucleo-matcher` fuzzy scoring, incremental indexing (`mtime` + SHA-256), `.conduitignore`, skill linter, *"Did you mean?"* suggestions, `requires` dependencies, `deprecated`/`replaced_by`, `{{var}}` templating, `max_tokens` budgeting, and live `SkillWatcher` hot-reload.
- **Smart Routing Middleware**: `allow_tools`/`deny_tools` globs, read-only `ResponseCache` with TTL, smart output truncation (saving oversized outputs to disk), `default_args`/`locked_args`, and `fallback_server` failover.
- **Security & Governance**: Automatic secret/JWT redaction in outputs & logs, immutable SHA-256 hash-chained `audit.jsonl`, `PolicyEngine` (`--read-only` + per-MCP/global RPM rate limiting), Tool Poisoning / Schema Drift detection (`drift_alerts`), and `conduit security audit`.
- **Observability & Token FinOps**: SQLite `MetricsStore` (P50/P95/P99 latency, cold starts, cache hits, top tools), Prometheus `/metrics`, Token & USD FinOps savings (`conduit stats --tokens`), structured JSON logs, and JSON-RPC Session Record & Replay (`--record` / `conduit replay`).
- **Multi-Client Daemon & HTTP Server Mode**: Shared Unix Domain Socket daemon (`conduit daemon start`, `conduit serve --attach`, `systemd` unit) and Streamable HTTP server (`conduit serve --http 127.0.0.1:8787` with `/healthz`, `/readyz`, `/metrics`, `POST /mcp`, Bearer auth, and CORS).

---

## Installation

### From Source (Rust 1.80+)

```bash
git clone https://github.com/zensMI/conduit.git
cd conduit
cargo install --path .
```

Or build the optimized release binary:

```bash
cargo build --release
cp target/release/conduit ~/.local/bin/conduit
```

### Auto-Register in AI CLIs

```bash
conduit install claude   # or: gemini, opencode, codex, cursor, all
conduit import --apply   # migrate existing MCP configs into Conduit
```

---

## Exposed Meta-Tools

| Tool | Purpose |
| :--- | :--- |
| `hub_search` | Hybrid FTS5 + fuzzy search across global skills, virtual `project` skill, and cached MCP tools |
| `hub_load_skills` | Load 1+ skills with `requires` dependency expansion, `{{var}}` templating, and optional `max_tokens` |
| `hub_activate_mcp` | Lazy-spawn 1+ MCP servers, detect schema drift (`drift_alerts`), and emit `notifications/tools/list_changed` |
| `hub_deactivate_mcp` | Shut down active MCP server(s) immediately and invalidate their response cache |
| `hub_call` | Universal fallback: invoke any `<server>` tool directly (auto-spawning if needed) |
| `hub_batch_call` | Execute multiple `{ server, tool, arguments }` calls concurrently |
| `hub_status` | Inspect active MCPs, uptime, restarts, circuit breaker state, and cache hit/miss stats |
| `hub_list_categories` | Browse indexed skills and MCPs grouped by tag/category |

---

## CLI Subcommands

| Command | Description |
| :--- | :--- |
| `conduit serve [--attach] [--read-only] [--http <addr>] [--http-token <tok>] [--record <path>]` | Start MCP router (stdio, daemon-attached, or Streamable HTTP) |
| `conduit daemon <start\|stop\|status\|install-service>` | Manage the shared multi-client Unix socket daemon & systemd unit |
| `conduit install / uninstall <claude\|gemini\|opencode\|codex\|cursor\|all>` | Register or unregister Conduit in AI CLI configs (with `.bak` backup) |
| `conduit import [--apply] [--json]` | Discover & migrate existing MCP configs into `~/.config/conduit/config.toml` |
| `conduit index` | Pre-index MCP tool schemas & incrementally sync skills into SQLite FTS5 |
| `conduit init [--detect] [--name <name>] [--force]` | Create a `conduit.md` (with optional stack auto-detection) |
| `conduit search <query> [--kind all\|skill\|mcp] [--limit N] [--json]` | Test hybrid catalog search from the CLI |
| `conduit call <server> <tool> [--args '{...}'] [--json]` | Invoke an MCP tool directly from the CLI |
| `conduit stats [--tokens] [--top N] [--json]` | View latency percentiles (P50/P95/P99), top tools, and Token/USD FinOps savings |
| `conduit replay <session.jsonl> [--json]` | Replay recorded JSON-RPC sessions in-process |
| `conduit security audit [--json]` | Audit security posture & verify `audit.jsonl` SHA-256 hash chain |
| `conduit doctor / status / validate / lint-skills / inspect / bench / logs / info / completions` | Diagnostics, validation, benchmarking, log streaming, and shell completions |

---

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

## License

[MIT](LICENSE) © 2026 Emilio N. Silva
