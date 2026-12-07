CREATE TABLE IF NOT EXISTS devices (
    device_id TEXT NOT NULL PRIMARY KEY,
    name TEXT NOT NULL,
    platform TEXT NOT NULL,
    os_detail TEXT NOT NULL,
    status TEXT NOT NULL,
    lan_ips_json TEXT NOT NULL,
    mesh_ips_json TEXT NOT NULL,
    public_addr TEXT,
    mac_address TEXT,
    quic_port INTEGER NOT NULL,
    ssh_enabled INTEGER NOT NULL,
    vdd_supported INTEGER NOT NULL,
    link_quality_json TEXT,
    access_key_hash TEXT,
    last_seen_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS devices_status_last_seen
    ON devices (status, last_seen_at);

CREATE TABLE IF NOT EXISTS device_certs (
    device_id TEXT PRIMARY KEY,
    cert_sha256 TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS relay_sessions (
    session_id TEXT NOT NULL PRIMARY KEY,
    from_device_id TEXT NOT NULL,
    to_device_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
