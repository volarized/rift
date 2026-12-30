"""Loopback acceptance recovery and export intake of the development OTLP collector."""

from __future__ import annotations

import asyncio
import socket
import sys
import threading
import unittest
from contextlib import closing
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import AsyncMock, patch
from urllib.request import Request, urlopen

from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
    ExportLogsServiceRequest,
)

from rift_dev import trace
from rift_dev.nextest_run import (
    IN_FLIGHT_MESSAGE,
    ArtifactStore,
    CaseIdentity,
    Outcome,
    TestEvent,
    pace,
)


class _WindowsAcceptError(OSError):
    def __init__(self, code: int) -> None:
        super().__init__("simulated Windows accept error")
        self.winerror = code


class AcceptRetryTests(unittest.IsolatedAsyncioTestCase):
    async def test_one_transient_disconnect_can_retry(self) -> None:
        accepted = object()
        accept = AsyncMock(
            side_effect=[
                _WindowsAcceptError(trace.WINDOWS_ERROR_NETNAME_DELETED),
                accepted,
            ]
        )
        with socket.socket() as listener:
            self.assertIs(
                await trace._accept_after_windows_disconnect(accept, listener), accepted
            )
        self.assertEqual(accept.await_count, 2)

    async def test_other_errors_and_cancellation_leave_accept_unchanged(self) -> None:
        for error in (_WindowsAcceptError(5), asyncio.CancelledError()):
            with self.subTest(error=type(error)), socket.socket() as listener:
                accept = AsyncMock(side_effect=error)
                with self.assertRaises(type(error)) as failure:
                    await trace._accept_after_windows_disconnect(accept, listener)
                self.assertIs(failure.exception, error)
                self.assertEqual(accept.await_count, 1)

    async def test_repeated_disconnect_or_closed_listener_is_not_retried_forever(
        self,
    ) -> None:
        for close, attempts in ((False, 2), (True, 1)):
            with self.subTest(close=close), socket.socket() as listener:
                if close:
                    listener.close()
                error = _WindowsAcceptError(trace.WINDOWS_ERROR_NETNAME_DELETED)
                accept = AsyncMock(side_effect=error)
                with self.assertRaises(OSError) as failure:
                    await trace._accept_after_windows_disconnect(accept, listener)
                self.assertIs(failure.exception, error)
                self.assertEqual(accept.await_count, attempts)


class RequestAccountingTests(unittest.TestCase):
    def test_nextest_retains_an_unread_disconnect_without_a_collection_error(
        self,
    ) -> None:
        abandoned = trace.ExportRequest(
            request_id=1,
            path=trace.TRACES_PATH,
            arrived_unix_nano=1,
            finished_unix_nano=3,
            intended_status=400,
            outcome="disconnect",
        )
        failed_requests = [
            replace(abandoned, request_id=2, body_read_unix_nano=2),
            replace(abandoned, request_id=3, body_read_unix_nano=2, outcome="protobuf"),
            replace(
                abandoned, request_id=4, intended_status=500, outcome="receiver-error"
            ),
        ]
        strict_request = replace(abandoned, request_id=5)

        with TemporaryDirectory() as directory:
            path = Path(directory) / "telemetry.jsonl.gz"
            with closing(ArtifactStore(path, {})) as artifact:
                artifact.request(abandoned, allow_unread_disconnect=True)
                self.assertEqual(artifact.request_errors, 0)
                for request in failed_requests:
                    artifact.request(request, allow_unread_disconnect=True)
                self.assertEqual(artifact.request_errors, len(failed_requests))
                artifact.request(strict_request)
                self.assertEqual(artifact.request_errors, len(failed_requests) + 1)

            self.assertEqual(
                list(ArtifactStore.read(path)),
                [abandoned, *failed_requests, strict_request],
            )


