# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
The first public release is 0.28.9.

## [0.28.9] - 2026-12-07

### Added

- Release archives and `install.sh` ship three binaries: the server
  `mem0ri4n`, the hook client `mem0ri4n-recall` and the plugin helper
  `mem0ri4n-connect`.
- Scoped memory storage in SQLite. MCP clients can create, retrieve, update,
  delete and list memories, inspect store statistics and share a copy into
  a scope authorized by their API key.
- Hybrid search combines semantic similarity with full-text ranking.
  Ollama and OpenAI-compatible providers supply 768-dimensional embeddings.
  A new write archives an older near-duplicate unless the older memory
  holds a detail the write lacks; then it stays live and is linked.
  Optional background maintenance links related memories and document
  sections.
- Incremental indexing of Git-tracked Markdown returns section pointers
  with paths and line numbers. Local and remote indexers support multiple
  repositories, per-repo leases, frontmatter tags and freshness checks.
- Session hooks add the repo's top-level index at session start, recall
  relevant memories and suggest documentation while an agent works.
  Plugins for Claude Code, Codex and OpenCode wire the hooks and the MCP
  connection. Claude Code and Codex install one shared plugin from this
  repo's marketplace. The keys live in `~/.config/mem0ri4n/<harness>.env`
  (mode 600), outside the plugin folders, so they survive removing or
  moving the marketplace.
- `setup-local.sh` sets up a personal server on one machine: model, key,
  settings, user services (systemd or launchd) and the plugin connection.
  It can also take over an existing install's database, key and port.
  A rerun keeps the settings and comments it does not manage, in
  `server.env` and in the connect file, and restarts the services when
  the server or embedder binary or the model changed.
- A default embedder: a pinned nomic-embed-text v1.5 Q8_0 model (URL and
  sha256) and a `llama-server` runner with tuned settings, offered by
  `install.sh`. The model and the embedder endpoint stay configurable.
- The release kit ships the disposable index client (`index-client.sh` and
  its example settings): `install.sh` puts it next to the embedder runner,
  so a faster machine can embed for a server without a clone.
- Derived word tags for indexed sections skip words the repo writes only
  capitalized, so personal names stay out of the tag vocabulary.
- A browser console explores memories and indexed sections through a tag
  graph, search and feed. Personal and team servers can be viewed side by
  side with separate credentials and rankings.
- Read-only API keys (`<hash>:r=<scope>`, no `w=`). The server refuses
  every memory write and repo-index upload made with one, so a team
  client's key cannot write even outside the plugin's MCP bridge.
- The server binds `127.0.0.1` by default. `MEM0RI4N_BIND` sets the
  address, and the container images set `MEM0RI4N_BIND=0.0.0.0`. A bare
  binary that other machines reach needs `MEM0RI4N_BIND=0.0.0.0` (or a
  specific interface address). The bound address is logged at start.
- A per-project team switch (`.mem0ri4n.json` with `{"team": false}`, or
  `MEM0RI4N_TEAM_RECALL=off`) turns off team recall and the team MCP
  bridge: the bridge shows no tools and sends nothing to the team server.
- In `team` mode a prompt sends one team search. The prompt recall's team
  search already covers doc sections, so the tools hook does not search the
  team on UserPromptSubmit.
