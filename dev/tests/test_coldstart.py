"""The configured crate and the function share a name in the cold start check."""

import unittest
from unittest.mock import AsyncMock, patch

from rift_dev import check_coldstart
from rift_dev.query import incoming_references_request
from rift_dev.rift_test_client import Client, FailureCause, ToolFailure


class ColdStartTests(unittest.IsolatedAsyncioTestCase):
    async def test_missing_engine_reads_the_function_beside_its_crate(self) -> None:
        root = "rift://symbol/rust/beacon_cold"
        function = root + "#beacon_cold"
        source = check_coldstart.SOURCE
        rows = [
            {
                "symbol": {"type": "iri", "value": symbol},
                "name": {"type": "literal", "value": "beacon_cold"},
                "language": {"type": "literal", "value": "rust"},
                "source": {"type": "literal", "value": text},
            }
            for symbol, text in [(root, source), (function, source.rstrip("\n"))]
        ]
        answer = {"answer": {"result": "bindings", "bindings": rows}}
        failure = ToolFailure(
            "search",
            "launch failed",
            "capability_unavailable",
            "launch failed",
            "operator_action",
            causes=[
                FailureCause("launch", "No such file or directory", "operator_action")
            ],
        )
        client = AsyncMock(spec=Client)
        client.call.side_effect = [answer, failure, answer]
        with patch.object(
            check_coldstart,
            "container_command",
            return_value="2026-01-01 00:00:00Z WARN engine.start",
        ):
            await check_coldstart.check_missing_executable(client, "fixture")
        client.call.assert_any_await("search", incoming_references_request(function))
        self.assertEqual(client.call.await_count, 3)
