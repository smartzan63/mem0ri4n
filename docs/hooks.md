# Agent hooks and plugins

Reference for the hook client `mem0ri4n-recall`, hand-wired hooks, and the plugins for Claude Code, Codex and OpenCode.

## Hook client

`mem0ri4n-recall` takes the hook JSON on stdin. Subcommands:

- `prompt`: on the first prompt of a session, adds the most relevant past
  memories to the agent's context.
- `tools`: after a prompt or a Bash/Read call, adds at most two pointers
  into indexed docs that match what the agent is doing.
- `session-start`: re-arms recall after a resume or compaction and adds
  the top-level `index.md` (or `INDEX.md`) of the session's git repo to the
  context (see docs/indexing.md).

About 15 ms per call. A client stays away from a server whose instance id
differs from the one it was pinned to. `hooks/claude-code/capture-prompt.sh` stores a prompt directly when it starts
with `remember:` (the text after the prefix; rule in `capture_rule.py`).

Wire them in Claude Code's `settings.json`. Put `mem0ri4n-recall` on `PATH` and set `MEM0RI4N_URL`
and `MEM0RI4N_KEY` in the environment the harness starts with (the prompt
recall asks no personal server without `MEM0RI4N_URL`; the tools hook
still defaults to `http://127.0.0.1:3000/mcp`):

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "mem0ri4n-recall session-start" }] }],
    "UserPromptSubmit": [{ "hooks": [
      { "type": "command", "command": "mem0ri4n-recall prompt" },
      { "type": "command", "command": "mem0ri4n-recall tools" }
    ] }],
    "PostToolUse": [{ "matcher": "Bash|Read", "hooks": [{ "type": "command", "command": "mem0ri4n-recall tools" }] }],
    "PostToolUseFailure": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "mem0ri4n-recall tools" }] }]
  }
}
```

Every hook fails silently: with the server down, a hook prints nothing and
exits 0, so it never breaks a session. Optional settings
(`MEM0RI4N_STATE_DIR`, `MEM0RI4N_ROOT`, `MEM0RI4N_RECALL_DISABLE`,
`MEM0RI4N_TOOLS_EXCLUDE` to hide doc folders such as `archive,drafts` from
the pointers, ...) are
read in `src/bin/mem0ri4n-recall/main.rs`.

Pointers from several repos: a pointer into the repo the session works in
shows as `path:line`, one into any other repo as `scope/repo:path:line`.
The local repo is `MEM0RI4N_TOOLS_REPO` (`name` or `scope/name`), default
the directory name of `MEM0RI4N_ROOT` or the session's cwd; set it when the
repo was indexed under another name. `MEM0RI4N_TOOLS_SCOPES` (comma list,
e.g. `me,team`) picks the scopes the pointer search reads, within the key's
grant; list your own scope too, or its repos drop out. It does not change
the prompt recall of memories.

Personal and team servers: `MEM0RI4N_MODE` is `personal` (default),
`both` or `team`. The team endpoint is `MEM0RI4N_TEAM_URL` and
`MEM0RI4N_TEAM_KEY` (missing: team is skipped with a log line), its hits
are labelled `MEM0RI4N_TEAM_LABEL` (default `team`), personal hits
`personal`. The prompt recall asks each endpoint in its own thread with its
own wall deadline (`MEM0RI4N_DEADLINE_MS`, default 1500;
`MEM0RI4N_TEAM_DEADLINE_MS`, default 1500): a slow or down server is left
out with a line in the log and never holds the prompt longer than its
deadline. It shows up to 3 personal and 2 team hits, and a side's unused
slots go to the other; scores of two servers are never compared. The team
side only searches (memories and doc sections, the latter as
`scope/repo:path:line` pointers), never writes, and asks nothing for
vague prompts. The team search sends no `scopes`, so it reads the team
key's default scope: the first `r=` scope of a read-only key (give members
`<hash>:r=team`, see [API keys](configuration.md#api-keys)), or the `w=`
scope of a write key. In `team` mode the tools hook takes its pointers
from the team server on tool events only (the prompt recall's team search
already covers doc sections, so a prompt costs one team search), and the
personal settings are ignored.

Prompt text goes to every endpoint asked. To keep a project's prompts off
the team server, put `{"team": false}` in a `.mem0ri4n.json` at its root
(the nearest one up from the session's cwd counts; a file that does not
parse also turns team recall off), or set `MEM0RI4N_TEAM_RECALL=off`.
The switch covers the team MCP bridge too, read from the directory the
harness starts it in: there it shows no tools and sends nothing, because
an agent's team search sends text as well.

Session ids name the hooks' claim folders under the state directory. An
id outside `[A-Za-z0-9_-]{1,128}` is replaced by `h-` and a SHA-256
prefix, in the recall binary and in the shell hooks alike, so a crafted
id never reaches a folder outside the state directory.

## Plugins (Claude Code, Codex, OpenCode)

The repo is a plugin marketplace for three harnesses. Every plugin has
the same parts:

- Two MCP servers: `mem0ri4n` (your personal server) and `mem0ri4n-team`
  (a team server). Both run `mem0ri4n-connect bridge`, a small stdio
  bridge to the server's `/mcp`. The team bridge is read-only: `search`,
  `stats`, `catalog` and `memory` get/list pass, every other `memory`
  operation is refused. A server the mode leaves out shows no tools.
- Hooks through `mem0ri4n-connect run`: the session-start index,
  prompt recall, and doc pointers on each prompt and after shell calls
  in all three, plus after file reads in Claude Code and OpenCode.
  Codex has no read tool and no failure event, so a failed Codex
  command counts as a first use, not an error. OpenCode adds the
  pointers to the tool's result (v1: successful calls only).
- A connect step and the write rule (writes go to personal; team is
  search only; durable team knowledge goes to the team knowledge repo by
  merge request).

Modes:

| Mode | Endpoints | Use |
|---|---|---|
| `personal` | your server | default |
| `both` | your server plus the team server | a person in a team |
| `team` | team server only, no writes | headless team agents |

Install the two client binaries, `mem0ri4n-recall` and `mem0ri4n-connect`,
first (the plugins ship none). The
[install script](install.md) installs them with the server; from a
checkout:

```sh
cargo install --locked --path . --bin mem0ri4n-connect --bin mem0ri4n-recall
```

The plugins look for them on `PATH`. The hooks (and the Claude Code MCP
servers) also look in `bin/` of the plugin data folder.

Claude Code and Codex share one plugin folder, `plugin/` in this repo,
listed in the one marketplace file `.claude-plugin/marketplace.json`.
Both harnesses read the same `hooks/hooks.json`, skills and launcher
(`scripts/run.sh`); only the manifests and the MCP server files differ
(`.claude-plugin/plugin.json` for Claude Code, `codex-mcp.json` for
Codex). The launcher passes `--harness codex` when Codex runs it.

### Connect: keys stay out of the chat

Run the connect step after installing (`/mem0ri4n:connect` in Claude
Code, the `mem0ri4n:connect` skill in Codex, or
`mem0ri4n-connect connect --harness opencode` yourself). It opens a page
on `127.0.0.1` with a one-time link. Pick the mode, enter the server
URLs and paste the keys. Each key is checked with a read-only call to
its server, then saved in a mode 600 file:

| Harness | Connect file |
|---|---|
| Claude Code | `~/.config/mem0ri4n/claude.env` |
| Codex | `~/.config/mem0ri4n/codex.env` |
| OpenCode | `~/.config/mem0ri4n/opencode.env` |

`$XDG_CONFIG_HOME` replaces `~/.config`. Every `mem0ri4n-connect`
command (`connect`, `status`, `run`, `bridge`) takes `--file <path>` to
use another file; `MEM0RI4N_CONFIG_FILE` wins over `--file`, so one
setting moves the file for the connect page and the hooks alike. Start a
new session afterwards. `mem0ri4n-connect status
--harness <name>` shows the result without keys.

Each endpoint's URL and key come as a pair from one source: the
environment (`MEM0RI4N_URL` + `MEM0RI4N_KEY`, `MEM0RI4N_TEAM_URL` +
`MEM0RI4N_TEAM_KEY`), else the Claude Code plugin options, else the
connect file. A lone override never sends a stored key to another
server.

The team bridge's read-only rule binds the agent's MCP tools only: an
agent with a shell can read the connect file and call the server
directly. So give team clients a read-only key (`<hash>:r=team`, see
[API keys](configuration.md#api-keys)); the server then refuses its
writes whatever the client does.

### Claude Code

```sh
claude plugin install mem0ri4n --marketplace smartzan63/mem0ri4n
```

This one-step form needs Claude Code 2.1.275 or later. Options (in
`/plugin`, or `claude plugin configure mem0ri4n --values-stdin`): mode
(`auto` takes the mode from the connect page), personal URL and key,
team URL, key and label, repo recall scopes (`MEM0RI4N_TOOLS_SCOPES`).
Keys set here are kept in the system credential store and win over the
connect file.

### Codex

```sh
codex plugin marketplace add smartzan63/mem0ri4n
codex plugin add mem0ri4n@mem0ri4n
```

Then run the `mem0ri4n:connect` skill and review the plugin hooks with
`/hooks` (Codex runs plugin hooks only after you trust them). If the
hooks stop running after you change the marketplace source or update the
plugin (no index at session start, no recall), open `/hooks` and trust
them again.

### OpenCode

OpenCode has no marketplace. Point its config at the plugin folder of a
checkout:

```json
{
  "plugin": ["file:///path/to/mem0ri4n/plugins/opencode"],
  "skills": ["/path/to/mem0ri4n/plugin/skills/memory"]
}
```

The `skills` line is optional. It loads the same memory guidance the
Claude Code and Codex plugins ship (see "Agent guidance" below).

### Agent guidance

The plugin ships one short skill that tells the agent how to use memory:
what goes into personal memory and what goes into a knowledge repo, to
write findings while it works, and how to read old results. One file,
`plugin/skills/memory/SKILL.md`, serves Claude Code and Codex
(`mem0ri4n:memory`) and OpenCode through its `skills` setting.

### Notes

- Remove hand-wired mem0ri4n hooks and any mem0ri4n MCP server you added
  yourself first, or every hook runs twice and the tools show up twice.
- The plugins have no `remember:` hook. The memory skill tells the agent
  to store what the user asks it to remember. Do not wire
  `capture-prompt.sh` next to the plugin, or the same text is stored twice.

