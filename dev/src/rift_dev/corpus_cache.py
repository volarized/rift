"""Fetch and verify immutable corpus trees."""

from __future__ import annotations

import dataclasses
import os
import re
import shutil
import tempfile
import tomllib
from pathlib import Path, PurePosixPath

from rift_dev.commands import GitCommand
from rift_dev.config import CorpusPins

PINS = Path(__file__).resolve().parents[3] / "crates/rift/tests/corpus/pins.toml"
GIT_SECONDS_MAX = 600.0
GIT_OUTPUT_BYTES_MAX = 16 * 1024 * 1024
TREE_FILES_MAX = 100_000


@dataclasses.dataclass(frozen=True)
class Measurement:
    """Counts over Git blobs, including symlink contents."""

    files: int
    bytes: int
    symlinks: int
    depth: int
    package_json: int


@dataclasses.dataclass(frozen=True)
class CheckoutPin:
    """One immutable checkout."""

    name: str
    repository: str
    tag: str
    commit: str

    @property
    def cache(self) -> Path:
        root = Path(
            os.environ.get("RIFT_CORPUS_DIR", "~/.cache/rift-corpus")
        ).expanduser()
        return root.resolve() / self.repository.replace("/", "-") / self.commit

    def verify(self, root: Path) -> None:
        """Refuse a cache that moved, changed, or lost Git objects."""
        self._verify_tree(root)
        missing = missing_history_objects(root, self.commit)
        if missing:
            raise RuntimeError(
                f"{self.name}: {len(missing)} history objects are missing, first {missing[0]}; "
                "run just corpus-sync before testing"
            )

    def _verify_tree(self, root: Path) -> None:
        """Verify the pinned bytes before any repair fetch changes the object store."""
        head = git(root, "rev-parse", "HEAD").output_bytes().decode().strip()
        if head != self.commit:
            raise RuntimeError(
                f"{self.name}: expected commit {self.commit}, observed {head}"
            )
        if git(
            root, "status", "--porcelain", "--untracked-files=all", "--ignored=matching"
        ).output_bytes():
            raise RuntimeError(f"{self.name}: cached checkout changed; restore {root}")

    def sync(self) -> Path:
        """Publish a verified depth-50 checkout by renaming its temporary directory."""
        destination = self.cache
        if destination.exists():
            self._verify_tree(destination)
            if missing_history_objects(destination, self.commit):
                git(
                    destination,
                    "fetch",
                    "--quiet",
                    "--depth=50",
                    "--no-filter",
                    "--refetch",
                    "--no-tags",
                    "origin",
                    self.commit,
                ).output_bytes()
            self.verify(destination)
            return destination
        destination.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(
            prefix="fetch-", dir=destination.parent
        ) as temporary:
            checkout = Path(temporary) / "checkout"
            checkout.mkdir()
            git(checkout, "init", "--quiet").output_bytes()
            git(
                checkout,
                "remote",
                "add",
                "origin",
                f"https://github.com/{self.repository}.git",
            ).output_bytes()
            git(
                checkout,
                "fetch",
                "--quiet",
                "--depth=50",
                "--no-tags",
                "origin",
                self.commit,
            ).output_bytes()
            git(checkout, "checkout", "--quiet", "--detach", self.commit).output_bytes()
            self.verify(checkout)
            checkout.rename(destination)
        return destination


