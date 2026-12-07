use miryn_host::{config::HostConfig, session::Host};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let host = Host::bind(HostConfig::from_env()?)?;
    tokio::select! {
        result = host.run() => result,
        result = tokio::signal::ctrl_c() => Ok(result?),
    }
}
