# mem0ri4n design decisions

Entries record the decision and its rationale at the version indicated. Later
entries describe replacements, including the current tag graph.

## Foundations (first version)

- Rust, one binary, one SQLite file, configuration from environment variables
  only.
- Embeddings only, 768 dimensions. Providers implement one trait with
  `EmbedKind` (Document or Query), so model-specific prefixes stay inside the
  provider.
- Chunk-and-average lives in `Embedder`, not in one provider. This fixes a gap
  in the upstream [rembr](https://github.com/radicalgeek/rembr) project, where
  only the Ollama client chunked long input.
- One schema source: migrations run in `Store::open()` and are tracked with
  `PRAGMA user_version`. This fixes upstream rembr's two schema sources that
  drifted apart.
- Few tools: `memory`, `search`, `stats`, and `catalog` (the repo file catalog
  for OKF lazy loading, added later).

## Brute-force cosine instead of sqlite-vec (first version)

- Chosen: a full cosine scan in Rust.
- Why: at personal scale (thousands of rows) a full scan is fast, and dropping
  the SQLite extension removes the riskiest dependency.
- Rejected: `sqlite-vec`. Later growth to tens of thousands of rows was handled
  by the vector cache and rank-first search (below), not by an index.

## Hand-rolled JSON-RPC instead of rmcp (first version)

- Chosen: stateless JSON-RPC over axum, about 150 lines for the
  streamable-HTTP subset the server needs.
- Why: the API churn of the `rmcp` crate was a bigger risk than the protocol
  code.
- JSON-RPC batch requests are not supported. Revisit only if a real client
  sends batches.

## Write bands: newest wins (0.9.0)

- Old rule: a write at cosine >= 0.85 to an existing memory was refused and
  returned `duplicate_of`. That is oldest-wins: a corrected fact lost to the
  stale fact it corrected. It also disagreed with the maintenance worker,
  which archives the older side.
- Now the write path runs the same three bands as the worker:
  - at or above `MEM0RI4N_DEDUP_THRESHOLD` (default 0.85) the new row is
    stored and every live near-duplicate is archived with `superseded_by`;
  - between `MEM0RI4N_MAINTENANCE_LINK` (default 0.80) and the threshold a
    link is recorded and nothing is archived;
  - below that, a plain insert.
- `MEM0RI4N_DEDUP_THRESHOLD=0` turns the bands off.
- `update` with new content runs the same bands, so an edit cannot create an
  unchecked near-twin.
- The worker compares `(created_at, id)` because both of its rows are old; the
  write path treats the row being written as the newest.

## Five categories (0.7.1)

- Chosen: `insights`, `decisions`, `preferences`, `workflows`, `projects`.
- Why: the earlier 12 labels had no definitions and overlapped (facts,
  learning, insights and patterns described the same kind of thing). Writers
  hedged and filed one fact under several labels: most near-duplicate pairs
  in a test store were cross-category.
- Retired labels: facts, context, conversations, learning went to
  `insights`; goals, reminders to `projects`; patterns were split per item
  between `insights` (descriptive) and `workflows` (procedural).

## Archive guard (0.9.4)

- Problem: newest-wins archiving at cosine >= the dedup threshold lost facts.
  In a labelled check, in more than half of the archived pairs the older
  row held a detail the newer one lacked: an error text, a command and its
  flags, a PR number, a path. Similarity cannot tell these from true duplicates; the losses
  appeared at every level from 0.85 up.
- Chosen: a plain-text guard, no model (`src/detail.rs`). It takes the
  concrete tokens of the older row and archives only when the newer row
  contains every one of them. Otherwise both stay live and the pair is only
  linked.
- Measured on 90 labelled pairs: it keeps 51 of the 60 losses and still
  archives 9 of the 17 true duplicates.

## Reembed subcommand (0.4.0)

- Vectors from different embedding models live in different spaces, so mixing
  them makes cosine scores meaningless. After a change of
  `EMBEDDING_PROVIDER` or `EMBEDDING_MODEL`, `mem0ri4n reembed` (same env as
  the server) re-embeds every row with the current provider.
- `set_embedding` leaves `updated_at` alone: the content did not change.
- It stops at the first provider error. A re-run is safe and finishes the
  rest. Stop the server, or work on a copy, before running it.
- Azure OpenAI needs no own provider: its `/openai/v1` path is
  OpenAI-compatible, bearer auth included. Google AI Studio's compatible API
  also works (`dimensions: 768` is honoured; vectors come back not
  normalised, and `Embedder` normalises them).

## Scopes and keys (0.10.0, 0.15.0)

- One store holds several isolated scopes, for example a personal scope and
  one per project. Schema v7 adds `memories.scope`, default
  `storage::DEFAULT_SCOPE`. Scope names are `[a-z0-9-]`, 1 to 64 characters.
- The key decides the scope. `x-api-key` is hashed (SHA-256) and looked up in
  `MEM0RI4N_KEYS`:
  `<sha256hex>:w=<scope>[:r=<scope>,<scope>];<sha256hex>:w=<scope>`.
  - `w=` is the one scope the key writes.
  - `r=` lists the scopes it may read; it defaults to the write scope and
    always includes it.
  - `mem0ri4n hash-key <key>` prints the digest. The server never stores a
    raw key.
  - The map is parsed strictly at startup. A malformed map stops startup and
    names the entry and the problem.
- No key, an unknown key, or no `MEM0RI4N_KEYS`: `/mcp` and `/console` answer
  401. There is no open mode. The old single `MEM0RI4N_API_KEY` is a startup
  error that tells the operator to migrate. `/health` stays open (without
  a key it says only `{"status":"ok"}`).
- Reads use the write scope by default. Since 0.15.0, `search`, `memory` get
  and list, and `stats` take an optional `scopes` array. The server cuts it
  to the key's `r=` grant with `Principal::select_reads`: names outside the
  grant are dropped without an error, and an empty result reads the write
  scope alone. Writes ignore `scopes` and always go to the write scope.
- Another scope's id behaves exactly like a missing id ("memory not found",
  `{"deleted": false}`). There is no "forbidden" answer, so a key cannot probe
  which ids exist elsewhere.
- Write bands and the maintenance worker compare rows only within one scope.
  The worker has no key: it walks every scope, but judges each row only
  against its own scope. `record_link`, `archive_superseded` and
  `enqueue_dirty` also refuse cross-scope ids in SQL, as a second line of
  defence.
