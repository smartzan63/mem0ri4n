#!/usr/bin/env python3
"""Activity-triggered repo pointers for Claude Code hooks.

One script for UserPromptSubmit, PostToolUse and PostToolUseFailure. It
turns the agent's own activity into a search over the repo index
(`search` with `source: "repo"`) and injects at most MAX_POINTERS short
pointers (path:line, heading, one line). The agent decides whether to open
them; the files stay the source of truth.

Triggers:
- error: a failed Bash call (PostToolUseFailure) searches with the command
  plus the first error lines. Real Claude Code sends failures ONLY as
  PostToolUseFailure with an `error` string ("Exit code 101\\n..."), never
  as PostToolUse.
- first contact: the first use of a program in a Bash command, or the first
  Read of a file, in this session.
- prompt: the user's prompt, unless recall.classify_prompt says it is a
  continuation or synthetic ("go on", "status?", the compact summary).

Filters: novelty (never point at a file already read or already pointed at
this session), a semantic-score threshold, one pointer per file, at most
MAX_POINTERS. Hit score without an LLM judge: a pointer is a hit when the
agent Reads that file within HIT_WINDOW later tool calls; both pointers and
hits go to the JSONL log, so the threshold can be tuned from the hit rate.

Several repos (same in mem0ri4n-recall): a pointer is keyed by
(scope, repo, path). Hits in the local repo (MEM0RI4N_TOOLS_REPO, `name` or
`scope/name`; default the base name of MEM0RI4N_ROOT, else of the cwd)
show as path:line, others as scope/repo:path:line. A Read credits local
pointers only. A state entry without `repo` is local. MEM0RI4N_TOOLS_SCOPES
(comma list) is sent as the search's `scopes`. `local=None` (unknown local
repo) makes every hit local.

Everything above main() is pure: test_recall_tools.py drives it with real captured
hook payloads.
"""
import json
import os
import re
import shlex
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from recall import call, classify_prompt

MAX_POINTERS = 2
POOL = 8
# Semantic floor for a pointer, nomic-embed-text over a markdown repo index.
# Measured on a test set of 34 queries with known answers: when the top hit
# was the right file its semantic score ran 0.648-0.817, when it was wrong
# 0.703-0.770. At 0.75 the top hit was right 11 times and wrong once; at 0.70
# right 17, wrong 10. Pointers must be high precision, so 0.75. Re-measure
# after a reembed or a model change, and tune from the logged hit rate.
MIN_SEM = float(os.environ.get("MEM0RI4N_TOOLS_MIN_SEM", "0.75"))
HIT_WINDOW = 5
SNIPPET_CHARS = 90
QUERY_CHARS = 400
# Programs too generic to say anything about the task.
TRIVIAL_PROGRAMS = {
    "ls", "cat", "echo", "cd", "pwd", "head", "tail", "grep", "rg", "find",
    "sed", "awk", "wc", "sort", "uniq", "date", "true", "false", "test",
    "mkdir", "cp", "mv", "touch", "which", "env", "export", "sleep", "printf",
    "xargs", "tr", "cut", "diff", "less", "python3", "python", "bash", "sh",
    "git", "timeout", "sudo", "nohup", "tee", "jq", "file", "stat", "du", "df",
}
ENV_ASSIGN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
EXIT_LINE = re.compile(r"^Exit code \d+\s*$")


def new_state():
    return {"step": 0, "read": [], "programs": [], "pointed": []}


SEPARATORS = {"|", "||", "&&", ";", "&", "(", ")", ";;", "|&"}
# Shell words after which the next word is still a program.
KEYWORDS = {"if", "then", "else", "elif", "fi", "do", "done", "while", "until",
            "!", "time", "{", "}", "esac"}
LIST_KEYWORDS = {"for", "case", "select"}


