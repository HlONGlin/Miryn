//! Miryn single-binary server (Axum control plane + SQLite + QUIC relay).

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use miryn_proto::AuthSigner;
use miryn_server::{
    config::ServerConfig,
    db::Database,
    http_api::{build_router, AppState},
    quic_relay::QuicRelayServer,
};
use tokio::{net::TcpListener, signal, time};
use tracing_subscriber::EnvFilter;

const DEVICE_TIMEOUT_SECS: i64 = 60;
const DEVICE_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let started_at = Instant::now();
    let config = ServerConfig::from_env()?;
    let db = Database::connect(&config.db_url)
        .await
        .context("could not initialize SQLite")?;
    db.mark_stale_devices_offline(DEVICE_TIMEOUT_SECS).await?;
    let signer = AuthSigner::new(config.secret.as_bytes());
    let relay = QuicRelayServer::bind(config.quic_bind, signer.clone())
        .context("could not bind QUIC relay")?;
    let listener = TcpListener::bind(config.http_bind)
        .await
        .context("could not bind HTTP listener")?;
    tracing::info!(http_addr = %listener.local_addr()?, quic_addr = %relay.local_addr()?, "Miryn server listening");

    let router = build_router(AppState {
        config,
        db: db.clone(),
        signer,
        active_relays: relay.active_relays_counter(),
        started_at,
        pending_relays: Default::default(),
        relay_notifiers: Default::default(),
        cert_fingerprints: Default::default(),
        bridge: Default::default(),
    });
    let sweeper = tokio::spawn(sweep_devices(db));
    let shutdown_relay = relay.clone();
    let result = tokio::try_join!(relay.run(), async {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_relay.close();
        })
        .await
        .context("HTTP server failed")
    });
    relay.close();
    sweeper.abort();
    result.map(|_| ())
}

async fn sweep_devices(db: Database) {
    let mut interval = time::interval_at(
        time::Instant::now() + DEVICE_SWEEP_INTERVAL,
        DEVICE_SWEEP_INTERVAL,
    );
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if let Err(error) = db.mark_stale_devices_offline(DEVICE_TIMEOUT_SECS).await {
            tracing::warn!(%error, "could not update offline devices");
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {},
                    _ = ctrl_c() => {},
                }
                return;
            }
            Err(error) => tracing::warn!(%error, "could not listen for SIGTERM"),
        }
    }
    ctrl_c().await;
}

async fn ctrl_c() {
    if let Err(error) = signal::ctrl_c().await {
        tracing::error!(%error, "could not listen for Ctrl+C");
        std::future::pending::<()>().await;
    }
}
