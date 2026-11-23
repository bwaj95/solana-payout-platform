use std::error::Error;

use payout_backend::{WorkerConfig, worker_runtime};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    /*
     * WorkerConfig loads .env before tracing reads RUST_LOG.
     */
    let config = WorkerConfig::from_env()?;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn"));

    tracing_subscriber::fmt().with_env_filter(filter).init();

    worker_runtime::run(config).await?;

    Ok(())
}
