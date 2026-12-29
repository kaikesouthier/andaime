//! The way to one service: its connections, its turns and its rate.

use crate::services::Times;
use crate::services::settings::Service;
use andaime_pki::PinnedCertVerifier;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// The window of `per_minute`.
const MINUTE: Duration = Duration::from_secs(60);

/// The way to one service: its connections and its rate.
pub(in crate::services) struct Client {
    pub(super) http: reqwest::Client,
    /// When the requests of the last minute were passed on; only kept with a `per_minute`.
    recent: Mutex<VecDeque<Instant>>,
    /// The turns of those on their way, with an `at_once`.
    pub(super) turns: Option<Arc<Semaphore>>,
}

impl Client {
    pub(in crate::services) fn new(service: &Service, times: &Times) -> Result<Self, String> {
        let mut http = reqwest::Client::builder()
            // The key goes to the service itself: past no proxy of the environment, and to no
            // address a redirect names. The caller gets the redirect and asks again, if it may.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // It would ask for packed answers and unpack them, whatever the caller asked for.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            // Many servers, Proxmox too, close a connection that is idle for 5 s; a request sent just
            // then would be lost.
            .pool_idle_timeout(Duration::from_secs(4))
            .connect_timeout(times.connect)
            .http1_only();
        if let Some(sha256) = &service.cert_sha256 {
            let tls = PinnedCertVerifier::new(sha256).client_config().map_err(|e| e.to_string())?;
            http = http.tls_backend_preconfigured(tls);
        }
        let turns = service.at_once.map(|n| Arc::new(Semaphore::new(usize::try_from(n).unwrap_or(usize::MAX))));
        Ok(Self { http: http.build().map_err(|e| why(&e))?, recent: Mutex::default(), turns })
    }

    /// Takes one of the `per_minute` requests, or says in how many seconds there is one again.
    pub(super) fn take(&self, per_minute: Option<u32>) -> Result<(), u64> {
        let Some(max) = per_minute else { return Ok(()) };
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        while recent.front().is_some_and(|at| now.duration_since(*at) >= MINUTE) {
            recent.pop_front();
        }
        if recent.len() < usize::try_from(max).unwrap_or(usize::MAX) {
            recent.push_back(now);
            return Ok(());
        }
        let free = recent.front().map_or(MINUTE, |at| MINUTE.saturating_sub(now.duration_since(*at)));
        Err(free.as_secs() + 1)
    }
}

/// An error with its causes: "error sending request" alone says nothing. Without the address.
pub(super) fn why(error: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut next: Option<&dyn std::error::Error> = std::error::Error::source(error);
    while let Some(e) = next {
        let text = e.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        next = e.source();
    }
    if parts.is_empty() { "the request failed".to_owned() } else { parts.join(": ") }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_rate_is_that_of_the_last_minute() {
        let client = Client { http: reqwest::Client::new(), recent: Mutex::default(), turns: None };
        assert!((0..1000).all(|_| client.take(None).is_ok()));
        assert!(client.take(Some(2)).is_ok());
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(client.take(Some(2)).is_ok());
        assert_eq!(client.take(Some(2)), Err(41));
        tokio::time::advance(Duration::from_secs(41)).await;
        assert!(client.take(Some(2)).is_ok());
        assert_eq!(client.take(Some(2)), Err(20), "a refused one does not count");
    }
}
