# Indexing knowledge repos

Reference for `index-repo`, `index-repos`, the repo list, the triggers that keep the index current, OKF frontmatter and `okf-index`, and the push webhook of a team server.

## Index one repo

```sh
mem0ri4n index-repo --repo ~/notes --scope me [--name notes] [--exclude 'drafts/**']
```

Run it with the server's `MEM0RI4N_DB_PATH` and embedding settings. It is
safe while the server runs. `--name` defaults to the folder name.

- `index-repo` cuts a git repo's markdown at headings and stores each
  section, so a search returns `path:line` pointers into your docs.
- Incremental: only changed sections are embedded again; renames and
  deletes follow git.
- `--remote <server-url>`: a client machine that can embed indexes and
  uploads rows to the server's `/repo-index/` API, with a per-repo lease
  so two clients never write at once. It reads the repo at `--ref
  <git-ref>` (default `origin/main`); `--ref` applies only with `--remote`.
- `index-repos`: many repos, in one or more scopes, from one JSON list.
- Only files git tracks are read, so an ignored file (an `.env`, for
  example) is never indexed. A file committed before it was ignored is
  still tracked, and still indexed.
- YAML frontmatter is read: `description`, `tags` (block or flow list),
  `type`, `updated`, `status`. Every section of a file carries the file's
  tags; a file with `status: stale` is left out of search and the console.
- A file without tags gets derived ones, marked as derived: the tags of
  the most similar memories in its scope (cosine >= 0.74), else 3 to 5
  words typical of the section within its repo. Never path or folder names.
- A typical word must be one the repo's prose writes in lowercase more
  often than capitalized in mid-sentence. This keeps people's names out of
  the shared tag list without a name list. Lowercase in code, paths, link
  targets and addresses does not count, and neither does a capital that
  opens a sentence, a line or a table cell; headings are not read. Product
  names and acronyms written only capitalized (API) are not word tags
  either. A name that is also a common word ("rose") can still be one.

## Many repos

`index-repos` indexes every repo in a JSON list, one after the other, each
with its own lease. Default list: `~/.config/mem0ri4n/repos.json`, or
`--config <file>`.

```json
{ "repos": [
  { "scope": "team", "name": "handbook", "path": "/src/handbook",
    "exclude": ["INDEX.md", "archive/**"] },
  { "scope": "me", "name": "notes", "path": "/src/notes",
    "key_env": "MEM0RI4N_INDEX_KEY_ME" } ] }
```

- `scope`, `name` and an absolute `path` are required; `name` is unique per
  scope and becomes the `repo` of each search hit. Unknown fields are
  errors, and errors name the file and the entry.
