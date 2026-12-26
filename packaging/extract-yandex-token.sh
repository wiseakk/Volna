#!/usr/bin/env bash
# Extract the Yandex OAuth token from Luna Mod or a Chromium-based browser
# local storage and store it where Volna reads it (config dir, file
# `yandex_token`, mode 0600).
#
# Yandex Music keeps the signed-in account's token in localStorage under the
# "oauth" key. Luna Mod and Chromium-family browsers persist localStorage in
# LevelDB; high-entropy values such as this token sit uncompressed inside
# snappy blocks, so a plain byte scan finds them. Nothing here writes to the
# source folders, and the browser may stay open.
#
# Usage: ./extract-yandex-token.sh [--force] [leveldb-dir]
set -euo pipefail
umask 077

force=0
explicit_db=""
for arg in "$@"; do
    case "$arg" in
        --force) force=1 ;;
        *) explicit_db="$arg" ;;
    esac
done

exec python3 -B - "$force" "$explicit_db" <<'PY'
import os
import re
import sys
import tempfile
from pathlib import Path

force = sys.argv[1] == "1"
home = Path.home()
data_base = Path(os.environ.get("XDG_DATA_HOME") or home / ".local/share")
config_base = Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
target = config_base / "volna" / "yandex_token"

if sys.argv[2]:
    sources = [Path(sys.argv[2])]
else:
    sources = []
    luna = data_base / "luna-mod" / "Local Storage" / "leveldb"
    if luna.is_dir():
        sources.append(luna)
    for browser in ("google-chrome", "chromium", "BraveSoftware/Brave-Browser",
                    "microsoft-edge", "vivaldi"):
        base = config_base / browser
        if base.is_dir():
            sources.extend(sorted(base.glob("*/Local Storage/leveldb")))
sources = [source for source in sources if source.is_dir()]
if not sources:
    sys.exit("No Luna Mod or Chromium-browser storage found. "
             "Pass the leveldb folder as an argument.")
if target.is_file() and not force:
    sys.exit(f"{target} already exists. Re-run with --force to replace it.")

token = re.compile(rb"y0[A-Za-z0-9_-]{30,}")
found = {}
for source in sources:
    for path in sorted(list(source.glob("*.ldb")) + list(source.glob("*.log"))):
        data = path.read_bytes()
        for match in token.finditer(data):
            # Prefer tokens stored next to an "oauth" key; the leveldb
            # layout keeps the key material adjacent to the value.
            context = data[max(0, match.start() - 256):match.start()]
            value = match.group()
            oauth = b"oauth" in context
            if value not in found or (oauth and not found[value][0]):
                found[value] = (oauth, str(source))
if not found:
    sys.exit("No Yandex token found. Log in to Yandex Music in Luna Mod or "
             "in a Chromium-based browser first, then re-run this script.")
oauth_tokens = [value for value, (oauth, _) in found.items() if oauth]
best = oauth_tokens[0] if oauth_tokens else next(iter(found))
if len(oauth_tokens) > 1:
    print("Warning: several oauth tokens found; storing the first match.",
          file=sys.stderr)
_, origin = found[best]

target.parent.mkdir(parents=True, exist_ok=True)
fd, scratch = tempfile.mkstemp(prefix=".yandex_token.", dir=target.parent)
try:
    os.write(fd, best + b"\n")
finally:
    os.close(fd)
os.chmod(scratch, 0o600)
os.replace(scratch, target)
print(f"Stored a {len(best)}-character token from {origin} in {target} (mode 0600).")
print("Volna reads it on the next Ctrl+W download, or export VOLNA_YANDEX_TOKEN.")
PY