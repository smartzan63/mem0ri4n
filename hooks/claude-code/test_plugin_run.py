#!/usr/bin/env python3
"""Checks for the shared Claude Code and Codex plugin: plugin/scripts/run.sh
and the plugin JSON files. Plain asserts, no pytest dep. `claude plugin
validate` is the authoritative manifest check; this one runs without
Claude Code.

Run: python3 hooks/claude-code/test_plugin_run.py
"""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
PLUGIN = os.path.join(ROOT, "plugin")
LAUNCHER = os.path.join(PLUGIN, "scripts", "run.sh")

fails = []


def check(name, cond):
    if cond:
        print(f"  ok   {name}")
    else:
        print(f"  FAIL {name}")
        fails.append(name)


STUB = """#!/bin/sh
{ echo "ARG=$1"
  echo "ARGS=$*"
  echo "URL=${MEM0RI4N_URL-<unset>}"
  echo "KEY=${MEM0RI4N_KEY-<unset>}"
  echo "SCOPES=${MEM0RI4N_TOOLS_SCOPES-<unset>}"
  echo "MODE=${MEM0RI4N_MODE-<unset>}"
  echo "TURL=${MEM0RI4N_TEAM_URL-<unset>}"
  echo "TKEY=${MEM0RI4N_TEAM_KEY-<unset>}"
  echo "LABEL=${MEM0RI4N_TEAM_LABEL-<unset>}"
  echo "STDIN=$(cat)"; } > "$STUB_OUT"
"""


def run(tmp, env_extra, arg="prompt", stub_dir=None):
    """Run the launcher with a clean env. Returns (exit, stdout, stub dump)."""
    out = os.path.join(tmp, "stub.out")
    if os.path.exists(out):
        os.replace(out, out + ".old")
    path = "/usr/bin:/bin"
    if stub_dir:
        path = stub_dir + ":" + path
    env = {
        "PATH": path,
        "HOME": tmp,
        "STUB_OUT": out,
        "MEM0RI4N_STATE_DIR": os.path.join(tmp, "state"),
    }
    env.update(env_extra)
    p = subprocess.run(
        ["bash", LAUNCHER, arg],
        check=False,
        input=b'{"session_id":"s1"}',
        env=env,
        capture_output=True,
        timeout=15,
    )
    dump = {}
    if os.path.exists(out):
        with open(out) as fh:
            lines = fh.read().splitlines()
        for line in lines:
            k, _, v = line.partition("=")
            dump[k] = v
    return p.returncode, p.stdout, dump


def make_stub(d, name="mem0ri4n-recall"):
    os.makedirs(d, exist_ok=True)
    f = os.path.join(d, name)
    with open(f, "w") as h:
        h.write(STUB)
    os.chmod(f, 0o755)
    return d


OPTS = {
    "CLAUDE_PLUGIN_OPTION_SERVER_URL": "http://opt.example:3000/mcp",
    "CLAUDE_PLUGIN_OPTION_API_KEY": "opt-key",
}

