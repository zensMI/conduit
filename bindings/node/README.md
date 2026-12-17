# @conduit-mcp/native (Node.js Bindings)

Native Node.js / TypeScript bindings (via [napi-rs](https://napi.rs/)) for [Conduit](https://github.com/zensMI/conduit), exposing `searchSkills` and `ConduitClient`.

## Build

```bash
cd bindings/node
npm install
npm run build
```

## Usage

```ts
import { ConduitClient, searchSkills } from "@conduit-mcp/native";

// Quick search using ~/.config/conduit/config.toml
const hits = searchSkills("postgres", null, 5);
for (const hit of hits) {
  console.log(`[${hit.kind}] ${hit.id} (${hit.score.toFixed(1)}): ${hit.summary}`);
}

// Full client scoped to a project directory
const client = new ConduitClient(null, "/path/to/my-repo");
console.log("MCP servers:", client.listMcpServers());

const resultJson = await client.callTool(
  "filesystem",
  "list_directory",
  JSON.stringify({ path: "." })
);
console.log(JSON.parse(resultJson));
```
