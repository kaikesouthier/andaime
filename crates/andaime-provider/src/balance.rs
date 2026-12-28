//! A paid provider's account balance: `GET <balance_url>` with the provider's key, answered in
//! JSON. DeepSeek's `/user/balance` is the model:
//!
//! ```json
//! {"is_available": true,
//!  "balance_infos": [{"currency": "USD", "total_balance": "9.87", "granted_balance": "0.00",
//!                     "topped_up_balance": "9.87"}]}
//! ```
//!
//! Only the US dollar entry counts. Amounts may be strings or numbers.

use crate::redact::{Secret, redact_url};
use crate::{ProviderError, error::MAX_MESSAGE_CHARS};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

/// Most bytes of a balance answer read.
const MAX_BODY: usize = 64 << 10;

/// Asks one provider for its balance.
pub struct BalanceClient {
    id: String,
    url: String,
    http: reqwest::Client,
    api_key: Option<Secret>,
    authorization: Option<HeaderValue>,
}

impl fmt::Debug for BalanceClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BalanceClient")
            .field("id", &self.id)
            .field("url", &redact_url(&self.url))
            .field("api_key", &self.api_key)
            .finish_non_exhaustive()
    }
}

impl BalanceClient {
    /// A client for `url`, sending `api_key` as a bearer token. Redirects are not followed, the
    /// connect takes at most 10 s and the whole request 30 s.
    ///
    /// # Errors
    /// The URL is not http(s), carries credentials, or the key cannot be a header.
    pub fn new(id: impl Into<String>, url: impl Into<String>, api_key: Option<Secret>) -> Result<Self, ProviderError> {
        let id = id.into();
        let url = url.into();
        let parsed = reqwest::Url::parse(url.trim()).map_err(|e| {
            ProviderError::Config(format!("provider {id}: invalid balance URL {}: {e}", redact_url(&url)))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ProviderError::Config(format!("provider {id}: the balance URL must be http or https")));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ProviderError::Config(format!(
                "provider {id}: the balance URL must not contain a user name or a password"
            )));
        }
        let authorization = match &api_key {
            Some(key) => {
                let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose().trim())).map_err(|_| {
                    ProviderError::Config(format!("provider {id}: api_key contains characters a header cannot carry"))
                })?;
                value.set_sensitive(true);
                Some(value)
            }
            None => None,
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("andaime/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| {
                ProviderError::Config(format!("provider {id}: cannot build the HTTP client: {}", describe(&e)))
            })?;
        Ok(Self { id, url: parsed.to_string(), http, api_key, authorization })
    }

    /// The provider's id, for logs.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The balance in US dollars, or `None` if the answer has no US dollar entry.
    ///
    /// # Errors
    /// The request failed, the server answered with an error status, or the answer is not the
    /// expected JSON. The message never carries the key.
    pub async fn usd(&self) -> Result<Option<f64>, ProviderError> {
        let secret = self.api_key.as_ref().map(Secret::expose);
        let mut request = self.http.get(&self.url).header(ACCEPT, "application/json");
        if let Some(auth) = &self.authorization {
            request = request.header(AUTHORIZATION, auth.clone());
        }
        let mut response = request.send().await.map_err(|e| ProviderError::Transport(describe(&e)))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| ProviderError::Transport(describe(&e)))? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BODY {
                return Err(ProviderError::Decode("the balance answer is too large".into()));
            }
        }
        if !(200..300).contains(&status) {
            return Err(ProviderError::from_response(status, &body, None).scrubbed(secret));
        }
        parse_usd_balance(&body).map_err(|e| e.scrubbed(secret))
    }
}