with tempfile.TemporaryDirectory() as tmp:
    path_bin = make_stub(os.path.join(tmp, "pathbin"))

    # Pairing.
    code, _, d = run(tmp, OPTS, stub_dir=path_bin)
    check("options only: URL from option", d.get("URL") == OPTS["CLAUDE_PLUGIN_OPTION_SERVER_URL"])
    check("options only: key from option", d.get("KEY") == "opt-key")
    check("hook JSON reaches the binary on stdin", d.get("STDIN") == '{"session_id":"s1"}')
    check("subcommand passed through", d.get("ARG") == "prompt")

    code, _, d = run(
        tmp,
        dict(OPTS, MEM0RI4N_URL="http://env.example/mcp", MEM0RI4N_KEY="env-key"),
        stub_dir=path_bin,
    )
    check("env pair wins: URL", d.get("URL") == "http://env.example/mcp")
    check("env pair wins: key", d.get("KEY") == "env-key")

    code, _, d = run(tmp, dict(OPTS, MEM0RI4N_URL="http://other.example/mcp"), stub_dir=path_bin)
    check(
        "lone env URL ignored: option key never goes to it",
        d.get("URL") == OPTS["CLAUDE_PLUGIN_OPTION_SERVER_URL"] and d.get("KEY") == "opt-key",
    )

    code, _, d = run(tmp, dict(OPTS, MEM0RI4N_KEY="env-key"), stub_dir=path_bin)
    check(
        "lone env key replaced by the option pair",
        d.get("URL") == OPTS["CLAUDE_PLUGIN_OPTION_SERVER_URL"] and d.get("KEY") == "opt-key",
    )

    code, _, d = run(tmp, {"CLAUDE_PLUGIN_OPTION_API_KEY": "opt-key"}, stub_dir=path_bin)
    check(
        "key option without URL: key not sent to the default endpoint",
        d.get("URL") == "<unset>" and d.get("KEY") == "<unset>",
    )

    code, _, d = run(tmp, {}, stub_dir=path_bin)
    check("nothing set: URL and key unset", d.get("URL") == "<unset>" and d.get("KEY") == "<unset>")

    # Scopes.
    code, _, d = run(
        tmp, dict(OPTS, CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES="me,team"), stub_dir=path_bin
    )
    check("scopes option mapped", d.get("SCOPES") == "me,team")
    code, _, d = run(
        tmp,
        dict(OPTS, CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES="me,team", MEM0RI4N_TOOLS_SCOPES="me"),
        stub_dir=path_bin,
    )
    check("scopes env wins", d.get("SCOPES") == "me")
    code, _, d = run(tmp, dict(OPTS, CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES=""), stub_dir=path_bin)
    check("empty scopes option not exported", d.get("SCOPES") == "<unset>")

    # Modes and the team endpoint (no mem0ri4n-connect: mapped in bash).
    TEAM = {
        "CLAUDE_PLUGIN_OPTION_TEAM_URL": "http://team.example/mcp",
        "CLAUDE_PLUGIN_OPTION_TEAM_KEY": "team-key",
    }
    code, _, d = run(tmp, OPTS, stub_dir=path_bin)
    check(
        "default mode personal, no team values",
        d.get("MODE") == "personal" and d.get("TURL") == "<unset>" and d.get("LABEL") == "<unset>",
    )
    code, _, d = run(tmp, dict(OPTS, **TEAM, CLAUDE_PLUGIN_OPTION_MODE="both"), stub_dir=path_bin)
    check(
        "both: personal and team pairs, default label",
        d.get("MODE") == "both"
        and d.get("KEY") == "opt-key"
        and d.get("TURL") == "http://team.example/mcp"
        and d.get("TKEY") == "team-key"
        and d.get("LABEL") == "team",
    )
    code, _, d = run(
        tmp,
        dict(
            OPTS, **TEAM, CLAUDE_PLUGIN_OPTION_MODE="team", CLAUDE_PLUGIN_OPTION_TEAM_LABEL="acme"
        ),
        stub_dir=path_bin,
    )
    check(
        "team: personal pair dropped, label mapped",
        d.get("MODE") == "team"
        and d.get("URL") == "<unset>"
        and d.get("KEY") == "<unset>"
        and d.get("TKEY") == "team-key"
        and d.get("LABEL") == "acme",
    )
    code, _, d = run(
        tmp, dict(OPTS, **TEAM, CLAUDE_PLUGIN_OPTION_MODE="personal"), stub_dir=path_bin
    )
    check("personal: team pair dropped", d.get("TURL") == "<unset>" and d.get("TKEY") == "<unset>")
    code, _, d = run(
        tmp,
        dict(
            OPTS,
            CLAUDE_PLUGIN_OPTION_MODE="both",
            CLAUDE_PLUGIN_OPTION_TEAM_URL="http://team.example/mcp",
        ),
        stub_dir=path_bin,
    )
    check(
        "team URL without key: team pair unset",
        d.get("TURL") == "<unset>" and d.get("TKEY") == "<unset>",
    )
    code, _, d = run(tmp, dict(OPTS, CLAUDE_PLUGIN_OPTION_MODE="auto"), stub_dir=path_bin)
    check("auto without mem0ri4n-connect means personal", d.get("MODE") == "personal")
    code, _, d = run(tmp, dict(OPTS, CLAUDE_PLUGIN_OPTION_MODE="all"), stub_dir=path_bin)
    check("unknown mode falls back to personal", d.get("MODE") == "personal")

    # With mem0ri4n-connect: hooks delegate to `mem0ri4n-connect run`.
    conn_bin = os.path.join(tmp, "connbin")
    make_stub(conn_bin, "mem0ri4n-connect")
    make_stub(conn_bin)
    code, _, d = run(tmp, OPTS, arg="tools", stub_dir=conn_bin)
    check("connect present: hook runs `mem0ri4n-connect run tools`", d.get("ARG") == "run")
    check("no PLUGIN_ROOT: --harness claude", d.get("ARGS") == "run tools --harness claude")
    code, _, d = run(tmp, dict(OPTS, PLUGIN_ROOT=tmp), arg="tools", stub_dir=conn_bin)
    check("PLUGIN_ROOT set (Codex): --harness codex", d.get("ARGS") == "run tools --harness codex")

    def bridge(args, extra=None):
        out = os.path.join(tmp, "stub.out")
        if os.path.exists(out):
            os.remove(out)
        env = {"PATH": conn_bin + ":/usr/bin:/bin", "HOME": tmp, "STUB_OUT": out}
        env.update(extra or {})
        p = subprocess.run(
            ["bash", LAUNCHER, "bridge", *args],
            check=False,
            input=b"",
            env=env,
            capture_output=True,
            timeout=15,
        )
        args_line = ""
        if os.path.exists(out):
            for line in Path(out).read_text().splitlines():
                if line.startswith("ARGS="):
                    args_line = line[5:]
        return p.returncode, args_line

    code, a = bridge(["personal"])
    check("bridge default: --harness claude", code == 0 and a == "bridge personal --harness claude")
    code, a = bridge(["team", "--harness", "codex"])
    check("bridge --harness codex override", code == 0 and a == "bridge team --harness codex")
    code, a = bridge(["personal"], {"PLUGIN_ROOT": tmp})
    check("bridge with PLUGIN_ROOT: --harness codex", a == "bridge personal --harness codex")
    code, a = bridge(["personal", "--harness", "other"])
    check("bridge unknown harness refused", code == 2 and a == "")

    # Bridge without mem0ri4n-connect: fails loudly for the MCP log.
    p = subprocess.run(
        ["bash", LAUNCHER, "bridge", "team"],
        check=False,
        env={"PATH": "/usr/bin:/bin", "HOME": tmp},
        capture_output=True,
        timeout=15,
    )
    check(
        "bridge without mem0ri4n-connect: exit 1 and an install hint",
        p.returncode == 1 and b"mem0ri4n-connect not found" in p.stderr,
    )
    p = subprocess.run(
        ["bash", LAUNCHER, "bridge", "admin"],
        check=False,
        env={"PATH": conn_bin + ":/usr/bin:/bin", "HOME": tmp},
        capture_output=True,
        timeout=15,
    )
    check("bridge side other than personal/team refused", p.returncode == 2)

    # Bad subcommand.
    code, out, d = run(tmp, OPTS, arg="capture", stub_dir=path_bin)
    check("unknown subcommand: exit 0, binary not run", code == 0 and not d and out == b"")

    # Binary in the plugin data folder.
    data = os.path.join(tmp, "data")
    make_stub(os.path.join(data, "bin"))
    code, _, d = run(tmp, dict(OPTS, CLAUDE_PLUGIN_DATA=data + "/"), arg="tools")
    check("binary found in CLAUDE_PLUGIN_DATA/bin", d.get("ARG") == "tools")

    # No binary anywhere: exit 0, no output, one log line.
    log = os.path.join(tmp, "state", "capture.log")
    for i in range(2):
        code, out, d = run(tmp, dict(OPTS, CLAUDE_PLUGIN_DATA=os.path.join(tmp, "nodata")))
        check(f"no binary run {i + 1}: exit 0 and empty stdout", code == 0 and out == b"")
    lines = Path(log).read_text().splitlines() if os.path.exists(log) else []
    check("no binary: logged exactly once", len(lines) == 1 and "not found" in lines[0])


