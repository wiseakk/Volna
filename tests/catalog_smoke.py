"""Volna F7 end to end using a synthetic local FLAC and metadata-only curl stub."""
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time

from terminal_smoke import controlling_terminal


def exercise(binary, root):
    music = root / "Music"
    music.mkdir()
    audio = music / "test.flac"
    subprocess.run([
        "ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=d=1",
        "-metadata", "comment=Luna track ID: 123; source: original",
        "-metadata", "title=Local test", str(audio),
    ], check=True)
    inbox = root / "data/luna-mod/Downloads"
    inbox.mkdir(parents=True)
    original = inbox / "import.flac"
    subprocess.run([
        "ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=d=2",
        "-metadata", "comment=Luna track ID: 789; source: original",
        "-metadata", "title=Another test", str(original),
    ], check=True)
    entry = {"track": {"id": 123, "title": "Mock track", "durationMs": 1000}}
    payload = {"result": {"title": "Test list", "revision": 42, "tracks": [
        entry, {"id": 456, "track": None}, entry, {"id": 789, "title": "New", "durationMs": 2000},
    ]}}
    curl = root / "curl"
    curl.write_text(
        "#!/bin/sh\n"
        'if [ ! -e "$HOME/retried" ]; then\n'
        '  touch "$HOME/retried"\n'
        "  printf '\\n503'\n  exit 0\nfi\n"
        "printf '%s\\n200' '" + json.dumps(payload) + "'\n"
    )
    curl.chmod(0o700)
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_CACHE_HOME=str(root / "cache"), XDG_DATA_HOME=str(root / "data"),
               VOLNA_KITTY="0", VOLNA_MPRIS="0", TERM="xterm-256color",
               PATH=str(root) + ":" + os.environ["PATH"])
    env.pop("VOLNA_LUNA_DIR", None)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 96, 960, 480))
    process = subprocess.Popen([binary], stdin=slave, stdout=slave, stderr=slave,
                               env=env, preexec_fn=controlling_terminal)
    wire = bytearray()

    def wait_for(needle):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                wire.extend(os.read(master, 16384))
            if needle in wire:
                return
        raise AssertionError((needle, wire[-650:]))

    try:
        wait_for(b"Tracks")
        os.write(master, b"\x1b[18~")
        wait_for(b"Yandex")
        os.write(master, b"https://music.yandex.ru/users/test/playlists/1\r")
        wait_for(b"Mock")
        assert (root / "retried").exists()
        wait_for(b"Local ID")
        os.write(master, b"\x05")
        wait_for(b"report.tsv")
        folder, = (root / "data/volna/yandex").iterdir()
        assert (folder / "playlist.m3u8").read_text().splitlines() == [
            "#EXTM3U", str(audio), str(audio)]
        rows = (folder / "report.tsv").read_text().splitlines()
        assert len(rows) == 5 and rows[2].startswith("2\t456\t") and rows[2].endswith("Missing")
        os.write(master, b"\x01")
        wait_for(b"Queued")
        # A conflicting file arriving after the scan must survive a retry.
        unavailable = root / "unavailable.flac"
        original.rename(unavailable)
        os.write(master, b"\x1b[B" * 3 + b"\x04")
        wait_for(b"No FLAC")
        unavailable.rename(original)
        conflict = music / "import.flac"
        conflict.write_bytes(b"existing")
        os.write(master, b"\x04")
        wait_for(b"conflict")
        assert conflict.read_bytes() == b"existing"
        conflict.rename(root / "preserved")
        source_bytes = original.read_bytes()
        original.write_bytes(source_bytes[:-4])
        os.write(master, b"\x04")
        wait_for(b"check fail")
        assert not conflict.exists() and not list(music.glob(".volna-*"))
        original.write_bytes(source_bytes)
        os.write(master, b"\x04")
        deadline = time.monotonic() + 6
        imported = music / "import.flac"
        while not imported.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert imported.read_bytes() == original.read_bytes()
        os.write(master, b"\x1b[19~")
        wait_for(b"Transfers")
        wait_for(b"Imported verified")
        assert sorted(music.glob("*.flac")) == [imported, audio]
        os.write(master, b"\x1b")
        time.sleep(0.15)
        os.write(master, b"q")
        assert process.wait(timeout=5) == 0
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="volna-catalog-") as directory:
        exercise(sys.argv[1] if len(sys.argv) > 1 else "target/debug/volna", Path(directory))
    print("Catalogue PTY: local ID, missing item, repeat, FLAC verification and export passed")
