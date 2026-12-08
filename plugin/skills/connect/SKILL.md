---
name: connect
description: Connect the mem0ri4n plugin (Claude Code or Codex) to mem0ri4n servers (personal, team or both) through a local page where the user pastes the API keys. Use when asked to set up, connect, switch mode or repair mem0ri4n, or when the mem0ri4n MCP servers show no tools.
---

# Connect mem0ri4n

1. Run the connect command and keep it running (it waits up to 5 minutes
   for the user):
   - Claude Code (run it in the background):
     `bash "${CLAUDE_PLUGIN_ROOT}/scripts/run.sh" connect`
   - Codex: `mem0ri4n-connect connect --harness codex`

   Both need `mem0ri4n-connect` (Claude Code also finds it in
   `${CLAUDE_PLUGIN_DATA}/bin`). If it is missing, tell the user to install
   it with the release install script
   (https://github.com/smartzan63/mem0ri4n/blob/main/docs/install.md) or
   `cargo install --locked --path <mem0ri4n checkout> --bin mem0ri4n-connect --bin mem0ri4n-recall`.
2. Read its first output line and give the user the local page link it
   prints (`http://127.0.0.1:<port>/<token>`). A browser tab usually opens
   by itself.
3. The user picks the mode (personal, both, team), enters the server URLs
   and pastes the keys there. The page checks every key with a read-only
   call to its server and saves them (mode 600) to:
   - Claude Code: `~/.config/mem0ri4n/claude.env`
   - Codex: `~/.config/mem0ri4n/codex.env`

   The team key should be a read-only key (`r=` only, no `w=` in the
   server's key map), so the team server refuses writes even from a shell.
4. Wait for the command to finish. Exit 0 with "checked and saved" means
   done; anything else means nothing was saved.
5. Tell the user to start a new session (Claude Code or Codex): the MCP
   servers and hooks read the keys at start.

Never ask for a key in chat, never pass it as a command argument and never
print the connect file. To check the result without keys, run:

- Claude Code: `bash "${CLAUDE_PLUGIN_ROOT}/scripts/run.sh" status`
- Codex: `mem0ri4n-connect status --harness codex`

Claude Code: keys set in the plugin options (`/plugin`, stored by Claude
Code in the system credential store) win over the connect file.

Prompt recall and doc pointers search only the key's own scope. To read
more scopes, add lines such as `MEM0RI4N_RECALL_SCOPES=me,docs` (prompt
recall) and `MEM0RI4N_TOOLS_SCOPES=me,docs` (doc pointers) to the connect
file. Claude Code also has the "Repo recall scopes" option for the second.

## No server or embedder yet

Connecting needs a running mem0ri4n server, and the server needs an
embedder. Ask first: "A local personal server on this machine, or an
existing server?"

Existing server: use the connect page above.

Local personal server:

1. If `mem0ri4n` or `mem0ri4n-connect` is missing (PATH and
   `~/.local/bin`), download the installer to a temp file and run it; never
   pipe curl into sh:
   `tmp=$(mktemp) && curl -fsSLo "$tmp" https://raw.githubusercontent.com/smartzan63/mem0ri4n/HEAD/install.sh && sh "$tmp" --embedder`
2. Run the setup (it waits up to a minute for the server):
   - Claude Code: `sh "${XDG_DATA_HOME:-$HOME/.local/share}/mem0ri4n/setup-local.sh" --harness claude`
   - Codex: `sh "${XDG_DATA_HOME:-$HOME/.local/share}/mem0ri4n/setup-local.sh" --harness codex`

   It fetches the pinned model, makes a key, writes the server settings
   (mode 600), starts user services for the embedder and the server,
   checks the key and writes the connect file. Add `--port N` when 3000 is
   taken, `--embedder-url URL` for an embedder the user already runs,
   `--db PATH` and `--key-file PATH` to adopt the database and key of a
   server the user set up by hand. `--print` shows what it would write.
3. If it stops because `llama-server` is missing, do not install it
   yourself: pass on its message (llama.cpp release binaries or
   `brew install llama.cpp`).
4. On success tell the user to start a new session.

The script never prints the key; never print the settings file
(`~/.config/mem0ri4n/server.env`) or the connect file either. Manual
setup and the details of each part follow.

- Default embedder (recommended): nomic-embed-text v1.5 Q8_0 on a native
  `llama-server` with the tuned flags. Use the kit, do not pick flags
  yourself: `sh ~/.local/share/mem0ri4n/embedder/run-embedder.sh fetch` (pinned URL and
  sha256, about 146 MB), then `sh ~/.local/share/mem0ri4n/embedder/run-embedder.sh start`
  (keep it running), and give the server the lines that
  `sh ~/.local/share/mem0ri4n/embedder/run-embedder.sh env` prints. Keep `-c 8192 -np 4`:
  the indexer's input budget depends on 2048 tokens per slot.
  `EMBED_GPU_LAYERS=auto` picks Metal on Apple silicon, an NVIDIA GPU with
  free VRAM, else the CPU (the setup-local default); `0` is CPU only.
- The release install script puts the kit there (under `$XDG_DATA_HOME`
  instead of `~/.local/share` when that is set). If the kit is missing,
  for example after a `cargo install`, point the user to
  https://github.com/smartzan63/mem0ri4n/blob/main/docs/embedding.md.
- If `llama-server` is missing, do not install it yourself: tell the user
  to get it from the llama.cpp release binaries or `brew install llama.cpp`.
- Their own embedder or model: skip the download and the runner. Set
  `OPENAI_BASE_URL` (or `OLLAMA_URL`), `EMBEDDING_MODEL` and the prefixes
  the model needs; it must return 768 dimensions.
- Every machine that writes to the store needs the same model, label and
  prefixes. Changing the model later means `mem0ri4n reembed` and indexing
  every repo again
  (https://github.com/smartzan63/mem0ri4n/blob/main/docs/embedding.md).
