//! The process's subscriber: stderr, the log capture, and the optional OTLP export, each
//! under a filter of its own.
//!
//! Stderr keeps `RUST_LOG` or the default targets, because that stream belongs to whoever
//! started the process. The capture records under the workspace's `[logs] capture` filter,
//! so a workspace can record itself at debug without an operator exporting an environment
//! variable into the process a proxy spawns detached. The span export reads
//! `RIFT_OTLP_FILTER`; the log record export runs under the capture's filter.

use std::fmt;
use std::io::IsTerminal as _;
use std::sync::Arc;
use std::time::Duration;

use tracing::Subscriber;
use tracing::subscriber::Interest;
use tracing_subscriber::filter::{DynFilterFn, FilterExt as _, LevelFilter, ParseError};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::{Filter, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::{SubscriberInitExt as _, TryInitError};
use tracing_subscriber::{EnvFilter, Layer};

use crate::capture::{LOG_QUEUE_RECORDS, LogSink, log_capture_with};
use crate::drain::{LOG_FLUSH_INTERVAL, LOG_WRITE_RETRY_INTERVAL, LogDeliveryOptions, LogDrain};
use crate::flight::{FlightLayer, FlightTable, StallReport, observe_active};
use crate::metrics::{LOGS_CARDINALITY_LIMIT_DEFAULT, ObservationGuard};
use crate::otlp::{self, OtlpExport};
use crate::render::LevelColor;
use crate::sampler::{SystemProcessReader, observe_process, observe_runtime};
use crate::stderr::{BoundedStderr, SERVER_STDERR_BYTES_MAX, StderrBound, StderrLines};
use crate::subscriptions::LogStream;

/// Default filter keeps dependency diagnostics out of MCP stderr.
pub(crate) const DEFAULT_TRACING_FILTER: &str =
    "rift=info,rift_mcp=info,rift_server=info,rift_index=warn,rift_tracing::runtime=info";
/// Default stderr filter: the default targets, with only the stall reports of the table of
/// operations in flight and no lock waits. Those records reach the capture under its own
/// filter.
pub(crate) const DEFAULT_STDERR_FILTER: &str = "rift=info,rift_mcp=info,rift_server=info,rift_index=warn,\
                                     rift_tracing::runtime=warn,rift_tracing::flight=warn,\
                                     rift_tracing::lock=warn";
/// Stderr filter of a command that serves no workspace: warnings and errors of every rift
/// target. `tracing` matches a directive's target as a prefix, so `rift` covers `rift_mcp`,
/// `rift_server`, `rift_index`, and the lock, flight, and runtime targets of `rift_tracing`,
/// all of which [`DEFAULT_STDERR_FILTER`] already keeps at `warn`. The command prints its own
/// progress and outcome on that terminal; an `info` record would land inside them.
pub(crate) const COMMAND_STDERR_FILTER: &str = "rift=warn";
/// Stderr filter of a command that draws a status block and reports the warnings it
/// collects below it once the block ends: errors of every rift target. A `warn` record
/// would land inside the block.
pub(crate) const STATUS_BLOCK_STDERR_FILTER: &str = "rift=error";
/// Stderr filter of a `--verbose` command: the default targets at `debug`, with only the
/// stall reports of the table of operations in flight.
pub(crate) const VERBOSE_STDERR_FILTER: &str = "rift=debug,rift_mcp=debug,rift_server=debug,\
                                     rift_index=debug,rift_tracing::runtime=debug,\
                                     rift_tracing::flight=warn";

/// How much the process may write to its standard error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StderrPolicy {
    /// Everything the filter admits: the stream belongs to whoever reads it.
    Unbounded,
    /// At most the bytes [`TracingRuntimeBuilder::stderr_limit`] sets,
    /// [`SERVER_STDERR_BYTES_MAX`](crate::SERVER_STDERR_BYTES_MAX) without it: the stream is
    /// the file `rift server start` handed its detached server.
    Bounded,
}

impl StderrPolicy {
    /// The policy for this process, given whether it serves a workspace.
    ///
    /// A server whose stderr is not a terminal is writing into a file or a pipe that
    /// outlives every reader, so it is bounded; every other command, and a server an
    /// operator watches in a terminal, writes freely.
    #[must_use]
    pub fn of_process(serves: bool) -> Self {
        Self::of(serves, std::io::stderr().is_terminal())
    }

    const fn of(serves: bool, terminal: bool) -> Self {
        if serves && !terminal {
            Self::Bounded
        } else {
            Self::Unbounded
        }
    }
}

