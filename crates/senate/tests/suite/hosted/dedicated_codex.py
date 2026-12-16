#!/usr/bin/env python3
"""Isolated Codex TUI, authenticated loopback app-server and stdio helper."""
import base64
import hashlib
import json
import os
from pathlib import Path
import socketserver
import subprocess
import sys
import uuid

root = Path(__file__).parent
pid = os.getpid()
if sys.argv[1:] == ["senate", "mcp"]:
    print("ready", flush=True)
    sys.stdin.buffer.read()
    sys.exit()

if sys.argv[1] == "resume":
    assert "--remote" in sys.argv
    (root / f"tui-{pid}").write_text(sys.argv[-1])
    sys.stdin.buffer.read()
    sys.exit()

assert sys.argv[1] == "app-server"
assert Path(os.environ["CODEX_HOME"]) == root / "fixture-codex-profile"
digest = sys.argv[sys.argv.index("--ws-token-sha256") + 1]
history = root / "thread"
calls = root / f"calls-{pid}"


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        if not self.rfile.readline().startswith(b"GET "):
            return
        headers = {}
        while True:
            line = self.rfile.readline().strip()
            if not line:
                break
            name, value = line.split(b":", 1)
            headers[name.lower()] = value.strip()
        token = headers[b"authorization"].split()[1]
        if hashlib.sha256(token).hexdigest() != digest:
            return
        key = headers[b"sec-websocket-key"] + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        accept = base64.b64encode(hashlib.sha1(key).digest())
        self.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        while True:
            head = self.rfile.read(2)
            if len(head) != 2 or head[0] != 0x81:
                return
            size = head[1] & 127
            if size >= 126:
                size = int.from_bytes(self.rfile.read(2 if size == 126 else 8), "big")
            assert size < 1_000_000 and head[1] & 128
            mask = self.rfile.read(4)
            msg = json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(self.rfile.read(size))))
            if "id" not in msg:
                continue
            method = msg["method"]
            params = msg.get("params") or {}
            thread = params.get("threadId")
            if method == "thread/start":
                thread = str(uuid.uuid4())
                with history.open("x") as file:
                    file.write(thread)
            if thread:
                assert thread == history.read_text()
            with calls.open("a") as file:
                file.write(json.dumps([method, thread, params.get("input")]) + "\n")
            if method == "initialize":
                result = {"userAgent": "fixture/0.167.0", "codexHome": str(root)}
            elif method in ("thread/start", "thread/resume", "thread/read"):
                result = {"thread": {"id": thread, "status": {"type": "idle"}, "turns": []}}
            elif method == "thread/loaded/list":
                result = {"data": [history.read_text()] if history.exists() else [], "nextCursor": None}
            elif method in ("turn/start", "turn/steer"):
                result = {"turn": {"id": "turn", "status": "inProgress", "items": []}}
            else:
                result = {}
            data = json.dumps({"id": msg["id"], "result": result}).encode()
            length = bytes([len(data)]) if len(data) < 126 else b"\x7e" + len(data).to_bytes(2, "big")
            self.wfile.write(b"\x81" + length + data)


with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler) as server:
    helper = subprocess.Popen([sys.executable, "-I", __file__, "senate", "mcp"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    assert helper.stdout.readline() == b"ready\n"
    (root / f"backend-{pid}").write_text(json.dumps([os.getppid(), pid, helper.pid]))
    print(f"listening on: ws://127.0.0.1:{server.server_address[1]}", file=sys.stderr, flush=True)
    server.serve_forever()
