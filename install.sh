#!/bin/sh
set -eu

repo=smartzan63/mem0ri4n
base_url=${MEM0RI4N_RELEASE_BASE_URL:-https://github.com/$repo/releases/latest/download}

usage='Usage: install.sh [--embedder | --no-embedder] [install-directory]'
# --embedder: download the default embedding model (about 146 MB).
# --no-embedder: skip it (a model of your own, or an embedder you already run).
# Neither: ask when run from a terminal, else skip with a hint.
embedder=ask
dest=
for arg in "$@"; do
    case $arg in
        --embedder) embedder=yes ;;
        --no-embedder) embedder=no ;;
        -*) echo "$usage" >&2; exit 2 ;;
        *)
            [ -z "$dest" ] || { echo "$usage" >&2; exit 2; }
            dest=$arg
            ;;
    esac
done
dest=${dest:-"$HOME/.local/bin"}
case $dest in
    /*) ;;
    *) dest=$PWD/$dest ;;
esac

platform=$(uname -s)/$(uname -m)
case $platform in
    Linux/x86_64) target=x86_64-unknown-linux-musl ;;
    Linux/aarch64|Linux/arm64) target=aarch64-unknown-linux-musl ;;
    Darwin/arm64) target=aarch64-apple-darwin ;;
    *) echo "Unsupported platform: $platform" >&2; exit 1 ;;
esac

asset=mem0ri4n-$target.tar.gz
tmp=$(mktemp -d "${TMPDIR:-/tmp}/mem0ri4n.XXXXXX")
# A relative TMPDIR gives a relative name, which the exit trap would resolve
# from inside the temp dir after the cd below.
case $tmp in
    /*) ;;
    *) tmp=$PWD/$tmp ;;
esac
trap 'rm -rf "$tmp"' 0
trap 'exit 1' HUP INT TERM
cd "$tmp"
for name in SHA256SUMS "$asset"; do
    curl -fsSL "${base_url%/}/$name" -o "$name"
done

awk -v name="$asset" '$2 == name && NF == 2 && length($1) == 64 && $1 ~ /^[[:xdigit:]]+$/ {
    print $1 "  " name; count++
} END {exit count != 1}' SHA256SUMS > selected.sha256 || {
    echo "Expected one SHA256 checksum for $asset" >&2
    exit 1
}
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c selected.sha256
else
    shasum -a 256 -c selected.sha256
fi
tar -xzf "$asset" mem0ri4n mem0ri4n-recall mem0ri4n-connect
mkdir -p "$dest"
stage=$(mktemp -d "$dest/.mem0ri4n-install.XXXXXX")
moved=
installed=0
# The binaries must stay a matching set: if a later move fails or the run
# is interrupted, put the previous set back.
cleanup() {
    set +e
    if [ "$installed" = 0 ] && [ -n "$moved" ]; then
        for bin in $moved; do
            if [ -e "$stage/$bin.old" ] || [ -L "$stage/$bin.old" ]; then
                mv -f "$stage/$bin.old" "$dest/$bin"
            else
                rm -f "$dest/$bin"
            fi
        done
        echo "Install failed; $dest is as it was before" >&2
    fi
    rm -rf "$tmp" "$stage"
}
trap cleanup 0
for bin in mem0ri4n mem0ri4n-recall mem0ri4n-connect; do
    [ ! -d "$dest/$bin" ] || { echo "Destination is a directory: $dest/$bin" >&2; exit 1; }
    install -m 755 "$bin" "$stage/$bin"
    if [ -e "$dest/$bin" ]; then
        cp -p "$dest/$bin" "$stage/$bin.old"
    fi
done
for bin in mem0ri4n mem0ri4n-recall mem0ri4n-connect; do
    moved="$moved $bin"
    mv -f "$stage/$bin" "$dest/$bin"
done
installed=1
echo "Installed mem0ri4n, mem0ri4n-recall and mem0ri4n-connect in $dest"

share=${XDG_DATA_HOME:-$HOME/.local/share}/mem0ri4n
if tar -xzf "$asset" LICENSE.md 2>/dev/null && mkdir -p "$share" \
    && install -m 644 LICENSE.md "$share/LICENSE.md"; then
    echo "Installed the licence in $share/LICENSE.md"
fi

# The embedder kit and model are extras: a failure here leaves the binaries
# installed and only prints what to do.
kit=$share/embedder
install_kit() {
    tar -tzf "$asset" | grep -qx 'embedder/run-embedder.sh' || return 1
    tar -xzf "$asset" embedder/model.env embedder/fetch-model.sh embedder/run-embedder.sh || return 1
    mkdir -p "$kit" || return 1
    install -m 644 embedder/model.env "$kit/model.env" || return 1
    install -m 755 embedder/fetch-model.sh embedder/run-embedder.sh "$kit/" || return 1
}
if ! install_kit; then
    echo "This release has no embedder kit; see docs/embedding.md to set up an embedder."
    exit 0
fi
echo "Installed the embedder kit in $kit"
# The index client runs from the kit dir too; releases before 0.28.8 lack it.
if tar -tzf "$asset" | grep -qx 'embedder/index-client.sh' \
    && tar -xzf "$asset" embedder/index-client.sh embedder/index-client.env.example \
    && install -m 755 embedder/index-client.sh "$kit/index-client.sh" \
    && install -m 644 embedder/index-client.env.example "$kit/index-client.env.example"; then
    echo "Installed the index client in $kit/index-client.sh"
fi
# setup-local.sh runs the kit from $share/embedder; older releases lack it.
if tar -tzf "$asset" | grep -qx 'setup-local.sh' && tar -xzf "$asset" setup-local.sh \
    && install -m 755 setup-local.sh "$share/setup-local.sh"; then
    echo "Installed the local server setup in $share/setup-local.sh"
    echo "One command for a local personal server: sh $share/setup-local.sh"
fi
if [ "$embedder" = ask ] && [ -t 0 ]; then
    printf 'Download the default embedding model, nomic-embed-text v1.5 Q8_0 (about 146 MB)? [y/N] '
    read -r answer || answer=
    case $answer in [yY]*) embedder=yes ;; *) embedder=no ;; esac
fi
if [ "$embedder" != yes ]; then
    echo "Skipped the model. Default model later: sh $kit/run-embedder.sh fetch, then start"
    echo "Own model or an embedder you already run: see docs/embedding.md"
    exit 0
fi
sh "$kit/run-embedder.sh" fetch || echo "Model download failed; run again: sh $kit/run-embedder.sh fetch" >&2
if command -v "${EMBED_BINARY:-llama-server}" >/dev/null 2>&1; then
    echo "Found llama-server: $(command -v "${EMBED_BINARY:-llama-server}")"
else
    echo "llama-server is not installed. Get llama.cpp from"
    echo "  https://github.com/ggml-org/llama.cpp/releases or: brew install llama.cpp"
fi
echo "Start the local embedder: sh $kit/run-embedder.sh start"
echo "Then give the mem0ri4n server these settings:"
sh "$kit/run-embedder.sh" env | sed 's/^/  /'
