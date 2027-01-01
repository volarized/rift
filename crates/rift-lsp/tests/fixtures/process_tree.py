"""LSP leader and gated heartbeat descendants for process ownership tests."""

import json
import os
import socket
import subprocess
import sys
import threading

role, address = sys.argv[1:3]
host, port = address.split(":")

def connect(name):
    stream = socket.create_connection((host, int(port)))
    stream.sendall({"descendant": b"d", "foreign": b"f", "leader": b"l"}[name])
    return stream

if role in ("descendant", "foreign"):
    with connect(role) as heartbeat:
        heartbeat.sendall(b"h")
        while heartbeat.recv(1) == b"p":
            heartbeat.sendall(b"h")
    sys.exit(0)

mode = sys.argv[3]
child = subprocess.Popen(
    [sys.executable, __file__, "descendant", address],
    # On Windows Python probes stdin at startup. The leader can already be
    # blocked reading the next LSP frame on that pipe. This child uses TCP.
    stdin=subprocess.DEVNULL,
    start_new_session=(mode.startswith("escaped") and os.name != "nt"),
)
if mode == "moved":
    os.setpgid(0, os.getpgid(os.getppid()))
control = connect("leader")

def commands():
    while True:
        command = control.recv(1)
        if command == b"c":
            os._exit(3)
        if not command:
            # Test failure cleanup, even when the ownership repair is disabled.
            child.terminate()
            os._exit(4)

threading.Thread(target=commands, daemon=True).start()

def answer(request, result):
    body = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()

while True:
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            # Remain alive until the tree owner acts, including a partial frame.
            threading.Event().wait()
        if line == b"\r\n":
            break
        key, value = line.split(b":", 1)
        if key.lower() == b"content-length":
            length = int(value)
    request = json.loads(sys.stdin.buffer.read(length))
    method = request.get("method")
    if method == "initialize":
        sys.stderr.write("engine started\n")
        sys.stderr.flush()
        control.sendall(b"i")
        if mode != "startup":
            answer(request, {"capabilities": {"referencesProvider": True}})
    elif method == "shutdown":
        # Only a withheld shutdown has a gate. A timed-out references request
        # also triggers protocol shutdown, after its own gate has been read.
        if mode == "shutdown":
            control.sendall(b"s")
        else:
            answer(request, None)
    elif method == "exit":
        if mode == "escaped":
            child.terminate()
            child.wait()
        if mode != "shutdown":
            sys.exit(0)
    elif "id" in request:
        control.sendall(b"r")
        if mode != "request":
            answer(request, [])
