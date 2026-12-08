#!/bin/sh
# One-command personal mem0ri4n server on this machine: the default
# embedder (llama-server with the pinned model), the server on 127.0.0.1,
# user services that keep both running, and optionally the connect file of
# one harness plugin. Safe to run again: it reuses the key, rewrites only
# what changed, and keeps the lines of server.env it does not manage.
#
#   setup-local.sh [--port N] [--embedder-url URL] [--harness claude|codex|none]
#                  [--connect-file F] [--no-services] [--print]
#   setup-local.sh --uninstall [--print]
#
#   --port N            server port on 127.0.0.1 (default 3000)
#   --embedder-url URL  use an OpenAI-compatible embedder you already run
#                       (its base URL, for example http://127.0.0.1:8080/v1):
#                       no llama-server, no model download, no embedder service
#   --harness H         write the connect file of the claude or codex plugin
#                       (default none): ~/.config/mem0ri4n/<harness>.env
#   --connect-file F    the connect file to write instead
#   --db PATH           use this existing database file (an earlier install);
#                       it is never created, moved, copied or truncated
#   --key-file PATH     adopt the key in this file (the file holds only the
#                       key) instead of the stored or a new one
#   --scope NAME        the scope the key writes and reads (default me; a
#                       rerun keeps the saved one). Other MEM0RI4N_KEYS
#                       entries already in server.env are kept
#   --no-services      write the settings only; print how to start by hand
#   --print             print every file it would write (key hidden), change nothing
#   --uninstall         stop and remove the user services only; keep data and settings
#
# Files: ${XDG_CONFIG_HOME:-~/.config}/mem0ri4n/server.env (mode 600) holds
# the server settings and the raw client key; the database lives in
# ${XDG_DATA_HOME:-~/.local/share}/mem0ri4n/. Services: systemd --user units
# on Linux, launchd agents on macOS. MEM0RI4N_SETUP_WAIT sets how many
# seconds it waits for the server's /health (default 60).
set -eu

usage='Usage: setup-local.sh [--port N] [--embedder-url URL] [--harness claude|codex|none]
                      [--connect-file F] [--db PATH] [--key-file PATH] [--scope NAME]
                      [--no-services] [--print]
       setup-local.sh --uninstall [--print]'

log() { printf 'setup-local: %s\n' "$*"; }
fail() { printf 'setup-local: %s\n' "$*" >&2; exit 1; }
need_value() { [ "$2" -ge 2 ] || { echo "$1 needs a value" >&2; echo "$usage" >&2; exit 2; }; }

here=$(cd "$(dirname "$0")" && pwd)
kit=$here/embedder
port=3000
port_flag=
embedder_url=
harness=none
connect_file=
db_arg=
key_file=
scope=me
scope_flag=
services=yes
print=no
uninstall=no
while [ $# -gt 0 ]; do
    case $1 in
        --port) need_value "$1" $#; port=$2; port_flag=yes; shift ;;
        --embedder-url) need_value "$1" $#; embedder_url=$2; shift ;;
        --harness) need_value "$1" $#; harness=$2; shift ;;
        --connect-file) need_value "$1" $#; connect_file=$2; shift ;;
        --db) need_value "$1" $#; db_arg=$2; shift ;;
        --scope) need_value "$1" $#; scope=$2; scope_flag=yes; shift ;;
        --key-file) need_value "$1" $#; key_file=$2; shift ;;
        --no-services) services=no ;;
        --print) print=yes ;;
        --uninstall) uninstall=yes ;;
        -h|--help) echo "$usage"; exit 0 ;;
        *) echo "$usage" >&2; exit 2 ;;
    esac
    shift
done

case $port in
    ''|*[!0-9]*) fail "--port must be a number, got '$port'" ;;
esac
if [ "$port" -lt 1 ] || [ "$port" -gt 65535 ]; then
    fail "--port must be 1-65535, got $port"
fi
case $harness in
    claude|codex|none) ;;
    *) fail "--harness must be claude, codex or none, got '$harness'" ;;
esac
case $scope in
    *[!a-z0-9-]*|'') fail "--scope must be 1-64 characters of a-z, 0-9 and -, got '$scope'" ;;
esac
[ ${#scope} -le 64 ] || fail "--scope must be at most 64 characters, got ${#scope}"
if [ -n "$embedder_url" ]; then
    case $embedder_url in
        http://*|https://*) ;;
        *) fail "--embedder-url must start with http:// or https://, got '$embedder_url'" ;;
    esac
    case $embedder_url in
        *[!A-Za-z0-9:/._~?=+-]*) fail "--embedder-url has characters this script does not quote: '$embedder_url'" ;;
    esac
