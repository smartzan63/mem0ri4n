# How mem0ri4n fits together

**A memory write.** An MCP client sends JSON-RPC over HTTP to `POST /mcp`.
The Rust server matches the API key digest to its scope grants. The
`memory` tool manages records, `search` finds relevant memories or
document sections and `stats` reports counts. A write embeds the text
and stores the vector with its content, category and tags. Within the
write scope, a newer near-duplicate can archive an older memory.
[HTTP and MCP handlers](../src/server.rs) · [Key grants](../src/auth.rs)

**Storage and retrieval.** Each server owns a SQLite file. The store runs
migrations on open and keeps live vectors in memory for cosine scans.
Ollama or an OpenAI-compatible endpoint embeds documents and queries into
the same 768-dimensional space. Search combines semantic similarity (70%)
with SQLite FTS5 keyword ranking (30%) within the selected scopes. An
optional worker reconciles older memories and links related records in
bounded slices. [Store](../src/storage.rs) · [Embeddings](../src/embedding.rs) · [Search](../src/search.rs)

**Repository indexing.** Git remains the source of truth. The
`mem0ri4n index-repo` command splits tracked Markdown at headings and
stores sections separately from memories. A hit points back to the file
and line range. The indexer reuses unchanged vectors. It can write the
local database or read a Git ref, embed on a client and upload the rows
to `/repo-index/`. A lease serializes writers for each scope and repo.
`index-repos` runs the same operation across a configured list.
[Indexer](../src/repo_index.rs) · [Remote protocol](../src/repo_remote.rs)

**Agent hooks.** The agent launches a second binary, `mem0ri4n-recall`,
on its own machine. It reads a hook event from stdin. Session start
re-arms recall, the first prompt can bring back relevant memories, and
prompt or tool activity can return document pointers. The agent receives
the extra context on stdout. [Hook entry point](../src/bin/mem0ri4n-recall/main.rs)

**Personal and team servers.** A personal instance holds private memories.
A team can run a separate instance with its own database, embedder and
credentials to index shared documentation. At `/console`, a browser
reads a tag graph, search results and a feed. When both instances are
selected, the browser queries each directly and displays separate rankings.
The team server must allow the personal console's origin. A scope grant
applies inside one server, including when a key permits sharing a memory
between scopes. [Console API](../src/server/console_api.rs) · [Configuration](../README.md)
