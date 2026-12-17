# Introduction

**Conduit** is a lightweight, high-performance **Global Meta-MCP Router** written in Rust.

Instead of registering dozens of MCP servers separately in every AI coding assistant — inflating initial prompt context by thousands of tokens and keeping idle server processes resident in memory — you register **one binary (`conduit serve`)** exposing a compact set of 8 meta-tools (~600 tokens).

## Core Architecture

1. **100% Global by Default**:
   - Global config: `~/.config/conduit/config.toml` (validated by `schemas/conduit-config.schema.json`)
   - Global skills directory: `~/.config/conduit/skills`
   - SQLite FTS5 catalog & metrics DB: `~/.local/share/conduit/catalog.db`
   - Runtime log: `~/.local/state/conduit/conduit.log`
   - Daemon Unix socket: `~/.local/state/conduit/conduit.sock`

2. **Project Links (`conduit.md`)**:
   - Optional hierarchical `conduit.md` / `.conduit.md` (and gitignored `conduit.local.md`) discovered upward to `.git`.
   - Pins project-relevant skills, binds project-specific MCP `env`/`args` overrides, loads `.env`/`.env.local`, and exposes a virtual `project` skill.
   - Generate one automatically with `conduit init --detect` or start from `templates/`.

3. **HybridSearch & Lazy Supervision**:
   - Combines SQLite FTS5 BM25 ranking with `nucleo-matcher` fuzzy scoring across Markdown skills, MCP servers, and cached tool schemas.
   - Spawns `stdio`, `http`, or `sse` MCP servers on demand (`hub_activate_mcp` / `hub_call`) and tears down idle servers automatically via per-server TTL timers.

## Exposed Meta-Tools

| Meta-Tool | Purpose |
| :--- | :--- |
| `hub_search` | Hybrid FTS5 + fuzzy search across skills, virtual `project` skill, MCP servers, and cached tools |
| `hub_load_skills` | Load one or more skills with `requires` dependency expansion, `{{var}}` templating, and `max_tokens` budgeting |
| `hub_activate_mcp` | Lazy-spawn MCP server(s), check schema drift (`drift_alerts`), and emit `notifications/tools/list_changed` |
| `hub_deactivate_mcp` | Shut down active MCP server(s) immediately and invalidate their response cache |
| `hub_call` | Invoke any downstream `<server>` tool directly (auto-spawning if needed) |
| `hub_batch_call` | Execute multiple `{ server, tool, arguments }` calls concurrently |
| `hub_status` | Inspect active MCP servers, uptime, restarts, circuit breaker state, and cache statistics |
| `hub_list_categories` | Browse indexed skills and MCP servers grouped by tag/category |

## Quick Start

```bash
# 1. Discover and import existing MCP servers from installed AI clients
conduit import --apply

# 2. Index skills and downstream MCP tool schemas into SQLite FTS5
conduit index

# 3. Register Conduit as the single MCP server in your AI clients
conduit install all

# 4. Verify environment and configuration
conduit doctor
```