class TelemetryArtifactTests(unittest.TestCase):
    def test_records_from_one_process_fit_and_round_trip_in_order(self) -> None:
        resource = (
            ("process.pid", "1234"),
            ("service.instance.id", "44444444-3333-2222-1111-000000000000"),
            ("nextest.test_name", "tests::retains_histograms"),
            ("test.case.name", "run:binary$tests::retains_histograms"),
            ("telemetry.sdk.name", "opentelemetry"),
        )
        at = 1_798_604_653_033_889_000
        # Order and repeated attribute keys are part of the record.
        attrs = (("component", "émission"), ("component", "test"), ("state", "ready"))
        point = trace.MetricPoint(
            "traces.span.metrics.duration",
            "histogram",
            "s",
            "cumulative",
            attrs,
            resource,
            at,
            at,
            0.125,
            1,
            (0.25, 1.0),
            (1, 0, 0),
            ("rift-collector", "1.0"),
        )
        trace_id = "0123456789abcdef" * 2
        span_id = "0123456789abcdef"
        span = trace.SpanRecord(
            "request",
            trace_id,
            span_id,
            at - 999,
            at,
            attrs,
            instance="instance",
            resource=resource,
            parent_span_id="parent",
            status_code=2,
            status_message="failed",
            kind=3,
        )
        log = trace.LogEntry(
            at, "INFO", "a message\ncontinued", attrs, resource, trace_id, span_id
        )
        requests = trace.ExportRequest(
            request_id=1,
            path=trace.METRICS_PATH,
            arrived_unix_nano=at,
            intended_status=200,
            outcome="ok",
            identities=(trace.RequestIdentity("case", "1234", "instance", True),),
        )
        records: list[
            trace.LogEntry | trace.SpanRecord | trace.MetricPoint | trace.ExportRequest
        ] = [
            replace(point, time_unix_nano=at + i * 1_000 + i % 7) for i in range(24_000)
        ]
        records[999:999] = [span, log, requests]
        records.extend(
            (
                replace(log, time_unix_nano=0, resource=()),
                replace(
                    point,
                    start_time_unix_nano=0,
                    time_unix_nano=at,
                    value=0.0,
                    count=0,
                    bucket_counts=(0, 0, 0),
                ),
                replace(
                    point,
                    start_time_unix_nano=0,
                    time_unix_nano=at - 1,
                    value=-0.0,
                    count=0,
                    bucket_counts=(0, 0, 0),
                ),
                replace(
                    point,
                    scope=("other", ""),
                    temporality="delta",
                    resource=(*resource, ("port", "2")),
                ),
            )
        )
        with TemporaryDirectory() as directory:
            path = Path(directory) / "telemetry.jsonl.gz"
            with closing(ArtifactStore(path, {})) as artifact:
                for index, record in enumerate(records):
                    if isinstance(record, trace.ExportRequest):
                        artifact.request(record)
                    else:
                        artifact.record(record)
                    if index == 11_999:
                        artifact.flush()

            self.assertLess(path.stat().st_size, 30_000)
            self.assertEqual((artifact.retained, artifact.omitted), (len(records), 0))
            restored = list(ArtifactStore.read(path))
            self.assertEqual(restored, records)
            signed_zero = restored[-2]
            assert isinstance(signed_zero, trace.MetricPoint)
            self.assertEqual(float(signed_zero.value).hex(), "-0x0.0p+0")


class StoppedCaseTests(unittest.TestCase):
    def test_a_stopped_case_reports_pauses_its_kept_records_no_longer_show(
        self,
    ) -> None:
        second = 1_000_000_000
        case = CaseIdentity(binary="b", test="t", full_name="b::t", selected=True)
        stopped = TestEvent(
            type="test",
            event="failed",
            name="b::t",
            reason="time limit exceeded",
        )
        outcome = Outcome(case=case, started=True, result=stopped)
        resource = (
            ("nextest.run_id", "00000000-0000-0000-0000-000000000001"),
            ("nextest.binary_id", "b"),
            ("nextest.test_name", "t"),
            ("nextest.attempt", "1"),
            ("nextest.total_attempts", "1"),
            ("test.case.name", "attempt"),
        )
        with TemporaryDirectory() as directory:
            path = Path(directory) / "telemetry.jsonl.gz"
            with closing(ArtifactStore(path, {"b::t": outcome})) as artifact:
                times = (0, 1, 41, *[42] * trace.CASE_LOGS_MAX)
                records = [(at, f"at {at}") for at in times]
                # A timer writes this one while an operation is open, also in a case that
                # hangs.
                records.insert(2, (20, IN_FLIGHT_MESSAGE))
                for at, body in records:
                    artifact.observe(
                        trace.LogEntry(at * second, "INFO", body, (), resource, "", "")
                    )
            held = artifact.telemetry([outcome])["b::t"]
            lines = pace(artifact.stopped["b::t"], 60.0)

        self.assertEqual({entry.body for entry in held.logs}, {"at 42"})
        self.assertEqual(
            lines,
            [
                "stopped after 60.0 s with 20003 log records from 1970-01-01 00:00:00.000Z to 1970-01-01 00:00:42.000Z",
                "no log record for 40.000 s after 1970-01-01 00:00:01.000Z at 1",
                "no log record for 1.000 s after 1970-01-01 00:00:41.000Z at 41",
                "no log record for 1.000 s after 1970-01-01 00:00:00.000Z at 0",
            ],
        )


