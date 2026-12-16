# mem0ri4n

Long-term memory for coding agents. One Rust binary serves an MCP endpoint
that agents (Claude Code, Codex, OpenCode, any MCP client) use to store what
they found and decided, and to search it again in later sessions. A web
console shows the store as a tag graph with search.

## How it works

mem0ri4n sits on two kinds of knowledge:

- Knowledge repos: one or many git repositories of markdown docs. mem0ri4n
  indexes them section by section, so a search returns `path:line`
  pointers into your docs. Git stays the source of truth. Repos with
  [OKF frontmatter](#knowledge-repos-and-okf) work best.
- Memories: short facts and decisions that agents store through the MCP
  `memory` tool, each with a category, tags and an embedding.

It indexes docs only, never source code. Only markdown files that git
tracks are read, so an ignored file (an `.env`, for example) is never
indexed. A file committed before it was ignored is still tracked, and
still indexed.

Search is hybrid (0.7 semantic, 0.3 keyword), so a memory or a section is
found when the words differ but the meaning matches. Hooks add the most
relevant memories and doc pointers to the agent's context without a tool
call.

```mermaid
flowchart LR
    subgraph Agent machine
        A[Claude Code / Codex] -- MCP tools --> S
        A -- hook JSON --> R[mem0ri4n-recall]
        R -- search --> S
        R -- context and doc pointers --> A
        G[(git repo docs)] --> I[index-repo]
    end
    subgraph Server
        S[mem0ri4n /mcp] --> D[(SQLite)]
        S --> E[Embedder: Ollama or OpenAI-compatible]
        W[maintenance worker] --> D
        C["/console"] --> D
    end
    I -- "local, or --remote /repo-index" --> S
    B[Browser] --> C
```

## Quick start

On Linux (x86_64, aarch64) and Apple Silicon macOS, install the plugin
and let the agent set up a personal server on your machine.

Claude Code:

```text
/plugin marketplace add smartzan63/mem0ri4n
/plugin install mem0ri4n@mem0ri4n
```

Codex:

```sh
codex plugin marketplace add smartzan63/mem0ri4n
codex plugin add mem0ri4n@mem0ri4n
```

Then ask the agent to connect mem0ri4n and choose a local server. It
installs the binaries if needed and runs `setup-local.sh`. The script
fetches the default embedding model, makes a key, starts the embedder
and the server as user services (systemd on Linux, launchd on macOS) on
`127.0.0.1:3000`, checks the key and connects the plugin. It needs
`llama-server` from [llama.cpp](https://github.com/ggml-org/llama.cpp/releases)
(or `brew install llama.cpp`). Start a new session afterwards. Details:
[Install](docs/install.md#local-personal-server).

## Manual server setup

You need an embedding server first. The default is nomic-embed-text v1.5
(Q8_0) on a native llama.cpp `llama-server`: `install.sh --embedder`
downloads the pinned model and prints how to start it. Another model or
an embedder you already run (another host, Ollama, a cloud endpoint) works
too. [Embedding model](docs/embedding.md) has both, the tuned flags, and
why a model change needs a full reindex.

1. Install the binaries. On Linux (x86_64, aarch64) and Apple Silicon
   macOS, the [install script](docs/install.md) installs `mem0ri4n`,
   `mem0ri4n-recall` and `mem0ri4n-connect` (the plugins need it) into
   `~/.local/bin`. From a checkout instead:

   ```sh
   cargo install --locked --path . --bins
   ```

   A container image is published for each release as
   `ghcr.io/smartzan63/mem0ri4n:v<version>`. `docker build -t mem0ri4n .`
   builds the same image from a checkout.

2. Make a key and start one personal server:

   ```sh
   key=$(openssl rand -hex 32); echo "$key"    # keep it: clients need it
   mem0ri4n hash-key "$key"                    # prints <hash>
   mkdir -p ~/.local/share/mem0ri4n
   MEM0RI4N_KEYS='<hash>:w=me' \
   MEM0RI4N_DB_PATH="$HOME/.local/share/mem0ri4n/mem0ri4n.db" \
   EMBEDDING_PROVIDER=openai-compatible OPENAI_BASE_URL=http://127.0.0.1:8080/v1 \
   EMBEDDING_MODEL=nomic-embed-text \
   EMBEDDING_DOC_PREFIX='search_document: ' EMBEDDING_QUERY_PREFIX='search_query: ' \
   mem0ri4n
   ```

   Set `MEM0RI4N_DB_PATH` to an absolute path: the default
   `./mem0ri4n.db` depends on the current directory. The bare binary
   listens on `127.0.0.1` only; set `MEM0RI4N_BIND=0.0.0.0` to reach it
   from other machines (the container images already do).

   With the container, mount a data folder and pass the same variables.
   Inside the container `127.0.0.1` is the container itself, so point
   `OPENAI_BASE_URL` at the host, and run the embedder on an address the
   container can reach. Publish the port on loopback only:

   ```sh
   docker run -d -p 127.0.0.1:3000:3000 -v "$PWD/data:/data" \
     --add-host=host.docker.internal:host-gateway \
     -e MEM0RI4N_KEYS='<hash>:w=me' \
     -e EMBEDDING_PROVIDER=openai-compatible \
     -e OPENAI_BASE_URL=http://host.docker.internal:8080/v1 \
     -e EMBEDDING_MODEL=nomic-embed-text \
     -e EMBEDDING_DOC_PREFIX='search_document: ' \
     -e EMBEDDING_QUERY_PREFIX='search_query: ' \
     ghcr.io/smartzan63/mem0ri4n:v<version>
   ```

   The server speaks plain HTTP, and clients send the raw key in the
   `x-api-key` header. To reach it across a network you do not trust, put
   it behind an HTTPS reverse proxy (for example Caddy or nginx), publish
   only the proxy, and have the proxy send `X-Forwarded-Proto: https`, so
   the console cookie is marked `Secure`.

3. Install one plugin as in the [quick start](#quick-start) and connect
   it to this existing server. The plugin needs Claude Code 2.1.275 or
   later. Run `/mem0ri4n:connect` in Claude Code. It opens a local page where you
   enter `http://127.0.0.1:3000/mcp` and paste the key, so the key never
   goes through the chat. Start a new session. Codex and OpenCode:
   [Agent hooks and plugins](docs/hooks.md#plugins-claude-code-codex-opencode).

4. Index a knowledge repo into your scope:

   ```sh
   mem0ri4n index-repo --repo ~/notes --scope me
   ```

   Run it with the same `EMBEDDING_*` and `OPENAI_*` settings and the same
   `MEM0RI4N_DB_PATH` as the server.

## Personal and team servers

A personal server belongs to one person and runs on that person's machine
(or a machine they control). It holds their memories and indexes their
own knowledge repos. Memories and the index are stored only there. Text
does leave it in two cases: an embedder on another host or in the cloud
receives every text the server embeds (memories, doc sections and search
queries), and in mode `both` or `team` the hooks send search text built
from your prompts to the team server.

A team server is a second, separate mem0ri4n with its own database,
embedder and keys:

- It indexes the team's knowledge repos from `origin/main` only. A push to
  the default branch calls its webhook `/hooks/push`, and the server
  fetches and indexes its own clone. See
  [Push webhook](docs/indexing.md#push-webhook-on-a-team-server).
- It holds no personal data. Team knowledge gets in by merge request to a
  team repo. `share` copies one memory between two scopes of the same
  server (a key's write scope into its share scope); it never sends
  anything to another server, so it fills a team scope only when that
  scope lives on the same server.
- Clients connect to it in mode `both` (personal plus team) or `team`
  (headless agents). The plugins' team bridge only searches and reads: it
  refuses every write. Give team clients a read-only key
  (`<hash>:r=team`): the server refuses every write from it, whatever the
  client does. See [API keys](docs/configuration.md#api-keys).

[examples/team-knowledge/](examples/team-knowledge/) is a template team
repo with a CODEOWNERS example and the webhook setup.

## Knowledge repos and OKF

A knowledge repo is any git repo of markdown. Each file can describe itself
in YAML frontmatter, in the style of the Open Knowledge Format:

```yaml
---
description: One line that says what the page is for.
tags: [release, ci]
type: runbook
updated: 2026-12-07
status: active
---
```

- Every section of a file carries the file's tags. A file without tags gets
  derived tags from similar memories or typical words.
- `status: stale` hides a file from search, the catalog and the console.
- The MCP `catalog` tool lists files with their frontmatter, so an agent
  reads a short catalog first and opens only the file it needs.
- `mem0ri4n okf-index --repo <path>` writes an `index.md` catalog into
  every folder. It never overwrites a hand-written `index.md`.
- `mem0ri4n okf-check --repo <path> --glossary <file>` checks typed
  relations between glossary terms (W3C SKOS) and the evidence behind each
  one; see [docs/glossary.md](docs/glossary.md).
- At session start the hook adds the repo's top-level `index.md` (or
  `INDEX.md`, generated or hand-written) to the agent's context, so the
  agent starts with the map. Up to 9,000 bytes, cut at a line end;
  `MEM0RI4N_SESSION_INDEX=off` turns it off.

## Keeping the index current

`index-repos` indexes every repo in `~/.config/mem0ri4n/repos.json`:

```json
{ "repos": [
  { "scope": "me", "name": "notes", "path": "/src/notes", "kind": "personal" },
  { "scope": "team", "name": "handbook", "path": "/srv/handbook", "kind": "team" } ] }
```

Runs are incremental: only changed sections are embedded again. Three
triggers keep the index current, and each is cheap when nothing changed:

- The git hook `hooks/git/mem0ri4n-index`, installed as `post-commit`,
  `post-merge` and `post-rewrite`, starts the index command after each
  commit (once per clone: `git config mem0ri4n.indexCommand 'mem0ri4n index-repos'`)
  and returns at once.
- Session start runs `MEM0RI4N_INDEX_COMMAND` at most every 10 minutes.
- A schedule, for example `*/15 * * * * mem0ri4n index-repos`, where no
  sessions run. A team server uses the push webhook instead.

Details, the `--check` mode and remote indexing from a faster machine:
[Indexing](docs/indexing.md).

## Console

Open `http://<host>:3000/console` and sign in with an API key. It shows one
graph of tag circles for memories and doc sections, search across both, a
feed and request timings. A switch shows the personal server, the team
server or both side by side; the team server must list the console's
origin in `MEM0RI4N_CONSOLE_ORIGINS`. Details: [Console](docs/console.md).

## Keeping the store clean

- A write archives older memories of the same scope that are near
  duplicates (similarity 0.85 or more), with two exceptions: an older
  memory that holds a concrete detail the new one lacks (an error text, a
  command, a number, a path) stays live and is only linked, and a share
  copy is never archived and never archives another row. Archived rows
  stay in the database with `superseded_by` set.
- The optional background worker (`MEM0RI4N_MAINTENANCE=on`) applies the
  same rule to old rows and links related memories and sections.
- `hooks/consolidate-candidates.py` (Python 3, read-only, uses
  `MEM0RI4N_URL` and `MEM0RI4N_KEY`) prints clusters of similar memories as
  JSON (`--threshold`, default 0.85) for a manual review.

## Reference

- [Configuration](docs/configuration.md): every environment variable, the
  API key format, sharing into a team scope.
- [MCP tools](docs/mcp-tools.md): `memory`, `search`, `catalog`, `stats`.
- [Indexing](docs/indexing.md): the repo list, triggers, OKF catalog,
  push webhook.
- [Agent hooks and plugins](docs/hooks.md): recall hooks, plugin install,
  connect, agent guidance.
- [Embedding model](docs/embedding.md): the recommended setup and parity.
- [Console](docs/console.md): the web page.
- [Install](docs/install.md), [Architecture](docs/architecture.md),
  [Decisions](docs/DECISIONS.md).

## Limits

- Single SQLite file and a single server process; built for one person or a
  small team, not for many concurrent writers.
- Embedding dimension is fixed at 768. A model change needs `reembed`, and
  vectors from two models must never be mixed in one store.
- No user accounts: access is by API key and scope only.
- The repo index reads markdown only.
- Young project: the storage schema may still change between minor
  versions.

## Build and test

```sh
cargo build --release --bins   # mem0ri4n, mem0ri4n-recall, mem0ri4n-connect
make test
make lint                      # skills check, rustfmt, clippy, ruff, shellcheck, actionlint
```

## Credits

mem0ri4n started from ideas in these projects:

- [rembr](https://github.com/radicalgeek/rembr) by Mark Jones, the original
  MCP memory server it reworks in Rust
- [mem0](https://github.com/mem0ai/mem0)
- [claude-mem](https://github.com/thedotmack/claude-mem)

## License

MIT, see [LICENSE.md](LICENSE.md).
