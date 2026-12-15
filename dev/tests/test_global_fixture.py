"""Default test processes read the shared empty collection over loopback HTTP."""

from __future__ import annotations

import json
import unittest
from pathlib import Path
from urllib.request import Request, urlopen

from rift_dev.commands import Command
from rift_dev.global_fixture import endpoint
from rift_dev.rift_test_client import Server


class GlobalFixtureTests(unittest.TestCase):
    def test_commands_and_sdk_server_share_the_endpoint(self) -> None:
        command = Command("rift", "mcp").with_environment(
            {"RIFT_GLOBAL_ENDPOINT": "https://example.invalid"}
        )
        environment = command.environment()
        assert environment is not None
        self.assertEqual(environment["RIFT_GLOBAL_ENDPOINT"], endpoint())
        server = Server(Path("/rift"), Path("/workspace"), Path("/logs/server.log"))
        self.assertEqual(server.env["RIFT_GLOBAL_ENDPOINT"], endpoint())

    def test_empty_stats_and_pages(self) -> None:
        for path, body in (
            ("stats", None),
            ("search", b"{}"),
            ("search", b'{"pattern":"beacon"}'),
        ):
            request = Request(f"{endpoint()}/v1/{path}", data=body)
            with urlopen(request, timeout=5) as response:
                value = json.load(response)
            if path == "stats":
                self.assertEqual(value["namespaces"], [])
            else:
                self.assertEqual(value["items"], [])
                self.assertEqual(value["pagination"]["total"], 0)

    def test_explicit_fixture_environment_wins(self) -> None:
        chosen = "http://127.0.0.1:1234/fixture"
        environment = (
            Command("rift").with_env(RIFT_GLOBAL_ENDPOINT=chosen).environment()
        )
        assert environment is not None
        self.assertEqual(environment["RIFT_GLOBAL_ENDPOINT"], chosen)
