#!/bin/sh
# Download a model file and keep it only when its sha256 matches.
# Usage: fetch-model.sh <url> <expected-sha256> <dest-path>
set -eu
if [ $# -ne 3 ]; then
    echo "usage: $0 <url> <expected-sha256> <dest-path>" >&2
    exit 2
fi
url=$1
want=$(printf '%s' "$2" | tr 'A-F' 'a-f')
dest=$3
if [ -e "$dest" ]; then
    echo "refusing: $dest already exists" >&2
    exit 1
fi
part="$dest.part"
curl -fL --retry 3 -o "$part" "$url"
if command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$part" | cut -d' ' -f1)
else
    got=$(shasum -a 256 "$part" | cut -d' ' -f1)
fi
if [ "$got" != "$want" ]; then
    echo "refusing: sha256 mismatch for $url" >&2
    echo "  expected $want" >&2
    echo "  got      $got" >&2
    rm -f "$part"
    exit 1
fi
mv "$part" "$dest"
echo "ok: $dest sha256 $got"
