# Design: many repos, sharing into a team scope, plugin install

Status: historical design record. F1, F2 and F3 are built. This page keeps
the design and the review decisions as they were written before the first
release; some details (plugin options, binary releases, other harnesses)
changed later. For current behaviour read [hooks.md](hooks.md),
[configuration.md](configuration.md), [indexing.md](indexing.md) and
[install.md](install.md).

Three small features that keep mem0ri4n a single-user tool and make it
usable by a small team.

## Why no tenants

Tenant and project ids on each key row, with a bootstrap script and an
admin API, would add a second access model next to scopes, with its own
lifecycle and failure modes. Here the key map stays the only access model: a key has one write scope, some read
scopes, and (F2) at most one publish scope. No tenants, projects, user
accounts or admin API. Everything below also works for one user, one key.

## Facts the design builds on

- `MEM0RI4N_KEYS` maps a key digest to one write scope (`w=`) and read
  scopes (`r=`). Reads take an optional `scopes` argument; when it overlaps
  the grant, only the overlap is read (`Principal::select_reads`). Writes
  always go to the write scope (`src/auth.rs`).
- `repo_sections` is unique on `(scope, repo, path, section_key)`; lease and
  last-indexed marker are per `(scope, repo)`. One scope already holds many
  repos; only the CLI runs one repo per call.
- A memory write archives same-scope rows at or above
  `MEM0RI4N_DEDUP_THRESHOLD` (0.85), newest wins; the maintenance worker
  applies the same gate (`Store::archive_if_covered`) to old rows.

## F1: many repos per run (built)

### Config file

JSON (`serde_json` is already a dependency; paths with spaces need no
quoting rules). Default `$HOME/.config/mem0ri4n/repos.json`, overridden by
`--config <file>`. It lives on the machine that runs the indexer.

```json
{ "repos": [
  { "scope": "team", "name": "handbook", "path": "/src/handbook",
    "ref": "origin/main", "exclude": ["INDEX.md", "archive/**"] },
  { "scope": "me", "name": "notes", "path": "/src/notes",
    "key_env": "MEM0RI4N_INDEX_KEY_ME" } ] }
```

- `scope`, `name`, `path`: required. `scope` must be a valid scope; `name`
  follows the remote API's repo name rule (letters, digits, `.`, `_`, `-`)
  in every mode, so an entry never breaks when `--remote` is added; unique
  per scope. `path` must be absolute (no `~`).
- `ref` (remote only, default `origin/main`), `exclude` (`--exclude` globs).
- `key_env` (remote only): a shell identifier naming the env var with the
  key whose `w=` is this scope, default `MEM0RI4N_INDEX_KEY`. Keys never sit
  in the file.
- Unknown fields and an empty list are errors. Syntax errors name the file,
  line and column; entry errors name the file, the entry number and name.

### Command

`mem0ri4n index-repos [--config <file>] [--remote <url>]
[--only <name>|<scope>/<name>]... [--allow-slow] [--print-key-envs]`

- Runs the entries in file order through the existing `index_with`, each
  with its own lease. `index-repo` is unchanged. `OPENAI_BASE_URL` may be a
  URL list, as for `index-repo`; it is probed once per batch.
- `--only` picks entries; a bare name that exists in two scopes is an
  error. `--print-key-envs` prints the key variable names the remote run
  needs, one per line, and exits before any provider or db is touched.
- One failing repo does not stop the others. Each entry reports `scope`,
  `name`, `status` and `error`, plus the single-run report. Status is
  `ok`, `lease-held`, `behind` (the store is ahead of this clone),
  `refused` (self-indexing policy) or `failed`.
- stdout carries only the JSON (`{"repos": [...], "ok": n, "skipped": n,
  "failed": n}`); logs go to stderr for this command only. Exit 0 when no
  entry failed, 3 when some failed and some did not, 1 when all failed or
  the config is bad.
