//! In-process readings of the process's own instruments.
//!
//! A command that shows counts while it runs, such as `rift index sync`, asks the runtime
//! builder for [`Readings`]: an OpenTelemetry SDK manual reader joins the process's meter
//! provider, beside the OTLP export's periodic reader when an endpoint is configured, and
//! alone otherwise. Each [`Readings::collect`] asks the SDK for every instrument's current
//! points, so the terminal line, the OTLP export, and the metrics database read one
//! instrument.

use std::sync::{Arc, Weak};
use std::time::Duration;

use opentelemetry::Value;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::reader::MetricReader;
use opentelemetry_sdk::metrics::{InstrumentKind, ManualReader, Pipeline, Temporality};

/// The manual reader the process's meter provider registers, shared with [`Readings`].
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedReader(Arc<ManualReader>);

impl MetricReader for SharedReader {
    fn register_pipeline(&self, pipeline: Weak<Pipeline>) {
        self.0.register_pipeline(pipeline);
    }

    fn collect(&self, metrics: &mut ResourceMetrics) -> OTelSdkResult {
        self.0.collect(metrics)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.0.shutdown_with_timeout(timeout)
    }

    fn temporality(&self, kind: InstrumentKind) -> Temporality {
        self.0.temporality(kind)
    }
}

/// The readings the process's runtime installed, for code that holds no handle to it.
static PROCESS_READINGS: std::sync::OnceLock<Readings> = std::sync::OnceLock::new();

/// Records `readings` as the process's own; the first installation stays.
pub(crate) fn install_process_readings(readings: Readings) {
    let _ = PROCESS_READINGS.set(readings);
}

/// The readings the process's runtime installed with
/// [`TracingRuntimeBuilder::readings`](crate::TracingRuntimeBuilder::readings), absent in a
/// process that asked for none.
#[must_use]
pub fn process_readings() -> Option<Readings> {
    PROCESS_READINGS.get().cloned()
}

/// A handle that collects the process's instruments on demand.
#[derive(Clone, Debug)]
pub struct Readings {
    reader: SharedReader,
}

impl Readings {
    pub(crate) fn new(reader: SharedReader) -> Self {
        Self { reader }
    }

    /// Every point of every sum and gauge the process's instruments hold right now. A
    /// collection before the meter provider was installed, or after it shut down, holds no
    /// point.
    #[must_use]
    pub fn collect(&self) -> Snapshot {
        let mut metrics = ResourceMetrics::default();
        if self.reader.collect(&mut metrics).is_err() {
            return Snapshot::default();
        }
        let mut points = Vec::new();
        for scope in metrics.scope_metrics() {
            for metric in scope.metrics() {
                collect_points(metric.name(), metric.data(), &mut points);
            }
        }
        Snapshot { points }
    }
}

/// One instrument's value under one label set.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Point {
    name: String,
    labels: Vec<(String, String)>,
    value: u64,
}

/// The points one [`Readings::collect`] answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    points: Vec<Point>,
}

impl Snapshot {
    /// The sum of the points of instrument `name` whose labels hold every pair of `labels`;
    /// `None` when no point matches.
    #[must_use]
    pub fn sum(&self, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        self.points
            .iter()
            .filter(|point| point.name == name)
            .filter(|point| {
                labels.iter().all(|(key, value)| {
                    point
                        .labels
                        .iter()
                        .any(|(held_key, held_value)| held_key == key && held_value == value)
                })
            })
            .map(|point| point.value)
            .reduce(u64::saturating_add)
    }
}

fn collect_points(name: &str, data: &AggregatedMetrics, points: &mut Vec<Point>) {
    let mut push = |attributes: &mut dyn Iterator<Item = &opentelemetry::KeyValue>, value| {
        points.push(Point {
            name: name.to_owned(),
            labels: attributes
                .map(|pair| (pair.key.as_str().to_owned(), label(&pair.value)))
                .collect(),
            value,
        });
    };
    match data {
        AggregatedMetrics::U64(MetricData::Sum(sum)) => {
            for point in sum.data_points() {
                push(&mut point.attributes(), point.value());
            }
        }
        AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
            for point in gauge.data_points() {
                push(&mut point.attributes(), point.value());
            }
        }
        AggregatedMetrics::I64(MetricData::Sum(sum)) => {
            for point in sum.data_points() {
                push(
                    &mut point.attributes(),
                    u64::try_from(point.value()).unwrap_or(0),
                );
            }
        }
        AggregatedMetrics::I64(MetricData::Gauge(gauge)) => {
            for point in gauge.data_points() {
                push(
                    &mut point.attributes(),
                    u64::try_from(point.value()).unwrap_or(0),
                );
            }
        }
        AggregatedMetrics::F64(MetricData::Sum(sum)) => {
            for point in sum.data_points() {
                push(&mut point.attributes(), whole(point.value()));
            }
        }
        AggregatedMetrics::F64(MetricData::Gauge(gauge)) => {
            for point in gauge.data_points() {
                push(&mut point.attributes(), whole(point.value()));
            }
        }
        _ => {}
    }
}

/// A counter's `f64` sum as the whole count it records: [`crate::Counter`] adds whole
/// values alone, so the sum is whole and at most 2^53 stays exact.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a negative or fractional sum never comes from a whole-count counter"
)]
fn whole(value: f64) -> u64 {
    value.max(0.0).round() as u64
}

/// A label value as a string; the declarations record `&'static str` values alone.
fn label(value: &Value) -> String {
    value.as_str().into_owned()
}

#[cfg(test)]
mod tests {
    use opentelemetry::KeyValue;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::SdkMeterProvider;

    use super::{Readings, SharedReader};

    #[test]
    fn a_collection_sums_the_points_whose_labels_match() {
        let reader = SharedReader::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        let readings = Readings::new(reader);
        assert_eq!(readings.collect().sum("index.symbols", &[]), None);
        let meter = provider.meter("readings-test");
        let symbols = meter.f64_counter("index.symbols").build();
        symbols.add(3.0, &[KeyValue::new("stage", "source")]);
        symbols.add(4.0, &[KeyValue::new("stage", "docs")]);
        let snapshot = readings.collect();
        assert_eq!(snapshot.sum("index.symbols", &[]), Some(7));
        assert_eq!(snapshot.sum("index.symbols", &[("stage", "docs")]), Some(4));
        assert_eq!(snapshot.sum("index.symbols", &[("stage", "other")]), None);
        symbols.add(1.0, &[KeyValue::new("stage", "docs")]);
        assert_eq!(readings.collect().sum("index.symbols", &[]), Some(8));
        provider.shutdown().expect("the provider shuts down");
        assert_eq!(readings.collect(), super::Snapshot::default());
    }
}
