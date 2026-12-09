//! `ScopedRecorder`: a test's own log capture, installed on the calling thread.
//!
//! A test that asserts on what the code under test recorded needs a subscriber, and a
//! process-global one is shared by every test in the binary. The recorder installs the
//! capture layer [`TracingRuntime`](crate::TracingRuntime) installs, under the filter the
//! test names, as the calling thread's default until the recorder drops. The records reach
//! the [`LogDrain`] the recorder returns, the representation a serving process writes into
//! the metrics database.
//!
//! A test that installs no recorder has no thread-local subscriber. Under
//! [`SCOPED_RECORDER_STREAM_VARIABLE`], the first record, span, or lock in a process
//! started by nextest installs a process-wide default subscriber and OTLP exporter. The
//! process records until it installs a recorder, and nothing after: the recorder takes
//! its own thread's records, since `tracing-core` uses the global default only "as a
//! fallback if no thread-local dispatch has been set in a thread". Every
//! [`UNSCOPED_IN_FLIGHT_INTERVAL`], the process also records its operations still in flight.
//!
//! Metrics are the process's: the first recorder installs the process's meter, and
//! [`ScopedRecorder::metrics`] reads what the OpenTelemetry SDK exports from it.
//!
//! Span timings and [`monotonic_now`](crate::__private::monotonic_now) on the recorder's
//! thread read the clock [`ScopedRecorderBuilder::clock`] names, so a test moves time by
//! hand instead of sleeping.

mod metrics;
mod unscoped;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::capture::{SpanContextLayer, log_capture};
use crate::drain::LogDrain;
use crate::flight::{FlightLayer, FlightTable, observe_active};
use crate::measurement::monotonic_now;
use crate::metrics::ObservationGuard;
use crate::otlp::{self, ExportShutdownError, OtlpExport, SDK_TARGET};
use crate::render::LevelColor;
use crate::runtime::{LogFilterError, capture_layer, parsed_filter};
use crate::stderr::StderrLines;

pub use self::metrics::{MetricSeries, MetricSnapshot, SeriesValue};

/// The environment variable that enables the unscoped test-process exporter.
/// `dev/src/rift_dev/nextest_run.py` sets it for each test process.
pub const SCOPED_RECORDER_STREAM_VARIABLE: &str = "RIFT_SCOPED_RECORDER_STREAM";

/// How often the unscoped test process records operations still in flight, while any is.
pub const UNSCOPED_IN_FLIGHT_INTERVAL: Duration = Duration::from_secs(5);

/// The argument nextest passes every test it runs: it runs `<binary> --exact <name>
/// --nocapture` (`nextest-runner/src/list/test_list.rs`, 0.9.145). A `rift` process a
/// test starts never carries it, so its own [`TracingRuntime`](crate::TracingRuntime)
/// keeps the global default.
const NEXTEST_ARGUMENT: &str = "--nocapture";

/// Whether this process tried the unscoped stream already.
static UNSCOPED_TRIED: AtomicBool = AtomicBool::new(false);
/// Whether this process installed a recorder: from then on the unscoped stream enables
/// nothing (`unscoped.rs` states why).
static RECORDER_INSTALLED: AtomicBool = AtomicBool::new(false);
/// SDK providers remain open until the test process exits.
static TEST_EXPORTS: OnceLock<Mutex<Vec<OtlpExport>>> = OnceLock::new();
/// A dispatcher that enables nothing, registered until the test process exits.
static SECOND_DISPATCHER: OnceLock<tracing::Dispatch> = OnceLock::new();
static TEST_METERS: OnceLock<()> = OnceLock::new();
static TEST_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static TEST_SHUTDOWN_HOOK: OnceLock<bool> = OnceLock::new();
const TEST_EXPORTS_MAX: usize = 512;
/// A hang guard for test exports, independent of the application's exit budget.
pub(crate) const TEST_EXPORT_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
static UNSCOPED_EXPORT_SHUTDOWN_SUCCEEDED: AtomicBool = AtomicBool::new(false);

/// Drives the SDK's standard asynchronous processors for synchronous libtest callers.
pub(crate) fn test_runtime() -> &'static tokio::runtime::Runtime {
    TEST_RUNTIME.get_or_init(|| {
        assert!(
            *TEST_SHUTDOWN_HOOK.get_or_init(|| shutdown_hooks::add_shutdown_hook(
                shutdown_unscoped_test_export_at_exit
            )),
            "test process export shutdown hook registers before setup"
        );
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the test OTLP runtime builds")
    })
}

