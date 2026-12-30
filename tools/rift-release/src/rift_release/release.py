"""Validate and package Rift binary releases."""

from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path
from typing import Final

TAG_PATTERN: Final = re.compile(r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
SUPPORTED_TARGETS: Final = (
    "aarch64-apple-darwin",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
)
WINDOWS_TARGETS: Final = frozenset(
    {"aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc"}
)
SOURCE_DATE_EPOCH: Final = 0
ZIP_DATE: Final = (1980, 1, 1, 0, 0, 0)
# Versions up to v0.0.127 refuse an update above these bounds. Later versions accept
# archives and programs up to 200 MiB.
UPDATE_ARCHIVE_BYTES_MAX: Final = 128 * 1024 * 1024
UPDATE_BINARY_BYTES_MAX: Final = 128 * 1024 * 1024
UPDATE_DOCUMENT_BYTES_MAX: Final = 4 * 1024 * 1024
# Third-party notices follow Rift's own license inside the archive's LICENSE.md member, so the
# updater's three-member archive layout stays unchanged.
NOTICES_HEADING: Final = "# Third-party notices"
NOTICES_TEMPLATE: Final = Path(__file__).with_name("notices.hbs")
# The package whose binary the archives ship; notices cover its dependency graph.
RELEASE_MANIFEST: Final = Path("crates/rift/Cargo.toml")
# Git sources whose crates carry no license file of their own: (path from the repository
# root, SPDX license, sha256 of the file at the pinned revision). cargo-about only warns on a
# checksum mismatch and falls back to the canonical license text, so `verify_clarifications`
# checks every file against the locked checkout before cargo-about runs.
GIT_LICENSE_FILES: Final = {
    "https://github.com/volarized/ruff": (
        "MIT",
        (
            (
                "LICENSE",
                "MIT",
                "2597d854122b77ddc71971564ca2350a37608575ce324adc5650a2b2051c8f18",
            ),
        ),
    ),
    "https://github.com/oxigraph/oxigraph": (
        "MIT OR Apache-2.0",
        (
            (
                "LICENSE-MIT",
                "MIT",
                "1f4f6736adc52ebfda18bb84947e0ef492bd86a408c0e83872efb75ed5e02838",
            ),
            (
                "LICENSE-APACHE",
                "Apache-2.0",
                "a60eea817514531668d7e00765731449fe14d059d3249e0bc93b36de45f759f2",
            ),
        ),
    ),
}


def release_version(tag: str) -> str:
    """Return version carried by valid release tag."""
    match = TAG_PATTERN.fullmatch(tag)
    if match is None:
        raise ValueError(f"release tag must match vX.Y.Z: {tag}")
    return tag.removeprefix("v")


def cargo_metadata(repository: Path, *arguments: str) -> dict[str, object]:
    """Run Cargo metadata against the locked workspace."""
    process = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", *arguments],
        cwd=repository,
        capture_output=True,
        check=False,
        text=True,
    )
    if process.returncode != 0:
        raise RuntimeError(process.stderr.strip() or "cargo metadata failed")
    return json.loads(process.stdout)


def cargo_packages(repository: Path) -> list[dict[str, object]]:
    """Load workspace packages through Cargo metadata."""
    packages = cargo_metadata(repository, "--no-deps").get("packages")
    if not isinstance(packages, list) or not packages:
        raise RuntimeError("Cargo workspace contains no packages")
    return packages


def validate_workspace_version(repository: Path, tag: str) -> None:
    """Require every workspace package to carry release tag version."""
    expected = release_version(tag)
    mismatches = sorted(
        f"{package['name']}={package['version']}"
        for package in cargo_packages(repository)
        if package.get("version") != expected
    )
    if mismatches:
        values = ", ".join(mismatches)
        raise ValueError(f"workspace packages must use {expected}: {values}")

    required = (
        repository / "Cargo.lock",
        repository / "LICENSE.md",
        repository / "README.md",
    )
    missing = [path.name for path in required if not path.is_file()]
    if missing:
        raise ValueError(f"release inputs missing: {', '.join(missing)}")


def allowed_licenses(repository: Path) -> list[str]:
    """Return the license allow list that cargo-deny enforces."""
    with (repository / "deny.toml").open("rb") as stream:
        allow = tomllib.load(stream).get("licenses", {}).get("allow")
    if not isinstance(allow, list) or not allow:
        raise ValueError("deny.toml has no [licenses] allow list")
    return [str(license) for license in allow]


def toml_string(value: str) -> str:
    """Quote one TOML basic string."""
    return json.dumps(value)


# cargo-about's warning when a clarification file does not match its checksum.
CLARIFICATION_FAILURE: Final = "failed to validate all files specified in clarification"


def git_repository(source: object) -> str | None:
    """Return the repository URL of a Cargo git source, without query, fragment or `.git`."""
    text = str(source or "")
    if not text.startswith("git+"):
        return None
    url = text.removeprefix("git+").split("#", 1)[0].split("?", 1)[0].rstrip("/")
    return url.removesuffix(".git")


