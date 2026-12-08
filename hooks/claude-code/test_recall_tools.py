#!/usr/bin/env python3
"""Tests for recall_tools.py, driven by Claude Code 2.1.325 hook payloads.

fixtures/tools-payloads.jsonl follows the field names and shapes of real hook
stdin (SessionStart, UserPromptSubmit, PreToolUse, PostToolUse and
PostToolUseFailure); ids, paths, timings and contents are invented.
fixtures/tools-search-repo.json is a synthetic `search source=repo` response
over an invented docs repo, with the fields a real response has.

Run: python3 hooks/claude-code/test_recall_tools.py
"""

import copy
import json
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import recall_tools  # noqa: E402

fails = []


def check(name, cond):
    print(f"  {'ok  ' if cond else 'FAIL'} {name}")
    if not cond:
        fails.append(name)


with open(os.path.join(HERE, "fixtures", "tools-payloads.jsonl")) as fh:
    PAYLOADS = [json.loads(ln) for ln in fh]


def first(event, tool=None, pred=lambda p: True):
    for p in PAYLOADS:
        if (
            p["hook_event_name"] == event
            and (tool is None or p.get("tool_name") == tool)
            and pred(p)
        ):
            return copy.deepcopy(p)
    raise LookupError(event, tool)


def search_results():
    with open(os.path.join(HERE, "fixtures", "tools-search-repo.json")) as f:
        return json.load(f)["results"]


print("trigger extraction from hook payloads")
st = recall_tools.new_state()
prompt = first("UserPromptSubmit")
c = recall_tools.extract_trigger(prompt, st)
check("specific prompt gives a prompt trigger", c is not None and c[0] == "prompt")

short = copy.deepcopy(prompt)
short["prompt"] = "go on"
check("continuation prompt gives no trigger", recall_tools.extract_trigger(short, st) is None)
synthetic = copy.deepcopy(prompt)
synthetic["prompt"] = (
    "This session is being continued from a previous conversation that ran out of context. " * 3
)
check(
    "compact summary prompt gives no trigger", recall_tools.extract_trigger(synthetic, st) is None
)

cargo = first("PostToolUseFailure", "Bash", lambda p: "cargo" in p["tool_input"]["command"])
c = recall_tools.extract_trigger(cargo, st)
check("failed cargo gives an error trigger", c is not None and c[0] == "error")
check(
    "error trigger carries command and error text",
    "cargo build" in c[1] and "manifest path" in c[1],
)
check("error trigger drops the 'Exit code N' line", "Exit code" not in c[1])

gradle = first("PostToolUseFailure", "Bash", lambda p: "gradle" in p["tool_input"]["command"])
c = recall_tools.extract_trigger(gradle, st)
check("command not found gives an error trigger", c is not None and "command not found" in c[1])
interrupted = copy.deepcopy(gradle)
interrupted["is_interrupt"] = True
check("an interrupted call gives no trigger", recall_tools.extract_trigger(interrupted, st) is None)

read = first("PostToolUse", "Read")
c = recall_tools.extract_trigger(read, st)
check(
    "first Read gives a first-contact trigger with the relative path",
    c is not None and c[0] == "first_contact" and c[1].startswith("docs/notes.md"),
)
recall_tools.observe(read, st)
check(
    "second Read of the same file gives no trigger", recall_tools.extract_trigger(read, st) is None
)

ls = first("PostToolUse", "Bash", lambda p: p["tool_input"]["command"].startswith("ls"))
check("trivial program (ls) gives no trigger", recall_tools.extract_trigger(ls, st) is None)
# Commands (fixtures/tools-bash-commands.json): invented, shaped like real
# session commands (pipelines, quoted patterns, heredocs); the expected
# program lists were written by reading each command, not by running recall_tools.py.
with open(os.path.join(HERE, "fixtures", "tools-bash-commands.json")) as fh:
    COMMANDS = json.load(fh)
for i, o in enumerate(COMMANDS):
    check(
        f"programs_in command {i} ({o['source']})",
        recall_tools.programs_in(o["command"]) == o["expected_programs"],
    )


def as_bash(command):
    p = copy.deepcopy(ls)
    p["tool_input"]["command"] = command
    return p


for i in (0, 1, 2):
    check(
        f"grep pipeline with a quoted '\\|' pattern (command {i}) gives no trigger",
        recall_tools.extract_trigger(as_bash(COMMANDS[i]["command"]), recall_tools.new_state())
        is None,
    )
tool_cmd = as_bash(COMMANDS[3]["command"])
c = recall_tools.extract_trigger(tool_cmd, st)
check(
    "first use of an unknown program (devbox) gives a first-contact trigger",
    c is not None and c[0] == "first_contact",
)
recall_tools.observe(tool_cmd, st)
check(
    "second use of that program gives no trigger",
    recall_tools.extract_trigger(tool_cmd, st) is None,
)
hook_cmd = as_bash(COMMANDS[4]["command"])
recall_tools.observe(hook_cmd, st)
check(
    "env assignments are not taken as the program",
    "session-start.sh" in st["programs"] and not any("=" in p for p in st["programs"]),
)

check(
    "Grep gives no trigger", recall_tools.extract_trigger(first("PostToolUse", "Grep"), st) is None
)
check("PreToolUse gives no trigger", recall_tools.extract_trigger(first("PreToolUse"), st) is None)
check(
    "SessionStart gives no trigger", recall_tools.extract_trigger(first("SessionStart"), st) is None
)

