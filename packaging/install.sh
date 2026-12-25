#!/bin/sh
# For the Linux release archive. No sudo, no writes to the music/config dirs.
set -eu
exec python3 -B - "$0" "$@" <<'PY'
import os
from pathlib import Path
import shutil
import subprocess
import sys

app_id = "io.github.wiseakk.Volna"
script = Path(sys.argv[1]).absolute()
if sys.argv[2:]:
    sys.exit("Run ./install.sh from the extracted Volna release archive, without arguments.")
if os.geteuid() == 0:
    sys.exit("Run as your desktop user. Do not use sudo.")
binary = script.with_name("volna")
if not binary.is_file() or not os.access(binary, os.X_OK):
    sys.exit("No executable 'volna' next to install.sh. Extract the Linux release first.")
try:
    result = subprocess.run([binary, "--version"], check=True, capture_output=True, text=True, timeout=3)
    if not result.stdout.startswith("volna "):
        sys.exit("Unexpected Volna version output.")
except (OSError, subprocess.SubprocessError) as err:
    sys.exit(f"This build did not start ({err}). Use the README to build from source.")
home = Path.home()
data = Path(os.environ.get("XDG_DATA_HOME") or home / ".local/share")
target = home / ".local/bin/volna"
launcher = data / "applications" / (app_id + ".desktop")
icon = data / "icons/hicolor/scalable/apps" / (app_id + ".svg")
svg = script.with_name("volna.svg")
if not data.is_absolute() or any(ord(c) < 32 or ord(c) == 127 for c in str(data) + str(home)):
    sys.exit("XDG_DATA_HOME and HOME must be valid absolute paths.")
for item in (target, launcher, *((icon,) if svg.is_file() else ())):
    if os.path.lexists(item):
        sys.exit(f"Refusing to overwrite {item}. Keep or move your previous installation first.")

def field(arg):
    once = "".join("\\" + c if c in '\\"$`' else "%%" if c == "%" else c for c in str(arg))
    return '"' + once.replace("\\", "\\\\") + '"'

terminal = next((name for name in ("kitty", "foot", "alacritty", "konsole", "xterm") if shutil.which(name)), None)
if terminal == "kitty":
    exec_argv = ("kitty", "--class", app_id, str(target))
elif terminal:
    exec_argv = (terminal, "-e", str(target))
else:
    exec_argv = ("/usr/bin/env", str(target))
entry = ("[Desktop Entry]\nType=Application\nName=Volna\nGenericName=Terminal Music Player\n"
         "Comment=Play your local music library\n"
         "Comment[ru]=Плеер для локальной музыкальной библиотеки\n" +
         ("Icon=" + (app_id if svg.is_file() else "multimedia-player") + "\n") +
         "Categories=AudioVideo;Audio;Player;\n"
         "StartupNotify=false\n"
         f"Exec={exec_argv[0]} " + " ".join(field(x) for x in exec_argv[1:]) + "\n"
         f"Terminal={'false' if terminal else 'true'}\n")
made = []
try:
    payloads = [(target, binary.read_bytes(), 0o755), (launcher, entry.encode(), 0o644)]
    if svg.is_file():
        payloads.insert(1, (icon, svg.read_bytes(), 0o644))
    for dest, payload, mode in payloads:
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("xb") as out:
            made.append(dest)
            out.write(payload)
            os.fchmod(out.fileno(), mode)
except OSError as err:
    for file in reversed(made):
        file.unlink(missing_ok=True)
    sys.exit(f"Volna install failed: {err}")
print(result.stdout.strip() + " installed. Open Volna from the app menu or run " + str(target))
PY