- Stats count the requested scopes only; `db_size_bytes` is the whole file.
- Admin commands such as `reembed` have no key and work on every scope.

## Client gating by configuration (0.10.1)

- The hook clients in `hooks/` contain no workspace or repo names. Two
  environment variables, set per machine and per harness, decide what they do:
  - `MEM0RI4N_KEY`: the API key, which picks the server scope. Unset or
    empty, every client does nothing and exits quietly.
  - `MEM0RI4N_ROOT`: the absolute root of the one repo this key belongs to.

## Vector cache (0.10.3)

- Decoding every embedding BLOB on every search or write can exhaust a
  recall hook's timeout before the server ranks any results.
- Chosen: the Store keeps the decoded vectors of every live row (embedded,
  not archived) in memory, as `Arc<[f32]>`, so a read shares them and never
  copies the set. Search, write bands, console and maintenance worker read it
  through the same methods as before (`all_embeddings`, `embeddings_in`,
  `embeddings_after`, `embeddings_for`).
- Full precision f32. Rejected: f16 and quantisation. With f32, scores stay
  identical to the disk path, so no threshold and no stored link similarity
  shifts. Cost: about 3 KB per row (768 dimensions), so about 3 MB per
  thousand rows.
- The server builds the cache at startup, before it listens. Elsewhere (tests,
  `reembed`) it builds on first use. It logs one line, `vector cache built`,
  with rows, MiB and ms.
- Coherence rules:
  - The cache sits inside the same mutex as the connection. A writer changes
    disk and cache under one lock, so no reader sees them disagree.
  - Every writer that can change a row's embedding, archived flag or
    existence re-reads that row after its SQL: `create`, `update`,
    `set_embedding`, `delete` and `archive_superseded` (and
    `archive_if_covered`, which calls it).
  - Scope and created_at never change after insert, so they are cached as
    written.
  - If a re-read fails, the whole cache is dropped and rebuilt from disk on
    next use. A committed write is not reported as failed, and a stale entry
    is never served.
  - Writes from another process are invisible to the cache (`reembed` on a
    live database, a manual `sqlite3` edit, a restored backup). Restart the
    server after any of them.
  - A new mutation path must call `Inner::sync` for each id it touches. The
    test `vector_cache_follows_every_mutation_path` compares every cached
    reader with its SQL equivalent after each path.

## Rank-first search (0.10.4)

- Many rows have positive cosine similarity. Fetching every candidate by id
  before ranking spends most of the query on rows the caller will never see.
- Chosen: every score is known before any row is fetched, so the search ranks
  first and then fetches rows in score order until `limit` rows pass the
  category and tag filters. The output does not change, because the filters
  are per-row and the sort is stable.
- The old function stays as a test oracle
  (`rank_first_search_equals_the_reference_search`).

## Console sign-in and one build at a time (0.10.5)

- `GET /console` without a valid key serves a sign-in form.
  `POST /console/login` checks the key and sets the `mem0ri4n_key` cookie
  (HttpOnly, SameSite=Strict, `Path=/console`, one year). A cookie whose key
  is no longer valid gets the form with its own message and is cleared.
  `GET /console/logout` clears the cookie. A `?key=` in the address is
  never read (keys in URLs land in history and proxy logs). Behind a TLS
  proxy that sets `X-Forwarded-Proto: https` the cookie also gets `Secure`.
- Sign-in success and failure are logged with the first 8 hex digits of the
  key's SHA-256 digest and the write scope, never the key.
- The page and `/console/data` read the key from the cookie or from
  `x-api-key`. The console is read-only: choosing a scope never writes.
- Every console build runs on the blocking pool, one at a time. A second
  build while one runs gets 503 with `Retry-After`. Before, a slow build held
  an async runtime thread.

## Bounded console clustering (0.11.1)

- A tag carried by every row proposes a quadratic number of pairs for
  clustering. Revisiting its members after each merge compounds the cost.
- Chosen for the leaf clustering:
  - memories with the same tag set start as one weighted unit;
  - a pair budget, `CONSOLE_PAIR_BUDGET` (2M), counts the candidate pairs over
    all tags. Over it, the tags on the most units are demoted until it fits.
    A demoted tag still counts in every similarity, but no longer proposes a
    pair. Demoted tags are logged with their unit counts;
  - after a merge only pairs through the merged side are rescored;
  - tag maps use a fixed hasher instead of SipHash, so sums run in the same
    order on every run and the result is reproducible.
- Parent grouping uses a dot-product matrix and a best-partner cache per row.
  Memory is m^2 floats in the leaf count.
- Payload: topic links are sent only between children of the same parent and
  at or above `CONSOLE_LINK_MIN` (0.68), the slider minimum, because that is
  all the page can draw. `metadata` is sent as `{source}` only. Content is
  sent in full, because the detail panel shows it; most of the payload is
  content.
- Demoting many tags can leave a parent with hundreds of children.

## Console row cap and windows (0.11.2, 0.15.1, 0.16.1)

- `MEM0RI4N_CONSOLE_MAX_ROWS` (default 20,000) is the largest selection the
  console draws whole. A slow host keeps the default; a fast host can raise
  it.
- Over the cap, the console draws one window of `MEM0RI4N_CONSOLE_WINDOW`
  items (default 5,000, never above the cap), newest first, and pages through
  the rest with `?offset=`. At or under the cap the whole selection is drawn.
- Rejected: a refusal page (the first design). It left a key whose only scope
  is large with no console at all.
- Rejected: a stratified sample. It hides which memories are missing and
  cannot reach a given one. A window reaches every memory by paging, and its
  content is easy to name on the page.
- Rejected: category or tag filters. One category can still exceed the cap,
  so a filter would need the window anyway.
- Payload: `window` = `{truncated, shown, total, offset, limit, cap}`. The
  page says what is shown and why, and offers newer and older links. The
  render cache keeps one entry per scope set, with the window in the key, so
  paging replaces the entry instead of adding one.
- A 5,000-item window bounds clustering and payload size. Sorting still
  touches the whole selection, and drawing all rows just below the cap can
  still be expensive.
- Known limit: the vector cache of the whole scope is in memory anyway, so
  the memory floor is set by the scope, not by the window.