fi

# Every path goes unquoted into systemd units, plists and sh files, so allow
# only characters that need no quoting in any of them.
safe_path() {
    case $1 in
        /*) ;;
        *) fail "not an absolute path: '$1'" ;;
    esac
    case $1 in
        *[!A-Za-z0-9/._+@,=-]*) fail "path has characters this script does not quote (spaces, quotes, %, \$): '$1'" ;;
    esac
}

[ -n "${HOME:-}" ] || fail "HOME is not set"
config_base=${XDG_CONFIG_HOME:-$HOME/.config}
config_dir=$config_base/mem0ri4n
data_dir=${XDG_DATA_HOME:-$HOME/.local/share}/mem0ri4n
env_file=$config_dir/server.env
db_path=$data_dir/mem0ri4n.db
unit_dir=$config_base/systemd/user
agent_dir=$HOME/Library/LaunchAgents
mac_log_dir=$HOME/Library/Logs/mem0ri4n
wrapper=$data_dir/run-server.sh
server_label=io.github.mem0ri4n.server
embedder_label=io.github.mem0ri4n.embedder
for p in "$here" "$config_dir" "$data_dir" "$HOME"; do safe_path "$p"; done
# A run without a flag keeps the value an earlier run wrote, so a plain
# rerun never moves a migrated install back to the default database, port
# or embedder. A flag still wins.
saved() { sed -n "s/^$1='\(.*\)'\$/\1/p" "$env_file" | tail -n 1; }
if [ -f "$env_file" ] && [ "$uninstall" = no ]; then
    v=$(saved MEM0RI4N_PORT)
    if [ -z "$port_flag" ] && [ -n "$v" ]; then
        case $v in
            *[!0-9]*) fail "MEM0RI4N_PORT in $env_file is not a number: '$v' (pass --port)" ;;
        esac
        port=$v
        log "port: keeping $port from $env_file"
    fi
    v=$(saved MEM0RI4N_DB_PATH)
    if [ -z "$db_arg" ] && [ -n "$v" ]; then
        safe_path "$v"
        db_path=$v
        log "database: keeping $db_path from $env_file"
    fi
    # Only --embedder-url writes this line quoted; the kit's own is bare.
    v=$(saved OPENAI_BASE_URL)
    if [ -z "$embedder_url" ] && [ -n "$v" ]; then
        embedder_url=$v
        log "embedder: keeping $embedder_url from $env_file"
    fi
fi
if [ -n "$db_arg" ]; then
    safe_path "$db_arg"
    [ -f "$db_arg" ] || fail "--db must name an existing database file, not found: $db_arg"
    db_path=$db_arg
fi
os=$(uname -s)
log "system: $os; settings: $env_file; data: $data_dir"

# New files and folders are private; unit files and plists are opened up
# to 644 one by one below.
umask 077
changed=no

# put <path> <mode> <content>: a function argument, not a command one, so a
# key in it never shows in ps, and no pipe puts `changed` in a subshell.
# Writes through a temp file and a rename, and leaves an identical file
# alone. --print shows the content instead. Sets wrote=yes when the file
# changed on disk.
put() {
    wrote=no
    if [ "$print" = yes ]; then
        printf '\n===== %s (mode %s) =====\n%s\n' "$1" "$2" "$3"
        return 0
    fi
    mkdir -p "$(dirname "$1")"
    put_tmp=$(mktemp "$(dirname "$1")/.setup-local.XXXXXX")
    printf '%s\n' "$3" > "$put_tmp"
    chmod "$2" "$put_tmp"
    if [ -f "$1" ] && cmp -s "$put_tmp" "$1"; then
        rm -f "$put_tmp"
        chmod "$2" "$1"
        log "unchanged: $1 (mode $2)"
        return 0
    fi
    mv -f "$put_tmp" "$1"
    changed=yes
    wrote=yes
    log "wrote $1 (mode $2)"
}

# run <command...>: runs it, or only shows it under --print.
run() {
    if [ "$print" = yes ]; then
        log "would run: $*"
        return 0
    fi
    log "running: $*"
    "$@"
}

remove() {
    if [ ! -e "$1" ]; then
        log "not present: $1"
    elif [ "$print" = yes ]; then
        log "would remove $1"
    else
        rm -f "$1"
        log "removed $1"
    fi
}

if [ "$uninstall" = yes ]; then
    case $os in
        Linux)
            if command -v systemctl >/dev/null 2>&1; then
                run systemctl --user disable --now mem0ri4n.service mem0ri4n-embedder.service \
                    || log "systemctl could not stop the units (already gone?), removing the files anyway"
            else
                log "systemctl not found: no units to stop"
            fi
            remove "$unit_dir/mem0ri4n.service"
            remove "$unit_dir/mem0ri4n-embedder.service"
            if command -v systemctl >/dev/null 2>&1; then
                run systemctl --user daemon-reload || log "daemon-reload failed"
            fi
            ;;
        Darwin)
            uid=$(id -u)
            for label in "$server_label" "$embedder_label"; do
                run launchctl bootout "gui/$uid/$label" || log "$label was not loaded"
                remove "$agent_dir/$label.plist"
            done
            remove "$wrapper"
            ;;
        *) log "no service support for $os: nothing to remove" ;;
    esac
    log "kept: settings and key in $env_file, the database and model in $data_dir, every connect file"
    exit 0
fi

# 1. The binaries.
find_bin() {
    if command -v "$1" >/dev/null 2>&1; then
        command -v "$1"
    elif [ -x "$HOME/.local/bin/$1" ]; then
        printf '%s\n' "$HOME/.local/bin/$1"
    else
        return 1
    fi
}
install_hint() {
    echo "Install the mem0ri4n binaries and the embedder kit first:" >&2
    echo "  curl -fsSLo install.sh https://raw.githubusercontent.com/smartzan63/mem0ri4n/HEAD/install.sh" >&2
    echo "  sh install.sh --embedder" >&2
    exit 1
}
server_bin=$(find_bin mem0ri4n) || { echo "setup-local: mem0ri4n not found on PATH or in $HOME/.local/bin" >&2; install_hint; }
connect_bin=$(find_bin mem0ri4n-connect) || { echo "setup-local: mem0ri4n-connect not found on PATH or in $HOME/.local/bin" >&2; install_hint; }
safe_path "$server_bin"
log "found mem0ri4n: $server_bin"
log "found mem0ri4n-connect: $connect_bin"
if [ ! -f "$kit/run-embedder.sh" ] || [ ! -f "$kit/model.env" ]; then
    echo "setup-local: the embedder kit is missing in $kit" >&2
    install_hint
fi
# EMBED_MODEL, EMBED_MODEL_SHA256 and the labels, as run-embedder.sh sees them.
# shellcheck source=deploy/embedder/model.env
. "$kit/model.env"
embed_port=${EMBED_PORT:-8080}

# The connect file target, in the order mem0ri4n-connect reads it
# (src/bin/mem0ri4n-connect/config.rs, file_path).
target=
if [ "$harness" != none ]; then
    if [ -n "${MEM0RI4N_CONFIG_FILE:-}" ]; then
        target=$MEM0RI4N_CONFIG_FILE
        log "MEM0RI4N_CONFIG_FILE is set: the plugin reads $target, so that file is written"
    elif [ -n "$connect_file" ]; then
        target=$connect_file
    else
        target=$config_dir/$harness.env
    fi
    log "connect file for $harness: $target"
elif [ -n "$connect_file" ]; then
    fail "--connect-file needs --harness claude or codex"
fi

# 2. The embedder binary.
llama_bin=
if [ -n "$embedder_url" ]; then
    log "embedder: using $embedder_url, no local llama-server or model needed"
elif llama_bin=$(command -v "${EMBED_BINARY:-llama-server}" 2>/dev/null); then
    safe_path "$llama_bin"
    log "found llama-server: $llama_bin"
else
    echo "setup-local: llama-server not found (EMBED_BINARY=${EMBED_BINARY:-unset}, PATH searched)" >&2
    echo "  get llama.cpp from its release binaries: https://github.com/ggml-org/llama.cpp/releases" >&2
    echo "  or with Homebrew: brew install llama.cpp" >&2
    echo "  or pass --embedder-url to use an embedder you already run" >&2
    exit 1
fi

# 3. The pinned model.
if [ -z "$embedder_url" ]; then
    safe_path "$EMBED_MODEL"
    run sh "$kit/run-embedder.sh" fetch || fail "model download failed; run setup-local.sh again"
fi

# 4. The key: the one already in the settings file, else a new one. It is
# never printed and never passed as a command argument.
sha256_hex() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum | cut -d' ' -f1
    else
        shasum -a 256 | cut -d' ' -f1
    fi
}
# A key goes into a curl config line, an env file and the connect file, so
# it may hold only characters none of them treat specially.
check_key() {
    case $1 in
        ''|?|??|???) fail "key from $2 is shorter than 4 characters" ;;
        *[!A-Za-z0-9._~+/=:-]*) fail "key from $2 has characters other than A-Z a-z 0-9 . _ ~ + / = : -" ;;
    esac
}
stored_key=
if [ -f "$env_file" ]; then
    stored_key=$(sed -n 's/^#MEM0RI4N_LOCAL_KEY=//p' "$env_file" | head -n 1)
    [ -z "$stored_key" ] || check_key "$stored_key" "$env_file"
fi
key=$stored_key
if [ -n "$key_file" ]; then
    [ -r "$key_file" ] || fail "--key-file not readable: $key_file"
    key=$(tr -d ' \t\r\n' < "$key_file")
    check_key "$key" "$key_file"
    log "key: adopting the key in $key_file"
elif [ -n "$key" ]; then
    log "key: reusing the key in $env_file"
else
    key=$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')
    [ ${#key} -eq 64 ] || fail "could not read 32 random bytes from /dev/urandom"
    log "key: generated a new key (32 random bytes)"
fi
# The digest mem0ri4n hash-key prints: lowercase hex sha256 of the key.
key_hash=$(printf '%s' "$key" | sha256_hex)

# The key map: this script's own entry (the current key, or the key an
# earlier run stored) is replaced; every other entry is kept as it is. The
# own entry's w= scope is kept unless --scope is given.
old_hash=
[ -z "$stored_key" ] || old_hash=$(printf '%s' "$stored_key" | sha256_hex)
extra_keys=
saved_scope=
if [ -f "$env_file" ]; then
    rest=$(saved MEM0RI4N_KEYS)
    while [ -n "$rest" ]; do
        entry=${rest%%;*}
        case $rest in
            *';'*) rest=${rest#*;} ;;
            *) rest= ;;
        esac
        entry=$(printf '%s' "$entry" | tr -d ' \t')
        [ -n "$entry" ] || continue
        h=$(printf '%s' "${entry%%:*}" | tr 'A-F' 'a-f')
        if [ "$h" = "$key_hash" ] || [ "$h" = "$old_hash" ]; then
            w=$(printf '%s\n' "$entry" | tr ':' '\n' | sed -n 's/^w=//p' | head -n 1)
            [ -z "$w" ] || saved_scope=$w
        else
            extra_keys="$extra_keys;$entry"
            log "key map: keeping the other entry ${h%"${h#????????}"}...:${entry#*:}"
        fi
    done
fi
if [ -z "$scope_flag" ] && [ -n "$saved_scope" ]; then
    scope=$saved_scope
    log "scope: keeping $scope from $env_file"
fi
case $scope in
    *[!a-z0-9-]*|'') fail "scope must be 1-64 characters of a-z, 0-9 and -, got '$scope'" ;;
esac
[ ${#scope} -le 64 ] || fail "scope must be at most 64 characters, got ${#scope}"
log "scope: the key writes and reads scope $scope"
if [ "$print" = yes ]; then
    shown_key='<hidden key>'
    shown_hash='<sha256 of the key>'
else
    shown_key=$key
    shown_hash=$key_hash
fi

base=http://127.0.0.1:$port

# Another server on the port (a hand-made install still running) would
# answer the health and key checks in place of the new service, and both
# would open the same database. Stop unless the server there is ours.
if [ "$services" = yes ] && [ "$print" = no ] && { [ "$os" = Linux ] || [ "$os" = Darwin ]; }; then
    command -v curl >/dev/null 2>&1 || fail "curl not found: cannot check the server"
    if curl -fsS --max-time 2 -o /dev/null "$base/health" 2>/dev/null; then
        if [ "$os" = Linux ]; then
            ours=$(systemctl --user is-active mem0ri4n.service 2>&1) || ours=no
        else
            ours=no
            if launchctl print "gui/$(id -u)/$server_label" >/dev/null 2>&1; then ours=active; fi
        fi
        [ "$ours" = active ] || fail "port $port already answers $base/health and it is not this script's service: stop that server first (keep its database with --db, its key with --key-file), or choose another --port"
        log "port $port: answered by this script's running service"
    fi
fi

# 5. The server settings. Values are single-quoted so the file works both as
# a systemd EnvironmentFile and through `. file` in sh.
embedder_env=$(sh "$kit/run-embedder.sh" env)
if [ -n "$embedder_url" ]; then
    embedder_env=$(printf '%s\n' "$embedder_env" | grep -v '^OPENAI_BASE_URL=')
    embedder_env=$(printf "%s\nOPENAI_BASE_URL='%s'" "$embedder_env" "$embedder_url")
fi
head1='# mem0ri4n personal server, written by setup-local.sh. Running it again'
head2='# rewrites this file. Keep it mode 600: the next line is the raw client key'
head3='# (a comment, so the server process never sees it).'
kept_mark='# Kept from the earlier file: settings setup-local.sh does not manage.'
server_env() {
    cat <<EOF
$head1
$head2
$head3
#MEM0RI4N_LOCAL_KEY=$1
MEM0RI4N_KEYS='$2:w=$scope$extra_keys'
MEM0RI4N_BIND='127.0.0.1'
MEM0RI4N_PORT='$port'
MEM0RI4N_DB_PATH='$db_path'
$embedder_env
EOF
    if [ -n "$3" ]; then
        printf '%s\n%s' "$kept_mark" "$3"
    fi
}
# var_name <line>: the variable a NAME=, or export NAME=, line sets; empty
# for comments and other lines.
var_name() {
    printf '%s\n' "$1" | sed -n 's/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}\([A-Za-z_][A-Za-z0-9_]*\)=.*/\2/p'
}
# Lines of an earlier server.env this script does not write (settings the
# user added, such as MEM0RI4N_MAINTENANCE, and their comments) are kept,
# unchanged and in order, after the managed block. The managed names are the
# ones the block above sets. Names are logged, values never: a kept line may
# hold a key, so --print hides kept values too.
managed=" $(server_env x x '' | while IFS= read -r l; do var_name "$l"; done | tr '\n' ' ')"
kept=
kept_shown=
kept_any=no
if [ -f "$env_file" ]; then
    while IFS= read -r line || [ -n "$line" ]; do
        case $line in
            "$head1"|"$head2"|"$head3"|"$kept_mark"|'#MEM0RI4N_LOCAL_KEY='*) continue ;;
        esac
        name=$(var_name "$line")
        if [ -n "$name" ]; then
            case $managed in
                *" $name "*) continue ;;
            esac
            log "settings: keeping $name from $env_file"
            shown="$name=<kept value hidden>"
        else
            case $line in
                ''|'#'*|[[:space:]]*'#'*) shown=$line ;;
                *) shown='<kept line hidden>' ;;
            esac
        fi
        case $line in
            *[![:space:]]*) kept_any=yes ;;
        esac
        kept="$kept$line
