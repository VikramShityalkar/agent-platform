#!/bin/bash
# Runs once, on first start of an empty Postgres volume (docker-entrypoint-initdb.d).
# Creates the platform, keycloak and langfuse databases and their roles.
# Passwords come from the container environment (see infra/docker-compose.yml and .env).
set -euo pipefail

: "${PLATFORM_MIGRATOR_DB_PASSWORD:?}" "${PLATFORM_APP_DB_PASSWORD:?}"
: "${KEYCLOAK_DB_PASSWORD:?}" "${LANGFUSE_DB_PASSWORD:?}"

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname postgres \
  -v migrator_pw="$PLATFORM_MIGRATOR_DB_PASSWORD" \
  -v app_pw="$PLATFORM_APP_DB_PASSWORD" \
  -v keycloak_pw="$KEYCLOAK_DB_PASSWORD" \
  -v langfuse_pw="$LANGFUSE_DB_PASSWORD" <<'SQL'
CREATE ROLE keycloak LOGIN PASSWORD :'keycloak_pw';
CREATE DATABASE keycloak OWNER keycloak;

CREATE ROLE langfuse LOGIN PASSWORD :'langfuse_pw';
CREATE DATABASE langfuse OWNER langfuse;

-- doc 05 §6: migrator owns the schema (DDL); app gets DML only.
CREATE ROLE platform_migrator LOGIN PASSWORD :'migrator_pw';
CREATE ROLE platform_app LOGIN PASSWORD :'app_pw';
CREATE DATABASE platform OWNER platform_migrator;
SQL

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname platform <<'SQL'
REVOKE ALL ON DATABASE platform FROM PUBLIC;
GRANT CONNECT ON DATABASE platform TO platform_app;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
CREATE SCHEMA platform AUTHORIZATION platform_migrator;
GRANT USAGE ON SCHEMA platform TO platform_app;
ALTER ROLE platform_app SET search_path = platform;
ALTER ROLE platform_migrator SET search_path = platform;
-- Tables the migrator creates later are usable by the app.
-- Append-only tables get their UPDATE/DELETE revoked in their migration.
ALTER DEFAULT PRIVILEGES FOR ROLE platform_migrator IN SCHEMA platform
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO platform_app;
ALTER DEFAULT PRIVILEGES FOR ROLE platform_migrator IN SCHEMA platform
  GRANT USAGE, SELECT ON SEQUENCES TO platform_app;
SQL
