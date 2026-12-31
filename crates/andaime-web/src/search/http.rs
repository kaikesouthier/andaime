//! Search requests over reqwest: a plain, truthful client name, no cookies, a timeout, no
//! redirect followed (a key must not travel to another origin), and a cap on what is read.

use super::{Http, Request, Response};
use async_trait::async_trait;
use std::time::Duration;

/// The longest a search request may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The most of an answer read.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// [`Http`] through reqwest.
#[derive(Clone, Debug)]
pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl ReqwestHttp {
    /// A client that names itself [`crate::SEARCH_AGENT`].
    ///
    /// # Errors
    /// The TLS backend could not be set up.
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .user_agent(crate::SEARCH_AGENT)
            .timeout(TIMEOUT)
            .connect_timeout(Duration::from_secs(5))
            // No redirect is followed: reqwest keeps custom headers such as `X-API-Key` and
            // `X-Subscription-Token` on a cross-origin redirect, and the target would go
            // unchecked. A backend that answers one fails with its status.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { client })
    }
}

#[async_trait]
impl Http for ReqwestHttp {
    async fn get(&self, request: &Request) -> Result<Response, String> {
        let mut builder = self.client.get(request.url.clone());
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        // The URL's host only: a query may say what the agent works on, and keys never travel
        // in URLs but they are not worth the risk in a log line.
        let host = request.url.host_str().unwrap_or_default().to_owned();
        let mut response = builder.send().await.map_err(|e| describe(&host, &e))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| describe(&host, &e))? {
            let room = MAX_BODY.saturating_sub(body.len());
            body.extend_from_slice(chunk.get(..chunk.len().min(room)).unwrap_or_default());
            if body.len() >= MAX_BODY {
                break;
            }
        }
        Ok(Response { status, headers, body })
    }
}

fn describe(host: &str, e: &reqwest::Error) -> String {
    if e.is_timeout() {
        format!("{host} did not answer within {} s", TIMEOUT.as_secs())
    } else if e.is_connect() {
        format!("{host} could not be reached")
    } else {
        format!("the request to {host} failed")
    }
}
