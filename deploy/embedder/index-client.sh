#!/usr/bin/env bash
# Disposable index client for mem0ri4n.
#
# Starts llama-server on loopback for one run, embeds the repo's changed
# markdown with `mem0ri4n index-repo --remote`, uploads the rows to the
# server, and always stops the embedder again (EXIT trap, also on failure
# and Ctrl-C). Nothing stays running between runs.
#
# Config: env file at $MEM0RI4N_INDEX_CLIENT_ENV, default
# ~/.config/mem0ri4n/index-client.env (see index-client.env.example).
#
# Many repos: with INDEX_REPOS_CONFIG set, one embedder start runs
# `mem0ri4n index-repos --remote` over that repo list instead; the
# single-repo settings are not needed then.
#
# Triggers: `--trigger commit|session|idle|manual` (or env
# MEM0RI4N_INDEX_TRIGGER, which the git hook and session-start set) is passed
# to index-repos, which skips team entries on member triggers.
#
# Single-flight: one run at a time per user, via a lock under
# ${XDG_STATE_HOME:-~/.local/state}/mem0ri4n (flock, or mkdir where flock is
# missing, as on macOS). A trigger that finds the lock held marks a pending
# file and exits (reason `queued`); the holder runs again when it finds the
# mark after its run, at most 3 runs in a row.
#
# Last line on stdout, always: `index-client: ran|skipped <reason> exit=<n>`.
set -uo pipefail

while [ $# -gt 0 ]; do
    case "$1" in
        --trigger)
            [ $# -ge 2 ] || { printf 'index-client: --trigger needs a value\nindex-client: skipped config exit=2\n'; exit 2; }
            MEM0RI4N_INDEX_TRIGGER=$2
            shift 2
            ;;
        *)
            printf 'index-client: unknown argument %s (only --trigger <t>)\nindex-client: skipped config exit=2\n' "$1"
            exit 2
            ;;
    esac
done
case "${MEM0RI4N_INDEX_TRIGGER:-manual}" in
    commit | session | idle | manual) ;;
    *)
        printf 'index-client: trigger must be commit|session|idle|manual, got %s\nindex-client: skipped config exit=2\n' "$MEM0RI4N_INDEX_TRIGGER"
        exit 2
        ;;
esac
if [ -n "${MEM0RI4N_INDEX_TRIGGER:-}" ]; then
    export MEM0RI4N_INDEX_TRIGGER
fi

if [ -z "${MEM0RI4N_INDEX_CLIENT_LOCKED:-}" ]; then
    state_dir=${XDG_STATE_HOME:-$HOME/.local/state}/mem0ri4n
    lock=$state_dir/index-client.lock
    pending=$state_dir/index-client.pending
    held=""
    if ! mkdir -p "$state_dir" 2>/dev/null; then
        printf 'index-client: cannot create %s\nindex-client: skipped config exit=2\n' "$state_dir"
        exit 2
    fi
    take_lock() {
        if command -v flock >/dev/null 2>&1; then
            exec 9>"$lock" && flock -n 9 && held="flock"
        else
            if mkdir "$lock.d" 2>/dev/null; then
                echo $$ >"$lock.d/pid"
                held="mkdir"
                return 0
            fi
            # A holder killed without cleanup leaves the folder: take it over
            # when its pid is gone.
            owner=$(cat "$lock.d/pid" 2>/dev/null)
            if [ -n "$owner" ] && ! kill -0 "$owner" 2>/dev/null; then
                rm -f "$lock.d/pid"
                rmdir "$lock.d" 2>/dev/null
                mkdir "$lock.d" 2>/dev/null && echo $$ >"$lock.d/pid" && held="mkdir"
            else
                return 1
            fi
        fi
    }
    release_lock() {
        case "$held" in
            flock) flock -u 9; exec 9>&- ;;
            mkdir) rm -f "$lock.d/pid"; rmdir "$lock.d" 2>/dev/null ;;
        esac
        held=""
    }
    trap release_lock EXIT
    if ! take_lock; then
        : >"$pending"
        printf 'index-client: another run holds %s; queued for it\n' "$lock" >&2
        printf 'index-client: skipped queued exit=0\n'
        exit 0
    fi
    runs=0
    while :; do
        runs=$((runs + 1))
        rm -f "$pending"
        # The lock fd stays out of the run: an embedder it starts must not
        # hold the lock after the run ends.
        MEM0RI4N_INDEX_CLIENT_LOCKED=1 bash "$0" 9>&-
        rc=$?
        release_lock
        [ -e "$pending" ] || break
        if [ "$runs" -ge 3 ]; then
            printf 'index-client: still pending after %d runs; left for the next trigger\n' "$runs" >&2
            break
        fi
        # Someone who took the lock in between runs it instead.
        take_lock || break
        printf 'index-client: a trigger arrived during the run; running again\n' >&2
    done
    exit "$rc"
