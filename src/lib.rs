#![doc = include_str!("../README.md")]

mod bridge;
mod conf;
mod error;
mod health;
mod logging;
mod transform;

use std::future::Future;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{error, info};

pub use lapin;

pub use crate::conf::Config;
pub use crate::error::{BridgeError, Result as BridgeResult};
pub use crate::health::run_health_server;
pub use crate::logging::{LogFormat, init_logging};
pub use crate::transform::{Message, MessageTransformer, PassThrough, TransformError};

const RECONNECT_DELAY: Duration = Duration::from_secs(5);
/// How long the bridge may take to end after `shutdown`.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

/// Run the bridge until `shutdown` completes, and connect again after every failure.
///
/// `ready` is true while messages can flow. Use this function in a program with an
/// own HTTP server. To spawn it, move what it borrows into the task. Newer compilers
/// then need a higher recursion limit in the crate that does so:
///
/// ```no_run
/// #![recursion_limit = "256"]
///
/// use amqp_bridge::{BridgeResult, Config, PassThrough, run_with_recovery};
/// use tokio::sync::watch;
///
/// # async fn example() -> BridgeResult<()> {
/// let config = Config::from_env()?;
/// let (ready, mut is_ready) = watch::channel(false);
/// tokio::spawn(async move {
///     run_with_recovery(&config, std::future::pending(), &ready, &PassThrough).await;
/// });
/// let _ = is_ready.wait_for(|ready| *ready).await;
/// # Ok(())
/// # }
/// ```
///
/// End it with `shutdown`. If the future is dropped while it connects, a connection
/// can stay open and hold messages until the process ends.
pub async fn run_with_recovery(
    config: &Config,
    shutdown: impl Future<Output = ()>,
    ready: &watch::Sender<bool>,
    transformer: &impl MessageTransformer,
) {
    let _not_ready_at_end = NotReadyAtEnd(ready);
    let (stop, stopped) = watch::channel(false);
    tokio::select! {
        () = reconnect(config, ready, transformer, stopped) => {}
        () = async {
            shutdown.await;
            info!(event = "shutdown_signal", "Shutting down");
            stop.send_replace(true);
            sleep(SHUTDOWN_LIMIT).await;
        } => {}
    }
}

/// Also when a transformer panics.
struct NotReadyAtEnd<'a>(&'a watch::Sender<bool>);

impl Drop for NotReadyAtEnd<'_> {
    fn drop(&mut self) {
        bridge::set_ready(self.0, false);
    }
}

async fn reconnect(
    config: &Config,
    ready: &watch::Sender<bool>,
    transformer: &impl MessageTransformer,
    mut stop: watch::Receiver<bool>,
) {
    while let Err(failure) = bridge::run(config, ready, transformer, stop.clone()).await {
        bridge::set_ready(ready, false);
        error!(
            event = "bridge_failed",
            error = failure,
            retry_delay_secs = RECONNECT_DELAY.as_secs(),
            "Bridge failed, connecting again"
        );
        let stopped = timeout(RECONNECT_DELAY, stop.wait_for(|stop| *stop)).await;
        if stopped.is_ok() {
            return;
        }
    }
}

/// Run the bridge and a health server until `shutdown` completes.
///
/// # Errors
/// Returns an error if the health server cannot listen on its address.
pub async fn run_bridge_until(
    config: &Config,
    shutdown: impl Future<Output = ()>,
    transformer: &impl MessageTransformer,
) -> BridgeResult<()> {
    info!(
        event = "application_starting",
        source_queue = config.source_queue.as_str(),
        target_exchange = config.target_exchange.as_str(),
        target_routing_key = config.target_routing_key.as_str(),
        prefetch = config.prefetch,
        "Starting AMQP message bridge"
    );

    let (ready, is_ready) = watch::channel(false);
    tokio::select! {
        result = run_health_server(
            &config.health_service_addr,
            config.health_service_port,
            is_ready,
        ) => result,
        () = run_with_recovery(config, shutdown, &ready, transformer) => Ok(()),
    }
}

/// Run the bridge and a health server until Ctrl-C or, on Unix, SIGTERM.
///
/// # Errors
/// Returns an error if the health server cannot listen on its address.
pub async fn run_with_ctrl_c(
    config: &Config,
    transformer: &impl MessageTransformer,
) -> BridgeResult<()> {
    run_bridge_until(config, shutdown_signal(), transformer).await
}

/// A container is stopped with SIGTERM, and its first process ignores a signal
/// that it does not handle.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
