"""Decide whether a pull request needs the Rust jobs of `ci`.

A pull request needs them unless every path it changes is under `docs/`, other
than the two installer scripts, or is a Markdown file at the repository root. The paths come from `git diff --no-renames`,
so a file moved out of `crates/` names its old path as well as its new one. Every
failure to read the change decides that the Rust jobs run.

The documentation dependency audit runs on every run but a pull request that leaves
`docs/package.json` and `docs/bun.lock` alone; a failure to read the change runs it.
"""

from __future__ import annotations

import os
import re
from collections.abc import Sequence
from pathlib import Path

from rift_dev.commands import REPOSITORY, CommandFailed, GitCommand

DOCUMENTATION = re.compile(r"docs/.+|[^/]+\.md")
# The installers ship from `docs/public`, and the installer tests read them.
DOCUMENTATION_DEPENDENCIES = frozenset({"docs/package.json", "docs/bun.lock"})
INSTALLERS = frozenset({"docs/public/install.sh", "docs/public/install.ps1"})


def documentation_only(paths: Sequence[str]) -> bool:
    """Whether `paths` is a nonempty set of documentation files alone.

    >>> documentation_only(["docs/content/index.mdx", "README.md"])
    True
    >>> documentation_only(["docs/content/index.mdx", "crates/rift/README.md"])
    False
    >>> documentation_only(["docs/public/install.sh"])
    False
    >>> documentation_only([])
    False
    """
    return bool(paths) and all(
        DOCUMENTATION.fullmatch(path) and path not in INSTALLERS for path in paths
    )


def changed_paths(base: str, repository: Path = REPOSITORY) -> list[str] | None:
    """The paths that differ between `base` and `HEAD`, renames split into the
    deletion and the addition, or None when Git cannot read them."""
    try:
        output = GitCommand(
            repository, "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--"
        ).output(echo_stderr=False)
    except (CommandFailed, OSError):
        return None
    return [path for path in output.split("\0") if path]


def pull_request_paths(event: str, repository: Path = REPOSITORY) -> list[str] | None:
    """The paths a pull request changes, or None for any other event or an unreadable change.

    A pull request run checks out the merge commit, whose first parent is the
    base branch, so the diff against `HEAD^1` is the pull request's whole change.
    """
    if event != "pull_request":
        return None
    paths = changed_paths("HEAD^1", repository)
    if paths is None:
        print("the changed paths could not be read")
        return None
    for path in paths:
        print(path)
    return paths


def rust_needed(event: str, repository: Path = REPOSITORY) -> bool:
    """Whether `ci` runs its Rust jobs for a run started by `event`."""
    paths = pull_request_paths(event, repository)
    return paths is None or not documentation_only(paths)


def docs_dependencies_changed(event: str, repository: Path = REPOSITORY) -> bool:
    """Whether `ci` audits the documentation dependencies for a run started by `event`."""
    paths = pull_request_paths(event, repository)
    return paths is None or not DOCUMENTATION_DEPENDENCIES.isdisjoint(paths)


def main(event: str) -> None:
    """Print the decisions and write them to the step's `GITHUB_OUTPUT`."""
    decisions = {
        "rust": rust_needed(event),
        "docs_dependencies": docs_dependencies_changed(event),
    }
    lines = [f"{name}={str(value).lower()}" for name, value in decisions.items()]
    print("\n".join(lines))
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as file:
            file.write("\n".join(lines) + "\n")