def clarified_packages(
    packages: list[dict[str, object]],
) -> dict[str, list[dict[str, object]]]:
    """Group locked packages by clarified git repository; refuse a stale repository."""
    grouped: dict[str, list[dict[str, object]]] = {url: [] for url in GIT_LICENSE_FILES}
    for package in packages:
        repository = git_repository(package.get("source"))
        if repository in grouped:
            grouped[repository].append(package)
    missing = sorted(url for url, found in grouped.items() if not found)
    if missing:
        raise ValueError(f"no locked package comes from {', '.join(missing)}")
    return grouped


def checkout_root(repository: Path, manifest: Path) -> Path:
    """Return the workspace root of a git checkout, the root cargo-about reads."""
    process = subprocess.run(
        [
            "cargo",
            "locate-project",
            "--workspace",
            "--message-format",
            "plain",
            "--manifest-path",
            str(manifest),
        ],
        cwd=repository,
        capture_output=True,
        check=False,
        text=True,
    )
    if process.returncode != 0:
        raise RuntimeError(process.stderr.strip() or "cargo locate-project failed")
    return Path(process.stdout.strip()).parent


def verify_clarifications(repository: Path, packages: list[dict[str, object]]) -> None:
    """Require each clarified license file to match its checksum in the locked checkout."""
    for url, found in clarified_packages(packages).items():
        roots = {
            checkout_root(repository, Path(str(package["manifest_path"])))
            for package in found
        }
        for root in sorted(roots):
            for path, _license, checksum in GIT_LICENSE_FILES[url][1]:
                file = root / path
                if not file.is_file():
                    raise ValueError(f"clarified license file missing: {file}")
                digest = hashlib.sha256(file.read_bytes()).hexdigest()
                if digest != checksum:
                    raise ValueError(
                        f"clarified license file {file} has sha256 {digest}, "
                        f"expected {checksum}"
                    )


def notices_config(allowed: list[str], packages: list[dict[str, object]]) -> str:
    """Render the cargo-about configuration for the release dependency graph."""
    lines = [
        "accepted = [" + ", ".join(toml_string(name) for name in allowed) + "]",
        "ignore-build-dependencies = true",
        "ignore-dev-dependencies = true",
        "private = { ignore = true }",
    ]
    for url, found in clarified_packages(packages).items():
        expression, files = GIT_LICENSE_FILES[url]
        for name in sorted({str(package["name"]) for package in found}):
            lines += [
                "",
                f"[{toml_string(name)}.clarify]",
                f"license = {toml_string(expression)}",
            ]
            for path, license, checksum in files:
                lines += [
                    f"[[{toml_string(name)}.clarify.git]]",
                    f"path = {toml_string(path)}",
                    f"license = {toml_string(license)}",
                    f"checksum = {toml_string(checksum)}",
                ]
    return "\n".join(lines) + "\n"


def generate_notices(repository: Path, output: Path) -> Path:
    """Generate the third-party notices for the release binary with cargo-about."""
    allowed = allowed_licenses(repository)
    packages = cargo_metadata(repository).get("packages")
    if not isinstance(packages, list) or not packages:
        raise RuntimeError("Cargo metadata lists no packages")
    verify_clarifications(repository, packages)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory) / "about.toml"
        config.write_text(notices_config(allowed, packages), encoding="utf-8")
        process = subprocess.run(
            [
                "cargo",
                "about",
                "generate",
                "--locked",
                "--fail",
                "--config",
                str(config),
                "--manifest-path",
                str(repository / RELEASE_MANIFEST),
                "--output-file",
                str(output),
                str(NOTICES_TEMPLATE),
            ],
            cwd=repository,
            capture_output=True,
            check=False,
            text=True,
        )
    sys.stderr.write(process.stderr)
    if process.returncode != 0:
        raise RuntimeError(process.stderr.strip() or "cargo about generate failed")
    if CLARIFICATION_FAILURE in process.stderr:
        raise RuntimeError(f"cargo about: {CLARIFICATION_FAILURE}")
    validate_notices(output)
    return output


def validate_notices(path: Path) -> bytes:
    """Read generated notices, which must be nonempty, bounded and start with the heading."""
    data = read_member(path, UPDATE_DOCUMENT_BYTES_MAX)
    if not data.startswith(NOTICES_HEADING.encode()):
        raise ValueError(f"notices {path} must start with {NOTICES_HEADING!r}")
    return data


def license_document(repository: Path, notices: Path) -> bytes:
    """Join Rift's license and the third-party notices into one archive member."""
    license = read_member(repository / "LICENSE.md", UPDATE_DOCUMENT_BYTES_MAX)
    data = license.rstrip(b"\n") + b"\n\n" + validate_notices(notices)
    if len(data) > UPDATE_DOCUMENT_BYTES_MAX:
        raise ValueError(
            f"LICENSE.md with notices is {len(data)} bytes, "
            f"exceeds {UPDATE_DOCUMENT_BYTES_MAX}"
        )
    return data


