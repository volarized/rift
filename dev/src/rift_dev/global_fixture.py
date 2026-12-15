"""Serve the empty global collection shared by real-binary tests."""

from __future__ import annotations

import atexit
import json
import threading
from functools import cache
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

_STATS = (
    Path(__file__).resolve().parents[3] / "test-support/global-empty-stats.json"
).read_bytes()
_PAGE = json.loads(
    (
        Path(__file__).resolve().parents[3] / "test-support/global-empty-page.json"
    ).read_bytes()
)
_LOCK = threading.Lock()


class _Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self._answer()

    def do_POST(self) -> None:
        self._answer()

    def _answer(self) -> None:
        uri = urlsplit(self.path)
        size = int(self.headers.get("Content-Length", "0"))
        request = json.loads(self.rfile.read(size)) if size else {}
        query = parse_qs(uri.query)
        pagination = {
            "page": int(request.get("page", query.get("page", ["1"])[0])),
            "pages": 0,
            "max_results": int(
                request.get("max_results", query.get("max_results", ["10"])[0])
            ),
            "total": 0,
        }
        response: dict[str, object] = {
            "analyzer_revision": "analyzer-v1",
            "corpus_revision": "corpus-v1",
        }
        if uri.path.endswith("/stats"):
            data = _STATS
        else:
            if uri.path.endswith(("/symbols", "/edges")):
                ids = request.get("fqdn", [])
                ids = ids if isinstance(ids, list) else [ids]
                response["revision"] = (
                    request.get("revision") or "rift://revision/cargo/demo@1.0.0"
                )
                response["symbols"] = [
                    {"fqdn": fqdn, "candidates": [], "pagination": pagination}
                    for fqdn in ids
                ]
            elif uri.path.endswith("/sources"):
                response["results"] = [
                    {"position": position, "outcome": "missing"}
                    for position in request.get("positions", [])
                ]
                if "positions" not in request:
                    response.pop("results")
                    response.update(outcome="unavailable", reason="no_results_found")
            elif uri.path.endswith("/search"):
                response.update(_PAGE, pagination=pagination)
                if "pattern" in request:
                    response["pattern"] = request["pattern"]
            else:
                self.send_error(404)
                return
            data = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, format: str, *args: object) -> None:
        pass


@cache
def _start() -> str:
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def close() -> None:
        server.shutdown()
        server.server_close()
        thread.join()

    atexit.register(close)
    return f"http://127.0.0.1:{server.server_port}/rift/rest"


def endpoint() -> str:
    """Return one loopback endpoint for every test process this harness starts."""
    with _LOCK:
        return _start()