@dataclasses.dataclass(frozen=True)
class Pin(CheckoutPin):
    """A load test checkout with independently recorded measurements."""

    measurement: Measurement
    oversized_path: str
    oversized_bytes: int
    seconds: int
    unparsed_path: str = ""
    unparsed_bytes: int = 0

    def _verify_tree(self, root: Path) -> None:
        super()._verify_tree(root)
        observed = measure(
            git(root, "ls-tree", "-r", "-l", "-z", self.commit).output_bytes()
        )
        if observed != self.measurement:
            raise RuntimeError(
                f"{self.name}: expected {self.measurement}, observed {observed}; remeasure the pin"
            )
        for role, relative, size in (
            ("oversized", self.oversized_path, self.oversized_bytes),
            ("unparsed", self.unparsed_path, self.unparsed_bytes),
        ):
            path = root / relative
            if relative and (
                not path.is_file() or path.is_symlink() or path.stat().st_size != size
            ):
                raise RuntimeError(
                    f"{self.name}: {role} path or byte count changed: {relative}"
                )

    def checkout(self, destination: Path, *, depth: int = 50) -> None:
        """Copy a disposable tree while the verified cache remains untouched.

        copytree preserves Git's remote and shallow metadata with every symlink.
        Verification requires all reachable history objects before serving.
        The separate depth-one case uses Git's fetch boundary directly.
        """
        self.verify(self.cache)
        if depth == 50:
            shutil.copytree(self.cache, destination, symlinks=True)
        elif depth == 1:
            destination.mkdir()
            git(destination, "init", "--quiet").output_bytes()
            git(
                destination,
                "remote",
                "add",
                "origin",
                f"https://github.com/{self.repository}.git",
            ).output_bytes()
            git(
                destination,
                "fetch",
                "--quiet",
                "--depth=1",
                "--no-tags",
                "origin",
                self.commit,
            ).output_bytes()
            git(
                destination, "checkout", "--quiet", "--detach", self.commit
            ).output_bytes()
        else:
            raise ValueError("corpus depth must be 1 or 50")
        self.verify(destination)


def missing_history_objects(root: Path, commit: str) -> list[str]:
    """Read missing IDs without Git fetching them or printing every available object."""
    missing = (
        git(root, "rev-list", "--quiet", "--objects", "--missing=print", commit)
        .output_bytes()
        .splitlines()
    )
    for row in missing:
        if re.fullmatch(rb"\?[0-9a-f]{40}", row) is None:
            raise ValueError(f"invalid missing history object: {row!r}")
    return [row[1:].decode("ascii") for row in missing]


def git(root: Path, *arguments: str) -> GitCommand:
    """Git over one corpus checkout, bounded for the largest pinned repository."""
    return (
        GitCommand(root, *arguments)
        .with_timeout(GIT_SECONDS_MAX)
        .with_output_limit(GIT_OUTPUT_BYTES_MAX)
    )


def measure(tree: bytes) -> Measurement:
    """Measure NUL-delimited `git ls-tree -r -l -z` records without path unquoting."""
    rows = tree.split(b"\0")
    if len(rows) > TREE_FILES_MAX + 1 or rows[-1] != b"":
        raise ValueError("Git tree is incomplete or exceeds 100000 records")
    files = size = symlinks = depth = manifests = 0
    for row in rows[:-1]:
        header, raw_path = row.split(b"\t", 1)
        mode, kind, _identity, raw_size = header.split()
        if kind == b"commit":
            continue
        if kind != b"blob" or mode not in (b"100644", b"100755", b"120000"):
            raise ValueError(f"unsupported Git entry: {header!r}")
        path = PurePosixPath(raw_path.decode("utf-8"))
        byte_count = int(raw_size)
        if byte_count < 0 or path.is_absolute() or ".." in path.parts:
            raise ValueError(f"invalid Git entry: {row!r}")
        files += 1
        size += byte_count
        symlinks += mode == b"120000"
        depth = max(depth, len(path.parts) - 1)
        manifests += path.name == "package.json"
    return Measurement(files, size, symlinks, depth, manifests)


def read_pins(path: Path) -> CorpusPins:
    """Read and validate the corpus pin file."""
    with path.open("rb") as stream:
        return CorpusPins.model_validate(tomllib.load(stream))


def index_pins(path: Path = PINS) -> dict[str, CheckoutPin]:
    """Read the pinned checkouts named by the index floor tests."""
    return {
        name: CheckoutPin(name, pin.repository, pin.tag, pin.commit)
        for name, pin in read_pins(path).index.items()
    }


def pins(path: Path = PINS) -> dict[str, Pin]:
    """Read the load test pins with their recorded measurements."""
    document = read_pins(path)
    result: dict[str, Pin] = {}
    for name in ("bun", "nextjs", "fastapi"):
        row = getattr(document, name)
        result[name] = Pin(
            name,
            row.repository,
            row.tag,
            row.commit,
            Measurement(
                row.files, row.bytes, row.symlinks, row.depth, row.package_json
            ),
            row.oversized_path,
            row.oversized_bytes,
            row.seconds,
            row.unparsed_path,
            row.unparsed_bytes,
        )
    return result
