use super::*;

fn config(base_url: &str) -> OpenAiConfig {
    OpenAiConfig { api_key: Some(Secret::new("sk-test-0123456789")), ..OpenAiConfig::new("main", base_url) }
}

fn config_error(config: OpenAiConfig) -> String {
    match OpenAiClient::new(config) {
        Err(ProviderError::Config(message)) => message,
        other => panic!("expected a configuration error, got {other:?}"),
    }
}

#[test]
fn the_url_is_the_base_plus_chat_completions() {
    let client = OpenAiClient::new(config(" https://api.example.com/v1/ ")).unwrap();
    assert_eq!(client.url, "https://api.example.com/v1/chat/completions");
    assert_eq!(client.id(), "main");
    let client = OpenAiClient::new(config("http://127.0.0.1:8080")).unwrap();
    assert_eq!(client.url, "http://127.0.0.1:8080/chat/completions");
}

#[test]
fn credentials_in_the_base_url_are_refused_without_being_echoed() {
    for url in [
        "https://alice:pw-secret@api.example.com/v1",
        "https://tok-secret@api.example.com/v1",
        "https://api.example.com/v1?key=query-secret",
        "https://api.example.com/v1#frag-secret",
    ] {
        let message = config_error(config(url));
        assert!(message.contains("must not contain"), "{url}: {message}");
        assert!(!message.contains("secret"), "{url}: {message}");
    }
}

#[test]
fn unusable_configurations_are_refused() {
    let message = config_error(config("http://user:pw-secret@host:notaport/v1"));
    assert!(message.contains("invalid base_url") && !message.contains("pw-secret"), "{message}");
    assert!(config_error(config("ftp://host/v1")).contains("http or https"));
    assert!(config_error(config("not a url")).contains("invalid base_url"));
    assert!(config_error(OpenAiConfig::new(" ", "https://h/v1")).contains("id"));
    let zero = OpenAiConfig { idle_timeout: Duration::ZERO, ..config("https://h/v1") };
    assert!(config_error(zero).contains("idle_timeout"));
    let zero = OpenAiConfig { connect_timeout: Duration::ZERO, ..config("https://h/v1") };
    assert!(config_error(zero).contains("connect_timeout"));
    let bad_key = OpenAiConfig { api_key: Some(Secret::new("sk-\nsecret-key")), ..config("https://h/v1") };
    let message = config_error(bad_key);
    assert!(message.contains("api_key") && !message.contains("secret-key"), "{message}");
}

#[test]
fn debug_output_never_shows_the_key() {
    let config = config("https://api.example.com/v1");
    assert!(!format!("{config:?}").contains("0123456789"));
    let client = OpenAiClient::new(config).unwrap();
    let shown = format!("{client:?}");
    assert!(!shown.contains("0123456789") && shown.contains("<redacted>"), "{shown}");
    assert!(client.headers.get(AUTHORIZATION).unwrap().is_sensitive());
}

#[test]
fn loopback_hosts_are_told_from_remote_ones() {
    let loopback = |u: &str| is_loopback(&reqwest::Url::parse(u).unwrap());
    assert!(
        loopback("http://localhost:1/v1") && loopback("http://LOCALHOST/v1") && loopback("http://api.localhost/v1")
    );
    assert!(loopback("http://127.0.0.1/v1") && loopback("http://127.1.2.3/v1") && loopback("http://[::1]/v1"));
    assert!(!loopback("http://192.168.1.10/v1") && !loopback("http://example.com/v1"));
    assert!(!loopback("http://localhost.example.com/v1"));
}

#[test]
fn only_a_thinking_mode_tool_choice_refusal_is_retried() {
    let status =
        |status: u16, message: &str| ProviderError::Status { status, message: message.into(), retry_after: None };
    for message in [
        "Thinking mode does not support the tool_choice parameter.",
        "tool_choice is not supported in thinking mode",
        "For reasoning models, tool_choice is not supported",
    ] {
        assert!(refuses_tool_choice(&status(400, message)), "{message}");
    }
    for error in [
        status(400, "Invalid tool_choice: unknown function"),
        status(400, "invalid request"),
        status(422, "tool_choice is not supported in thinking mode"),
        status(500, "tool_choice failed in thinking mode"),
    ] {
        assert!(!refuses_tool_choice(&error), "{error}");
    }
}
