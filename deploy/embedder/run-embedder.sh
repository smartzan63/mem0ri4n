#!/bin/sh
# Local embedder for a mem0ri4n server: the default model (model.env) served
# by a native llama.cpp `llama-server` with the settings mem0ri4n was tuned
# with.
#
#   run-embedder.sh fetch   download the model and check its sha256
#   run-embedder.sh env     print the server's embedding settings
#   run-embedder.sh start   run llama-server in the foreground (the default)
#   run-embedder.sh gpu     is the NVIDIA GPU free? One line, exit 0 = yes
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
#   EMBED_GPU_LAYERS       layers on the GPU: 0 = CPU only (default), 99 = all,
#                          auto = decide at each start: Apple silicon -> 99
#                          (Metal; the GPU shares main memory); else 99 when
#                          `gpu` says the NVIDIA GPU is free, else 0
#   GPU_MIN_FREE_MB        `gpu`: free VRAM needed (default 1024; the
#                          embedder takes about 530 MB)
#   GPU_MAX_UTIL, GPU_MAX_USED_MB, GPU_SAMPLES
#                          `gpu`: optional caps on peak utilization % and
#                          used VRAM MB (off unless set); samples (default 3)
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

# Free means: over GPU_SAMPLES one-second nvidia-smi samples, free VRAM
# never drops below GPU_MIN_FREE_MB, and the optional caps hold. Free VRAM
# is the real limit: a resident local LLM or a game takes most of the card,
# while a desktop compositor alone can reach 15 % utilization. Prints one
# line ending in "-> gpu" or "-> cpu"; returns 0 for gpu. Also used by
# index-client.sh.
gpu_free() {
    if ! command -v nvidia-smi >/dev/null 2>&1; then
        echo "gpu nvidia-smi not found -> cpu"
        return 1
    fi
    min_free=${GPU_MIN_FREE_MB:-1024} max_util=${GPU_MAX_UTIL:-} max_used=${GPU_MAX_USED_MB:-}
    samples=${GPU_SAMPLES:-3}
    peak_util=0 peak_used=0 low_free='' i=1
    while [ "$i" -le "$samples" ]; do
        if ! line=$(nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.free --format=csv,noheader,nounits -i 0 2>&1); then
            echo "gpu nvidia-smi failed: $line -> cpu"
            return 1
        fi
        # Three numbers: utilization %, used MB, free MB. -f: "[N/A]" is not a glob.
        set -f
        # shellcheck disable=SC2046
        set -- $(printf '%s' "$line" | tr -d ' ' | tr ',' ' ')
        set +f
        bad=0
        [ "$#" -eq 3 ] || bad=1
        case "$bad:${1:-}${2:-}${3:-}" in 1:* | *[!0-9:]*) bad=1 ;; esac
        if [ "$bad" = 1 ]; then
            echo "gpu unreadable nvidia-smi output '$line' -> cpu"
            return 1
        fi
        [ "$1" -gt "$peak_util" ] && peak_util=$1
        [ "$2" -gt "$peak_used" ] && peak_used=$2
        if [ -z "$low_free" ] || [ "$3" -lt "$low_free" ]; then low_free=$3; fi
        [ "$i" -lt "$samples" ] && sleep 1
        i=$((i + 1))
    done
    apps=$(nvidia-smi --query-compute-apps=process_name,used_memory --format=csv,noheader 2>/dev/null |
        awk -F', *' '{ n = $1; sub(/ -.*/, "", n); sub(/.*\//, "", n); printf "%s%s=%s", s, n, $2; s = " " }')
    verdict=gpu
    [ "$low_free" -lt "$min_free" ] && verdict=cpu
    if [ -n "$max_util" ] && [ "$peak_util" -gt "$max_util" ]; then verdict=cpu; fi
    if [ -n "$max_used" ] && [ "$peak_used" -gt "$max_used" ]; then verdict=cpu; fi
    echo "gpu VRAM free low ${low_free} MB (min ${min_free}), used peak ${peak_used} MB (max ${max_used:-off}), util peak ${peak_util}% (max ${max_util:-off}) over ${samples} samples, compute apps [${apps}] -> ${verdict}"
    [ "$verdict" = gpu ]
}

# EMBED_GPU_LAYERS with auto resolved; the reason goes to stderr (the
# service log).
gpu_layers() {
    case "${EMBED_GPU_LAYERS:-0}" in
        auto)
            if [ "$(uname -s)/$(uname -m)" = Darwin/arm64 ]; then
                echo "run-embedder: gpu layers auto: Apple silicon -> 99 (Metal)" >&2
                echo 99
            elif why=$(gpu_free); then
                echo "run-embedder: gpu layers auto: $why -> 99" >&2
                echo 99
            else
                echo "run-embedder: gpu layers auto: $why -> 0" >&2
                echo 0
            fi
            ;;
        *) echo "${EMBED_GPU_LAYERS:-0}" ;;
    esac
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
        layers=$(gpu_layers)
        # shellcheck disable=SC2086
        exec "$bin" -m "$EMBED_MODEL" $LLAMA_FLAGS \
            -ngl "$layers" -t "${EMBED_THREADS:-$(cpu_count)}" \
            --host 127.0.0.1 --port "${EMBED_PORT:-8080}"
        ;;
    gpu)
        gpu_free
        ;;
    *)
        echo "usage: $0 [fetch|env|start|gpu]" >&2
        exit 2
        ;;
esac
