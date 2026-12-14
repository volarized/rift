"""Retry typed local readiness failures under the caller's existing deadline."""

from __future__ import annotations

import asyncio
from typing import Literal

from rift_dev.rift_test_client import Client, JsonObject, ToolFailure, gate_deadline


def retry_local_failure(failure: ToolFailure) -> bool:
    """Recognize registered failures that permit resending the same request.

    >>> failure = ToolFailure("search", "read", "temporarily_unavailable", "read", "same_request")
    >>> retry_local_failure(failure)
    True
    >>> failure.retry = "correct_input"
    >>> retry_local_failure(failure)
    False
    >>> failure.retry = "same_request"
    >>> failure.code = "capability_unavailable"
    >>> retry_local_failure(failure)
    False
    >>> failure.code = "invalid_request"
    >>> retry_local_failure(failure)
    False
    """
    return failure.code == "temporarily_unavailable" and failure.retry == "same_request"


async def settled_local(
    client: Client,
    name: str,
    request: JsonObject,
    *,
    seconds: float,
    poll_seconds: float,
    selection: Literal["current", "captured"] = "captured",
) -> JsonObject:
    """Retry a current read's typed readiness failure until its inherited deadline.

    Captured selections preserve the first result or failure. Successful answers return
    directly; readiness is established by the server before it returns them.

    >>> from types import SimpleNamespace
    >>> from typing import cast
    >>> from unittest.mock import AsyncMock
    >>> ready = {"answer": {"result": "bindings", "variables": [], "bindings": []}}
    >>> failure = ToolFailure("search", "read", "temporarily_unavailable", "read", "same_request")
    >>> call = AsyncMock(side_effect=[failure, ready])
    >>> result = asyncio.run(settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=1, poll_seconds=0, selection="current"))
    >>> result is ready, call.call_count
    (True, 2)

    >>> for terminal in (ToolFailure("search", "read", "capability_unavailable", "read", "operator_action"), ToolFailure("search", "read", "invalid_request", "read", "correct_input")):
    ...     call = AsyncMock(side_effect=terminal)
    ...     try:
    ...         asyncio.run(settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=1.0, poll_seconds=0, selection="current"))
    ...     except ToolFailure as actual:
    ...         assert actual is terminal and call.call_count == 1
    >>> call = AsyncMock(side_effect=failure)
    >>> try:
    ...     asyncio.run(settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=1.0, poll_seconds=0))
    ... except ToolFailure as actual:
    ...     assert actual is failure and call.call_count == 1

    >>> async def inherited_deadline():
    ...     call = AsyncMock(side_effect=failure)
    ...     try:
    ...         async with gate_deadline("outer", 0.01):
    ...             await settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=1.0, poll_seconds=1.0, selection="current")
    ...     except TimeoutError:
    ...         return call.call_count
    >>> asyncio.run(inherited_deadline())
    1

    >>> async def callback_deadline():
    ...     ended = asyncio.Event()
    ...     async def operation(*_):
    ...         try:
    ...             await asyncio.Future()
    ...         finally:
    ...             ended.set()
    ...     call = AsyncMock(side_effect=operation)
    ...     try:
    ...         await settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=0.01, poll_seconds=0, selection="current")
    ...     except TimeoutError:
    ...         return ended.is_set(), call.call_count
    >>> asyncio.run(callback_deadline())
    (True, 1)
    >>> async def cancelled_callback():
    ...     started, ended = asyncio.Event(), asyncio.Event()
    ...     async def operation(*_):
    ...         started.set()
    ...         try:
    ...             await asyncio.Future()
    ...         finally:
    ...             ended.set()
    ...     call = AsyncMock(side_effect=operation)
    ...     task = asyncio.create_task(settled_local(cast(Client, SimpleNamespace(call=call)), "search", {}, seconds=1.0, poll_seconds=0, selection="current"))
    ...     await started.wait()
    ...     task.cancel()
    ...     try:
    ...         await task
    ...     except asyncio.CancelledError:
    ...         return ended.is_set(), call.call_count
    >>> asyncio.run(cancelled_callback())
    (True, 1)
    """
    if request.get("view") is not None:
        selection = "captured"
    async with gate_deadline("local index preparation", seconds):
        while True:
            try:
                return await client.call(name, request)
            except ToolFailure as failure:
                if selection != "current" or not retry_local_failure(failure):
                    raise
            await asyncio.sleep(poll_seconds)
