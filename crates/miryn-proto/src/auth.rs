use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid token format")]
    InvalidFormat,
    #[error("signature verification failed")]
    InvalidSignature,
    #[error("token expired")]
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenClaims {
    pub subject: String,
    pub scope: String,
    pub issued_at: i64,
    pub expires_at: i64,
}

/// Lightweight HMAC-SHA256 signer used both for control-plane bearer tokens
/// and zero-double-encryption packet authentication over already encrypted mesh tunnels.
#[derive(Clone)]
pub struct AuthSigner {
    secret: Vec<u8>,
}

impl AuthSigner {
    pub fn new(secret: impl Into<Vec<u8>>) -> Self {
        Self {
            secret: secret.into(),
        }
    }

    pub fn issue_token(
        &self,
        subject: impl Into<String>,
        scope: impl Into<String>,
        ttl: Duration,
    ) -> String {
        let now = Utc::now();
        let claims = TokenClaims {
            subject: subject.into(),
            scope: scope.into(),
            issued_at: now.timestamp(),
            expires_at: (now + ttl).timestamp(),
        };
        let payload = serde_json::to_vec(&claims).unwrap_or_default();
        let payload_hex = hex::encode(&payload);
        let sig = self.sign_bytes(&payload);
        format!("{payload_hex}.{}", hex::encode(sig))
    }

    pub fn verify_token(&self, token: &str) -> Result<TokenClaims, AuthError> {
        let (payload_hex, sig_hex) = token.split_once('.').ok_or(AuthError::InvalidFormat)?;
        let payload = hex::decode(payload_hex).map_err(|_| AuthError::InvalidFormat)?;
        let sig = hex::decode(sig_hex).map_err(|_| AuthError::InvalidFormat)?;

        if !self.verify_bytes(&payload, &sig) {
            return Err(AuthError::InvalidSignature);
        }

        let claims: TokenClaims =
            serde_json::from_slice(&payload).map_err(|_| AuthError::InvalidFormat)?;
        if Utc::now().timestamp() > claims.expires_at {
            return Err(AuthError::Expired);
        }
        Ok(claims)
    }

    /// Compute a 16-byte truncated HMAC-SHA256 tag for lightweight packet authentication
    /// when the underlying mesh tunnel is already strongly encrypted.
    pub fn compute_lightweight_tag(&self, frame_seq: u64, payload: &[u8]) -> [u8; 16] {
        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(&frame_seq.to_le_bytes());
        mac.update(payload);
        let full = mac.finalize().into_bytes();
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&full[..16]);
        tag
    }

    pub fn verify_lightweight_tag(&self, frame_seq: u64, payload: &[u8], tag: &[u8; 16]) -> bool {
        let expected = self.compute_lightweight_tag(frame_seq, payload);
        constant_time_eq(&expected, tag)
    }

    fn sign_bytes(&self, data: &[u8]) -> Vec<u8> {
        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key length");
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }

    fn verify_bytes(&self, data: &[u8], sig: &[u8]) -> bool {
        let Ok(mut mac) = HmacSha256::new_from_slice(&self.secret) else {
            return false;
        };
        mac.update(data);
        mac.verify_slice(sig).is_ok()
    }
}

/// Deterministic salted SHA-256 hash for optional device access keys.
pub fn hash_access_key(device_id: &str, access_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"miryn:access:v1:");
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(access_key.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn token_expires_at(ttl_secs: i64) -> DateTime<Utc> {
    Utc::now() + Duration::seconds(ttl_secs)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
