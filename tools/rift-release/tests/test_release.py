"""Tests for deterministic Rift release packaging."""

from __future__ import annotations

import hashlib
import re
import stat
import tarfile
import tomllib
import zipfile
from pathlib import Path
from types import SimpleNamespace

import pytest
from rift_release import release
from rift_release.cli import app
from typer.testing import CliRunner

NOTICES = "# Third-party notices\n\n## MIT License\n\n- itoa 1.0.0\n"


def notices_file(directory: Path) -> Path:
    """Write a fixture standing in for cargo-about output."""
    path = directory / "notices.md"
    path.write_text(NOTICES, encoding="utf-8")
    return path


@pytest.mark.parametrize(
    "tag",
    ["1.2.3", "v01.2.3", "v1.2", "v1.2.3-rc.1", "docs-v1.2.3"],
)
def test_release_version_rejects_noncanonical_tag(tag: str) -> None:
    with pytest.raises(ValueError, match="release tag must match"):
        release.release_version(tag)


def test_release_version_accepts_canonical_tag() -> None:
    assert release.release_version("v1.20.3") == "1.20.3"


def test_workspace_version_reports_every_mismatch(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    packages = [
        {"name": "rift", "version": "1.2.3"},
        {"name": "rift-core", "version": "1.2.2"},
    ]
    monkeypatch.setattr(release, "cargo_packages", lambda _repository: packages)
    for name in ("Cargo.lock", "LICENSE.md", "README.md"):
        (tmp_path / name).touch()

    with pytest.raises(ValueError, match="rift-core=1.2.2"):
        release.validate_workspace_version(tmp_path, "v1.2.3")


def test_package_has_exact_files_and_modes(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"#!/bin/sh\necho rift\n")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_text("Rift\n", encoding="utf-8")
    (tmp_path / "LICENSE.md").write_text("MIT\n", encoding="utf-8")

    archive_path = release.package_release(
        tmp_path,
        "v1.2.3",
        "x86_64-unknown-linux-gnu",
        binary,
        notices_file(tmp_path),
        tmp_path / "dist",
    )
    with tarfile.open(archive_path, "r:gz") as archive:
        members = archive.getmembers()
        assert [member.name for member in members] == [
            "rift-v1.2.3-x86_64-unknown-linux-gnu/rift",
            "rift-v1.2.3-x86_64-unknown-linux-gnu/README.md",
            "rift-v1.2.3-x86_64-unknown-linux-gnu/LICENSE.md",
        ]
        assert stat.S_IMODE(members[0].mode) == 0o755
        assert stat.S_IMODE(members[1].mode) == 0o644
        assert all(member.mtime == 0 for member in members)


def test_windows_package_has_exact_files_and_modes(tmp_path: Path) -> None:
    binary = tmp_path / "rift.exe"
    binary.write_bytes(b"windows binary")
    (tmp_path / "README.md").write_text("Rift\n", encoding="utf-8")
    (tmp_path / "LICENSE.md").write_text("MIT\n", encoding="utf-8")

    archive_path = release.package_release(
        tmp_path,
        "v1.2.3",
        "x86_64-pc-windows-msvc",
        binary,
        notices_file(tmp_path),
        tmp_path / "dist",
    )
    with zipfile.ZipFile(archive_path) as archive:
        members = archive.infolist()
        assert [member.filename for member in members] == [
            "rift-v1.2.3-x86_64-pc-windows-msvc/rift.exe",
            "rift-v1.2.3-x86_64-pc-windows-msvc/README.md",
            "rift-v1.2.3-x86_64-pc-windows-msvc/LICENSE.md",
        ]
        assert members[0].date_time == release.ZIP_DATE
        assert members[0].external_attr >> 16 == 0o755
        assert members[1].external_attr >> 16 == 0o644


@pytest.mark.parametrize("target", ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"])
def test_packaging_refuses_binary_above_installed_updater_bound(
    tmp_path: Path, target: str
) -> None:
    binary = tmp_path / release.binary_name(target)
    with binary.open("wb") as stream:
        stream.truncate(128 * 1024 * 1024 + 1)
    binary.chmod(0o755)
    output = tmp_path / "dist"

    with pytest.raises(ValueError, match=r"134217729 bytes, expected 1 to 134217728"):
        release.package_release(
            tmp_path, "v1.2.3", target, binary, notices_file(tmp_path), output
        )
    assert not output.exists()


def test_packaging_refuses_empty_document(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").touch()

    with pytest.raises(ValueError, match=r"README.md is 0 bytes"):
        release.package_release(
            tmp_path,
            "v1.2.3",
            "aarch64-apple-darwin",
            binary,
            notices_file(tmp_path),
            tmp_path / "dist",
        )


def test_packaging_removes_archive_above_download_bound(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(release, "UPDATE_ARCHIVE_BYTES_MAX", 16)
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_bytes(b"readme")
    (tmp_path / "LICENSE.md").write_bytes(b"license")
    output = tmp_path / "dist"

    with pytest.raises(ValueError, match=r"release archive .* exceeds 16"):
        release.package_release(
            tmp_path,
            "v1.2.3",
            "aarch64-apple-darwin",
            binary,
            notices_file(tmp_path),
            output,
        )
    assert not list(output.iterdir())


def test_checksum_manifest_requires_every_target(tmp_path: Path) -> None:
    for target in release.SUPPORTED_TARGETS:
        name = release.archive_name("v1.2.3", target)
        (tmp_path / name).write_bytes(target.encode())

    manifest = release.checksum_manifest("v1.2.3", tmp_path)
    lines = manifest.read_text(encoding="utf-8").splitlines()
    assert len(lines) == len(release.SUPPORTED_TARGETS)
    assert lines == sorted(lines, key=lambda line: line.split("  ")[1])

    (tmp_path / release.archive_name("v1.2.3", release.SUPPORTED_TARGETS[0])).unlink()
    with pytest.raises(ValueError, match="missing"):
        release.checksum_manifest("v1.2.3", tmp_path)


def test_archives_are_reproducible(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_bytes(b"readme")
    (tmp_path / "LICENSE.md").write_bytes(b"license")

    first = release.package_release(
        tmp_path,
        "v1.2.3",
        release.SUPPORTED_TARGETS[0],
        binary,
        notices_file(tmp_path),
        tmp_path / "first",
    )
    second = release.package_release(
        tmp_path,
        "v1.2.3",
        release.SUPPORTED_TARGETS[0],
        binary,
        notices_file(tmp_path),
        tmp_path / "second",
    )
    assert first.read_bytes() == second.read_bytes()

    windows_binary = tmp_path / "rift.exe"
    windows_binary.write_bytes(b"windows")
    first_zip = release.package_release(
        tmp_path,
        "v1.2.3",
        "aarch64-pc-windows-msvc",
        windows_binary,
        notices_file(tmp_path),
        tmp_path / "first",
    )
    second_zip = release.package_release(
        tmp_path,
        "v1.2.3",
        "aarch64-pc-windows-msvc",
        windows_binary,
        notices_file(tmp_path),
        tmp_path / "second",
    )
    assert first_zip.read_bytes() == second_zip.read_bytes()


def test_cli_reports_operation_error(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def reject(_repository: Path, _tag: str) -> None:
        raise ValueError("version mismatch")

    monkeypatch.setattr(release, "validate_workspace_version", reject)
    result = CliRunner().invoke(
        app,
        ["validate-tag", "--tag", "v1.2.3", "--repository", str(tmp_path)],
    )
    assert result.exit_code == 1
    assert "error: version mismatch" in result.stderr


def test_license_member_carries_rift_license_then_notices(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_text("Rift\n", encoding="utf-8")
    (tmp_path / "LICENSE.md").write_text("MIT\n\n", encoding="utf-8")

    archive_path = release.package_release(
        tmp_path,
        "v1.2.3",
        "x86_64-unknown-linux-gnu",
        binary,
        notices_file(tmp_path),
        tmp_path / "dist",
    )
    with tarfile.open(archive_path, "r:gz") as archive:
        member = archive.extractfile("rift-v1.2.3-x86_64-unknown-linux-gnu/LICENSE.md")
        assert member is not None
        assert member.read().decode() == f"MIT\n\n{NOTICES}"


def test_packaging_refuses_notices_without_heading(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_bytes(b"readme")
    (tmp_path / "LICENSE.md").write_bytes(b"license")
    notices = tmp_path / "notices.md"
    notices.write_text("<html></html>\n", encoding="utf-8")

    with pytest.raises(ValueError, match="must start with '# Third-party notices'"):
        release.package_release(
            tmp_path,
            "v1.2.3",
            "aarch64-apple-darwin",
            binary,
            notices,
            tmp_path / "dist",
        )


def test_packaging_refuses_license_with_notices_above_document_bound(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(release, "UPDATE_DOCUMENT_BYTES_MAX", len(NOTICES) + 4)
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    binary.chmod(0o755)
    (tmp_path / "README.md").write_bytes(b"readme")
    (tmp_path / "LICENSE.md").write_bytes(b"license")

    with pytest.raises(ValueError, match="LICENSE.md with notices is"):
        release.package_release(
            tmp_path,
            "v1.2.3",
            "aarch64-apple-darwin",
            binary,
            notices_file(tmp_path),
            tmp_path / "dist",
        )


def test_allowed_licenses_come_from_deny_toml() -> None:
    repository = Path(__file__).resolve().parents[3]
    allowed = release.allowed_licenses(repository)
    assert "MIT" in allowed
    assert "MPL-2.0" in allowed


LOCKED_PACKAGES = [
    {"name": "itoa", "source": "registry+https://github.com/rust-lang/crates.io-index"},
    {
        "name": "ty_ide",
        "source": "git+https://github.com/volarized/ruff?rev=c8a74f4#c8a74f4",
        "manifest_path": "/checkouts/ruff/crates/ty_ide/Cargo.toml",
    },
    {
        "name": "oxrdf",
        "source": "git+https://github.com/oxigraph/oxigraph.git?rev=7dc1266#7dc1266",
        "manifest_path": "/checkouts/oxigraph/lib/oxrdf/Cargo.toml",
    },
]


def test_notices_config_accepts_allow_list_and_clarifies_git_crates() -> None:
    config = tomllib.loads(
        release.notices_config(["Apache-2.0", "MIT"], LOCKED_PACKAGES)
    )

    assert config["accepted"] == ["Apache-2.0", "MIT"]
    assert config["ignore-dev-dependencies"] is True
    assert config["ignore-build-dependencies"] is True
    assert config["private"] == {"ignore": True}
    assert "itoa" not in config
    assert config["ty_ide"]["clarify"] == {
        "license": "MIT",
        "git": [
            {
                "path": "LICENSE",
                "license": "MIT",
                "checksum": release.GIT_LICENSE_FILES[
                    "https://github.com/volarized/ruff"
                ][1][0][2],
            }
        ],
    }
    assert config["oxrdf"]["clarify"]["license"] == "MIT OR Apache-2.0"
    assert [entry["path"] for entry in config["oxrdf"]["clarify"]["git"]] == [
        "LICENSE-MIT",
        "LICENSE-APACHE",
    ]


def test_notices_config_refuses_stale_git_source() -> None:
    with pytest.raises(ValueError, match="no locked package comes from .*oxigraph"):
        release.notices_config(["MIT"], LOCKED_PACKAGES[:2])


def test_notices_runs_cargo_about_with_generated_config(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "deny.toml").write_text(
        '[licenses]\nallow = ["MIT"]\n', encoding="utf-8"
    )
    monkeypatch.setattr(
        release,
        "cargo_metadata",
        lambda _repository, *_arguments: {"packages": LOCKED_PACKAGES},
    )
    calls: list[list[str]] = []

    def cargo_about(command: list[str], **_options: object) -> SimpleNamespace:
        calls.append(command)
        config = Path(command[command.index("--config") + 1])
        assert tomllib.loads(config.read_text(encoding="utf-8"))["accepted"] == ["MIT"]
        output = Path(command[command.index("--output-file") + 1])
        output.write_text(NOTICES, encoding="utf-8")
        return SimpleNamespace(returncode=0, stderr="")

    monkeypatch.setattr(release, "verify_clarifications", lambda *_arguments: None)
    monkeypatch.setattr(release.subprocess, "run", cargo_about)
    output = tmp_path / "dist" / "THIRD_PARTY_NOTICES.md"

    assert release.generate_notices(tmp_path, output) == output
    assert calls[0][:5] == ["cargo", "about", "generate", "--locked", "--fail"]
    assert calls[0][-1] == str(release.NOTICES_TEMPLATE)
    assert release.NOTICES_TEMPLATE.read_text(encoding="utf-8").startswith(
        release.NOTICES_HEADING
    )


@pytest.mark.parametrize(
    ("returncode", "written", "message"),
    [
        (1, NOTICES, "license not accepted"),
        (0, "", r"0 bytes, expected 1 to"),
    ],
)
def test_notices_fail_on_cargo_about_error_or_empty_output(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    returncode: int,
    written: str,
    message: str,
) -> None:
    (tmp_path / "deny.toml").write_text(
        '[licenses]\nallow = ["MIT"]\n', encoding="utf-8"
    )
    monkeypatch.setattr(
        release,
        "cargo_metadata",
        lambda _repository, *_arguments: {"packages": LOCKED_PACKAGES},
    )

    def cargo_about(command: list[str], **_options: object) -> SimpleNamespace:
        Path(command[command.index("--output-file") + 1]).write_text(
            written, encoding="utf-8"
        )
        return SimpleNamespace(returncode=returncode, stderr="license not accepted")

    monkeypatch.setattr(release, "verify_clarifications", lambda *_arguments: None)
    monkeypatch.setattr(release.subprocess, "run", cargo_about)
    with pytest.raises((RuntimeError, ValueError), match=message):
        release.generate_notices(tmp_path, tmp_path / "notices.md")


def test_cli_package_requires_notices(tmp_path: Path) -> None:
    binary = tmp_path / "rift"
    binary.write_bytes(b"rift")
    result = CliRunner().invoke(
        app,
        [
            "package",
            "--binary",
            str(binary),
            "--output",
            str(tmp_path / "dist"),
            "--tag",
            "v1.2.3",
            "--target",
            "aarch64-apple-darwin",
        ],
    )
    assert result.exit_code == 2
    assert "--notices" in re.sub(r"\x1b\[[0-9;]*m", "", result.output)


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        (
            "git+https://github.com/volarized/ruff?rev=a#a",
            "https://github.com/volarized/ruff",
        ),
        (
            "git+https://github.com/volarized/ruff.git#a",
            "https://github.com/volarized/ruff",
        ),
        (
            "git+https://github.com/volarized/ruff/?branch=b",
            "https://github.com/volarized/ruff",
        ),
        ("registry+https://github.com/rust-lang/crates.io-index", None),
        (None, None),
    ],
)
def test_git_repository_normalizes_sources(
    source: str | None, expected: str | None
) -> None:
    assert release.git_repository(source) == expected


def test_notices_config_clarifies_git_suffix_source() -> None:
    config = tomllib.loads(release.notices_config(["MIT"], LOCKED_PACKAGES))
    assert config["oxrdf"]["clarify"]["license"] == "MIT OR Apache-2.0"


def write_checkouts(root: Path) -> dict[str, Path]:
    """Write fixture checkouts whose license files match the clarify checksums' shape."""
    checkouts = {}
    for url, (_expression, files) in release.GIT_LICENSE_FILES.items():
        checkout = root / url.rsplit("/", 1)[1]
        checkout.mkdir()
        for path, license, _checksum in files:
            (checkout / path).write_text(f"{license} fixture\n", encoding="utf-8")
        checkouts[url] = checkout
    return checkouts


def fixture_license_files(
    checkouts: dict[str, Path],
) -> dict[str, tuple[str, tuple[tuple[str, str, str], ...]]]:
    """Clarify table whose checksums are those of the fixture checkouts."""
    return {
        url: (
            expression,
            tuple(
                (
                    path,
                    license,
                    hashlib.sha256((checkouts[url] / path).read_bytes()).hexdigest(),
                )
                for path, license, _checksum in files
            ),
        )
        for url, (expression, files) in release.GIT_LICENSE_FILES.items()
    }


def test_verify_clarifications_reads_the_locked_checkout_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    checkouts = write_checkouts(tmp_path)
    monkeypatch.setattr(release, "GIT_LICENSE_FILES", fixture_license_files(checkouts))
    roots = {
        "/checkouts/ruff/crates/ty_ide/Cargo.toml": checkouts[
            "https://github.com/volarized/ruff"
        ],
        "/checkouts/oxigraph/lib/oxrdf/Cargo.toml": checkouts[
            "https://github.com/oxigraph/oxigraph"
        ],
    }
    monkeypatch.setattr(
        release, "checkout_root", lambda _repository, manifest: roots[str(manifest)]
    )

    release.verify_clarifications(tmp_path, LOCKED_PACKAGES)

    (checkouts["https://github.com/volarized/ruff"] / "LICENSE").write_text(
        "changed\n", encoding="utf-8"
    )
    with pytest.raises(ValueError, match=r"LICENSE has sha256 .*, expected"):
        release.verify_clarifications(tmp_path, LOCKED_PACKAGES)

    (checkouts["https://github.com/volarized/ruff"] / "LICENSE").unlink()
    with pytest.raises(ValueError, match="clarified license file missing"):
        release.verify_clarifications(tmp_path, LOCKED_PACKAGES)


def test_notices_fail_on_clarification_warning_and_print_it(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    (tmp_path / "deny.toml").write_text(
        '[licenses]\nallow = ["MIT"]\n', encoding="utf-8"
    )
    monkeypatch.setattr(
        release,
        "cargo_metadata",
        lambda _repository, *_arguments: {"packages": LOCKED_PACKAGES},
    )
    monkeypatch.setattr(release, "verify_clarifications", lambda *_arguments: None)
    warning = f"WARN {release.CLARIFICATION_FAILURE} for ty_ide\n"

    def cargo_about(command: list[str], **_options: object) -> SimpleNamespace:
        Path(command[command.index("--output-file") + 1]).write_text(
            NOTICES, encoding="utf-8"
        )
        return SimpleNamespace(returncode=0, stderr=warning)

    monkeypatch.setattr(release.subprocess, "run", cargo_about)
    with pytest.raises(RuntimeError, match=release.CLARIFICATION_FAILURE):
        release.generate_notices(tmp_path, tmp_path / "notices.md")
    assert capsys.readouterr().err == warning