- 0.16.1, split by kind: when a windowed selection holds both memories and
  repo sections, each window is split between the two kinds in proportion
  to their totals (`console_shares`, at least 1 row for a non-empty kind),
  each kind newest first. Before, a fresh repo index filled the whole window
  with file sections and showed no memories.

## Index on memory_links(b_id) (0.11.3)

- The links clean-up trigger runs
  `DELETE FROM memory_links WHERE a_id = ? OR b_id = ?`. The primary key
  `(a_id, b_id)` covers lookups by `a_id`. Indexing `b_id` as well gives SQLite an index for
  either side of the cleanup.
- `Store::open` runs `CREATE INDEX IF NOT EXISTS memory_links_b`, outside
  `user_version`: an index changes no data, so it needs no schema bump.

## Repo index (0.12.0)

- What: `mem0ri4n index-repo --repo <path> --scope <scope> [--name <name>]`
  indexes a git repo's tracked markdown (`git ls-files -z -- '*.md'`), cut at
  headings. `search` with `source: "repo"` returns a path and a line range to
  open. The repo files stay the source of truth; the index is derived, and
  only the indexer writes it. Code: `src/repo_index.rs`.
- Separate table: rows live in `repo_sections` (plus `repo_sections_fts`),
  separate from memories. Access counts, write bands and memory stats apply
  to memories. Maintenance may link a section but never archives it.
- The tables are created with `CREATE ... IF NOT EXISTS` at open, outside
  `user_version`, like the `memory_links_b` index.
- Cut rules:
  - YAML frontmatter is stripped; its `description:` feeds the file row.
  - Cut at ATX h1 to h3 outside fenced code; h4 and below stay inside.
  - A section under 300 characters merges into the previous one; a small
    first section absorbs the next one instead.
  - One `file` row per file: title plus description.
  - Line numbers are real file lines, frontmatter included.
- Input budget: every embed input (doc prefix, heading path, text) is at most
  3,000 characters (`EMBED_BUDGET_CHARS`), leaving room for text such as
  code that can use more tokens per character. Long
  sections split at paragraphs, each piece starting with the last 200
  characters of the one before. Batches of 32 texts.
- A batch rejected as too large falls back to one call per piece. A piece
  still rejected is halved up to 3 times; the halves' vectors are averaged
  into one row that keeps the hash of the whole input, so the next run does
  not embed it again.
- Incremental: the last indexed commit is stored per (scope, repo) in `meta`.
  The next run diffs that commit against the working tree, so uncommitted
  edits count. Changed files are re-cut and compared by key, sha256 of the
  embed input and model: only changed pieces are embedded, and unchanged
  rows keep their id. Renames move rows in place. An unknown base commit
  means a full pass. Untracked files are not indexed.
- Paths dirty at the end of a run are stored and re-checked next run, so a
  reverted uncommitted edit leaves the index.
- Concurrency: the database uses the default rollback journal, not WAL.
  `Store::open` sets a 10 s busy timeout; the indexer embeds outside any
  transaction and writes each file in one short IMMEDIATE transaction. The
  server keeps running during an index run.
- Freshness: a run that changed rows bumps `meta.repo_index_generation`. Each
  repo search reads the counter and reloads its repo vectors when it moved.
- Search: `source` is "memory" (default), "repo" or "all". Repo hits carry
  repo, path, line range, heading path, a 200-character snippet and the
  scores, with the same 0.7/0.3 semantic and keyword mix. "all" interleaves
  both kinds by score with a `type` field. Category, tags and
  `min_similarity` apply to memories only. The tool description tells agents
  that hits are pointers to open, not content to trust.
- `reembed` does not touch repo rows. Each row stores its model, so the next
  `index-repo` run re-embeds them after a model change.

## Embed URL list and excludes (0.13.0)

- Why: a low-power host may embed hundreds of times slower than a machine
  with a fast embedder, while the same model file gives interchangeable
  vectors on both.
- URL list, `index-repo` only: `OPENAI_BASE_URL` may be a comma-separated
  list, fastest first. Each URL is probed in order with one small real embed
  (same model, key and `dimensions` as the run), and the first that answers
  is used. Timeouts: 2 s to connect, 30 s for the request (a helper may need
  time to load its model). Every probe and the choice are logged. One URL is
  not probed. The server and `reembed` refuse a list at startup.
- Excludes: repeatable `--exclude <glob>`. A pattern without `/` matches the
  file name in any directory; with `/` it matches the repo-relative path.
  `*` stays within one path segment, `**` spans zero or more. Stored rows of
  an excluded path are dropped on the next run. Reason: generated index
  files change on every commit and are not worth embedding.

## Remote indexing and roles (0.14.0)

- Goal: whoever can embed does the embedding, and the server holds the rows.
  Roles are configuration, not code:
  - same machine: `index-repo` writes the local database;
  - different machines: a client embeds locally and uploads rows
    (`index-repo --remote`);
  - no client: the server indexes by itself within `MEM0RI4N_INDEX_SELF`.
- One indexer, two seams: an `IndexStore` (the local `Store`, or
  `RemoteStore` over HTTP in `src/repo_remote.rs`) and a content source
  (working tree or a git ref). Cutting, hashing, excludes and embedding are
  shared.
- Keep rows: a row whose hash and model match is sent back without a vector,
  and the store updates it in place only if a matching stored row exists. So
  uploads carry only new vectors.
- API under `/repo-index/`, same key map as `/mcp`: `GET state`,
  `GET hashes`, `POST lease|file|delete|rename|marker`. Reads need the scope
  in the key's read scopes; writes need it to be the write scope (403
  otherwise). A row with another model than the server's `EMBEDDING_MODEL`
  gets 409, a vector of the wrong dimension 422, a body over
  `MAX_BODY_BYTES` 413. Vectors travel as base64 of little-endian f32.
- Body limit: 16 MiB since 0.15.2. A request carries one file's rows, and one
  large markdown file with a few hundred headings needed more than the
  original 2 MiB.
- Lease: per (scope, repo), 10 minutes, set by compare-and-set in one
  IMMEDIATE transaction on the database host's clock. Every write renews it.
  Local runs take the same lease, so a local and a remote run never write at
  once. A run that finds the lease held reports `skipped: lease held by ...`
  and exits 0.
- Remote content comes from git at `--ref` (default `origin/main`), never
  from the working tree, because the client's clone may hold other people's
  or sessions' uncommitted edits.