def _post(endpoint: str, path: str, body: bytes) -> int:
    request = Request(
        endpoint + path, data=body, headers={"Content-Type": trace.PROTOBUF}
    )
    with urlopen(request, timeout=2) as response:
        response.read()
        return response.status


class IntakeTests(unittest.TestCase):
    def test_an_export_is_answered_while_its_store_waits(self) -> None:
        export = ExportLogsServiceRequest()
        export.resource_logs.add().scope_logs.add().log_records.add().body.string_value = "stop stage ended"
        with trace.collector() as running:
            with running.logs.lock:
                status = _post(
                    running.endpoint, trace.LOGS_PATH, export.SerializeToString()
                )
                self.assertEqual(running.logs.received, 0)
            running.settle()
            self.assertEqual(status, 200)
            self.assertEqual(running.logs.received, 1)
            (request,) = running.requests.requests
            self.assertEqual((request.intended_status, request.outcome), (200, "ok"))
            assert request.answered_unix_nano is not None
            assert request.stored_unix_nano is not None
            self.assertLess(request.answered_unix_nano, request.stored_unix_nano)

    def test_a_body_that_does_not_decode_is_recorded_as_a_failed_request(self) -> None:
        with trace.collector() as running:
            status = _post(running.endpoint, trace.LOGS_PATH, b"\xff\xff\xff")
            running.settle()
            self.assertEqual(status, 200)
            (request,) = running.requests.requests
            self.assertEqual(
                (request.intended_status, request.outcome), (400, "protobuf")
            )
            self.assertEqual(running.logs.received, 0)

    def test_a_failed_close_leaves_settle_returning(self) -> None:
        intake = trace.Intake()
        release = threading.Event()

        def wait_for_release() -> None:
            release.wait()

        intake.put(0, wait_for_release)
        try:
            with (
                patch.object(trace, "INTAKE_STOP_SECONDS", 0.05),
                self.assertRaises(RuntimeError),
            ):
                intake.close()
            settled = threading.Thread(target=intake.settle)
            settled.start()
            settled.join(2)
            self.assertFalse(settled.is_alive())
        finally:
            release.set()
            intake.thread.join(2)


if sys.platform == "win32":

    class WindowsCollectorTests(unittest.TestCase):
        def test_following_export_reaches_the_same_listener_after_a_disconnect(
            self,
        ) -> None:
            original_accept = asyncio.IocpProactor.accept
            listeners: list[socket.socket] = []

            def interrupt_accept(
                proactor: asyncio.IocpProactor, listener: socket.socket
            ):
                listeners.append(listener)
                if len(listeners) == 1:
                    result = asyncio.get_running_loop().create_future()
                    result.set_exception(
                        _WindowsAcceptError(trace.WINDOWS_ERROR_NETNAME_DELETED)
                    )
                    return result
                return original_accept(proactor, listener)

            with (
                patch.object(asyncio.IocpProactor, "accept", interrupt_accept),
                trace.collector() as running,
            ):
                request = Request(
                    running.endpoint + trace.METRICS_PATH,
                    data=b"",
                    headers={"Content-Type": trace.PROTOBUF},
                )
                with urlopen(request, timeout=2) as response:
                    self.assertEqual(response.status, 200)
                    response.read()
                self.assertEqual(running.requests.received, 1)
                self.assertGreaterEqual(len(listeners), 2)
                self.assertIs(listeners[0], listeners[1])
