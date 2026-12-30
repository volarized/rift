//! Request diagnostics observed on a current-thread Tokio test runtime.

use std::error::Error;

use rift_tracing::{LogDrain, LogFilterError, LogRecord, ScopedRecorder};
use serde_json::Value;

/// Captures the structured warning records the MCP server logs during reads.
pub(crate) struct ReadDiagnostics {
    _recorder: ScopedRecorder,
    drain: LogDrain,
}

impl ReadDiagnostics {
    #[allow(
        dead_code,
        reason = "shared harness also supports reads in a polling loop"
    )]
    pub(crate) async fn observe(
        read: impl Future<Output = Result<Value, Box<dyn Error>>>,
    ) -> Result<(Value, Vec<Value>), Box<dyn Error>> {
        let mut diagnostics = Self::capture()?;
        let answer = read.await?;
        // Standard library warnings count their targets. A moving source names the file.
        assert!(
            answer["warnings"]
                .as_array()
                .is_none_or(|warnings| warnings.iter().all(|warning| warning
                    .get("targets")
                    .is_some()
                    || (warning["code"] == "source_changing"
                        && warning["unit"].is_string()
                        && warning["detail"]
                            .as_str()
                            .is_some_and(|detail| detail.contains("source.exclude"))))),
            "{answer:#}"
        );
        assert!(
            answer.get("warnings").is_none_or(Value::is_array),
            "{answer:#}"
        );
        Ok((answer, diagnostics.take()?))
    }

    pub(crate) fn capture() -> Result<Self, LogFilterError> {
        Self::capture_with("rift_mcp::output::warnings=warn")
    }

    pub(crate) fn capture_with(filter: &str) -> Result<Self, LogFilterError> {
        let (recorder, drain) = ScopedRecorder::builder().capture(filter).install()?;
        Ok(Self {
            _recorder: recorder,
            drain,
        })
    }

    pub(crate) fn take(&mut self) -> Result<Vec<Value>, Box<dyn Error>> {
        self.take_observing(|_| {})
    }

    /// Takes read warnings and observes records as it reads them.
    pub(crate) fn take_observing(
        &mut self,
        observe: impl FnMut(&LogRecord),
    ) -> Result<Vec<Value>, Box<dyn Error>> {
        self.drain
            .queued_records()
            .into_iter()
            .inspect(observe)
            .filter(|record| record.operation() == "read.warning")
            .map(|record| {
                let fields: Value = serde_json::from_str(record.fields())?;
                let warning: Value = serde_json::from_str(
                    fields["evidence"]
                        .as_str()
                        .ok_or("warning lacks evidence")?,
                )?;
                assert_eq!(warning["code"], fields["warning_code"], "{fields}");
                Ok(warning)
            })
            .collect()
    }
}