- The client reads the server's model first and stops before embedding when
  its own `EMBEDDING_MODEL` differs. The doc prefix is not in the hash, so a
  different `EMBEDDING_DOC_PREFIX` on the client is not detected.
- Self-indexing policy: `MEM0RI4N_INDEX_SELF=off|small|all` (default all) and
  `MEM0RI4N_INDEX_SELF_MAX_TEXTS` (default 200), for local runs. `off`
  refuses every run; `small` refuses a run above the maximum unless
  `--allow-slow` is given. The count comes from a pre-pass before any write.
- Kit: `deploy/embedder/index-client.sh` checks free memory, load and busy
  processes (`MEM0RI4N_INDEX_CLIENT=auto|always|never`), starts llama-server
  on loopback for one run, and stops it on exit. Its last line is
  `index-client: ran|skipped <reason> exit=<n>`.

## Console draws repo sections (0.16.0)

- Why: a scope that holds only a repo index showed an empty console.
- Each `repo_sections` row of the selected scopes is one console item with
  `kind: "file"`, category `files`, label `repo:path#heading` and id
  `file:<rowid>`, so it cannot collide with a memory id. The graph draws
  every node as a circle; a file section differs from a memory by colour
  (0.27.9: squares dropped).
- Clustering is by tags, and sections have none, so each section gets
  synthetic tags: the repo name, every directory prefix and the file path.
  These tags are not sent to the page. A file bubble is named by the path its
  members share.
- The render cache key includes `Store::repo_marker`, so a new indexed commit
  rebuilds the page even when the section count stays the same.
- The scope picker is a dropdown with a text filter and a checkbox per scope,
  with memory and section counts. It loads the new selection once, when the
  panel closes, not on every tick.

## Snapshot scopes: added in 0.11.0, removed in 0.16.0

- What it was: a read-only, compressed copy of another instance's database,
  served as one scope, with an uploader and a receiver endpoint.
- Why removed: more machinery than the job needs. The repos are the source of
  truth, and mem0ri4n is an index over them.
- Replaced by: remote indexing (0.14.0). A scope is indexed from a clone of
  its repos with `index-repo`; a fast machine can do the large first index
  with `--remote`, and the server keeps up with the increments.
- A leftover `MEM0RI4N_SNAPSHOTS` or `MEM0RI4N_SNAPSHOT_*` variable does not
  stop startup: the server logs one warning and ignores it.

## Many repos per run: `index-repos` (0.19.0)

- Why: a small team keeps several doc repos in one shared scope next to
  personal ones. The store already held many repos per scope; only the CLI
  ran one repo per call. Design: `docs/design-team-layer.md` (F1). No
  tenants or projects: scopes and key grants stay the only access model.
- Repo list in JSON (`serde_json` is already a dependency), unknown fields
  rejected. Names follow the remote API's repo rule in every mode, so an
  entry never breaks when `--remote` is added. Keys never sit in the file:
  `key_env` names the variable.
- Each entry runs through `index_with` with its own lease; a failure or a
  held lease affects that entry only. Statuses `lease-held` and `behind`
  come from a new `skip_kind` report field, not from message text. stdout
  is only the JSON report (logs go to stderr for this command); exit 0, 3
  (partial) or 1 (all failed).
- `MEM0RI4N_INDEX_SELF=small` is one remaining budget for the batch, not a
  pre-count of all repos: counting without holding every lease gives a
  stale sum. Earlier repos may be done when a later one is refused.
- No pruning: a list may cover only part of a shared scope, so absence is
  no authority to delete.
- Cache fix: `repo_write_file` and `repo_rename_file` bump the repo
  generation in their own transaction. Before, only the end marker did, so
  a run that failed half way left committed rows that vector search missed.
  Cost: the first search after a write reloads the vector set.
- Repo hits carry `scope`. Recall pointers are keyed by (scope, repo, path);
  local ones (`MEM0RI4N_TOOLS_REPO`) keep `path:line`, others show
  `scope/repo:path:line`. A Read credits local pointers only; old state
  entries without `repo` are local. `MEM0RI4N_TOOLS_SCOPES` reaches the
  pointer search only. Rust and `recall_tools.py` changed together, so the
  state file format stays shared.

## Share a memory into a team scope (F2)

- Why: a team member publishes one personal memory into a shared scope
  without a second access model. Design: `docs/design-team-layer.md` (F2).
  Scopes and key grants only: no tenants, projects or admin API.
- Key map: optional `s=<scope>`, at most once, one scope, different from
  `w=`. It is publish-only and never joins `read_scopes`; reading the team
  scope still needs `r=`. Maps without `s=` parse to the same principal as
  before (`auth::tests::maps_without_s_parse_exactly_as_before`).
- Surface: `memory` operation `share` with `id`. No destination argument:
  `target`, `scope`, `to` and `destination` are refused by name, so a
  caller never thinks it chose a scope. `scopes` stays the read selector
  that writes ignore. The grant is checked before the id, so a key without
  `s=` learns nothing about ids.
- Snapshot: `Store::share` runs one IMMEDIATE transaction that re-checks
  the source (live, in the write scope), looks up the existing share, and
  inserts the copy plus its provenance row. A legacy source without a
  vector is embedded outside the lock first; the vector is used only while
  the source text still equals what was embedded. The copy's metadata is
  `{}`.
- Provenance lives in `memory_shares(copy_id, dest_scope, source_scope,
  source_id, shared_at)`, unique on `(dest_scope, source_id)`, created on
  open outside `user_version` like the repo index, so `SCHEMA_VERSION`
  stays 7. Its GC trigger fires on the copy only: a hard-deleted copy
  allows a new share, an archived one blocks it, and deleting the personal
  source keeps the copy's provenance.
- Re-share writes nothing and returns the existing copy's receipt
  (`"shared": false`). Every share answer is a receipt
  (`shared`, `provenance`) without the copy, because a re-share returned
  the CURRENT team copy and so let a publish-only key read team edits.
  Test: `server::tests::a_repeated_share_returns_a_receipt_not_the_team_copy`. No refresh, no fuzzy duplicate check, no link writes.
- No archiving by a share: the share path runs no write bands, and
  `archive_if_covered` returns the new `ArchiveOutcome::Refused` when the
  winner is a row in `memory_shares`. Both the write path and the
  maintenance worker treat it like `Kept`: both rows stay live and an
  open link is recorded. The rule follows the row, so a copy that a team
  key later edits still never archives another team row.