/// Who reads the process's standard error, which sets the records it shows when neither
/// `RUST_LOG` nor [`TracingRuntimeBuilder::stderr_verbose`] chooses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StderrAudience {
    /// The log of a process that serves a workspace: the default targets at `info`.
    ServerLog,
    /// The terminal of a command that serves no workspace, which prints its own progress and
    /// outcome there: warnings and errors of the rift targets alone.
    Command,
    /// The terminal of a command that draws a status block there and prints the warnings
    /// it collects below the block: errors of the rift targets alone.
    StatusBlock,
}

impl StderrAudience {
    /// The stderr filter without `RUST_LOG`: [`VERBOSE_STDERR_FILTER`] when `verbose`,
    /// otherwise this audience's own default.
    const fn default_filter(self, verbose: bool) -> &'static str {
        match (verbose, self) {
            (true, _) => VERBOSE_STDERR_FILTER,
            (false, Self::ServerLog) => DEFAULT_STDERR_FILTER,
            (false, Self::Command) => COMMAND_STDERR_FILTER,
            (false, Self::StatusBlock) => STATUS_BLOCK_STDERR_FILTER,
        }
    }
}

/// A `[logs] capture` value `tracing` cannot parse as a filter.
#[derive(Debug)]
pub struct LogFilterError(ParseError);

impl fmt::Display for LogFilterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for LogFilterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Checks `filter` in the `RUST_LOG` spelling the capture filter takes.
///
/// # Errors
///
/// Returns [`LogFilterError`] when `filter` is not a list of `target=level` directives
/// `tracing` accepts.
pub fn validate_log_filter(filter: &str) -> Result<(), LogFilterError> {
    parsed_filter(filter).map(|_| ())
}

/// `filter` parsed in the `RUST_LOG` spelling.
pub(crate) fn parsed_filter(filter: &str) -> Result<EnvFilter, LogFilterError> {
    EnvFilter::try_new(filter).map_err(LogFilterError)
}

/// The filter the capture records under: `capture`, the accepted `[logs] capture` value, or
/// the default targets when it is absent or `tracing` cannot parse it.
///
/// The OTLP log record export runs under the same filter, so it carries the records the
/// store keeps; a process without a capture exports under the default targets.
fn capture_filter(capture: Option<&str>) -> EnvFilter {
    capture
        .and_then(|capture| parsed_filter(capture).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT_TRACING_FILTER))
}

/// The capture layer: `sink` under `filter`, asked at every span and event.
pub(crate) fn capture_layer<S>(sink: LogSink, filter: EnvFilter) -> impl Layer<S>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    sink.with_filter(reevaluated(filter))
}

/// A [`TracingRuntimeBuilder::install`] refused by configured limits or by a process
/// whose global subscriber or `log` logger is already installed.
///
/// The installation already in place stays as it was: it keeps receiving every span and
/// event, and the refused builder started no stall report and holds no export.
#[derive(Debug)]
pub enum InstallError {
    /// The process already has a global subscriber or `log` logger.
    AlreadyInstalled(TryInitError),
    /// A configured log limit is outside its accepted range or the OTLP filter is invalid.
    InvalidConfiguration(rift_error::RiftError),
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyInstalled(error) => {
                write!(
                    formatter,
                    "tracing is already installed in this process: {error}"
                )
            }
            Self::InvalidConfiguration(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyInstalled(error) => Some(error),
            Self::InvalidConfiguration(error) => Some(error),
        }
    }
}

/// The installed subscriber's handle, held until the process stops tracing.
///
/// Its OTLP export holds nothing unless an OTLP endpoint variable names a collector;
/// [`TracingRuntime::shutdown`] runs either way.
#[must_use = "the runtime flushes its export only when shut down"]
pub struct TracingRuntime {
    export: OtlpExport,
    stall: Option<StallReport>,
    /// Keeps the table of operations in flight reported in `operation.active`.
    _in_flight: Option<ObservationGuard>,
    logs: LogStream,
    readings: Option<crate::Readings>,
}

/// How long [`TracingRuntime::shutdown`] waits for the OTLP export's final flush and
/// shutdown before the process leaves without them.
pub const OTLP_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
/// Time inside [`OTLP_SHUTDOWN_TIMEOUT`] left for the final log export.
const OTLP_LOG_SHUTDOWN_RESERVE: Duration = Duration::from_millis(50);

impl TracingRuntime {
    /// A builder whose subscriber writes stderr unbounded for `audience`, captures nothing,
    /// and reports no stall.
    pub const fn builder(audience: StderrAudience) -> TracingRuntimeBuilder {
        TracingRuntimeBuilder {
            capture: None,
            stderr: StderrPolicy::Unbounded,
            stderr_audience: audience,
            stderr_limit: SERVER_STDERR_BYTES_MAX,
            stall_delay: None,
            delivery: LogDeliveryOptions {
                queue_records: LOG_QUEUE_RECORDS,
                flush_interval: LOG_FLUSH_INTERVAL,
                retry_interval: LOG_WRITE_RETRY_INTERVAL,
            },
            cardinality_limit: LOGS_CARDINALITY_LIMIT_DEFAULT,
            stderr_color: None,
            stderr_verbose: false,
            readings: false,
            stderr_writer: None,
        }
    }

