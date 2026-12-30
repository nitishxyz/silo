#![cfg(feature = "client")]
use futures::StreamExt;
use otto_llm::{
    anthropic::{self, AnthropicConfig, AnthropicModel, convert, stream},
    auth::{AuthMode, Credential, CredentialSource, CredentialStore, now_ms},
    http::{HttpClient, RetryPolicy},
    *,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
const TEXT: &str = include_str!("fixtures/anthropic/text.sse");
const THINKING: &str = include_str!("fixtures/anthropic/thinking.sse");
const REDACTED: &str = include_str!("fixtures/anthropic/redacted.sse");
const PARALLEL: &str = include_str!("fixtures/anthropic/parallel.sse");
const SEARCH: &str = include_str!("fixtures/anthropic/web_search.sse");
const MAX: &str = include_str!("fixtures/anthropic/max_tokens.sse");
const MAX_TOOL: &str = include_str!("fixtures/anthropic/max_tokens_tool.sse");
const ERROR: &str = include_str!("fixtures/anthropic/overloaded.sse");
async fn events(raw: &str, seed: u64) -> Vec<StreamEvent> {
    testing::collect_events(stream::decode(testing::chunked(raw.as_bytes(), seed), "claude-sonnet-4-6")).await
}
fn parts(events: &[StreamEvent]) -> Vec<Part> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::PartDone { part } => Some(part.clone()),
            _ => None,
        })
        .collect()
}
fn request() -> Request {
    Request { model: "claude-sonnet-4-6".into(), items: vec![Item::user_text("u", "Hello")], ..Request::default() }
}
#[test]
fn adaptive_efforts_clamp_to_what_the_model_takes() {
    for (model, effort, expected) in [
        ("claude-sonnet-4-6", Effort::Xhigh, "max"),
        ("claude-opus-4-6", Effort::Max, "max"),
        ("claude-opus-4-7", Effort::Xhigh, "xhigh"),
        ("claude-opus-4-7", Effort::Max, "max"),
        ("claude-opus-5-5", Effort::Minimal, "low"),
    ] {
        let req = Request { model: model.into(), reasoning: Some(Reasoning::Effort(effort)), ..request() };
        let body = convert::body(&req).unwrap();
        assert_eq!(
            (body["thinking"]["type"].as_str(), body["output_config"]["effort"].as_str()),
            (Some("adaptive"), Some(expected)),
            "{model} {effort:?}"
        );
    }
}
#[tokio::test]
async fn fixtures_are_chunk_independent() {
    for raw in [TEXT, THINKING, REDACTED, PARALLEL, SEARCH, MAX] {
        let expected = events(raw, 0).await;
        assert!(matches!(expected.first(), Some(StreamEvent::Start { .. })));
        assert!(matches!(expected.last(), Some(StreamEvent::Finish { .. })));
        for seed in [1, 7, 42, 100, 999] {
            assert_eq!(events(raw, seed).await, expected);
        }
    }
    let text = events(TEXT, 0).await;
    assert_eq!(parts(&text), vec![Part::text("Hello!")]);
    assert!(text.contains(&StreamEvent::Usage(Usage { input: 10, output: 3, cache_read: 20, cache_write: 30, reasoning: 0, cache_write_1h: 0 })));
    let tools = parts(&events(PARALLEL, 0).await);
    assert!(matches!(&tools[0], Part::ToolCall { input, call_id, .. } if *input == json!({"city":"Paris"}) && call_id == "call_a"));
    assert!(matches!(&tools[1], Part::ToolCall { input, .. } if *input == json!({})));
    assert!(matches!(events(MAX, 0).await.last(), Some(StreamEvent::Finish { reason: FinishReason::MaxTokens, .. })));
}
#[tokio::test]
async fn opaque_replay_is_unchanged() {
    for (raw, expected) in [
        (THINKING, json!({"type":"thinking","thinking":"Check the weather.","signature":"EqQBCgIY+abc/="})),
        (REDACTED, json!({"type":"redacted_thinking","data":"AbCd+/=Encrypted"})),
    ] {
        let parts = parts(&events(raw, 3).await);
        let mut req = request();
        req.items.push(Item::new("a", Role::Assistant, parts));
        let body = convert::body(&req).unwrap();
        assert_eq!(serde_json::to_vec(&body["messages"][1]["content"][0]).unwrap(), serde_json::to_vec(&expected).unwrap());
    }
    let result = events(SEARCH, 0).await;
    assert!(result.iter().any(|e| matches!(e, StreamEvent::HostedProgress { tool, .. } if tool == "web_search")));
    let blocks = parts(&result);
    assert!(matches!(&blocks[0], Part::ToolCall { kind: CallKind::Hosted, opaque: Some(_), .. }));
    assert!(matches!(&blocks[1], Part::HostedResult { opaque: Some(_), .. }));
    assert!(matches!(&blocks[2], Part::Text { citations, .. } if citations.len() == 1 && citations[0].raw.is_some()));
}
#[tokio::test]
async fn terminal_errors_and_finish_reasons() {
    for seed in [0, 1, 10, 42] {
        let events: Vec<_> = stream::decode(testing::chunked(ERROR.as_bytes(), seed), "model").collect().await;
        assert_eq!(events.last().unwrap().as_ref().unwrap_err().class, ErrorClass::Overloaded);
        assert_eq!(events.len(), 3);
    }
    for (wire, reason) in
        [("pause_turn", FinishReason::PauseTurn), ("refusal", FinishReason::Refusal), ("model_context_window_exceeded", FinishReason::MaxTokens)]
    {
        assert!(matches!(events(&MAX.replace("max_tokens", wire), 0).await.last(), Some(StreamEvent::Finish { reason: got, .. }) if *got == reason));
    }
    let truncated: Vec<_> = stream::decode(testing::chunked(b"", 0), "m").collect().await;
    assert_eq!(truncated[0].as_ref().unwrap_err().class, ErrorClass::Network);
    // Mid-stream: a plan's usage limit and billing end the turn as a spent quota; a plain throttle stays one.
    let sse = |kind: &str, message: &str| {
        format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"{message}\"}}}}\n\n")
    };
    for (raw, class) in [
        (sse("rate_limit_error", "You've reached your usage limit. Resets in 3h"), ErrorClass::QuotaExhausted),
        (sse("billing_error", "Your credit balance is too low"), ErrorClass::QuotaExhausted),
        (sse("rate_limit_error", "Too many requests"), ErrorClass::RateLimited),
    ] {
        let events: Vec<_> = stream::decode(testing::chunked(raw.as_bytes(), 0), "m").collect().await;
        assert_eq!(events.last().unwrap().as_ref().unwrap_err().class, class, "{raw}");
    }
}
#[tokio::test]
async fn max_tokens_mid_tool_call_drops_the_call() {
    // As seen live: the tool block never gets `content_block_stop`.
    let closed = MAX_TOOL
        .replace("event: message_delta", "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\nevent: message_delta");
    // An open text block at the cut is kept.
    let open_text = MAX.replace("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n", "");
    for raw in [MAX_TOOL, closed.as_str()] {
        for seed in [0, 1, 7, 42] {
            let events = events(raw, seed).await;
            assert_eq!(parts(&events), vec![Part::text("Writing it.")], "seed {seed}");
            assert!(matches!(events.last(), Some(StreamEvent::Finish { reason: FinishReason::MaxTokens, .. })));
        }
    }
    assert_ne!(open_text, MAX);
    assert_eq!(parts(&events(&open_text, 0).await), vec![Part::text("Partial")]);
    // Any other stop with an open or broken block is still a protocol error.
    for raw in [MAX_TOOL.replace("max_tokens", "tool_use"), closed.replace("max_tokens", "tool_use")] {
        let events: Vec<_> = stream::decode(testing::chunked(raw.as_bytes(), 0), "m").collect().await;
        assert_eq!(events.last().unwrap().as_ref().unwrap_err().class, ErrorClass::Other);
    }
}
#[test]
fn thinking_budget_stays_below_max_tokens() {
    let req = Request { max_output: Some(4096), reasoning: Some(Reasoning::Budget(16384)), ..request() };
    let body = convert::body(&req).unwrap();
    assert_eq!((body["max_tokens"].as_u64(), body["thinking"]["budget_tokens"].as_u64()), (Some(4096), Some(2048)));
}
#[test]
fn alternation_cache_tools_and_effort() {
    let mut req = request();
    req.system = vec!["stable".into(), "dynamic".into()];
    req.items.extend([
        Item::new("t", Role::Tool, vec![Part::ToolResult { call_id: "c".into(), content: vec![ResultPart::text("ok")], is_error: false }]),
        Item::new("s", Role::System, vec![Part::System { text: "reminder".into() }]),
    ]);
    req.tools = vec![ToolDef {
        name: "web_search".into(),
        description: "".into(),
        input_schema: Value::Null,
        kind: ToolKind::Hosted { tool: "web_search_20250305".into(), config: json!({"max_uses":2}) },
        defer_loading: true,
    }];
    req.parallel_tools = Some(false);
    req.cache.long_ttl = true;
    req.temperature = Some(0.5);
    req.reasoning = Some(Reasoning::Effort(Effort::High));
    req.extra = Some(json!({"output_config":{"format":{"type":"json_schema","schema":{"type":"object"}}}}));
    let body = convert::body(&req).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["content"][0]["type"], "tool_result");
    assert!(body["messages"][0]["content"][2]["text"].as_str().unwrap().contains("system-reminder"));
    assert_eq!(body["tools"][0]["max_uses"], 2);
    assert_eq!(body["tools"][0]["defer_loading"], true);
    assert_eq!(body["tool_choice"]["disable_parallel_tool_use"], true);
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["thinking"]["display"], "summarized");
    assert_eq!(body["output_config"]["effort"], "high");
    assert!(body.get("temperature").is_none());
    assert_eq!(body.to_string().matches("cache_control").count(), 3);
    assert_eq!(body["system"][1]["cache_control"]["ttl"], "1h");
    req.model = "claude-opus-5-5".into();
    let body = convert::body(&req).unwrap();
    assert_eq!(body["messages"][1]["role"], "system");
    assert!(body.to_string().matches("cache_control").count() <= 4);
    // A system item right after a reply (a subagent report waking the parent) can't be a system message.
    let mut woken = req.clone();
    woken.items = vec![
        Item::user_text("u", "go"),
        Item::new("a", Role::Assistant, vec![Part::text("delegated")]),
        Item::new("s", Role::System, vec![Part::System { text: "Subagent completion".into() }]),
    ];
    let body = convert::body(&woken).unwrap();
    assert_eq!(body["messages"][2]["role"], "user");
    assert!(body["messages"][2]["content"][0]["text"].as_str().unwrap().contains("<system-reminder>\nSubagent completion"));
    // A notice the user's next message follows (input queued behind it) can't be a system message either: a system
    // message must precede a reply or end the request.
    let mut queued = req.clone();
    queued.items = vec![
        Item::user_text("u", "go"),
        Item::new("a", Role::Assistant, vec![Part::text("on it")]),
        Item::user_text("u2", "and this"),
        Item::new("s", Role::System, vec![Part::System { text: "Subagent completion".into() }]),
        Item::new("s2", Role::System, vec![Part::System { text: "Job finished".into() }]),
        Item::user_text("u3", "also that"),
        Item::new("a2", Role::Assistant, vec![Part::text("ok")]),
        Item::user_text("u4", "next"),
        Item::new("s3", Role::System, vec![Part::System { text: "before a reply".into() }]),
        Item::new("a3", Role::Assistant, vec![Part::text("done")]),
        Item::user_text("u5", "last"),
        Item::new("s4", Role::System, vec![Part::System { text: "at the end".into() }]),
    ];
    let body = convert::body(&queued).unwrap();
    let roles: Vec<&str> = body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user", "system", "assistant", "user", "system"]);
    assert!(body["messages"][2].to_string().contains("<system-reminder>\\nSubagent completion"));
    for (i, role) in roles.iter().enumerate() {
        if *role == "system" {
            assert!(roles.get(i + 1).is_none_or(|next| *next == "assistant"), "system at {i} precedes {:?}", roles.get(i + 1));
        }
    }
    req.model = "claude-haiku-4-5-20251001".into();
    assert_eq!(convert::body(&req).unwrap()["thinking"]["budget_tokens"], 8192);
    req.cache.disabled = true;
    assert!(!convert::body(&req).unwrap().to_string().contains("cache_control"));
}
#[test]
fn native_unknown_blocks_survive() {
    let block = json!({"type":"future_tool_result","opaque":"keep","nested":{"a":1}});
    let decoded: anthropic::api::ContentBlock = serde_json::from_value(block.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), block);
}
fn credential(access: &str) -> Credential {
    Credential::OAuth { access: access.into(), refresh: "refresh".into(), expires_at_ms: now_ms() + 3_600_000, account_id: None, extra: Value::Null }
}
#[tokio::test]
async fn http_401_refresh_retry_and_count_tokens() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    // An unset `max_output` sends the catalog's (models.dev) output limit.
    let limit = anthropic::model_info("claude-sonnet-4-6").unwrap().caps.max_output;
    assert!(limit > 8192);
    let server = tokio::spawn(async move {
        for n in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let header_end = loop {
                let mut buf = [0; 4096];
                let read = socket.read(&mut buf).await.unwrap();
                assert!(read > 0);
                raw.extend_from_slice(&buf[..read]);
                if let Some(pos) = raw.windows(4).position(|v| v == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
            let length: usize = headers.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().trim().parse().unwrap();
            while raw.len() < header_end + length {
                let mut buf = [0; 4096];
                let read = socket.read(&mut buf).await.unwrap();
                assert!(read > 0);
                raw.extend_from_slice(&buf[..read]);
            }
            let body: Value = serde_json::from_slice(&raw[header_end..]).unwrap();
            assert!(headers.contains("?beta=true"));
            assert!(headers.contains(if n == 0 { "authorization: bearer old" } else { "authorization: bearer new" }));
            assert!(!headers.contains("x-api-key"));
            assert_eq!(body["system"][0]["text"], anthropic::subscription::SYSTEM_PREFIX);
            let (status, content_type, response) = match n {
                0 => (
                    "401 Unauthorized",
                    "application/json",
                    "{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"expired\"}}",
                ),
                1 => {
                    assert_eq!(body["max_tokens"].as_u64(), Some(limit));
                    ("200 OK", "text/event-stream", TEXT)
                }
                _ => {
                    assert!(headers.contains("/v1/messages/count_tokens"));
                    assert!(body.get("max_tokens").is_none());
                    ("200 OK", "application/json", "{\"input_tokens\":42}")
                }
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let dir = std::env::temp_dir().join(format!("otto-anthropic-test-{}", rand::random::<u64>()));
    let store = CredentialStore::open(&dir).unwrap();
    store.set("anthropic", credential("old")).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let auth = CredentialSource::store(
        store,
        "anthropic",
        Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(credential("new")) })
        }),
    );
    let model = AnthropicModel::new(AnthropicConfig {
        base_url: endpoint,
        auth,
        mode: AuthMode::Subscription,
        model: anthropic::model_info("claude-sonnet-4-6").unwrap(),
        betas: vec![],
        http: HttpClient::new().unwrap(),
        retry: RetryPolicy::default(),
        idle_timeout: Duration::from_secs(5),
    });
    let events = testing::collect_events(model.stream(request(), CallCx::default()).await.unwrap()).await;
    assert_eq!(parts(&events), vec![Part::text("Hello!")]);
    assert_eq!(model.count_tokens(&request()).await.unwrap(), Some(42));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn plan_usage_only_for_a_subscription() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let (header_end, length) = loop {
                let mut buf = [0; 4096];
                let read = socket.read(&mut buf).await.unwrap();
                assert!(read > 0);
                raw.extend_from_slice(&buf[..read]);
                if let Some(pos) = raw.windows(4).position(|v| v == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..pos]).to_lowercase();
                    break (pos + 4, headers.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().trim().parse::<usize>().unwrap());
                }
            };
            while raw.len() < header_end + length {
                let mut buf = [0; 4096];
                let read = socket.read(&mut buf).await.unwrap();
                raw.extend_from_slice(&buf[..read]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nanthropic-ratelimit-unified-5h-utilization: 0.62\r\nanthropic-ratelimit-unified-5h-reset: 1800006000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TEXT}",
                TEXT.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let config = |auth, mode| AnthropicConfig {
        base_url: endpoint.clone(),
        auth,
        mode,
        model: anthropic::model_info("claude-sonnet-4-6").unwrap(),
        betas: vec![],
        http: HttpClient::new().unwrap(),
        retry: RetryPolicy::default(),
        idle_timeout: Duration::from_secs(5),
    };
    let plans = |events: Vec<StreamEvent>| events.into_iter().filter(|e| matches!(e, StreamEvent::PlanUsage(_))).count();
    let key = AnthropicModel::new(config(CredentialSource::api_key("k"), AuthMode::ApiKey));
    let events = testing::collect_events(key.stream(request(), CallCx::default()).await.unwrap()).await;
    assert_eq!(parts(&events), vec![Part::text("Hello!")]);
    assert_eq!(plans(events), 0, "an API key never reports plan usage");
    let sub = AnthropicModel::new(config(CredentialSource::Static(credential("t")), AuthMode::Subscription));
    let events = testing::collect_events(sub.stream(request(), CallCx::default()).await.unwrap()).await;
    assert_eq!(plans(events), 1);
    server.await.unwrap();
}

