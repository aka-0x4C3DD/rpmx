---
trigger: model_decision
description: "Consult the local Graphify AST knowledge graph (graphify-out/) for rpmx architecture, callers, impact, and dependency lookups."
---

# Graphify Knowledge Graph (`rpmx`)

This repository uses a local AST-only Graphify knowledge graph at `graphify-out/graph.json` (gitignored, zero API cost).

- **Structural lookups first:** When `graphify-out/graph.json` exists, query it before broad grep/file scans:
  - CLI: `graphify def NAME`, `graphify callers NAME`, `graphify callees NAME`, `graphify chain FROM TO`, `graphify importers FILE`, `graphify tests NAME`, `graphify outline FILE`, `graphify explain NAME`, `graphify query "<question>"`, `graphify path "<A>" "<B>"`.
  - MCP (`graphify-local`): pass `project_path: "<absolute-repo-root>"` to graph query tools (e.g., `graph_stats`, `query_graph`, `get_node`, `get_neighbors`, `shortest_path`).
- **Keep fresh:** Run `graphify update .` after editing source files (also invoked automatically by `~/.config/git/hooks/pre-push` when `graphify-out/graph.json` exists).
- **No git hook override:** Never run `graphify hook install`; global `~/.config/git/hooks` owns Git hooks.
