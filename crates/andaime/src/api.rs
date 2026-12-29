//! The controller's panel API, asked with the owner token.

use crate::cli::Cli;
use crate::load_config;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

/// The local controller's panel API, signed in with the owner token.
pub(super) struct Api {
    http: reqwest::Client,
    base: String,
    pub(super) token: String,
}

/// Where the CLI reaches the panel: its listen address, or loopback when it listens on all.
fn dial_addr(listen: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    std::net::SocketAddr::new(ip, listen.port())
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: String,
}

impl Api {
    pub(super) fn new(cli: &Cli) -> Result<Self> {
        let cfg = load_config(cli)?;
        let dir = &cfg.controller.data_dir;
        let token_file = dir.join(andaime_controller::OWNER_TOKEN_FILE);
        let token = std::fs::read_to_string(&token_file)
            .with_context(|| format!("reading {} (run this on the controller, as its user)", token_file.display()))?
            .trim()
            .to_owned();
        let addr = dial_addr(cfg.controller.panel_listen);
        let mut http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(600));
        let base = if cfg.controller.panel_tls {
            let ca_file = dir.join(andaime_controller::PKI_DIR).join("ca.pem");
            let ca = std::fs::read(&ca_file).with_context(|| format!("reading {}", ca_file.display()))?;
            http = http.tls_certs_only([reqwest::Certificate::from_pem(&ca)?]);
            format!("https://{addr}")
        } else {
            format!("http://{addr}")
        };
        Ok(Self { http: http.build()?, base, token })
    }

    pub(super) async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(reqwest::StatusCode, T)> {
        let mut req = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.with_context(|| format!("calling the controller at {}", self.base))?;
        let status = resp.status();
        let bytes = resp.bytes().await.context("reading the controller's answer")?;
        if !status.is_success() {
            let message =
                serde_json::from_slice::<ApiErrorBody>(&bytes).map_or_else(|_| "request failed".into(), |b| b.error);
            bail!("{status}: {message}");
        }
        let value = serde_json::from_slice(&bytes).context("the controller's answer")?;
        Ok((status, value))
    }
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod tests;
