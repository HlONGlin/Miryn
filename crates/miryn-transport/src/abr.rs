use miryn_proto::{ControlMessage, LinkQuality};

const MIGRATION_THRESHOLD: f32 = 0.05;

#[derive(Default)]
pub struct AbrController {
    last_link_was_relay: Option<bool>,
    reduced: bool,
}

impl AbrController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn should_migrate(loss_rate: f32) -> bool {
        loss_rate > MIGRATION_THRESHOLD
    }

    pub fn update(&mut self, link: &LinkQuality, loss_rate: f32) -> Option<ControlMessage> {
        let relay = link.is_relay();
        let previous = self.last_link_was_relay.replace(relay);
        let lossy = Self::should_migrate(loss_rate);
        let reduced = relay || lossy;
        let changed = self.reduced != reduced;
        self.reduced = reduced;

        let (target_bitrate_kbps, target_fps, reason) = if previous == Some(false) && relay {
            (2500, 30, "P2P path switched to relay")
        } else if changed && reduced {
            (
                2500,
                30,
                if relay {
                    "relay path"
                } else {
                    "packet loss exceeded 5%"
                },
            )
        } else if changed {
            (15000, 60, "P2P path recovered")
        } else {
            return None;
        };
        Some(ControlMessage::AbrHint {
            target_bitrate_kbps,
            target_fps,
            reason: reason.into(),
        })
    }
}
