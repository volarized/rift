"""Tag the commit `origin/main` names right now, and push the tag.

The command reads that commit from the remote, so the local checkout's branch and
its uncommitted work decide nothing. When a dependency or the toolchain changed
since the last tag, the command first requires a passed `release-cache` run on that
commit, so the release build finds its dependencies in the build cache. Pushing the tag starts `rift-release`: six
target archives, the checksum manifest, and the GitHub release. The same tag
starts `rift-release-docs` to build and deploy the documentation.

The remote reads go through `repository`. Signing and pushing run `git` itself:
it signs with the user's signing configuration, and it authenticates through the
user's credential helper, which dulwich never calls. The push verifies GitHub's
certificate even where the Git configuration turns verification off.
"""

from __future__ import annotations

import json
import re
import tomllib

from rift_dev import repository
from rift_dev.commands import REPOSITORY, Command, CommandFailed, GitCommand, fail

TAG = re.compile(r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
MAIN = b"refs/heads/main"
# A moved dependency or toolchain makes the release build compile crates the
# build cache does not hold: `v0.0.107` missed 211 to 298 crates per target and
# two targets crossed the build's limit. `release-cache` compiles them first.
LOCKFILE = "Cargo.lock"
TOOLCHAIN = "rust-toolchain.toml"
CACHE_WORKFLOW = "release-cache.yml"


def dependencies(lockfile: str) -> set[tuple[str, str, str]]:
    """The packages a lockfile takes from outside the workspace.

    A workspace package carries no `source`, and its version moves with every
    release, so it says nothing about what the build cache holds.

    >>> sorted(dependencies('''
    ... [[package]]
    ... name = "rift"
    ... version = "0.0.1"
    ... [[package]]
    ... name = "syn"
    ... version = "3.0.0"
    ... source = "registry+https://github.com/rust-lang/crates.io-index"
    ... '''))
    [('syn', '3.0.0', 'registry+https://github.com/rust-lang/crates.io-index')]
    """
    return {
        (package["name"], package["version"], package["source"])
        for package in tomllib.loads(lockfile).get("package", [])
        if "source" in package
    }


def cache_refusal(changed: list[str], passed_runs: int, commit: str) -> str | None:
    """Why `commit` cannot be tagged yet, when its release build would start cold.

    >>> cache_refusal([], 0, "abc") is None
    True
    >>> cache_refusal(["dependencies"], 1, "abc") is None
    True
    >>> print(cache_refusal(["dependencies"], 0, "abc"))
    dependencies changed since the last tag and no release-cache run passed on abc; run `just release-cache`, wait for it to pass, then tag
    """
    if not changed or passed_runs:
        return None
    return (
        f"{' and '.join(changed)} changed since the last tag and no release-cache run "
        f"passed on {commit}; run `just release-cache`, wait for it to pass, then tag"
    )


def require_release_cache(commit: str) -> None:
    """Refuses a tag whose release build would compile moved dependencies itself."""
    GitCommand(REPOSITORY, "fetch", "--quiet", "--tags", "origin").run()
    last = (
        GitCommand(
            REPOSITORY, "describe", "--tags", "--abbrev=0", "--match", "v*.*.*", commit
        )
        .output()
        .strip()
    )

    def at(revision: str, file: str) -> str:
        return GitCommand(REPOSITORY, "show", f"{revision}:{file}").output()

    changed = [
        name
        for name, moved in (
            (
                "dependencies",
                dependencies(at(last, LOCKFILE)) != dependencies(at(commit, LOCKFILE)),
            ),
            ("the toolchain", at(last, TOOLCHAIN) != at(commit, TOOLCHAIN)),
        )
        if moved
    ]
    if not changed:
        return
    runs = json.loads(
        Command(
            "gh",
            "run",
            "list",
            "--workflow",
            CACHE_WORKFLOW,
            "--commit",
            commit,
            "--status",
            "success",
            "--json",
            "databaseId",
        ).output()
    )
    refusal = cache_refusal(changed, len(runs), commit)
    if refusal is not None:
        fail(refusal)


def declared_version(manifest: str) -> str:
    """The workspace version a root `Cargo.toml` declares."""
    return tomllib.loads(manifest)["workspace"]["package"]["version"]


def release(tag: str) -> None:
    """Signs `tag` onto `origin/main` once the tag is new and the version matches."""
    if not TAG.match(tag):
        fail(f"release tag must match vX.Y.Z: {tag}")
    if repository.remote_ref(f"refs/tags/{tag}".encode()) is not None:
        fail(f"origin already carries {tag}")
    commit = repository.fetch(MAIN)
    manifest = repository.file_at(commit, "Cargo.toml").decode("utf-8")
    declared = declared_version(manifest)
    if declared != tag.removeprefix("v"):
        fail(
            f"origin/main declares {declared}; "
            f"bump the workspace version before tagging {tag}"
        )
    require_release_cache(commit.decode())
    print(f"tagging {repository.summary(commit)}")
    GitCommand(
        REPOSITORY, "tag", "--sign", "--message", f"Rift {tag}", tag, commit.decode()
    ).run()
    try:
        GitCommand(
            REPOSITORY,
            "-c",
            "http.sslVerify=true",
            "push",
            "--quiet",
            "origin",
            f"refs/tags/{tag}",
        ).run()
    except CommandFailed:
        GitCommand(REPOSITORY, "tag", "--delete", tag).run()
        raise
    print(f"{tag} pushed; watch with: gh run list --workflow rift-release")