"
        kept_shown="$kept_shown$shown
"
    done < "$env_file"
fi
if [ "$kept_any" = no ]; then
    kept=
    kept_shown=
fi
if [ "$print" = yes ]; then
    kept=$kept_shown
fi
if [ -n "$db_arg" ]; then
    log "database: using the existing $db_path (not moved, copied or changed)"
else
    log "database: $db_path"
fi
if [ "$print" = no ]; then
    mkdir -p "$data_dir"
fi
put "$env_file" 600 "$(server_env "$shown_key" "$shown_hash" "$kept")"

# 6. The user services. The embedder decides CPU or GPU at each start
# (run-embedder.sh: auto = Metal on Apple silicon, an NVIDIA GPU with free
# VRAM, else CPU); EMBED_GPU_LAYERS=0 or 99 set here fixes it instead.
EMBED_GPU_LAYERS=${EMBED_GPU_LAYERS:-auto}
manual_start() {
    log "start by hand, each in its own terminal:"
    if [ -z "$embedder_url" ]; then
        log "  EMBED_BINARY=$llama_bin EMBED_GPU_LAYERS=$EMBED_GPU_LAYERS sh $kit/run-embedder.sh start"
    fi
    log "  (set -a; . $env_file; exec $server_bin)"
}

systemd_embedder_unit() {
    cat <<EOF
[Unit]
Description=mem0ri4n embedder (llama-server, written by setup-local.sh)

[Service]
Environment=EMBED_BINARY=$llama_bin
Environment=EMBED_MODEL=$EMBED_MODEL
Environment=EMBED_MODEL_SHA256=$EMBED_MODEL_SHA256
Environment=EMBED_PORT=$embed_port
EOF
    [ -z "${EMBED_GPU_LAYERS:-}" ] || echo "Environment=EMBED_GPU_LAYERS=$EMBED_GPU_LAYERS"
    [ -z "${EMBED_THREADS:-}" ] || echo "Environment=EMBED_THREADS=$EMBED_THREADS"
    cat <<EOF
ExecStart=/bin/sh $kit/run-embedder.sh start
Restart=on-failure

[Install]
WantedBy=default.target
EOF
}

