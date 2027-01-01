-- Encrypted per-account persistent state KV for JS plugins (e.g. Bluesky session tokens & DID cache).
-- Keyed by `(plugin_id, state_scope_key)` where `state_scope_key` is the account's
-- `credential_group_key`, so all destinations sharing the same credentials share a single
-- session token and cache without duplicate logins.

CREATE TABLE IF NOT EXISTS plugin_account_state (
    plugin_id TEXT NOT NULL,
    state_scope_key TEXT NOT NULL,
    encrypted_json BLOB NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (plugin_id, state_scope_key)
);

CREATE INDEX IF NOT EXISTS idx_plugin_account_state_plugin
    ON plugin_account_state (plugin_id);