- Loser side too: `archive_if_covered` also refuses when
  the LOSER is a shared copy, so neither a later team write nor the
  maintenance worker archives a share. Before, a share could lose to a
  later team write, which made donated rows the one kind of team data that
  an unattended process could hide. Test:
  `storage::tests::a_shared_copy_is_never_archived_as_the_loser`.
- Tests: `auth::tests::s_names_the_share_scope_and_grants_no_reads`,
  `malformed_maps_are_rejected` (new `s=` cases), and the `server::tests`
  share tests (copy, visibility with and without `r=`, refusals, re-share,
  legacy source, maintenance never archives a team row). The maintenance
  test fails with the `Refused` gate disabled.

## Claude Code plugin (F3)

Layout replaced by "One plugin folder for Claude Code and Codex" below.

- Why: installing the hooks and the MCP server by hand meant editing
  `settings.json` on every machine. Design: `docs/design-team-layer.md`
  (F3). Use the official plugin manifest, marketplace and hook schemas.
- The repo root is both the marketplace and the plugin (`"source": "./"`),
  so the hooks reach `hooks/claude-code/` without a copy. The root must
  stay free of `bin/`, `skills/`, `.mcp.json` and `CLAUDE.md`, because
  they would load as plugin parts.
- `mcpServers` sits inline in `plugin.json`, not in a root `.mcp.json`,
  which would also load as project config for anyone who opens the repo.
  URL and key come from `userConfig` (`server_url`, `api_key` sensitive,
  `tools_scopes`) through `${user_config.KEY}`.
- `version` is set in `plugin.json` only and must move with `Cargo.toml`
  (`test_plugin_run.py` checks it). The marketplace entry carries none, so
  validate does not warn about two versions.
- `hooks/hooks.json` loads by default; `plugin.json` does not name it
  again, so no hook is registered twice. Hooks call
  `bash "${CLAUDE_PLUGIN_ROOT}/hooks/claude-code/plugin-run.sh" <sub>`:
  the explicit `bash` needs no exec bit, and the quotes keep a path with
  spaces one word.
- The launcher resolves URL and key as a pair: both from `MEM0RI4N_URL`
  and `MEM0RI4N_KEY` when both are set, else both from the options, so a
  lone override never sends the configured key elsewhere.
  `MEM0RI4N_TOOLS_SCOPES` wins over the scopes option.
- Binary: `mem0ri4n-recall` from `PATH`, then
  `$CLAUDE_PLUGIN_DATA/bin`. The data folder survives plugin updates and needs no
  `PATH` change. No binary in git; without one the hooks log once and exit 0.
- One curated recall hook (`prompt`). `capture-prompt.sh` is not wired: it
  claims the same per-session directory as `prompt`. `remember:` capture
  needs a capture-only entry point first.

## No server-side content filter (0.20.2)

- The server stores memory text as supplied. The key bounds access and a
  share is an explicit copy. The `remember:` capture hook removes
  `<private>` spans before sending a prompt.
- The indexer reads tracked files locally and the committed tree remotely.
  An ignore rule does not protect a file already tracked by Git.

## Index triggers: commit hook, schedule, `--check`, rewind (0.21.0)

- Trigger indexing after local commits so documentation can be found before
  the next scheduled run. A schedule also covers pushes from another clone.
- `hooks/git/mem0ri4n-index`: one script installed as `post-commit`,
  `post-merge` and `post-rewrite`. A commit and an
  amend fire post-commit (amend also post-rewrite `amend`), a fast-forward
  pull fires post-merge, a pull with rebase fires post-commit per replayed
  commit and post-rewrite `rebase` at the end, while the rebase folder
  still exists. So post-commit skips during a rebase, post-rewrite skips
  `amend`, and each operation starts one run. The command comes from
  `git config mem0ri4n.indexCommand`. An unconfigured clone exits immediately.
  The run is detached (`nohup`, no stdin); the lease handles overlap.
- `index-repos --check`: state read plus `git rev-parse`, no lease, no
  embed. `current` when the stored commit equals the head and no tracked
  markdown is dirty (working-tree source); exit 4 when all are current.
  `index-client.sh` calls it before the resource checks and the embedder
  start; any other exit (including an older binary) runs as before.
