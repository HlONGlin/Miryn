use std::{sync::Arc, time::Duration};

use miryn_proto::{LinkQuality, DIRECT_QUIC_MTU, MESH_SAFE_QUIC_MTU};
use quinn::{EndpointConfig, MtuDiscoveryConfig, TransportConfig};

pub const MIN_INNER_MTU: u16 = 1180;
pub const MAX_MESH_MTU: u16 = 1200;
const QUIC_MIN_UDP_PAYLOAD: u16 = 1200;
const BACKOFF_STEP: u16 = 32;

#[derive(Clone, Debug)]
pub struct MtuController {
    mesh: bool,
    payload_mtu: u16,
}

impl Default for MtuController {
    fn default() -> Self {
        Self::direct()
    }
}

impl MtuController {
    pub fn direct() -> Self {
        Self {
            mesh: false,
            payload_mtu: DIRECT_QUIC_MTU,
        }
    }

    pub fn mesh() -> Self {
        Self::mesh_with_mtu(MESH_SAFE_QUIC_MTU)
    }

    pub fn mesh_with_mtu(payload_mtu: u16) -> Self {
        Self {
            mesh: true,
            payload_mtu: payload_mtu.clamp(MIN_INNER_MTU, MAX_MESH_MTU),
        }
    }

    pub fn for_link(link: &LinkQuality, tunnel_active: bool) -> Self {
        if tunnel_active || link.is_mesh_encrypted() {
            Self::mesh()
        } else {
            Self::direct()
        }
    }

    pub fn payload_mtu(&self) -> u16 {
        self.payload_mtu
    }

    /// QUIC Initial packets require a UDP payload of at least 1200 bytes.
    pub fn quic_mtu(&self) -> u16 {
        self.payload_mtu.max(QUIC_MIN_UDP_PAYLOAD)
    }

    pub fn record_packet_loss(&mut self, loss_rate: f32) -> u16 {
        if !self.mesh && crate::abr::AbrController::should_migrate(loss_rate) {
            self.payload_mtu = self
                .payload_mtu
                .saturating_sub(BACKOFF_STEP)
                .max(MIN_INNER_MTU);
        }
        self.payload_mtu
    }

    pub fn transport_config(&self) -> Arc<TransportConfig> {
        let mut config = TransportConfig::default();
        let mut discovery = MtuDiscoveryConfig::default();
        discovery.upper_bound(self.quic_mtu());
        config
            .min_mtu(QUIC_MIN_UDP_PAYLOAD)
            .initial_mtu(self.quic_mtu())
            .mtu_discovery_config((!self.mesh).then_some(discovery))
            .datagram_receive_buffer_size(Some(1024 * 1024))
            .keep_alive_interval(Some(Duration::from_secs(3)))
            .max_idle_timeout(Some(
                quinn::IdleTimeout::try_from(Duration::from_secs(15))
                    .expect("15s fits in QUIC idle timeout"),
            ));
        Arc::new(config)
    }

    pub(crate) fn endpoint_config(&self) -> anyhow::Result<EndpointConfig> {
        let mut config = EndpointConfig::default();
        config.max_udp_payload_size(self.quic_mtu())?;
        Ok(config)
    }
}
