-- M3: runs (full shape from doc 05 §2, used by the gateway's run check now and the
-- runtime in M4) and the gateway's append-only tool_call_audit.
CREATE TABLE platform.runs (
    id                    text PRIMARY KEY,
    agent_id              text NOT NULL REFERENCES platform.agents (id),
    agent_version         int NOT NULL,
    thread_id             text,
    provider              text NOT NULL,
    model                 text NOT NULL,
    mode                  text NOT NULL DEFAULT 'autonomous' CHECK (mode IN ('autonomous', 'delegated')),
    source                text NOT NULL DEFAULT 'api' CHECK (source IN ('api', 'evaluation')),
    evaluation_id         text,
    -- Copied from the evaluation at submission (doc 06 §5.2); lets the gateway decide check 8 alone.
    allow_side_effects    boolean NOT NULL DEFAULT false,
    status                text NOT NULL CHECK (status IN ('queued', 'running', 'cancelling', 'succeeded', 'failed', 'cancelled', 'timed_out')),
    initiated_by_type     text NOT NULL,
    initiated_by_sub      text NOT NULL,
    initiated_by_username text,
    input                 jsonb NOT NULL,
    output                jsonb,
    error                 jsonb,
    effective_limits      jsonb NOT NULL DEFAULT '{}',
    usage                 jsonb NOT NULL DEFAULT '{}',
    cost_usd              numeric(12, 6) NOT NULL DEFAULT 0,
    langfuse_trace_id     text NOT NULL,
    metadata              jsonb NOT NULL DEFAULT '{}',
    tags                  text[] NOT NULL DEFAULT '{}',
    queued_at             timestamptz NOT NULL DEFAULT now(),
    started_at            timestamptz,
    finished_at           timestamptz,
    heartbeat_at          timestamptz,
    worker_id             text,
    created_at            timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (agent_id, agent_version) REFERENCES platform.agent_versions (agent_id, version)
);
CREATE INDEX runs_agent_idx ON platform.runs (agent_id, created_at DESC);
CREATE INDEX runs_active_idx ON platform.runs (status) WHERE status IN ('queued', 'running', 'cancelling');
CREATE INDEX runs_initiator_idx ON platform.runs (initiated_by_sub, created_at DESC);
CREATE INDEX runs_thread_idx ON platform.runs (thread_id, created_at);
CREATE INDEX runs_evaluation_idx ON platform.runs (evaluation_id);
CREATE INDEX runs_tags_idx ON platform.runs USING gin (tags);

-- Every gateway request, allowed or denied (doc 03 §6.2). Raw input is never stored.
CREATE TABLE platform.tool_call_audit (
    id                 bigserial PRIMARY KEY,
    ts                 timestamptz NOT NULL DEFAULT now(),
    run_id             text,
    agent_id           text,
    agent_client_id    text,
    delegated_user_sub text,
    tool_name          text,
    tool_call_id       text,
    decision           text NOT NULL CHECK (decision IN ('allowed', 'denied')),
    deny_code          text,
    outcome            text CHECK (outcome IN ('ok', 'error', 'timeout')),
    duration_ms        int NOT NULL DEFAULT 0,
    input_hash         text,
    token_jti          text,
    request_id         text
);
CREATE INDEX tool_call_audit_run_idx ON platform.tool_call_audit (run_id, ts);
CREATE INDEX tool_call_audit_agent_idx ON platform.tool_call_audit (agent_id, ts DESC);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'platform_app') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON platform.runs TO platform_app;
        GRANT SELECT, INSERT ON platform.tool_call_audit TO platform_app;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA platform TO platform_app;
        REVOKE UPDATE, DELETE, TRUNCATE ON platform.tool_call_audit FROM platform_app;
    END IF;
END
$$;
