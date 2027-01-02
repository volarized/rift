//! Captures stderr even when an escaped descendant keeps its pipe open.

use rift_core::CapturedStream;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(super) struct StderrDrain {
    task: JoinHandle<CapturedStream>,
    stop: Option<oneshot::Sender<()>>,
}

impl StderrDrain {
    pub(super) fn start(
        stream: impl AsyncRead + Unpin + Send + 'static,
        capture_bytes: usize,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(super::drain_with_stop(stream, capture_bytes, stopped));
        Self {
            task,
            stop: Some(stop),
        }
    }

    pub(super) async fn finish(&mut self) -> CapturedStream {
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(250), &mut self.task).await {
            result.unwrap_or_default()
        } else {
            rift_tracing::warn!(
                component = "engine",
                "engine stderr remained open after termination"
            );
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            (&mut self.task).await.unwrap_or_default()
        }
    }
}
