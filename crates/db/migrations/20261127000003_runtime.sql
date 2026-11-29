-- M4: job queue (ADR-007), threads, run steps and the append-only conversation (doc 05 §2).

CREATE TABLE platform.threads (
    id          text PRIMARY KEY,
    agent_id    text NOT NULL REFERENCES platform.agents (id),
    owner_sub   text NOT NULL,
    -- Pinned by the first run (doc 03 §5.1).
    provider    text,
    metadata    jsonb NOT NULL DEFAULT '{}',
    last_run_id text,
    run_count   int NOT NULL DEFAULT 0,
    deleted_at  timestamptz,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX threads_owner_idx ON platform.threads (owner_sub, created_at DESC);
ALTER TABLE platform.runs ADD CONSTRAINT runs_thread_fk FOREIGN KEY (thread_id) REFERENCES platform.threads (id);
-- Only one non-terminal run per thread (doc 03 §9) — enforced, not just checked.
CREATE UNIQUE INDEX runs_one_active_per_thread ON platform.runs (thread_id)
    WHERE thread_id IS NOT NULL AND status IN ('queued', 'running', 'cancelling');

CREATE TABLE platform.run_steps (
    id          text PRIMARY KEY,
    run_id      text NOT NULL REFERENCES platform.runs (id),
    seq         int NOT NULL,
    type        text NOT NULL CHECK (type IN ('llm_turn', 'tool_call')),
    status      text NOT NULL CHECK (status IN ('succeeded', 'failed')),
    started_at  timestamptz NOT NULL,
    finished_at timestamptz NOT NULL,
    duration_ms int NOT NULL,
    llm         jsonb,
    tool        jsonb,
    langfuse_observation_id text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (run_id, seq)
);

CREATE TABLE platform.run_messages (
    id           bigserial PRIMARY KEY,
    run_id       text NOT NULL REFERENCES platform.runs (id),
    thread_id    text,
    seq          int NOT NULL,
    role         text NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
    parts        jsonb NOT NULL,
    provider_raw jsonb,
    created_at   timestamptz NOT NULL DEFAULT now(),
    UNIQUE (run_id, seq)
);
CREATE INDEX run_messages_thread_idx ON platform.run_messages (thread_id, created_at, run_id, seq) WHERE thread_id IS NOT NULL;

CREATE TABLE platform.jobs (
    id           bigserial PRIMARY KEY,
    queue        text NOT NULL,
    kind         text NOT NULL,
    payload      jsonb NOT NULL,
    dedup_key    text UNIQUE,
    priority     smallint NOT NULL DEFAULT 100,
    run_after    timestamptz NOT NULL DEFAULT now(),
    attempts     int NOT NULL DEFAULT 0,
    max_attempts int NOT NULL,
    locked_by    text,
    locked_until timestamptz,
    last_error   text,
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX jobs_ready_idx ON platform.jobs (queue, priority, run_after) WHERE locked_until IS NULL;
CREATE INDEX jobs_locked_idx ON platform.jobs (locked_until) WHERE locked_until IS NOT NULL;

CREATE TABLE platform.jobs_dead (
    id           bigint PRIMARY KEY,
    queue        text NOT NULL,
    kind         text NOT NULL,
    payload      jsonb NOT NULL,
    attempts     int NOT NULL,
    last_error   text,
    created_at   timestamptz NOT NULL,
    died_at      timestamptz NOT NULL DEFAULT now()
);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'platform_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON platform.threads, platform.run_steps, platform.jobs, platform.jobs_dead TO platform_app;
        GRANT SELECT, INSERT ON platform.run_messages TO platform_app;
        REVOKE UPDATE, DELETE, TRUNCATE ON platform.run_messages FROM platform_app;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA platform TO platform_app;
    END IF;
END
$$;