    /// The in-process readings [`TracingRuntimeBuilder::readings`] asked for.
    #[must_use]
    pub fn readings(&self) -> Option<crate::Readings> {
        self.readings.clone()
    }

    /// The process's OTLP export, for a stop that shuts it down inside its own budget; a
    /// later [`Self::shutdown`] then finds it shut down.
    #[must_use]
    pub fn export(&self) -> OtlpExport {
        self.export.clone()
    }

    /// The captured record stream, with independent bounded subscriptions.
    #[must_use]
    pub const fn logs(&self) -> &LogStream {
        &self.logs
    }

    /// Stops the stall report and joins its task, then flushes buffered spans, log records,
    /// and metric points and shuts the OTLP export down, waiting at most
    /// [`OTLP_SHUTDOWN_TIMEOUT`].
    ///
    /// The caller runs it before either exit path: a normal return drops every other
    /// local first, and `process::exit` past it runs no destructor at all. A traces and
    /// metrics failure is recorded at `WARN` while the log provider remains open. The log
    /// provider shutdown result takes precedence when both phases fail. Neither changes
    /// the process's success status.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ExportShutdownError::TimedOut`] when a phase exceeds its bound, or
    /// [`crate::ExportShutdownError::Failed`] when a provider reports an export or
    /// shutdown failure.
    pub async fn shutdown(self) -> Result<(), crate::ExportShutdownError> {
        self.shutdown_with_timeout(OTLP_SHUTDOWN_TIMEOUT).await
    }

    /// Shuts down a fixture without racing the application's exit budget.
    ///
    /// # Errors
    ///
    /// Returns the same export failures as [`Self::shutdown`].
    #[cfg(any(test, feature = "fixtures"))]
    #[doc(hidden)]
    pub async fn shutdown_for_test(self) -> Result<(), crate::ExportShutdownError> {
        self.shutdown_with_timeout(crate::recorder::TEST_EXPORT_TIMEOUT)
            .await
    }

    async fn shutdown_with_timeout(
        self,
        timeout: Duration,
    ) -> Result<(), crate::ExportShutdownError> {
        let Self {
            export,
            stall,
            _in_flight,
            logs,
            readings: _,
        } = self;
        if let Some(stall) = stall {
            stall.stop().await;
        }
        let deadline = tokio::time::Instant::now() + timeout;

        let providers_deadline = deadline - OTLP_LOG_SHUTDOWN_RESERVE;
        let started = tokio::time::Instant::now();
        let providers = export.shutdown_traces_and_metrics(providers_deadline).await;
        record_shutdown_result(
            &providers,
            "traces and metrics",
            started,
            providers_deadline,
        );

        let result = export.shutdown_logs(deadline).await;
        logs.close();
        result.and(providers)
    }
}

/// The settings [`TracingRuntimeBuilder::install`] composes the subscriber from.
#[derive(Debug)]
#[must_use = "a builder installs nothing until `install` runs"]
pub struct TracingRuntimeBuilder {
    capture: Option<String>,
    stderr: StderrPolicy,
    stderr_audience: StderrAudience,
    stderr_limit: u64,
    stall_delay: Option<Duration>,
    delivery: LogDeliveryOptions,
    cardinality_limit: u32,
    stderr_color: Option<bool>,
    stderr_verbose: bool,
    readings: bool,
    stderr_writer: Option<BoxMakeWriter>,
}

impl TracingRuntimeBuilder {
    /// Sets the accepted `[logs] queue_records` bound for independent capture queues.
    /// The accepted range, 1 through 65,536, is checked by [`Self::install`].
    pub const fn queue_records(mut self, records: usize) -> Self {
        self.delivery.queue_records = records;
        self
    }

    /// Sets the accepted `[logs] flush_interval` between persistence batches.
    /// The accepted range, 1 millisecond through 1 hour, is checked by [`Self::install`].
    pub const fn flush_interval(mut self, interval: Duration) -> Self {
        self.delivery.flush_interval = interval;
        self
    }

    /// Sets the accepted `[logs] retry_interval` for a retained refused batch.
    /// The accepted range, 1 millisecond through 1 hour, is checked by [`Self::install`].
    pub const fn retry_interval(mut self, interval: Duration) -> Self {
        self.delivery.retry_interval = interval;
        self
    }

