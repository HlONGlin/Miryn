use std::{collections::HashSet, sync::Arc};

use anyhow::Result;
use miryn_proto::{MeshKind, MeshPeer, MeshProvider};
use tokio::task::JoinSet;

use crate::{
    EasyTierProvider, NetBirdProvider, TailscaleProvider, WireGuardProvider, ZeroTierProvider,
};

#[derive(Clone)]
pub struct MeshManager {
    easytier: Arc<EasyTierProvider>,
    providers: Vec<Arc<dyn MeshProvider>>,
    enabled: HashSet<MeshKind>,
}

impl Default for MeshManager {
    fn default() -> Self {
        Self::new(EasyTierProvider::default())
    }
}

impl MeshManager {
    pub fn new(easytier: EasyTierProvider) -> Self {
        let easytier = Arc::new(easytier);
        Self {
            providers: vec![
                easytier.clone(),
                Arc::new(TailscaleProvider::default()),
                Arc::new(ZeroTierProvider::default()),
                Arc::new(NetBirdProvider::default()),
                Arc::new(WireGuardProvider::default()),
            ],
            enabled: HashSet::from([MeshKind::EasyTier]),
            easytier,
        }
    }

    pub async fn stop_sidecar(&self) -> Result<()> {
        self.easytier.stop_sidecar().await
    }

    pub fn set_provider(&mut self, provider: Arc<dyn MeshProvider>) {
        let kind = provider.kind();
        if let Some(existing) = self
            .providers
            .iter_mut()
            .find(|current| current.kind() == kind)
        {
            *existing = provider;
        }
    }

    pub fn set_provider_enabled(&mut self, kind: MeshKind, enabled: bool) {
        if enabled {
            self.enabled.insert(kind);
        } else {
            self.enabled.remove(&kind);
        }
    }

    pub fn enabled_providers(&self) -> Vec<Arc<dyn MeshProvider>> {
        self.providers
            .iter()
            .filter(|provider| self.enabled.contains(&provider.kind()))
            .cloned()
            .collect()
    }

    pub async fn discover_all_peers(&self) -> Result<Vec<MeshPeer>> {
        let providers = self.enabled_providers();
        let mut results = vec![Vec::new(); providers.len()];
        let mut tasks = JoinSet::new();
        for (index, provider) in providers.into_iter().enumerate() {
            tasks.spawn(async move { (index, provider.kind(), provider.discover_peers().await) });
        }
        while let Some(discovery) = tasks.join_next().await {
            let (index, provider, peers) = discovery?;
            match peers {
                Ok(peers) => results[index] = peers,
                Err(error) => tracing::debug!(?provider, %error, "mesh discovery unavailable"),
            }
        }
        Ok(results.into_iter().flatten().collect())
    }
}
