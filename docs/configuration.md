# Configuration reference

mem0ri4n reads its settings from environment variables. The one config
file is the repo list of `index-repos` (see [Indexing](indexing.md)). The
server treats an empty variable as unset.

## Server (`mem0ri4n`)

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_DB_PATH` | `./mem0ri4n.db` (`/data/mem0ri4n.db` in the container) | The SQLite file. |
| `MEM0RI4N_BIND` | `127.0.0.1` (`0.0.0.0` in the container images) | Address to listen on. Set `0.0.0.0` (or one interface address) to reach the server from other machines. A value that is not an IP address stops startup. |
| `MEM0RI4N_PORT` | `3000` | Port. |
| `MEM0RI4N_KEYS` | unset | The key map, see [API keys](#api-keys). Unset: `/mcp` and `/console` answer 401 to every request. Malformed: startup fails and names the entry. |
| `MEM0RI4N_DEDUP_THRESHOLD` | `0.85` | A write archives older memories of the same scope at or above this similarity, except an older one that holds a detail the new write lacks and any pair with a share copy (those are only linked). `0` turns it off. |
| `MEM0RI4N_MAINTENANCE` | `off` | `on` (or `1`, `true`) starts the background worker that applies the same rule to old rows and links related memories and sections. |
| `MEM0RI4N_MAINTENANCE_ARCHIVE` | `0.85` | Worker archive threshold. |
| `MEM0RI4N_MAINTENANCE_LINK` | `0.80` | Link threshold, for the worker and the write path. |
| `MEM0RI4N_MAINTENANCE_SLICE` | `25` | Rows per slice. |
| `MEM0RI4N_MAINTENANCE_TICK_SECS` | `30` | Seconds between slices. |
| `MEM0RI4N_MAINTENANCE_BUDGET_MS` | `100` | Time budget per slice. |
| `MEM0RI4N_MAINTENANCE_SECTION_BUDGET_MS` | `1000` | Time budget per slice for repo sections that still wait for links. While any wait, the next slice follows after 1 s. |
| `MEM0RI4N_CONSOLE_MAX_ROWS` | `20000` | A console selection with more items is drawn in windows. |
| `MEM0RI4N_CONSOLE_WINDOW` | `5000` | Items per window, never above the cap. |
| `MEM0RI4N_CONSOLE_ORIGINS` | empty | Comma list of origins allowed to call the console API from another page (CORS). Empty: no CORS headers. |
| `MEM0RI4N_WEBHOOK_SECRET` | unset | Turns on `POST /hooks/push`. Unset: the route answers 404. |
| `MEM0RI4N_WEBHOOK_CONFIG` | `~/.config/mem0ri4n/repos.json` | The repo list the webhook runs. |
| `RUST_LOG` | `info` | Log filter. |

## Embeddings (server and indexer)

Server, `reembed`, `index-repo` and `index-repos` read the same variables.
Every machine that embeds for one store must use the same values. See
[Embedding model](embedding.md).

| Variable | Default | Meaning |
|---|---|---|
| `EMBEDDING_PROVIDER` | `ollama` | `ollama` or `openai-compatible`. |
| `OLLAMA_URL` | `http://localhost:11434` | Ollama only. |
| `EMBEDDING_MODEL` | `nomic-embed-text` (Ollama) | Model label. Required for `openai-compatible`. The server refuses uploaded rows with another label. |
| `OPENAI_BASE_URL` | none | Required for `openai-compatible`. There is no default endpoint. `index-repo` and `index-repos` accept a comma list, fastest first: the first URL that answers a test embed is used. The server takes one URL. |
| `OPENAI_API_KEY` | unset | Bearer token for `openai-compatible`. Unset: no `Authorization` header. |
| `EMBEDDING_DOC_PREFIX` | empty | Text put before every document (`openai-compatible`). Ollama always uses `search_document: `. |
| `EMBEDDING_QUERY_PREFIX` | empty | Text put before every query (`openai-compatible`). Ollama always uses `search_query: `. |

