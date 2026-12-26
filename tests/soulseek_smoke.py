"""Real Volna UI/HTTP smoke test against a loopback slskd stub and synthetic silence."""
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
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from terminal_smoke import controlling_terminal

REQUESTS = []
SEARCH_ID = "4360db4a-3564-4f4f-8095-db5be99badff"
KEY = "test-key-not-a-real-secret"
BATCH = "/api/v0/transfers/downloads/batches"
FILENAME = "Test Metadata Only.flac"
QUERY = "Выдуманный артист"
# A query the fabricated network refuses to distribute, mirroring Soulseek's
# server-side block of certain artist/album names: it completes with zero
# responses instead of files, so the modal must explain that rather than
# blame the FLAC filter.
BLOCKED = "blocked-query"
LAST_QUERY = {"value": None}


class Slskd(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_json(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        REQUESTS.append(("POST", self.path, self.headers["X-API-Key"], body))
        if self.path == "/api/v0/searches":
            LAST_QUERY["value"] = body.get("searchText")
            self.send_json(200, {"id": SEARCH_ID})
        elif self.path == BATCH:
            self.send_json(201, {"batch": {"id": SEARCH_ID}, "failures": []})
        else:
            self.send_json(404, {})

    def do_GET(self):
        REQUESTS.append(("GET", self.path, self.headers["X-API-Key"], None))
        if self.path == f"{BATCH}/{SEARCH_ID}":
            self.server.polls += 1
            if self.server.polls == 1:
                self.send_json(200, {"id": SEARCH_ID, "transfers": []})
                return
            if self.server.polls == 2:
                self.send_json(503, {})
                return
            (self.server.destination / FILENAME).write_bytes(self.server.audio)
            self.send_json(200, {"id": SEARCH_ID, "transfers": [{
                "filename": "Folder\\" + FILENAME, "size": len(self.server.audio),
                "bytesTransferred": len(self.server.audio), "state": "Completed, Succeeded",
            }]})
            return
        if LAST_QUERY["value"] == BLOCKED:
            self.send_json(200, {"id": SEARCH_ID, "isComplete": True, "responses": []})
            return
        self.send_json(200, {"id": SEARCH_ID, "isComplete": True, "responses": [
            {"username": "Fake Peer", "uploadSpeed": 5242880, "files": [
                {"filename": "Folder\\Test Metadata Only.flac", "size": len(self.server.audio)},
                {"filename": "Folder\\Not Audio.zip", "size": 12},
                {"filename": "Folder\\Terminal\x1bInjection.mp3", "size": 21},
            ]},
        ]})


def exercise(binary, workspace):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Slskd)
    server.destination = workspace / "download"
    server.destination.mkdir()
    server.polls = 0
    config = workspace / "config/volna/config.toml"
    config.parent.mkdir(parents=True)
    config.write_text(f'soulseek_download_dir = "{server.destination}"\n')
    server.audio = subprocess.check_output([
        "ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anullsrc=d=1", "-f", "flac", "-"
    ])
    threading.Thread(target=server.serve_forever, daemon=True).start()
    master, slave = pty.openpty()
    process = None
    wire = bytearray()

    def expect(word, start=None):
        begin = len(wire) if start is None else start
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline and process.poll() is None:
            readable, _, _ = select.select([master], [], [], 0.1)
            if readable:
                wire.extend(os.read(master, 16384))
            printable = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", wire[begin:])
            if word.replace(b" ", b"") in printable.replace(b" ", b""):
                return
        raise AssertionError(f"{word!r} missing in Volna PTY output: {wire[-400:]!r}")

    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 90, 900, 480))
        env = dict(os.environ, HOME=str(workspace), XDG_CONFIG_HOME=str(workspace / "config"),
                   XDG_CACHE_HOME=str(workspace / "cache"), TERM="xterm-256color",
                   VOLNA_KITTY="0", VOLNA_MPRIS="0", VOLNA_SLSKD_PORT=str(server.server_port),
                   VOLNA_SLSKD_API_KEY=KEY)
        process = subprocess.Popen([binary], stdin=slave, stdout=slave, stderr=slave,
                                   env=env, preexec_fn=controlling_terminal)
        expect(b"Tracks")
        mark = len(wire)
        os.write(master, b"\x1b[17~")
        expect(b"Soulseek search", mark)
        # The title row carries the Tracks | Albums tab strip.
        expect(b"Albums", mark)
        assert not REQUESTS, "opened search must not send requests"
        os.write(master, QUERY.encode() + b"\r")
        # Row title, speed column and footer all land in one redraw; share
        # one start mark so each assertion can see the same frame.
        mark = len(wire)
        expect(b"Test Metadata Only", mark)
        expect(b"5.0 MiB/s", mark)
        assert b"Not Audio.zip" not in wire
        assert b"\x1bInjection" not in wire
        assert KEY.encode() not in wire
        assert REQUESTS[0][:3] == ("POST", "/api/v0/searches", KEY)
        assert REQUESTS[0][3]["searchText"] == QUERY
        assert REQUESTS[1:] == [("GET", f"/api/v0/searches/{SEARCH_ID}?includeResponses=true", KEY, None)]
        # Ctrl+F widens the list to every audio format and reveals the album hint.
        os.write(master, b"\x06")
        mark = len(wire)
        expect(b"2 audio", mark)
        expect(b"TerminalInjection", mark)
        expect(b"Ctrl+A downloads matched files", mark)
        os.write(master, b"\x06")
        expect(b"1 FLAC")
        # Ctrl+T opens the Albums tab. The terminal redraws only changed
        # cells, so the assertions pick fragments the diff writes whole:
        # the bolded "Albums" tab, the album row's file count and the
        # album-aware footer.
        os.write(master, b"\x14")
        mark = len(wire)
        expect(b"Albums", mark)
        expect(b"1 file", mark)
        expect(b"Track", mark)
        # Enter on the Albums tab runs the search like the Tracks tab and
        # must not queue anything. The proof lives at the HTTP level: a
        # redraw of identical results writes no PTY bytes at all (the diff
        # renderer only emits changed cells), so the wire cannot show it.
        os.write(master, b"\r")
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            searches = sum(
                r[0] == "POST" and r[1] == "/api/v0/searches" for r in REQUESTS
            )
            if searches >= 2:
                break
            time.sleep(0.05)
        else:
            raise AssertionError("Enter on Albums must run the search")
        # Give a misbehaving Enter a moment to queue a batch like the old
        # download-on-Enter behaviour used to; the count must stay zero.
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline:
            if any(
                r[0] == "POST" and r[1] == "/api/v0/transfers/downloads/batches"
                for r in REQUESTS
            ):
                raise AssertionError("Enter on Albums must not queue a download")
            time.sleep(0.05)
        # Now Ctrl+A queues the selected album from the refreshed results.
        os.write(master, b"\x01")
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if any(r[0] == "POST" and r[1] == "/api/v0/transfers/downloads/batches" for r in REQUESTS):
                break
            time.sleep(0.05)
        else:
            raise AssertionError("Ctrl+A on Albums must queue a download batch")
        batch = next(r for r in REQUESTS if r[0] == "POST" and r[1] == "/api/v0/transfers/downloads/batches")
        assert batch[2] == KEY
        assert batch[3]["username"] == "Fake Peer"
        assert batch[3]["files"] == [{"filename": "Folder\\Test Metadata Only.flac", "size": len(server.audio)}]
        expect(b"Downloaded 1 file from Soulseek", mark)
        assert server.polls == 3
        assert sum(r[0] == "POST" and r[1] == BATCH for r in REQUESTS) == 1
        assert (server.destination / FILENAME).read_bytes() == server.audio
        # A query the network refuses to distribute completes with zero
        # responses; the modal must explain the block instead of blaming the
        # FLAC filter. Ctrl+U clears the previous query first.
        os.write(master, b"\x15")
        mark = len(wire)
        os.write(master, BLOCKED.encode() + b"\r")
        expect(b"Soulseek blocks some artist/album names", mark)
        expect(b"try a track title", mark)
        os.write(master, b"\x1b")
        expect(b"Tracks")
        os.write(master, b"q")
        assert process.wait(timeout=6) == 0
    finally:
        if process and process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        os.close(slave)
        os.close(master)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    import sys

    with tempfile.TemporaryDirectory(prefix="volna-soulseek-") as directory:
        exercise(sys.argv[1] if len(sys.argv) > 1 else "target/debug/volna", Path(directory))
    print("Soulseek PTY: tabs, filters, Enter searches, status recovery and synthetic FLAC verified")
