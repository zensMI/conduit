# Client Migration Guide

Conduit replaces scattered per-client MCP server definitions with a single central router (`~/.config/conduit/config.toml`). Existing setups from **Claude Desktop**, **Cursor**, **Cline**, and **Gemini CLI** can be migrated in minutes.

## Automated Discovery & Registration

For Claude Desktop, Claude Code, Cursor, Gemini CLI, OpenCode, and Codex, Conduit can import existing `mcpServers` entries and register itself automatically (creating `.bak` backups before modifying any file):

```bash
# Preview discovered MCP servers from installed clients
conduit import

# Merge discovered servers into ~/.config/conduit/config.toml
conduit import --apply

# Register `conduit serve` in supported clients (or use --dry-run first)
conduit install all --dry-run
conduit install all
```

---

## Migrating by Client

### 1. Claude Desktop

- **macOS config**: `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Linux config**: `~/.config/Claude/claude_desktop_config.json`

1. Import your existing `mcpServers` into Conduit:
   ```bash
   conduit import --apply
   ```
2. Replace the client's `mcpServers` entries with Conduit:
   ```bash
   conduit install claude
   ```
   This writes:
   ```json
   {
     "mcpServers": {
       "conduit": {
         "command": "/path/to/conduit",
         "args": ["serve"]
       }
     }
   }
   ```
   *(If you run the shared background daemon via `conduit daemon start`, you may pass `"args": ["serve", "--attach"]` to share warm MCP pools across clients.)*
3. Restart Claude Desktop.

---

### 2. Cursor

- **Global config**: `~/.cursor/mcp.json`

1. Import existing servers into `~/.config/conduit/config.toml`:
   ```bash
   conduit import --apply
   ```
2. Register Conduit in Cursor:
   ```bash
   conduit install cursor
   ```
3. Verify that `~/.cursor/mcp.json` contains only `"conduit"` under `"mcpServers"`, then reload Cursor MCP settings.

---

### 3. Cline (VS Code Extension)

Cline stores its MCP configuration inside VS Code's global storage directory as `cline_mcp_settings.json`:

- **Linux**: `~/.config/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json`
- **macOS**: `~/Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json`
- **Windows**: `%APPDATA%\Code\User\globalStorage\saoudrizwan.claude-dev\settings\cline_mcp_settings.json`

1. Copy any existing entries from `mcpServers` in `cline_mcp_settings.json` into `[mcp_servers.<name>]` sections in `~/.config/conduit/config.toml` (or run `conduit import --apply` first if those servers are also configured in another supported client).
2. Update `cline_mcp_settings.json` so Cline launches only Conduit:
   ```json
   {
     "mcpServers": {
       "conduit": {
         "command": "conduit",
         "args": ["serve"],
         "disabled": false,
         "autoApprove": []
       }
     }
   }
   ```
   *(For shared multi-window sessions, use `"args": ["serve", "--attach"]` with `conduit daemon start`.)*

---

### 4. Gemini CLI

- **Global config**: `~/.gemini/settings.json`

1. Import any existing `mcpServers` from `~/.gemini/settings.json`:
   ```bash
   conduit import --apply
   ```
2. Register Conduit in Gemini CLI:
   ```bash
   conduit install gemini
   ```
3. Run `conduit doctor` and `conduit index` so Gemini CLI immediately sees indexed skills and cached tool metadata via `hub_search`.

---

## Post-Migration Checklist

1. **Validate config and binaries in `PATH`**:
   ```bash
   conduit validate
   conduit doctor
   ```
2. **Pre-index downstream tool schemas**:
   ```bash
   conduit index
   ```
3. **Check token footprint savings** after a few sessions:
   ```bash
   conduit stats --tokens
   ```