systemd_server_unit() {
    echo "[Unit]"
    echo "Description=mem0ri4n memory server (written by setup-local.sh)"
    if [ -z "$embedder_url" ]; then
        echo "Wants=mem0ri4n-embedder.service"
        echo "After=mem0ri4n-embedder.service"
    fi
    cat <<EOF

[Service]
EnvironmentFile=$env_file
ExecStart=$server_bin
Restart=on-failure

[Install]
WantedBy=default.target
EOF
}

plist() { # plist <label> <log name> <program args...>
    label=$1 name=$2
    shift 2
    cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key>
  <array>
EOF
    for a in "$@"; do printf '    <string>%s</string>\n' "$a"; done
    echo "  </array>"
    if [ "$label" = "$embedder_label" ]; then
        echo "  <key>EnvironmentVariables</key>"
        echo "  <dict>"
        printf '    <key>%s</key><string>%s</string>\n' EMBED_BINARY "$llama_bin" \
            EMBED_MODEL "$EMBED_MODEL" EMBED_MODEL_SHA256 "$EMBED_MODEL_SHA256" EMBED_PORT "$embed_port"
        [ -z "${EMBED_GPU_LAYERS:-}" ] || printf '    <key>EMBED_GPU_LAYERS</key><string>%s</string>\n' "$EMBED_GPU_LAYERS"
        [ -z "${EMBED_THREADS:-}" ] || printf '    <key>EMBED_THREADS</key><string>%s</string>\n' "$EMBED_THREADS"
        echo "  </dict>"
    fi
    cat <<EOF
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>StandardOutPath</key><string>$mac_log_dir/$name.log</string>
  <key>StandardErrorPath</key><string>$mac_log_dir/$name.log</string>
</dict>
</plist>
EOF
}

