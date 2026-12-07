use anyhow::Result;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use miryn_proto::{DeviceRecord, HeartbeatRequest};
use serde_json::Value;
use sqlx::{
    query::Query,
    sqlite::{SqliteArguments, SqlitePoolOptions, SqliteRow},
    Row, Sqlite, SqlitePool,
};

const INSERT_DEVICE: &str = "
    INSERT INTO devices (
        device_id, name, platform, os_detail, status, lan_ips_json, mesh_ips_json,
        public_addr, mac_address, quic_port, ssh_enabled, vdd_supported,
        link_quality_json, access_key_hash, last_seen_at, created_at
    ) VALUES (?, ?, json_extract(?, '$'), ?, json_extract(?, '$'), ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    pub async fn connect(db_url: &str) -> Result<Self> {
        let mut options = SqlitePoolOptions::new();
        if db_url.contains(":memory:") || db_url.contains("mode=memory") {
            options = options.max_connections(1);
        }
        let pool = options.connect(db_url).await?;
        let mut transaction = pool.begin().await?;
        sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(Self { pool })
    }

    pub async fn connect_in_memory() -> Result<Self> {
        Self::connect("sqlite::memory:").await
    }

    pub async fn upsert_device(
        &self,
        device: &DeviceRecord,
        access_key_hash: Option<&str>,
    ) -> Result<()> {
        let sql = format!(
            "{INSERT_DEVICE} ON CONFLICT(device_id) DO UPDATE SET
                name = excluded.name, platform = excluded.platform, os_detail = excluded.os_detail,
                status = excluded.status, lan_ips_json = excluded.lan_ips_json,
                mesh_ips_json = excluded.mesh_ips_json, public_addr = excluded.public_addr,
                mac_address = excluded.mac_address, quic_port = excluded.quic_port,
                ssh_enabled = excluded.ssh_enabled, vdd_supported = excluded.vdd_supported,
                link_quality_json = excluded.link_quality_json, access_key_hash = excluded.access_key_hash,
                last_seen_at = excluded.last_seen_at"
        );
        device_query(&sql, device, access_key_hash)?
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn insert_device(
        &self,
        device: &DeviceRecord,
        access_key_hash: Option<&str>,
    ) -> Result<bool> {
        let sql = format!("{INSERT_DEVICE} ON CONFLICT(device_id) DO NOTHING");
        let result = device_query(&sql, device, access_key_hash)?
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn update_heartbeat(
        &self,
        heartbeat: &HeartbeatRequest,
        seen_at: DateTime<Utc>,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE devices SET status = 'online', lan_ips_json = ?, mesh_ips_json = ?,
                public_addr = ?, quic_port = ?, link_quality_json = ?, last_seen_at = ?
             WHERE device_id = ?",
        )
        .bind(serde_json::to_string(&heartbeat.lan_ips)?)
        .bind(serde_json::to_string(&heartbeat.mesh_ips)?)
        .bind(&heartbeat.public_addr)
        .bind(heartbeat.quic_port)
        .bind(
            heartbeat
                .link_quality
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(timestamp(seen_at))
        .bind(&heartbeat.device_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() != 0)
    }

    pub async fn get_device(&self, device_id: &str) -> Result<Option<DeviceRecord>> {
        sqlx::query("SELECT * FROM devices WHERE device_id = ?")
            .bind(device_id)
            .fetch_optional(&self.pool)
            .await?
            .map(decode_device)
            .transpose()
    }

    pub async fn list_devices(&self) -> Result<Vec<DeviceRecord>> {
        sqlx::query("SELECT * FROM devices ORDER BY device_id")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(decode_device)
            .collect()
    }

    pub async fn upsert_device_cert(&self, device_id: &str, cert_sha256: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO device_certs (device_id, cert_sha256, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(device_id) DO UPDATE SET
                cert_sha256 = excluded.cert_sha256, updated_at = excluded.updated_at
             WHERE device_certs.cert_sha256 != excluded.cert_sha256",
        )
        .bind(device_id)
        .bind(cert_sha256)
        .bind(timestamp(Utc::now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_device_cert(&self, device_id: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT cert_sha256 FROM device_certs WHERE device_id = ?")
                .bind(device_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn count_online_devices(&self) -> Result<usize> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE status = 'online'")
            .fetch_one(&self.pool)
            .await?;
        Ok(usize::try_from(count)?)
    }

    pub async fn record_relay_session(
        &self,
        session_id: &str,
        from_device_id: &str,
        to_device_id: &str,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO relay_sessions (session_id, from_device_id, to_device_id, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(session_id)
        .bind(from_device_id)
        .bind(to_device_id)
        .bind(timestamp(created_at))
        .bind(timestamp(expires_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn mark_stale_devices_offline(&self, timeout_secs: i64) -> Result<u64> {
        let cutoff = TimeDelta::try_seconds(timeout_secs)
            .and_then(|timeout| Utc::now().checked_sub_signed(timeout))
            .ok_or_else(|| anyhow::anyhow!("device timeout out of range"))?;
        let result = sqlx::query(
            "UPDATE devices SET status = 'offline' WHERE status = 'online' AND last_seen_at < ?",
        )
        .bind(timestamp(cutoff))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
}

fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn device_query<'a>(
    sql: &'a str,
    device: &'a DeviceRecord,
    access_key_hash: Option<&'a str>,
) -> Result<Query<'a, Sqlite, SqliteArguments<'a>>> {
    Ok(sqlx::query(sql)
        .bind(&device.device_id)
        .bind(&device.name)
        .bind(serde_json::to_string(&device.platform)?)
        .bind(&device.os_detail)
        .bind(serde_json::to_string(&device.status)?)
        .bind(serde_json::to_string(&device.lan_ips)?)
        .bind(serde_json::to_string(&device.mesh_ips)?)
        .bind(&device.public_addr)
        .bind(&device.mac_address)
        .bind(device.quic_port)
        .bind(device.ssh_enabled)
        .bind(device.vdd_supported)
        .bind(
            device
                .link_quality
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        )
        .bind(access_key_hash)
        .bind(timestamp(device.last_seen_at))
        .bind(timestamp(Utc::now())))
}

fn decode_device(row: SqliteRow) -> Result<DeviceRecord> {
    let link_quality: Option<&str> = row.try_get("link_quality_json")?;
    Ok(DeviceRecord {
        device_id: row.try_get("device_id")?,
        name: row.try_get("name")?,
        platform: serde_json::from_value(Value::String(row.try_get("platform")?))?,
        os_detail: row.try_get("os_detail")?,
        status: serde_json::from_value(Value::String(row.try_get("status")?))?,
        lan_ips: serde_json::from_str(row.try_get("lan_ips_json")?)?,
        mesh_ips: serde_json::from_str(row.try_get("mesh_ips_json")?)?,
        public_addr: row.try_get("public_addr")?,
        mac_address: row.try_get("mac_address")?,
        quic_port: row.try_get("quic_port")?,
        ssh_enabled: row.try_get("ssh_enabled")?,
        vdd_supported: row.try_get("vdd_supported")?,
        link_quality: link_quality.map(serde_json::from_str).transpose()?,
        last_seen_at: row.try_get::<&str, _>("last_seen_at")?.parse()?,
    })
}
