use std::path::{Path, PathBuf};

use anyhow::{anyhow, ensure, Context, Result};
use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::state::write_private;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct LockConfig {
    pin_hash: Option<String>,
    auto_lock_minutes: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LockState {
    pub(crate) locked: bool,
    pub(crate) has_pin: bool,
    auto_lock_minutes: u32,
}

struct LockSession {
    config: LockConfig,
    locked: bool,
}

impl LockSession {
    fn status(&self) -> LockState {
        LockState {
            locked: self.locked,
            has_pin: self.config.pin_hash.is_some(),
            auto_lock_minutes: self.config.auto_lock_minutes,
        }
    }
}

pub(crate) struct ClientLock {
    path: PathBuf,
    session: Mutex<LockSession>,
}

impl ClientLock {
    pub(crate) fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("lock.json");
        let config: LockConfig = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("无法读取安全锁配置")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LockConfig::default(),
            Err(error) => return Err(error).context("无法读取安全锁配置"),
        };
        let locked = config.pin_hash.is_some();
        Ok(Self {
            path,
            session: Mutex::new(LockSession { config, locked }),
        })
    }

    pub(crate) async fn status(&self) -> LockState {
        self.session.lock().await.status()
    }

    pub(crate) async fn is_locked(&self) -> bool {
        self.session.lock().await.locked
    }

    pub(crate) async fn lock(&self) -> Result<LockState> {
        let mut session = self.session.lock().await;
        ensure!(session.config.pin_hash.is_some(), "请先设置安全锁 PIN");
        session.locked = true;
        Ok(session.status())
    }

    pub(crate) async fn unlock(&self, pin: String) -> Result<bool> {
        let mut session = self.session.lock().await;
        if !verify_pin(session.config.pin_hash.as_deref(), pin).await? {
            return Ok(false);
        }
        session.locked = false;
        Ok(true)
    }

    pub(crate) async fn verify(&self, pin: String) -> Result<bool> {
        let hash = self.session.lock().await.config.pin_hash.clone();
        verify_pin(hash.as_deref(), pin).await
    }

    pub(crate) async fn set_pin(
        &self,
        pin: String,
        current_pin: Option<String>,
        auto_lock_minutes: Option<u32>,
    ) -> Result<LockState> {
        ensure!(
            (4..=16).contains(&pin.chars().count()),
            "PIN 长度需为 4~16 位"
        );
        let mut session = self.session.lock().await;
        if let Some(hash) = session.config.pin_hash.as_deref() {
            let current = current_pin.context("当前 PIN 不正确")?;
            ensure!(verify_pin(Some(hash), current).await?, "当前 PIN 不正确");
        }
        let hash = tokio::task::spawn_blocking(move || {
            let salt = SaltString::generate(&mut OsRng);
            Argon2::default()
                .hash_password(pin.as_bytes(), &salt)
                .map(|hash| hash.to_string())
                .map_err(|error| anyhow!("无法生成 PIN 哈希：{error}"))
        })
        .await??;
        let config = LockConfig {
            pin_hash: Some(hash),
            auto_lock_minutes: auto_lock_minutes.unwrap_or(session.config.auto_lock_minutes),
        };
        self.save(&config)?;
        session.config = config;
        Ok(session.status())
    }

    pub(crate) async fn clear_pin(&self, pin: String) -> Result<LockState> {
        let mut session = self.session.lock().await;
        ensure!(
            verify_pin(session.config.pin_hash.as_deref(), pin).await?,
            "当前 PIN 不正确"
        );
        let config = LockConfig {
            pin_hash: None,
            ..session.config.clone()
        };
        self.save(&config)?;
        session.config = config;
        session.locked = false;
        Ok(session.status())
    }

    pub(crate) async fn set_auto_lock_minutes(&self, minutes: u32) -> Result<LockState> {
        let mut session = self.session.lock().await;
        let config = LockConfig {
            auto_lock_minutes: minutes,
            ..session.config.clone()
        };
        self.save(&config)?;
        session.config = config;
        Ok(session.status())
    }

    fn save(&self, config: &LockConfig) -> Result<()> {
        write_private(&self.path, &serde_json::to_vec_pretty(config)?).context("无法保存安全锁配置")
    }
}

async fn verify_pin(hash: Option<&str>, pin: String) -> Result<bool> {
    let Some(hash) = hash.map(str::to_owned) else {
        return Ok(false);
    };
    if !(4..=16).contains(&pin.chars().count()) {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || {
        let hash = PasswordHash::new(&hash).map_err(|_| anyhow!("安全锁 PIN 哈希无效"))?;
        Ok(Argon2::default()
            .verify_password(pin.as_bytes(), &hash)
            .is_ok())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pin_lifecycle_persists_argon2_hash_and_lock_on_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("miryn-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let lock = ClientLock::load(&dir)?;
        assert!(lock.lock().await.is_err());
        assert!(lock.set_pin("123".into(), None, None).await.is_err());
        let state = lock.set_pin("1234".into(), None, Some(5)).await?;
        assert!(state.has_pin && !state.locked);
        assert_eq!(state.auto_lock_minutes, 5);
        let saved: LockConfig = serde_json::from_slice(&std::fs::read(dir.join("lock.json"))?)?;
        assert!(saved.pin_hash.unwrap().starts_with("$argon2id$"));
        assert!(lock.lock().await?.locked);
        assert!(!lock.unlock("5678".into()).await?);
        assert!(lock.is_locked().await);
        assert!(lock.unlock("1234".into()).await?);
        assert!(lock.set_pin("5678".into(), None, None).await.is_err());
        lock.set_pin("5678".into(), Some("1234".into()), None)
            .await?;
        lock.set_auto_lock_minutes(10).await?;

        let restarted = ClientLock::load(&dir)?;
        let state = restarted.status().await;
        assert!(state.has_pin && state.locked);
        assert_eq!(state.auto_lock_minutes, 10);
        assert!(restarted.clear_pin("1234".into()).await.is_err());
        let cleared = restarted.clear_pin("5678".into()).await?;
        assert!(!cleared.has_pin && !cleared.locked);
        assert!(!ClientLock::load(&dir)?.is_locked().await);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