if [ "$services" = yes ]; then
    case $os in
        Linux)
            command -v systemctl >/dev/null 2>&1 || { log "systemctl not found: no user services"; services=no; }
            ;;
        Darwin) ;;
        *) log "no service support for $os"; services=no ;;
    esac
    [ "$services" = yes ] || { manual_start; }
else
    log "--no-services: no units or agents written"
    manual_start
fi

# The files the services run: install.sh replaces a binary at the same
# path, so the units do not change, but the running process is the old one.
# Their sha256 from the last run that managed the services is in
# $state_file; any difference counts as a change, so the services restart.
# The new record is saved only after the restart and the checks passed, so
# a run that fails half way restarts again on the next run.
state_file=$config_dir/services.state
binaries_state() {
    printf 'mem0ri4n %s %s\n' "$(sha256_hex < "$server_bin")" "$server_bin"
    if [ -z "$embedder_url" ]; then
        printf 'llama-server %s %s\n' "$(sha256_hex < "$llama_bin")" "$llama_bin"
        printf 'model %s %s\n' "$(sha256_hex < "$EMBED_MODEL")" "$EMBED_MODEL"
    fi
}
check_binaries() {
    if [ "$print" = yes ]; then
        log "would compare the binaries with $state_file and restart on a change"
        return 0
    fi
    new_state=$(binaries_state)
    if [ ! -f "$state_file" ]; then
        log "binaries: no record of an earlier run in $state_file"
        changed=yes
    elif [ "$(cat "$state_file")" != "$new_state" ]; then
        printf '%s\n' "$new_state" | while IFS= read -r l; do
            grep -qxF "$l" "$state_file" \
                || log "binary changed since the last run: ${l%% *} (${l##* })"
        done
        changed=yes
    fi
}
save_binaries() {
    [ "$print" = yes ] || put "$state_file" 600 "$new_state"
}

