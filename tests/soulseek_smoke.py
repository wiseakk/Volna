"""Real Volna UI/HTTP smoke test against local fabricated metadata, no audio."""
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
QUERY = "Выдуманный артист"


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
        query = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        REQUESTS.append(("POST", self.path, self.headers["X-API-Key"], query))
        self.send_json(200, {"id": SEARCH_ID})

    def do_GET(self):
        REQUESTS.append(("GET", self.path, self.headers["X-API-Key"], None))
        self.send_json(200, {"id": SEARCH_ID, "isComplete": True, "responses": [
            {"files": [
                {"filename": "Folder\\Test Metadata Only.flac", "size": 10485760},
                {"filename": "Folder\\Not Audio.zip", "size": 12},
                {"filename": "Folder\\Terminal\x1bInjection.mp3", "size": 21},
            ]},
        ]})


def exercise(binary, workspace):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Slskd)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    master, slave = pty.openpty()
    process = None
    wire = bytearray()

    def expect(word):
        start = len(wire)
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline and process.poll() is None:
            readable, _, _ = select.select([master], [], [], 0.1)
            if readable:
                wire.extend(os.read(master, 16384))
            printable = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", wire[start:])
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
        os.write(master, b"\x1b[17~")
        expect(b"Soulseek search")
        assert not REQUESTS, "opened search must not send requests"
        os.write(master, QUERY.encode() + b"\r")
        expect(b"Test Metadata Only.flac")
        assert b"Not Audio.zip" not in wire
        assert b"\x1bInjection" not in wire
        assert KEY.encode() not in wire
        assert REQUESTS[0][:3] == ("POST", "/api/v0/searches", KEY)
        assert REQUESTS[0][3]["searchText"] == QUERY
        assert REQUESTS[1:] == [("GET", f"/api/v0/searches/{SEARCH_ID}?includeResponses=true", KEY, None)]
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
    print("Soulseek PTY: Cyrillic query, metadata only, no transfers")