- Budget (`MEM0RI4N_INDEX_SELF=small`, local mode only): one budget of
  `MEM0RI4N_INDEX_SELF_MAX_TEXTS` for the whole batch. Each entry may embed
  what is left and defers the rest (`partial`, marker kept); an entry that
  starts with nothing left processes only free files. `--allow-slow` and
  remote runs have no limit.
- No pruning: a removed repo keeps its rows. A config may cover only part
  of a shared scope, so absence is no authority to delete.

### Cache invalidation

The vector cache reloads when the repo generation moves, and only the
end-of-run marker moved it, so a run that failed half way left committed
rows vector search missed. Now `repo_write_file` and `repo_rename_file`
bump it in their own transaction when they change rows. Cost: the first
search after a write reloads the vector set, so at most one reload per
search that happens during a run.

### index-client.sh

- New `INDEX_REPOS_CONFIG`. Set: the script asks `index-repos
  --print-key-envs` first (a bad config fails before the embedder starts),
  requires those variables, starts the embedder once and runs
  `index-repos --remote "$INDEX_SERVER_URL" --config <file>`. `INDEX_REPO`,
  `INDEX_SCOPE`, `INDEX_NAME`, `INDEX_REF` and `INDEX_EXCLUDES` are then
  not required. Unset: unchanged single-repo behaviour.
- The env file is sourced without export, so the script passes exactly the
  listed key variables to the index process.
- Last line keeps its shape. Batch reasons: `ok`, `skipped` (no entry ran:
  each was `lease-held` or `behind`), `partial` (exit 3), `index-failed`.

### Search and pointers

- Server: repo hits gain a `scope` field (additive).
- Recall identity is `(scope, repo, path)`. A hit is local when its repo
  equals `MEM0RI4N_TOOLS_REPO` (`name` or `scope/name`; default: the base
  name of `MEM0RI4N_ROOT`, else of the session cwd). A hit without `repo`
  counts as local (older server).
- Local hits render `path:line`, others `scope/repo:path:line`. A state
  entry without `repo` is local, so old state files load unchanged. A Read
  credits only local pointers: a Read of `docs/a.md` never marks a pointer
  to `team/handbook:docs/a.md` as a hit, and never hides it.
- `MEM0RI4N_TOOLS_SCOPES` (comma list) is passed as `scopes` on the pointer
  search only, not on prompt recall. Listing only `team` reads only `team`:
  list the write scope too (`me,team`) to keep personal repo pointers.
- `recall_tools.py` and the Rust legacy mode change too (shared state).
- A pointer may name a repo the agent has not cloned; mapping repo names
  to local clones is out of scope.

### Tests

- Config: valid; syntax error with line; missing, unknown field; duplicate
  name; bad scope, name, `key_env`; relative path. `--only` ambiguity.
- Batch: one failing repo leaves the others indexed; a held lease is
  `lease-held`; `small` refuses a later entry on the shared budget.
- Cache: rows written without a marker reach vector search.
- Server: one scope, two repos, `source: all` returns both with `scope`.
- Recall (Rust and Python): same path in two repos gives two pointers with
  the right rendering; a local Read does not credit a remote pointer; old
  path-only state loads.
- index-client.sh: no shell test harness exists; `bash -n` and a manual run
  of the config stage (bad list, missing key variable) stand in.

Out of scope: non-markdown sources, auto-discovery, a registry, pruning.

## F2: publish one memory into a team scope (built)

### Key map

New optional field `s=<scope>`, at most once: `<hash>:w=me:r=me,team:s=team`.

- `s=` must differ from `w=`. It is publish-only: it grants no reads. A key
  that should also read the team scope lists it in `r=`.
- Old maps parse unchanged. A map with `s=` stops an older server at
  startup ("unknown field"), so deploy the server before editing key maps.

### Tool surface

New `memory` operation `share` with `id`; `tool_definitions` and the
operation error list change with it. No target argument: a key has one
publish scope, and a caller-supplied target is rejected.

- The source must be a live memory in the key's write scope, checked inside
  the copy transaction; anything else answers "memory not found".