    /// Sets the accepted `[logs] cardinality_limit` for each metric instrument.
    /// The accepted range, 1 through 65,536, is checked by [`Self::install`].
    pub const fn cardinality_limit(mut self, limit: u32) -> Self {
        self.cardinality_limit = limit;
        self
    }

    /// Records what `filter` admits into the log drain [`Self::install`] returns.
    ///
    /// `filter` is the accepted `[logs] capture` value; a value `tracing` cannot parse
    /// records under the default targets instead.
    pub fn capture(mut self, filter: &str) -> Self {
        self.capture = Some(filter.to_owned());
        self
    }

    /// Bounds or frees the process's standard error.
    pub const fn stderr(mut self, policy: StderrPolicy) -> Self {
        self.stderr = policy;
        self
    }

    /// Colors the level of each stderr line when `color` is true. Without this call the
    /// level is colored when stderr is a terminal and `NO_COLOR` is unset or empty.
    pub const fn stderr_color(mut self, color: bool) -> Self {
        self.stderr_color = Some(color);
        self
    }

    /// Joins an in-process reader to the meter provider, so [`TracingRuntime::readings`]
    /// collects the process's instruments on demand. Without an OTLP metrics endpoint the
    /// provider then holds that reader alone; with one, the export is unchanged.
    pub const fn readings(mut self) -> Self {
        self.readings = true;
        self
    }

