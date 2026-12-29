//! Requests for library names that go on after the answer they began in.

use std::collections::HashMap;
use std::sync::Arc;

use rift_protocol::context::PublicationEvidence;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::RouteState;
use super::answers::{StandardKey, StandardTarget};

/// Most requests that go on at once. A name past it is asked for by a later answer.
const RUNNING_ASKS_MAX: usize = 64;

/// The declarations one request returned, with the publication they were read from.
#[derive(Debug)]
pub(crate) struct StandardAnswer {
    pub(crate) evidence: PublicationEvidence,
    pub(crate) accepted: Vec<StandardTarget>,
}

/// How one request for library names ended.
#[derive(Clone, Debug)]
pub(crate) enum AskEnd {
    Answered(Arc<StandardAnswer>),
    Failed(RouteState),
}

/// Holds the end of one request once it has ended.
pub(crate) type AskOutcome = watch::Receiver<Option<AskEnd>>;

/// The requests for library names the server has open, one for each name at most.
///
/// Dropping it ends them, so none outlives the server.
#[derive(Debug, Default)]
pub(crate) struct RunningAsks {
    tasks: JoinSet<()>,
    /// The open request of each name, by the client generation that asks.
    open: HashMap<(u64, StandardKey), AskOutcome>,
}

impl RunningAsks {
    /// Forgets the requests that have ended.
    pub(crate) fn forget_ended(&mut self) {
        while self.tasks.try_join_next().is_some() {}
        self.open
            .retain(|_, outcome| outcome.has_changed().is_ok() && outcome.borrow().is_none());
    }

    /// The open request for `key` at `generation`.
    pub(crate) fn outcome_of(&self, generation: u64, key: &StandardKey) -> Option<AskOutcome> {
        self.open.get(&(generation, key.clone())).cloned()
    }

    /// Runs `ask`, the request for `keys` at `generation`. `None` when
    /// [`RUNNING_ASKS_MAX`] requests are open: then nothing is asked.
    pub(crate) fn start(
        &mut self,
        generation: u64,
        keys: impl IntoIterator<Item = StandardKey>,
        ask: impl Future<Output = Option<AskEnd>> + Send + 'static,
    ) -> Option<AskOutcome> {
        if self.tasks.len() >= RUNNING_ASKS_MAX {
            return None;
        }
        let (ended, outcome) = watch::channel(None);
        for key in keys {
            self.open.insert((generation, key), outcome.clone());
        }
        self.tasks.spawn(async move {
            let end = ask.await;
            ended.send_replace(end);
        });
        Some(outcome)
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::identity::SymbolAddress;
    use rift_protocol::revision::Revision;
    use tokio::sync::oneshot;

    use super::*;

    fn key(name: &str) -> StandardKey {
        (
            SymbolAddress::parse(&format!("rift://symbol/rust/std/fs#{name}")).expect("address"),
            Revision::parse("pkg:stdlib/rust@1.98.1").expect("release"),
            None,
        )
    }

    #[tokio::test]
    async fn a_name_that_is_asked_for_joins_the_open_request() {
        let mut asks = RunningAsks::default();
        let (answer, held) = oneshot::channel::<()>();
        let mut first = asks
            .start(1, [key("read")], async move {
                held.await.ok()?;
                Some(AskEnd::Failed(RouteState::Disabled))
            })
            .expect("started");
        asks.forget_ended();
        let joined = asks.outcome_of(1, &key("read")).expect("the open request");
        assert!(joined.same_channel(&first));
        assert!(asks.outcome_of(1, &key("write")).is_none());
        assert!(
            asks.outcome_of(2, &key("read")).is_none(),
            "a request of a replaced client answers no later one"
        );
        answer.send(()).expect("the request still runs");
        first
            .wait_for(Option::is_some)
            .await
            .expect("the request ended");
        asks.forget_ended();
        assert!(asks.outcome_of(1, &key("read")).is_none());
    }

    #[tokio::test]
    async fn dropping_the_server_state_ends_an_open_request() {
        let mut asks = RunningAsks::default();
        let (alive, mut ended) = oneshot::channel::<()>();
        asks.start(1, [key("read")], async move {
            let _alive = alive;
            std::future::pending::<Option<AskEnd>>().await
        })
        .expect("started");
        tokio::task::yield_now().await;
        assert!(matches!(
            ended.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(asks);
        assert!(ended.await.is_err(), "the request was dropped");
    }

    #[tokio::test]
    async fn no_request_starts_past_the_bound() {
        let mut asks = RunningAsks::default();
        for ordinal in 0..RUNNING_ASKS_MAX {
            asks.start(1, [key(&format!("item{ordinal}"))], std::future::pending())
                .expect("within the bound");
        }
        assert!(
            asks.start(1, [key("late")], std::future::pending())
                .is_none()
        );
        assert!(asks.outcome_of(1, &key("late")).is_none());
    }
}
