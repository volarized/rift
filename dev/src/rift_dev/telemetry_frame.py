"""Lossless, independently readable frames of telemetry records."""

from __future__ import annotations

import base64
import math
import struct
from collections import defaultdict
from collections.abc import Iterator
from dataclasses import replace

from pydantic import TypeAdapter
from pydantic_core import from_json, to_json

from rift_dev.trace import (
    Attributes,
    ExportRequest,
    LogEntry,
    MetricPoint,
    Scope,
    SpanRecord,
)

type Record = LogEntry | SpanRecord | MetricPoint | ExportRequest
type TimeDelta = int | str

# Flush small frames even if they contain highly repetitive data. The character
# budget tracks variable-length fields, including those in the frame's tables.
FRAME_RECORDS_MAX = 60_000
FRAME_CHARS_MAX = 24 * 1024 * 1024
LOG, SPAN, METRIC, REQUEST = range(4)
REQUEST_RECORD = TypeAdapter(ExportRequest)
FLOAT = struct.Struct("<d")


def time_delta(nanoseconds: int) -> TimeDelta:
    """Use microseconds when exact, otherwise keep the nanoseconds as text."""
    microseconds, remainder = divmod(nanoseconds, 1000)
    return str(nanoseconds) if remainder else microseconds


def nanoseconds(delta: TimeDelta) -> int:
    return delta * 1000 if isinstance(delta, int) else int(delta)


def json_float(value: float) -> float | str:
    """Keep nonfinite bit patterns in otherwise standard JSON."""
    return value if math.isfinite(value) else FLOAT.pack(value).hex()


def read_float(value: float | str) -> float:
    return FLOAT.unpack(bytes.fromhex(value))[0] if isinstance(value, str) else value


class Identifiers:
    """Record each ID once, in order of its first appearance in the frame."""

    def __init__(self) -> None:
        self.index: dict[str, int] = {}

    def reference(self, value: str) -> int | None:
        if not value:
            return -1
        index = self.index.get(value)
        if index is None:
            self.index[value] = len(self.index)
        return index

    def pack(self, width: int) -> tuple[str, dict[str, str]]:
        packed = bytearray()
        other = {}
        for index, value in enumerate(self.index):
            if len(value) == width * 2:
                try:
                    raw = bytes.fromhex(value)
                except ValueError:
                    pass
                else:
                    if raw.hex() == value:
                        packed.extend(raw)
                        continue
            other[str(index)] = value
        return base64.b64encode(packed).decode("ascii"), other


class IdentifierReader:
    def __init__(self, table: tuple[str, dict[str, str]], width: int) -> None:
        packed, self.other = table
        self.packed = base64.b64decode(packed, validate=True)
        self.width = width
        self.position = 0
        self.seen: list[str] = []

    def resolve(self, reference: int | None) -> str:
        if reference == -1:
            return ""
        if reference is not None:
            return self.seen[reference]
        value = self.other.get(str(len(self.seen)))
        if value is None:
            end = self.position + self.width
            if end > len(self.packed):
                raise ValueError("telemetry identifier table ended early")
            value = self.packed[self.position : end].hex()
            self.position = end
        self.seen.append(value)
        return value


