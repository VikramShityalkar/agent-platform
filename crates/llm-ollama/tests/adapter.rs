//! Ollama adapter tests with wiremock + NDJSON recorded from Ollama 0.40 (docs/spikes/ollama.md).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use platform_core::agent_config::{ModelParams, ModelRef, OllamaParams};
use platform_llm::{
    LlmError, LlmProvider, Message, Part, ProviderRaw, Role, Stop, ToolSpec, TurnRequest, no_deltas,
};
use platform_llm_ollama::OllamaProvider;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn model(num_ctx: u32) -> ModelRef {
    ModelRef {
        provider: "ollama".into(),
        name: "qwen2.5:3b".into(),
        params: ModelParams::Ollama(OllamaParams {
            num_ctx,
            temperature: Some(0.0),
            top_p: None,
            think: None,
            keep_alive: None,
        }),
    }
}

fn tools() -> Vec<ToolSpec> {
    ["calculator", "get_current_time"]
        .iter()
        .map(|n| ToolSpec {
            name: (*n).into(),
            description: "d".into(),
            input_schema: json!({ "type": "object" }),
        })
        .collect()
}

async fn serve(body: String) -> (MockServer, Arc<Mutex<Vec<Value>>>) {
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(move |req: &Request| {
            s2.lock()
                .unwrap()
                .push(serde_json::from_slice::<Value>(&req.body).unwrap());
            ResponseTemplate::new(200).set_body_raw(body.clone(), "application/x-ndjson")
        })
        .mount(&server)
        .await;
    (server, seen)
}

fn provider(server: &MockServer) -> OllamaProvider {
    OllamaProvider::new(&server.uri(), None, Duration::from_secs(5))
        .unwrap()
        .with_retry_base(Duration::from_millis(5))
}

async fn turn(
    p: &OllamaProvider,
    msgs: &[Message],
    tools: &[ToolSpec],
    num_ctx: u32,
) -> Result<platform_llm::TurnResult, LlmError> {
    let m = model(num_ctx);
    p.turn(
        TurnRequest {
            turn: 1,
            model: &m,
            system: "sys",
            tools,
            messages: msgs,
            max_output_tokens: 256,
            output_schema: None,
        },
        no_deltas(),
        CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn text_answer_streams_deltas_and_usage() {
    let (server, seen) = serve(fixture("text_answer.ndjson")).await;
    let p = provider(&server);
    let collected = Arc::new(Mutex::new(String::new()));
    let c2 = collected.clone();
    let m = model(4096);
    let msgs = [Message::user_text("17*23?")];
    let r = p
        .turn(
            TurnRequest {
                turn: 1,
                model: &m,
                system: "sys",
                tools: &tools(),
                messages: &msgs,
                max_output_tokens: 256,
                output_schema: None,
            },
            Arc::new(move |d: &str| c2.lock().unwrap().push_str(d)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r.stop, Stop::EndTurn);
    assert_eq!(r.message.text(), "The result of 17*23 is 391.");
    assert_eq!(*collected.lock().unwrap(), "The result of 17*23 is 391.");
    assert!(r.usage.input_tokens > 0 && r.usage.output_tokens > 0);
    assert_eq!(r.message.provider_raw.as_ref().unwrap().provider, "ollama");
    // Request shape: num_ctx + num_predict always sent, system first, tools in function format.
    let body = &seen.lock().unwrap()[0];
    assert_eq!(body["options"]["num_ctx"], 4096);
    assert_eq!(body["options"]["num_predict"], 256);
    assert_eq!(
        body["messages"][0],
        json!({ "role": "system", "content": "sys" })
    );
    assert_eq!(body["tools"][0]["function"]["name"], "calculator");
    assert_eq!(body["stream"], true);
}

#[tokio::test]
async fn parallel_tool_calls_across_chunks() {
    let (server, _) = serve(fixture("parallel_tool_calls.ndjson")).await;
    let r = turn(
        &provider(&server),
        &[Message::user_text("q")],
        &tools(),
        4096,
    )
    .await
    .unwrap();
    assert_eq!(r.stop, Stop::ToolUse);
    let calls = r.message.tool_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0].0, calls[0].1), ("call_mer50vvq", "calculator"));
    assert_eq!(calls[0].2, &json!({ "expression": "17*23" }));
    assert_eq!(calls[1].1, "get_current_time");
}

