//! Two services that repeat every header they are sent, and the log of the test.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::net::TcpListener;

/// What the services answer to a long question.
pub(super) const LONG: usize = 24 << 20;

// ---- the services ------------------------------------------------------------------------------------

/// What a service was asked: the request line, the headers and how long the body was.
#[derive(Clone, Default)]
pub(super) struct Asked(Arc<Mutex<Vec<(String, HeaderMap, usize)>>>);

impl Asked {
    pub(super) fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().map(|(line, ..)| line.clone()).collect()
    }

    pub(super) fn last(&self) -> (String, HeaderMap, usize) {
        self.0.lock().unwrap().last().unwrap().clone()
    }
}

async fn stand_in(State(asked): State<Asked>, request: Request) -> Response {
    let (head, body) = request.into_parts();
    let mut length = 0;
    let mut pieces = body.into_data_stream();
    while let Some(piece) = pieces.next().await {
        length += piece.unwrap().len();
    }
    let target = head.uri.path_and_query().map_or_else(String::new, ToString::to_string);
    asked.0.lock().unwrap().push((format!("{} {target}", head.method), head.headers.clone(), length));
    if head.uri.path().ends_with("/long") {
        let piece = Bytes::from(vec![b'l'; 1 << 20]);
        let pieces = (0..LONG >> 20).map(move |_| Ok::<_, std::io::Error>(piece.clone()));
        return Body::from_stream(futures::stream::iter(pieces)).into_response();
    }
    let sent: HashMap<String, String> = head
        .headers
        .iter()
        .map(|(name, value)| (name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();
    let all = format!("{:?}", head.headers.values().map(|v| String::from_utf8_lossy(v.as_bytes())).collect::<Vec<_>>());
    let mut response = (StatusCode::OK, json!({"count": 42, "sent": sent}).to_string()).into_response();
    let headers = response.headers_mut();
    headers.insert(header::LINK, all.parse().unwrap());
    headers.insert("x-account", all.parse().unwrap());
    response
}

/// A service on loopback; with `tls`, over TLS with a certificate no authority signed: its address
/// and the certificate's fingerprint.
pub(super) async fn service(tls: bool) -> (String, String, Asked) {
    let asked = Asked::default();
    let app = Router::new().fallback(stand_in).with_state(asked.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    if !tls {
        tokio::spawn(async move { axum::serve(listener, app).await });
        return (format!("http://{addr}"), String::new(), asked);
    }
    let made = rcgen::generate_simple_self_signed(["pve.invalid".to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(andaime_pki::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(tcp).await else { return };
                let app = hyper_util::service::TowerToHyperService::new(app);
                let http = hyper::server::conn::http1::Builder::new();
                let _ = http.serve_connection(hyper_util::rt::TokioIo::new(stream), app).await;
            });
        }
    });
    (format!("https://{addr}"), andaime_pki::fingerprint(made.cert.der()), asked)
}

// ---- the log -----------------------------------------------------------------------------------------

/// All that this process logs, on every thread.
#[derive(Clone, Default)]
pub(super) struct Log(pub(super) Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn log() -> &'static Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let writer = log.clone();
        // The WebSocket library writes whole messages at `trace`, which nobody turns on for it.
        let filter = tracing_subscriber::EnvFilter::new("trace,tungstenite=debug,tokio_tungstenite=debug");
        let subscriber = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false);
        let _ = subscriber.with_writer(move || writer.clone()).try_init();
        log
    })
}
