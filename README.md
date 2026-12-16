# Conduit

**Conduit** is a lightweight, high-performance **Global Meta-MCP Router** written in Rust.

Instead of registering dozens of MCP servers in every AI CLI (Claude Code, Gemini CLI, OpenCode, Codex, etc.) — which bloats the initial system prompt with thousands of tokens and keeps idle child processes consuming RAM — you register **one single binary (`conduit`)** exposing 4 compact meta-tools (~500 tokens).

Conduit discovers and loads Markdown skills on demand, lazy-spawns MCP servers only when needed, multiplexes JSON-RPC 2.0 requests safely, and automatically shuts down idle MCP servers via per-server TTL timers.

---

## Features

- **100% Global by Default**: Configuration (`~/.config/conduit/config.toml`), skills catalog, SQLite FTS5 schema cache (`~/.local/share/conduit/catalog.db`), and logs (`~/.local/state/conduit/conduit.log`) live globally — zero per-project boilerplate required.
- **Optional Project Link (`conduit.md` / `.conduit.md`)**: Any repository can optionally drop a lightweight Markdown file with YAML frontmatter to pin/boost global skills & MCPs, override MCP `env`/`args` (isolated in the process pool via SHA-256 hash), and expose project instructions as a virtual `project` skill.
- **Hybrid Search (< 1 ms)**: Combines SQLite FTS5 full-text search with `nucleo-matcher` fuzzy scoring and project-level boost.
- **Lazy-Spawn & Singleflight Pool**: Concurrent calls to an unstarted MCP spawn only one process and wait for the `initialize` handshake before dispatching.
- **Orphan-Proof Process Supervisor**: Uses dedicated process groups (`setpgid`), Linux `PR_SET_PDEATHSIG`, JSON-RPC ID rewriting (`AtomicU64` + `DashMap`), and graceful `SIGTERM` -> 2s -> `SIGKILL` shutdown.
- **Universal CLI Compatibility**: Emits `notifications/tools/list_changed` and exposes `<server>__<tool>` directly, while also providing `hub_call` as a universal fallback for CLIs that don't dynamically reload tools mid-turn.

---

## Installation

### From Source (Rust 1.80+)

```bash
git clone https://github.com/ens-Emilio/conduit.git
cd conduit
cargo install --path .
```

Or build the optimized release binary (~4.7 MB):

```bash
cargo build --release
cp target/release/conduit ~/.local/bin/conduit
```

---

## Global Configuration (`~/.config/conduit/config.toml`)

```toml
[general]
default_idle_timeout_secs = 300
log_level = "info"
cache_db = "~/.local/share/conduit/catalog.db"
log_file = "~/.local/state/conduit/conduit.log"

[skills]
paths = [
  "~/.config/conduit/skills",
  "~/.gemini/skills"
]

[mcps.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
idle_timeout_secs = 600
description = "GitHub repositories, PRs, issues, and code search"
tags = ["git", "github", "pr", "issue"]
[mcps.github.env]
GITHUB_PERSONAL_ACCESS_TOKEN = "${GITHUB_TOKEN}"

[mcps.postgres]
command = "uvx"
args = ["mcp-server-postgres", "postgresql://localhost:5432/app"]
idle_timeout_secs = 180
description = "Read-only SQL queries and schema inspection"
tags = ["sql", "database", "postgres"]
```

---

## Optional Project Link (`conduit.md`)

Run `conduit init` inside any project to generate a starter `conduit.md` (Conduit discovers `conduit.md` or `.conduit.md` walking up parent directories):

```markdown
---
project: my-app
skills:
  - rust-pro
  - tokio-async
mcps:
  - github
  - name: postgres
    env:
      DATABASE_URL: "postgresql://localhost:5432/my_app_dev"
boost_tags:
  - rust
  - sql
---

# Project Context

Architecture notes, build commands, and conventions for this repository.
Automatically exposed as the virtual skill `project` in Conduit.
```

---

## Registering Conduit in Your AI CLI

Register `conduit` once as your MCP server:

```json
{
  "mcpServers": {
    "conduit": {
      "command": "conduit",
      "args": ["serve"]
    }
  }
}
```

### Exposed Meta-Tools

| Tool | Purpose |
| :--- | :--- |
| `hub_search` | Hybrid FTS5 + fuzzy search across global skills, virtual `project` skill, and cached MCP tools |
| `hub_load_skills` | Load 1 or more skills (including `"project"`) into context |
| `hub_activate_mcp` | Lazy-spawn one or more MCP servers, refresh schema cache, and emit `notifications/tools/list_changed` |
| `hub_call` | Universal fallback: invoke any `<server>` tool directly (auto-spawning if needed) |

---

## CLI Subcommands

| Command | Description |
| :--- | :--- |
| `conduit serve` | Start the MCP stdio server (default when invoked without subcommand) |
| `conduit index` | Pre-index tool schemas of all configured global MCPs into SQLite FTS5 |
| `conduit init [--name <name>] [--force]` | Create a starter `conduit.md` in the current directory |
| `conduit doctor` | Validate `config.toml`, check MCP binaries in `PATH`, and detect unset `${VAR}` env vars |
| `conduit status` | Display active global config, detected `conduit.md`, skill count, and cache statistics |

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
