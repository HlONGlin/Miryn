use std::{env, net::SocketAddr};

use anyhow::{Context, Result};

const DEV_SECRET: &str = "miryn-dev-secret-change-me";

#[derive(Clone)]
pub struct ServerConfig {
    pub http_bind: SocketAddr,
    pub quic_bind: SocketAddr,
    pub db_url: String,
    pub secret: String,
    pub api_token: Option<String>,
    pub node_name: String,
    pub public_quic_addr: String,
    pub control_url: String,
    pub easytier_peer: Option<String>,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self> {
        let api_token = env::var("MIRYN_API_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        let secret = signing_secret(env::var("MIRYN_SECRET").ok(), api_token.as_deref());
        Ok(Self {
            http_bind: env_or("MIRYN_HTTP_BIND", "0.0.0.0:8787")
                .parse()
                .context("invalid MIRYN_HTTP_BIND")?,
            quic_bind: env_or("MIRYN_QUIC_BIND", "0.0.0.0:8788")
                .parse()
                .context("invalid MIRYN_QUIC_BIND")?,
            db_url: env_or("MIRYN_DB_URL", "sqlite://miryn-server.db?mode=rwc"),
            secret,
            api_token,
            node_name: env_or("MIRYN_NODE_NAME", "miryn-primary"),
            public_quic_addr: env_or("MIRYN_PUBLIC_QUIC_ADDR", "127.0.0.1:8788"),
            control_url: env_or("MIRYN_CONTROL_URL", "http://127.0.0.1:8787"),
            easytier_peer: env::var("MIRYN_EASYTIER_PEER")
                .ok()
                .map(|peer| peer.trim().to_owned())
                .filter(|peer| !peer.is_empty()),
        })
    }
}

fn signing_secret(configured: Option<String>, api_token: Option<&str>) -> String {
    match api_token {
        Some(token) => configured
            .filter(|secret| {
                !secret.is_empty()
                    && secret != DEV_SECRET
                    && secret != "replace-with-strong-random-secret"
            })
            .unwrap_or_else(|| token.to_owned()),
        None => configured.unwrap_or_else(|| DEV_SECRET.to_owned()),
    }
}

fn env_or(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{signing_secret, DEV_SECRET};

    #[test]
    fn authenticated_mode_replaces_public_default_signing_secrets() {
        assert_eq!(signing_secret(None, None), DEV_SECRET);
        for configured in [
            None,
            Some(DEV_SECRET),
            Some("replace-with-strong-random-secret"),
        ] {
            assert_eq!(
                signing_secret(configured.map(str::to_owned), Some("api-key")),
                "api-key"
            );
        }
        assert_eq!(
            signing_secret(Some("explicit-secret".into()), Some("api-key")),
            "explicit-secret"
        );
    }
}
