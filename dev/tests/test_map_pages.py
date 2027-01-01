"""Overview reads and ranking checks have separate page budgets."""

import json
import unittest
from unittest.mock import AsyncMock, Mock, call

from mcp import ClientSession, types

from rift_dev.rift_test_client import Client, JsonObject, array_value, object_value


def map_page(page: int, total: int = 203) -> JsonObject:
    pages = (total + 19) // 20
    counts: JsonObject = {
        "page": page,
        "pages": pages,
        "max_results": 20,
        "total": total,
    }
    if page < pages:
        counts["next"] = f"rift://map?page={page + 1}"
    return {
        "revision": "4e1b6c1ab5d6ddbd.1",
        "pagination": counts,
        "hubs": [
            {"symbol": f"rift://symbol/rust/app#item_{i:06}", "references": int(i < 23)}
            for i in range((page - 1) * 20, min(total, page * 20))
        ],
    }


class MapPageTests(unittest.IsolatedAsyncioTestCase):
    async def test_overview_reads_only_the_requested_page(self) -> None:
        def read(uri: str) -> types.ReadResourceResult:
            page = 1 if uri == "rift://map" else int(uri.split("=")[1])
            return types.ReadResourceResult.model_validate(
                {
                    "contents": [
                        {"uri": uri, "mimeType": "text/plain", "text": "workspace map"},
                        {
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": json.dumps(map_page(page)),
                        },
                    ]
                }
            )

        session = Mock(spec=ClientSession)
        session.read_resource = AsyncMock(side_effect=read)
        first = await Client(session).resource("rift://map")
        session.read_resource.assert_awaited_once_with("rift://map")
        self.assertEqual(first, map_page(1))

    async def test_full_and_sampled_walks(self) -> None:
        from rift_dev.corpus_assertions import check_map_pages

        for complete, total, pages, count in (
            (True, 203, range(2, 12), 203),
            (False, 701829, [2, 17546, 35092], 69),
            (False, 40, [2], 40),
            (False, 0, [], 0),
        ):
            client = Mock(spec=Client)
            client.resource = AsyncMock(side_effect=[map_page(i, total) for i in pages])
            symbols = await check_map_pages(
                client, map_page(1, total), complete=complete
            )
            self.assertEqual(len(symbols), count)
            self.assertEqual(
                client.resource.await_args_list,
                [call(f"rift://map?page={i}") for i in pages],
            )

    async def test_rejects_broken_pages_and_boundaries(self) -> None:
        from rift_dev.corpus_assertions import check_map_pages

        for field, value in (
            ("page", 5),
            ("pages", 12),
            ("total", 204),
            ("max_results", 19),
            ("next", "rift://map?page=8"),
            ("revision", "other"),
            ("references", 2),
            ("symbol", "rift://symbol/rust/app#before"),
            ("short", None),
            ("successor", None),
        ):
            with self.subTest(field=field):
                second, middle, last = map_page(2), map_page(6), map_page(11)
                if field == "revision":
                    middle[field] = value
                elif field in ("symbol", "references"):
                    hub = object_value(array_value(second["hubs"], "hubs")[0], "hub")
                    hub[field] = value
                elif field == "short":
                    array_value(last["hubs"], "hubs").pop()
                elif field == "successor":
                    object_value(last["pagination"], "last")["next"] = (
                        "rift://map?page=12"
                    )
                else:
                    object_value(middle["pagination"], "middle")[field] = value
                client = Mock(spec=Client)
                client.resource = AsyncMock(side_effect=[second, middle, last])
                with self.assertRaises(AssertionError):
                    await check_map_pages(client, map_page(1), complete=False)