- Rewind exception: the run used to skip whenever the stored commit is not
  an ancestor of the head. With `ref: HEAD` that wedges after a pull with
  rebase rewrites an indexed unpushed commit. Now the run goes on when
  the stored commit exists in this clone, no remote-tracking ref contains
  it, and the source is local (working tree, `HEAD`, a local branch). A ref
  under `refs/remotes/` or a bare commit id stays strict: there a
  non-ancestor store means a force-push or another machine ahead, and a
  shared scope must not rewind by itself. A clone without the stored
  commit still skips (it may be another machine's newer work). A repo with
  no remote treats every commit as its own. The report carries `rewound`.

## Personal and team indexing, review fixes (0.21.1)

- Root cause: indexing a commit before it is pushed puts a commit in the
  store that the server and other machines lack, so a scheduled or remote
  indexer cannot tell newer from older and must skip. Fix: say what each
  repo is. `repos.json` entries get `kind`, `personal` or `team`; default
  `team`, so a 0.21.0 list keeps its refs.
- Personal: `HEAD` by default (working tree locally), only while `HEAD` is
  on the default branch (`origin/HEAD`, else `main`/`master`, else the
  current branch with no remote); otherwise status `not-default-branch`.
  The rewind rule is not widened: pushed work on another branch looks the
  same as another machine's work. One writer machine per personal slot.
- Team: `origin/main` by default, never rewinds, even with a local ref.
  Member-machine triggers (`commit`, `session`, `idle`) skip team entries
  (`team-skipped`) unless the entry says `"writer": true`. The trigger
  comes from `--trigger` or `MEM0RI4N_INDEX_TRIGGER`, because the git hook
  and session start run an opaque configured command string.
- `--check` uses the run's own base rule (one function, `base_verdict`)
  and reports `blocked` with a reason for a store commit this clone lacks
  or cannot move from, and for a store model that differs. Exit codes: 4
  nothing to do (current, not-default-branch, team-skipped), 0 something
  stale, 5 blocked or failed with nothing stale. `index-client.sh` skips the
  embedder on 4 and 5 and runs only the stale entries (`--only`) on 0; other
  exits (older binary) run as before. The check now gets the run's
  embedding settings, so a model or prefix mismatch is real.
- Config fingerprint: sha256 (16 hex) over sorted excludes, model, document
  prefix text and kind, stored with the commit marker (local meta key,
  optional `fingerprint` in `/repo-index/marker` and `/repo-index/state`).
  A different stored value makes `--check` say `stale` and the run a full
  pass, so a removed exclude is indexed. A marker without one (older
  client) clears it, and a store without one compares nothing, so mixed
  versions never wedge. Known gap: the row hash does not include the
  provider prefix, so a changed prefix gives a full pass that re-embeds
  nothing; a model change does re-embed (rows carry their model).
- Single-flight in `index-client.sh`: `flock` on a lock file in
  `${XDG_STATE_HOME:-~/.local/state}/mem0ri4n`, `mkdir` where `flock` is
  missing (macOS), with takeover of a dead holder's folder. A trigger that
  finds the lock held writes a pending file and exits (`queued`); the holder
  releases, checks the pending file, re-takes the lock and runs again, at
  most 3 runs. The lock fd is closed for the run, so an embedder cannot keep
  it. Empty arrays are guarded for bash 3.2 under `set -u`.
- Git hook: clears `git rev-parse --local-env-vars` (observed: post-commit
  runs with `GIT_INDEX_FILE=.git/index`), sets `MEM0RI4N_INDEX_TRIGGER=commit`,
  detaches with `setsid` (else `nohup`), stdin `/dev/null`. The log line has
  hook, repo, head and outcome, never the command; the log is cut to its
  last 500 lines past 256 KB.
- Visibility: every `index-repos` run merges its per-entry result into
  `index-status.json` (label, status, head, stored commit, time, since,
  reason; tmp file then rename). `since` is the last good time; a `stale`
  from a check never replaces a bad status, so check-then-fail cycles still
  age. `mem0ri4n-recall session-start` reads the file (no network) and adds
  one `SessionStart` `additionalContext` line when an entry is blocked,
  behind or failed for over 24 h. Marker age alone would alarm on quiet
  repos.
- Session-start trigger: `MEM0RI4N_INDEX_COMMAND` starts detached (own
  session via `setsid`, null stdio, git's local variables cleared,
  `MEM0RI4N_INDEX_TRIGGER=session`) at most once per 10 minutes (stamp file
  mtime). The client lock covers races. An idle trigger is optional.
- The final marker records a completed run. A crash between file writes and
  the marker can leave a partial index if the ref returns to the old commit.

## Repos in the console graph, personal / team switch (0.21.2)

- A scope containing only indexed sections still needs a navigable graph.
  The repo nodes described here were replaced by the tag graph in 0.21.3.
- One graph, no second view. The top level holds tags (circles) and repos
  (rounded squares, `repos` colour in the legend). A repo opens its folders
  and files as squares (`/console/api/repo`, one folder level per request,
  200 children per page), a file opens its sections as a chain in line
  order (`/console/api/file`, at most 500). The "repos indexed" and "file
  sections" tiles open a level with every repo (`/console/api/repos`).
- Topic cap: repos count as topics. They take at most a quarter of `n`
  (at least one when any exist), most sections first; tags fill the rest.
  Repo bubbles are sized against the largest repo drawn, tags against the
  largest tag, because a section count and a memory count are different
  units.
- Search: the existing `/console/api/search` now returns memories and
  sections in one list ranked by score, each item with `type`, the same
  merge the MCP tool does for `source: "all"`. Both kinds share one query
  embedding. This version derives links and tag chips from memory hits.
- Scope rules: unchanged. Every new level reads the scopes `reader()`
  returns. `scope=` names the repo's scope and must be in that selection;
  a scope outside it answers the same 404 body as a missing repo or file,
  so the reply does not reveal that a repo exists.
- Last indexed time is the newest row's `indexed_at`. The marker keeps only
  the commit, the dirty list and the fingerprint, so a run that changes
  nothing does not move the time; the commit is shown next to it.
- Personal / team: two separate servers with separate databases. The page
  keeps two endpoints: personal is the server that served it (cookie as
  before); team is a URL and key typed into the page and kept in the
  browser's localStorage, never sent to the personal server. The browser
  calls the team server's `/console/api/*` directly with the key in
  `x-api-key`. No server-to-server proxy. "Both" makes two requests and
  shows each server's answer on its own (side panel sections, dotted
  outline for team nodes); scores from two servers are never ranked
  together.
- CORS: `MEM0RI4N_CONSOLE_ORIGINS` (comma list, exact origin match) on
  `/console/api/*` only. Listed origin: `Access-Control-Allow-Origin` is
  that origin, `Vary: origin`, `server-timing` exposed, preflight 204
  allowing GET and `x-api-key`, no credentials. Unlisted origin or empty
  setting (the default): the response is exactly what it was before.
- Known limits: the team key in localStorage is readable by any script
  that runs on the console origin; the console escapes all stored text, but
  this is weaker than the HttpOnly cookie. The stat tiles and the store
  feed count the personal server (the feed follows "team" when only team
  is on). A `build.py` snapshot has no API, so its repo levels show the
  load error like its other levels.

## Frontmatter tags, one tag graph, section links (0.21.3)

- Frontmatter: the cutter reads `description`, `tags` (block `- x` list,
  flow `[a, b]` list or one value), `type`, `updated` and `status`. Tags
  are canonical kebab-case, deduplicated, at most 32 of 64 characters;
  the server normalises them again, so a client cannot write raw tags.
  The fields live in `repo_files` (one row per file); every section of the
  file gets the file's tags in `repo_sections.tags`. Both are added with
  `CREATE TABLE IF NOT EXISTS` and a once-only `ALTER TABLE`, like the
  other repo tables, so `user_version` stays 7 and old rows read as
  "tags pending".
- `status: stale` hides a file from search (MCP and console), from the
  repo vector cache and from the console graph. The rows stay, so a file
  that loses the status comes back without a re-embed.
- Fingerprint: the input string moves from `v1` to `v2`. Every repo is
  stale once and gets one full pass. Section hashes do not change, so the
  pass embeds nothing; it only writes the frontmatter and section tags.
  A meta-only change bumps the repo generation so caches reload.
- Wire: `POST /repo-index/file` takes an optional `meta`. An old client
  that sends none keeps the stored meta, so an old and a new client can
  share a store without wiping each other's tags.
