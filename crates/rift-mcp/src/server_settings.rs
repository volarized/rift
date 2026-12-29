//! The `[server]` values of a running server, and which of them it takes over from an edited
//! `rift.toml` without a restart.

use std::sync::Arc;
use std::time::Duration;

use rift_protocol::configuration::ServerConfiguration;
use tokio::sync::watch;

/// The `[server]` table a server runs with now, shared by everything that reads it.
///
/// The process keeps `num_workers`, `port`, and `port_range` for its whole life: they size its
/// worker pools and name its listener. Every other value is read where it is used, so
/// [`Self::take_over`] applies it to the running server.
#[derive(Clone, Debug)]
pub(crate) struct ServerSettings(Arc<watch::Sender<ServerConfiguration>>);

impl ServerSettings {
    /// The settings of a server that starts with `configuration`.
    pub(crate) fn new(configuration: ServerConfiguration) -> Self {
        Self(Arc::new(watch::Sender::new(configuration)))
    }

    /// The table in force now.
    pub(crate) fn current(&self) -> ServerConfiguration {
        self.0.borrow().clone()
    }

    /// How many worktrees the server holds at once.
    pub(crate) fn workspaces(&self) -> usize {
        usize::try_from(self.0.borrow().workspaces).unwrap_or(1)
    }

    /// The span without a request that ends the server or releases a worktree.
    pub(crate) fn idle_timeout(&self) -> Duration {
        idle_timeout(&self.0.borrow())
    }

    /// The bound of one request's whole wait.
    pub(crate) fn readiness_timeout(&self) -> Duration {
        Duration::from_millis(self.0.borrow().timeouts.index.milliseconds())
    }

    /// The bound of one wait for a free worker.
    pub(crate) fn worker_queue_timeout(&self) -> Duration {
        Duration::from_millis(self.0.borrow().worker_queue_timeout.milliseconds())
    }

    /// Takes over the values of `accepted` that need no restart, and answers whether one of
    /// them changed. A value that needs a restart keeps the one in force.
    pub(crate) fn take_over(&self, accepted: &ServerConfiguration) -> bool {
        self.0.send_if_modified(|current| {
            let next = ServerConfiguration {
                num_workers: current.num_workers,
                port: current.port,
                port_range: current.port_range,
                ..accepted.clone()
            };
            let changed = next != *current;
            *current = next;
            changed
        })
    }

    /// A receiver that wakes when values were taken over.
    pub(crate) fn subscribe(&self) -> watch::Receiver<ServerConfiguration> {
        self.0.subscribe()
    }
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self::new(ServerConfiguration::default())
    }
}

/// The idle timeout of `configuration`.
pub(crate) fn idle_timeout(configuration: &ServerConfiguration) -> Duration {
    Duration::from_millis(configuration.timeouts.idle.milliseconds())
}

#[cfg(test)]
mod tests {
    use rift_protocol::configuration::{PortRange, ServerConfiguration};

    use super::ServerSettings;

    /// Every value but the three the process keeps is taken over, and an equal table
    /// changes nothing.
    #[test]
    fn a_running_server_takes_over_every_value_that_needs_no_restart() {
        let started = ServerConfiguration::default();
        let settings = ServerSettings::new(started.clone());
        let edited = ServerConfiguration {
            num_workers: started.num_workers + 1,
            port: Some(12_345),
            port_range: Some(PortRange {
                min: 12_000,
                max: 12_100,
            }),
            workspaces: started.workspaces + 1,
            worker_queue_timeout: rift_protocol::configuration::Duration::from_millis(1_250),
            timeouts: rift_protocol::configuration::ServerTimeouts {
                idle: rift_protocol::configuration::Duration::from_millis(5_000),
                index: rift_protocol::configuration::Duration::from_millis(2_000),
                git: rift_protocol::configuration::Duration::from_millis(100),
                ..started.timeouts
            },
            validation_interval: rift_protocol::configuration::Duration::from_millis(1_000),
        };

        assert!(settings.take_over(&edited));

        assert_eq!(
            settings.current(),
            ServerConfiguration {
                num_workers: started.num_workers,
                port: started.port,
                port_range: started.port_range,
                ..edited.clone()
            }
        );
        assert!(!settings.take_over(&edited), "an equal table");
    }
}
