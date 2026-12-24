use amqp_bridge::{BridgeResult, Config, LogFormat, PassThrough, init_logging, run_with_ctrl_c};
use tracing::error;

/// Runs the bridge with the configuration from the environment until Ctrl-C or SIGTERM.
// One thread is enough: the bridge waits for the brokers most of the time, and
// lapin reads and writes the sockets on threads of its own.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    init_logging(LogFormat::from_env());
    let code = if let Err(error) = run().await {
        error!(event = "application_failed", %error, "Cannot run");
        eprintln!("{error}");
        1
    } else {
        0
    };
    // Returning would drop the runtime first, and a lapin thread that is still
    // connecting panics without it.
    std::process::exit(code);
}

async fn run() -> BridgeResult<()> {
    let config = Config::from_env()?;
    run_with_ctrl_c(&config, &PassThrough).await
}
