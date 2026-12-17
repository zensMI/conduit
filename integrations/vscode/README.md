# Conduit VS Code Extension

Official VS Code integration for [Conduit](https://github.com/zensMI/conduit), the Global Meta-MCP Router.

## Features

- **Status Bar Indicator**: Displays active MCP server count, discovered skills, and background daemon state (`conduit daemon status --json`).
- **MCP Hub & Catalog Tree View**: Inspect daemon status, active `conduit.md` project link bindings, indexed catalog counts, and configured MCP servers.
- **HybridSearch Command (`Conduit: Search Skills & MCP Tools`)**: Search skills, MCP servers, and cached MCP tools via `conduit search --json` with QuickPick preview and clipboard copy.
- **Daemon Lifecycle Commands**: Start and stop `conduit daemon` directly from the Command Palette.

## Requirements

- `conduit` CLI installed and available in `PATH` (or configured via `conduit.binaryPath`).

## Build & Local Development

```bash
cd integrations/vscode
npm install
npm run compile
```

Open `integrations/vscode` in VS Code and press `F5` to launch an Extension Development Host.

## Configuration

| Setting | Default | Description |
| :--- | :--- | :--- |
| `conduit.binaryPath` | `"conduit"` | Path to the `conduit` executable |
| `conduit.refreshIntervalSeconds` | `30` | Polling interval for status bar refresh (`0` to disable) |
| `conduit.searchLimit` | `20` | Maximum search results shown in QuickPick |