def programs_in(command):
    """Program names that start each simple command in a shell line.

    Quote-aware: a `|` inside a quoted grep pattern (`"a\\|b"`) is not a
    pipe. Splitting on `|` before quoting made words of the pattern look like
    programs and fired first-contact triggers on plain grep pipelines. A
    redirection operator consumes its target, so `2>/dev/null` names no
    program. A heredoc body (`<<'EOF'` up to the line `EOF`) is data, not
    commands: reading it line by line made Python or commit-message text
    look like programs. A line with unbalanced quotes yields only its first
    word.
    """
    out = []
    heredocs = []  # pending (delimiter, strip_tabs), in order of appearance
    for line in (command or "").splitlines():
        if heredocs:
            delim, strip_tabs = heredocs[0]
            if (line.lstrip("\t") if strip_tabs else line) == delim:
                heredocs.pop(0)
            continue
        lex = shlex.shlex(line, posix=True, punctuation_chars=True)
        lex.whitespace_split = True
        try:
            toks = list(lex)
        except ValueError:
            toks = line.split()[:1]
        for i, t in enumerate(toks[:-1]):
            if t.endswith("<<") and not t.endswith("<<<"):
                word = toks[i + 1]
                heredocs.append((word[1:], True) if word.startswith("-")
                                else (word, False))
        expect, skip = True, False
        for t in toks:
            punct = bool(t) and set(t) <= set("();<>|&")
            if t in SEPARATORS or (punct and not set(t) & set("<>")):
                expect, skip = True, False  # `);` and friends come as one token
                continue
            if punct:  # a redirection: its next word is the target
                skip = True
                continue
            if skip:
                skip = False
                continue
            if expect:
                if ENV_ASSIGN.match(t) or t in KEYWORDS:
                    continue
                if t in LIST_KEYWORDS:  # `for i in ...`: words, not programs
                    expect = False
                    continue
                name = os.path.basename(t)
                if name and name not in out:
                    out.append(name)
                expect = False
    return out


def rel_path(path, cwd):
    if path and cwd and path.startswith(cwd.rstrip("/") + "/"):
        return path[len(cwd.rstrip("/")) + 1:]
    return path or ""


def error_text(err):
    """The informative lines of a PostToolUseFailure `error`."""
    lines = [ln for ln in (err or "").splitlines()
             if ln.strip() and not EXIT_LINE.match(ln)]
    return " ".join(" ".join(lines[:3]).split())


def extract_trigger(payload, state):
    """-> (trigger, query) or None. Does not mutate state."""
    event = payload.get("hook_event_name")
    tool = payload.get("tool_name")
    ti = payload.get("tool_input") or {}
    if event == "UserPromptSubmit":
        prompt = payload.get("prompt") or ""
        if classify_prompt(prompt) != "specific":
            return None
        return "prompt", " ".join(prompt.split())[:QUERY_CHARS]
    if event == "PostToolUseFailure" and tool == "Bash":
        if payload.get("is_interrupt"):
            return None
        err = error_text(payload.get("error"))
        cmd = " ".join((ti.get("command") or "").split())
        if not (cmd or err):
            return None
        return "error", f"{cmd} {err}".strip()[:QUERY_CHARS]
    if event == "PostToolUse" and tool == "Bash":
        fresh = [p for p in programs_in(ti.get("command"))
                 if p not in TRIVIAL_PROGRAMS and p not in state["programs"]]
        if not fresh:
            return None
        cmd = " ".join((ti.get("command") or "").split())
        return "first_contact", cmd[:QUERY_CHARS]
    if event == "PostToolUse" and tool == "Read":
        rel = rel_path(ti.get("file_path"), payload.get("cwd"))
        if not rel or rel in state["read"]:
            return None
        words = re.sub(r"[/_.\-]+", " ", re.sub(r"\.md$", "", rel))
        return "first_contact", f"{rel} {words}"[:QUERY_CHARS]
    return None


def parse_local(raw):
    """MEM0RI4N_TOOLS_REPO, `name` or `scope/name` -> (scope, repo)."""
    raw = (raw or "").strip()
    if "/" in raw:
        scope, repo = raw.split("/", 1)
        return scope or None, repo or None
    return None, raw or None