- No grant: tool error "this key has no share scope".

### Snapshot

A share inserts an independent copy: content, category, tags and the
embedding (a legacy source without one is embedded first). Content and tags
are disclosed on purpose; dropping metadata is not a privacy guarantee.
Provenance `(source scope, source id, shared_at)` is server-owned, kept out
of the editable metadata, with a unique `(destination scope, source id)`
enforced in the copy transaction.

- Retry or re-share of the same source: nothing is written; the answer
  names the existing copy in a receipt, never its content. Team edits are
  never overwritten. Updating the
  copy is a team-key edit.
- A copy that was archived blocks a new share of that source; one that was
  hard-deleted allows it.
- No fuzzy duplicate check and no link writes in v1: a cosine cutoff can
  drop a genuinely new fact, and exact-source idempotency covers retries.

### Dedup and archive

A share must not archive team rows, directly or later. The write path skips
the archive band for a share, and `Store::archive_if_covered`, the gate
both the write path and the maintenance worker use, refuses a shared
snapshot as the winner and as the loser. A later team write near a shared
copy leaves both live with an open link; only a team key's explicit edit,
archive or delete changes the copy.

Tests: `s=` parse cases and no read grant; refusals (no grant, other
scope, archived id, target argument); snapshot rules above; with
maintenance on and write-time dedup off, a share never archives a team row.

Out of scope: unshare from the personal key, several publish scopes, an
approval workflow (an inbox scope reviewed by a `w=team` key covers it),
per-person identity on the copy.

## F3: Claude Code plugin (built)

Format from the official plugin manifest and marketplace references
(component paths stay inside the plugin root; `${user_config.KEY}` works
in MCP `url` and `headers`; hooks get `CLAUDE_PLUGIN_OPTION_<KEY>`).
Sources, read for this build:

- https://code.claude.com/docs/en/plugins-reference (plugin manifest:
  fields, `userConfig`, `CLAUDE_PLUGIN_ROOT`, `CLAUDE_PLUGIN_DATA`,
  `hooks/hooks.json` default, `claude plugin validate`)
- https://code.claude.com/docs/en/plugins/marketplace-reference.md
  (marketplace fields, relative `./` source, version precedence)
- https://code.claude.com/docs/en/hooks (`PostToolUseFailure`, matchers,
  shell and exec form)

`claude plugin validate --strict` passes on the repo root (marketplace)
and on `plugin/`.

### Layout

One plugin folder, `plugin/`, serves Claude Code and Codex. The one
marketplace file lists it (`"source": "./plugin"`); Codex reads
`.claude-plugin/marketplace.json` too. An installed plugin cannot reach
files outside its folder, so everything it runs lives under `plugin/`.

```text
.claude-plugin/marketplace.json   name, owner.name, one entry, source "./plugin"
plugin/.claude-plugin/plugin.json name, version, description, author.name,
                                  license, userConfig, mcpServers inline
plugin/.codex-plugin/plugin.json  same metadata; skills, hooks, mcpServers paths
plugin/codex-mcp.json             Codex MCP servers
plugin/hooks/hooks.json           SessionStart, UserPromptSubmit, PostToolUse, PostToolUseFailure
plugin/scripts/run.sh             launcher for both harnesses
plugin/skills/{connect,memory}    one copy of each skill
hooks/claude-code/test_plugin_run.py  launcher and manifest checks
```

`version` is set in the two plugin manifests only (precedence over the
entry) and follows `Cargo.toml`; `make version-sync` checks it. The
Claude manifest does not name `hooks/hooks.json`, which loads by default.

`mcpServers` sits inline in the Claude `plugin.json`: a `.mcp.json` in
the plugin folder would load in Claude Code too, and Codex does not
expand `${CLAUDE_PLUGIN_ROOT}`. Codex reads `codex-mcp.json`, which runs
`bash scripts/run.sh bridge <side> --harness codex` with `"cwd": "."`
(the plugin folder). The URL is the full `/mcp` endpoint; the key goes
in `x-api-key`.

