use crate::error::{BridgeError, Result};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::info;

/// The process runs. That does not depend on the brokers: a restart does not
/// bring them back.
async fn alive() -> StatusCode {
    StatusCode::OK
}

async fn ready(State(ready): State<watch::Receiver<bool>>) -> StatusCode {
    if *ready.borrow() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// Run an HTTP server with the probes `/healthz`, `/startup` and `/ready`.
///
/// `/ready` answers 200 while `ready` is true. The other two always do.
///
/// # Errors
/// Returns an error if the server cannot listen on `address` and `port`.
pub async fn run_health_server(
    address: &str,
    port: u16,
    ready_state: watch::Receiver<bool>,
) -> Result<()> {
    let app = Router::new()
        .route("/healthz", get(alive))
        .route("/startup", get(alive))
        .route("/ready", get(ready))
        .with_state(ready_state);

    let address = format!("{address}:{port}");
    let served = async {
        let listener = TcpListener::bind(&address).await?;
        info!(
            event = "health_server_started",
            address, "Health server is listening"
        );
        axum::serve(listener, app).await
    };
    served
        .await
        .map_err(|source| BridgeError::HealthServer { address, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_readiness_follows_the_state() {
        let (state, receiver) = watch::channel(false);
        assert_eq!(alive().await, StatusCode::OK);
        assert_eq!(
            ready(State(receiver.clone())).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        state.send_replace(true);
        assert_eq!(ready(State(receiver)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_address_in_use_is_reported() {
        let taken = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = taken.local_addr().expect("address");
        let (_state, receiver) = watch::channel(false);
        let error = run_health_server("127.0.0.1", address.port(), receiver)
            .await
            .expect_err("the port is taken");
        assert!(error.to_string().contains(&address.to_string()), "{error}");
    }
}