class TelemetryFrame:
    """Store record order and one column per field, including each attribute key.

    Resource and series references apply only within a frame. An unchanged metric
    sample refers to its predecessor for the same resource and series. Times still
    have a row for every sample. When a frame is refused, later frames stay readable.
    """

    def __init__(self) -> None:
        self.order: list[int] = []
        self.rows: list[list[tuple[object, ...]]] = [[], [], [], []]
        self.resources: dict[Attributes, int] = {}
        self.scopes: dict[Scope, int] = {}
        self.symbols: dict[str, int] = {}
        self.attribute_sets: dict[tuple[str, ...], int] = {}
        self.attribute_values: dict[str, list[str]] = defaultdict(list)
        self.series: dict[tuple[object, ...], int] = {}
        self.series_fields: list[tuple[object, ...]] = []
        self.times: dict[tuple[int, int], int] = {}
        self.samples: dict[
            tuple[int, int], tuple[int, bytes, int | None, tuple[int, ...]]
        ] = {}
        self.trace_ids = Identifiers()
        self.span_ids = Identifiers()
        self.chars = 0

    def resource(self, resource: Attributes) -> int:
        index = self.resources.get(resource)
        if index is None:
            index = self.resources[resource] = len(self.resources)
            self.chars += sum(len(key) + len(value) + 8 for key, value in resource)
        return index

    def symbol(self, value: str) -> int:
        index = self.symbols.get(value)
        if index is None:
            index = self.symbols[value] = len(self.symbols)
            self.chars += len(value)
        return index

    def attributes(self, attributes: Attributes) -> int:
        keys = []
        for key, value in attributes:
            keys.append(key)
            self.attribute_values[key].append(value)
            self.chars += len(key) + len(value) + 8
        return self.attribute_sets.setdefault(tuple(keys), len(self.attribute_sets))

    def time(self, kind: int, resource: int, at: int) -> TimeDelta:
        key = (kind, resource)
        previous = self.times.get(key, 0)
        self.times[key] = at
        return time_delta(at - previous)

    def metric(self, resource: int, point: MetricPoint) -> tuple[object, ...]:
        identity = (
            point.name,
            point.kind,
            point.unit,
            point.temporality,
            point.attributes,
            point.scope,
        )
        bounds = struct.pack(f"<{len(point.bounds)}d", *point.bounds)
        key = (*identity, bounds)
        series = self.series.get(key)
        if series is None:
            series = self.series[key] = len(self.series_fields)
            scope = self.scopes.setdefault(point.scope, len(self.scopes))
            self.series_fields.append(
                (*identity[:-1], scope, tuple(map(json_float, point.bounds)))
            )
            self.chars += (
                len(point.name)
                + len(point.kind)
                + len(point.unit)
                + len(point.temporality)
                + sum(map(len, point.scope))
                + sum(len(k) + len(v) + 8 for k, v in point.attributes)
                + 24 * len(point.bounds)
            )
        start, at = point.start_time_unix_nano, point.time_unix_nano
        value = FLOAT.pack(point.value)
        sample = (start, value, point.count, point.bucket_counts)
        previous = self.samples.get((resource, series))
        self.samples[resource, series] = sample
        reading = None
        if previous is None or sample[1:] != previous[1:]:
            reading = (json_float(point.value), point.count, point.bucket_counts)
            self.chars += 24 * len(point.bucket_counts)
        return (
            resource,
            self.time(METRIC, resource, at),
            series,
            time_delta(at - start)
            if previous is None or start != previous[0]
            else None,
            reading,
        )

    def add(self, record: Record) -> None:
        self.chars += 128
        if isinstance(record, ExportRequest):
            kind = REQUEST
            row = (replace(record),)
            self.chars += (
                len(record.path)
                + len(record.outcome)
                + sum(
                    len(identity.test_case or "")
                    + len(identity.pid or "")
                    + len(identity.instance or "")
                    + 64
                    for identity in record.identities
                )
            )
        else:
            resource = self.resource(record.resource)
            if isinstance(record, LogEntry):
                kind = LOG
                row = (
                    resource,
                    self.time(kind, resource, record.time_unix_nano),
                    self.symbol(record.severity),
                    self.symbol(record.body),
                    self.attributes(record.attributes),
                    self.trace_ids.reference(record.trace_id),
                    self.span_ids.reference(record.span_id),
                )
                self.chars += len(record.trace_id) + len(record.span_id)
            elif isinstance(record, SpanRecord):
                kind = SPAN
                row = (
                    resource,
                    self.time(kind, resource, record.end_time_unix_nano),
                    time_delta(record.end_time_unix_nano - record.start_time_unix_nano),
                    self.symbol(record.name),
                    self.trace_ids.reference(record.trace_id),
                    self.span_ids.reference(record.span_id),
                    self.span_ids.reference(record.parent_span_id),
                    self.attributes(record.attributes),
                    self.symbol(record.instance),
                    record.kind,
                    record.status_code,
                    self.symbol(record.status_message),
                )
                self.chars += (
                    len(record.trace_id)
                    + len(record.span_id)
                    + len(record.parent_span_id)
                )
            else:
                kind = METRIC
                row = self.metric(resource, record)
        self.rows[kind].append(row)
        self.order.append(kind)

    def full(self) -> bool:
        return len(self.order) >= FRAME_RECORDS_MAX or self.chars >= FRAME_CHARS_MAX

    def encode(self) -> bytes:
        return (
            to_json(
                (
                    self.order,
                    tuple(self.symbols),
                    tuple(self.resources),
                    tuple(self.scopes),
                    self.span_ids.pack(8),
                    self.trace_ids.pack(16),
                    tuple(self.attribute_sets),
                    self.attribute_values,
                    self.series_fields,
                    [list(zip(*rows, strict=True)) for rows in self.rows],
                )
            )
            + b"\n"
        )


