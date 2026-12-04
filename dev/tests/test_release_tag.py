"""A release requires a successful release-cache run on the commit it tags."""

from __future__ import annotations

import json
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from unittest.mock import Mock, patch

from rift_dev import release_tag

FETCH_URL = "https://github.com/example/rift.git"
PUSH_URL = "git@github.com:example/rift.git"
RELEASE_REPO = "github.com/example/rift"


class ReleaseTagTests(unittest.TestCase):
    def test_only_a_successful_cache_run_for_current_main_allows_a_tag(self) -> None:
        commit = "a" * 40
        unsuccessful = {"headSha": commit, "conclusion": "failure"}
        older = {"headSha": "b" * 40, "conclusion": "success"}
        succeeded = {"headSha": commit, "conclusion": "success"}
        for runs, allowed in (
            ([], False),
            ([unsuccessful, older], False),
            ([succeeded], True),
        ):
            with (
                self.subTest(runs=runs),
                patch.object(release_tag, "repository") as repository,
                patch.object(release_tag, "Command") as command,
                patch.object(release_tag, "GitCommand") as git,
                patch.dict("os.environ", {"GH_REPO": "github.com/elsewhere/rift"}),
                redirect_stderr(StringIO()) as errors,
                redirect_stdout(StringIO()),
            ):
                repository.remote_ref.return_value = None
                repository.fetch.return_value = commit.encode()
                repository.file_at.return_value = (
                    b'[workspace.package]\nversion = "1.2.3"'
                )
                client = Mock()
                client.get_url.return_value = FETCH_URL
                repository.origin.return_value = (client, "/example/rift.git")
                command.return_value.output.return_value = json.dumps(runs)
                git.return_value.output.return_value = PUSH_URL
                if allowed:
                    release_tag.release("v1.2.3")
                    self.assertEqual(git.return_value.run.call_count, 2)
                    git.assert_called_with(
                        release_tag.REPOSITORY,
                        "-c",
                        "http.sslVerify=true",
                        "push",
                        "--quiet",
                        "--no-follow-tags",
                        "origin",
                        "refs/tags/v1.2.3",
                    )
                else:
                    with self.assertRaises(SystemExit) as stopped:
                        release_tag.release("v1.2.3")
                    self.assertEqual(stopped.exception.code, 1)
                    self.assertIn(
                        f"no release-cache run passed on {commit}", errors.getvalue()
                    )
                    git.return_value.run.assert_not_called()
                command.assert_called_once_with(
                    "gh",
                    "run",
                    "list",
                    "--repo",
                    RELEASE_REPO,
                    "--workflow",
                    "release-cache.yml",
                    "--branch",
                    "main",
                    "--commit",
                    commit,
                    "--status",
                    "success",
                    "--json",
                    "headSha,conclusion",
                )

    def test_release_cache_dispatch_uses_the_same_origin_repository(self) -> None:
        with (
            patch.object(release_tag, "repository") as repository,
            patch.object(release_tag, "Command") as command,
            patch.object(release_tag, "GitCommand") as git,
            patch.dict("os.environ", {"GH_REPO": "github.com/elsewhere/rift"}),
            redirect_stderr(StringIO()),
        ):
            client = Mock()
            client.get_url.return_value = FETCH_URL
            repository.origin.return_value = (client, "/example/rift.git")
            git.return_value.output.return_value = "git@github.com:elsewhere/rift.git"
            with self.assertRaises(SystemExit):
                release_tag.release_cache()
            command.assert_not_called()

            git.return_value.output.return_value = PUSH_URL
            release_tag.release_cache()
            command.assert_called_once_with(
                "gh",
                "workflow",
                "run",
                "release-cache.yml",
                "--repo",
                RELEASE_REPO,
                "--ref",
                "main",
            )
            command.return_value.run.assert_called_once_with()
