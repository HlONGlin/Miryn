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
    http_api::{build_router_with_relay, AppState},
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
    let cleanup = RelayCleanup::from_env()?;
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

    let router = build_router_with_relay(
        AppState {
            config,
            db: db.clone(),
            signer,
            active_relays: relay.active_relays_counter(),
            started_at,
            pending_relays: Default::default(),
            relay_notifiers: Default::default(),
            cert_fingerprints: Default::default(),
            bridge: Default::default(),
        },
        relay.clone(),
    );
    let sweeper = tokio::spawn(sweep_devices(db, cleanup));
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

struct RelayCleanup {
    retention: chrono::TimeDelta,
    batch: u32,
}

impl RelayCleanup {
    // Existing deployments keep their records until an operator selects a retention window.
    fn from_env() -> Result<Option<Self>> {
        let read = |key: &str, default: u32| -> Result<u32> {
            match std::env::var(key) {
                Ok(value) => value.parse().with_context(|| format!("invalid {key}")),
                Err(std::env::VarError::NotPresent) => Ok(default),
                Err(err) => Err(err.into()),
            }
        };
        let days = read("MIRYN_RELAY_RETENTION_DAYS", 0)?;
        if days == 0 {
            return Ok(None);
        }
        let batch = read("MIRYN_RELAY_CLEANUP_BATCH", 500)?;
        anyhow::ensure!(
            days <= 36500 && (1..=10000).contains(&batch),
            "invalid relay retention or cleanup batch"
        );
        Ok(Some(Self {
            retention: chrono::TimeDelta::days(days.into()),
            batch,
        }))
    }
}

async fn sweep_devices(db: Database, cleanup: Option<RelayCleanup>) {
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
        if let Some(policy) = &cleanup {
            let cutoff = chrono::Utc::now() - policy.retention;
            match db.prune_relay_sessions(cutoff, policy.batch).await {
                Ok(0) => {}
                Ok(rows) => tracing::debug!(rows, "pruned expired relay records"),
                Err(error) => tracing::warn!(%error, "relay cleanup failed"),
            }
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
