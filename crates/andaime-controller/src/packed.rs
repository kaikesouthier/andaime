//! What goes to the panel goes packed when its browser can unpack it. The controller often stands
//! far from its owner: at a quarter of a second for each way there and back, a page of code or an
//! Overview sent as it is takes a second more than the same in a fifth of its size.
//!
//! The files of the panel are packed when the controller is built (see `build.rs`), the answers of
//! the API and the messages of the live socket here.

use std::io::Write as _;

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use serde_json::{Map, Value, json};

/// Less than this fits into the first packet as it is.
const WORTH: usize = 1200;

/// Whether the one who asks takes gzip.
pub(crate) fn accepted(request: &HeaderMap) -> bool {
    let named = request.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok());
    named.flat_map(|v| v.split(',')).any(|one| {
        let mut parts = one.split(';').map(str::trim);
        let refused = |p: &str| p.strip_prefix("q=").is_some_and(|q| q.parse::<f32>().is_ok_and(|q| q <= 0.0));
        parts.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip")) && !parts.any(refused)
    })
}

/// `text` packed, away from the threads that serve everybody. `None`: it has to go as it is.
async fn gzip(text: Bytes) -> Option<Vec<u8>> {
    let pack = move || {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&text).and_then(|()| gz.finish())
    };
    match tokio::task::spawn_blocking(pack).await {
        Ok(Ok(packed)) => Some(packed),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "could not pack what goes to the panel");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not pack what goes to the panel");
            None
        }
    }
}

/// An answer of the API, packed when it is JSON and long enough. Only for one who takes it, see
/// [`accepted`].
pub(crate) async fn answer(resp: Response) -> Response {
    let json = resp.headers().get(header::CONTENT_TYPE).is_some_and(|t| t.as_bytes().starts_with(b"application/json"));
    let long = resp.body().size_hint().exact().is_some_and(|n| n >= WORTH as u64);
    if !json || !long || resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(whole) = axum::body::to_bytes(body, usize::MAX).await else {
        // Its length was known, so it lay in memory whole: this does not happen.
        return Response::from_parts(parts, Body::empty());
    };
    let Some(packed) = gzip(whole.clone()).await else { return Response::from_parts(parts, Body::from(whole)) };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts.headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    Response::from_parts(parts, Body::from(packed))
}

/// A panel's live socket.
pub(crate) struct LiveSocket {
    socket: WebSocket,
    /// The panel said that it reads packed messages, and an Overview of which only the changes
    /// came. An older one gets every message whole and as text.
    small: bool,
    overview: SentOverview,
}

impl LiveSocket {
    pub(crate) fn new(socket: WebSocket, small: bool) -> Self {
        Self { socket, small, overview: SentOverview::default() }
    }

    /// Whether it went out. A long message goes as a binary one: the same text, packed.
    pub(crate) async fn text(&mut self, text: String) -> bool {
        let text = Bytes::from(text);
        if self.small
            && text.len() >= WORTH
            && let Some(packed) = gzip(text.clone()).await
        {
            return self.socket.send(Message::Binary(packed.into())).await.is_ok();
        }
        let Ok(text) = axum::extract::ws::Utf8Bytes::try_from(text) else { return true };
        self.socket.send(Message::Text(text)).await.is_ok()
    }

