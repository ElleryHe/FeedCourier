-- Composite index for status-filtered Outbox pagination (`GET /api/v1/tasks` and MCP
-- `inspect_failed_deliveries`): satisfies `WHERE status = ?1 ORDER BY id DESC LIMIT ?2`
-- directly from the index without scanning all matching rows into a temporary B-tree.
CREATE INDEX IF NOT EXISTS idx_delivery_tasks_status_id
    ON delivery_tasks (status, id DESC);
