-- M2: agents, versions, identities, tools, audit log, idempotency keys (doc 05 §2).
-- Runs as platform_migrator; default privileges (infra/postgres/init.sh) grant DML to platform_app.
CREATE SCHEMA IF NOT EXISTS platform;

CREATE TABLE platform.agents (
    id                text PRIMARY KEY,
    name              text NOT NULL,
    slug              text NOT NULL UNIQUE,
    description       text,
    status            text NOT NULL CHECK (status IN ('provisioning', 'active', 'provisioning_failed', 'archived')),
    owner_sub         text NOT NULL,
    owner_username    text,
    published_version int,
    latest_version    int NOT NULL DEFAULT 0,
    max_concurrency   int NOT NULL DEFAULT 10 CHECK (max_concurrency BETWEEN 1 AND 1000),
    archived_at       timestamptz,
    row_version       int NOT NULL DEFAULT 1,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner_sub, name)
);
CREATE INDEX agents_owner_idx ON platform.agents (owner_sub, id DESC);

CREATE TABLE platform.agent_versions (
    agent_id     text NOT NULL REFERENCES platform.agents (id),
    version      int NOT NULL CHECK (version >= 1),
    status       text NOT NULL CHECK (status IN ('draft', 'published', 'superseded', 'retired')),
    config       jsonb NOT NULL,
    config_hash  text NOT NULL,
    tool_scopes  text[] NOT NULL,
    notes        text,
    created_by   text NOT NULL,
    published_at timestamptz,
    retired_at   timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (agent_id, version)
);
CREATE UNIQUE INDEX agent_versions_one_published ON platform.agent_versions (agent_id) WHERE status = 'published';

CREATE TABLE platform.agent_identities (
    agent_id              text PRIMARY KEY REFERENCES platform.agents (id),
    client_id             text NOT NULL UNIQUE,
    keycloak_client_uuid  text UNIQUE,
    service_account_sub   text,
    status                text NOT NULL CHECK (status IN ('provisioning', 'active', 'disabled', 'drifted', 'provisioning_failed')),
    credential_type       text NOT NULL DEFAULT 'client_secret',
    secret_ciphertext     bytea,
    kek_id                text,
    credential_rotated_at timestamptz,
    allowed_scopes        text[] NOT NULL DEFAULT '{}',
    last_synced_at        timestamptz,
    last_token_issued_at  timestamptz,
    disabled_reason       text,
    drift_details         jsonb,
    row_version           int NOT NULL DEFAULT 1,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE platform.tools (
    id                text PRIMARY KEY,
    name              text NOT NULL UNIQUE,
    kind              text NOT NULL CHECK (kind IN ('builtin', 'http')),
    description       text NOT NULL,
    input_schema      jsonb NOT NULL,
    config_schema     jsonb,
    http_config       jsonb,
    side_effects      text NOT NULL CHECK (side_effects IN ('none', 'read', 'write')),
    delegation        jsonb NOT NULL,
    timeout_ms        int NOT NULL,
    enabled           boolean NOT NULL DEFAULT true,
    keycloak_scope_id text,
    row_version       int NOT NULL DEFAULT 1,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now()
);

-- Append-only (doc 05 §2): the app role may only INSERT and SELECT.
CREATE TABLE platform.audit_log (
    id            bigserial PRIMARY KEY,
    ts            timestamptz NOT NULL DEFAULT now(),
    actor_type    text NOT NULL,
    actor_sub     text NOT NULL,
    action        text NOT NULL,
    resource_type text NOT NULL,
    resource_id   text NOT NULL,
    request_id    text,
    details       jsonb NOT NULL DEFAULT '{}'
);
CREATE INDEX audit_log_resource_idx ON platform.audit_log (resource_type, resource_id, ts DESC);

CREATE TABLE platform.idempotency_keys (
    principal_sub   text NOT NULL,
    endpoint        text NOT NULL,
    key             text NOT NULL,
    body_hash       text NOT NULL,
    response_status int,
    response_body   jsonb,
    created_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (principal_sub, endpoint, key)
);
CREATE INDEX idempotency_keys_created_idx ON platform.idempotency_keys (created_at);

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'platform_app') THEN
        GRANT USAGE ON SCHEMA platform TO platform_app;
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA platform TO platform_app;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA platform TO platform_app;
        REVOKE UPDATE, DELETE, TRUNCATE ON platform.audit_log FROM platform_app;
    END IF;
END
$$;