#[test]
fn media_strict_tools_inline_changes_and_foreign_reasoning() {
    let mut req = request();
    req.model = "claude-opus-5-5".into();
    req.tools = vec![ToolDef {
        name: "read".into(),
        description: "Read".into(),
        input_schema: json!({"type":"object"}),
        kind: ToolKind::Strict,
        defer_loading: true,
    }];
    req.items.push(Item::new("s", Role::System, vec![Part::ToolsChanged { added: vec!["read".into()], removed: vec![] }]));
    req.items.push(Item::new(
        "a",
        Role::Assistant,
        vec![Part::Reasoning {
            text: Some("foreign".into()),
            summary: None,
            opaque: Some(Opaque { provider: "openai".into(), model: "other".into(), data: json!({"type":"reasoning"}) }),
        }],
    ));
    req.items.push(Item::new(
        "media",
        Role::User,
        vec![
            Part::Image(Media { mime: "image/png".into(), source: MediaSource::Base64 { data: "YWJj".into() }, name: None }),
            Part::Document(Media {
                mime: "application/pdf".into(),
                source: MediaSource::File { provider: "anthropic".into(), id: "file_1".into() },
                name: None,
            }),
        ],
    ));
    let body = convert::body(&req).unwrap();
    assert_eq!(body["tools"][0]["strict"], true);
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({"type":"tool_addition","tool":{"type":"tool_reference","name":"read"},"cache_control":{"type":"ephemeral"}})
    );
    assert_eq!(body["messages"][2]["content"][0]["source"]["media_type"], "image/png");
    assert_eq!(body["messages"][2]["content"][1]["source"]["file_id"], "file_1");
    assert!(!body.to_string().contains("foreign"));
    let native: anthropic::api::MessagesRequest = serde_json::from_value(body).unwrap();
    assert_eq!(native.tools[0].strict, Some(true));
}

