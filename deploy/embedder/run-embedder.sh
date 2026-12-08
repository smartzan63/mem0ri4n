#!/bin/sh
# Local embedder for a mem0ri4n server: the default model (model.env) served
# by a native llama.cpp `llama-server` with the settings mem0ri4n was tuned
# with.
#
#   run-embedder.sh fetch   download the model and check its sha256
#   run-embedder.sh env     print the server's embedding settings
#   run-embedder.sh start   run llama-server in the foreground (the default)
#
# Settings (environment; the model ones default from model.env):
#   EMBED_MODEL            model file path
#   EMBED_MODEL_URL        where `fetch` downloads it from
#   EMBED_MODEL_SHA256     its sha256, checked on fetch and before start
#   EMBEDDING_MODEL, EMBEDDING_DOC_PREFIX, EMBEDDING_QUERY_PREFIX
#                          label and prefixes printed by `env`
#   EMBED_BINARY           llama-server binary (default: llama-server on PATH)
#   EMBED_PORT             loopback port (default 8080)
#   EMBED_THREADS          CPU threads (default: the number of CPUs)
#   EMBED_GPU_LAYERS       layers on the GPU: 0 = CPU only (default), 99 = all
#
# An embedder you already run elsewhere (another host, Ollama, a cloud
# endpoint) needs none of this: point the server's OPENAI_BASE_URL or
# OLLAMA_URL at it instead (docs/embedding.md).
set -eu

kit=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/embedder/model.env
. "$kit/model.env"

# -c 8192 -np 4 gives each of the 4 slots 2048 tokens: the limit the
# indexer's 3000-char input budget was measured against. Keep in step with
# index-client.sh.
LLAMA_FLAGS="--embedding --pooling mean -c 8192 -np 4 -b 2048 -ub 2048"

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

cpu_count() {
    nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4
}

# Refuses a file whose hash differs from EMBED_MODEL_SHA256; an empty
# EMBED_MODEL_SHA256 (a model of your own) skips the check.
check_model() {
    if [ ! -f "$EMBED_MODEL" ]; then
        echo "model not found: $EMBED_MODEL" >&2
        echo "  get the default model with: $0 fetch" >&2
        echo "  or set EMBED_MODEL to a .gguf file of your own" >&2
        return 1
    fi
    [ -n "$EMBED_MODEL_SHA256" ] || return 0
    want=$(printf '%s' "$EMBED_MODEL_SHA256" | tr 'A-F' 'a-f')
    got=$(sha256_of "$EMBED_MODEL")
    if [ "$got" != "$want" ]; then
        echo "refusing: sha256 mismatch for $EMBED_MODEL" >&2
        echo "  expected $want" >&2
        echo "  got      $got" >&2
        echo "  another model needs its own EMBED_MODEL_SHA256 (empty skips the check)" >&2
        return 1
    fi
}

find_server() {
    bin=${EMBED_BINARY:-llama-server}
    if ! command -v "$bin" >/dev/null 2>&1; then
        echo "llama-server not found (EMBED_BINARY=${EMBED_BINARY:-unset}, PATH searched)" >&2
        echo "  get llama.cpp from its release binaries: https://github.com/ggml-org/llama.cpp/releases" >&2
        echo "  or with Homebrew: brew install llama.cpp" >&2
        echo "  then put llama-server on PATH or set EMBED_BINARY to it" >&2
        return 1
    fi
    command -v "$bin"
}

cmd=${1:-start}
case $cmd in
    fetch)
        if [ -e "$EMBED_MODEL" ]; then
            check_model
            echo "ok: $EMBED_MODEL already present"
            exit 0
        fi
        [ -n "$EMBED_MODEL_URL" ] || { echo "set EMBED_MODEL_URL" >&2; exit 1; }
        [ -n "$EMBED_MODEL_SHA256" ] || { echo "set EMBED_MODEL_SHA256 for $EMBED_MODEL_URL" >&2; exit 1; }
        mkdir -p "$(dirname "$EMBED_MODEL")"
        exec sh "$kit/fetch-model.sh" "$EMBED_MODEL_URL" "$EMBED_MODEL_SHA256" "$EMBED_MODEL"
        ;;
    env)
        printf "EMBEDDING_PROVIDER=openai-compatible\n"
        printf "OPENAI_BASE_URL=http://127.0.0.1:%s/v1\n" "${EMBED_PORT:-8080}"
        printf "EMBEDDING_MODEL=%s\n" "$EMBEDDING_MODEL"
        printf "EMBEDDING_DOC_PREFIX='%s'\n" "$EMBEDDING_DOC_PREFIX"
        printf "EMBEDDING_QUERY_PREFIX='%s'\n" "$EMBEDDING_QUERY_PREFIX"
        ;;
    start)
        bin=$(find_server) || exit 1
        check_model || exit 1
        # shellcheck disable=SC2086
        exec "$bin" -m "$EMBED_MODEL" $LLAMA_FLAGS \
            -ngl "${EMBED_GPU_LAYERS:-0}" -t "${EMBED_THREADS:-$(cpu_count)}" \
            --host 127.0.0.1 --port "${EMBED_PORT:-8080}"
        ;;
    *)
        echo "usage: $0 [fetch|env|start]" >&2
        exit 2
        ;;
esac