def decode_frame(data: bytes) -> Iterator[Record]:
    (
        order,
        symbols,
        resources,
        scopes,
        span_table,
        trace_table,
        attribute_sets,
        attribute_values,
        series,
        columns,
    ) = from_json(data)
    if len(columns) != 4:
        raise ValueError("telemetry frame must contain four record groups")
    resources = [tuple(map(tuple, resource)) for resource in resources]
    scopes = [tuple(scope) for scope in scopes]
    spans = IdentifierReader(span_table, 8)
    traces = IdentifierReader(trace_table, 16)
    attributes = {key: iter(values) for key, values in attribute_values.items()}
    for fields in series:
        fields[4] = tuple(map(tuple, fields[4]))
        fields[5] = scopes[fields[5]]
        fields[6] = tuple(map(read_float, fields[6]))
    rows = [iter(zip(*group, strict=True)) for group in columns]
    times: dict[tuple[int, int], int] = {}
    samples: dict[
        tuple[int, int], tuple[int, tuple[float, int | None, tuple[int, ...]]]
    ] = {}

    def read_attributes(index: int) -> Attributes:
        pairs = []
        for key in attribute_sets[index]:
            value = next(attributes[key], None)
            if value is None:
                raise ValueError("telemetry attribute column ended early")
            pairs.append((key, value))
        return tuple(pairs)

    for kind in order:
        if kind not in (LOG, SPAN, METRIC, REQUEST):
            raise ValueError("invalid telemetry record kind")
        row = next(rows[kind], None)
        if row is None:
            raise ValueError("telemetry record group ended early")
        if kind == REQUEST:
            yield REQUEST_RECORD.validate_python(row[0])
            continue

        resource, delta, *fields = row
        key = (kind, resource)
        at = times[key] = times.get(key, 0) + nanoseconds(delta)
        if kind == LOG:
            severity, body, attrs, trace, span = fields
            yield LogEntry(
                at,
                symbols[severity],
                symbols[body],
                read_attributes(attrs),
                resources[resource],
                traces.resolve(trace),
                spans.resolve(span),
            )
        elif kind == SPAN:
            (
                duration,
                name,
                trace,
                span,
                parent,
                attrs,
                instance,
                span_kind,
                status,
                message,
            ) = fields
            yield SpanRecord(
                symbols[name],
                traces.resolve(trace),
                spans.resolve(span),
                at - nanoseconds(duration),
                at,
                read_attributes(attrs),
                symbols[instance],
                resources[resource],
                spans.resolve(parent),
                status,
                symbols[message],
                span_kind,
            )
        else:
            series_id, start_delta, reading = fields
            identity = (resource, series_id)
            if start_delta is None or reading is None:
                if identity not in samples:
                    raise ValueError("telemetry metric has no previous sample")
                previous_start, previous_reading = samples[identity]
            else:
                previous_start, previous_reading = 0, (0.0, None, ())
            start = (
                previous_start if start_delta is None else at - nanoseconds(start_delta)
            )
            if reading is None:
                reading = previous_reading
            else:
                reading = (read_float(reading[0]), reading[1], tuple(reading[2]))
            samples[identity] = start, reading
            name, metric_kind, unit, temporality, attrs, scope, bounds = series[
                series_id
            ]
            value, count, buckets = reading
            yield MetricPoint(
                name,
                metric_kind,
                unit,
                temporality,
                attrs,
                resources[resource],
                start,
                at,
                value,
                count,
                bounds,
                buckets,
                scope,
            )

    if any(next(row, None) is not None for row in rows):
        raise ValueError("telemetry frame contains unordered records")
