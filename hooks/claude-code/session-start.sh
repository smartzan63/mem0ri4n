#!/usr/bin/env bash
# SessionStart hook: re-arm curated recall. It injects nothing: before any
# prompt exists, recall could only guess from the folder name. Recall happens
# on the first UserPromptSubmit, where the prompt is known (see recall.py and
# capture-prompt.sh).
#
# This hook's only job is to release the per-session recall claim,
# so a resume, clear or /compact re-arms recall for the fresh context.
# stdin: hook JSON with session_id. stdout: always {}. Always exit 0.
set -u
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$DIR/lib.sh"

INPUT=$(cat 2>/dev/null) || true
SESSION=$(printf '%s' "${INPUT:-}" | python3 -c 'import hashlib,json,re,sys; s=str(json.load(sys.stdin).get("session_id","") or ""); print(s if re.fullmatch(r"[A-Za-z0-9_-]{1,128}",s) or not s else "h-"+hashlib.sha256(s.encode()).hexdigest()[:32])' 2>/dev/null) || true
if [ -n "${SESSION:-}" ]; then
    rmdir "$MEM0RI4N_STATE_DIR/recall/$SESSION" 2>/dev/null || true
fi

echo '{}'
exit 0