userConfig, each with `type`, `title` and `description`: `server_url`
(string, required), `api_key` (string, required, sensitive),
`tools_scopes` (string, title "Repo recall scopes", default empty).

### Hooks and the binary

Hooks run the launcher with the same events and matchers as the README
wiring plus `PostToolUseFailure` on `Bash`. The launcher reads
`CLAUDE_PLUGIN_OPTION_SERVER_URL`, `_API_KEY` and `_TOOLS_SCOPES`. URL and
key resolve as a pair: both from `MEM0RI4N_URL` and `MEM0RI4N_KEY` when
both are set, else both from the options, so a lone override never sends
the configured key to another endpoint. It runs `mem0ri4n-recall` from
`PATH`, then from `$CLAUDE_PLUGIN_DATA/bin`, or exits 0 and logs once
that none was found. Hook commands are
`bash "${CLAUDE_PLUGIN_ROOT}/scripts/run.sh" <sub>`, so no exec bit is
needed. Codex sets `CLAUDE_PLUGIN_ROOT` for hooks too, and also
`PLUGIN_ROOT`, which the launcher reads to pass `--harness codex`.

One curated recall hook only (`mem0ri4n-recall prompt`); the combined
`capture-prompt.sh` is not wired, because it claims the same session as
`prompt` and two capture hooks could write twice. `remember:` capture
needs a capture-only entry point first.

The repo ships no binary. The README must give a working install command
for an F1-capable `mem0ri4n-recall`; prebuilt binaries wait for releases.

Install: `claude plugin install mem0ri4n --marketplace smartzan63/mem0ri4n`
(adds the marketplace and installs in one step), fill in the options,
install `mem0ri4n-recall`; remove hand-wired hooks first, or every hook
runs twice. Tests: `claude plugin validate --strict` on both manifests;
`test_plugin_run.py` for launcher pairing, option mapping, data-folder
lookup, exit 0 without a binary, and hook paths. Not yet done: one clean
install exercising MCP auth and every hook.

Out of scope: binaries in git, other harnesses, an index-client plugin,
binary auto-update. A plugin-data binary location was out of scope in the
draft and is now in: it survives plugin updates and needs no `PATH` change.

Order of work: F1, F3 (packaging), F2 (the only server write-path change).

## Review decisions

Taken from the independent review and checked in the code:

- F1: the draft counted all entries before any write; without holding every
  lease that sum is stale, so the budget is a shared remainder. One
  `skipped` mode covered both a held lease and a clone that is behind; the
  report now says which (`skip_kind`). Only the end marker moved the cache
  generation. Only `index-repo` took an `OPENAI_BASE_URL` list. The wrapper
  always required single-repo variables, and logs shared stdout with the
  report. Hits lacked `scope`, and novelty was path-only. Pruning is cut:
  no endpoint lists repos per scope.
- F2: `archive_superseded` changes archive state and metadata without
  `updated_at`, so "edited since shared" is undetectable from the
  timestamp; refresh-on-reshare is cut. `archive_if_covered` serves both
  the write path and the maintenance worker, so the winner check goes there.
- F3: `prompt` and `capture-prompt.sh` claim the same per-session directory.

- F3 manifest fields strict validation needs (`description`,
  `author.name`, `owner.name`, option `type`/`title`/`description`):
  checked against the official references and `claude plugin validate
  --strict`.

Taken from the review, not re-checked here: that `Store::get` can return
archived rows.

Changed differently than the review suggested:

- Repo names use the stricter remote rule in every mode for config entries
  (the review said "preserve rules by mode"). An entry must not become
  invalid when `--remote` is added; `index-repo` keeps its old rule.
- The scopes setting is named `MEM0RI4N_TOOLS_SCOPES`, not
  `MEM0RI4N_RECALL_SCOPES`, because it reaches the pointer search only.
  The local repo setting is `MEM0RI4N_TOOLS_REPO` for the same reason.