fi

env_file=${MEM0RI4N_INDEX_CLIENT_ENV:-$HOME/.config/mem0ri4n/index-client.env}
outcome=skipped
reason=config
container=""
pid=""
logdir=""

log() { printf 'index-client: %s\n' "$*" >&2; }

# shellcheck disable=SC2329 # false positive: the EXIT trap below calls it
cleanup() {
    rc=$?
    trap - EXIT INT TERM
    if [ -n "$container" ]; then
        log "stopping embedder container $container"
        podman stop -t 5 "$container" >/dev/null 2>&1 || podman rm -f "$container" >/dev/null 2>&1
    fi
    if [ -n "$pid" ]; then
        log "stopping embedder pid $pid"
        kill "$pid" 2>/dev/null
        wait "$pid" 2>/dev/null
    fi
    if [ -n "$logdir" ]; then
        rm -rf "$logdir"
    fi
    printf 'index-client: %s %s exit=%d\n' "$outcome" "$reason" "$rc"
    exit "$rc"
}
trap cleanup EXIT
trap 'reason=interrupted; exit 130' INT
trap 'reason=interrupted; exit 143' TERM

skip() { outcome=skipped; reason=$1; shift; log "skip: $*"; exit 0; }
fail() { reason=$1; shift; log "error: $*"; exit "${FAIL_RC:-2}"; }

if [ ! -r "$env_file" ]; then
    fail config "cannot read env file $env_file (set MEM0RI4N_INDEX_CLIENT_ENV)"
fi
# shellcheck disable=SC1090
. "$env_file"

mode=${MEM0RI4N_INDEX_CLIENT:-auto}
case "$mode" in
    never) skip never "MEM0RI4N_INDEX_CLIENT=never" ;;
    auto | always) ;;
    *) fail config "MEM0RI4N_INDEX_CLIENT must be auto|always|never, got '$mode'" ;;
esac

batch=""
key_envs=MEM0RI4N_INDEX_KEY
if [ -n "${INDEX_REPOS_CONFIG:-}" ]; then
    batch=1
    required="EMBED_MODEL INDEX_SERVER_URL EMBEDDING_MODEL"
    # The key variables the repo list names. A bad list fails here, before
    # the embedder starts; the names are checked shell identifiers.
    if ! key_envs=$("${MEM0RI4N_BIN:-mem0ri4n}" index-repos --config "$INDEX_REPOS_CONFIG" --print-key-envs); then
        fail config "index-repos rejected $INDEX_REPOS_CONFIG (message above)"
    fi
    log "repo list $INDEX_REPOS_CONFIG needs key variables: ${key_envs//$'\n'/ }"
else
    required="EMBED_MODEL INDEX_SERVER_URL INDEX_REPO INDEX_SCOPE INDEX_NAME EMBEDDING_MODEL"
fi
for v in $required $key_envs; do
    if [ -z "${!v:-}" ]; then
        fail config "set $v in $env_file"
    fi
done
if [ -z "${EMBED_BINARY:-}" ] && [ -z "${EMBED_IMAGE:-}" ]; then
    fail config "set EMBED_IMAGE or EMBED_BINARY in $env_file"
fi