print("selection")
res = search_results()
check(
    "fixture has repo hits with path and start_line",
    len(res) >= 3 and all("path" in r and "start_line" in r for r in res),
)
st = recall_tools.new_state()
picked, dropped = recall_tools.select(res, st, min_sem=0.0)
check("at most two pointers", len(picked) <= recall_tools.MAX_POINTERS)
check("one pointer per file", len({r["path"] for r in picked}) == len(picked))
st["read"].append(picked[0]["path"])
picked2, dropped2 = recall_tools.select(res, st, min_sem=0.0)
check(
    "novelty: an already-read file is never pointed at",
    all(r["path"] != picked[0]["path"] for r in picked2)
    and any(d["reason"] == "novelty" for d in dropped2),
)
picked3, dropped3 = recall_tools.select(res, recall_tools.new_state(), min_sem=1.01)
check(
    "threshold: nothing above it, nothing shown",
    picked3 == [] and all(d["reason"] == "below_threshold" for d in dropped3),
)

print("render")
block = recall_tools.render(picked)
check("render empty is None", recall_tools.render([]) is None)
check(
    "each pointer line is short (about 50 tokens)",
    all(len(ln) <= 220 for ln in block.splitlines()[1:]),
)
check("pointer shows path:line", f"{picked[0]['path']}:{picked[0]['start_line']}" in block)

print("hit logging")
st = recall_tools.new_state()
recall_tools.remember(picked[:1], st, "error")
target = picked[0]["path"]
hit_read = copy.deepcopy(read)
hit_read["tool_input"]["file_path"] = hit_read["cwd"] + "/" + target
hits = recall_tools.observe(hit_read, st)
check(
    "reading a pointed file within the window is a hit",
    len(hits) == 1 and hits[0]["path"] == target and hits[0]["cue"] == "error",
)
check("the same pointer is not counted twice", recall_tools.observe(hit_read, st) == [])
st = recall_tools.new_state()
recall_tools.remember(picked[:1], st, "prompt")
for _ in range(recall_tools.HIT_WINDOW + 1):
    recall_tools.observe(ls, st)
check("a read after the window is not a hit", recall_tools.observe(hit_read, st) == [])

print("several repos")
# The fixture's top hit, copied into a second repo and scope: the same
# path in two repos. Built here; the fixture stays unchanged.
mine = copy.deepcopy(search_results()[0])
mine["scope"] = "me"
team = copy.deepcopy(mine)
team.update({"scope": "team", "repo": "handbook", "score": 0.1})
two = [mine, team]
path = mine["path"]
here = recall_tools.parse_local("demo-docs")
check(
    "parse_local takes scope/name",
    recall_tools.parse_local("me/demo-docs") == ("me", "demo-docs"),
)
check(
    "local_from_dir strips trailing slashes",
    recall_tools.local_from_dir("/work/demo-docs/") == here,
)
check(
    "owns: local repo yes, other repo no, other scope no",
    recall_tools.owns(here, mine)
    and not recall_tools.owns(here, team)
    and not recall_tools.owns(recall_tools.parse_local("team/demo-docs"), mine),
)
picked, dropped = recall_tools.select(two, recall_tools.new_state(), min_sem=0.0, local=here)
check("same path in two repos gives two pointers", len(picked) == 2)
block = recall_tools.render(picked, here)
check(
    "local pointer shows path:line, the other scope/repo:path:line",
    f"\n- {path}:{mine['start_line']}" in block
    and f"\n- team/handbook:{path}:{team['start_line']}" in block,
)
old, _ = recall_tools.select(two, recall_tools.new_state(), min_sem=0.0)
check("unknown local repo: one pointer per path, as before", len(old) == 1)
st = recall_tools.new_state()
recall_tools.remember(picked, st, "error", here)
check(
    "only the remote entry carries scope and repo",
    "repo" not in st["pointed"][0]
    and st["pointed"][1]["repo"] == "handbook"
    and st["pointed"][1]["scope"] == "team",
)
check("both are novelty afterwards", recall_tools.select(two, st, min_sem=0.0, local=here)[0] == [])
path_read = copy.deepcopy(read)
path_read["tool_input"]["file_path"] = path_read["cwd"] + "/" + path
st = recall_tools.new_state()
recall_tools.remember(picked[1:], st, "error", here)
check(
    "a local Read does not credit a remote pointer",
    recall_tools.observe(path_read, st) == []
    and recall_tools.select(two, st, min_sem=0.0, local=here)[0] == [],
)
st = recall_tools.new_state()
recall_tools.observe(path_read, st)
after, _ = recall_tools.select(two, st, min_sem=0.0, local=here)
check("a local Read hides the local hit only", len(after) == 1 and after[0]["repo"] == "handbook")
old_state = {
    "step": 3,
    "read": [],
    "programs": [],
    "pointed": [{"path": path, "step": 1, "cue": "error", "score": 0.8}],
}
left, _ = recall_tools.select(two, old_state, min_sem=0.0, local=here)
check("an old path-only state entry is local", len(left) == 1 and left[0]["repo"] == "handbook")
check(
    "parse_scopes trims and drops empties",
    recall_tools.parse_scopes(" me, team ,,") == ["me", "team"]
    and recall_tools.parse_scopes(None) == [],
)

print("main without a key: no network, state persisted")
with tempfile.TemporaryDirectory() as d:
    os.environ["MEM0RI4N_TOOLS_DIR"] = d
    os.environ.pop("MEM0RI4N_KEY", None)
    evt, out = recall_tools.main(copy.deepcopy(read))
    check("no key means no injection", out is None and evt == "PostToolUse")
    s = recall_tools.load_state("00000000-0000-4000-8000-000000000001")
    check("state file records the read", "docs/notes.md" in s["read"])

print(f"\n{'FAILED: ' + ', '.join(fails) if fails else 'all passed'}")
sys.exit(1 if fails else 0)