#[tokio::test]
async fn missing_ids_are_synthesized_and_string_args_parsed() {
    let ndjson = [
        json!({ "message": { "role": "assistant", "content": "", "tool_calls": [
            { "function": { "name": "calculator", "arguments": "{\"expression\":\"1+1\"}" } },
            { "function": { "name": "get_current_time", "arguments": "not json" } } ] }, "done": false }),
        json!({ "message": { "role": "assistant", "content": "" }, "done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 5 }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let (server, _) = serve(ndjson).await;
    let r = turn(
        &provider(&server),
        &[Message::user_text("q")],
        &tools(),
        4096,
    )
    .await
    .unwrap();
    let calls = r.message.tool_calls();
    assert_eq!((calls[0].0, calls[1].0), ("call_1_0", "call_1_1"));
    assert_eq!(calls[0].2, &json!({ "expression": "1+1" }));
    assert_eq!(
        calls[1].2,
        &json!("not json"),
        "malformed args kept raw for the loop's repair hint"
    );
    // Native payload carries the synthesized ids so replayed tool results match.
    assert_eq!(
        r.message.provider_raw.unwrap().payload["tool_calls"][1]["id"],
        "call_1_1"
    );
}

#[tokio::test]
async fn length_is_max_tokens_and_unknown_reason_is_protocol() {
    let (server, _) = serve(fixture("max_tokens.ndjson")).await;
    assert_eq!(
        turn(&provider(&server), &[Message::user_text("q")], &[], 4096)
            .await
            .unwrap()
            .stop,
        Stop::MaxTokens
    );
    let (server, _) = serve(
        json!({ "message": { "content": "" }, "done": true, "done_reason": "load" }).to_string(),
    )
    .await;
    assert!(matches!(
        turn(&provider(&server), &[Message::user_text("q")], &[], 4096).await,
        Err(LlmError::Protocol(_))
    ));
    let (server, _) = serve("{\"message\":{\"content\":\"x\"},\"done\":false}\n".into()).await;
    assert!(
        matches!(
            turn(&provider(&server), &[Message::user_text("q")], &[], 4096).await,
            Err(LlmError::Protocol(_))
        ),
        "no done line"
    );
    let (server, _) = serve("garbage\n".into()).await;
    assert!(matches!(
        turn(&provider(&server), &[Message::user_text("q")], &[], 4096).await,
        Err(LlmError::Protocol(_))
    ));
}

#[tokio::test]
async fn context_overflow_is_caught_before_sending() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let long = Message::user_text("word ".repeat(3000));
    let err = turn(&provider(&server), &[long], &[], 2048)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LlmError::ContextOverflow { limit: 2048, .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn errors_map_to_llm_codes() {
    // Connection refused → Unavailable (after retries).
    let p = OllamaProvider::new("http://127.0.0.1:1", None, Duration::from_secs(1))
        .unwrap()
        .with_retry_base(Duration::from_millis(1));
    assert!(matches!(
        turn(&p, &[Message::user_text("q")], &[], 4096).await,
        Err(LlmError::Unavailable(_))
    ));

    // 404 with Ollama's body → ModelNotFound (recorded in the spike).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(404).set_body_string(r#"{"error":"model 'nope:1b' not found"}"#),
        )
        .mount(&server)
        .await;
    assert!(
        matches!(turn(&provider(&server), &[Message::user_text("q")], &[], 4096).await, Err(LlmError::ModelNotFound(m)) if m.contains("nope:1b"))
    );

    // Other 4xx → BadRequest, not retried.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string(r#"{"error":"bad"}"#))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        turn(&provider(&server), &[Message::user_text("q")], &[], 4096).await,
        Err(LlmError::BadRequest(_))
    ));

    // 5xx is retried, then succeeds.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("text_answer.ndjson"), "application/x-ndjson"),
        )
        .mount(&server)
        .await;
    assert!(
        turn(&provider(&server), &[Message::user_text("q")], &[], 4096)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn cancel_and_idle_timeout_abort_the_stream() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(10)))
        .mount(&server)
        .await;
    let p = provider(&server);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        c2.cancel();
    });
    let m = model(4096);
    let msgs = [Message::user_text("q")];
    let started = std::time::Instant::now();
    let r = p
        .turn(
            TurnRequest {
                turn: 1,
                model: &m,
                system: "s",
                tools: &[],
                messages: &msgs,
                max_output_tokens: 10,
                output_schema: None,
            },
            no_deltas(),
            cancel,
        )
        .await;
    assert_eq!(r.unwrap_err(), LlmError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn history_rendering_and_format_turn() {
    let (server, seen) = serve(fixture("structured_output.ndjson")).await;
    let p = provider(&server);
    let raw = json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "call_x", "function": { "index": 0, "name": "calculator", "arguments": { "expression": "17*23" } } }] });
    let msgs = vec![
        Message::user_text("17*23?"),
        Message {
            role: Role::Assistant,
            parts: vec![Part::ToolCall {
                id: "call_x".into(),
                name: "calculator".into(),
                arguments: json!({ "expression": "17*23" }),
            }],
            provider_raw: Some(ProviderRaw {
                provider: "ollama".into(),
                model: "m".into(),
                payload: raw.clone(),
            }),
        },
        Message::tool_results(vec![
            Part::ToolResult {
                call_id: "call_x".into(),
                name: "calculator".into(),
                content: "391".into(),
                is_error: false,
            },
            Part::ToolResult {
                call_id: "call_y".into(),
                name: "echo".into(),
                content: "e".into(),
                is_error: true,
            },
        ]),
    ];
    let schema = json!({ "type": "object", "properties": { "answer": { "type": "integer" } }, "required": ["answer"], "additionalProperties": false });
    let m = model(4096);
    let r = p
        .turn(
            TurnRequest {
                turn: 2,
                model: &m,
                system: "s",
                tools: &tools(),
                messages: &msgs,
                max_output_tokens: 100,
                output_schema: Some(&schema),
            },
            no_deltas(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&r.message.text()).unwrap()["answer"],
        391
    );
    let body = &seen.lock().unwrap()[0];
    assert_eq!(
        body["messages"][2], raw,
        "same-provider assistant message replayed verbatim"
    );
    assert_eq!(
        body["messages"][3],
        json!({ "role": "tool", "tool_call_id": "call_x", "tool_name": "calculator", "content": "391" })
    );
    assert_eq!(
        body["messages"][4]["tool_call_id"], "call_y",
        "one tool message per result, in order"
    );
    assert_eq!(body["format"], schema);
    assert!(body.get("tools").is_none(), "format turn omits tools");
}
