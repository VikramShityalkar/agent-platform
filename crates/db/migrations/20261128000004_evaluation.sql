-- M6: Langfuse outbox, human feedback, evaluations (doc 05 §2, doc 06 §4–5).

CREATE TABLE platform.outbox (
    id              bigserial PRIMARY KEY,
    kind            text NOT NULL CHECK (kind IN ('score', 'dataset_run_item')),
    payload         jsonb NOT NULL,
    dedup_key       text UNIQUE,
    attempts        int NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_error      text,
    delivered_at    timestamptz,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX outbox_pending_idx ON platform.outbox (next_attempt_at) WHERE delivered_at IS NULL;

CREATE TABLE platform.feedback (
    id         text PRIMARY KEY,
    run_id     text NOT NULL REFERENCES platform.runs (id),
    name       text NOT NULL,
    value      jsonb NOT NULL,
    comment    text,
    author_sub text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX feedback_run_idx ON platform.feedback (run_id);

CREATE TABLE platform.evaluations (
    id                        text PRIMARY KEY,
    agent_id                  text NOT NULL REFERENCES platform.agents (id),
    agent_version             int NOT NULL,
    dataset_name              text NOT NULL,
    name                      text,
    status                    text NOT NULL CHECK (status IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    scorers                   jsonb NOT NULL,
    thresholds                jsonb NOT NULL DEFAULT '{}',
    concurrency               int NOT NULL DEFAULT 4,
    repetitions               int NOT NULL DEFAULT 1,
    allow_side_effects        boolean NOT NULL DEFAULT false,
    progress                  jsonb NOT NULL DEFAULT '{"total": 0, "completed": 0, "failed": 0}',
    aggregates                jsonb NOT NULL DEFAULT '{}',
    threshold_results         jsonb NOT NULL DEFAULT '{}',
    passed                    boolean,
    langfuse_dataset_run_name text NOT NULL,
    cost_usd                  numeric(12, 6) NOT NULL DEFAULT 0,
    tokens                    bigint NOT NULL DEFAULT 0,
    error                     jsonb,
    created_by                text NOT NULL,
    created_at                timestamptz NOT NULL DEFAULT now(),
    finished_at               timestamptz,
    FOREIGN KEY (agent_id, agent_version) REFERENCES platform.agent_versions (agent_id, version)
);
CREATE INDEX evaluations_agent_idx ON platform.evaluations (agent_id, created_at DESC);

CREATE TABLE platform.evaluation_items (
    id              bigserial PRIMARY KEY,
    evaluation_id   text NOT NULL REFERENCES platform.evaluations (id),
    dataset_item_id text NOT NULL,
    repetition      int NOT NULL,
    input           jsonb NOT NULL,
    expected_output jsonb,
    run_id          text REFERENCES platform.runs (id),
    status          text NOT NULL CHECK (status IN ('pending', 'running', 'scored', 'failed', 'cancelled')),
    scores          jsonb NOT NULL DEFAULT '{}',
    error           jsonb,
    created_at      timestamptz NOT NULL DEFAULT now(),
    UNIQUE (evaluation_id, dataset_item_id, repetition)
);

ALTER TABLE platform.runs ADD CONSTRAINT runs_evaluation_fk FOREIGN KEY (evaluation_id) REFERENCES platform.evaluations (id);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'platform_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON platform.outbox, platform.feedback, platform.evaluations, platform.evaluation_items TO platform_app;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA platform TO platform_app;
    END IF;
END
$$;