- `kind` (`personal` or `team`, default `team`) and `writer` (team entries
  only): see [Keeping the index current](#keeping-the-index-current).
- `ref` (default `HEAD` for personal, `origin/main` for team) and `key_env`
  (the env variable with the key for that scope, default
  `MEM0RI4N_INDEX_KEY`) apply with `--remote`.
- `--only <name>` or `--only <scope>/<name>` picks entries; `--remote`,
  `--allow-slow` work as for `index-repo`.
- One failing repo does not stop the others. stdout is one JSON report with
  a `status` per repo (`ok`, `partial`, `lease-held`, `load`, `behind`,
  `refused`, `failed`, `not-default-branch`, `team-skipped`); exit 0 when
  none failed, 3 when some failed, 1 when all failed.
- `MEM0RI4N_INDEX_SELF=small` is one budget for the whole run (see
  [Self-indexing on a small shared host](#self-indexing-on-a-small-shared-host)).
- A repo removed from the list keeps its rows; nothing is pruned.

The index client (`index-client.sh` in the kit dir
`~/.local/share/mem0ri4n/embedder/`, or `deploy/embedder/` in a clone) runs the list with one embedder start
when `INDEX_REPOS_CONFIG` is set.

## Keeping the index current

Each repo list entry has a `kind` that decides which commit is indexed and
which triggers may write it:

- `"kind": "personal"`: one person's live notes. A `--remote` run reads
  `HEAD` (a local run the working tree), so a note is searchable as soon as
  it is committed. It runs only while `HEAD` is on the repo's default branch
  (the branch `origin/HEAD` names, else `main` or `master`, else the current
  branch of a repo with no remote); on another branch or a detached `HEAD`
  it reports `not-default-branch` and does nothing. It may rewind over this
  clone's own rewritten unpushed commits (see below). One machine writes a
  personal slot; a second machine gets its own scope or name.
- `"kind": "team"` (the default): published text. A `--remote` run reads
  `origin/main`, so only pushed work reaches the shared scope. It follows
  upstream: after a successful fetch it rewinds over a force push (see
  below), and otherwise never. One machine writes it, the one holding the
  team write key; mark its entry `"writer": true`.

An explicit `ref` wins over the kind's default.

Triggers, all cheap when nothing changed (an entry on a remote-tracking ref
costs one fetch of its branch, at most 60 seconds). Each tells `index-repos` what
started it, with `--trigger commit|session|idle|manual` or the env variable
`MEM0RI4N_INDEX_TRIGGER` (the hook and session start set it, so configured
commands need no change). On `commit`, `session` and `idle`, team entries
report `team-skipped` unless they are marked `writer`; `manual`, the
default, runs every entry.

- A git hook after each commit, amend, pull or rebase:
  `hooks/git/mem0ri4n-index`. Copy it into the repo's hooks folder as
  `post-commit`, `post-merge` and `post-rewrite`, then name the command it
  runs, once per clone:

  ```sh
  git config mem0ri4n.indexCommand 'mem0ri4n index-repos --only notes'
  ```

  On a client that embeds and uploads, the command is the index client
  instead: `~/.local/share/mem0ri4n/embedder/index-client.sh` as
  `install.sh` puts it (under `$XDG_DATA_HOME` when that is set), or
  `deploy/embedder/index-client.sh` in a clone. The hook clears git's
  repo-local variables, starts the command in its own session with no
  stdin and returns at once, so a commit never waits on embedding. Without
  the setting it does nothing. Log: `~/.local/state/mem0ri4n/git-hook.log`:
  one line per run (hook, repo, head, outcome; the command string itself
  is never logged), followed by the command's own stdout and stderr (for
  `index-repos`, its JSON report). Cut to its last 500 lines when it grows
  past about 256 KB.
- Session start: with `MEM0RI4N_INDEX_COMMAND` set (usually
  the full path of `index-client.sh`, as above), `mem0ri4n-recall session-start` starts it detached,
  at most once per 10 minutes, and returns at once (measured: about 0.6 ms
  added). This covers changes pushed from other machines to `origin/*`
  entries and anything the hook missed. A `HEAD` entry sees other
  machines' pushes only after a pull. Unset: nothing runs.
- Optional, where an agent multiplexer reports idle agents: call `index-client.sh --trigger idle` from its idle hook. Not
  required; sandboxed agents have no such hook.
- A schedule as the backstop where nobody runs sessions (an always-on
  server), for example every 15 minutes from cron:
  `*/15 * * * * mem0ri4n index-repos`. `git push` fires no hook, so an
  `origin/*` entry also needs a run after a push (a schedule, a step in
  your push routine, or on a team server the push webhook below).

`index-repos --check` reads the state of each entry without a lease or an
embedder (it does fetch a remote-tracking ref first, as the run does; see
below) and reports `current`, `stale`, `catching-up` (stale, and the last
run was partial; the reason has `done/pending` texts), `blocked` (with a reason: the
store holds a commit this clone lacks or cannot move from, or embeds with
another model), `failed` (server unreachable, missing key), or the
`not-default-branch` / `team-skipped` gates. It also compares a config
fingerprint (excludes, model, document prefix, kind) stored with the commit
marker, so a changed exclude is `stale` and the next run is a full pass. Exit
codes: 4 nothing to do, 0 something is stale, 5 something is blocked or
failed and nothing is stale (`catching-up` counts as stale). `index-client.sh` skips the embedder start on 4
(`current`) and 5 (`blocked`), runs only the stale and catching-up entries on 0, and runs
everything on any other exit (an older binary). It also runs one at a time:
a trigger that finds a run going is queued and the running one goes again
once (at most 3 runs in a row).

Every `index-repos` run writes what it saw to
`~/.local/state/mem0ri4n/index-status.json` (`MEM0RI4N_INDEX_STATUS_FILE`
moves it, `off` turns it off). When an entry has been `blocked`, `behind`
or `failed` for more than 24 hours, `mem0ri4n-recall session-start` adds one
line about it to the agent's context, read from that file with no network
call.

When an entry's ref resolves to a remote-tracking ref
(`refs/remotes/<remote>/<branch>`, such as `origin/main`), the run and
`--check` first fetch exactly that branch: `git fetch <remote>
+refs/heads/<branch>:refs/remotes/<remote>/<branch>`, with a 60 second
timeout, no terminal prompt and stdin closed. The run fetches after it
takes the lease and before it judges the stored commit, and it keeps the
head it read after the fetch for the whole run. `HEAD`, local branches,
commit ids and the working tree are never fetched. The report has a
`fetch` object (`result` `ok`, `failed` or `skipped`, `detail` with git's
error or why it was skipped, `upstream`, `fetch_ms`, `head_before`,
`head_after`) and a `verdict` with the reason the run went on, rewound or
skipped.

A run never moves the store back to an older commit, with two exceptions:

- After a successful fetch, the fetched tip decides. A stored commit that
  is not an ancestor of it was force-pushed away upstream (an amend, a
  rebase, a reset), so the run follows: an incremental diff between the
  two commits when this clone has the stored one, a full pass otherwise
  (unchanged rows are kept by hash, so it embeds only what changed). Other
  branches, forks and stale refs that still contain the old commit do not
  count. The report sets `rewound` to a reason that starts with
  `upstream force push` and names the old and the new commit. In a shallow
  clone the run cannot tell a force push from cut-off history, so it skips
  and says so.
- A personal entry's commit that only this clone had (no remote branch
  contains it) and that an amend or a rebase rewrote. Then the run indexes
  the new commit and reports `rewound` with an `unpushed` reason.

When the fetch fails or times out, a remote-tracking ref never rewinds: the
run skips as `behind` (`--check`: `blocked`) whenever the stored commit is
missing here or is not an ancestor, and the reason carries the fetch error.
A team entry on `HEAD` or a local branch never rewinds.
`MEM0RI4N_INDEX_ALLOW_REWIND=1` forces a rewind in every case.

### Self-indexing on a small shared host

A server that indexes its own checkouts (no client with a GPU) embeds on
its own CPU. Three settings keep that from starving other services there:

- `MEM0RI4N_INDEX_SELF=small` with `MEM0RI4N_INDEX_SELF_MAX_TEXTS`: the
  most texts one local run embeds. A larger backlog is never refused. The
  run takes the files with the fewest pending texts first while the total
  fits, writes them, and stops with mode `partial`: `embedded`,
  `pending_after`, `files_processed`, `files_deferred`, the kept marker in
  `base` and the target in `head`. The marker does not move, so the next
  run starts from the same commit and finds the written files unchanged;
  the run that fits moves the marker. A file that is over the budget on its
  own is processed alone, so every run makes progress. Pick the budget from
  the time per text on that host and the schedule interval, for example 60
  texts at about 8 s each fits a 15 minute schedule with room to spare.
  `off` still refuses every local run, `all` and `--allow-slow` have no
  budget, and `--remote` runs are not limited.
- `MEM0RI4N_INDEX_SELF_MAX_LOAD`: the run skips (status `load`, exit 0,
  nothing written) while the 1-minute load average is above it.
- The embedder's CPU limits come from the container runtime, see
  [Embedder CPU limits](configuration.md#embedder-cpu-limits-container) and
  `deploy/server/compose.example.yml`.

Each run records its outcome for the slot (`current`, `partial`,
`skipped`, `refused`, `error`, with marker, target and pending texts).
`index-repos --check` shows it as `catching-up`, and the MCP `stats` tool
lists it under `index_slots`. A remote run is recorded by the server when
it sets the marker; a remote run's own skips and errors are not recorded.

## Browse by catalog (OKF)

Each indexed file can describe itself in YAML frontmatter, in the style of
the Open Knowledge Format: `description`, `tags`, `type`, `updated`,
`status`. Two tools use it so an agent can read a short catalog first and
open only the file it needs.

The `catalog` MCP tool lists indexed files with their frontmatter, sorted
by repo and path. Empty fields are left out. Files with `status: stale`
are not listed.

```json
{"name": "catalog", "arguments": {"repo": "docs", "path_prefix": "guides/",
 "tag": "setup", "type": "guide", "limit": 50, "offset": 0}}
```

Every argument is optional. `tag` matches frontmatter tags only, ignoring
case. `limit` is 1 to 200 (default 50). The reply has `files`, `count`,
`total` and, while more remain, `next_offset`. `scopes` works as in
`search`.

`okf-index` writes an `index.md` catalog into every folder of a repo that
holds tracked markdown. Each catalog is a table of file, description,
tags and updated, plus links to the subfolders' catalogs. It reads the
working tree and needs no server:

```sh
mem0ri4n okf-index --repo ./my-docs --exclude 'drafts/**'
```

- The same inputs give the same output, so a re-run rewrites nothing
  until a file is added, moved or removed, or its frontmatter changes. A
  file without a `description` is described by its first prose line, so
  editing that line changes the catalog too. Commit the catalogs like any
  other file.
- It overwrites only files that start with its `GENERATED` marker. A
  hand-written `index.md` stays, and the JSON report lists it.
- Dot folders and untracked files are left out. Outside a git checkout,
  it lists every `.md` file on disk; inside one, a git error stops the run.
- It reads and writes only inside the repo: symlinked files and folders
  are skipped and listed in the report. A file it cannot read stops the
  run before any catalog is written; leave such a file out with
  `--exclude`.
- `index-repo` does not index generated catalogs.

`okf-check` checks typed relations between glossary terms and their
evidence, also without a server: [glossary.md](glossary.md).

At session start, `mem0ri4n-recall session-start` adds the top-level
`index.md` of the git repo the session works in to the agent's context
(`INDEX.md` when there is no `index.md`; generated or hand-written). It
reads the file from disk, with no server call and no key, so it works the
same in personal, team and both modes. At most 9,000 bytes are added, cut
at a line end, with a note naming the full file, because Claude Code
shows hook context over about 10,000 characters only as a short preview
with a file reference. A symlinked index file is
skipped. `MEM0RI4N_SESSION_INDEX=off` turns it off. In OpenCode the
plugin adds it with the first message of a session (v1), or to the system
prompt of every turn (v2).

## Push webhook on a team server

A team server can index its own checkouts when a team repo's default
branch gets a push. Set `MEM0RI4N_WEBHOOK_SECRET` (a long random string)
and point `MEM0RI4N_WEBHOOK_CONFIG` at the same JSON list `index-repos`
reads (default `~/.config/mem0ri4n/repos.json`); each entry's `path` is a
clone on the server host with a read-only deploy key for `git fetch`. Then
add a webhook in GitHub (content type JSON, the secret, push events) or
GitLab (secret token, push events) that posts to
`https://<team-server>/hooks/push`.

- Auth: GitHub's `X-Hub-Signature-256` (HMAC of the body) or GitLab's
  `X-Gitlab-Token`. Anything else gets 401. Unset secret: the route is 404.
- A push to the payload's default branch runs the config entries whose
  `name` equals the repo name; other branches, other events and GitHub's
  `ping` answer 200 and run nothing.
- Each run fetches `origin` and indexes the entry's ref (a team entry:
  `origin/main`), never the working tree.
- One run at a time. A push during a run queues one more run; further
  pushes join it. The answer is 202 at once.
- By hand ("index now"): `curl -X POST -H "X-Gitlab-Token: $SECRET"
  https://<team-server>/hooks/push` indexes every entry. A `GET` with the
  same header shows whether a run is going and the last report.

