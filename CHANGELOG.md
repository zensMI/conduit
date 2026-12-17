# Changelog

All notable changes to **Conduit** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-12-16

### Added
- **OS Sandboxing & Process Runners**:
  - Linux Bubblewrap (`bwrap`), Linux Landlock LSM, and macOS Seatbelt (`sandbox-exec`) wrappers, `network = "none"`, domain allowlist, and workspace path traversal guard (`src/security/sandbox.rs`).
  - Docker, Podman, Nix, and SSH runners, binary fallback resolution (`bunx -> npx`, `uvx -> pipx`), OAuth 2.1 PKCE (RFC 7636), mTLS, and HTTP proxy configuration (`src/supervisor/runners.rs`), wired into `McpPool` spawn.
- **Secrets, Governance & Prompt Injection Guard**:
  - Secret URI expansion for `op://` (1Password), `bw://` (Bitwarden), `vault://` (HashiCorp Vault), and `keyring://` (`src/security/secrets.rs`), wired into `config::expand_env_vars`.
  - Enterprise Policy (`/etc/conduit/policy.toml`) enforced in `PolicyEngine::check_call`.
  - Prompt Injection heuristic detection, HITL fail-closed approval gate, and SIEM CEF formatter.
- **Hybrid Semantic Search & Multi-Format Catalog**:
  - Local dense semantic vector index (`SemanticIndex`), Reciprocal Rank Fusion (`rrf_fuse`), developer synonym expansion (`expand_synonyms`), frecency tracker, LRU skill cache, and auto-tagging (`src/catalog/embeddings.rs`), wired into `HybridSearch`.
  - Multi-format skill parser (`SKILL.md`, `.cursorrules`, `AGENTS.md`, `CLAUDE.md`), skill bundles, catalog exporters (`conduit catalog-export` JSON/Markdown/CSV), `conduit.lock`, `conduit.toml`/`conduit.yaml`, conditional globs/branches, and `TrustStore` (`src/catalog/formats.rs`).
- **Plugins & Built-in MCP Registry**:
  - WASM/WASI (`wasmtime`/`wasmer`) and Shell hook plugin system (`PreCall`, `PostCall`, `OnSessionStart`, `OnMcpActivate`) wired into `RouterContext` (`src/plugins/mod.rs`).
  - Built-in MCP Registry with 18 servers and `conduit registry` CLI command (`src/registry/mod.rs`).
- **Interactive TUI, Embedded Web UI & Cross-Platform Services**:
  - Interactive `ratatui` + `crossterm` TUI (`conduit tui`, `src/tui/mod.rs`).
  - Embedded Web UI dashboard served at `GET /` (`/api/status`, `/api/skills`, `/api/metrics`) and static HTML FinOps report (`conduit report`, `src/daemon/web_ui.rs`).
  - Cross-platform daemon service generation (`conduit daemon install-service --platform <auto|systemd|launchd|windows>`) and `HibernationTracker` (`src/daemon/platform_services.rs`).
- **Ecosystem, Bindings, Packaging & Documentation**:
  - VS Code extension (`integrations/vscode/`) and Neovim plugin (`integrations/neovim/`).
  - Python PyO3 (`bindings/python/`) and Node.js napi-rs (`bindings/node/`) bindings.
  - Homebrew formula, AUR `PKGBUILD`, `install.sh`, `install.ps1`, `nfpm.yaml` (`.deb`/`.rpm`), official JSON Schema (`schemas/conduit-config.schema.json`), 5 stack templates (`templates/`), mdBook docs + migration guide (`docs/`), and multi-platform release workflow (`.github/workflows/release.yml`).
- **Testing**:
  - Property-based tests (`proptest`) and v1.0.0 E2E suite (`tests/e2e_v10.rs`) — **205 tests passing**.

## [0.5.0] - 2026-12-16

### Added
- MCP `Resources` & `Prompts` routing, Tool Poisoning / Schema Drift detection, Skill dependency resolution (`requires`), deprecation redirection, templating, token-budget truncation, and `hub_list_categories`.
- Streamable HTTP server (`/mcp`, `/healthz`, `/readyz`, `/metrics`), Unix socket multi-client daemon, FinOps token savings (`conduit stats --tokens`), session recording/replay, and hash-chained audit logs.

## [0.1.0] - 2026-12-15

### Added
- Initial Global Meta-MCP Router in Rust with stdio JSON-RPC 2.0, FTS5 + `nucleo-matcher` hybrid search, lazy-spawning `McpPool`, TTL reaper, and `conduit.md` project links.
