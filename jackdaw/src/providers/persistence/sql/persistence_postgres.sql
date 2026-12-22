-- PostgreSQL Persistence Schema
-- Event sourcing and checkpoint storage for durable workflow execution
-- Uses JSONB for better performance on PostgreSQL

-- Workflow Events Table: Stores all workflow events for replay and audit
CREATE TABLE IF NOT EXISTS workflow_events (
    id BIGSERIAL PRIMARY KEY,
    instance_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    event_data JSONB NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL,
    sequence_number BIGINT NOT NULL
);

-- Indexes for efficient event queries
CREATE INDEX IF NOT EXISTS idx_events_instance_id ON workflow_events(instance_id);
CREATE INDEX IF NOT EXISTS idx_events_instance_seq ON workflow_events(instance_id, sequence_number);

-- GIN index for efficient JSONB queries on event data (optional, for future enhancements)
CREATE INDEX IF NOT EXISTS idx_events_data ON workflow_events USING GIN (event_data);

-- Workflow Checkpoints Table: Stores latest state per workflow instance
CREATE TABLE IF NOT EXISTS workflow_checkpoints (
    instance_id TEXT PRIMARY KEY NOT NULL,
    current_task TEXT NOT NULL,
    data JSONB NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL
);

-- Journal log: append-only records of Rust workflow instances (steps, signals, events, deadlines)
CREATE TABLE IF NOT EXISTS workflow_journal (
    instance_id TEXT NOT NULL,
    position BIGINT NOT NULL,
    body JSONB NOT NULL,
    PRIMARY KEY (instance_id, position)
);

-- Leases: which engine runs an instance, and until when (milliseconds since the epoch)
CREATE TABLE IF NOT EXISTS workflow_leases (
    instance_id TEXT PRIMARY KEY NOT NULL,
    owner TEXT NOT NULL,
    expires_at BIGINT NOT NULL
);

-- Messages (signals, updates) for instances that another engine runs
CREATE TABLE IF NOT EXISTS workflow_messages (
    id BIGSERIAL PRIMARY KEY,
    instance_id TEXT NOT NULL,
    body JSONB NOT NULL
);

-- Change feed: one row per run with the revision of its latest status change, and one counter for the revisions
CREATE TABLE IF NOT EXISTS workflow_revision (
    id INTEGER PRIMARY KEY,
    value BIGINT NOT NULL
);
INSERT INTO workflow_revision (id, value) VALUES (1, 0) ON CONFLICT (id) DO NOTHING;
CREATE TABLE IF NOT EXISTS workflow_changes (
    instance_id TEXT PRIMARY KEY NOT NULL,
    revision BIGINT NOT NULL,
    created BIGINT NOT NULL,
    deleted BOOLEAN NOT NULL,
    -- The run index: what lists are filtered and ordered by (started_at in microseconds since the epoch)
    namespace TEXT NOT NULL,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    status TEXT NOT NULL,
    started_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS workflow_changes_started ON workflow_changes (started_at, instance_id);
CREATE INDEX IF NOT EXISTS workflow_changes_status ON workflow_changes (status, started_at, instance_id);
CREATE UNIQUE INDEX IF NOT EXISTS workflow_changes_revision ON workflow_changes (revision);

-- Task attempts that run outside the worker: the worker writes one, a runner answers it
CREATE TABLE IF NOT EXISTS task_attempts (
    id TEXT PRIMARY KEY NOT NULL,
    task TEXT NOT NULL,
    workflow TEXT NOT NULL,
    version TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    idempotency_key TEXT NOT NULL,
    input JSONB NOT NULL,
    reply JSONB,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS task_attempts_created ON task_attempts (created_at, id);
