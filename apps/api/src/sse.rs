//! `GET /v1/runs/{id}/events` — SSE over the run's Redis stream (doc 03 §7):
//! replay from `Last-Event-ID` (or the start), then tail with `XREAD BLOCK`;
//! close after the terminal event; keep-alive every 15 s.

use std::{convert::Infallible, time::Duration};

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use platform_auth::{Action, Principal, can};
use platform_core::{ApiError, ErrorCode, events};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{AppState, forbidden, runs::load_run};

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// `deltas` to include `llm.delta` events.
    pub include: Option<String>,
}

type Entry = (String, Value);

/// Parse an `XRANGE`/`XREAD` entry list into `(id, event)` pairs.
fn parse_entries(v: &redis::Value) -> Vec<Entry> {
    let mut out = Vec::new();
    if let redis::Value::Array(items) = v {
        for item in items {
            if let redis::Value::Array(pair) = item
                && let [id, fields] = pair.as_slice()
            {
                let id: String = redis::from_redis_value(id.clone()).unwrap_or_default();
                let fields: Vec<String> =
                    redis::from_redis_value(fields.clone()).unwrap_or_default();
                if let Some(json) = fields
                    .chunks(2)
                    .find(|kv| kv[0] == "event")
                    .and_then(|kv| kv.get(1))
                    && let Ok(event) = serde_json::from_str::<Value>(json)
                {
                    out.push((id, event));
                }
            }
        }
    }
    out
}

fn to_sse(id: &str, mut event: Value) -> Event {
    event["id"] = json!(id);
    let kind = event["type"].as_str().unwrap_or("message").to_owned();
    Event::default().id(id).event(kind).data(event.to_string())
}

/// # Errors
/// 403 / 404 / 502 (Redis unavailable).
pub async fn events(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !can(&principal, Action::ReadRun, None) {
        return Err(forbidden());
    }
    let run = load_run(&state, &id).await?;
    let client = state
        .events
        .clone()
        .ok_or_else(|| ApiError::new(ErrorCode::NotReady).with_detail("event store unavailable"))?;
    let deltas = q.include.as_deref() == Some("deltas");
    let last_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let key = events::stream_key(&id);

    let (tx, mut rx) = mpsc::channel::<Event>(64);
    let run_status = run.status.clone();
    let run_error = run.error;
    tokio::spawn(async move {
        let send = |e: Event| tx.send(e);
        let mut con = match client.get_multiplexed_async_connection().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "SSE: redis unavailable");
                return;
            }
        };
        // 1. Replay.
        let start = last_id
            .as_deref()
            .map_or_else(|| "-".to_owned(), |l| format!("({l}"));
        let replay: redis::Value = match redis::cmd("XRANGE")
            .arg(&key)
            .arg(&start)
            .arg("+")
            .query_async(&mut con)
            .await
        {
            Ok(v) => v,
            Err(_) => redis::Value::Nil,
        };
        let mut cursor = last_id.unwrap_or_else(|| "0-0".into());
        let mut saw_any = false;
        for (eid, ev) in parse_entries(&replay) {
            saw_any = true;
            cursor = eid.clone();
            let terminal = events::TERMINAL_EVENTS.contains(&ev["type"].as_str().unwrap_or(""));
            if (deltas || ev["type"] != "llm.delta") && send(to_sse(&eid, ev)).await.is_err() {
                return;
            }
            if terminal {
                return;
            }
        }
        // Stream expired (24 h) for a finished run: synthesize the terminal event.
        if !saw_any && platform_db::runs::TERMINAL.contains(&run_status.as_str()) {
            let kind = match run_status.as_str() {
                "succeeded" => "run.completed",
                "cancelled" => "run.cancelled",
                "timed_out" => "run.timed_out",
                _ => "run.failed",
            };
            let ev = json!({ "type": kind, "run_id": id, "data": { "status": run_status, "error": run_error } });
            let _ = send(Event::default().event(kind).data(ev.to_string())).await;
            return;
        }
        // 2. Tail.
        loop {
            let v: redis::Value = match redis::cmd("XREAD")
                .arg("BLOCK")
                .arg(15_000)
                .arg("STREAMS")
                .arg(&key)
                .arg(&cursor)
                .query_async(&mut con)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %e, "SSE: XREAD failed");
                    return;
                }
            };
            // XREAD → [[key, [entries]]] or Nil on timeout.
            let entries = match &v {
                redis::Value::Array(streams) => streams
                    .iter()
                    .filter_map(|s| match s {
                        redis::Value::Array(kv) if kv.len() == 2 => Some(parse_entries(&kv[1])),
                        _ => None,
                    })
                    .flatten()
                    .collect(),
                _ => Vec::new(),
            };
            if entries.is_empty() && tx.is_closed() {
                return;
            }
            for (eid, ev) in entries {
                cursor = eid.clone();
                let terminal = events::TERMINAL_EVENTS.contains(&ev["type"].as_str().unwrap_or(""));
                if (deltas || ev["type"] != "llm.delta") && send(to_sse(&eid, ev)).await.is_err() {
                    return;
                }
                if terminal {
                    return;
                }
            }
        }
    });
    let stream = futures_util::stream::poll_fn(move |cx| {
        rx.poll_recv(cx).map(|o| o.map(Ok::<_, Infallible>))
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}
