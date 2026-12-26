"""PTY + fake companion. No internet, real credentials or audio."""
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
from terminal_smoke import controlling_terminal

FAKE = """#!/usr/bin/env python3
from http.server import BaseHTTPRequestHandler, HTTPServer
import os, json
from pathlib import Path
app = Path(os.environ["SLSKD_APP_DIR"])
assert os.environ["SLSKD_SLSK_USERNAME"] == "testlogin"
assert os.environ["SLSKD_SLSK_PASSWORD"] == "private-secret-for-test"
assert os.environ["SLSKD_HTTP_IP_ADDRESS"] == "127.0.0.1"
# The shipped fix dropped both knobs: volatile databases crash under load
# (slskd#1554) and the share scanner with zero shares spams filenames.
assert "SLSKD_NO_SHARE_SCAN" not in os.environ
assert "SLSKD_VOLATILE" not in os.environ
Path(__file__).with_name("test.pid").write_text(str(os.getpid()))
Path(__file__).with_name("test.directory").write_text(str(app))
key = os.environ["SLSKD_API_KEY"].split(";")[-1]
class H(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass
    def answer(self, data):
        assert self.headers["X-API-Key"] == key
        body = json.dumps(data).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == "/api/v0/server":
            self.answer({"isLoggedIn": True})
        else:
            assert self.path.endswith("?includeResponses=true")
            self.answer({"isComplete": True, "responses":[{"files":[{"filename":"Demo metadata.flac"}]}]})
    def do_POST(self):
        assert self.path == "/api/v0/searches"
        assert json.loads(self.rfile.read(int(self.headers["Content-Length"])))["searchText"] == "Сигнал"
        self.answer({"id":"4360db4a-3564-4f4f-8095-db5be99badff"})
HTTPServer(("127.0.0.1", int(os.environ["SLSKD_HTTP_PORT"])), H).serve_forever()
"""


def main():
    binary = sys.argv[1] if len(sys.argv) > 1 else "target/debug/volna"
    with tempfile.TemporaryDirectory(prefix="volna-login-") as directory:
        root = Path(directory)
        backend = root / "data/volna/slskd/slskd"
        backend.parent.mkdir(parents=True)
        backend.write_text(FAKE)
        backend.chmod(0o700)
        env = dict(os.environ, HOME=directory, XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"),
                   VOLNA_KITTY="0", VOLNA_MPRIS="0", TERM="xterm-256color")
        for key in ["VOLNA_SLSKD_API_KEY", "VOLNA_SLSKD_PORT"]:
            env.pop(key, None)
        master, slave = pty.openpty()
        wire = bytearray()

        def expect(text):
            start = len(wire)
            until = time.monotonic() + 10
            while time.monotonic() < until and process.poll() is None:
                if select.select([master], [], [], 0.1)[0]:
                    wire.extend(os.read(master, 16384))
                frame = re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", wire[start:])
                if text.replace(b" ", b"") in frame.replace(b" ", b""):
                    return
            raise AssertionError(f"Missing {text!r}")

        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 90, 900, 480))
        process = subprocess.Popen([binary], stdin=slave, stdout=slave, stderr=slave,
                                   env=env, preexec_fn=controlling_terminal)
        try:
            expect(b"Tracks")
            os.write(master, b"\x1b[17~")
            expect(b"Soulseek sign in")
            os.write(master, b"testlogin\tprivate-secret-for-test\r")
            expect(b"Soulseek search")
            assert b"private-secret-for-test" not in wire
            os.write(master, "Сигнал\r".encode())
            # Rows show the parsed title, so the extension stays off the row.
            expect(b"Demo metadata")
            os.write(master, b"\x1b")
            expect(b"Tracks")
            os.write(master, b"q")
            assert process.wait(timeout=6) == 0
            assert not Path(backend.with_name("test.directory").read_text()).exists()
            pid = int(backend.with_name("test.pid").read_text())
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError("companion survived Volna exit")
            assert not (root / "config/volna/slskd.key").exists()
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)
            os.close(slave)
            os.close(master)
    print("Soulseek login PTY: masked credentials, search, no manual API key")


if __name__ == "__main__":
    main()
