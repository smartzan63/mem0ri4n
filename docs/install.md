## Install

On Linux (x86_64 or aarch64) and Apple Silicon macOS, download the installer
from the repository and run it with your user account.

```sh
curl -fsSLo install.sh https://raw.githubusercontent.com/smartzan63/mem0ri4n/HEAD/install.sh
sh install.sh
```

The installer fetches the latest release archive for your platform, verifies
it against the release's `SHA256SUMS`, and installs the server (`mem0ri4n`)
the hook client (`mem0ri4n-recall`) and the plugin helper
(`mem0ri4n-connect`) into `~/.local/bin`. Add that directory to
your shell's `PATH` if needed. To choose another directory, pass it as the
first argument, for example `sh install.sh "$HOME/bin"`.
`mem0ri4n --version` shows which version is installed.

The installer copies the licence to `~/.local/share/mem0ri4n/LICENSE.md`
and the embedder kit (`model.env`, `fetch-model.sh`,
`run-embedder.sh`, and the index client `index-client.sh` with its
`index-client.env.example`) to `~/.local/share/mem0ri4n/embedder/`
(`$XDG_DATA_HOME/mem0ri4n/embedder/` when that is set) and offers the
default embedding model, nomic-embed-text v1.5 Q8_0 (about 146 MB, checked
against its pinned sha256):

- `sh install.sh --embedder` downloads it.
- `sh install.sh --no-embedder` skips it: for a model of your own or an
  embedder you already run.
- With neither flag it asks when run from a terminal, and skips otherwise.
- Another GGUF: set `EMBED_MODEL_URL`, `EMBED_MODEL_SHA256`,
  `EMBEDDING_MODEL` and the prefixes in the environment, then run
  `sh install.sh --embedder`.

It then reports whether `llama-server` is on `PATH` (it does not install
llama.cpp), how to start the embedder, and the matching server settings.
A failed download leaves the binaries installed. Details:
[Embedding model](embedding.md).

## Local personal server

The installer also puts `setup-local.sh` in `~/.local/share/mem0ri4n/`.
One run sets up a personal server on this machine:

```sh
sh ~/.local/share/mem0ri4n/setup-local.sh --harness codex
```

It fetches the pinned model, keeps or makes a key (never printed), writes
the server settings to `~/.config/mem0ri4n/server.env` (mode 600),
starts the embedder and the server as user services (systemd `--user` on
Linux, launchd on macOS), waits for `/health`, checks the key with a
read-only call and, with `--harness claude|codex`, writes the plugin's
connect file. It is safe to run again: a rerun keeps every line of
`server.env` it does not manage (settings you added, such as
`MEM0RI4N_MAINTENANCE`, and your comments), unchanged and in order, below
its own block, and logs the names it kept. The connect file keeps every
line it does not set the same way (team settings,
`MEM0RI4N_RECALL_SCOPES`, `MEM0RI4N_TOOLS_SCOPES`). A rerun restarts the
services when the settings, the units, or the binaries and model they run
changed (it compares their sha256 with `~/.config/mem0ri4n/services.state`),
so a rerun after `install.sh` puts the new server in place. That record is
saved only after the restart and the health and key checks passed, so a
run that failed restarts again on the next run. Options:

- `--port N`: the server port on `127.0.0.1` (default 3000).
- `--embedder-url URL`: an OpenAI-compatible embedder you already run; no
  `llama-server`, no model, no embedder service.
- `--db PATH`, `--key-file PATH`: adopt the database and the key of a
  server you set up by hand. The database is used where it is, never moved
  or copied.
- `--connect-file F`: write this connect file instead of
  `~/.config/mem0ri4n/<harness>.env`.
- `--no-services`: write the settings only and print how to start by hand.
- `--print`: show every file it would write, with the key hidden.
- `--uninstall`: stop and remove the services; the settings, key and data stay.

## Releases and mirrors

To install a specific release, set `MEM0RI4N_RELEASE_BASE_URL` to
`https://github.com/smartzan63/mem0ri4n/releases/download/<tag>`. For a local
mirror, use a `file:///absolute/path` URL pointing to the directory containing
the archives and `SHA256SUMS`.

For server settings, see [Configuration](configuration.md). For the
embedding server, see [Embedding model](embedding.md).
