-- Initial openuu-server schema, translated 1:1 from the former SQLite schema.
-- Type mapping notes:
--   * Server-generated timestamps become TIMESTAMPTZ. A signed revocation's
--     revoked_at is an arbitrary i64 in the protocol, so it stays BIGINT to
--     preserve values outside the TIMESTAMPTZ range.
--   * SQLite INT booleans become BOOLEAN.
--   * Remaining INT columns (sign_count, cert_version, vault version, revocation seq)
--     become BIGINT: sign_count/cert_version are u32 in Rust and u32 max does not fit
--     PG INTEGER; revocation seq is u64.
--   * TEXT/BLOB map to TEXT/BYTEA as-is. device_cert_json stays TEXT (not JSONB):
--     byte-for-byte payload comparison is part of the cert replay idempotency rule.
--   * revocations.revoked_device_id deliberately has NO foreign key to devices:
--     the SQLite version allowed revocation events for device ids that were never
--     enrolled (log-only entries), and that semantics is preserved.

CREATE TABLE accounts (
    owner_id TEXT PRIMARY KEY,
    owner_pubkey_b64 TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE passkey_credentials (
    cred_id_b64 TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
    label TEXT NOT NULL,
    public_key_cose BYTEA NOT NULL,
    sign_count BIGINT NOT NULL,
    supports_prf BOOLEAN NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    last_used_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE account_vault_wraps (
    owner_id TEXT NOT NULL,
    cred_id_b64 TEXT NOT NULL REFERENCES passkey_credentials(cred_id_b64) ON DELETE CASCADE,
    version BIGINT NOT NULL,
    hkdf_salt_b64 TEXT NOT NULL,
    nonce_b64 TEXT NOT NULL,
    ciphertext_b64 TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (owner_id, cred_id_b64)
);

CREATE TABLE devices (
    device_id TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
    display_name TEXT NOT NULL,
    platform TEXT NOT NULL,
    can_be_controlled BOOLEAN NOT NULL,
    can_control BOOLEAN NOT NULL,
    sharing_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    host_pubkey_b64 TEXT,
    cert_version BIGINT NOT NULL DEFAULT 1,
    device_cert_json TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL,
    revoked BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE revocations (
    owner_id TEXT NOT NULL REFERENCES accounts(owner_id),
    seq BIGINT NOT NULL,
    revoked_device_id TEXT NOT NULL,
    revoked_at BIGINT NOT NULL,
    event_json TEXT NOT NULL,
    PRIMARY KEY (owner_id, seq)
);

CREATE INDEX revocations_device_idx ON revocations (owner_id, revoked_device_id);