pub(crate) fn retain_export(export: OtlpExport) {
    if !otlp::recorder_export_configured() {
        return;
    }
    let mut exports = TEST_EXPORTS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        exports.len() < TEST_EXPORTS_MAX,
        "test process SDK providers stay within their bound"
    );
    exports.push(export);
}

fn install_test_process_export(filter: tracing_subscriber::EnvFilter) {
    if !otlp::recorder_export_configured() {
        return;
    }
    TEST_METERS.get_or_init(|| {
        let _entered = test_runtime().enter();
        let (layer, export) = otlp::test_process_layer::<tracing_subscriber::Registry>(filter);
        drop(layer);
        metrics::install(
            export.recorder_meter_provider(),
            export.recorder_metric_reader(),
        );
        retain_export(export);
    });
}

/// Registers a dispatcher beside the recorder's, so a callsite asks every dispatcher whether
/// it is enabled.
///
/// While a process holds one dispatcher, `tracing-core` 0.1.36 asks the default of the thread
/// that reaches a callsite first (`Rebuilder::JustOne`, `callsite.rs`) and caches the answer
/// for every thread. A thread without a recorder would answer `never` for the recorder's.
fn register_second_dispatcher() {
    SECOND_DISPATCHER.get_or_init(|| {
        tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF))
    });
}

/// Installs the dispatcher a span opened under as the thread's default while the span closes.
///
/// When `tracing-subscriber`'s `Registry` releases a span, it releases the span's parent
/// through the thread's default dispatcher (`DataInner::clear`, `registry/sharded.rs`,
/// 0.3.23). A span can close on a thread whose default is another dispatcher, such as a
/// recorder a test installed after the span opened: that registry never issued the
/// parent's id and panics, "tried to drop a ref to {:?}, but no such span exists!"
/// (#1735). As a span with a parent closes, the layer installs the dispatcher it is part
/// of, the dispatcher the span opened under, as the thread's default and leaves the guard
/// in the span's extensions, which the registry clears after it releases the parent. The
/// layers after this one, and the records emitted inside the clear, such as those of the
/// parent's close, go to that dispatcher.
///
/// The registry does not always clear the span on the closing thread. Any reference to
/// the span's slot, such as the one `Registry::try_close` holds across its `fetch_sub`
/// (`registry/sharded.rs`, 0.3.23) or the one `span_data` returns, defers the clear:
/// `sharded-slab` 0.1.7's `Pool::clear` states "if another thread is currently accessing
/// that value, this marks it to be cleared by that thread when it is done accessing that
/// value". The guard then drops on that thread, and [`SpanDispatchGuard`] forgets it
/// there. The closing thread keeps the span's dispatcher as its default until its own
/// recorder drops; the clearing thread's default stays its own.
///
/// Only the test subscribers carry this layer. The
/// [`TracingRuntime`](crate::TracingRuntime) subscriber in `runtime.rs` carries none,
/// because a production process holds one dispatcher.
#[derive(Default)]
struct SpanDispatchLayer {
    /// The dispatcher this layer is part of, set when it registers.
    dispatch: OnceLock<tracing::dispatcher::WeakDispatch>,
}

/// The default [`SpanDispatchLayer`] installs for a closing span, kept in the span's
/// extensions until the registry clears them.
struct SpanDispatchGuard {
    /// The thread the default was installed on.
    thread: std::thread::ThreadId,
    /// Restores the default the thread had, when dropped on [`Self::thread`].
    guard: Option<tracing::dispatcher::DefaultGuard>,
}

impl Drop for SpanDispatchGuard {
    /// A `DefaultGuard` restores the default of the thread it drops on. On a thread that
    /// clears the span for the closing one, it would install the closing thread's
    /// previous default there, so it is forgotten instead.
    fn drop(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        if std::thread::current().id() != self.thread {
            std::mem::forget(guard);
        }
    }
}

