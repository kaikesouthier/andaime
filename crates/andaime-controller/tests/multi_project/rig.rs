//! A controller with projects, a panel that signs in to it, and the live socket.

use andaime_controller::Controller;
use andaime_controller::config::{Config, Env, ProviderSection, RoleSection};
use andaime_store::{GlobalRole, NewUser, Store};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

pub(super) const PATIENCE: Duration = Duration::from_secs(30);

pub(super) fn config(dir: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.controller.data_dir = dir.join("data");
    cfg.controller.panel_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.worker_listen = "127.0.0.1:0".parse().unwrap();
    cfg.controller.panel_tls = false;
    cfg.controller.heartbeat_secs = 1;
    cfg.controller.offline_after_secs = 5;
    cfg.project.name = "legacy".into();
    cfg.project.description = "Legacy project".into();
    cfg.providers.insert(
        "bulk".into(),
        ProviderSection {
            base_url_env: Some("T_MULTI_BULK_URL".into()),
            model: "bulk-model".into(),
            ..ProviderSection::default()
        },
    );
    cfg.roles.worker = Some(RoleSection {
        provider: "bulk".into(),
        model: "bulk-model".into(),
        pool: Vec::new(),
        fallback: None,
        rescue: None,
        choices: Vec::new(),
        allow_budgeted: false,
    });
    cfg.validated().unwrap()
}

pub(super) fn write_project(dir: &Path, id: &str, body: &str) {
    let path = dir.join("data").join("projects").join(id);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("project.toml"), body).unwrap();
}

pub(super) fn valid_project(id: &str, goal: &str) -> String {
    format!(
        "[project]\nname = \"{id}\"\ndescription = \"Project {id}\"\ngoal = \"{goal}\"\n\
         [[clusters]]\nid = \"build\"\nmaster = \"build\"\nnetwork_profile = \"direct\"\n\
         role = \"builder\"\nagents = 0\n"
    )
}

pub(super) async fn start_controller(cfg: Config) -> (Controller, CancellationToken) {
    let shutdown = CancellationToken::new();
    let ctl = andaime_controller::start(cfg, Env::default(), shutdown.clone()).await.unwrap();
    (ctl, shutdown)
}

pub(super) struct Panel {
    pub(super) http: reqwest::Client,
    pub(super) base: String,
    pub(super) token: String,
}

impl Panel {
    pub(super) fn new(ctl: &Controller) -> Self {
        Self {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://127.0.0.1:{}", ctl.panel_addr.port()),
            token: ctl.owner_token.clone(),
        }
    }

    pub(super) async fn req(
        &self,
        method: reqwest::Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(cookie) = cookie {
            r = r.header("cookie", cookie).header("x-andaime-request", "1");
        } else {
            r = r.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            r = r.json(&body);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let value = resp.json().await.unwrap_or(Value::Null);
        (status, value)
    }

    pub(super) async fn get(&self, path: &str) -> (u16, Value) {
        self.req(reqwest::Method::GET, path, None, None).await
    }

    pub(super) async fn get_cookie(&self, path: &str, cookie: &str) -> (u16, Value) {
        self.req(reqwest::Method::GET, path, Some(cookie), None).await
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::POST, path, None, Some(body)).await
    }

    pub(super) async fn post_cookie(&self, path: &str, cookie: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::POST, path, Some(cookie), Some(body)).await
    }

    pub(super) async fn patch(&self, path: &str, body: Value) -> (u16, Value) {
        self.req(reqwest::Method::PATCH, path, None, Some(body)).await
    }
}

pub(super) async fn make_user(store: &Store, id: &str, username: &str, role: GlobalRole) -> String {
    store
        .create_user(NewUser { id, username, display_name: username, email: None, global_role: role, metadata: "{}" })
        .await
        .unwrap();
    let cookie = format!("{username}-cookie");
    store.create_session_for_user(id, &cookie, Duration::from_secs(600), "password", "password").await.unwrap();
    format!("andaime_session={cookie}")
}

/// A raw WebSocket client for the plain-HTTP test panel.
pub(super) struct Live {
    s: TcpStream,
}

impl Live {
    pub(super) async fn connect(port: u16, bearer: Option<&str>, cookie: Option<&str>) -> Self {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let auth = match (bearer, cookie) {
            (Some(token), _) => format!("Authorization: Bearer {token}\r\n"),
            (None, Some(cookie)) => {
                format!("Cookie: andaime_session={cookie}\r\nOrigin: http://127.0.0.1:{port}\r\n")
            }
            (None, None) => String::new(),
        };
        let req = format!(
            "GET /api/live HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth}\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        Self { s }
    }

    pub(super) async fn send(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [7u8, 1, 9, 3];
        let mut frame = vec![0x81];
        match u8::try_from(payload.len()) {
            Ok(n) if n < 126 => frame.push(0x80 | n),
            _ => {
                frame.push(0x80 | 126);
                frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
        self.s.write_all(&frame).await.unwrap();
    }

    pub(super) async fn recv(&mut self) -> Value {
        loop {
            let op = self.s.read_u8().await.unwrap() & 0x0f;
            let len = match self.s.read_u8().await.unwrap() & 0x7f {
                126 => u64::from(self.s.read_u16().await.unwrap()),
                127 => self.s.read_u64().await.unwrap(),
                n => u64::from(n),
            };
            let mut payload = vec![0u8; usize::try_from(len).unwrap()];
            self.s.read_exact(&mut payload).await.unwrap();
            if op == 1 {
                return serde_json::from_slice(&payload).unwrap();
            }
        }
    }

    pub(super) async fn until(&mut self, ok: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                let msg = self.recv().await;
                if ok(&msg) {
                    return msg;
                }
            }
        };
        tokio::time::timeout(PATIENCE, wait).await.unwrap()
    }
}
