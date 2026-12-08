#!/usr/bin/env bash
# UserPromptSubmit hook: two jobs, in this order.
#   1. Curated recall, once per session, claimed atomically.
#   2. Instant capture of prompts that start with "remember:" (capture_rule.py).
#
# stdin: hook JSON with prompt, cwd, session_id.
# stdout: EXACTLY ONE JSON document (the recall injection) or nothing.
# UserPromptSubmit feeds plain stdout to the model as context too, so every
# diagnostic goes to mem0ri4n_log, never to stdout. Always exit 0.
set -u
# Team-only mode (headless agents) is read-only recall with no capture, and
# this shell path knows only the personal endpoint, so it does nothing.
# mem0ri4n-recall prompt serves team recall.
[ "${MEM0RI4N_MODE:-}" = "team" ] && exit 0

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$DIR/lib.sh"

INPUT=$(cat 2>/dev/null) || exit 0

# --- 1. recall -------------------------------------------------------------
# Separate kill switch from capture: disabling one must not disable the other.
BLOCK=""
if [ -z "${MEM0RI4N_RECALL_DISABLE:-}" ]; then
    SESSION=$(printf '%s' "$INPUT" | python3 -c 'import hashlib,json,re,sys; s=str(json.load(sys.stdin).get("session_id","") or ""); print(s if re.fullmatch(r"[A-Za-z0-9_-]{1,128}",s) or not s else "h-"+hashlib.sha256(s.encode()).hexdigest()[:32])' 2>/dev/null)
    if [ -n "$SESSION" ]; then
        CLAIM_DIR="$MEM0RI4N_STATE_DIR/recall"
        mkdir -p "$CLAIM_DIR" 2>/dev/null
        # mkdir is the atomic claim: it fails if the dir already exists, so
        # only the first prompt of a session gets through. A test-then-touch
        # would race. session-start.sh removes it, so a /compact or resume
        # re-arms recall for the fresh context.
        if mkdir "$CLAIM_DIR/$SESSION" 2>/dev/null; then
            BLOCK=$(printf '%s' "$INPUT" | python3 "$DIR/recall.py" 2>/dev/null)
            RC=$?
            # Release ONLY when recall could not run (exit 2). "Ran and found
            # nothing relevant" is a completed recall and must consume the
            # claim: releasing it there makes recall retry on every prompt
            # until something finally scrapes past the gate, which is how a
            # weak match lands mid-session as noise.
            if [ "$RC" -eq 2 ]; then
                rmdir "$CLAIM_DIR/$SESSION" 2>/dev/null || true
                mem0ri4n_log "recall unavailable, claim released for session $SESSION"
            elif [ -n "$BLOCK" ]; then
                mem0ri4n_log "recall injected for session $SESSION"
            else
                mem0ri4n_log "recall found nothing relevant for session $SESSION"
            fi
        fi
        # Prune claims older than 7 days; they accumulate forever otherwise.
        # -mindepth 1 matters: without it the match includes CLAIM_DIR itself
        # and rmdir deletes the claim root whenever it happens to be empty.
        find "$CLAIM_DIR" -mindepth 1 -maxdepth 1 -type d -mtime +7 -exec rmdir {} \; 2>/dev/null || true
    fi
fi

# --- 2. capture ------------------------------------------------------------
if [ -n "${MEM0RI4N_CAPTURE_DISABLE:-}" ]; then
    [ -n "$BLOCK" ] && printf '%s\n' "$BLOCK"
    exit 0
fi

ARGS=$(HOOK_INPUT="$INPUT" HOOK_DIR="$DIR" python3 - <<'PYEOF'
import json, os, re, sys

try:
    hook = json.loads(os.environ.get("HOOK_INPUT", ""))
except Exception:
    sys.exit(0)

if not os.environ.get("MEM0RI4N_KEY"):  # no key, no capture
    sys.exit(0)

cwd = hook.get("cwd", "") or ""

sys.path.insert(0, os.environ["HOOK_DIR"])
from capture_rule import capture_text

text = capture_text(hook.get("prompt", ""))
if text is None:
    sys.exit(0)

print(json.dumps({
    "operation": "create",
    "content": text,
    "category": "insights",
    "tags": ["auto-captured"],
    "metadata": {
        "source": os.environ.get("MEM0RI4N_CAPTURE_SOURCE", "mem0ri4n-capture-claude"),
        "autoCaptured": True,
        "session_id": hook.get("session_id", ""),
        # Feeds recall.py's workspace-affinity factor. Older memories lack
        # it; recall treats absent as neutral.
        "workspace": os.path.basename(cwd) if cwd else "",
    },
}))
PYEOF
) || ARGS=""

if [ -n "$ARGS" ]; then
    RESULT=$(mem0ri4n_call memory "$ARGS")
    if [ -n "$RESULT" ]; then
        # Outcome only: the captured text stays out of the log.
        mem0ri4n_log "capture-prompt stored (${#ARGS} bytes)"
    else
        mem0ri4n_log "capture-prompt post failed (server down?)"
    fi
fi

# Single emission point for the whole hook.
[ -n "$BLOCK" ] && printf '%s\n' "$BLOCK"
exit 0