def local_from_dir(d):
    """(None, base name of d), trailing slashes stripped first."""
    return None, os.path.basename((d or "").rstrip("/")) or None


def owns(local, hit):
    """Is this hit in the local repo? No `repo` (older server): yes."""
    if local is None or local[1] is None:
        return True
    repo = hit.get("repo")
    if not isinstance(repo, str) or not repo:
        return True
    if repo != local[1]:
        return False
    scope = hit.get("scope")
    return local[0] is None or not isinstance(scope, str) or scope == local[0]


def remote_key(scope, repo, path):
    # NUL never occurs in a path.
    def s(v):
        return v if isinstance(v, str) else ""
    return f"{s(scope)}\0{s(repo)}\0{s(path)}"


def hit_key(hit, local):
    path = hit.get("path") or ""
    if owns(local, hit):
        return path
    return remote_key(hit.get("scope"), hit.get("repo"), path)


def pointed_key(p):
    """A state entry without `repo` is local."""
    if p.get("repo"):
        return remote_key(p.get("scope"), p["repo"], p["path"])
    return p["path"]


def observe(payload, state):
    """Advance state for one hook call; returns hit records (pure)."""
    hits = []
    event = payload.get("hook_event_name")
    tool = payload.get("tool_name")
    ti = payload.get("tool_input") or {}
    if event in ("PostToolUse", "PostToolUseFailure"):
        state["step"] += 1
    if event == "PostToolUse" and tool == "Read":
        rel = rel_path(ti.get("file_path"), payload.get("cwd"))
        for p in state["pointed"]:
            # A Read is of a local file: it credits local pointers only.
            if (p["path"] == rel and not p.get("repo") and not p.get("hit")
                    and state["step"] - p["step"] <= HIT_WINDOW):
                p["hit"] = True
                hits.append({"path": rel, "cue": p["cue"],
                             "pointed_step": p["step"], "step": state["step"],
                             "score": p.get("score")})
        if rel and rel not in state["read"]:
            state["read"].append(rel)
    if event == "PostToolUse" and tool == "Bash":
        for p in programs_in(ti.get("command")):
            if p not in state["programs"]:
                state["programs"].append(p)
    return hits


def select(results, state, min_sem=MIN_SEM, limit=MAX_POINTERS, local=None):
    """-> (picked, dropped) where dropped carries (path, reason)."""
    picked, dropped, seen = [], [], set()
    already = set(state["read"]) | {pointed_key(p) for p in state["pointed"]}
    for r in sorted(results, key=lambda r: -(r.get("score") or 0)):
        path = r.get("path") or ""
        key = hit_key(r, local)
        if (r.get("semantic_score") or 0) < min_sem:
            reason = "below_threshold"
        elif key in already:
            reason = "novelty"
        elif key in seen:
            reason = "same_file"
        elif len(picked) >= limit:
            reason = "over_limit"
        else:
            picked.append(r)
            seen.add(key)
            continue
        dropped.append({"path": path, "reason": reason,
                        "sem": round(r.get("semantic_score") or 0, 3)})
    return picked, dropped


def render(picked, local=None):
    if not picked:
        return None
    lines = ["mem0ri4n repo pointers (open the file if relevant; text may be stale):"]
    for r in picked:
        head = " > ".join((r.get("heading_path") or "").split(" > ")[1:]) or ""
        snip = " ".join((r.get("snippet") or "").split())[:SNIPPET_CHARS]
        where = f"{r.get('path')}:{r.get('start_line') or 1}"
        if not owns(local, r):
            scope, repo = r.get("scope") or "", r.get("repo") or ""
            where = f"{scope + '/' if scope else ''}{repo}:{where}"
        lines.append(f"- {where}" + (f" ({head})" if head else "") +
                     (f": {snip}" if snip else ""))
    return "\n".join(lines)


