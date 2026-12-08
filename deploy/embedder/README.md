# Disposable index client

Runs the embedding model on a faster machine for one `index-repo` run and
uploads the rows to the mem0ri4n server, then stops the model again. Measured
with the same model file on both: a low-power ARM host embeds about 0.35
texts/s, a desktop about 100 texts/s, and the vectors match (cosine 0.9998).

Roles are configuration: whoever can embed does, and the server is
where the rows live.

- Client and server on one machine: `mem0ri4n index-repo --repo ...` writes
  the local db directly.
- Client on another machine: `index-client.sh` (this kit) embeds here and
  uploads through the server's `/repo-index/` API.
- No client available: the server indexes by itself, limited by its own
  `MEM0RI4N_INDEX_SELF` policy (`off`, `small` or `all`).

A per-repo lease on the server keeps two runs from writing at once. A run
that finds the lease held prints a report with `skipped` and exits 0; the
next trigger catches up.

## Files

- `index-client.sh`: the runner. Reads `index-client.env`, checks whether
  this machine may run now, starts llama-server on loopback, runs
  `mem0ri4n index-repo --remote`, and always stops the embedder on exit,
  also on failure or Ctrl-C.
- `index-client.env.example`: every setting, with defaults.
- `fetch-model.sh <url> <sha256> <dest>`: downloads the model and keeps it
  only when its sha256 matches. Use the same `.gguf` as the server.
- `model.env`: the default model (pinned URL, sha256, label, prefixes).
- `run-embedder.sh gpu`: one line saying whether the NVIDIA GPU is free
  (free VRAM at or above `GPU_MIN_FREE_MB`), exit 0 when it is. Both
  `EMBED_GPU_LAYERS=auto` and the index client use this check.
