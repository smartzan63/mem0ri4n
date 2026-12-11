# MCP tools

The server speaks MCP (JSON-RPC over HTTP) at `POST /mcp`. Every request
needs the header `x-api-key: <key>`. The key decides the scope a request
writes and the scopes it may read (see [API keys](configuration.md#api-keys)).
The full input schemas come from `tools/list`.

## `memory`

`operation` is one of `create`, `get`, `list`, `update`, `delete`, `share`.

- `create`: needs `content` and `category` (`insights`, `projects`,
  `decisions`, `workflows`, `preferences`). Optional `tags` (2 to 5) and
  `metadata`. A write always stores. Older memories of the same scope at or
  above `MEM0RI4N_DEDUP_THRESHOLD` are archived with `superseded_by` set to
  the new id, and the answer lists them in `superseded`. Two exceptions
  stay live and are listed in `linked`: an older memory that holds a
  concrete detail the new one lacks (an error text, a command, a number, a
  path), and any pair where either row is a share copy. Close neighbours
  below the threshold are listed in `linked` too.
- `get`, `update`, `delete`: need `id`. `update` embeds again when the
  content changes. `update` with `archived: true` archives a memory,
  `archived: false` restores it.
- `list`: newest first, optional `category`, `tags` (first tag only),
  `limit` (default 20), `offset` and `include_archived`.
- `share`: needs `id`. Copies a live memory of the key's write scope into
  the key's share scope (`s=`) and returns a receipt. See
  [Share into a team scope](configuration.md#share-into-a-team-scope).

Writes always go to the key's write scope; a read-only key gets a tool
error for `create`, `update`, `delete` and `share`. `get` and `list` read
other granted scopes when `scopes` names them.

Each memory has `created_at` and `updated_at` (RFC 3339, UTC).

## `search`

Hybrid ranking: 0.7 semantic (embedding cosine) plus 0.3 keyword (SQLite
FTS5).

- `query` (required).
- `source`: `memory` (default), `repo` (sections of indexed repos), or
  `all` (both, by score, each hit with a `type`). A repo hit is a pointer:
  `repo`, `path`, `start_line`, `end_line`, `heading_path`, `snippet`.
- `category`, `tags` (all must match), `min_similarity`: memories only.
  Any `min_similarity` above 0 also drops keyword-only hits.
- `limit` (default 10), `scopes`.

## `catalog`

Lists indexed files with their frontmatter (`description`, `tags`, `type`,
`updated`), ordered by repo and path. Files with `status: stale` are left
out.

```json
{"name": "catalog", "arguments": {"repo": "docs", "path_prefix": "guides/",
 "tag": "setup", "type": "guide", "limit": 50, "offset": 0}}
```

Every argument is optional. `tag` matches frontmatter tags only, ignoring
case. `limit` is 1 to 200 (default 50). The answer has `files`, `count`,
`total` and, while more remain, `next_offset`.

## `stats`

Total memories, the count per category and the database size, for the
key's own scope or the granted `scopes`. `index_slots` (left out when
empty) has the last recorded index run per `scope/repo`: `outcome`
(`current`, `partial`, `skipped`, `refused`, `error`), `reason`, `marker`,
`target`, `done`, `pending`, `by` and `time_ms`.

## Other HTTP routes

- `GET /health`: without a key, only `{"status":"ok"}`. With a valid
  `x-api-key` also the instance id and the embedder status;
  `?probe=1` (key required, 401 without) runs one live embed first.
- `GET /`: redirects to `/console`.
- `/console`, `POST /console/login`, `GET /console/logout`,
  `GET /console/data` and `GET /console/api/*`: the web console and its
  data routes. See [Console](console.md).
- `/repo-index/*`: the upload API of `index-repo --remote`.
- `POST /hooks/push`: the push webhook, see
  [Indexing](indexing.md#push-webhook-on-a-team-server).