def archive_name(tag: str, target: str) -> str:
    """Return canonical archive filename."""
    release_version(tag)
    if target not in SUPPORTED_TARGETS:
        raise ValueError(f"unsupported release target: {target}")
    extension = "zip" if target in WINDOWS_TARGETS else "tar.gz"
    return f"rift-{tag}-{target}.{extension}"


def binary_name(target: str) -> str:
    """Return platform binary filename for supported target."""
    if target not in SUPPORTED_TARGETS:
        raise ValueError(f"unsupported release target: {target}")
    return "rift.exe" if target in WINDOWS_TARGETS else "rift"


def tar_info(name: str, mode: int, size: int) -> tarfile.TarInfo:
    """Create deterministic archive member metadata."""
    info = tarfile.TarInfo(name)
    info.mode = mode
    info.size = size
    info.mtime = SOURCE_DATE_EPOCH
    info.uid = 0
    info.gid = 0
    info.uname = "root"
    info.gname = "root"
    return info


def add_bytes(archive: tarfile.TarFile, name: str, data: bytes, mode: int) -> None:
    """Add bytes under deterministic metadata."""
    archive.addfile(tar_info(name, mode, len(data)), io.BytesIO(data))


def zip_info(name: str, mode: int) -> zipfile.ZipInfo:
    """Create deterministic ZIP member metadata."""
    info = zipfile.ZipInfo(name, ZIP_DATE)
    info.compress_type = zipfile.ZIP_DEFLATED
    info.create_system = 3
    info.external_attr = mode << 16
    return info


def read_member(path: Path, bytes_max: int) -> bytes:
    """Read a nonempty member within the installed updater's bound."""
    with path.open("rb") as stream:
        size = os.fstat(stream.fileno()).st_size
        if not 0 < size <= bytes_max:
            raise ValueError(
                f"release member {path} is {size} bytes, expected 1 to {bytes_max}"
            )
        data = stream.read(bytes_max + 1)
    if not 0 < len(data) <= bytes_max:
        raise ValueError(f"release member {path} changed size during packaging")
    return data


def package_release(
    repository: Path,
    tag: str,
    target: str,
    binary: Path,
    notices: Path,
    output: Path,
) -> Path:
    """Create deterministic Rift release archive."""
    name = archive_name(tag, target)
    if not binary.is_file():
        raise ValueError(f"release binary missing: {binary}")
    if target not in WINDOWS_TARGETS and not os.access(binary, os.X_OK):
        raise ValueError(f"release binary is not executable: {binary}")

    root = name.removesuffix(".zip").removesuffix(".tar.gz")
    members = (
        (
            f"{root}/{binary_name(target)}",
            read_member(binary, UPDATE_BINARY_BYTES_MAX),
            0o755,
        ),
        (
            f"{root}/README.md",
            read_member(repository / "README.md", UPDATE_DOCUMENT_BYTES_MAX),
            0o644,
        ),
        (
            f"{root}/LICENSE.md",
            license_document(repository, notices),
            0o644,
        ),
    )

    output.mkdir(parents=True, exist_ok=True)
    destination = output / name
    temporary = destination.with_suffix(f"{destination.suffix}.tmp")
    if target in WINDOWS_TARGETS:
        with zipfile.ZipFile(temporary, "w", compresslevel=9) as archive:
            for member_name, data, mode in members:
                archive.writestr(zip_info(member_name, mode), data)
    else:
        with (
            temporary.open("wb") as raw,
            gzip.GzipFile(
                fileobj=raw, mode="wb", filename="", mtime=SOURCE_DATE_EPOCH
            ) as zipped,
            tarfile.open(fileobj=zipped, mode="w") as archive,
        ):
            for member_name, data, mode in members:
                add_bytes(archive, member_name, data, mode)
    size = temporary.stat().st_size
    if size > UPDATE_ARCHIVE_BYTES_MAX:
        temporary.unlink()
        raise ValueError(
            f"release archive {name} is {size} bytes, exceeds {UPDATE_ARCHIVE_BYTES_MAX}"
        )
    temporary.replace(destination)
    return destination


def checksum_manifest(tag: str, directory: Path) -> Path:
    """Write manifest after verifying all target archives exist."""
    release_version(tag)
    expected = {archive_name(tag, target) for target in SUPPORTED_TARGETS}
    manifest = directory / f"rift-{tag}-checksums.sha256"
    actual = {
        path.name
        for path in directory.glob(f"rift-{tag}-*")
        if path.is_file() and path != manifest
    }
    if actual != expected:
        missing = sorted(expected - actual)
        unexpected = sorted(actual - expected)
        raise ValueError(
            f"release archives differ; missing={missing}, unexpected={unexpected}"
        )

    lines = []
    for name in sorted(expected):
        digest = hashlib.sha256((directory / name).read_bytes()).hexdigest()
        lines.append(f"{digest}  {name}\n")
    manifest.write_text("".join(lines), encoding="utf-8")
    return manifest