- The whole-file `@file` row is now written only when the file has a
  `description`; its content is that description. Before, every file got
  one, mostly empty, and it showed as an empty search hit and as the first
  section twice in the file view. Search and the file view skip any
  remaining empty `kind: file` row from an older store.
- Derived tags (files without frontmatter tags), filled after a run's
  marker is written, locally and on the server for `--remote`, outside the
  store lock:
  - First, borrow: the tags of the 3 nearest memories in the same scope
    with cosine >= 0.74 (`CONSOLE_EDGE_MIN`), weighted by similarity,
    3 to 5 kept. 0.74 is the console's existing "clearly related" line:
    the noise floor in this space is about 0.617 and 0.80 is the
    near-duplicate band, so 0.74 sits between them.
  - Else: 3 to 5 TF-IDF words typical of the section within its repo
    (stopwords out, at least one letter, 3 to 30 characters, ties by word,
    so the result is deterministic). The heading path is not input: it
    repeats folder and file names, and path tags are not wanted.
  - Marked derived (`tags_derived` 1 = memories, 2 = words), shown in the
    console as derived. An author tag always wins and clears derived ones.
- Console: the top level is one graph of tag circles. A tag counts
  memories plus sections; its colour mixes the memory category colour
  with the section colour by the share of sections. The edge rule is
  unchanged: two tags are joined when at least 2 items carry both. A tag
  lists memories (newest first) then sections in one paged list, each
  labelled; a section opens its file (`/console/api/file`, now with the
  frontmatter as a header). `?src=all|memories|repo:<name>` filters what
  is counted, like the scope picker. Removed: the repo squares, the folder
  levels, `/console/api/repo` and `/console/api/repos` (the overview now
  carries the repo names for the filter). Added: `/console/api/stats`, the tiles of one server, so a team
  view can show the team's tiles.
- Finding: sections inherit their file's tags, so a file with N sections
  adds N to each of its tags and to every pair among them. One tagged
  file of 2 or more sections therefore meets the 2-item edge rule on its
  own and turns its tag set into a clique. Counting a file once per pair remains an alternative if
  the graph gets too dense.
- Section links: the maintenance worker, after the memory slice, walks
  sections in id order from its own cursor. Each section is compared with
  every memory and every other section of its scope; a pair at or above
  the link threshold (0.80) is stored in `repo_links`. Pieces of one long
  section are not linked to each other. Sections are never archived. The
  links are dropped by triggers when a section is deleted or re-embedded
  or a memory is deleted, and with everything else on a model reset. The
  console draws them like memory links.
- Use an unrolled dot product for normalized vectors to fit more section
  comparisons within each maintenance slice.
- Console fixes: with no `scopes` the console API uses every scope the key
  can read and the page says so (`scopes.defaulted`); MCP search keeps its
  default. Tiles and the store follow personal / team / both (two columns
  in "both"). Sign out, theme and the team server form moved into a
  settings menu; tile values wrap instead of running into the next tile.
- Operations: the Docker runtime has git (a team server can index its own
  checkout); the Dockerfile builds for x86_64 and aarch64. The server stops
  cleanly on SIGTERM as well as SIGINT, which matters as PID 1 in a
  container.
- Tests: storage (`frontmatter_alone_moves_search_and_section_tags_without_a_reembed`,
  `section_links_go_with_their_section_vector_or_memory`), repo_index
  (`frontmatter_fields_are_read_in_every_list_form`,
  `a_file_row_only_for_a_described_file`), repo_tags (2), maintenance
  (`sections_link_to_memories_and_sections_but_nothing_is_archived`),
  server (`http_console_tags_count_memories_and_sections_under_a_repo_filter`,
  the defaulted-scopes asserts), `tests/sigterm.rs`.

## Personal and team endpoints in the hook, push webhook

- Shape: a personal instance per person and a separate team server with
  its own database and embedder. The hook asks each endpoint directly;
  nothing proxies through the personal server.
- Hook: `MEM0RI4N_MODE` personal | both | team, one thread and one wall
  deadline per endpoint, 3 personal + 2 team slots with spill-over, a
  source label on every hit, no merged ranking (two embedders, and
  keyword scores are normalised per result set). The claim is released
  only when every endpoint asked failed or was late. `http.rs` passes the
  time left into every socket operation (`call_until`); before, one call
  could take 5 s per socket operation with no total limit.
- Team side is read-only: one `source: "all"` search; doc sections need
  `MIN_BEST` (0.74) and give one hit per file. Vague prompts ask the team
  nothing. In team mode the tools hook uses the team endpoint and never
  the personal default URL.
- Per-project switch: the nearest `.mem0ri4n.json` with `{"team": false}`
  turns team recall off. A file that does not parse also turns it off:
  the switch exists to keep prompt text on the machine, so a broken file
  must not send it.
- Deadlines: the contract's 300 ms personal and 800 ms team, raised to
  1500 ms both in 0.28.1: a server on a small board answers a search in
  about half a second, so 300 ms left every prompt without recall. On a
  desktop-class machine (release build, container, a CPU embedder for
  personal and a GPU embedder for team) the hook wall per prompt stayed
  under about 30 ms at p95 with a few thousand memories or doc sections;
  the hook alone (no endpoint) costs about 1 ms. The headroom is for a
  slow host or a team server across a network. A server that accepts and
  never answers ends the prompt at the deadline (about 1500 ms); a stopped
  one fails in under 1 ms.
- Team indexing trigger: `POST /hooks/push` (on only with
  `MEM0RI4N_WEBHOOK_SECRET`), GitHub HMAC or GitLab token, constant-time
  compare, default-branch pushes only, the pushed repo's entries only.
  Each run fetches and indexes the entry's remote ref in-process into the
  server's store. Single-flight with one queued run that later triggers
  join; 202 at once. The HMAC is written on the existing `sha2` crate
  rather than a new dependency.
- Tests: `endpoints::tests` (modes, notes, deadline overrides, project
  switch, slots, a late endpoint left out at its own deadline, failures
  and panics), `webhook::tests` (HMAC against Python's `hmac`, secret
  checks, push decisions, single-flight).

## One plugin folder for Claude Code and Codex

- Replaces the F3 layout (repo root as the Claude plugin) and the
  separate Codex copy in `plugins/codex/`. Why: two copies of the hooks,
  the memory skill and the connect skill had to be kept in step by hand,
  and a repo-root plugin
  copies the whole checkout (Codex also copies `.git/` and ignored files)
  into the harness cache.
