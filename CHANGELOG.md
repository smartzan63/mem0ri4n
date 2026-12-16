# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
The first public release is 0.28.9.

## [Unreleased]

### Added

- `okf-check` subcommand: typed relations between glossary terms (W3C SKOS,
  with the ISO 25964 generic, partitive and instantial forms) written as
  markdown field lists, checked for SKOS integrity (unknown targets,
  hierarchy cycles, S27, S13), with per-relation evidence checked by
  fragment hash and a review digest. JSON, text and Mermaid output;
  `--stamp` fills empty hashes. See docs/glossary.md.
- Plugin skill `glossary` for writing terms, evidence and reviews.

## [0.29.0] - 2026-12-11

### Changed

- An entry that indexes a remote-tracking ref (such as `origin/main`) now
  follows upstream force pushes on its own. The run and `--check` fetch
  that one branch first (60 second timeout). After a successful fetch, a
  stored commit the new tip does not contain is treated as rewritten
  upstream: the run moves the store to the new tip (incremental, or a full
  pass that keeps unchanged rows when the old commit is not in the clone)
  and reports `rewound` with an `upstream force push` reason. Before, such
  an entry stayed `behind` until `MEM0RI4N_INDEX_ALLOW_REWIND=1` was set.
  When the fetch fails, the old rule holds (skip, never rewind) and the
  reason names the fetch error. Shallow clones never rewind. `HEAD`, local
  branches and the working tree are never fetched.
- The index report has a `fetch` object (result, error, `fetch_ms`, head
  before and after the fetch) and a `verdict` reason; the "repo index run
  start" log line carries the same.
- `MEM0RI4N_INDEX_SELF=small` no longer refuses a large local run. It embeds
  the files with the fewest pending texts first while the total stays within
  `MEM0RI4N_INDEX_SELF_MAX_TEXTS`, writes them, and leaves the rest for the
  next run with the marker unchanged (mode `partial`, with
  `pending_after` and `files_deferred`). Each later run starts from the old
  marker, finds the written files kept, and the run that fits moves the
  marker. A single file over the budget is processed alone, so every run
  makes progress. Before, such a run was refused and the slot stayed stale
  until a client with a GPU indexed it. `off` still refuses; `--allow-slow`,
  `all` and remote runs have no budget. In `index-repos` a partial entry
  reports `partial`; an entry that starts with the batch budget spent
  processes only files that need no embedding.

### Added

- `MEM0RI4N_INDEX_SELF_MAX_LOAD`: a local run reads the 1-minute load
  average first and skips (mode `skipped`, `index-repos` status `load`,
  exit 0, no rows, no marker) while it is above this value. Unset or empty:
  no gate. Without `/proc/loadavg` there is no gate, and the log says so.
- Each run records its outcome per slot in the store (`current`, `partial`,
  `skipped`, `refused`, `error`, with marker, target and pending texts).
  `index-repos --check` reports a stale slot whose last run was partial as
  `catching-up` with `done/pending` in its reason (exit 0, like `stale`;
  `index-client.sh` runs it), and the MCP `stats` tool lists the records as
  `index_slots`. The server records a remote run when it sets the marker.
- `deploy/server/compose.example.yml`: the server plus a CPU-limited
  embedder (`MEM0RI4N_EMBED_CPUSET`, `MEM0RI4N_EMBED_THREADS`,
  `MEM0RI4N_EMBED_CPU_SHARES`), see docs/configuration.md.

### Fixed

- A rename that an earlier run already applied (an uncommitted move seen
  again after the commit, or a partial run's move seen again from the kept
  marker) is no longer applied twice. Before, the second apply dropped the
  rows at the new path and the file was embedded again.

- `mem0ri4n index-repo` now fails on an unknown argument with a usage
  message before doing anything. Before, an unknown flag such as `--check`
  was ignored and a real index run started.

## [0.28.11] - 2026-12-09

### Added

- `mem0ri4n --version` (or `-V`) prints the version and exits.

### Fixed

- An unknown argument to `mem0ri4n` now fails at once. Before, the server
  first loaded its keys and created `mem0ri4n.db` in the current folder,
  so a typo or `--version` left an empty database behind.
- Three tests assumed Linux and failed on macOS: a case-insensitive disk,
  the "connection refused" errno (61 on macOS) and `ps -o sid`.

## [0.28.10] - 2026-12-08

### Changed

- The personal server's MCP instructions now say how to handle "remember
  this": search first, then update the matching memory or store one clear
  fact, and never store a secret. Harnesses that show server instructions
  carry this in every session. The memory skill has the longer version.
- The local embedder service can use the GPU: `EMBED_GPU_LAYERS=auto`,
  now the `setup-local.sh` default, decides at each service start. Apple
  silicon uses Metal (a 64-section batch on an M4 Pro took 0.97 s instead
  of 4.7 s); Linux uses an NVIDIA GPU when it has enough free VRAM; else
  the CPU. To switch an existing install, install 0.28.10 first (the new
  `run-embedder.sh` must be in place), then run `setup-local.sh` again.
- The index client's GPU check now asks for free VRAM
  (`GPU_MIN_FREE_MB`, default 1024) instead of low utilization. The old
  10 % utilization limit kept an ordinary desktop on the CPU, because the
  compositor alone can go above it. `GPU_MAX_UTIL` and `GPU_MAX_USED_MB`
  still work, but are off unless set. The log names each GPU program
  without its arguments. The check lives in `run-embedder.sh gpu`, shared
  by the index client and the embedder service.

### Fixed

- docs/hooks.md: Codex may need `/hooks` again after the marketplace
  source changes or the plugin updates.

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
