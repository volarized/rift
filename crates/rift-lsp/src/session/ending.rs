//! Polite cleanup belongs to explicit shutdown and end, never to drop.
use super::{EngineSession, Exit, Notification, Request, Shutdown};
use crate::correlation;
use serde_json::Value;
use std::time::Duration;
impl EngineSession {
    pub(super) async fn end_tree(&mut self, timeout: Duration) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + timeout;
        if !self.frame_in_flight {
            let _ = tokio::time::timeout_at(deadline, self.stop_protocol()).await;
            if !self.frame_in_flight {
                let exit = correlation::notification(Exit::METHOD, &Value::Null);
                let _ =
                    tokio::time::timeout_at(deadline, self.write_payload(exit, Exit::METHOD)).await;
            }
        }
        self.stdin = Box::new(tokio::io::sink());
        // Its named type ends the chain of futures the compiler follows to show that a request
        // can move between threads.
        let ended: std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> =
            Box::pin(super::wait_child(&mut child, deadline));
        ended.await;
    }
    async fn stop_protocol(&mut self) -> Option<()> {
        let id = self.correlation.begin(Shutdown::METHOD).ok()?;
        let request = correlation::request(id, Shutdown::METHOD, &Value::Null);
        self.write_payload(request, Shutdown::METHOD).await.ok()?;
        // At most sixteen complete messages are handled within the shutdown bound.
        for _ in 0..16 {
            let payload = self.next_payload(Shutdown::METHOD).await.ok()?;
            if correlation::classify(&payload).is_some_and(|incoming| {
                incoming.method.is_none()
                    && incoming.id.as_ref().and_then(Value::as_u64) == Some(id.value())
            }) {
                return Some(());
            }
        }
        None
    }
}