    /// Writes each [`StderrPolicy::Unbounded`] stderr record through the writer `make`
    /// returns, one `write_all` per record, in place of the process's standard error. A
    /// command that draws on the terminal passes a writer that clears its drawing first.
    pub fn stderr_writer<W: std::io::Write + 'static>(mut self, make: fn() -> W) -> Self {
        self.stderr_writer = Some(BoxMakeWriter::new(make));
        self
    }

    /// Admits `debug` records of the default targets on stderr when `verbose` is true. A
    /// filter set in `RUST_LOG` wins over both forms.
    pub const fn stderr_verbose(mut self, verbose: bool) -> Self {
        self.stderr_verbose = verbose;
        self
    }

    /// Bounds a [`StderrPolicy::Bounded`] standard error at `bytes`: the writer passes that
    /// many, prints one notice, and discards the rest, counting the discarded bytes in
    /// `log.stderr.discarded`. The log drain's stop records the count.
    ///
    /// `bytes` is the accepted `[logs] stderr_limit` value. Without this call the bound is
    /// [`SERVER_STDERR_BYTES_MAX`](crate::SERVER_STDERR_BYTES_MAX); under
    /// [`StderrPolicy::Unbounded`] it bounds nothing.
    pub const fn stderr_limit(mut self, bytes: u64) -> Self {
        self.stderr_limit = bytes;
        self
    }

    /// Reports each operation, lock wait, or held lock that has stayed open for `delay`:
    /// once per entry, as one `WARN` record of the table of operations in flight with the
    /// reason `stall_delay`. The report's task reads the table every quarter of `delay`,
    /// between a quarter second and five seconds, so a report comes at most that tick late.
    ///
    /// `delay` is the accepted `[logs] stall_delay` value. Without this call the runtime
    /// reports no stall.
    pub const fn stall_delay(mut self, delay: Duration) -> Self {
        self.stall_delay = Some(delay);
        self
    }

    /// Checks accepted log limits before installation allocates any owner.
    fn validate_log_limits(&self) -> Result<(), InstallError> {
        if !(1..=65_536).contains(&self.delivery.queue_records) {
            return Err(InstallError::InvalidConfiguration(
                rift_error::errors::tracing::log_queue_limit()
                    .observed(self.delivery.queue_records as u64)
                    .maximum(65_536_u64)
                    .error(),
            ));
        }
        let out_of_range = |field: &'static str, value: String, range: &'static str| {
            InstallError::InvalidConfiguration(
                rift_error::errors::core::configuration_limit_out_of_range()
                    .with(rift_error::ErrorContext::new("field", field))
                    .with(rift_error::ErrorContext::new("value", value))
                    .with(rift_error::ErrorContext::new("range", range))
                    .error(),
            )
        };
        if !(1..=65_536).contains(&self.cardinality_limit) {
            return Err(out_of_range(
                "logs.cardinality_limit",
                self.cardinality_limit.to_string(),
                "1..=65536",
            ));
        }
        for (field, duration) in [
            ("logs.flush_interval", self.delivery.flush_interval),
            ("logs.retry_interval", self.delivery.retry_interval),
        ] {
            if !(Duration::from_millis(1)..=Duration::from_secs(3_600)).contains(&duration) {
                return Err(out_of_range(field, format!("{duration:?}"), "1ms..=1h"));
            }
        }
        Ok(())
    }

    /// Installs the subscriber as the process's global default, registers the process and
    /// Tokio runtime readings when an OTLP endpoint installed a meter, and starts the stall
    /// report when [`Self::stall_delay`] ran.
    ///
    /// The returned drain exists only when [`Self::capture`] ran; without it the
    /// subscriber has no recording layer and allocates no log queue. The stall report runs
    /// on the calling Tokio runtime, and the runtime readings read it; called outside one,
    /// the runtime reports no stall, reads no runtime, and records a warning.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::InvalidConfiguration`] with `tracing.log_queue_limit`
    /// when `queue_records` is outside 1 through 65,536. Other log limits return
    /// `core.configuration_limit_out_of_range`: `cardinality_limit` accepts 1 through
    /// 65,536, and delivery durations accept 1 millisecond through 1 hour. All limits
    /// are checked before allocating a queue, provider, or subscriber, including when
    /// capture is disabled.
    /// An invalid `RIFT_OTLP_FILTER` returns `tracing.otlp_filter_invalid` before any
    /// exporter is built, including when no endpoint is configured.
    /// Returns [`InstallError::AlreadyInstalled`] when the process has a global subscriber, or a
    /// `log` logger: `tracing-subscriber`'s `try_init` refuses a second one. The
    /// installation in place stays untouched, and this builder starts no stall report.
    pub fn install(self) -> Result<(TracingRuntime, Option<LogDrain>), InstallError> {
        self.validate_log_limits()?;
        let (sink, drain, logs) = match self.capture.as_deref() {
            Some(capture) => {
                let (sink, drain) = log_capture_with(self.delivery);
                let logs = sink.logs.clone();
                let filter = capture_filter(Some(capture));
                (Some(capture_layer(sink, filter)), Some(drain), logs)
            }
            None => (
                None,
                None,
                LogStream::new(self.delivery.queue_records, false),
            ),
        };
        #[cfg(any(test, feature = "fixtures"))]
        let _entered = (tokio::runtime::Handle::try_current().is_err()
            && otlp::recorder_export_configured())
        .then(|| crate::recorder::test_runtime().enter());
        let readings = self.readings.then(crate::readings::SharedReader::default);
        let (otlp_layer, export) = otlp::layer(
            capture_filter(self.capture.as_deref()),
            self.cardinality_limit,
            readings.clone(),
        )
        .map_err(InstallError::InvalidConfiguration)?;
        let (writer, drain) = match self.stderr {
            StderrPolicy::Unbounded => (
                self.stderr_writer
                    .unwrap_or_else(|| BoxMakeWriter::new(std::io::stderr)),
                drain,
            ),
            StderrPolicy::Bounded => {
                let bound = Arc::new(StderrBound::new(self.stderr_limit));
                let drain = drain.map(|drain| drain.with_stderr(Arc::clone(&bound)));
                let writer = BoundedStderr::new(bound);
                (BoxMakeWriter::new(writer), drain)
            }
        };
        // Escape codes color a terminal. A pipe or a file hands them to its reader as bytes:
        // `rift mcp` keeps a spawned server's first startup lines verbatim, and the codes
        // nearly double each line.
        let color = self.stderr_color.unwrap_or_else(|| {
            std::io::stderr().is_terminal()
                && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        });
        let color = if color {
            LevelColor::Ansi
        } else {
            LevelColor::Plain
        };
        let default_stderr_filter = self.stderr_audience.default_filter(self.stderr_verbose);
        let stderr_layer = StderrLines::new(writer, color);
        let flights = Arc::new(FlightTable::default());
        let installed = crate::capture::registry()
            .with(FlightLayer::new(Arc::clone(&flights)))
            .with(
                stderr_layer.with_filter(stderr_filter(
                    EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| EnvFilter::new(default_stderr_filter)),
                )),
            )
            .with(sink)
            .with(otlp_layer)
            .try_init();
        if let Err(error) = installed {
            // SDK provider shutdown is synchronous; keep it off Tokio worker threads.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || drop(export));
            } else {
                drop(export);
            }
            return Err(InstallError::AlreadyInstalled(error));
        }
        export.install_meter();
        let in_flight = observe_active(&flights);
        let _process = observe_process(SystemProcessReader::current());
        let runtime = tokio::runtime::Handle::try_current();
        if let Ok(handle) = &runtime {
            let _runtime = observe_runtime(&handle.metrics());
        }
        let stall = self.stall_delay.and_then(|delay| {
            if runtime.is_err() {
                crate::warn!(
                    target: "rift",
                    "no Tokio runtime runs the stall report"
                );
                return None;
            }
            Some(StallReport::spawn(Arc::clone(&flights), delay))
        });
        Ok((
            TracingRuntime {
                export,
                stall,
                _in_flight: in_flight,
                logs,
                readings: readings.map(|reader| {
                    let readings = crate::Readings::new(reader);
                    crate::readings::install_process_readings(readings.clone());
                    readings
                }),
            },
            drain,
        ))
    }
}