# Plugin JSON files.
def load(rel):
    with open(os.path.join(ROOT, rel)) as f:
        return json.load(f)


market = load(".claude-plugin/marketplace.json")
plugin = load("plugin/.claude-plugin/plugin.json")
codex = load("plugin/.codex-plugin/plugin.json")
codex_mcp = load("plugin/codex-mcp.json")
hooks = load("plugin/hooks/hooks.json")

check(
    "marketplace: name, owner.name, plugins",
    market.get("name") and market.get("owner", {}).get("name") and market.get("plugins"),
)
entry = market["plugins"][0]
check(
    "marketplace entry names the plugin and source ./plugin",
    entry.get("name") == plugin.get("name") and entry.get("source") == "./plugin",
)
check(
    "no .mcp.json in the plugin (Claude Code would load it)",
    not os.path.exists(os.path.join(PLUGIN, ".mcp.json")),
)
check("codex manifest names the plugin", codex.get("name") == plugin.get("name"))
CODEX_PATHS = (
    ("skills", "skills"),
    ("hooks", "hooks/hooks.json"),
    ("mcpServers", "codex-mcp.json"),
)
for key, rel in CODEX_PATHS:
    check(
        f"codex manifest {key} points at {rel}",
        codex.get(key, "").rstrip("/") == "./" + rel and os.path.exists(os.path.join(PLUGIN, rel)),
    )