# wait_unloaded <label>: bootout returns before launchd has dropped the
# agent, and a bootstrap before that fails with error 5. Polls for up to
# about 10 s.
wait_unloaded() {
    [ "$print" = no ] || return 0
    w=0
    while launchctl print "gui/$uid/$1" >/dev/null 2>&1; do
        w=$((w + 1))
        [ "$w" -le 10 ] || return 1
        sleep 1
    done
    log "$1 unloaded after about ${w}s"
}

started=no
if [ "$services" = yes ] && [ "$os" = Linux ]; then
    units=mem0ri4n.service
    if [ -z "$embedder_url" ]; then
        put "$unit_dir/mem0ri4n-embedder.service" 644 "$(systemd_embedder_unit)"
        units="mem0ri4n-embedder.service mem0ri4n.service"
    elif [ -e "$unit_dir/mem0ri4n-embedder.service" ]; then
        log "note: $unit_dir/mem0ri4n-embedder.service from an earlier run is left as it is"
    fi
    put "$unit_dir/mem0ri4n.service" 644 "$(systemd_server_unit)"
    check_binaries
    # shellcheck disable=SC2086
    if run systemctl --user daemon-reload && run systemctl --user enable $units; then
        if [ "$changed" = yes ]; then
            log "settings, units or binaries changed: restarting $units"
            # shellcheck disable=SC2086
            run systemctl --user restart $units || { manual_start; fail "systemctl could not start $units; see journalctl --user -u mem0ri4n.service"; }
        else
            # shellcheck disable=SC2086
            run systemctl --user start $units || { manual_start; fail "systemctl could not start $units; see journalctl --user -u mem0ri4n.service"; }
        fi
    else
        manual_start
        fail "systemctl --user failed (no user service manager in this session?)"
    fi
    log "user units run while you are logged in; to run them without a login: loginctl enable-linger"
    started=yes