fn record_shutdown_result(
    result: &Result<(), otlp::ExportShutdownError>,
    phase: &'static str,
    started: tokio::time::Instant,
    deadline: tokio::time::Instant,
) {
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match result {
        Ok(()) => crate::info!(
            stage = "otlp export",
            phase,
            outcome = "ok",
            elapsed_ms,
            ?remaining,
            "stop stage ended"
        ),
        Err(otlp::ExportShutdownError::TimedOut) => crate::warn!(
            stage = "otlp export",
            phase,
            outcome = "timeout",
            elapsed_ms,
            ?remaining,
            "stop stage ended"
        ),
        Err(error @ otlp::ExportShutdownError::Failed(_)) => crate::warn!(
            stage = "otlp export",
            phase,
            outcome = "error",
            elapsed_ms,
            ?remaining,
            %error,
            "stop stage ended"
        ),
    }
}

/// The stderr filter: `operator` plus the OTLP export's own reports.
///
/// `operator` is `RUST_LOG` or the default targets, and rarely names the OpenTelemetry SDK's
/// target, through which the export reports what it drops; `otlp::sdk_reports` rides beside
/// it so those reports reach stderr either way.
pub(crate) fn stderr_filter<S>(operator: EnvFilter) -> impl Filter<S> {
    reevaluated(operator.or(otlp::sdk_reports()))
}

