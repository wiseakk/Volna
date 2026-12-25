"""PTY check for the real Crate Mix workflow. Makes only silent, tagged test FLACs."""
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import tempfile
import termios
import time

from terminal_smoke import BEGIN, END, controlling_terminal

ESCAPE = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")


def exercise(root: Path):
    music = root / "music"
    settings = root / "config" / "volna"
    music.mkdir()
    settings.mkdir(parents=True)
    (settings / "config.toml").write_text("online = false\n", encoding="utf-8")
    for number in range(6):
        label = "Anchor Track" if number == 0 else f"Signal {number:02}"
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=8000:cl=mono",
                        "-t", "1", "-metadata", f"title={label}", "-metadata", f"artist=Artist {number:02}",
                        "-metadata", "date=2002", str(music / f"{number:02}.flac")],
                       check=True, timeout=7)

    master, slave = pty.openpty()
    process = None
    wire = bytearray()

    def expect(word: bytes):
        start = len(wire)
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline and process.poll() is None:
            readable, _, _ = select.select([master], [], [], 0.12)
            if readable:
                wire.extend(os.read(master, 16384))
            frame = bytes(wire[start:])
            if END in frame and word.replace(b" ", b"") in ESCAPE.sub(b"", frame).replace(b" ", b""):
                return
        raise AssertionError(f"{word!r} missing in Volna PTY output")

    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 124, 1116, 576))
        env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
                   XDG_CACHE_HOME=str(root / "cache"), XDG_DATA_HOME=str(root / "data"),
                   TERM="xterm-256color", VOLNA_KITTY="0", VOLNA_MPRIS="0")
        process = subprocess.Popen(["target/release/volna", music], stdin=slave, stdout=slave,
                                   stderr=slave, env=env, preexec_fn=controlling_terminal)
        expect(b"Anchor Track")
        os.write(master, "и".encode())
        expect("★".encode())
        os.write(master, "И".encode())
        expect(b"Favorite")
        os.write(master, b"B")
        expect(b"Tracks")
        os.write(master, "К".encode())
        expect(b"WHOLE LIBRARY")
        os.write(master, b"\x1b")
        expect(b"Anchor Track")
        os.write(master, b"R")
        expect(b"CRATE MIX")
        os.write(master, b"\r")
        expect(b"queued 6")
        os.write(master, b"W")
        expect(b"My Wave on")
        os.write(master, b"W")
        expect(b"My Wave off")
        os.write(master, b"q")
        assert process.wait(timeout=6) == 0
        favorite_ids = json.loads((settings / "favorites.json").read_text())
        assert len(favorite_ids) == 1 and favorite_ids[0].endswith("/00.flac"), favorite_ids
        state = json.loads((settings / "state.json").read_text())
        assert len(state["queue"]) == 6, state
        assert any(path.endswith("/00.flac") for path in state["queue"]), state
        assert state["position"] == 0.0, state
        assert wire.count(BEGIN) >= wire.count(END) > 0
    finally:
        if process and process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        os.close(slave)
        os.close(master)
    print("Crate Mix PTY: Cyrillic hotkey, cancel, queue next, no autoplay")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="volna-mix-pty-") as directory:
        exercise(Path(directory))