## Indexer (`index-repo`, `index-repos`)

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_INDEX_SELF` | `all` | May a local run embed for its own db: `off`, `small` or `all`. |
| `MEM0RI4N_INDEX_SELF_MAX_TEXTS` | `200` | The budget per run for `small`: a larger backlog is indexed over several runs (mode `partial`, see [Indexing](indexing.md#self-indexing-on-a-small-shared-host)). `--allow-slow` lifts it. |
| `MEM0RI4N_INDEX_SELF_MAX_LOAD` | unset | Local runs only: skip the run while the 1-minute load average is above this number (for example `3` on a 4-core host). Unset or empty: no gate. No gate where there is no `/proc/loadavg`. |
| `MEM0RI4N_INDEX_KEY` | unset | Key for `--remote` runs, sent as `x-api-key`. A repo list entry can name another variable with `key_env`. |
| `MEM0RI4N_INDEX_TRIGGER` | `manual` | What started the run: `commit`, `session`, `idle` or `manual`. `--trigger` wins. |
| `MEM0RI4N_INDEX_STATUS_FILE` | `${XDG_STATE_HOME:-~/.local/state}/mem0ri4n/index-status.json` | Where each run writes what it saw. `off` turns it off. |
| `MEM0RI4N_INDEX_ALLOW_REWIND` | unset | `1` lets a run move the store back to an older commit. |

## Embedder CPU limits (container)

mem0ri4n cannot limit how much CPU the embedder uses; the guarantee has to
come from the container runtime. `deploy/server/compose.example.yml` reads
these variables for its embedder service:

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_EMBED_CPUSET` | none, required | Cores the embedder may run on, for example `1-3`. Compose has no value for "all cores", so set `0-<N-1>` for all of them. |
| `MEM0RI4N_EMBED_THREADS` | `4` | llama-server `-t`. Set it to the number of pinned cores. |
| `MEM0RI4N_EMBED_CPU_SHARES` | `1024` | Relative CPU weight under contention (`cpu_shares`; 1024 is the runtime default). |

On a small shared host (for example 4 cores that also run other services),
pin the embedder to all cores but one (`MEM0RI4N_EMBED_CPUSET=1-3`), set
the threads to the pinned cores (`MEM0RI4N_EMBED_THREADS=3`) and lower the
shares (`MEM0RI4N_EMBED_CPU_SHARES=256`). Core 0 then always has room for
the other services, and when they need more, they win the shared cores.
Combine it with `MEM0RI4N_INDEX_SELF=small` and
`MEM0RI4N_INDEX_SELF_MAX_LOAD`.