impl<S> tracing_subscriber::layer::Layer<S> for SpanDispatchLayer
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        let _ = self.dispatch.set(subscriber.downgrade());
    }

    /// The guard records this thread: the registry may clear the span on another one
    /// (see [`SpanDispatchLayer`]).
    fn on_close(&self, id: tracing::span::Id, context: tracing_subscriber::layer::Context<'_, S>) {
        let Some(span) = context.span(&id) else {
            return;
        };
        if span.parent().is_none() {
            return;
        }
        let Some(own) = self
            .dispatch
            .get()
            .and_then(tracing::dispatcher::WeakDispatch::upgrade)
        else {
            return;
        };
        span.extensions_mut().insert(SpanDispatchGuard {
            thread: std::thread::current().id(),
            guard: Some(tracing::dispatcher::set_default(&own)),
        });
    }
}

/// Installs the standard OTLP layer for a test without a scoped recorder.
pub(crate) fn stream_unscoped() {
    if RECORDER_INSTALLED.load(Ordering::Relaxed)
        || UNSCOPED_TRIED.swap(true, Ordering::Relaxed)
        || std::env::var_os("NEXTEST_ATTEMPT_ID").is_none()
        || !std::env::args_os().any(|argument| argument == NEXTEST_ARGUMENT)
        || std::env::var_os(SCOPED_RECORDER_STREAM_VARIABLE).is_none()
        || !otlp::recorder_export_configured()
    {
        return;
    }
    let Ok(filter) = recorder_filter(Some(UNSCOPED_CAPTURE)) else {
        return;
    };
    let _entered = test_runtime().enter();
    let flights = Arc::new(FlightTable::default());
    let (layer, export) = otlp::test_process_layer(filter.clone());
    let subscriber = crate::capture::registry()
        .with(FlightLayer::new(Arc::clone(&flights)))
        .with(layer)
        .with(filter)
        .with(SpanDispatchLayer::default())
        .with(unscoped::StopAtRecorder);
    if tracing::subscriber::set_global_default(subscriber).is_err() {
        return;
    }
    TEST_METERS.get_or_init(|| {
        metrics::install(
            export.recorder_meter_provider(),
            export.recorder_metric_reader(),
        );
    });
    retain_export(export);
    test_runtime().spawn(async move {
        let mut ticks = tokio::time::interval(UNSCOPED_IN_FLIGHT_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let listing = flights.listing(monotonic_now());
            if listing.in_flight > 0 {
                tracing::info!(target: "rift_tracing::flight", reason = "unscoped_stream",
                in_flight = listing.in_flight, left_out = listing.left_out,
                untracked = listing.untracked, operations = %listing, "operations in flight");
            }
        }
    });
}

fn shutdown_test_exports() -> Result<(), ExportShutdownError> {
    let Some(runtime) = TEST_RUNTIME.get() else {
        return Ok(());
    };
    let exports = TEST_EXPORTS
        .get()
        .map(|exports| {
            std::mem::take(
                &mut *exports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        })
        .unwrap_or_default();
    if exports.is_empty() {
        return Ok(());
    }
    // libtest's process-exit hook is synchronous; all exporter work remains async.
    runtime.block_on(async move {
        let deadline = tokio::time::Instant::now() + TEST_EXPORT_TIMEOUT;
        let mut tasks = tokio::task::JoinSet::new();
        for export in exports {
            tasks.spawn(async move { export.shutdown(deadline).await });
        }
        let mut result = Ok(());
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(error)) => result = Err(error),
                Err(error) => result = Err(ExportShutdownError::Failed(error.to_string())),
            }
        }
        result
    })
}

extern "C" fn shutdown_unscoped_test_export_at_exit() {
    // Rustdoc's main thread has destroyed Tokio's context before atexit runs.
    // Enter the retained runtime on a fresh thread; exporter work stays async.
    let result = std::thread::Builder::new()
        .name("rift-test-otlp-shutdown".to_owned())
        .spawn(shutdown_test_exports)
        .map_err(|error| ExportShutdownError::Failed(error.to_string()))
        .and_then(|worker| {
            worker.join().unwrap_or_else(|_| {
                Err(ExportShutdownError::Failed(
                    "the test process export shutdown task panicked".to_owned(),
                ))
            })
        });
    #[cfg(test)]
    UNSCOPED_EXPORT_SHUTDOWN_SUCCEEDED.store(result.is_ok(), Ordering::Release);
    if let Err(error) = result {
        eprintln!("rift: warning: {error}");
    }
}

