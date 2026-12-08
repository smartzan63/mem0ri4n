---
description: How a team uses this knowledge repo with a mem0ri4n team server.
tags: [team-knowledge, mem0ri4n, setup]
type: guide
updated: 2026-12-07
---

# Team knowledge repo (template)

Copy this folder into a new git repository. It holds the team's shared
docs as markdown with OKF frontmatter. A mem0ri4n team server indexes it
from `main` after each push, and every team member's agent can search it.

## Layout

- `guides/`: how things work and how to do common tasks.
- `runbooks/`: step-by-step procedures for operations.
- `decisions/`: one page per decision, with its reason.
- `.github/CODEOWNERS`: who must review changes to which paths.
- `repos.example.json`: the team server's repo list entry for this repo.

Every page starts with frontmatter:

```yaml
---
description: One line that says what the page is for.
tags: [topic, facet]
type: guide
updated: 2026-12-07
status: active
---
```

`status: stale` hides a page from search and from the catalog.
`mem0ri4n okf-index --repo .` writes an `index.md` catalog into each
folder. Run it before you commit and commit the catalogs too.

## How changes get in

1. A person or an agent edits a page on a branch. Edit the page that covers
   the topic before you add a new one, and keep each change small.
2. A merge request. CODEOWNERS asks the owners of critical paths, such as
   `runbooks/`, for a review.
3. The merge to `main` fires the push webhook. The team server fetches and
   indexes `origin/main`. Branches are never indexed.

## Team server setup

The team server holds only team data: no personal memories, no personal
keys.

1. Clone this repo on the server host with a read-only deploy key.
2. Copy `repos.example.json` to the server, set `path` to the absolute
   path of that clone, and point `MEM0RI4N_WEBHOOK_CONFIG` at it. The
   entry's `name` must equal the repository name the git host sends in the
   push payload.
3. Set `MEM0RI4N_WEBHOOK_SECRET` to a long random string.
4. Add a push webhook in the git host that posts to
   `https://<team-server>/hooks/push`: on GitHub with content type JSON
   and the secret, on GitLab with the secret token.
5. Index once by hand: `curl -X POST -H "X-Gitlab-Token: $SECRET"
   https://<team-server>/hooks/push`.

The team server needs its own embedder with the same model file, label
and prefixes as described in the mem0ri4n embedding docs.

Give each member their own key for the team server. Print the digest with
`mem0ri4n hash-key '<key>'` and list one entry per member in
`MEM0RI4N_KEYS`, joined by `;`:

```text
MEM0RI4N_KEYS='<member-1-hash>:r=team;<member-2-hash>:r=team;<indexer-hash>:w=team'
```

A member key is read-only (`r=team`, no `w=`): the prompt recall and the
plugins' team bridge read `team`, and the server refuses every write from
it. Only the key that indexes or curates the team scope needs `w=team`.
Remove an entry to revoke a key.
Details: the mem0ri4n docs on indexing and on agent hooks and plugins.