#[tokio::test]
#[ignore = "requires OTTO_LIVE=1 and ANTHROPIC_API_KEY; incurs API charges"]
async fn live_and_optional_recording() {
    if std::env::var("OTTO_LIVE").as_deref() != Ok("1") {
        return;
    }
    let Ok(key) = std::env::var("ANTHROPIC_API_KEY") else {
        return;
    };
    let http = HttpClient::new().unwrap();
    let mut req = request();
    req.max_output = Some(64);
    let body = convert::body(&req).unwrap();
    let cx = CallCx::default();
    let response = otto_llm::http::send_with_retry(
        || {
            http.client()
                .post("https://api.anthropic.com/v1/messages")
                .header("x-api-key", &key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
        },
        &RetryPolicy::default(),
        &cx,
    )
    .await
    .unwrap();
    let stream = otto_llm::http::byte_stream_with_idle_timeout(response, Duration::from_secs(60), cx.cancel);
    futures::pin_mut!(stream);
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    if std::env::var("OTTO_RECORD").as_deref() == Ok("1") {
        std::fs::write("tests/fixtures/anthropic/live.sse", &bytes).unwrap();
    }
    let events = testing::collect_events(stream::decode(testing::chunked(&bytes, 0), req.model)).await;
    assert!(matches!(events.last(), Some(StreamEvent::Finish { .. })));
}

#[test]
fn hour_long_cache_writes_cost_twice_the_input() {
    let price = otto_llm::Pricing { input: 4.0, output: 20.0, cache_read: 0.4, cache_write: 5.0, tiers: vec![] };
    let usage = |hour| Usage { cache_write: 1_000_000, cache_write_1h: hour, ..Usage::default() };
    assert!((price.cost(&usage(0)) - 5.0).abs() < 1e-9);
    assert!((price.cost(&usage(1_000_000)) - 8.0).abs() < 1e-9);
    // Only Anthropic itself is asked for an hour.
    let mut req = request();
    req.system = vec!["s".into()];
    req.cache.long_ttl = true;
    assert_eq!(convert::body_for(&req, "anthropic").unwrap()["system"][0]["cache_control"]["ttl"], "1h");
    assert!(convert::body_for(&req, "minimax").unwrap()["system"][0]["cache_control"]["ttl"].is_null());
}