elif [ "$services" = yes ] && [ "$os" = Darwin ]; then
    uid=$(id -u)
    put "$wrapper" 700 "#!/bin/sh
# Written by setup-local.sh: loads the server settings for launchd.
set -a
. $env_file
set +a
exec $server_bin"
    labels=$server_label
    new_plists=
    if [ -z "$embedder_url" ]; then
        put "$agent_dir/$embedder_label.plist" 644 \
            "$(plist "$embedder_label" embedder /bin/sh "$kit/run-embedder.sh" start)"
        labels="$embedder_label $server_label"
        [ "$wrote" = no ] || new_plists=$embedder_label
    fi
    put "$agent_dir/$server_label.plist" 644 "$(plist "$server_label" server /bin/sh "$wrapper")"
    [ "$wrote" = no ] || new_plists="$new_plists $server_label"
    check_binaries
    [ "$print" = yes ] || mkdir -p "$mac_log_dir"
    for label in $labels; do
        loaded=no
        launchctl print "gui/$uid/$label" >/dev/null 2>&1 && loaded=yes
        if [ "$changed" = no ] && [ "$loaded" = yes ]; then
            log "$label is loaded and unchanged"
            continue
        fi
        case " $new_plists " in *" $label "*) new_plist=yes ;; *) new_plist=no ;; esac
        if [ "$loaded" = yes ] && [ "$new_plist" = no ]; then
            # Same plist: restart the process in place, no unload.
            run launchctl kickstart -k "gui/$uid/$label" \
                || { manual_start; fail "launchctl could not restart $label (kickstart -k); see $mac_log_dir"; }
            continue
        fi
        if [ "$loaded" = yes ]; then
            run launchctl bootout "gui/$uid/$label" || log "bootout of $label failed"
            wait_unloaded "$label" \
                || { manual_start; fail "$label is still loaded 10s after launchctl bootout"; }
        fi
        if ! run launchctl bootstrap "gui/$uid" "$agent_dir/$label.plist"; then
            log "launchctl could not load $label; trying once more in 3s"
            sleep 3
            run launchctl bootstrap "gui/$uid" "$agent_dir/$label.plist" \
                || { manual_start; fail "launchctl could not load $label (bootstrap failed twice); see $mac_log_dir"; }
        fi
    done
    started=yes
fi

