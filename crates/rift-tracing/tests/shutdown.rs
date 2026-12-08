//! Runtime shutdown sends stop records through the log provider.

use rift_tracing::{StderrAudience, TracingRuntime};

mod support;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn shutdown_sends_records_before_closing_export() -> TestResult {
    if support::run(
        "shutdown_sends_records_before_closing_export",
        &["recorded before runtime shutdown", "stop stage ended"],
    ) {
        return Ok(());
    }
    let (runtime, drain) = TracingRuntime::builder(StderrAudience::ServerLog)
        .capture("trace")
        .install()?;
    rift_tracing::info!(target: "rift", "recorded before runtime shutdown");
    let shutdown = runtime.shutdown_for_test().await;
    let mut drain = drain.ok_or("a capture filter returns a drain")?;
    let records = std::iter::from_fn(|| drain.try_recv_record().ok()).collect::<Vec<_>>();
    shutdown?;
    assert!(
        records
            .iter()
            .any(|record| record.message() == "stop stage ended"),
        "{records:?}"
    );
    Ok(())
}