def remember(picked, state, trigger, local=None):
    for r in picked:
        entry = {"path": r.get("path")}
        # Only a pointer into another repo carries scope and repo.
        if not owns(local, r):
            entry["scope"] = r.get("scope") or ""
            entry["repo"] = r.get("repo")
        entry.update({"step": state["step"], "cue": trigger,
                      "score": round(r.get("semantic_score") or 0, 3)})
        state["pointed"].append(entry)


def local_repo(payload):
    """The local repo for one hook call."""
    raw = os.environ.get("MEM0RI4N_TOOLS_REPO")
    if raw:
        return parse_local(raw)
    return local_from_dir(os.environ.get("MEM0RI4N_ROOT") or payload.get("cwd"))


def parse_scopes(raw):
    """MEM0RI4N_TOOLS_SCOPES: comma list, whitespace trimmed, empties dropped."""
    return [s.strip() for s in (raw or "").split(",") if s.strip()]


# ---------------------------------------------------------------- side effects

def state_dir():
    return os.environ.get("MEM0RI4N_TOOLS_DIR") or os.path.join(
        os.path.expanduser("~"), ".cache", "mem0ri4n-recall")


def load_state(session):
    try:
        with open(os.path.join(state_dir(), f"{session}.json")) as f:
            return json.load(f)
    except (OSError, ValueError):
        return new_state()


def save_state(session, state):
    os.makedirs(state_dir(), exist_ok=True)
    tmp = os.path.join(state_dir(), f"{session}.json.tmp")
    with open(tmp, "w") as f:
        json.dump(state, f)
    os.replace(tmp, os.path.join(state_dir(), f"{session}.json"))


def log(record):
    os.makedirs(state_dir(), exist_ok=True)
    record["ts"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    with open(os.path.join(state_dir(), "tools.jsonl"), "a") as f:
        f.write(json.dumps(record, ensure_ascii=False) + "\n")


def main(payload):
    session = re.sub(r"[^A-Za-z0-9_-]", "", payload.get("session_id") or "nosession")
    event = payload.get("hook_event_name")
    state = load_state(session)
    local = local_repo(payload)
    trigger = extract_trigger(payload, state)
    for h in observe(payload, state):
        log({"event": "hit", "session": session, **h})
    block = None
    if trigger and os.environ.get("MEM0RI4N_KEY"):
        url = os.environ.get("MEM0RI4N_URL", "http://127.0.0.1:3000/mcp")
        t0 = time.time()
        try:
            args = {"query": trigger[1], "source": "repo", "limit": POOL,
                    "min_similarity": 0}
            scopes = parse_scopes(os.environ.get("MEM0RI4N_TOOLS_SCOPES"))
            if scopes:
                args["scopes"] = scopes
            out = call(url, "search", args)
            results = out.get("results", [])
        except Exception as e:  # noqa: BLE001  never break the session
            log({"event": "error", "session": session, "cue": trigger[0],
                 "error": f"{type(e).__name__}: {e}"[:200]})
            results = None
        if results is not None:
            picked, dropped = select(results, state, local=local)
            remember(picked, state, trigger[0], local)
            block = render(picked, local)
            log({"event": "cue", "session": session, "hook": event,
                 "cue": trigger[0], "step": state["step"], "query": trigger[1][:200],
                 "ms": int((time.time() - t0) * 1000),
                 "shown": [{"path": r.get("path"), "line": r.get("start_line"),
                            "sem": round(r.get("semantic_score") or 0, 3)}
                           for r in picked],
                 "dropped": dropped})
    save_state(session, state)
    return event, block


if __name__ == "__main__":
    try:
        evt, out = main(json.load(sys.stdin))
    except Exception:  # noqa: BLE001
        sys.exit(0)
    if out:
        print(json.dumps({"hookSpecificOutput": {"hookEventName": evt,
                                                 "additionalContext": out}}))
    sys.exit(0)
