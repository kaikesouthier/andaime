//! Reasoning pass-back reaches the wire through both single-provider and key-pool clients.

use super::*;
use andaime_core::{ChatMessage, ToolChoice, ToolSpec};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde_json::Value;
use std::collections::HashMap;

type Seen = Arc<Mutex<Vec<Value>>>;

async fn chat(State(seen): State<Seen>, body: Bytes) -> impl IntoResponse {
    if let Ok(request) = serde_json::from_slice::<Value>(&body) {
        seen.lock().unwrap().push(request);
    }
    let stream = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/event-stream")], stream)
}

async fn server() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let app = Router::new().fallback(chat).with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

/// Sends one request with an assistant turn that has reasoning, and returns the assistant
/// message the server received.
async fn assistant_sent(config: &str, seen: &Seen) -> Value {
    let cfg = Config::parse(config).unwrap();
    let env = Env::new(HashMap::from([("REASONING_TEST_KEY".to_owned(), "sk-test".to_owned())]));
    let hub = ModelHub::in_memory(&cfg, &env).unwrap();
    let models = hub.join(&cfg.roles, Share::new("p", 1.0), &Tie::default()).unwrap();
    let route = models.routes(ModelRole::Worker).expect("the worker route exists").main;
    let req = ChatRequest {
        model: "m".into(),
        system: String::new(),
        messages: vec![
            ChatMessage::user_text("hi"),
            ChatMessage::Assistant {
                reasoning: Some("a thought".into()),
                text: Some("an answer".into()),
                tool_calls: Vec::new(),
            },
        ],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }],
        max_tokens: None,
        temperature: None,
        tool_choice: ToolChoice::Auto,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = route.provider.stream(req, CancellationToken::new()).await.unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    })
    .await
    .expect("the request finished");
    let seen = seen.lock().unwrap();
    let body = seen.last().expect("a request reached the server");
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .cloned()
        .expect("the assistant message was sent")
}

#[tokio::test]
async fn reasoning_goes_back_only_when_the_provider_asks_for_it() {
    let (base, seen) = server().await;
    let config = |extra: &str, keys: &str| {
        format!(
            "[providers.p]\nbase_url = \"{base}/v1\"\napi_key_env = \"REASONING_TEST_KEY\"\nmodel = \"m\"\n\
             {extra}\n{keys}\n[roles]\nworker = {{ provider = \"p\", model = \"m\" }}"
        )
    };
    let single_off = config("", "");
    let single_on = config("send_reasoning = true", "");
    let pool_off = config("", "[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"REASONING_TEST_KEY\"");
    let pool_on =
        config("send_reasoning = true", "[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"REASONING_TEST_KEY\"");

    let message = assistant_sent(&single_off, &seen).await;
    assert!(message.get("reasoning_content").is_none(), "{message}");
    let message = assistant_sent(&single_on, &seen).await;
    assert_eq!(message["reasoning_content"], "a thought");
    let message = assistant_sent(&pool_off, &seen).await;
    assert!(message.get("reasoning_content").is_none(), "{message}");
    let message = assistant_sent(&pool_on, &seen).await;
    assert_eq!(message["reasoning_content"], "a thought");
}

