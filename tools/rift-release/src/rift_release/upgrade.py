"""Exercise the installed Linux updater against the exact release archive."""

from __future__ import annotations

import hashlib
import json
import shutil
import ssl
import subprocess
import sys
import tarfile
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from typing import BinaryIO

from .release import archive_name, release_version

TARGET = "x86_64-unknown-linux-gnu"
METADATA_HOST = "api.github.com"
DOWNLOAD_HOST = "api.volar.sh"
METADATA_PATH = "/repos/volarized/rift/releases/latest"
DOWNLOAD_PATH = "/rift/releases/download"
PREVIOUS_VERSION = "0.0.83"
TELEMETRY_DISABLED = {"OTEL_SDK_DISABLED": "true", "RIFT_TELEMETRY_DISABLED": "true"}


def sha256(stream: BinaryIO) -> str:
    digest = hashlib.sha256()
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        digest.update(chunk)
    return digest.hexdigest()


def version(binary: Path) -> str:
    process = subprocess.run(
        [binary, "--version"],
        env=TELEMETRY_DISABLED,
        capture_output=True,
        check=False,
        text=True,
        timeout=30,
    )
    if process.returncode != 0:
        raise RuntimeError(f"Rift version command failed: {process.stderr.strip()}")
    return process.stdout.strip()


def fixture_tls(directory: Path) -> tuple[Path, ssl.SSLContext]:
    certificate = directory / "release.pem"
    key = directory / "release-key.pem"
    process = subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=Rift release fixture",
            "-addext",
            f"subjectAltName=DNS:{METADATA_HOST},DNS:{DOWNLOAD_HOST}",
            "-keyout",
            key,
            "-out",
            certificate,
        ],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    if process.returncode != 0:
        raise RuntimeError(
            f"release fixture certificate failed: {process.stderr.strip()}"
        )
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(certificate, key)
    return certificate, tls


def verify_upgrade(previous_binary: Path, archive: Path, tag: str) -> None:
    """Require the released Linux updater to install and run the candidate unchanged."""
    if sys.platform != "linux":
        raise ValueError("the upgrade fixture uses the Linux OpenSSL trust environment")
    archive = archive.resolve()
    if archive.name != archive_name(tag, TARGET):
        raise ValueError(f"unexpected Linux release archive: {archive.name}")
    if version(previous_binary.resolve()) != f"rift {PREVIOUS_VERSION}":
        raise ValueError(f"expected the published Rift {PREVIOUS_VERSION} updater")
    with archive.open("rb") as stream:
        checksum = sha256(stream)
    try:
        with tarfile.open(archive, "r:gz") as packaged:
            member = packaged.extractfile(
                f"{archive.name.removesuffix('.tar.gz')}/rift"
            )
            if member is None:
                raise ValueError("the candidate archive has no regular Rift binary")
            with member:
                expected_binary = sha256(member)
    except (KeyError, tarfile.TarError) as error:
        raise ValueError(f"could not read the candidate archive: {error}") from error

    prefix = f"{DOWNLOAD_PATH}/{tag}"
    routes = {
        (METADATA_HOST, METADATA_PATH): json.dumps({"tag_name": tag}).encode(),
        (DOWNLOAD_HOST, f"{prefix}/rift-{tag}-checksums.sha256"): (
            f"{checksum}  {archive.name}\n".encode()
        ),
        (DOWNLOAD_HOST, f"{prefix}/{archive.name}"): archive,
    }
    requests: set[tuple[str, str]] = set()

    class ReleaseHandler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            route = (self.headers.get("Host", "").removesuffix(":443"), self.path)
            body = routes.get(route)
            if body is None:
                self.send_error(404)
                return
            if self.headers.get("DNT") != "1":
                self.send_error(
                    403, "the upgrade fixture requires the updater to opt out"
                )
                return
            requests.add(route)
            self.send_response(200)
            self.send_header(
                "Content-Length",
                str(len(body) if isinstance(body, bytes) else body.stat().st_size),
            )
            self.end_headers()
            if isinstance(body, bytes):
                self.wfile.write(body)
            else:
                with body.open("rb") as stream:
                    shutil.copyfileobj(stream, self.wfile)

    with tempfile.TemporaryDirectory(prefix="rift-upgrade-") as temporary:
        directory = Path(temporary)
        installed = directory / "rift"
        shutil.copy2(previous_binary, installed)
        certificate, tls = fixture_tls(directory)

        class ProxyHandler(BaseHTTPRequestHandler):
            def do_CONNECT(self) -> None:
                if self.path not in {f"{METADATA_HOST}:443", f"{DOWNLOAD_HOST}:443"}:
                    self.send_error(403)
                    return
                self.send_response_only(200)
                self.end_headers()
                self.connection.settimeout(15)
                with tls.wrap_socket(self.connection, server_side=True) as secure:
                    ReleaseHandler(secure, self.client_address, self.server)

        with ThreadingHTTPServer(("127.0.0.1", 0), ProxyHandler) as server:
            worker = Thread(target=server.serve_forever, daemon=True)
            worker.start()
            environment = {
                **TELEMETRY_DISABLED,
                "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}",
                "SSL_CERT_FILE": str(certificate),
            }
            try:
                result = subprocess.run(
                    [installed, "update"],
                    cwd=directory,
                    env=environment,
                    capture_output=True,
                    text=True,
                    timeout=90,
                    check=False,
                )
            finally:
                server.shutdown()
                worker.join()
        if result.returncode != 0 or requests != routes.keys():
            raise RuntimeError(
                f"published updater did not install the candidate: {result.stderr}"
            )
        with installed.open("rb") as stream:
            if sha256(stream) != expected_binary:
                raise RuntimeError("installed binary differs from the release archive")
        if version(installed) != f"rift {release_version(tag)}":
            raise RuntimeError(f"installed binary does not report {tag}")