/// Wraps a per-layer filter so the subscriber asks it at every span and event.
///
/// `tracing-subscriber` hands each per-layer filter's answer to the registry through one
/// thread-local state that only an `enabled` pass writes, and a callsite whose interest is
/// cached as `always` opens its span without such a pass. `tracing::event_enabled!` runs a
/// pass and dispatches nothing - `toasty` asks it about a `toasty::query` warning before
/// every statement - so without this wrapper the next such span on that thread inherits the
/// probe's answers, and each layer whose filter refused the probe loses the span: the log
/// store does not record it, and the OTLP export does not export it.
///
/// The `DynFilterFn` beside `filter` enables everything and answers `sometimes` for every
/// callsite `filter` does not refuse, so no callsite's interest is cached as `always`. Its
/// `TRACE` hint leaves `filter`'s own level hint in force.
pub(crate) fn reevaluated<S>(filter: impl Filter<S>) -> impl Filter<S> {
    let every_time = DynFilterFn::new(|_, _| true)
        .with_callsite_filter(|_| Interest::sometimes())
        .with_max_level_hint(LevelFilter::TRACE);
    filter.and(every_time)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::span::{Attributes, Id};
    use tracing_subscriber::layer::{Context, SubscriberExt as _};
    use tracing_subscriber::{EnvFilter, Layer};

    use super::{StderrAudience, StderrPolicy, validate_log_filter};

    /// Whether the current subscriber admits an event of the literal `target` at `level`:
    /// `event_enabled!` takes its target and level as constants of the callsite.
    macro_rules! event_at {
        ($target:literal, $level:expr) => {
            match $level {
                tracing::Level::DEBUG => {
                    tracing::event_enabled!(target: $target, tracing::Level::DEBUG)
                }
                tracing::Level::INFO => {
                    tracing::event_enabled!(target: $target, tracing::Level::INFO)
                }
                tracing::Level::WARN => {
                    tracing::event_enabled!(target: $target, tracing::Level::WARN)
                }
                _ => tracing::event_enabled!(target: $target, tracing::Level::ERROR),
            }
        };
    }

    #[test]
    fn both_stderr_filters_parse_and_the_verbose_one_admits_debug() {
        for filter in [
            super::DEFAULT_STDERR_FILTER,
            super::COMMAND_STDERR_FILTER,
            super::VERBOSE_STDERR_FILTER,
        ] {
            validate_log_filter(filter).expect("the stderr filter parses");
        }
        assert!(super::VERBOSE_STDERR_FILTER.starts_with("rift=debug,"));
        assert!(super::VERBOSE_STDERR_FILTER.ends_with("rift_tracing::flight=warn"));
    }

    #[test]
    fn default_stderr_filter_leaves_lock_waits_out_and_keeps_rift_info() {
        let subscriber =
            tracing_subscriber::registry().with(EnvFilter::new(super::DEFAULT_STDERR_FILTER));
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::span_enabled!(target: "rift_tracing::lock", tracing::Level::INFO));
            assert!(tracing::event_enabled!(target: "rift_tracing::lock", tracing::Level::WARN));
            assert!(tracing::event_enabled!(target: "rift", tracing::Level::INFO));
        });
    }

    /// A command's terminal shows warnings and errors alone, a server's log keeps `info`, and
    /// `--verbose` admits `debug` for either.
    #[test]
    fn a_command_stderr_drops_info_records_a_server_log_keeps() {
        let admits = |audience: StderrAudience, verbose: bool, target: &str| {
            let filter = EnvFilter::new(audience.default_filter(verbose));
            let subscriber = tracing_subscriber::registry().with(filter);
            tracing::subscriber::with_default(subscriber, || {
                [
                    tracing::Level::DEBUG,
                    tracing::Level::INFO,
                    tracing::Level::WARN,
                    tracing::Level::ERROR,
                ]
                .map(|level| match target {
                    "rift" => event_at!("rift", level),
                    "rift_mcp::spawn" => event_at!("rift_mcp::spawn", level),
                    "rift_tracing::lock" => event_at!("rift_tracing::lock", level),
                    _ => unreachable!("the test names its targets"),
                })
            })
        };
        for target in ["rift", "rift_mcp::spawn"] {
            assert_eq!(
                admits(StderrAudience::Command, false, target),
                [false, false, true, true],
                "{target}"
            );
            assert_eq!(
                admits(StderrAudience::ServerLog, false, target),
                [false, true, true, true],
                "{target}"
            );
            for audience in [StderrAudience::Command, StderrAudience::ServerLog] {
                assert_eq!(admits(audience, true, target), [true, true, true, true]);
            }
        }
        for audience in [StderrAudience::Command, StderrAudience::ServerLog] {
            assert_eq!(
                admits(audience, false, "rift_tracing::lock"),
                [false, false, true, true],
                "lock waits stay off stderr"
            );
        }
    }

    #[test]
    fn test_install_refuses_out_of_range_delivery_and_cardinality_before_installing() {
        type Setter =
            fn(super::TracingRuntimeBuilder, super::Duration) -> super::TracingRuntimeBuilder;
        for capture in [false, true] {
            let builder = || {
                let builder = crate::TracingRuntime::builder(StderrAudience::ServerLog);
                if capture {
                    builder.capture("info")
                } else {
                    builder
                }
            };
            for limit in [0, 65_537, u32::MAX] {
                let error = builder().cardinality_limit(limit).install().err().expect(
                    "cardinality outside its accepted range is refused before installation",
                );
                let super::InstallError::InvalidConfiguration(error) = error else {
                    panic!("cardinality admission names its configuration failure");
                };
                assert_eq!(
                    error.slug(),
                    rift_error::errors::core::configuration_limit_out_of_range::SLUG
                );
                let context: std::collections::BTreeMap<_, _> = error.context().collect();
                assert_eq!(
                    context.get("field").map(String::as_str),
                    Some("logs.cardinality_limit")
                );
                assert_eq!(context.get("value"), Some(&limit.to_string()));
                assert_eq!(context.get("range").map(String::as_str), Some("1..=65536"));
            }
            let setters: [(&str, Setter); 2] = [
                (
                    "logs.flush_interval",
                    super::TracingRuntimeBuilder::flush_interval,
                ),
                (
                    "logs.retry_interval",
                    super::TracingRuntimeBuilder::retry_interval,
                ),
            ];
            for (field, setter) in setters {
                for duration in [
                    super::Duration::ZERO,
                    super::Duration::from_nanos(999_999),
                    super::Duration::from_secs(3_600) + super::Duration::from_nanos(1),
                    super::Duration::MAX,
                ] {
                    let error = setter(builder(), duration).install().err().expect(
                        "duration outside its accepted range is refused before installation",
                    );
                    let super::InstallError::InvalidConfiguration(error) = error else {
                        panic!("delivery admission names its configuration failure");
                    };
                    assert_eq!(
                        error.slug(),
                        rift_error::errors::core::configuration_limit_out_of_range::SLUG
                    );
                    let context: std::collections::BTreeMap<_, _> = error.context().collect();
                    assert_eq!(context.get("field").map(String::as_str), Some(field));
                    assert_eq!(context.get("value"), Some(&format!("{duration:?}")));
                    assert_eq!(context.get("range").map(String::as_str), Some("1ms..=1h"));
                }
            }
        }
    }

    #[tokio::test]
    async fn test_install_accepts_minimum_log_limits() -> Result<(), Box<dyn std::error::Error>> {
        if crate::test_collector::run(
            "runtime::tests::test_install_accepts_minimum_log_limits",
            &["/v1/metrics"],
        ) {
            return Ok(());
        }
        let (runtime, drain) = crate::TracingRuntime::builder(StderrAudience::ServerLog)
            .queue_records(1)
            .cardinality_limit(1)
            .flush_interval(super::Duration::from_millis(1))
            .retry_interval(super::Duration::from_millis(1))
            .install()?;
        assert!(drain.is_none());
        runtime.shutdown_for_test().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_install_accepts_maximum_log_limits() -> Result<(), Box<dyn std::error::Error>> {
        if crate::test_collector::run(
            "runtime::tests::test_install_accepts_maximum_log_limits",
            &["/v1/metrics"],
        ) {
            return Ok(());
        }
        let (runtime, drain) = crate::TracingRuntime::builder(StderrAudience::ServerLog)
            .capture("info")
            .queue_records(65_536)
            .cardinality_limit(65_536)
            .flush_interval(super::Duration::from_secs(3_600))
            .retry_interval(super::Duration::from_secs(3_600))
            .install()?;
        assert!(drain.is_some());
        runtime.shutdown_for_test().await?;
        Ok(())
    }

    #[test]
    fn test_install_refuses_out_of_range_queue_records_before_installing() {
        for records in [0, 65_537, usize::MAX] {
            let error = crate::TracingRuntime::builder(StderrAudience::ServerLog)
                .capture("info")
                .queue_records(records)
                .install()
                .err()
                .expect("the configured queue is refused before installation");
            let rendered = error.to_string();
            let source = std::error::Error::source(&error)
                .expect("invalid configuration retains its registered error");
            let registered = source
                .downcast_ref::<rift_error::RiftError>()
                .expect("the source is the registered configuration error");
            assert_eq!(rendered, registered.to_string());
            assert_eq!(
                registered.slug(),
                rift_error::errors::tracing::log_queue_limit::SLUG
            );
            let super::InstallError::InvalidConfiguration(error) = error else {
                panic!("queue admission names its configuration failure");
            };
            assert_eq!(
                error.slug(),
                rift_error::errors::tracing::log_queue_limit::SLUG
            );
            assert!(
                error
                    .context()
                    .any(|(key, value)| { key == "observed" && value == records.to_string() })
            );
        }
    }

    #[test]
    fn only_a_server_off_a_terminal_bounds_its_stderr() {
        assert_eq!(StderrPolicy::of(true, false), StderrPolicy::Bounded);
        assert_eq!(StderrPolicy::of(true, true), StderrPolicy::Unbounded);
        assert_eq!(StderrPolicy::of(false, false), StderrPolicy::Unbounded);
        assert_eq!(StderrPolicy::of(false, true), StderrPolicy::Unbounded);
    }

    #[test]
    fn a_log_filter_is_checked_in_the_rust_log_spelling() {
        assert!(validate_log_filter("rift=info,rift_mcp=debug").is_ok());
        let refused = validate_log_filter("rift=loud").expect_err("an unknown level is refused");
        assert_eq!(
            refused.to_string(),
            EnvFilter::try_new("rift=loud")
                .expect_err("tracing refuses the same value")
                .to_string(),
            "the refusal carries tracing's own words"
        );
    }

    /// Spans the filter test opens; enough that one lost span shows as a count mismatch.
    const OPENED_SPANS: usize = 32;

    /// Every span name one layer saw open, in order.
    #[derive(Clone, Default)]
    struct OpenedSpans {
        names: Arc<Mutex<Vec<&'static str>>>,
    }

    impl OpenedSpans {
        fn count(&self, name: &str) -> usize {
            self.names
                .lock()
                .expect("the opened span names are not poisoned")
                .iter()
                .filter(|opened| **opened == name)
                .count()
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for OpenedSpans {
        fn on_new_span(&self, attributes: &Attributes<'_>, _id: &Id, _context: Context<'_, S>) {
            self.names
                .lock()
                .expect("the opened span names are not poisoned")
                .push(attributes.metadata().name());
        }
    }

    /// `toasty` asks `tracing::event_enabled!` about a `toasty::query` warning before every
    /// statement. A stderr filter with a bare `warn` default, such as `RUST_LOG=warn,rift=info`,
    /// enables that probe while the log store's capture filter refuses it, and the capture
    /// must still see every span that follows on the thread.
    #[test]
    fn a_reevaluated_filter_sees_every_span_after_a_probe_it_refuses() {
        let capture = OpenedSpans::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                OpenedSpans::default()
                    .with_filter(super::reevaluated(EnvFilter::new("warn,rift=info"))),
            )
            .with(
                capture
                    .clone()
                    .with_filter(super::reevaluated(EnvFilter::new("rift=info"))),
            );
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..OPENED_SPANS {
                let _ = tracing::event_enabled!(target: "toasty::query", tracing::Level::WARN);
                crate::traced!(component = "search", operation = "search.request", {});
            }
        });
        assert_eq!(capture.count("search.request"), OPENED_SPANS);
    }
}
