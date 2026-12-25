"""Linux PTY regression test. Run after cargo build --release with python3 tests/terminal_smoke.py."""

import fcntl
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

BEGIN = b"\x1b[?2026h"
END = b"\x1b[?2026l"


def controlling_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def exercise(root, master, slave):
    def resize(width, height):
        size = struct.pack("HHHH", height, width, width * 9, height * 18)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, size)

    stream = bytearray()

    def read(seconds):
        start = len(stream)
        deadline = time.monotonic() + seconds
        while (remaining := deadline - time.monotonic()) > 0:
            if not select.select([master], [], [], remaining)[0]:
                break
            stream.extend(os.read(master, 65536))
        return stream[start:]

    def expect(word):
        output = bytearray()
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            output.extend(read(0.05))
            text = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", output).replace(b" ", b"")
            if word in text and output.endswith(END):
                return
        raise AssertionError(f"Missing {word!r} in a complete frame")

    resize(120, 32)
    music = root / "music"
    music.mkdir()
    config = root / "config/volna"
    config.mkdir(parents=True)
    (config / "config.toml").write_text('online = false\nmouse = true\nfps = 30\n')
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(config.parent),
               XDG_CACHE_HOME=str(root / "cache"), TERM="xterm-256color", VOLNA_KITTY="0")
    proc = subprocess.Popen(
        ["target/release/volna", music], stdin=slave, stdout=slave, stderr=slave,
        env=env, preexec_fn=controlling_terminal,
    )
    try:
        expect(b"VOLNA")
        read(0.25)
        os.write(master, b"f")
        expect(b"LYRICS")
        os.write(master, b"T")
        expect(b"SPECTRALTRAIL")
        os.write(master, b"\x1b")
        expect(b"LYRICS")
        read(0.12)
        # A burst larger than the input buffer must not strand the key that follows.
        burst = b"\x1b[<35;12;10M" * 400
        written = os.write(master, burst)
        assert written == len(burst)
        hover_output = read(0.2)
        assert BEGIN not in hover_output, "hover triggered a redraw"
        os.write(master, b"?")
        expect(b"Playback")
        os.write(master, b"\x1b")
        read(0.15)
        resize(50, 12)
        expect(b"Terminaltoosmall")
        resize(56, 14)
        expect(b"LYRICS")
        for i in range(45):
            resize(65 + i * 2, 16 + i % 16)
            read(0.006)
        resize(130, 30)
        expect(b"LYRICS")
        os.write(master, b"/f")
        expect(b"LIBRARY")
        os.write(master, b"M")
        expect(b"Minimode")
    finally:
        os.write(master, b"\x03")
        read(0.2)
        proc.wait(timeout=8)
        read(0.05)
    assert proc.returncode == 0 and b"panicked" not in stream
    assert stream.count(BEGIN) == stream.count(END) > 0
    print(f"PTY passed with {stream.count(BEGIN)} synchronized frames")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="volna-pty-") as directory:
        master_fd, slave_fd = pty.openpty()
        try:
            exercise(Path(directory), master_fd, slave_fd)
        finally:
            os.close(slave_fd)
            os.close(master_fd)
