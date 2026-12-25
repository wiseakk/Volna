"""Offline Linux PTY test for the release binary. Requires ffmpeg and Python 3."""
import base64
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

from terminal_smoke import BEGIN, END, controlling_terminal


def fixtures(root, duration=1):
    config = root / "config/volna"
    config.mkdir(parents=True)
    (config / "config.toml").write_text(
        'online = false\ncover_mode = "kitty"\nalbum_view = "grid"\nfps = 30\n'
    )
    for n in range(12):
        folder = root / "music" / str(n)
        folder.mkdir(parents=True)
        subprocess.run([
            "ffmpeg", "-v", "error", "-f", "lavfi", "-i", f"sine=440:d={duration}",
            "-f", "lavfi", "-i", f"color=0x{20*n:02x}33cc:s=16x16:d=0.1",
            "-map", "0:a", "-metadata", f"album=Album {n:02}",
            "-metadata", "artist=Test", folder / "song.flac",
            "-map", "1:v", "-frames:v", "1", folder / "cover.png",
        ], check=True, timeout=10)
        (folder / "song.lrc").write_text("[00:00.00]First line\n[00:02.00]Second line\n")
    return dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(config.parent),
                XDG_CACHE_HOME=str(root / "cache"), TERM="xterm-kitty", VOLNA_KITTY="1")


GRAPHICS = re.compile(rb"(?:\x1b\[(\d+);(\d+)H)?\x1b_G([^;]+);(.*?)\x1b\\", re.S)


def apply_frame(frame, images):
    payload = bytearray()
    for match in GRAPHICS.finditer(frame):
        y, x, header, data = match.groups()
        params = dict(field.split(b"=") for field in header.split(b","))
        if params.get(b"a") == b"d":
            assert params[b"d"] == b"I"
            del images[int(params[b"i"])]
            continue
        if params.get(b"a") == b"T":
            assert not payload
            image_id, cols, rows, width, height = (int(params[k]) for k in
                                                   (b"i", b"c", b"r", b"s", b"v"))
            assert image_id not in images, "duplicate placement"
            assert width == cols * 9 and height == rows * 18
            left, top = int(x), int(y)
            right, bottom = left + cols, top + rows
            for x0, y0, x1, y1 in images.values():
                assert right <= x0 or x1 <= left or bottom <= y0 or y1 <= top, "overlap"
            images[image_id] = (left, top, right, bottom)
        payload.extend(data)
        if params[b"m"] == b"0":
            assert len(base64.b64decode(payload, validate=True)) == width * height * 3
            payload.clear()
    assert not payload, "incomplete image"


def exercise(root, master, slave):
    def resize(w, h):
        size = struct.pack("HHHH", h, w, w * 9, h * 18)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, size)

    resize(136, 36)
    env = fixtures(root)
    proc = subprocess.Popen(["target/release/volna", root / "music"], env=env,
                            stdin=slave, stdout=slave, stderr=slave,
                            preexec_fn=controlling_terminal)
    images = {}
    pending = bytearray()
    frames = 0

    def read(seconds):
        nonlocal frames
        deadline = time.monotonic() + seconds
        output = bytearray()
        while (remaining := deadline - time.monotonic()) > 0:
            if not select.select([master], [], [], remaining)[0]:
                break
            chunk = os.read(master, 65536)
            output.extend(chunk)
            pending.extend(chunk)
            while END in pending:
                frame, _, rest = pending.partition(END)
                pending[:] = rest
                assert frame.count(BEGIN) == 1
                before, body = frame.split(BEGIN)
                assert b"\x1b_G" not in before
                apply_frame(body, images)
                frames += 1
        return output

    def expect(count, key=b""):
        previous = frames
        if key:
            os.write(master, key)
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            read(0.05)
            if frames > previous and len(images) == count:
                return
        raise AssertionError((key, count, images, proc.poll()))

    try:
        expect(0)
        expect(6, b"2")
        first = images.copy()
        assert b"\x1b_G" not in read(0.25)
        expect(0, b"?")
        expect(6, b"\x1b")
        assert images == first
        expect(1, b"\r")
        expect(6, b"\x1b")
        expect(6, b"G")
        assert first.keys().isdisjoint(images)
        expect(6, b"g")
        expect(0, b"f")
        expect(6, b"f")
        expect(0, b"V")
        expect(6, b"V")
        expect(8, b"[")
        expect(10, b"]")
        expect(8, b"[")
        expect(6, b"]")
        expect(10, b"M")
        expect(6, b"M")
        resize(136, 37)
        expect(6)
        assert images == first
        resize(48, 12)
        expect(0)
        resize(136, 36)
        expect(6)
        assert images == first
    finally:
        os.write(master, b"\x03")
        read(0.25)
        proc.wait(timeout=8)
        read(0.05)
    assert proc.returncode == 0 and BEGIN not in pending
    assert b"a=T" not in pending
    apply_frame(pending, images)
    assert not images, "quit left Kitty images behind"
    print(f"Kitty PTY passed with {frames} synchronized frames")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="volna-kitty-") as directory:
        master_fd, slave_fd = pty.openpty()
        try:
            exercise(Path(directory), master_fd, slave_fd)
        finally:
            os.close(slave_fd)
            os.close(master_fd)
