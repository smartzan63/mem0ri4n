# shellcheck shell=bash
# Shared helpers for the mem0ri4n Claude Code hooks. Sourced, not executed.
# Everything is fail-silent: server down, curl missing, bad JSON -> empty
# output and success exit, so hooks never break a session.

MEM0RI4N_URL="${MEM0RI4N_URL:-http://127.0.0.1:3000/mcp}"
MEM0RI4N_STATE_DIR="${MEM0RI4N_STATE_DIR:-$HOME/.local/share/mem0ri4n}"
MEM0RI4N_LOG="${MEM0RI4N_LOG:-$MEM0RI4N_STATE_DIR/capture.log}"

# Away mode. Automatic: the hooks decide for themselves whether the real mem0ri4n
# server is reachable, so a laptop leaving its home network needs no manual flag.
# While away every hook no-ops instantly, which keeps sessions fast offline and
# keeps capture content away from whatever foreign device happens to own the
# server's private IP on someone else's network.
#
# Reachability is decided by an identity probe, not by a 200: /health must
# answer with the instance id this client pinned (the server shows it only
# to a request with a valid key, so a second probe sends MEM0RI4N_KEY once
# the keyless one answered like mem0ri4n). The pin is learned on first
# successful probe (trust on first use, so learn it at home) and stored in
# $MEM0RI4N_STATE_DIR/instance-pin. A server that publishes no id falls back
# to a body-shape check.
#
# The verdict is cached in $MEM0RI4N_STATE_DIR/online ("<0|1> <epoch>") for
# MEM0RI4N_ONLINE_TTL seconds, so a probe costs at most one 1s-bounded request per
# TTL per state dir, not one per prompt.
#
# Files, all under $MEM0RI4N_STATE_DIR:
#   away-force      manual override; while it exists the hooks stay away
#   online          cached verdict
#   instance-pin    the trusted server id
MEM0RI4N_ONLINE_TTL="${MEM0RI4N_ONLINE_TTL:-120}"

# Probe /health once. Echoes 1 (this is our server) or 0. Never fails.
mem0ri4n_probe() {
    local body id pin
    body=$(curl -s --max-time 1 "${MEM0RI4N_URL%/mcp}/health" 2>/dev/null) || body=""
    case "$body" in
        *'"status":"ok"'*) : ;;
        *) printf 0; return 0 ;;
    esac
    # The instance id is published only to a request with a valid key. The
    # key goes out only after the keyless answer looked like mem0ri4n, so a
    # foreign device on the address never receives it.
    if [ -n "${MEM0RI4N_KEY:-}" ]; then
        body=$(curl -s --max-time 1 -H "x-api-key: $MEM0RI4N_KEY" "${MEM0RI4N_URL%/mcp}/health" 2>/dev/null) || body=""
        case "$body" in
            *'"status":"ok"'*) : ;;
            *) printf 0; return 0 ;;
        esac
    fi
    id=$(printf '%s' "$body" | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("instance") or "")
except Exception:
    pass
' 2>/dev/null)
    if [ -z "$id" ]; then
        # No key, or a key the server does not know: shape check is all we have.
        mem0ri4n_log "probe: server published no instance id, trusting body shape"
        printf 1
        return 0
    fi
    pin=""
    [ -f "$MEM0RI4N_STATE_DIR/instance-pin" ] \
        && pin=$(cat "$MEM0RI4N_STATE_DIR/instance-pin" 2>/dev/null)
    if [ -z "$pin" ]; then
        mkdir -p "$MEM0RI4N_STATE_DIR" 2>/dev/null
        printf '%s' "$id" > "$MEM0RI4N_STATE_DIR/instance-pin.tmp" 2>/dev/null \
            && mv "$MEM0RI4N_STATE_DIR/instance-pin.tmp" "$MEM0RI4N_STATE_DIR/instance-pin"
        mem0ri4n_log "probe: pinned instance $id (trust on first use)"
        printf 1
        return 0
    fi
    if [ "$pin" != "$id" ]; then
        mem0ri4n_log "probe: instance mismatch (pinned $pin, answered $id), staying away"
        printf 0
        return 0
    fi
    printf 1
}

# Decide online/away, using the cache when it is fresh. Echoes 1 or 0.
mem0ri4n_online() {
    local v ts now verdict prev
    [ -f "$MEM0RI4N_STATE_DIR/away-force" ] && { printf 0; return 0; }
    now=$(date +%s)
    v=""; ts=0
    read -r v ts < "$MEM0RI4N_STATE_DIR/online" 2>/dev/null || { v=""; ts=0; }
    case "$v" in 0|1) : ;; *) v="" ;; esac
    case "$ts" in ''|*[!0-9]*) ts=0 ;; esac
    if [ -n "$v" ] && [ $((now - ts)) -lt "$MEM0RI4N_ONLINE_TTL" ]; then
        printf '%s' "$v"
        return 0
    fi
    prev="$v"
    verdict=$(mem0ri4n_probe)
    mkdir -p "$MEM0RI4N_STATE_DIR" 2>/dev/null
    printf '%s %s\n' "$verdict" "$now" > "$MEM0RI4N_STATE_DIR/online.tmp" 2>/dev/null \
        && mv "$MEM0RI4N_STATE_DIR/online.tmp" "$MEM0RI4N_STATE_DIR/online"
    [ "$verdict" = "0" ] && [ "$prev" != "0" ] && mem0ri4n_log "server unreachable, going away"
    printf '%s' "$verdict"
}

# (the verdict is applied at the bottom, once mem0ri4n_log exists)

mem0ri4n_log() {
    mkdir -p "$MEM0RI4N_STATE_DIR" 2>/dev/null || return 0
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" >> "$MEM0RI4N_LOG" 2>/dev/null || true
}

# mem0ri4n_call <tool> <json-arguments>
# Prints the tool result's content[0].text (a JSON document) on success,
# nothing on any failure. Never exits non-zero.
mem0ri4n_call() {
    local tool="$1" args="$2" payload response
    payload=$(printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"%s","arguments":%s}}' "$tool" "$args")
    # The key decides the scope on the server. No header when unset.
    local auth=()
    [ -n "${MEM0RI4N_KEY:-}" ] && auth=(-H "x-api-key: $MEM0RI4N_KEY")
    response=$(curl -s --max-time 3 -X POST "$MEM0RI4N_URL" \
        -H 'Content-Type: application/json' \
        ${auth[@]+"${auth[@]}"} \
        -d "$payload" 2>/dev/null) || return 0
    [ -n "$response" ] || return 0
    printf '%s' "$response" | python3 -c '
import json, sys
try:
    r = json.load(sys.stdin)
    result = r.get("result") or {}
    if result.get("isError"):
        sys.exit(0)
    print(result["content"][0]["text"])
except Exception:
    pass
' 2>/dev/null || true
}

# Apply the away decision. Last, because the probe logs through mem0ri4n_log.
# shellcheck disable=SC2034 # read by capture-prompt.sh, which sources this file
[ "$(mem0ri4n_online)" = "1" ] || MEM0RI4N_CAPTURE_DISABLE=1
