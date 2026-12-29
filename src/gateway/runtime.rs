//! The runtime the shard runners have to themselves.
//!
//! twilight-gateway heartbeats only while its shard is polled. On threads of
//! their own the runners are polled on time however busy the workers, the
//! metrics and the REST client keep the threads of the main runtime.

use std::future::Future;
use tokio::{
    runtime::{Builder, Runtime},
    task::JoinSet,
};

/// The most threads the shards share. A shard only reads, sorts and queues
/// its events there, so a few threads serve many shards.
const MAX_THREADS: usize = 4;

/// A Tokio runtime for the shard runners only. Dropping it, which is allowed
/// in async code, stops what still runs on it without waiting.
pub struct GatewayRuntime {
    /// `None` only while it is dropped.
    runtime: Option<Runtime>,
}

impl GatewayRuntime {
    /// Start the threads for this many shards.
    ///
    /// # Errors
    ///
    /// When the system cannot start them.
    pub fn new(shards: usize) -> std::io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(shards.clamp(1, MAX_THREADS))
            .thread_name("gateway")
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    /// Spawn a shard runner here, as one of `runners`.
    pub fn spawn(
        &self,
        runners: &mut JoinSet<()>,
        runner: impl Future<Output = ()> + Send + 'static,
    ) {
        if let Some(runtime) = &self.runtime {
            runners.spawn_on(runner, runtime.handle());
        }
    }
}

impl Drop for GatewayRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    /// Runners go on while the main runtime's only thread is blocked.
    #[tokio::test]
    async fn runners_do_not_wait_for_the_main_runtime() {
        let gateway = GatewayRuntime::new(1).unwrap();
        let mut runners = JoinSet::new();
        let (sent, beats) = mpsc::channel();
        gateway.spawn(&mut runners, async move {
            for beat in 1..=3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                sent.send(beat).unwrap();
            }
        });

        // Blocks this thread, on which every other task would run.
        let wait = Duration::from_secs(5);
        for beat in 1..=3 {
            assert_eq!(beats.recv_timeout(wait), Ok(beat));
        }
        assert!(runners.join_next().await.unwrap().is_ok());
    }
}
