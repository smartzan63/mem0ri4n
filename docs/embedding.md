# Embedding model

mem0ri4n stores a 768-dimension vector for every memory and every doc
section. A vector only compares with vectors from the same model, the same
model file and the same prefixes. This page describes one setup that works
on every machine of a store: the server, and every client that indexes
repos for it.

## Default setup

The default is the setup the project runs itself, and the one the installer
and the agent skills offer:

- Model: `nomic-embed-text` v1.5, Q8_0 GGUF, 768 dimensions. The download
  URL (pinned to one upstream revision) and its sha256 live in one file,
  `deploy/embedder/model.env`.
- Embedder: a native llama.cpp `llama-server`, started by
  `deploy/embedder/run-embedder.sh`. No container is needed; on macOS a
  container cannot reach the Metal GPU anyway.
- Label `nomic-embed-text` and the nomic prefixes, on every machine.

`install.sh` copies the kit to `~/.local/share/mem0ri4n/embedder/`, and
with `--embedder` also downloads the model; from a checkout, run the same
script from `deploy/embedder/`:

```sh
sh run-embedder.sh fetch    # download, keep only when the sha256 matches
sh run-embedder.sh start    # llama-server on 127.0.0.1:8080, foreground
sh run-embedder.sh env      # the server settings below
```

llama.cpp itself is not installed for you. Get `llama-server` from the
[llama.cpp releases](https://github.com/ggml-org/llama.cpp/releases) or
with `brew install llama.cpp`, and put it on `PATH` or set `EMBED_BINARY`.

`start` runs:

```sh
llama-server -m <model> --embedding --pooling mean -c 8192 -np 4 \
  -b 2048 -ub 2048 -ngl 0 -t <threads> --host 127.0.0.1 --port 8080
```

- `--embedding --pooling mean`: embeddings only, with the pooling
  nomic-embed-text was trained with.
- `-c 8192 -np 4`: four parallel slots of 2048 tokens each. The indexer
  cuts sections to a 3000-character input budget, and that budget was
  measured against 2048 tokens per slot. Change `-np` and long sections
  fail or get cut; keep both numbers together.
- `-b 2048 -ub 2048`: a whole 2048-token slot fits in one batch.
- `-ngl`: from `EMBED_GPU_LAYERS`. `setup-local.sh` writes `auto`, which
  decides at each start of the service: Metal on Apple silicon (the GPU
  shares main memory; measured on an M4 Pro, a 64-section batch took 0.97 s
  instead of 4.7 s on the CPU); on Linux the GPU only when `nvidia-smi`
  reports at least `GPU_MIN_FREE_MB` (default 1024) of free VRAM; else the
  CPU. The decision holds until the service restarts. `0` (the default of
  `run-embedder.sh` itself) is CPU only, `99` the whole model on the GPU.
- `-t`: the number of CPUs unless `EMBED_THREADS` is set.
- Loopback only and no API key: only this machine can reach it.

Settings, all environment variables: `EMBED_PORT` (default 8080),
`EMBED_THREADS`, `EMBED_GPU_LAYERS` (default 0; `auto` as above),
`GPU_MIN_FREE_MB`, `GPU_MAX_UTIL`, `GPU_MAX_USED_MB`, `EMBED_BINARY`,
`EMBED_MODEL` (the file), `EMBED_MODEL_URL` and `EMBED_MODEL_SHA256` (what
`fetch` downloads and checks; an empty sha256 skips the check for a model
of your own), and `EMBEDDING_MODEL`, `EMBEDDING_DOC_PREFIX`,
`EMBEDDING_QUERY_PREFIX` (what `env` prints). Each one set in the
environment wins over `model.env`.

Or run the same flags in a container, with the official llama.cpp image:

```sh
podman run -d --name embedder -p 127.0.0.1:8080:8080 \
  -v "$PWD/nomic-embed-text-v1.5.Q8_0.gguf:/model.gguf:ro" \
  ghcr.io/ggml-org/llama.cpp:server \
  -m /model.gguf --embedding --pooling mean -c 8192 -np 4 -b 2048 -ub 2048 \
  --host 0.0.0.0 --port 8080
```

Then set, on the server and on every machine that indexes for it:

```sh
EMBEDDING_PROVIDER=openai-compatible
OPENAI_BASE_URL=http://127.0.0.1:8080/v1
EMBEDDING_MODEL=nomic-embed-text
EMBEDDING_DOC_PREFIX='search_document: '
EMBEDDING_QUERY_PREFIX='search_query: '
```

- `OPENAI_BASE_URL` is required. There is no default endpoint, so a
  missing setting never sends text anywhere.
- `EMBEDDING_MODEL` is required for `openai-compatible`. It is a label: the
  server refuses uploaded rows whose label differs from its own (HTTP 409).
- The prefixes default to empty for `openai-compatible`. `nomic-embed-text`
  needs them, trailing space included. Without them search quality drops
  and nothing reports an error. The server does not detect a prefix
  mismatch between machines, so check it yourself.

## A separate embedder

The embedder does not have to run next to the server, and the model does
not have to be the default. Skip the local kit (`install.sh
--no-embedder`) and point the server at what you have:

- An embedder on another host: `OPENAI_BASE_URL=http://<host>:<port>/v1`
  for any OpenAI-compatible `/embeddings` endpoint (`llama-server`, vLLM, a
  cloud API with `OPENAI_API_KEY`). A `llama-server` that listens beyond
  loopback should require a key (`--api-key`).
- Ollama: the default provider, `ollama`, with `OLLAMA_URL` and model
  `nomic-embed-text` (prefixes built in). Do not mix Ollama vectors and
  llama.cpp vectors in one store.
- Another model: set `EMBEDDING_MODEL` to its label and the prefixes it
  expects (often none). It must return 768 dimensions for a
  `dimensions: 768` request.
- Another GGUF with the local kit: set `EMBED_MODEL` to the file (or
  `EMBED_MODEL_URL` and `EMBED_MODEL_SHA256` to fetch it), plus the label
  and prefixes, before `run-embedder.sh`.

Every machine that writes to the store (the server and every index client)
must use the same model file, label and prefixes.

## CPU, GPU and ARM give the same vectors

Measured with the same GGUF file on a CPU build, a GPU build and an ARM CPU
build of `llama-server`, the lowest cosine between two vectors of the same
text was 0.9997. So:

- A client may embed on a GPU and the server on an ARM CPU.
- A parity check between two machines should expect a cosine of at least
  0.999. Lower means a different model file or different server options.
- The search thresholds (0.62 and 0.74 in the prompt recall) are not
  affected by a difference this small.

`deploy/embedder/README.md` has the parity check script and the index
client kit, which starts the embedder for one indexing run and stops it
again.

## Changing the model

Vectors of two models must never share a store. A model change is a full
reindex:

1. Stop the server.
2. Run `mem0ri4n reembed` with the new settings.
3. Index every repo again.
4. Change the settings on every machine that writes to the store (every
   index client too), or the server refuses their rows (409 on a new
   label) or, with only the prefixes changed, mixes vector spaces silently.

## Cloud embedders

Any OpenAI-compatible `/embeddings` endpoint works if its model returns 768
dimensions for a `dimensions: 768` request. Set `OPENAI_BASE_URL` to it and
the key in `OPENAI_API_KEY`. Each memory and each indexed doc section is
then sent as text to that provider, and so is every search query. Use a
cloud embedder only for text you are allowed to send there.
