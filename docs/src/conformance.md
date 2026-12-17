# MCP Protocol Conformance

Conduit implements the **Model Context Protocol (`2024-11-05`)** over **JSON-RPC 2.0** across stdio (`conduit serve`), Unix Domain Socket daemon (`conduit daemon start` + `conduit serve --attach`), and Streamable HTTP (`conduit serve --http <addr>`).

## Protocol & Transport Matrix

| Feature | Status | Details |
| :--- | :--- | :--- |
| Protocol Version | Supported | `2024-11-05` (`MCP_PROTOCOL_VERSION`) |
| Framing (Stdio / UDS) | Supported | Newline-delimited JSON-RPC 2.0 (`\n`) |
| Streamable HTTP | Supported | `POST /mcp` with JSON-RPC 2.0 request/notification handling, optional Bearer auth, CORS |
| Health & Telemetry Endpoints | Supported | `GET /healthz`, `GET /readyz`, `GET /metrics` (Prometheus text exposition) |
| Downstream Transports | Supported | `stdio`, Streamable `http`, and classic `sse` |

## Lifecycle & Capabilities

On `initialize`, Conduit negotiates `protocolVersion: "2024-11-05"` and advertises:

- `capabilities.tools.listChanged: true`
- `capabilities.resources` (aggregated across active downstream servers)
- `capabilities.prompts` (aggregated across active downstream servers)
- `capabilities.logging`

### Supported JSON-RPC Methods

| Method | Behavior |
| :--- | :--- |
| `initialize` | Returns `InitializeResult` with `serverInfo`, `capabilities`, and `instructions` |
| `notifications/initialized` | Completes client handshake |
| `ping` | Returns `{}` liveness response |
| `tools/list` | Returns the 8 Conduit meta-tools plus dynamically activated downstream server tools |
| `tools/call` | Routes to meta-tool handlers or active downstream servers (applying `ToolFilter`, `ResponseCache`, `PolicyEngine`, and argument overrides) |
| `resources/list` | Aggregates resources from active downstream MCP servers |
| `resources/read` | Reads a resource URI from the owning downstream MCP server |
| `prompts/list` | Aggregates prompts from active downstream MCP servers |
| `prompts/get` | Fetches a rendered prompt from the owning downstream MCP server |

## Dynamic Tool Activation & Notifications

When `hub_activate_mcp` spawns or attaches one or more downstream servers:

1. Conduit performs the downstream `initialize` handshake and `tools/list` discovery.
2. Discovered schemas are compared against `SchemaCache` to flag any unexpected schema modifications (`drift_alerts`) and checked for tool-poisoning patterns when `security.detect_tool_poisoning = true`.
3. Activated tools are exposed in subsequent `tools/list` responses and Conduit emits `notifications/tools/list_changed` to the connected client.
4. When `hub_deactivate_mcp` or an idle TTL reaper stops a server, Conduit invalidates that server's `ResponseCache` entries and removes its tools from the active surface.

## Security & Governance Invariants

- **Read-Only Enforcement**: `--read-only` or `security.read_only_mode = true` blocks downstream tool calls lacking `readOnlyHint: true` (or matching write/destructive heuristics).
- **Tool Filtering**: Per-server `allow_tools` and `deny_tools` glob rules are enforced in both `hub_search` / `conduit search` and `tools/call` / `conduit call`.
- **Secret Redaction**: When `security.redact_secrets = true`, sensitive tokens, API keys, and JWTs are masked in tool outputs and logs.
- **Tamper-Evident Audit Log**: When `security.audit_log_path` is configured, every call event is appended with a SHA-256 hash chain verifiable via `conduit security audit`.
