//! OpenCode: each model on its own API, with the session, cache and reasoning data that API needs.
use futures::StreamExt;
use otto_llm::{
    CallCx, CallKind, Caps, Item, Model, ModelInfo, Opaque, Part, Request, ResultPart, Role, StreamEvent,
    auth::CredentialSource,
    catalog::Catalog,
    compat::opencode::{Config, GO, ID, OpenCodeModel, Wire},
    http::{HttpClient, RetryPolicy},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves one request with `sse`; its head (lowercase) and JSON body.
async fn serve(sse: &'static str) -> (String, tokio::task::JoinHandle<(String, Value)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/inference/go/openai/v1", listener.local_addr().unwrap());
    let seen = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        let (head, body) = loop {
            let mut buf = [0; 8192];
            let read = socket.read(&mut buf).await.unwrap();
            raw.extend_from_slice(&buf[..read]);
            let text = String::from_utf8_lossy(&raw);
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let head = head.to_lowercase();
                let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")?.parse().ok()).unwrap_or(0);
                if rest.len() >= length {
                    break (head, serde_json::from_str(rest).unwrap());
                }
            }
            assert!(read > 0, "request ended early");
        };
        let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}", sse.len());
        socket.write_all(reply.as_bytes()).await.unwrap();
        (head, body)
    });
    (url, seen)
}

/// A tool-call turn whose reasoning `data` came from `model`, then its result.
fn history(model: &str, data: Value) -> Vec<Item> {
    let own = Some(Opaque { provider: ID.into(), model: model.into(), data });
    let call = Part::ToolCall { call_id: "c1".into(), name: "read".into(), input: json!({}), kind: CallKind::Function, opaque: None };
    vec![
        Item::user_text("u", "hi"),
        Item::new("a", Role::Assistant, vec![Part::Reasoning { summary: None, text: Some("hm".into()), opaque: own }, call]),
        Item::new(
            "t",
            Role::Tool,
            vec![Part::ToolResult { call_id: "c1".into(), content: vec![ResultPart::Text { text: "ok".into() }], is_error: false }],
        ),
    ]
}

async fn call(id: &str, wire: Wire, items: Vec<Item>, sse: &'static str) -> (String, Value, Vec<StreamEvent>) {
    let (base_url, seen) = serve(sse).await;
    let caps = Caps { reasoning: true, max_output: 1000, ..Caps::default() };
    let model = OpenCodeModel::new(Config {
        info: ModelInfo { id: id.into(), provider: ID.into(), name: id.into(), caps, pricing: None, list_pricing: None },
        route: GO,
        wire,
        base_url,
        auth: CredentialSource::api_key("oc_sk_test"),
        http: HttpClient::new().unwrap(),
        retry: RetryPolicy { max_attempts: 1, ..RetryPolicy::default() },
        idle_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let request = Request { model: id.into(), system: vec!["sys".into()], items, ..Request::default() };
    let stream = model.stream(request, CallCx { session: Some("ses_abc".into()), ..CallCx::default() }).await.unwrap();
    let events = stream.filter_map(|e| async { e.ok() }).collect().await;
    let (head, body) = seen.await.unwrap();
    for header in ["authorization: bearer oc_sk_test", "x-opencode-session: ses_abc", "user-agent: silo/"] {
        assert!(head.contains(header), "{header} in {head}");
    }
    assert!(!head.contains("x-api-key") && !head.contains("x-goog-api-key"), "{head}");
    (head, body, events)
}

const CHAT: &str = "data: {\"model\":\"moonshotai/kimi-k3\",\"choices\":[{\"delta\":{\"reasoning_content\":\"why\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[tokio::test]
async fn chat_replays_its_own_reasoning_only() {
    let (head, body, events) = call("kimi-k3", Wire::Chat, history("kimi-k3", json!({"reasoning_content":"hm"})), CHAT).await;
    assert!(head.starts_with("post /inference/go/openai/v1/chat/completions "), "{head}");
    assert_eq!(body["messages"][2]["reasoning_content"], "hm");
    // Marked with the id people pick, whatever the gateway calls the model, so the next request matches it.
    let opaque = events.iter().find_map(|e| match e {
        StreamEvent::PartDone { part: Part::Reasoning { opaque, .. } } => opaque.clone(),
        _ => None,
    });
    let opaque = opaque.expect("reasoning");
    assert_eq!((opaque.provider.as_str(), opaque.model.as_str()), (ID, "kimi-k3"));

    let foreign = json!({"type":"thinking","thinking":"hm","signature":"sig"});
    let (_, body, _) = call("kimi-k3", Wire::Chat, history("claude-haiku-5-5", foreign), CHAT).await;
    assert_eq!(body["messages"][2]["reasoning_content"], "", "present, but not another model's");
    assert!(!body.to_string().contains("sig\""));
}

#[tokio::test]
async fn messages_get_cache_breakpoints_and_signed_thinking() {
    let thinking = json!({"type":"thinking","thinking":"hm","signature":"sig"});
    let (head, body, _) = call("claude-haiku-5-5", Wire::Messages, history("claude-haiku-5-5", thinking.clone()), "").await;
    assert!(head.starts_with("post /inference/go/anthropic/v1/messages "), "{head}");
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["messages"][1]["content"][0], thinking);
    let (_, body, _) = call("qwen4-max", Wire::Messages, history("claude-haiku-5-5", thinking), "").await;
    assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
}

#[tokio::test]
async fn responses_get_a_cache_key_and_encrypted_reasoning() {
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"enc"});
    let (head, body, _) = call("gpt-6-luna", Wire::Responses, history("gpt-6-luna", reasoning.clone()), "").await;
    assert!(head.starts_with("post /inference/go/openai/v1/responses "), "{head}");
    assert_eq!((&body["prompt_cache_key"], &body["store"]), (&json!("ses_abc"), &json!(false)));
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert!(body["input"].as_array().unwrap().contains(&reasoning));
    let (_, body, _) = call("grok-4.7", Wire::Responses, history("gpt-6-luna", reasoning), "").await;
    assert!(!body.to_string().contains("\"enc\""));
}

#[tokio::test]
async fn gemini_replays_its_thought_steps() {
    let thought = json!({"type":"thought","signature":"sig"});
    let (head, body, _) = call("gemini-4-argon", Wire::Interactions, history("gemini-4-argon", thought.clone()), "").await;
    assert!(head.starts_with("post /inference/go/google/v1beta/interactions "), "{head}");
    assert!(body["input"].as_array().unwrap().contains(&thought), "{body}");
}

#[test]
fn every_listed_model_has_its_api() {
    let catalog = Catalog::global();
    for route in [ID, GO] {
        for entry in catalog.models(route, None) {
            assert!(entry.raw["wire"].is_string(), "{route}/{}", entry.info.id);
        }
    }
    let wire = |route: &str, id: &str| Wire::of(catalog.entry(route, id, None).unwrap().raw["wire"].as_str(), id);
    assert_eq!((wire(GO, "qwen3.8-max"), wire(ID, "qwen3.8-max")), (Wire::Messages, Wire::Chat), "the routes differ");
    assert_eq!((wire(GO, "kimi-k3"), wire(ID, "gpt-6.1-sol"), wire(ID, "claude-opus-5-6")), (Wire::Chat, Wire::Responses, Wire::Messages));
    assert_eq!(Wire::of(None, "gemini-5"), Wire::Interactions);
}