    /// Sends a project's Overview: what changed since the last one, when that is enough.
    pub(crate) async fn overview(&mut self, project: &str, data: &crate::overview::Overview) -> bool {
        match serde_json::to_value(data) {
            Ok(Value::Object(now)) => {
                let text = self.overview.message(project, now, self.small);
                self.text(text).await
            }
            Ok(_) => true,
            Err(e) => {
                tracing::error!(error = %e, "could not encode a live message");
                true
            }
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<Result<Message, axum::Error>> {
        self.socket.recv().await
    }

    pub(crate) async fn close(&mut self, why: Option<CloseFrame>) {
        if let Err(e) = self.socket.send(Message::Close(why)).await {
            tracing::debug!(error = %e, "closing a live socket");
        }
    }
}

/// The Overview as a socket last got it. It goes out every two seconds, and from one time to the
/// next most of it, the goals above all, is the same.
#[derive(Default)]
struct SentOverview(Option<(String, Map<String, Value>)>);

impl SentOverview {
    /// The message that brings the panel to `now`: the parts that changed, or all of it when the
    /// panel has another project's, or when a part is no longer there.
    fn message(&mut self, project: &str, now: Map<String, Value>, changes: bool) -> String {
        let last =
            self.0.take().filter(|(p, last)| changes && p == project && last.keys().all(|k| now.contains_key(k)));
        let text = if let Some((_, last)) = last {
            let changed = |(k, v): &(&String, &Value)| last.get(*k) != Some(*v);
            let data: Map<String, Value> = now.iter().filter(changed).map(|(k, v)| (k.clone(), v.clone())).collect();
            json!({"type": "overview_changes", "project": project, "data": data}).to_string()
        } else {
            json!({"type": "overview", "project": project, "data": &now}).to_string()
        };
        if changes {
            self.0 = Some((project.to_owned(), now));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use axum::Json;
    use axum::response::IntoResponse as _;

    use super::*;

    #[test]
    fn only_who_takes_gzip_gets_it() {
        let asks = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(v).unwrap());
            accepted(&h)
        };
        assert!(asks("gzip, deflate, br, zstd"));
        assert!(asks("br;q=1.0, GZIP;q=0.5"));
        assert!(!asks("br, deflate"));
        assert!(!asks("gzip;q=0, br"));
        assert!(!accepted(&HeaderMap::new()));
    }

    #[tokio::test]
    async fn a_long_answer_is_packed_and_a_short_one_or_a_picture_is_not() {
        let long = json!({"goals": vec!["the same words again"; 400]});
        let resp = answer(Json(long.clone()).into_response()).await;
        assert_eq!(resp.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(resp.headers()[header::VARY], "accept-encoding");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(bytes.len() < 400, "{}", bytes.len());
        let mut text = String::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut text).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), long);

        let short = answer(Json(json!({"ok": true})).into_response()).await;
        assert!(!short.headers().contains_key(header::CONTENT_ENCODING));
        let picture = answer(([(header::CONTENT_TYPE, "image/png")], vec![7_u8; 5000]).into_response()).await;
        assert!(!picture.headers().contains_key(header::CONTENT_ENCODING));
    }

    #[test]
    fn after_the_first_overview_only_what_changed_goes_out() {
        let map = |v: Value| v.as_object().unwrap().clone();
        let mut sent = SentOverview::default();
        let mut next =
            |project: &str, v: Value| -> Value { serde_json::from_str(&sent.message(project, map(v), true)).unwrap() };
        let first = next("one", json!({"goals": [1, 2], "agents": 3, "chart": [5]}));
        assert_eq!(
            first,
            json!({"type": "overview", "project": "one", "data": {"goals": [1, 2], "agents": 3, "chart": [5]}})
        );
        let changed = next("one", json!({"goals": [1, 2], "agents": 4, "chart": [6], "news": "x"}));
        assert_eq!(
            changed,
            json!({"type": "overview_changes", "project": "one", "data": {"agents": 4, "chart": [6], "news": "x"}})
        );
        // A part that is gone cannot be said with what changed, and another project has other parts.
        assert_eq!(next("one", json!({"goals": [1, 2], "agents": 4, "chart": [6]}))["type"], "overview");
        assert_eq!(next("two", json!({"goals": [1, 2], "agents": 4, "chart": [6]}))["type"], "overview");
        assert_eq!(next("two", json!({"goals": [1, 2], "agents": 4, "chart": [6]}))["data"], json!({}));
    }

    #[test]
    fn a_panel_that_did_not_ask_for_it_gets_every_overview_whole() {
        let mut sent = SentOverview::default();
        for _ in 0..2 {
            let text = sent.message("one", json!({"agents": 3}).as_object().unwrap().clone(), false);
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["type"], "overview");
        }
    }
}