# The check runs before the resource checks and the embedder start, so a
# schedule that fires every few minutes costs one state read per repo when
# idle. It uses the run's embedding settings, so a model mismatch or a
# changed config fingerprint is seen; it never contacts the base URL.
# Exit 4: nothing to do. Exit 5: blocked or failed and nothing stale, so an
# embedder start would only fail again. Exit 0: run only the stale entries.
# Anything else (an older binary) falls through to a run of every entry.
only=()
if [ -n "$batch" ]; then
    checkvars=()
    for v in $key_envs; do
        checkvars+=("$v=${!v}")
    done
    checkdir=$(mktemp -d)
    env -u OPENAI_API_KEY \
        EMBEDDING_PROVIDER=openai-compatible \
        OPENAI_BASE_URL="http://127.0.0.1:9/v1" \
        EMBEDDING_MODEL="$EMBEDDING_MODEL" \
        EMBEDDING_DOC_PREFIX="${EMBEDDING_DOC_PREFIX:-}" \
        ${checkvars[@]+"${checkvars[@]}"} \
        "${MEM0RI4N_BIN:-mem0ri4n}" index-repos --remote "$INDEX_SERVER_URL" \
        --config "$INDEX_REPOS_CONFIG" --check >"$checkdir/check.json"
    check_rc=$?
    # Entries print as `scope`, `name`, `status` first (6-space indent in
    # the pretty JSON); scope and name are checked to need no escaping.
    stale=$(awk '
        /^      "scope": / { s = $2; gsub(/[",]/, "", s) }
        /^      "name": /  { n = $2; gsub(/[",]/, "", n) }
        /^      "status": "stale"/ { print s "/" n }' "$checkdir/check.json")
    rm -f "$checkdir/check.json"
    rmdir "$checkdir"
    case "$check_rc" in
        4) skip current "nothing to index in $INDEX_REPOS_CONFIG (current, other branch or team-skipped)" ;;
        5) skip blocked "entries in $INDEX_REPOS_CONFIG are blocked or failed and none is stale; see the check log above" ;;
        0)
            for label in $stale; do
                only+=(--only "$label")
            done
            log "check exit 0: stale [${stale//$'\n'/ }]; running those"
            ;;
        *) log "check exit $check_rc: running every entry" ;;
    esac
fi

if [ "$mode" = auto ]; then
    min_free=${MIN_FREE_MB:-2048}
    if [ -r /proc/meminfo ]; then
        max_load=${MAX_LOAD:-$(nproc 2>/dev/null || echo 1)}
        free_kb=$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo 2>/dev/null)
        load=$(cut -d' ' -f1 /proc/loadavg 2>/dev/null)
        mem_src="MemAvailable from /proc/meminfo"
    else
        # macOS: free + inactive + speculative + purgeable pages is the memory
        # the kernel hands out without swapping.
        max_load=${MAX_LOAD:-$(sysctl -n hw.ncpu 2>/dev/null || echo 1)}
        free_kb=$(vm_stat 2>/dev/null | awk -v ps="$(sysctl -n hw.pagesize 2>/dev/null)" '
            /^Pages (free|inactive|speculative|purgeable):/ { gsub(/\./, "", $NF); n += $NF; seen = 1 }
            END { if (seen && ps > 0) print int(n * ps / 1024) }')
        load=$(sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}')
        mem_src="vm_stat (free+inactive+speculative+purgeable)"
    fi
    if [ -z "$free_kb" ]; then
        skip memory-unknown "cannot read $mem_src"
    fi
    free_mb=$((free_kb / 1024))
    if [ -z "$load" ]; then
        skip load-unknown "cannot read the 1-minute load average"
    fi
    log "check: MemAvailable ${free_mb} MB (min ${min_free}), load1 ${load} (max ${max_load})"
    if [ "$free_mb" -lt "$min_free" ]; then
        skip low-memory "MemAvailable ${free_mb} MB < MIN_FREE_MB ${min_free}"
    fi
    if awk -v l="$load" -v m="$max_load" 'BEGIN { exit !(l > m) }'; then
        skip high-load "load1 ${load} > MAX_LOAD ${max_load}"
    fi
    # Split on spaces without expanding globs.
    set -f
    # shellcheck disable=SC2086
    set -- ${BUSY_PROCESSES:-}
    set +f
    for name in "$@"; do
        if [ "${#name}" -gt 15 ]; then
            log "warning: '$name' is longer than 15 chars; pgrep -x matches the 15-char process name, so it can never match"
        fi
        if busy=$(pgrep -x -- "$name"); then
            skip "busy:$name" "process '$name' is running (pid $(echo "$busy" | tr '\n' ' '))"
        fi
    done
    log "check: busy processes [${BUSY_PROCESSES:-}] none running"
fi

# GPU or CPU (only with EMBED_GPU_IMAGE and no EMBED_BINARY). The GPU counts
# as free when, over GPU_SAMPLES one-second samples, utilization never goes
# above GPU_MAX_UTIL % and used VRAM never goes above GPU_MAX_USED_MB. Used
# VRAM catches a resident local LLM that sits idle at 0 %; utilization
# catches a game or a render. Not free, or no nvidia-smi: the CPU image runs.
gpu_free() {
    if ! command -v nvidia-smi >/dev/null 2>&1; then
        log "check: gpu nvidia-smi not found -> cpu"
        return 1
    fi
    local max_util=${GPU_MAX_UTIL:-10} max_used=${GPU_MAX_USED_MB:-2048} samples=${GPU_SAMPLES:-3}
    local peak_util=0 peak_used=0 i line util used apps
    for i in $(seq 1 "$samples"); do
        if ! line=$(nvidia-smi --query-gpu=utilization.gpu,memory.used --format=csv,noheader,nounits -i 0 2>&1); then
            log "check: gpu nvidia-smi failed: $line -> cpu"
            return 1
        fi
        util=${line%%,*} used=${line##*,}
        util=${util// /} used=${used// /}
        case "$util$used" in
            '' | *[!0-9]*)
                log "check: gpu unreadable nvidia-smi output '$line' -> cpu"
                return 1
                ;;
        esac
        [ "$util" -gt "$peak_util" ] && peak_util=$util
        [ "$used" -gt "$peak_used" ] && peak_used=$used
        [ "$i" -lt "$samples" ] && sleep 1
    done
    apps=$(nvidia-smi --query-compute-apps=process_name,used_memory --format=csv,noheader 2>/dev/null |
        awk -F', *' '{ n = $1; sub(/.*\//, "", n); printf "%s%s=%s", s, n, $2; s = " " }')
    local verdict=gpu
    if [ "$peak_util" -gt "$max_util" ] || [ "$peak_used" -gt "$max_used" ]; then
        verdict=cpu
    fi
    log "check: gpu util peak ${peak_util}% (max ${max_util}), VRAM used peak ${peak_used} MB (max ${max_used}) over ${samples} samples, compute apps [${apps}] -> ${verdict}"
    [ "$verdict" = gpu ]
}

device=cpu
image=${EMBED_IMAGE:-}
gpu_layers=${EMBED_GPU_LAYERS:-0}
podman_args=${EMBED_PODMAN_ARGS:-}
if [ -n "${EMBED_GPU_IMAGE:-}" ] && [ -z "${EMBED_BINARY:-}" ] && gpu_free; then
    device=gpu
    image=$EMBED_GPU_IMAGE
    gpu_layers=99
    podman_args=${EMBED_GPU_PODMAN_ARGS:-}
fi

outcome=ran
reason=embedder-start-failed
FAIL_RC=1
threads=${EMBED_THREADS:-4}
health_timeout=${EMBED_HEALTH_TIMEOUT:-120}
# -c 8192 -np 4 gives each of the 4 slots 2048 tokens: the limit the
# indexer's 3000-char input budget was measured against.
flags=(--embedding --pooling mean -c 8192 -np 4 -b 2048 -ub 2048 -ngl "$gpu_layers" -t "$threads")

if [ -n "${EMBED_BINARY:-}" ]; then
    port=""
    for _ in $(seq 1 50); do
        p=$((20000 + RANDOM % 20000))
        if ! (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then
            port=$p
            break
        fi
    done
    [ -n "$port" ] || fail embedder-start-failed "no free loopback port found"
    logdir=$(mktemp -d)
    "$EMBED_BINARY" -m "$EMBED_MODEL" "${flags[@]}" --host 127.0.0.1 --port "$port" >"$logdir/embed.log" 2>&1 &
    pid=$!
    log "started $EMBED_BINARY pid $pid on 127.0.0.1:$port"
else
    read -r -a podman_extra <<<"$podman_args"
    container=$(podman run --rm -d --name "mem0ri4n-index-embed-$$" -p 127.0.0.1::8080 \
        ${podman_extra[@]+"${podman_extra[@]}"} -v "$EMBED_MODEL:/model.gguf:ro,Z" "$image" \
        -m /model.gguf "${flags[@]}" --host 0.0.0.0 --port 8080) || {
        container=""
        fail embedder-start-failed "podman run $image failed"
    }
    hostport=$(podman port "$container" 8080/tcp | head -n1)
    port=${hostport##*:}
    [ -n "$port" ] || fail embedder-start-failed "podman port gave no port for $container"
    log "started container ${container:0:12} ($image, $device) on 127.0.0.1:$port"
fi

reason=embedder-unhealthy
deadline=$((SECONDS + health_timeout))
until curl -fsS -o /dev/null "http://127.0.0.1:$port/health" 2>/dev/null; do
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
        tail -n 20 "$logdir/embed.log" >&2
        pid=""
        fail embedder-unhealthy "llama-server exited before it became healthy"
    fi
    if [ -n "$container" ] && [ "$(podman inspect -f '{{.State.Running}}' "$container" 2>/dev/null)" != true ]; then
        container=""
        fail embedder-unhealthy "embedder container exited before it became healthy"
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
        fail embedder-unhealthy "/health not ready after ${health_timeout} s"
    fi
    sleep 1
done
log "embedder healthy after $((SECONDS + health_timeout - deadline)) s"
# llama.cpp falls back to the CPU on its own when the container cannot reach
# the GPU (SELinux label, missing CDI device); the run still works, slower.
if [ "$device" = gpu ] && fallback=$(podman logs "$container" 2>&1 | grep -m1 -E 'no usable GPU|failed to initialize CUDA'); then
    log "warning: GPU embedder runs on the CPU: $fallback"
fi

if [ -n "$batch" ]; then
    args=(index-repos --remote "$INDEX_SERVER_URL" --config "$INDEX_REPOS_CONFIG"
        ${only[@]+"${only[@]}"})
else
    set -f
    # shellcheck disable=SC2086
    set -- ${INDEX_EXCLUDES:-}
    set +f
    args=(index-repo --remote "$INDEX_SERVER_URL" --repo "$INDEX_REPO" --scope "$INDEX_SCOPE"
        --name "$INDEX_NAME" --ref "${INDEX_REF:-origin/main}")
    for g in "$@"; do
        args+=(--exclude "$g")
    done
fi
# The env file is sourced, not exported: pass each key variable the run
# needs, and only those.
keyvars=()
for v in $key_envs; do
    keyvars+=("$v=${!v}")
done
log "running ${MEM0RI4N_BIN:-mem0ri4n} ${args[*]}"
reason=index-failed
logdir=${logdir:-$(mktemp -d)}
env -u OPENAI_API_KEY \
    EMBEDDING_PROVIDER=openai-compatible \
    OPENAI_BASE_URL="http://127.0.0.1:$port/v1" \
    EMBEDDING_MODEL="$EMBEDDING_MODEL" \
    EMBEDDING_DOC_PREFIX="${EMBEDDING_DOC_PREFIX:-}" \
    EMBEDDING_QUERY_PREFIX="${EMBEDDING_QUERY_PREFIX:-}" \
    ${keyvars[@]+"${keyvars[@]}"} \
    "${MEM0RI4N_BIN:-mem0ri4n}" "${args[@]}" | tee "$logdir/report.json"
rc=${PIPESTATUS[0]}
if [ -n "$batch" ]; then
    # index-repos: exit 0 no entry failed, 3 some failed, 1 all failed.
    # stdout is only its JSON report, one "status" per entry.
    case "$rc" in
        0)
            if grep -q '"status": "ok"' "$logdir/report.json"; then
                reason=ok
            else
                reason=skipped
            fi
            ;;
        3) reason=partial ;;
    esac
elif [ "$rc" -eq 0 ]; then
    # The run exits 0 when another holder has the lease; say so.
    if grep -q '"skipped": "skipped: lease held' "$logdir/report.json"; then
        reason=lease-held
    else
        reason=ok
    fi
fi
exit "$rc"