## Hook client (`mem0ri4n-recall`)

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_URL` | prompt recall: unset (personal side skipped); tools hook: `http://127.0.0.1:3000/mcp` | Personal MCP endpoint. |
| `MEM0RI4N_KEY` | unset | Personal key. |
| `MEM0RI4N_MODE` | `personal` | `personal`, `both` or `team`. |
| `MEM0RI4N_TEAM_URL`, `MEM0RI4N_TEAM_KEY` | unset | Team endpoint. Missing: the team side is skipped with a log line. |
| `MEM0RI4N_TEAM_LABEL` | `team` | Label on team hits. |
| `MEM0RI4N_TEAM_RECALL` | on | `off` keeps prompts away from the team server. A `.mem0ri4n.json` with `{"team": false}` does the same for one project. |
| `MEM0RI4N_DEADLINE_MS` | `1500` | Wall deadline for the personal endpoint. A server on a small board answers a search in about 0.5 s. |
| `MEM0RI4N_RECALL_SCOPES` | unset | Comma list of scopes the prompt recall searches on the personal endpoint. Unset: the key's default reads (its write scope). |
| `MEM0RI4N_TEAM_DEADLINE_MS` | `1500` | Wall deadline for the team endpoint. |
| `MEM0RI4N_TOOLS_SCOPES` | empty (the key's own scope) | Comma list of scopes the doc pointer search reads. |
| `MEM0RI4N_TOOLS_REPO` | the directory name of `MEM0RI4N_ROOT` or the cwd | The repo the session works in (`name` or `scope/name`). Its pointers show as `path:line`. |
| `MEM0RI4N_TOOLS_EXCLUDE` | empty | Comma list of doc folders to hide from pointers. |
| `MEM0RI4N_TOOLS_MIN_SEM` | `0.75` | Minimum semantic score of a pointer. |
| `MEM0RI4N_TOOLS_DIR` | `~/.cache/mem0ri4n-recall` | State of the tools hook. |
| `MEM0RI4N_ROOT` | unset | Repo root for relative pointer paths. |
| `MEM0RI4N_STATE_DIR` | `~/.local/share/mem0ri4n` | State of the prompt recall. |
| `MEM0RI4N_LOG` | `$MEM0RI4N_STATE_DIR/capture.log` | Log file. |
| `MEM0RI4N_INDEX_COMMAND` | unset | Command `session-start` starts detached, at most once per 10 minutes. |
| `MEM0RI4N_SESSION_INDEX` | on | `off`: `session-start` does not add the repo's top-level `index.md` or `INDEX.md`. |
| `MEM0RI4N_RECALL_DISABLE` | unset | Any value turns the prompt recall off. |
| `MEM0RI4N_RECALL_LEGACY` | unset | Any value keeps the old pointer path rules. |

## Connect tool (`mem0ri4n-connect`)

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_HARNESS` | `claude` | `--harness` wins. Picks the connect file. |
| `MEM0RI4N_CONFIG_FILE` | per harness, see [Agent hooks and plugins](hooks.md) | The connect file. |
| `MEM0RI4N_CONNECT_TIMEOUT` | `300` | Seconds the connect page waits. |
| `MEM0RI4N_CONNECT_NO_BROWSER` | unset | `1` does not open a browser tab (same as `--no-browser`). |

The connect file holds `MEM0RI4N_MODE`, `MEM0RI4N_URL`, `MEM0RI4N_KEY`,
`MEM0RI4N_TEAM_URL`, `MEM0RI4N_TEAM_KEY` and `MEM0RI4N_TEAM_LABEL`.

## Other scripts

| Variable | Default | Meaning |
|---|---|---|
| `MEM0RI4N_CAPTURE_DISABLE` | unset | Any value turns off `hooks/claude-code/capture-prompt.sh` (the `remember:` capture). |
| `MEM0RI4N_CAPTURE_SOURCE` | `mem0ri4n-capture-claude` | Source label the capture script stores. |
| `MEM0RI4N_ONLINE_TTL` | `120` | Seconds the capture script caches its server online check. |
| `MEM0RI4N_CONNECT_BIN` | `mem0ri4n-connect` | The connect binary the OpenCode plugin runs. |

## Unsupported settings

- `MEM0RI4N_API_KEY`: startup fails while it is set. Use `MEM0RI4N_KEYS`.
- `MEM0RI4N_SNAPSHOTS` and `MEM0RI4N_SNAPSHOT_*`: ignored with one warning.
- `MEM0RI4N_INDEX_MAX_FALLBACK_TEXTS`: ignored; use `MEM0RI4N_INDEX_SELF`.

## API keys

The server stores only SHA-256 digests of keys. Print the digest of a key
with `mem0ri4n hash-key '<key>'`. `MEM0RI4N_KEYS` is a list of entries
joined by `;`, each in this form:

```text
<sha256-hex>:w=<scope>[:r=<scope>,<scope>...][:s=<scope>]
<sha256-hex>:r=<scope>[,<scope>...]
```

- `w=`: the one scope the key writes. The key also reads it. A key
  without `w=` is read-only.
- `r=` (optional with `w=`, required without): more scopes the key may
  read. A request reads only the key's default scope (`w=`, or the first
  `r=` scope of a read-only key) unless its `scopes` argument names others.
- `s=` (optional, one scope, not equal to `w=`, needs `w=`): the scope
  `share` copies into. It grants no reads.

A scope is 1 to 64 characters of `a-z`, `0-9` and `-`.

A read-only key (`<hash>:r=team`) reads its `r=` scopes. The server
refuses every write from it: `memory` create, update (archive included),
delete and share return a tool error, and every `POST /repo-index/*`
returns 403, checked before the body is read. Searches and gets still record usage (the access counters)
on the rows they return, as for every key. Give team clients a read-only
key; give a write key only to whoever curates the team scope (and to the
indexer).

The server checks the key before it reads a request body: `/mcp` answers
401 to a request without a valid key and never buffers its body (bodies
stay capped at 2 MiB, 413 above). `/hooks/push` refuses a missing
credential or a wrong GitLab token before the body; a GitHub signature
covers the body, so that path reads at most 2 MiB first. `/console/login`
takes at most 16 KiB.

## Share into a team scope

Example key: `<hash>:w=me:r=me,team:s=team`. It writes `me`, reads `me` and
`team`, and shares into `team`.


`memory` with `{"operation": "share", "id": "<id>"}`:

- The source must be a live memory in the key's write scope. Any other id
  answers `memory not found: <id>`.
- A key without `s=` gets `this key has no share scope`. A `target`,
  `scope`, `to` or `destination` argument is refused: the key decides the
  destination.
- The copy is independent: content, category, tags and the embedding.
  Metadata is not copied. Content and tags are shared on purpose.
- The answer is a receipt, `{"shared": true, "provenance": {"copy_id",
  "dest_scope", "source_scope", "source_id", "shared_at"}}`, never the
  copy: `s=` grants no reads of the team scope.
  The server keeps provenance outside the copy's metadata.
- Sharing the same memory again writes nothing and returns the existing
  copy's receipt with `"shared": false`, also when that copy is archived. After a
  team key deletes the copy, a new share is possible.
- A share never archives a team row, at write time or later in the
  maintenance worker, and a later team write never archives the copy:
  the pair stays live with an open link. A team key can still edit, archive
  or delete the copy by hand.