#[cfg(test)]
pub(crate) fn shutdown_unscoped_test_export() -> Result<(), ExportShutdownError> {
    shutdown_test_exports()
}

/// The filter a recorder captures under: `capture`, or every level of every target, with
/// the OpenTelemetry SDK's own reports at `WARN` and above.
fn recorder_filter(capture: Option<&str>) -> Result<tracing_subscriber::EnvFilter, LogFilterError> {
    let mut filter = parsed_filter(capture.unwrap_or(RECORDER_DEFAULT_CAPTURE))?;
    if let Ok(reports) = format!("{SDK_TARGET}=warn").parse() {
        filter = filter.add_directive(reports);
    }
    Ok(filter)
}

/// The filter a recorder captures under when its builder names none: every level of
/// every target.
const RECORDER_DEFAULT_CAPTURE: &str = "trace";

/// The filter the unscoped stream captures under: `INFO` and above of every target, the
/// level `traced!` opens its spans at. Every level, as a recorder captures by default,
/// streamed each SQLite statement's `TRACE` and `DEBUG` records: on windows-11-arm two
/// `rift-mcp` tests with no recorder took 21.9 s and 25.5 s against 5.5 s and 8.0 s
/// without the stream (runs 37421565023 and 37416927532).
const UNSCOPED_CAPTURE: &str = "info";

/// A test's log capture, installed as the calling thread's default subscriber while held.
///
/// Records emitted on the installing thread, and by tasks a current-thread runtime polls
/// there, reach the [`LogDrain`] returned beside it. A thread the test spawns runs under
/// its own default and records nothing here. Recorders nest: dropping the inner one
/// restores the outer one, so nested recorders drop in reverse order of installation, as
/// locals in one scope do.
///
/// ```
/// let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
///     .capture("info")
///     .install()?;
/// rift_tracing::info!(component = "index", operation = "index.publish", "published");
/// rift_tracing::debug!("below the filter");
/// drop(recorder);
///
/// let records = drain.queued_records();
/// assert_eq!(records.len(), 1);
/// assert_eq!(records[0].message(), "published");
/// assert_eq!(records[0].operation(), "index.publish");
/// # Ok::<(), rift_tracing::LogFilterError>(())
/// ```
#[derive(Debug)]
#[must_use = "the recorder captures only while it is held"]
pub struct ScopedRecorder {
    /// Keeps the recorder's table of operations in flight reported in `operation.active`.
    _in_flight: Option<ObservationGuard>,
    _default: tracing::subscriber::DefaultGuard,
}

impl ScopedRecorder {
    /// A builder whose recorder captures every level of every target.
    pub fn builder() -> ScopedRecorderBuilder {
        ScopedRecorderBuilder {
            capture: None,
            clock: None,
            stderr_writer: None,
        }
    }

    /// Every series the process's instruments hold now, as the OpenTelemetry SDK exports
    /// them: every value recorded on any thread since the process's first recorder
    /// installed its meter, whichever recorder is held.
    ///
    /// ```
    /// let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
    /// rift_tracing::traced!("index.parse", 1 + 1);
    /// let calls = recorder.metrics();
    /// let parsed = calls.find(
    ///     "traces.span.metrics.calls",
    ///     &[("span.name", "index.parse"), ("span.kind", "Internal"), ("status.code", "Ok")],
    /// );
    /// assert_eq!(parsed.map(|series| series.value().clone()), Some(rift_tracing::SeriesValue::Sum(1.0)));
    /// # Ok::<(), rift_tracing::LogFilterError>(())
    /// ```
    #[must_use]
    pub fn metrics(&self) -> MetricSnapshot {
        metrics::snapshot()
    }
}

/// The settings [`ScopedRecorderBuilder::install`] builds the recorder from.
#[must_use = "a builder installs nothing until `install` runs"]
pub struct ScopedRecorderBuilder {
    capture: Option<String>,
    /// The clock [`Self::clock`] named.
    clock: Option<Arc<dyn Fn() -> Duration + Send + Sync>>,
    /// The writer [`Self::stderr_writer`] named.
    stderr_writer: Option<tracing_subscriber::fmt::writer::BoxMakeWriter>,
}

impl std::fmt::Debug for ScopedRecorderBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScopedRecorderBuilder")
            .field("capture", &self.capture)
            .field("clock", &self.clock.is_some())
            .field("stderr_writer", &self.stderr_writer.is_some())
            .finish()
    }
}

