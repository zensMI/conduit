# conduit-mcp (Python Bindings)

Native Python bindings (via [PyO3](https://pyo3.rs/)) for [Conduit](https://github.com/zensMI/conduit), exposing `search_skills` and `ConduitClient` directly from Rust without spawning subprocesses.

## Installation

Using `maturin` from the repository:

```bash
cd bindings/python
pip install maturin
maturin develop --release
```

## Usage

```python
from conduit_mcp import ConduitClient, search_skills

# Quick search with default ~/.config/conduit/config.toml
hits = search_skills("postgres", limit=5)
for hit in hits:
    print(f"[{hit.kind}] {hit.id} (score={hit.score:.1f}): {hit.summary}")

# Full client with explicit project directory
client = ConduitClient(project_dir="/path/to/my-repo")
print("Configured MCP servers:", client.list_mcp_servers())
skill_md = client.load_skill("project")

# Call an MCP tool directly
result_json = client.call_tool("filesystem", "list_directory", '{"path": "."}')
print(result_json)
```
