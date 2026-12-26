#!/usr/bin/env bash
# Extract the Yandex OAuth token from Luna Mod's local storage and store it
# where Volna reads it (config dir, file `yandex_token`, mode 0600).
#
# Luna keeps the token in its localStorage leveldb. High-entropy values such
# as this token are stored uncompressed inside snappy blocks, so a plain
# byte scan finds them; nothing here writes to the Luna folder.
#
# Usage: ./extract-yandex-token.sh [--force] [luna-leveldb-dir]
set -euo pipefail
umask 077

force=0
luna_db=""
for arg in "$@"; do
    case "$arg" in
        --force) force=1 ;;
        *) luna_db="$arg" ;;
    esac
done

exec python3 -B - "$force" "$luna_db" <<'PY'
import os
import re
import sys
import tempfile
from pathlib import Path

force = sys.argv[1] == "1"
home = Path.home()
data_base = Path(os.environ.get("XDG_DATA_HOME") or home / ".local/share")
config_base = Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
db_dir = Path(sys.argv[2]) if sys.argv[2] else data_base / "luna-mod" / "Local Storage" / "leveldb"
target = config_base / "volna" / "yandex_token"

if not db_dir.is_dir():
    sys.exit(f"No Luna leveldb folder at {db_dir}. Pass the path as an argument.")
if target.is_file() and not force:
    sys.exit(f"{target} already exists. Re-run with --force to replace it.")

token = re.compile(rb"y0[A-Za-z0-9_-]{30,}")
candidates: dict[bytes, bool] = {}
for path in sorted(list(db_dir.glob("*.ldb")) + list(db_dir.glob("*.log"))):
    data = path.read_bytes()
    for match in token.finditer(data):
        # Prefer tokens stored next to an "oauth" key; the leveldb layout
        # keeps the key material adjacent to the value.
        context = data[max(0, match.start() - 256):match.start()]
        candidates[match.group()] = b"oauth" in context or candidates.get(match.group(), False)
if not candidates:
    sys.exit("No Yandex token found in Luna storage. Log in to Yandex inside Luna first.")
best = max(candidates, key=lambda value: candidates[value])
if len({value for value, oauth in candidates.items() if oauth}) > 1:
    print("Warning: several oauth tokens found; storing the first match.", file=sys.stderr)

target.parent.mkdir(parents=True, exist_ok=True)
fd, scratch = tempfile.mkstemp(prefix=".yandex_token.", dir=target.parent)
try:
    os.write(fd, best + b"\n")
finally:
    os.close(fd)
os.chmod(scratch, 0o600)
os.replace(scratch, target)
print(f"Stored a {len(best)}-character token in {target} (mode 0600).")
print("Volna reads it on the next Ctrl+W download, or export VOLNA_YANDEX_TOKEN.")
PY