- `run-embedder.sh fetch|env|start`: fetches the default model and runs the
  always-on embedder for a server with the same flags as this kit. See
  [Embedding model](../../docs/embedding.md#default-setup).
- `Dockerfile`: a `FROM scratch` image around a static llama-server, if you
  prefer your own image to the official one.

## Install

`install.sh` puts `index-client.sh` and `index-client.env.example` in the
kit dir, `${XDG_DATA_HOME:-~/.local/share}/mem0ri4n/embedder/`, next to
`run-embedder.sh` (releases from 0.28.8 on). The script needs bash and
finds nothing relative to its own location, so it runs from there or from
this folder in a clone.

```sh
kit=${XDG_DATA_HOME:-$HOME/.local/share}/mem0ri4n/embedder
mkdir -p ~/.config/mem0ri4n
cp "$kit/index-client.env.example" ~/.config/mem0ri4n/index-client.env
chmod 600 ~/.config/mem0ri4n/index-client.env
podman pull ghcr.io/ggml-org/llama.cpp:server   # image mode: pull now, not during a run
# edit the env file, then try it:
bash "$kit/index-client.sh"
```

On the server, add a key for the client to `MEM0RI4N_KEYS` whose `w=` is the
scope the repo is indexed into (`mem0ri4n hash-key <key>` prints the
digest), and put the key in `MEM0RI4N_INDEX_KEY` in the client's env file.

The script reads `~/.config/mem0ri4n/index-client.env`; set
`MEM0RI4N_INDEX_CLIENT_ENV` to use another file. It runs `mem0ri4n` from
`PATH`; set `MEM0RI4N_BIN` to use another binary.

Run it from whatever trigger fits: a git hook after a pull, a timer, or by
hand. The ref (default `origin/main`) is only as fresh as the clone's last
fetch, so fetch before the run.

## When it runs

`MEM0RI4N_INDEX_CLIENT` in the env file:

- `never`: print a skip line and exit 0.
- `auto` (default): check each condition, log the measured value, and skip
  (exit 0, reason printed) when one fails:
  - `MIN_FREE_MB`: available memory in MB, default 2048 (Linux:
    `MemAvailable`; macOS: free, inactive, speculative and purgeable pages
    from `vm_stat`).
  - `MAX_LOAD`: 1-minute load average, default the number of CPUs.
  - `BUSY_PROCESSES`: space-separated exact process names; any running
    means skip. `pgrep -x` matches the 15-char kernel process name, so a
    longer name never matches (the script warns).
- `always`: no checks.

The last line on stdout is always machine-readable:
`index-client: ran|skipped <reason> exit=<n>`. Reasons: `never`,
`low-memory`, `high-load`, `busy:<name>`, `memory-unknown`,
`load-unknown`, `config`, `embedder-start-failed`, `embedder-unhealthy`,
`index-failed`, `lease-held` (another run holds the server's lease),
`interrupted`, `ok`. With `INDEX_REPOS_CONFIG` also `partial` (some repos
failed, exit 3), `skipped` (no repo ran: each was lease-held or behind
the store), `current` (the check found nothing to do), `blocked` (the check
found entries blocked or failed and none stale: server unreachable,
missing key, behind, model mismatch) and `queued` (another run held the
local lock; it runs again for this trigger).

Options: `--trigger commit|session|idle|manual` (or env
`MEM0RI4N_INDEX_TRIGGER`) is passed on to `index-repos`, which skips team
entries on member triggers. One run at a time per user: a lock under
`${XDG_STATE_HOME:-~/.local/state}/mem0ri4n` (`flock`, else `mkdir`).

## What a run does

- Image mode: `podman run --rm -d -p 127.0.0.1::8080`, so podman picks a
  free loopback port. Binary mode (`EMBED_BINARY`): a free port is picked
  by probing. CPU only by default (`EMBED_GPU_LAYERS=0`, so no VRAM is
  taken); set `EMBED_GPU_LAYERS=99` to offload the whole model, for example
  with a Metal `llama-server` on Apple silicon, where containers cannot
  reach the GPU. GPU when free (podman only): set `EMBED_GPU_IMAGE` (for
  example `ghcr.io/ggml-org/llama.cpp:server-cuda`) and the run uses the
  GPU image with the whole model offloaded when the GPU is free, else the
  CPU image in `EMBED_IMAGE`. Free means that over `GPU_SAMPLES` (default
  3) one-second `nvidia-smi` samples, free VRAM stays at or above
  `GPU_MIN_FREE_MB` (default 1024). `GPU_MAX_UTIL` (peak utilization %)
  and `GPU_MAX_USED_MB` (peak used VRAM) are optional extra caps, off
  unless set; a desktop compositor alone can reach 15 % utilization, so a
  low `GPU_MAX_UTIL` keeps a desktop on the CPU. Without `nvidia-smi` the CPU image
  runs; `EMBED_BINARY` turns the GPU mode off. `-c 8192 -np 4` (2048 tokens per slot,
  the limit the indexer's 3000-char input budget was measured against).
  No API key: it listens on loopback only and lives for one run.
- Waits for `/health` (bounded by `EMBED_HEALTH_TIMEOUT`, default 120 s) and
  fails fast when the embedder exits first.
- Runs `mem0ri4n index-repo --remote <INDEX_SERVER_URL> --repo <INDEX_REPO>
  --scope <INDEX_SCOPE> --name <INDEX_NAME> --ref <INDEX_REF>` with one
  `--exclude` per `INDEX_EXCLUDES` word, `EMBEDDING_PROVIDER=openai-compatible`
  pointed at the loopback embedder and `OPENAI_API_KEY` unset.
- Many repos: with `INDEX_REPOS_CONFIG` set to a repo list (see
  [Indexing](../../docs/indexing.md#many-repos)), the script asks `mem0ri4n index-repos --print-key-envs` which key
  variables the list needs (a bad list fails before the embedder starts),
  then runs `mem0ri4n index-repos --remote <INDEX_SERVER_URL> --config
  <INDEX_REPOS_CONFIG>` once for all repos, passing only those key
  variables. `INDEX_REPO`, `INDEX_SCOPE`, `INDEX_NAME`, `INDEX_REF` and
  `INDEX_EXCLUDES` are not used then.
- Files are read from git at the ref, never from the working tree: the
  clone may hold other sessions' uncommitted edits.
- Only pieces whose hash differs from the server's stored hashes are
  embedded. Unchanged rows are sent without a vector.

## Server side

- The server refuses rows whose model label differs from its own
  `EMBEDDING_MODEL` (409) and vectors of the wrong dimension (422). Set the
  client's `EMBEDDING_MODEL`, `EMBEDDING_DOC_PREFIX` and
  `EMBEDDING_QUERY_PREFIX` to the server's values. The prefix is not part of
  the stored hash, so a different prefix is NOT detected: it would mix
  vector spaces silently.
- One request carries one file's rows, at most 2 MiB (413 above that).
  A file that exceeds it fails the whole run, on every run, until it is
  excluded (`INDEX_EXCLUDES`) or split.

## Check that the vectors match

Embed the same text on the client's embedder and on the server's, then
compare. Expect a cosine of at least 0.999 (the same GGUF on CPU, GPU and
ARM CPU builds measured at least 0.9997); anything lower means a different model
file or different server options, and the two sets of vectors must not be
mixed.

```sh
emb() { curl -fsS "$1/embeddings" -H 'Content-Type: application/json' \
  -d '{"model":"m","input":["search_document: vector check"],"dimensions":768}'; }
emb http://127.0.0.1:<client-port>/v1 > a.json
emb http://<server-embedder>/v1 > b.json
python3 -c 'import json,math
a=json.load(open("a.json"))["data"][0]["embedding"]
b=json.load(open("b.json"))["data"][0]["embedding"]
d=sum(x*y for x,y in zip(a,b)); n=math.sqrt(sum(x*x for x in a)*sum(y*y for y in b))
print(round(d/n,6))'
```

Add `-H "Authorization: Bearer <key>"` for an embedder that requires one.