/// The US dollar `total_balance` of a balance answer, or `None` if it has no US dollar entry.
///
/// # Errors
/// The body is not JSON with a `balance_infos` list, or the amount is not a number.
pub fn parse_usd_balance(body: &[u8]) -> Result<Option<f64>, ProviderError> {
    let json: Value = serde_json::from_slice(body)
        .map_err(|e| ProviderError::Decode(format!("the balance answer is not JSON: {e}")))?;
    let infos = json
        .get("balance_infos")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::Decode("the balance answer has no balance_infos list".into()))?;
    let Some(usd) = infos
        .iter()
        .find(|info| info.get("currency").and_then(Value::as_str).is_some_and(|c| c.eq_ignore_ascii_case("usd")))
    else {
        return Ok(None);
    };
    let amount = match usd.get("total_balance") {
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    };
    match amount {
        Some(a) if a.is_finite() => Ok(Some(a)),
        _ => {
            let shown: String = usd.to_string().chars().take(MAX_MESSAGE_CHARS).collect();
            Err(ProviderError::Decode(format!("the USD total_balance is not a number: {shown}")))
        }
    }
}

/// A reqwest error with its causes, without the URL.
fn describe(e: &reqwest::Error) -> String {
    let mut message = e.to_string();
    if let Some(url) = e.url() {
        message = message.replace(url.as_str(), &redact_url(url.as_str()));
    }
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;

    #[test]
    fn the_usd_entry_is_read_from_strings_and_numbers() {
        let body = br#"{"is_available": true, "balance_infos": [
            {"currency": "CNY", "total_balance": "110.00"},
            {"currency": "USD", "total_balance": "9.87", "granted_balance": "0.00"}]}"#;
        assert_eq!(parse_usd_balance(body).unwrap(), Some(9.87));
        let number = br#"{"balance_infos": [{"currency": "usd", "total_balance": 3}]}"#;
        assert_eq!(parse_usd_balance(number).unwrap(), Some(3.0));
        let no_usd = br#"{"balance_infos": [{"currency": "CNY", "total_balance": "1"}]}"#;
        assert_eq!(parse_usd_balance(no_usd).unwrap(), None);
    }

    #[test]
    fn malformed_answers_are_decode_errors() {
        for body in [&b"not json"[..], br#"{"balance": 3}"#, br#"{"balance_infos": [{"currency": "USD"}]}"#] {
            assert!(matches!(parse_usd_balance(body), Err(ProviderError::Decode(_))), "{body:?}");
        }
        let nan = br#"{"balance_infos": [{"currency": "USD", "total_balance": "NaN"}]}"#;
        assert!(parse_usd_balance(nan).is_err());
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn the_balance_is_fetched_with_the_key() {
        let router = Router::new().route(
            "/user/balance",
            get(|headers: HeaderMap| async move {
                if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer sk-test-key-1234") {
                    return (StatusCode::UNAUTHORIZED, "{}".to_owned());
                }
                (StatusCode::OK, r#"{"balance_infos":[{"currency":"USD","total_balance":"4.20"}]}"#.to_owned())
            }),
        );
        let base = serve(router).await;
        let client =
            BalanceClient::new("deepseek", format!("{base}/user/balance"), Some(Secret::new("sk-test-key-1234")))
                .unwrap();
        assert_eq!(client.usd().await.unwrap(), Some(4.2));
        assert!(!format!("{client:?}").contains("sk-test"));
    }

    #[tokio::test]
    async fn an_error_status_is_an_error_without_the_key() {
        let router = Router::new().route(
            "/user/balance",
            get(|| async { (StatusCode::UNAUTHORIZED, r#"{"error":{"message":"bad key sk-test-key-1234"}}"#) }),
        );
        let base = serve(router).await;
        let client =
            BalanceClient::new("deepseek", format!("{base}/user/balance"), Some(Secret::new("sk-test-key-1234")))
                .unwrap();
        let e = client.usd().await.unwrap_err();
        assert_eq!(e.status(), Some(401));
        assert!(!e.to_string().contains("sk-test-key-1234"), "{e}");
    }

    #[test]
    fn bad_urls_are_refused() {
        assert!(BalanceClient::new("p", "ftp://x/balance", None).is_err());
        assert!(BalanceClient::new("p", "https://user:pw@x/balance", None).is_err());
        assert!(BalanceClient::new("p", "not a url", None).is_err());
    }
}