impl ScopedRecorderBuilder {
    /// Captures what `filter` admits, in the `RUST_LOG` spelling
    /// [`TracingRuntimeBuilder::capture`](crate::TracingRuntimeBuilder::capture) takes.
    /// Without it the recorder captures every level of every target. Either way the
    /// OpenTelemetry SDK's own reports are captured at `WARN` and above, as stderr carries
    /// them: the SDK reports each instrument it builds at `DEBUG`.
    pub fn capture(mut self, filter: &str) -> Self {
        self.capture = Some(filter.to_owned());
        self
    }

    /// Reads `now` as the monotonic clock while the recorder is held: every span timing,
    /// and with it each `traced!` operation's duration and its close record's
    /// `elapsed_ms`, and every [`monotonic_now`](crate::__private::monotonic_now) read on
    /// the recorder's thread, such as `measure_elapsed!`'s. `now` returns the time since
    /// any fixed epoch; a test advances what it returns instead of sleeping. Without it
    /// the recorder reads the process's monotonic clock. Other threads, and other
    /// recorders, keep their own clock.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicU64, Ordering};
    /// use std::time::Duration;
    ///
    /// let elapsed_ms = Arc::new(AtomicU64::new(0));
    /// let clock = Arc::clone(&elapsed_ms);
    /// let (recorder, _drain) = rift_tracing::ScopedRecorder::builder()
    ///     .clock(move || Duration::from_millis(clock.load(Ordering::Relaxed)))
    ///     .install()?;
    /// let ((), measurement) = rift_tracing::measure_elapsed!("index.parse", {
    ///     elapsed_ms.fetch_add(250, Ordering::Relaxed);
    /// })
    /// .expect("the clock does not regress");
    /// assert_eq!(measurement.elapsed(), Duration::from_millis(250));
    /// drop(recorder);
    /// # Ok::<(), rift_tracing::LogFilterError>(())
    /// ```
    pub fn clock(mut self, now: impl Fn() -> Duration + Send + Sync + 'static) -> Self {
        self.clock = Some(Arc::new(now));
        self
    }

    /// Also writes every record as the stderr line a command prints, uncolored, through
    /// the writer `make` returns, one `write_all` per record: the shape
    /// [`TracingRuntimeBuilder::stderr_writer`](crate::TracingRuntimeBuilder::stderr_writer)
    /// hands a command's writer.
    pub fn stderr_writer<W: std::io::Write + 'static>(mut self, make: fn() -> W) -> Self {
        self.stderr_writer = Some(tracing_subscriber::fmt::writer::BoxMakeWriter::new(make));
        self
    }

    /// Installs the recorder as the calling thread's default subscriber, and the process's
    /// meter unless one is installed, and returns the recorder with the drain its records
    /// reach.
    ///
    /// # Errors
    ///
    /// Returns [`LogFilterError`] when the [`Self::capture`] filter does not parse.
    pub fn install(self) -> Result<(ScopedRecorder, LogDrain), LogFilterError> {
        let filter = recorder_filter(self.capture.as_deref())?;
        RECORDER_INSTALLED.store(true, Ordering::Relaxed);
        register_second_dispatcher();
        #[cfg(any(test, feature = "fixtures"))]
        install_test_process_export(filter.clone());
        let (sink, drain) = log_capture();
        let _entered = otlp::recorder_export_configured().then(|| test_runtime().enter());
        let (otlp_layer, export) = otlp::recorder_layer(filter.clone());
        metrics::install(None, None);
        retain_export(export);
        let flights = Arc::new(FlightTable::default());
        let in_flight = observe_active(&flights);
        let span_context = self
            .clock
            .map_or_else(SpanContextLayer::default, SpanContextLayer::with_clock);
        let subscriber = tracing_subscriber::registry()
            .with(span_context)
            .with(FlightLayer::new(flights))
            .with(capture_layer(sink, filter))
            .with(otlp_layer)
            .with(
                self.stderr_writer
                    .map(|writer| StderrLines::new(writer, LevelColor::Plain)),
            )
            .with(SpanDispatchLayer::default());
        let recorder = ScopedRecorder {
            _in_flight: in_flight,
            _default: tracing::subscriber::set_default(subscriber),
        };
        Ok((recorder, drain))
    }
}

#[cfg(test)]
mod tests;