#[test]
fn single_providers_and_homogeneous_key_pools_report_their_reasoning_setting() {
    let env = Env::new(HashMap::from([
        ("REASONING_TEST_KEY".to_owned(), "sk-test".to_owned()),
        ("REASONING_TEST_KEY_2".to_owned(), "sk-test-2".to_owned()),
    ]));
    let single = |base: &str, extra: &str| {
        format!(
            "[providers.p]\nbase_url = \"{base}/v1\"\nmodel = \"m\"\napi_key_env = \"REASONING_TEST_KEY\"\n{extra}\n\
             [roles]\nworker = {{ provider = \"p\", model = \"m\" }}"
        )
    };
    let pool = |base: &str, extra: &str| {
        let keys = "[[providers.p.keys]]\nid = \"k1\"\n\
                    [[providers.p.keys]]\nid = \"k2\"\napi_key_env = \"REASONING_TEST_KEY_2\"";
        format!(
            "[providers.p]\nbase_url = \"{base}/v1\"\nmodel = \"m\"\napi_key_env = \"REASONING_TEST_KEY\"\n{extra}\n\
             {keys}\n[roles]\nworker = {{ provider = \"p\", model = \"m\" }}"
        )
    };
    let reasoning = |config: &str| {
        let cfg = Config::parse(config).unwrap();
        let hub = ModelHub::in_memory(&cfg, &env).unwrap();
        let models = hub.join(&cfg.roles, Share::new("p", 1.0), &Tie::default()).unwrap();
        models.routes(ModelRole::Worker).unwrap().main.provider.sends_reasoning()
    };
    assert!(!reasoning(&single("https://api.example.com", "")));
    assert!(reasoning(&single("https://api.example.com", "send_reasoning = true")));
    assert!(reasoning(&single("https://api.deepseek.com", "")));
    assert!(!reasoning(&pool("https://api.example.com", "")));
    assert!(reasoning(&pool("https://api.example.com", "send_reasoning = true")));
    assert!(reasoning(&pool("https://api.deepseek.com", "")));
}

#[test]
fn a_mixed_key_pool_is_refused_when_an_endpoint_comes_from_the_environment() {
    let pool = |base: &str, second: &str| {
        format!(
            "[providers.p]\nbase_url = \"{base}/v1\"\nmodel = \"m\"\napi_key_env = \"REASONING_TEST_KEY\"\n\
             [[providers.p.keys]]\nid = \"k1\"\n\
             [[providers.p.keys]]\nid = \"k2\"\n{second}\n\
             [roles]\nworker = {{ provider = \"p\", model = \"m\" }}"
        )
    };
    let env = |name: &str, url: &str| {
        Env::new(HashMap::from([
            ("REASONING_TEST_KEY".to_owned(), "sk-test".to_owned()),
            (name.to_owned(), url.to_owned()),
        ]))
    };
    // One key inherits a non-DeepSeek endpoint; the other's environment endpoint is DeepSeek's.
    let cfg = Config::parse(&pool("https://api.example.com", "base_url_env = \"REASONING_TEST_DS_URL\"")).unwrap();
    let error = ModelHub::in_memory(&cfg, &env("REASONING_TEST_DS_URL", "https://api.deepseek.com/v1")).unwrap_err();
    let text = error.to_string();
    assert!(text.contains("provider p") && text.contains("k1") && text.contains("k2"), "{text}");
    assert!(text.contains("send_reasoning"), "{text}");
    assert!(matches!(&error, ModelsError::MixedReasoning { provider, .. } if provider == "p"), "{error}");
    // The other way: a DeepSeek provider and a key whose environment endpoint is elsewhere.
    let cfg = Config::parse(&pool("https://api.deepseek.com", "base_url_env = \"REASONING_TEST_OTHER_URL\"")).unwrap();
    let error = ModelHub::in_memory(&cfg, &env("REASONING_TEST_OTHER_URL", "https://api.example.com/v1")).unwrap_err();
    assert!(error.to_string().contains("send_reasoning"), "{error}");
    // An environment endpoint that agrees builds and reports that common value.
    let cfg = Config::parse(&pool("https://api.example.com", "base_url_env = \"REASONING_TEST_OTHER_URL\"")).unwrap();
    let hub = ModelHub::in_memory(&cfg, &env("REASONING_TEST_OTHER_URL", "https://other.example/v1")).unwrap();
    let models = hub.join(&cfg.roles, Share::new("p", 1.0), &Tie::default()).unwrap();
    assert!(!models.routes(ModelRole::Worker).unwrap().main.provider.sends_reasoning());
}
