#!/usr/bin/env bash
# Launcher for the mem0ri4n plugin, shared by Claude Code and Codex: the
# hooks in hooks/hooks.json, the MCP servers in .claude-plugin/plugin.json
# (Claude Code) and codex-mcp.json (Codex), and the connect skill.
# Usage: run.sh <session-start|prompt|tools>             hook JSON on stdin
#        run.sh bridge <personal|team> [--harness H]     stdio MCP server
#        run.sh connect|status [--file F]                connect page, summary
#
# Harness: codex when PLUGIN_ROOT is set (Codex sets it for hooks, Claude
# Code does not), else claude. Codex does not set it for MCP servers, so
# codex-mcp.json passes --harness codex to the bridge.
#
# Settings: the Claude Code plugin options arrive as
# CLAUDE_PLUGIN_OPTION_<NAME> (MODE, SERVER_URL, API_KEY, TEAM_URL,
# TEAM_KEY, TEAM_LABEL, TOOLS_SCOPES). Keys saved by the connect page live
# in ~/.config/mem0ri4n/claude.env for Claude Code and
# ~/.config/mem0ri4n/codex.env for Codex (mode 600). Each endpoint's URL and key resolve as a pair from one source: the
# environment (MEM0RI4N_URL + MEM0RI4N_KEY, MEM0RI4N_TEAM_URL +
# MEM0RI4N_TEAM_KEY), else the options, else the connect file. A lone
# override never sends a configured key to another endpoint.
#
# Binaries: mem0ri4n-connect and mem0ri4n-recall from PATH, else from
# $CLAUDE_PLUGIN_DATA/bin (both harnesses set it for hooks; Codex MCP
# servers get only PATH). Hooks go through mem0ri4n-connect when it is
# there (it also reads the connect file); without it the options are mapped
# here. Without mem0ri4n-recall a hook logs once, prints nothing and exits
# 0: a hook never breaks a session.
set -u

harness=claude
if [ -n "${PLUGIN_ROOT:-}" ]; then harness=codex; fi

find_bin() {
    local b
    b=$(command -v "$1" 2>/dev/null) && { printf '%s' "$b"; return 0; }
    if [ -n "${CLAUDE_PLUGIN_DATA:-}" ] && [ -x "${CLAUDE_PLUGIN_DATA%/}/bin/$1" ]; then
        printf '%s' "${CLAUDE_PLUGIN_DATA%/}/bin/$1"
        return 0
    fi
    return 1
}

missing_connect() {
    printf 'mem0ri4n: mem0ri4n-connect not found on PATH or in %s/bin. Install it with: cargo install --locked --path <mem0ri4n checkout> --bin mem0ri4n-connect --bin mem0ri4n-recall\n' \
        "${CLAUDE_PLUGIN_DATA:-<plugin data>}" >&2
    exit 1
}

case "${1:-}" in
    session-start|prompt|tools) : ;;
    bridge)
        case "${2:-}" in personal|team) : ;; *) exit 2 ;; esac
        case "${3:-}" in
            --harness) case "${4:-}" in claude|codex) harness=$4 ;; *) exit 2 ;; esac ;;
            "") : ;;
            *) exit 2 ;;
        esac
        CONNECT=$(find_bin mem0ri4n-connect) || missing_connect
        exec "$CONNECT" bridge "$2" --harness "$harness" ;;
    connect|status)
        CONNECT=$(find_bin mem0ri4n-connect) || missing_connect
        case "${2:-}" in
            --file) [ -n "${3:-}" ] || exit 2; exec "$CONNECT" "$1" --harness "$harness" --file "$3" ;;
            "") exec "$CONNECT" "$1" --harness "$harness" ;;
            *) exit 2 ;;
        esac ;;
    *) exit 0 ;;
esac

if [ -z "${MEM0RI4N_TOOLS_SCOPES:-}" ] && [ -n "${CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES:-}" ]; then
    export MEM0RI4N_TOOLS_SCOPES="$CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES"
fi

BIN=$(find_bin mem0ri4n-recall) || BIN=""
if [ -z "$BIN" ]; then
    STATE="${MEM0RI4N_STATE_DIR:-${HOME:-/tmp}/.local/share/mem0ri4n}"
    if [ ! -e "$STATE/plugin-no-binary" ]; then
        mkdir -p "$STATE" 2>/dev/null
        : > "$STATE/plugin-no-binary" 2>/dev/null
        printf '%s plugin: mem0ri4n-recall not found on PATH or in %s/bin, hooks do nothing\n' \
            "$(date '+%Y-%m-%d %H:%M:%S')" "${CLAUDE_PLUGIN_DATA:-<plugin data>}" \
            >> "${MEM0RI4N_LOG:-$STATE/capture.log}" 2>/dev/null
    fi
    exit 0
fi

if CONNECT=$(find_bin mem0ri4n-connect); then
    PATH="$(dirname "$BIN"):$PATH" exec "$CONNECT" run "$1" --harness "$harness"
fi

# No mem0ri4n-connect: map the options here (the connect file is not read).
# pair <url var> <key var> <url option> <key option>
pair() {
    local u="${!1:-}" k="${!2:-}"
    if [ -n "$u" ] && [ -n "$k" ]; then return 0; fi
    u="${!3:-}"; k="${!4:-}"
    if [ -n "$u" ] && [ -n "$k" ]; then
        printf -v "$1" '%s' "$u"; printf -v "$2" '%s' "$k"
        export "${1?}" "${2?}"
    else
        unset "$1" "$2"
    fi
}
pair MEM0RI4N_URL MEM0RI4N_KEY CLAUDE_PLUGIN_OPTION_SERVER_URL CLAUDE_PLUGIN_OPTION_API_KEY
pair MEM0RI4N_TEAM_URL MEM0RI4N_TEAM_KEY CLAUDE_PLUGIN_OPTION_TEAM_URL CLAUDE_PLUGIN_OPTION_TEAM_KEY

MEM0RI4N_MODE="${MEM0RI4N_MODE:-${CLAUDE_PLUGIN_OPTION_MODE:-personal}}"
case "$MEM0RI4N_MODE" in personal|both|team) : ;; *) MEM0RI4N_MODE=personal ;; esac
export MEM0RI4N_MODE
case "$MEM0RI4N_MODE" in
    personal) unset MEM0RI4N_TEAM_URL MEM0RI4N_TEAM_KEY MEM0RI4N_TEAM_LABEL ;;
    team) unset MEM0RI4N_URL MEM0RI4N_KEY ;;
esac
if [ "$MEM0RI4N_MODE" != personal ]; then
    export MEM0RI4N_TEAM_LABEL="${MEM0RI4N_TEAM_LABEL:-${CLAUDE_PLUGIN_OPTION_TEAM_LABEL:-team}}"
fi

exec "$BIN" "$1"
