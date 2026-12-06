-- FeedCourier v0.3.3: Dead-letter lifecycle management (`ignored` status)
-- Rebuilds the leaf `delivery_tasks` table atomically to extend the `status` CHECK constraint
-- with `'ignored'` while preserving all rows, IDs, foreign keys, and indexes.

CREATE TABLE delivery_tasks_v33 (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    route_id INTEGER NOT NULL REFERENCES routes(id) ON DELETE CASCADE,
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    status TEXT NOT NULL DEFAULT 'queued' CHECK (
        status IN (
            'queued',
            'delivering',
            'delivered',
            'retrying',
            'deferred',
            'dead_letter',
            'ignored'
        )
    ),
    lease_until INTEGER,
    checkpoint_json TEXT,
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_attempt_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_status_code INTEGER,
    diagnostic_log TEXT,
    completed_at INTEGER,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    destination_id INTEGER REFERENCES channel_destinations(id) ON DELETE CASCADE,
    UNIQUE (route_id, entry_id)
);

INSERT INTO delivery_tasks_v33 (
    id,
    route_id,
    channel_id,
    entry_id,
    status,
    lease_until,
    checkpoint_json,
    attempt_count,
    next_attempt_at,
    last_status_code,
    diagnostic_log,
    completed_at,
    created_at,
    destination_id
)
SELECT
    id,
    route_id,
    channel_id,
    entry_id,
    status,
    lease_until,
    checkpoint_json,
    attempt_count,
    next_attempt_at,
    last_status_code,
    diagnostic_log,
    completed_at,
    created_at,
    destination_id
FROM delivery_tasks;

-- Snapshot previous `delivery_tasks` autoincrement watermark so deleted tail task IDs are never
-- reused after table rebuild (preserving correlation with `logs.db` and operational audit trails).
CREATE TEMP TABLE _fc_tasks_seq_bak (seq INTEGER);
INSERT INTO _fc_tasks_seq_bak (seq)
SELECT seq FROM sqlite_sequence WHERE name = 'delivery_tasks';

DROP TABLE delivery_tasks;

ALTER TABLE delivery_tasks_v33 RENAME TO delivery_tasks;

DELETE FROM sqlite_sequence WHERE name = 'delivery_tasks';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'delivery_tasks', max_seq
FROM (
    SELECT MAX(val) AS max_seq
    FROM (
        SELECT COALESCE(MAX(seq), 0) AS val FROM _fc_tasks_seq_bak
        UNION ALL
        SELECT COALESCE(MAX(id), 0) AS val FROM delivery_tasks
    )
)
WHERE max_seq > 0;
DROP TABLE _fc_tasks_seq_bak;

CREATE INDEX IF NOT EXISTS idx_delivery_tasks_status_next_attempt
    ON delivery_tasks (status, next_attempt_at);

CREATE INDEX IF NOT EXISTS idx_delivery_tasks_status_lease
    ON delivery_tasks (status, lease_until);

CREATE INDEX IF NOT EXISTS idx_delivery_tasks_entry_status
    ON delivery_tasks (entry_id, status);

CREATE INDEX IF NOT EXISTS idx_delivery_tasks_channel_status_completed
    ON delivery_tasks (channel_id, status, completed_at);

CREATE INDEX IF NOT EXISTS idx_delivery_tasks_destination_id
    ON delivery_tasks (destination_id);
