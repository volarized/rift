"""Decide whether a pull request needs the Rust jobs of `ci`.

A pull request needs them unless every path it changes is under `docs/`, other
than the two installer scripts, or is a Markdown file at the repository root. The paths come from `git diff --no-renames`,
so a file moved out of `crates/` names its old path as well as its new one. Every
failure to read the change decides that the Rust jobs run.
"""

from __future__ import annotations

import os
import re
from collections.abc import Sequence
from pathlib import Path

from rift_dev.commands import REPOSITORY, CommandFailed, GitCommand

DOCUMENTATION = re.compile(r"docs/.+|[^/]+\.md")
# The installers ship from `docs/public`, and the installer tests read them.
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


def rust_needed(event: str, repository: Path = REPOSITORY) -> bool:
    """Whether `ci` runs its Rust jobs for a run started by `event`.

    A pull request run checks out the merge commit, whose first parent is the
    base branch, so the diff against `HEAD^1` is the pull request's whole change.
    """
    if event != "pull_request":
        return True
    paths = changed_paths("HEAD^1", repository)
    if paths is None:
        print("the changed paths could not be read; the Rust jobs run")
        return True
    for path in paths:
        print(path)
    return not documentation_only(paths)


def main(event: str) -> None:
    """Print the decision and write it to the step's `GITHUB_OUTPUT`."""
    decision = "true" if rust_needed(event) else "false"
    print(f"rust={decision}")
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as file:
            file.write(f"rust={decision}\n")