cservers = codex_mcp.get("mcpServers", {})
check("codex MCP servers mem0ri4n, mem0ri4n-team", set(cservers) == {"mem0ri4n", "mem0ri4n-team"})
for name, side in (("mem0ri4n", "personal"), ("mem0ri4n-team", "team")):
    s = cservers.get(name, {})
    check(
        f"codex {name}: bash scripts/run.sh bridge {side} --harness codex, cwd .",
        s.get("command") == "bash"
        and s.get("args") == ["scripts/run.sh", "bridge", side, "--harness", "codex"]
        and s.get("cwd") == ".",
    )
for skill in ("connect", "memory"):
    text = Path(PLUGIN, "skills", skill, "SKILL.md").read_text()
    check(f"skill {skill} has name {skill}", re.search(rf"^name: {skill}$", text, re.M) is not None)
check("version only in plugin.json", "version" not in entry and plugin.get("version"))

cargo_version = re.search(
    r'^version\s*=\s*"([^"]+)"', Path(ROOT, "Cargo.toml").read_text(), re.M
).group(1)
check("plugin version matches Cargo.toml", plugin.get("version") == cargo_version)
for rel in ("plugin/.codex-plugin/plugin.json", "plugins/opencode/package.json"):
    check(f"{rel} version matches Cargo.toml", load(rel).get("version") == cargo_version)

uc = plugin.get("userConfig", {})
check(
    "userConfig options have type, title, description",
    all({"type", "title", "description"} <= set(v) for v in uc.values()),
)
check("api_key is sensitive", uc.get("api_key", {}).get("sensitive") is True)
refs = set(re.findall(r"\$\{user_config\.(\w+)\}", json.dumps(plugin.get("mcpServers", {}))))
check(f"MCP references declared options: {sorted(refs)}", refs and refs <= set(uc))
check("plugin.json does not name hooks/hooks.json again", "hooks" not in plugin)
check(
    "mode is a picker over auto, personal, both, team; default auto",
    uc.get("mode", {}).get("options") == ["auto", "personal", "both", "team"]
    and uc.get("mode", {}).get("default") == "auto",
)
check("team_key is sensitive", uc.get("team_key", {}).get("sensitive") is True)
servers = plugin.get("mcpServers", {})
check("MCP servers mem0ri4n and mem0ri4n-team", set(servers) == {"mem0ri4n", "mem0ri4n-team"})
for name, side in (("mem0ri4n", "personal"), ("mem0ri4n-team", "team")):
    args = servers.get(name, {}).get("args", [])
    check(f"{name} runs the bridge for {side}", args[-2:] == ["bridge", side])

events = hooks.get("hooks", {})
check(
    f"hook events: {sorted(events)}",
    set(events) == {"SessionStart", "UserPromptSubmit", "PostToolUse", "PostToolUseFailure"},
)
subs = []
for event, groups in events.items():
    for g in groups:
        for h in g["hooks"]:
            cmd = h["command"]
            m = re.search(r'"\$\{CLAUDE_PLUGIN_ROOT\}/([^"]+)"\s+(\S+)$', cmd)
            check(f"{event}: command shape {cmd!r}", m is not None)
            if m:
                check(
                    f"{event}: {m.group(1)} exists",
                    os.path.isfile(os.path.join(PLUGIN, m.group(1))),
                )
                subs.append((event, m.group(2)))
check(
    f"subcommands wired: {sorted(subs)}",
    sorted(subs)
    == sorted(
        [
            ("SessionStart", "session-start"),
            ("UserPromptSubmit", "prompt"),
            ("UserPromptSubmit", "tools"),
            ("PostToolUse", "tools"),  # matcher Bash
            ("PostToolUse", "tools"),  # matcher Read
            ("PostToolUseFailure", "tools"),
        ]
    ),
)
check(
    f"PostToolUse matchers: {[g.get('matcher') for g in events.get('PostToolUse', [])]}",
    sorted(g.get("matcher") for g in events.get("PostToolUse", [])) == ["Bash", "Read"],
)

print()
if fails:
    print(f"{len(fails)} FAILED: {', '.join(fails)}")
    sys.exit(1)
print("all passed")
