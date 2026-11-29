//! `platformctl` — cross-platform dev/ops CLI (ADR-011, doc 08 §3).

mod bootstrap;
mod dev_secrets;
mod jwt;
mod langfuse;
mod login;
mod migrate;
mod models;
mod probe;
mod retention;
mod smoke;

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use platform_core::config::{Config, Service};

#[derive(Parser)]
#[command(name = "platformctl", version, about = "Agent Platform dev/ops CLI")]
struct Cli {
    /// Env file to load before reading configuration.
    #[arg(long, global = true, default_value = ".env")]
    env_file: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a fresh .env from .env.example with generated secrets.
    DevSecrets {
        /// Template to read.
        #[arg(long, default_value = ".env.example")]
        template: PathBuf,
        /// Overwrite an existing .env.
        #[arg(long)]
        force: bool,
    },
    /// Wait for dependencies, configure the Keycloak realm (dev), check providers.
    Bootstrap {
        /// Seconds to wait for each dependency to become healthy.
        #[arg(long, default_value_t = 180)]
        wait_secs: u64,
    },
    /// Apply database migrations (uses DATABASE_MIGRATOR_URL).
    Migrate,
    /// Print an access token for a dev user (dev only: direct grant on `platform-cli-dev`).
    Login {
        /// e.g. dev-developer
        username: String,
        /// Print the decoded claims instead of the token.
        #[arg(long)]
        claims: bool,
    },
    /// End-to-end test against a running stack with a real model.
    Smoke {
        /// `ollama` (default) or `anthropic`.
        #[arg(long, default_value = "ollama")]
        provider: String,
        /// Model (default: the provider's default model).
        #[arg(long)]
        model: Option<String>,
        /// API base URL (default: PUBLIC_BASE_URL).
        #[arg(long)]
        api_url: Option<String>,
        /// Ollama context size for the smoke agent.
        #[arg(long, default_value_t = 8192)]
        num_ctx: u32,
        /// Also evaluate two versions over the `platform-smoke` dataset (slow with local models).
        #[arg(long)]
        eval: bool,
    },
    /// Apply data retention (doc 05 §5) as platform_migrator: run content, audit rows,
    /// archived agents' Keycloak clients. Schedule daily.
    Retention {
        /// Delete run messages/steps of runs finished more than this many days ago.
        #[arg(long, default_value_t = 90)]
        content_days: u32,
        /// Delete `audit_log` / `tool_call_audit` rows older than this (min 30).
        #[arg(long, default_value_t = 365)]
        audit_days: u32,
        /// Delete Keycloak clients of agents archived more than this many days ago.
        #[arg(long, default_value_t = 30)]
        archived_agent_days: u32,
        /// Only count what would be deleted.
        #[arg(long)]
        dry_run: bool,
    },
    /// Local Ollama models.
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Langfuse helpers.
    Langfuse {
        #[command(subcommand)]
        action: LangfuseAction,
    },
}

#[derive(Subcommand)]
enum ModelsAction {
    /// List models available in Ollama.
    List,
    /// Pull a model into Ollama, e.g. `qwen3:8b`.
    Pull { name: String },
}

#[derive(Subcommand)]
enum LangfuseAction {
    /// Register score configs and model definitions, and create the smoke dataset (idempotent).
    Bootstrap,
    /// Send a test span over OTLP and confirm it shows up as a trace.
    Check {
        /// Seconds to wait for the trace to appear.
        #[arg(long, default_value_t = 60)]
        wait_secs: u64,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Command::DevSecrets { template, force } = &cli.command {
        return dev_secrets::run(template, &cli.env_file, *force);
    }

    match dotenvy::from_path(&cli.env_file) {
        Ok(()) => {}
        Err(e) if e.not_found() => {
            eprintln!(
                "note: {} not found; using process environment (run `platformctl dev-secrets` first)",
                cli.env_file.display()
            );
        }
        Err(e) => return Err(e).context(format!("reading {}", cli.env_file.display())),
    }
    let config = Config::from_env()?;
    config.require(Service::Cli)?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()?;

    match cli.command {
        Command::DevSecrets { .. } => unreachable!("handled above"),
        Command::Bootstrap { wait_secs } => bootstrap::run(&config, &http, wait_secs).await,
        Command::Migrate => migrate::run().await,
        Command::Login { username, claims } => login::run(&config, &http, &username, claims).await,
        Command::Smoke {
            provider,
            model,
            api_url,
            num_ctx,
            eval,
        } => {
            smoke::Smoke {
                config: &config,
                http: &http,
                api: api_url.unwrap_or_else(|| {
                    config
                        .public_base_url
                        .as_str()
                        .trim_end_matches('/')
                        .to_owned()
                }),
                provider,
                model,
                num_ctx,
                eval,
            }
            .run()
            .await
        }
        Command::Retention {
            content_days,
            audit_days,
            archived_agent_days,
            dry_run,
        } => {
            retention::run(
                &config,
                &http,
                retention::Windows {
                    content_days,
                    audit_days,
                    archived_agent_days,
                },
                dry_run,
            )
            .await
        }
        Command::Models { action } => match action {
            ModelsAction::List => models::list(&config, &http).await,
            ModelsAction::Pull { name } => models::pull(&config, &name).await,
        },
        Command::Langfuse { action } => match action {
            LangfuseAction::Check { wait_secs } => langfuse::check(&config, &http, wait_secs).await,
            LangfuseAction::Bootstrap => langfuse::bootstrap(&config).await,
        },
    }
}