- `plugin/` is the plugin; `.claude-plugin/marketplace.json` is the only
  marketplace and lists it as `"source": "./plugin"`. Codex reads that
  file too, so `.agents/plugins/marketplace.json` is gone.
- Both manifests sit in `plugin/` (`.claude-plugin/`, `.codex-plugin/`).
  One `hooks/hooks.json`: Codex sets `CLAUDE_PLUGIN_ROOT` for hooks. In a
  test, Codex fired a `Bash` matcher, never fired a separate `Read`
  matcher or `PostToolUseFailure`, and logged no error for them. So the
  plugin keeps `Bash` and `Read` as two matcher groups, the form tested
  in both harnesses.
- MCP servers need two files. Claude Code: inline in its `plugin.json`
  with `${CLAUDE_PLUGIN_ROOT}`. Codex does not expand that variable, so
  `codex-mcp.json` runs `bash scripts/run.sh ...` with `"cwd": "."`. It
  is not named `.mcp.json`, which Claude Code would also load.
- `scripts/run.sh` picks `--harness codex` when `PLUGIN_ROOT` is set
  (Codex hooks), else `claude`. Codex sets no plugin variable for MCP
  servers, so `codex-mcp.json` passes `--harness codex` to the bridge.
- One copy of each skill (`connect`, `memory`); the few harness-specific
  lines in `connect` are marked. `make skills-sync` is gone;
  `make version-sync` checks that both manifests and the OpenCode package
  carry the `Cargo.toml` version.

## Remote refs follow upstream force pushes after a fetch (0.29.0)

- Problem: an entry that indexes `origin/main` never rewound. After a force
  push upstream (an amend, a rebase, a reset) the stored commit is no longer
  an ancestor of the new tip, so every later run skipped as `behind` and
  every `--check` said `blocked`, until someone set
  `MEM0RI4N_INDEX_ALLOW_REWIND=1` by hand. The strict rule was there because
  the indexer did not fetch: a non-ancestor store could also mean that this
  clone was only behind another machine, and rewinding then writes older
  text over newer rows.
- Chosen: the indexer fetches the one branch the remote-tracking ref
  follows (`+refs/heads/<branch>:refs/remotes/<remote>/<branch>`, 60 s
  timeout, no prompt), in the run under the lease and before the verdict,
  and in `--check`. After a successful fetch this clone holds the upstream
  tip, so "behind" is ruled out and the tip is authoritative: a stored
  commit it does not contain was rewritten upstream, and the run follows
  (incremental between the two commits, or a full pass when the stored
  commit is not in this clone). The head read after the fetch is pinned
  for the run.
- Only the tracked branch decides. Another branch, a fork or a stale
  unpruned ref that still contains the old commit would otherwise keep a
  rewritten commit alive forever; asking "does any ref contain it" is the
  personal rule (`own_unpushed`), not this one.
- A failed or timed-out fetch keeps the old rule exactly (skip, never
  rewind) and puts the fetch error into the reason, so an offline clone
  stays as safe as before. A shallow clone cannot tell a rewrite from
  cut-off history, so it never rewinds either.
- The rewind reason (`upstream force push: ...`) differs from the personal
  one (`... unpushed commit ...`), so a report shows which rule moved the
  store. `HEAD`, local branches and the working tree are never fetched;
  personal entries keep `own_unpushed` unchanged, and
  `MEM0RI4N_INDEX_ALLOW_REWIND=1` stays the manual override.
- The fetch helper with the timeout is shared with the push webhook.
- Rejected: `git fetch --prune origin` (the webhook's form) in the indexer.
  It fetches every branch and prunes other remote refs, for a decision
  that needs one branch.

## Budgeted self-indexing: partial runs, load gate, visible lag (0.29.0)

- Problem: `MEM0RI4N_INDEX_SELF=small` refused a local run whose pre-pass
  count was over `MEM0RI4N_INDEX_SELF_MAX_TEXTS`. On a server that is the
  only writer, a refused slot never recovered without a client that can
  embed, and nothing reported it. A self run on a small shared host (a few
  CPU cores, about 6 to 10 s per text) must also never starve the other
  services there.
- Chosen: partial runs. The pre-pass counts pending texts per file (the
  same `plan_file` as the run), sorts files by that count, ascending, ties
  by path, and takes files while the total fits the budget; files with no
  pending text always run. The rest is deferred and the marker is not
  moved. This reuses two existing properties: rows whose key, input hash
  and model match are kept without a vector, and rows are written per file
  before the marker, which is the last write. So the next run diffs from
  the same old marker, counts the written files as zero, and the backlog
  shrinks run by run until a run fits and moves the marker as before. The
  same holds after a rewind or a full pass: the marker stays at the old
  commit, and the rewind or full pass is simply repeated.
- Progress is guaranteed: when the first file with pending texts is over
  the budget on its own, it is processed alone (logged with its count and
  the budget). An `index-repos` entry that starts with the batch budget
  spent (zero left) processes only free files, so one batch stays bounded;
  the entries ahead of it reach `current` and stop using the budget.
- A rename whose old path has no stored rows is skipped: a partial run
  keeps the marker, so the next run sees the same rename again, and
  re-applying it would drop the rows already at the new path. Without this
  a backlog with a moved file never converged.
- Load gate: `MEM0RI4N_INDEX_SELF_MAX_LOAD` compares the 1-minute load
  average before the lease. A skip writes no rows and no marker; only the
  progress record names it. Remote runs and the push webhook have no gate:
  the client is not the loaded host, and a webhook run is already the
  server's own decision.
- Visible lag: one `meta` key per slot, `repo_index:<scope>:<repo>:progress`
  (JSON), written after every local run (not under the lease, as a skip
  happens before it). The server writes a `current` record when a remote
  client sets the marker; client-side skips and errors of remote runs are
  not recorded, because that would need another API call for little gain.
  `--check` reads it through the existing state call and reports a partial
  slot as `catching-up`, counted as stale for exit codes.
- CPU limits are the container runtime's job: mem0ri4n cannot stop
  llama-server from using every core. The reference compose file pins the
  embedder with `cpuset`, matches its threads and lowers its CPU shares.
- Rejected: a time budget (seconds per run). Text counts are what the
  pre-pass already knows exactly; time per text varies with the host, so the
  count is set per host instead.
