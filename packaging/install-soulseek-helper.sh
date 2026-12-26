#!/usr/bin/env bash
# Install the pinned, unmodified upstream Linux companion, without running it.
set -euo pipefail
umask 077
[[ "$(uname -s):$(uname -m)" == "Linux:x86_64" ]] || {
    echo 'This companion package targets Linux x86_64' >&2
    exit 1
}
dest="${XDG_DATA_HOME:-$HOME/.local/share}/volna/slskd"
if [[ -x "$dest/slskd" ]]; then
    echo "Companion already present: $dest"
    exit 0
fi
if [[ -e "$dest" || -L "$dest" ]]; then
    echo "Not overwriting existing path: $dest" >&2
    exit 1
fi
mkdir -p "$(dirname "$dest")"
scratch=$(mktemp -d "$(dirname "$dest")/.slskd-install.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --connect-timeout 10 --max-time 120 \
    https://github.com/slskd/slskd/releases/download/0.26.2/slskd-0.26.2-linux-x64.zip \
    -o "$scratch/slskd.zip"
printf '53102e91e0123f62d17627d5e02a24d9dcd08a165e75182c0f1d76d087510f37  %s\n' \
    "$scratch/slskd.zip" | sha256sum --check
unzip -q "$scratch/slskd.zip" -d "$scratch/client"
chmod 700 "$scratch/client/slskd"
test -f "$scratch/client/LICENSE"
mv -T --no-clobber "$scratch/client" "$dest"
test -x "$dest/slskd"
printf 'Installed companion: %s\n' "$dest"
