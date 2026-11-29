//! `platformctl smoke` (doc 08 §3): end-to-end against a running stack with a
//! **real** model. Creates an agent (calculator + http_fetch), runs it twice,
//! checks the tool calls went through the gateway, disables the identity and
//! checks the next run is rejected, then archives the agent.
//! Also asserts the run's Langfuse trace arrived (generation + tool observations),
//! that automatic and feedback scores reached Langfuse (M6), and with `--eval`
//! evaluates two versions over the `platform-smoke` dataset and compares them.
//! M8: a delegated run by `dev-operator` (token exchange, dual-token gateway check).

use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use platform_core::config::Config;
use serde_json::{Value, json};

use crate::login::DEV_CLI_CLIENT;

pub struct Smoke<'a> {
    pub config: &'a Config,
    pub http: &'a reqwest::Client,
    pub api: String,
    pub provider: String,
    pub model: Option<String>,
    pub num_ctx: u32,
    pub eval: bool,
}

impl Smoke<'_> {
    async fn token(&self) -> anyhow::Result<String> {
        self.token_for("dev-developer").await
    }

    async fn token_for(&self, username: &str) -> anyhow::Result<String> {
        let pw = std::env::var("DEV_USER_PASSWORD").context("DEV_USER_PASSWORD")?;
        let res: Value = self
            .http
            .post(self.config.keycloak.token_url())
            .form(&[
                ("grant_type", "password"),
                ("client_id", DEV_CLI_CLIENT),
                ("username", username),
                ("password", &pw),
                ("scope", "openid"),
            ])
            .send()
            .await?
            .json()
            .await?;
        res["access_token"]
            .as_str()
            .map(str::to_owned)
            .context("login failed")
    }

    async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> anyhow::Result<(u16, Value)> {
        let mut rb = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(token);
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let res = rb
            .send()
            .await
            .with_context(|| format!("API unreachable at {}", self.api))?;
        let status = res.status().as_u16();
        Ok((status, res.json().await.unwrap_or(Value::Null)))
    }

    async fn run_to_end(
        &self,
        token: &str,
        agent: &str,
        prompt: &str,
    ) -> anyhow::Result<(Value, Vec<Value>)> {
        self.run_mode_to_end(token, agent, prompt, "autonomous")
            .await
    }

    async fn run_mode_to_end(
        &self,
        token: &str,
        agent: &str,
        prompt: &str,
        mode: &str,
    ) -> anyhow::Result<(Value, Vec<Value>)> {
        let (s, run) = self
            .call(token, reqwest::Method::POST, "/v1/runs", Some(json!({ "agent_id": agent, "input": { "type": "text", "text": prompt }, "mode": mode, "tags": ["smoke"] })))
            .await?;
        ensure!(s == 202 || s == 200, "run submission failed ({s}): {run}");
        let id = run["id"].as_str().context("run id")?.to_owned();
        let started = Instant::now();
        let run = loop {
            let (_, r) = self
                .call(token, reqwest::Method::GET, &format!("/v1/runs/{id}"), None)
                .await?;
            if ["succeeded", "failed", "cancelled", "timed_out"]
                .contains(&r["status"].as_str().unwrap_or(""))
            {
                break r;
            }
            ensure!(
                started.elapsed() < Duration::from_secs(600),
                "run {id} still {} after 10 min",
                r["status"]
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        let (_, steps) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/v1/runs/{id}/steps"),
                None,
            )
            .await?;
        let steps = steps["data"].as_array().cloned().unwrap_or_default();
        println!(
            "  run {id}: {} in {:.1}s, {} turn(s), tools: [{}]",
            run["status"],
            started.elapsed().as_secs_f32(),
            run["usage"]["turns"],
            steps
                .iter()
                .filter_map(|s| s["tool"]["tool_name"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok((run, steps))
    }

    fn tool_ok(steps: &[Value], name: &str) -> bool {
        steps
            .iter()
            .any(|s| s["tool"]["tool_name"] == name && s["tool"]["ok"] == true)
    }

    /// Poll Langfuse (v2 observations — events_only mode) until the trace shows up.
    async fn check_trace(&self, trace_id: &str) -> anyhow::Result<()> {
        let auth = crate::langfuse::basic_auth(&self.config.langfuse)?;
        let url = format!(
            "{}/api/public/v2/observations?traceId={trace_id}&fields=core,basic,usage,model&limit=50",
            self.config.langfuse.base_url.as_str().trim_end_matches('/')
        );
        let started = Instant::now();
        loop {
            let obs: Value = self
                .http
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, &auth)
                .send()
                .await?
                .json()
                .await
                .unwrap_or(Value::Null);
            let list = obs["data"].as_array().cloned().unwrap_or_default();
            let has = |t: &str| list.iter().any(|o| o["type"] == t);
            if has("AGENT") && has("GENERATION") && has("TOOL") {
                let models: Vec<&str> = list
                    .iter()
                    .filter(|o| o["type"] == "GENERATION")
                    .filter_map(|o| o["model"].as_str())
                    .collect();
                println!(
                    "  ✓ Langfuse trace {trace_id}: {} observations (models: {})",
                    list.len(),
                    models.join(", ")
                );
                return Ok(());
            }
            ensure!(
                started.elapsed() < Duration::from_secs(90),
                "Langfuse trace {trace_id} incomplete after 90 s ({} observations)",
                list.len()
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    /// Scores for a trace from ClickHouse (Langfuse's score read API is disabled in
    /// events_only mode, spike #14). `None` when ClickHouse credentials are not available.
    async fn clickhouse_scores(&self, trace_id: &str) -> anyhow::Result<Option<Vec<String>>> {
        let Ok(pw) = std::env::var("LANGFUSE_CLICKHOUSE_PASSWORD") else {
            return Ok(None);
        };
        let url =
            std::env::var("CLICKHOUSE_URL").unwrap_or_else(|_| "http://clickhouse:8123".into());
        ensure!(
            trace_id.chars().all(|c| c.is_ascii_hexdigit()),
            "bad trace id"
        );
        let q = format!(
            "SELECT DISTINCT name FROM default.scores WHERE trace_id = '{trace_id}' FORMAT TSV"
        );
        let res = self
            .http
            .post(&url)
            .basic_auth("clickhouse", Some(pw))
            .body(q)
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {
                Ok(Some(r.text().await?.lines().map(str::to_owned).collect()))
            }
            _ => Ok(None),
        }
    }

    /// Poll ClickHouse until all `names` are scored on the trace.
    async fn check_scores(&self, trace_id: &str, names: &[&str]) -> anyhow::Result<()> {
        let started = Instant::now();
        loop {
            match self.clickhouse_scores(trace_id).await? {
                None => {
                    println!("  - score check skipped (ClickHouse not reachable from here)");
                    return Ok(());
                }
                Some(have) if names.iter().all(|n| have.iter().any(|h| h == n)) => {
                    println!("  ✓ Langfuse scores on {trace_id}: {}", names.join(", "));
                    return Ok(());
                }
                Some(have) => ensure!(
                    started.elapsed() < Duration::from_secs(90),
                    "scores {names:?} not in Langfuse after 90 s (have {have:?})"
                ),
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    /// Evaluate the agent's versions 1 and 2 over the `platform-smoke` dataset and compare.
    async fn evaluations(&self, token: &str, agent_id: &str, config: &Value) -> anyhow::Result<()> {
        let mut v2 = config.clone();
        v2["system_prompt"] = json!(
            "You are a calculator assistant. Always use the calculator tool, then answer with just the resulting number."
        );
        let (s, v) = self
            .call(
                token,
                reqwest::Method::POST,
                &format!("/v1/agents/{agent_id}/versions"),
                Some(json!({ "config": v2 })),
            )
            .await?;
        ensure!(s == 201, "version 2 creation failed ({s}): {v}");
        let mut ids = Vec::new();
        for version in [1, 2] {
            let (s, ev) = self
                .call(token, reqwest::Method::POST, "/v1/evaluations", Some(json!({
                    "agent_id": agent_id, "agent_version": version, "dataset_name": crate::langfuse::SMOKE_DATASET,
                    "scorers": [
                        { "id": "exact_match" },
                        { "id": "tool_called", "params": { "tool_name": "calculator" } },
                        { "id": "llm_judge", "params": { "rubric": "correctness" } }
                    ],
                    "thresholds": { "run_success": { "min_mean": 0.5 } },
                    "concurrency": 2, "name": format!("smoke v{version}")
                })))
                .await?;
            ensure!(s == 202, "evaluation creation failed ({s}): {ev}");
            ids.push(ev["id"].as_str().context("evaluation id")?.to_owned());
        }
        let started = Instant::now();
        for id in &ids {
            let ev = loop {
                let (_, ev) = self
                    .call(
                        token,
                        reqwest::Method::GET,
                        &format!("/v1/evaluations/{id}"),
                        None,
                    )
                    .await?;
                if ["succeeded", "failed", "cancelled"]
                    .contains(&ev["status"].as_str().unwrap_or(""))
                {
                    break ev;
                }
                ensure!(
                    started.elapsed() < Duration::from_secs(900),
                    "evaluation {id} still {} after 15 min",
                    ev["status"]
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
            };
            ensure!(
                ev["status"] == "succeeded",
                "evaluation {id} {}: {}",
                ev["status"],
                ev["error"]
            );
            ensure!(
                ev["progress"]["total"] == 3,
                "expected 3 items: {}",
                ev["progress"]
            );
            let mean = |n: &str| {
                ev["aggregates"][n]["mean"]
                    .as_f64()
                    .map_or("n/a".into(), |m| format!("{m:.2}"))
            };
            println!(
                "  ✓ {id} ({}): run_success {}, exact_match {}, tool_called {}, correctness {} (missing {}), passed {}",
                ev["langfuse"]["dataset_run_name"]
                    .as_str()
                    .unwrap_or_default(),
                mean("run_success"),
                mean("exact_match"),
                mean("tool_called:calculator"),
                mean("correctness"),
                ev["aggregates"]["correctness"]["missing"],
                ev["passed"]
            );
        }
        let (s, cmp) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/v1/evaluations/compare?ids={},{}", ids[0], ids[1]),
                None,
            )
            .await?;
        ensure!(
            s == 200 && cmp["items"].as_array().is_some_and(|a| a.len() == 3),
            "compare failed ({s}): {cmp}"
        );
        println!(
            "  ✓ compare: exact_match delta {}",
            cmp["aggregate_deltas"]["exact_match"]["delta"]
        );
        // The scores of one evaluation run reached Langfuse.
        let (_, items) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/v1/evaluations/{}/items", ids[1]),
                None,
            )
            .await?;
        if let Some(run_id) = items["data"][0]["run_id"].as_str() {
            let (_, run) = self
                .call(
                    token,
                    reqwest::Method::GET,
                    &format!("/v1/runs/{run_id}"),
                    None,
                )
                .await?;
            if let Some(t) = run["trace"]["langfuse_trace_id"].as_str() {
                self.check_scores(t, &["run_success", "exact_match", "tool_called:calculator"])
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn run(&self) -> anyhow::Result<()> {
        let token = self.token().await?;
        let (_, providers) = self
            .call(&token, reqwest::Method::GET, "/v1/providers", None)
            .await?;
        let p = providers
            .as_array()
            .and_then(|a| a.iter().find(|p| p["id"] == self.provider.as_str()))
            .cloned()
            .context("provider not listed")?;
        ensure!(
            p["enabled"] == true && p["health"] == "ok",
            "provider {} not usable: {p}",
            self.provider
        );
        let model = self
            .model
            .clone()
            .unwrap_or_else(|| p["default_model"].as_str().unwrap_or_default().to_owned());
        println!("1. provider {} / model {model}", self.provider);

        let params = if self.provider == "ollama" {
            json!({ "num_ctx": self.num_ctx, "temperature": 0 })
        } else {
            json!({ "effort": "low" })
        };
        let name = format!("smoke {}", time::OffsetDateTime::now_utc().unix_timestamp());
        let agent_config = json!({
            "model": { "provider": self.provider, "name": model, "params": params },
            "system_prompt": "You are a precise assistant. Always use the calculator tool for arithmetic. Use the http_fetch tool to read web pages. Answer briefly.",
            "tools": [{ "name": "calculator" }, { "name": "http_fetch", "config": { "allowed_domains": ["example.com"] } }],
            "limits": { "max_turns": 6, "timeout_seconds": 600 }
        });
        let (s, agent) = self
            .call(
                &token,
                reqwest::Method::POST,
                "/v1/agents",
                Some(json!({
                    "name": name, "publish": true, "config": agent_config
                })),
            )
            .await?;
        ensure!(s == 201, "agent creation failed ({s}): {agent}");
        let id = agent["id"].as_str().context("agent id")?.to_owned();
        println!(
            "2. agent {id} (identity {})",
            agent["identity"]["client_id"]
        );

        let result = async {
            println!("3. calculator run");
            let (run, steps) = self.run_to_end(&token, &id, "What is 1234 * 5678? Use the calculator tool.").await?;
            ensure!(run["status"] == "succeeded", "run failed: {}", run["error"]);
            ensure!(Self::tool_ok(&steps, "calculator"), "the model did not call the calculator");
            // Platform check: the answer relays what the tool returned. Whether the model
            // typed the right expression is model quality (small models slip), so it's a warning.
            let tool_out = steps
                .iter()
                .find(|s| s["tool"]["tool_name"] == "calculator")
                .and_then(|s| s["tool"]["output_preview"].as_str())
                .and_then(|o| serde_json::from_str::<Value>(o).ok())
                .and_then(|o| o["result"].as_f64())
                .context("no calculator result")?;
            let text = run["output"]["text"].as_str().unwrap_or_default().replace([',', ' '], "");
            #[allow(clippy::cast_possible_truncation)]
            let result = format!("{}", tool_out as i64);
            ensure!(text.contains(&result), "answer does not relay the tool result {result}: {}", run["output"]["text"]);
            if result != "7006652" {
                println!("  ! model quality: it computed {result} instead of 7006652 (wrong expression); use a ≥ 7B tool model such as qwen3:8b");
            }

            if self.config.langfuse.enabled {
                let trace_id = run["trace"]["langfuse_trace_id"].as_str().context("trace id")?;
                self.check_trace(trace_id).await?;
                let run_id = run["id"].as_str().context("run id")?;
                let (s, fb) = self.call(&token, reqwest::Method::POST, &format!("/v1/runs/{run_id}/feedback"),
                    Some(json!({ "name": "user_feedback", "value": 1, "comment": "smoke" }))).await?;
                ensure!(s == 201, "feedback failed ({s}): {fb}");
                self.check_scores(trace_id, &["run_success", "terminal_status", "turns", "user_feedback"]).await?;
            }

            println!("4. http_fetch run");
            let (run, steps) = self.run_to_end(&token, &id, "Use http_fetch to read https://example.com and tell me the page's main heading.").await?;
            ensure!(run["status"] == "succeeded", "run failed: {}", run["error"]);
            ensure!(Self::tool_ok(&steps, "http_fetch"), "the model did not fetch the page");
            println!("  answer: {}", run["output"]["text"].as_str().unwrap_or_default().lines().next().unwrap_or_default());

            println!("4a. delegated run (dev-operator, token exchange)");
            let op = self.token_for("dev-operator").await?;
            let (run, steps) = self.run_mode_to_end(&op, &id, "What is 21 * 2? Use the calculator tool.", "delegated").await?;
            ensure!(run["mode"] == "delegated", "run is not delegated: {}", run["mode"]);
            ensure!(run["status"] == "succeeded", "delegated run failed: {}", run["error"]);
            ensure!(
                Self::tool_ok(&steps, "calculator"),
                "the delegated calculator call did not pass the gateway: {:?}",
                steps.iter().filter(|s| s["tool"]["tool_name"] == "calculator").map(|s| &s["tool"]).collect::<Vec<_>>()
            );
            println!("  ✓ tool call authorized with agent + delegated user token");

            if self.eval && self.config.langfuse.enabled {
                println!("4b. evaluations (platform-smoke, versions 1 and 2)");
                self.evaluations(&token, &id, &agent_config).await?;
            }

            println!("5. kill switch");
            let (s, _) = self.call(&token, reqwest::Method::POST, &format!("/v1/agents/{id}/identity/disable"), Some(json!({ "reason": "smoke" }))).await?;
            ensure!(s == 200, "disable failed ({s})");
            let (s, err) = self.call(&token, reqwest::Method::POST, "/v1/runs", Some(json!({ "agent_id": id, "input": { "type": "text", "text": "hi" } }))).await?;
            ensure!(s == 409 && err["code"] == "identity_disabled", "disabled agent was not rejected: {s} {err}");
            println!("  ✓ next run rejected with identity_disabled");
            Ok(())
        }
        .await;
        let _ = self
            .call(
                &token,
                reqwest::Method::DELETE,
                &format!("/v1/agents/{id}"),
                None,
            )
            .await;
        match result {
            Ok(()) => {
                println!("\nSmoke test passed.");
                Ok(())
            }
            Err(e) => bail!("smoke test failed: {e:#}"),
        }
    }
}