# 7. Health, then the key, with the same read-only call mem0ri4n-connect
# uses (`memory list limit 1`). The key goes to curl on stdin, not argv.
if [ "$started" = yes ] && [ "$print" = no ]; then
    command -v curl >/dev/null 2>&1 || fail "curl not found: cannot check the server"
    wait_s=${MEM0RI4N_SETUP_WAIT:-60}
    i=0
    while ! err=$(curl -fsS --max-time 2 -o /dev/null "$base/health" 2>&1); do
        i=$((i + 1))
        if [ "$i" -ge "$wait_s" ]; then
            fail "no answer from $base/health after ${wait_s}s (last error: $err); logs: journalctl --user -u mem0ri4n.service or $mac_log_dir/server.log"
        fi
        sleep 1
    done
    log "health: $base/health answered after about ${i}s"
    body='{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"memory","arguments":{"operation":"list","limit":1}}}'
    answer=$(printf 'header = "x-api-key: %s"\n' "$key" | curl -sS --max-time 15 -K - \
        -H 'Content-Type: application/json' -H 'Accept: application/json' \
        --data "$body" -w '\n%{http_code}' "$base/mcp" 2>&1) || fail "key check: cannot reach $base/mcp: $answer"
    code=$(printf '%s\n' "$answer" | tail -n 1)
    [ "$code" = 200 ] || fail "key check: $base/mcp answered HTTP $code (401 means the key does not match MEM0RI4N_KEYS)"
    case $answer in
        *'"isError":true'*) fail "key check: the server answered with a tool error" ;;
        *'"result"'*) log "key check: the key reads scope $scope (memory list answered)" ;;
        *) fail "key check: the server did not answer the check" ;;
    esac
elif [ "$print" = no ]; then
    log "services not started here: health and key not checked"
fi
[ "$started" = no ] || save_binaries

# 8. The plugin's connect file, in the format mem0ri4n-connect writes
# (config.rs, write_file). Every line of an earlier file this script does
# not set (team settings, MEM0RI4N_RECALL_SCOPES, comments) is kept,
# unchanged and in order, after its own lines. A line sets a name the way
# config.rs parse_file reads it: optional export, spaces around =.
connect_header='# mem0ri4n connect file. Holds API keys: keep it mode 600.'
connect_name() {
    printf '%s\n' "$1" | sed -n 's/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}\([A-Za-z_][A-Za-z0-9_]*\)[[:space:]]*=.*/\2/p'
}
if [ -n "$target" ]; then
    mode=personal
    team=
    connect_kept=
    if [ -f "$target" ]; then
        while IFS= read -r line || [ -n "$line" ]; do
            [ "$line" != "$connect_header" ] || continue
            name=$(connect_name "$line")
            case $name in
                MEM0RI4N_MODE|MEM0RI4N_URL|MEM0RI4N_KEY) continue ;;
                '') shown=$line
                    case $line in
                        ''|'#'*|[[:space:]]*'#'*) ;;
                        *) shown='<kept line hidden>' ;;
                    esac ;;
                *) log "connect file: keeping $name from $target"
                   shown="$name=<kept value hidden>" ;;
            esac
            [ "$print" = yes ] || shown=$line
            connect_kept="$connect_kept$shown
"
        done < "$target"
        for k in MEM0RI4N_TEAM_URL MEM0RI4N_TEAM_KEY MEM0RI4N_TEAM_LABEL; do
            v=$(sed -n "s/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}${k}[[:space:]]*=[[:space:]]*//p" "$target" | tail -n 1)
            [ -z "$v" ] || team="$team$k=$v
"
        done
        old_mode=$(sed -n "s/^[[:space:]]*\(export[[:space:]]\{1,\}\)\{0,1\}MEM0RI4N_MODE[[:space:]]*=[[:space:]]*['\"]\{0,1\}\([A-Za-z]*\).*/\2/p" "$target" | tail -n 1)
        case $old_mode in
            both|team)
                if [ -n "$team" ]; then
                    mode=both
                    log "the connect file has team settings (mode $old_mode): keeping them, mode both"
                fi
                ;;
        esac
    fi
    put "$target" 600 "$(
        echo "$connect_header"
        echo "MEM0RI4N_MODE=$mode"
        echo "MEM0RI4N_URL=$base/mcp"
        echo "MEM0RI4N_KEY=$shown_key"
        printf '%s' "$connect_kept"
    )"
    if [ "$print" = no ]; then
        log "mem0ri4n-connect status:"
        "$connect_bin" status --harness "$harness" --file "$target" | sed 's/^/  /'
    fi
else
    log "no harness: no connect file written; the client key is the MEM0RI4N_LOCAL_KEY line in $env_file"
fi

if [ "$print" = yes ]; then
    log "--print: nothing was changed"
    exit 0
fi
log "done: MCP endpoint $base/mcp, console $base/console (sign in with the key in $env_file)"
[ "$harness" = none ] || log "start a new $harness session: the plugin reads the connect file at start"
