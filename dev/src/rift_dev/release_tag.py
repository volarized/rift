"""Tag the commit `origin/main` names right now, and push the tag.

The command reads that commit from the remote. Every tag requires a successful
`release-cache` run on that exact commit on `main`. Pushing the tag starts
`rift-release`, which publishes six target archives, the checksum manifest, and the
GitHub release. The same tag starts `rift-release-docs` to build and deploy the
documentation.

The remote reads go through `repository`. Signing and pushing run `git` itself:
it signs with the user's signing configuration, and it authenticates through the
user's credential helper, which dulwich never calls. The push verifies GitHub's
certificate even where the Git configuration turns verification off.
"""

from __future__ import annotations

import json
import re
import tomllib
from urllib.parse import urlsplit

from dulwich.client import GitClient, get_transport_and_path

from rift_dev import repository
from rift_dev.commands import REPOSITORY, Command, CommandFailed, GitCommand, fail

TAG = re.compile(r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
MAIN = b"refs/heads/main"
CACHE_WORKFLOW = "release-cache.yml"


def github_repository(client: GitClient, path: str) -> str:
    """The host, owner, and repository named by a Git remote."""
    address = urlsplit(client.get_url(path))
    name = address.path.removeprefix("/~/").strip("/").removesuffix(".git")
    if address.hostname is None or re.fullmatch(r"[\w.-]+/[\w.-]+", name) is None:
        fail("origin must name a GitHub repository")
    return f"{address.hostname}/{name.lower()}"


def release_repository() -> str:
    """Require the same GitHub repository for reads from origin and pushes to it."""
    fetched = github_repository(*repository.origin())
    pushes = (
        GitCommand(REPOSITORY, "remote", "get-url", "--push", "--all", "origin")
        .output()
        .splitlines()
    )
    if {github_repository(*get_transport_and_path(url)) for url in pushes} != {fetched}:
        fail("release requires the same origin repository for reads and pushes")
    return fetched


def release_cache() -> None:
    """Dispatch the native release builds for main in the release repository."""
    Command(
        "gh",
        "workflow",
        "run",
        CACHE_WORKFLOW,
        "--repo",
        release_repository(),
        "--ref",
        "main",
    ).run()


def require_release_cache(commit: str, release_repo: str) -> None:
    """Require a successful release-cache run for this exact commit on main."""
    runs = json.loads(
        Command(
            "gh",
            "run",
            "list",
            "--repo",
            release_repo,
            "--workflow",
            CACHE_WORKFLOW,
            "--branch",
            "main",
            "--commit",
            commit,
            "--status",
            "success",
            "--json",
            "headSha,conclusion",
        ).output()
    )
    if not any(
        run["headSha"] == commit and run["conclusion"] == "success" for run in runs
    ):
        fail(
            f"no release-cache run passed on {commit}. "
            "Run `just release-cache` and wait for it to pass before tagging."
        )


def declared_version(manifest: str) -> str:
    """The workspace version a root `Cargo.toml` declares."""
    return tomllib.loads(manifest)["workspace"]["package"]["version"]


def release(tag: str) -> None:
    """Sign `tag` onto `origin/main` after the version and release-cache checks."""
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
    release_repo = release_repository()
    require_release_cache(commit.decode(), release_repo)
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
            "--no-follow-tags",
            "origin",
            f"refs/tags/{tag}",
        ).run()
    except CommandFailed:
        GitCommand(REPOSITORY, "tag", "--delete", tag).run()
        raise
    print(
        f"{tag} pushed. Watch with `gh run list --repo {release_repo} --workflow rift-release`."
    )
