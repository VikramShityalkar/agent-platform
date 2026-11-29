//! `platformctl models list|pull` over Ollama's `/api/tags` and `/api/pull`.
//! Shapes checked against Ollama 0.40 (`/api/tags` returns per-model `capabilities`).

use std::io::Write;

use anyhow::{Context, bail};
use platform_core::config::{Config, OllamaConfig};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Tags {
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
pub struct ModelEntry {
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub details: ModelDetails,
    /// Present in recent Ollama versions; older ones need `/api/show`.
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ModelDetails {
    #[serde(default)]
    pub parameter_size: String,
    #[serde(default)]
    pub quantization_level: String,
    #[serde(default)]
    pub context_length: Option<u64>,
}

#[derive(Deserialize)]
struct Show {
    #[serde(default)]
    capabilities: Vec<String>,
}

fn with_auth(req: reqwest::RequestBuilder, cfg: &OllamaConfig) -> reqwest::RequestBuilder {
    match &cfg.auth_header {
        Some(h) => req.header(reqwest::header::AUTHORIZATION, h.expose()),
        None => req,
    }
}

fn endpoint(cfg: &OllamaConfig, path: &str) -> String {
    format!("{}{path}", cfg.base_url.as_str().trim_end_matches('/'))
}

pub async fn tags(cfg: &OllamaConfig, http: &reqwest::Client) -> anyhow::Result<Tags> {
    let res = with_auth(http.get(endpoint(cfg, "/api/tags")), cfg)
        .send()
        .await
        .with_context(|| format!("Ollama unreachable at {}", cfg.base_url))?;
    if !res.status().is_success() {
        bail!("Ollama /api/tags returned {}", res.status());
    }
    Ok(res.json().await?)
}

/// Capabilities of one model (from `/api/tags` if present, else `/api/show`).
pub async fn capabilities(
    cfg: &OllamaConfig,
    http: &reqwest::Client,
    entry: &ModelEntry,
) -> anyhow::Result<Vec<String>> {
    if let Some(c) = &entry.capabilities {
        return Ok(c.clone());
    }
    let res = with_auth(http.post(endpoint(cfg, "/api/show")), cfg)
        .json(&serde_json::json!({ "model": entry.name }))
        .send()
        .await?;
    if !res.status().is_success() {
        bail!("Ollama /api/show returned {}", res.status());
    }
    Ok(res.json::<Show>().await?.capabilities)
}

pub async fn list(config: &Config, http: &reqwest::Client) -> anyhow::Result<()> {
    let cfg = &config.ollama;
    let tags = tags(cfg, http).await?;
    if tags.models.is_empty() {
        println!(
            "No models in Ollama at {}. Try: platformctl models pull {}",
            cfg.base_url, cfg.default_model
        );
        return Ok(());
    }
    println!(
        "{:<32} {:>8} {:>8} {:>8} {:>9}  CAPABILITIES",
        "NAME", "SIZE", "PARAMS", "QUANT", "CONTEXT"
    );
    for m in &tags.models {
        let caps = capabilities(cfg, http, m).await.unwrap_or_default();
        let marker = if m.name == cfg.default_model {
            " (default)"
        } else {
            ""
        };
        #[allow(clippy::cast_precision_loss)]
        let gb = m.size as f64 / 1e9;
        println!(
            "{:<32} {:>6.1}GB {:>8} {:>8} {:>9}  {}{marker}",
            m.name,
            gb,
            m.details.parameter_size,
            m.details.quantization_level,
            m.details
                .context_length
                .map_or_else(|| "-".to_owned(), |c| c.to_string()),
            caps.join(",")
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct PullProgress {
    #[serde(default)]
    status: String,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

pub async fn pull(config: &Config, name: &str) -> anyhow::Result<()> {
    let cfg = &config.ollama;
    // No overall timeout: pulls of large models take many minutes.
    let http = reqwest::Client::new();
    let mut res = with_auth(http.post(endpoint(cfg, "/api/pull")), cfg)
        .json(&serde_json::json!({ "model": name, "stream": true }))
        .send()
        .await
        .with_context(|| format!("Ollama unreachable at {}", cfg.base_url))?;
    if !res.status().is_success() {
        bail!("Ollama /api/pull returned {}", res.status());
    }
    let mut buf = Vec::new();
    let mut last_status = String::new();
    while let Some(chunk) = res.chunk().await? {
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let p: PullProgress = serde_json::from_slice(&line)
                .with_context(|| "unexpected /api/pull line".to_owned())?;
            if let Some(e) = p.error {
                bail!("pull failed: {e}");
            }
            match (p.completed, p.total) {
                (Some(c), Some(t)) if t > 0 => {
                    eprint!("\r{:<40} {:>5.1}%", p.status, (c * 1000 / t) as f64 / 10.0);
                    std::io::stderr().flush().ok();
                }
                _ if p.status != last_status => {
                    eprintln!("\r{}", p.status);
                }
                _ => {}
            }
            last_status = p.status;
        }
    }
    eprintln!();
    if last_status != "success" {
        bail!("pull ended without success (last status: {last_status})");
    }
    println!("pulled {name}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_tags_shape() {
        // Captured from Ollama 0.40.17.
        let json = r#"{"models":[{"name":"qwen2.5:3b","model":"qwen2.5:3b","modified_at":"2026-11-09T20:59:58.9073929+05:30","size":1929913289,"digest":"cd23","details":{"parent_model":"","format":"gguf","family":"qwen2","families":["qwen2"],"parameter_size":"3.1B","quantization_level":"Q4_K_M","context_length":32768,"embedding_length":2048,"runner":"ggml"},"capabilities":["completion","tools"]}]}"#;
        let tags: Tags = serde_json::from_str(json).unwrap();
        let m = &tags.models[0];
        assert_eq!(m.name, "qwen2.5:3b");
        assert_eq!(m.details.parameter_size, "3.1B");
        assert_eq!(m.details.context_length, Some(32768));
        assert_eq!(m.capabilities.as_deref().unwrap(), ["completion", "tools"]);
    }

    #[test]
    fn tolerates_older_tags_without_capabilities() {
        let json = r#"{"models":[{"name":"llama3.1:8b","size":1,"details":{}}]}"#;
        let tags: Tags = serde_json::from_str(json).unwrap();
        assert!(tags.models[0].capabilities.is_none());
    }
}
