//! Whether the links of a page lead somewhere.

use super::report::{Kind, Problem};
use super::{Once, whole};
use crate::browse::{BrowseError, Driver, shorten_line};
use crate::cdp::Transport;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;
use url::{Position, Url};

/// The most links one call follows to see whether they lead somewhere.
pub const MAX_LINKS: usize = 60;
/// How long following the links of one page may take.
const LINKS_BUDGET: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
pub(super) struct Link {
    to: String,
    from: String,
}

impl<T: Transport> Driver<'_, T> {
    /// Asks the server for each page the links lead to that this call has not asked for yet.
    pub(super) async fn follow(
        &mut self,
        links: &[Link],
        once: &mut Once,
        problems: &mut Vec<Problem>,
    ) -> Result<(), BrowseError> {
        let until = Instant::now() + LINKS_BUDGET;
        for link in links {
            if once.followed.contains(&link.to) || changes_something(&link.to) {
                continue;
            }
            if once.followed.len() >= MAX_LINKS || Instant::now() >= until {
                once.links_left += 1;
                continue;
            }
            once.followed.insert(link.to.clone());
            // The page's own rules (its content security policy) do not concern this request.
            let Some(url) = self.current_url_joined(&link.to).await else { continue };
            let frame = self.frame.clone();
            let ask = json!({
                "frameId": frame,
                "url": url.as_str(),
                "options": {"disableCache": false, "includeCredentials": true},
            });
            let asked = self.page("Network.loadNetworkResource", ask).await;
            let Ok(answer) = self.lost(asked)? else { continue };
            if let Some(stream) = answer.pointer("/resource/stream").and_then(Value::as_str) {
                let _ = self.page("IO.close", json!({"handle": stream})).await;
            }
            let status = answer.pointer("/resource/httpStatusCode").and_then(Value::as_f64).map_or(0, whole);
            if matches!(status, 404 | 410 | 500..) {
                let text = format!("{} leads to {}, which answers {status}", link.from, shorten_line(&link.to, 120));
                let to = Some(url[Position::BeforePath..Position::AfterQuery].to_owned());
                problems.push(Problem { to, ..Problem::new(Kind::BrokenLink, text, 1) });
            }
        }
        Ok(())
    }

    async fn current_url_joined(&mut self, to: &str) -> Option<Url> {
        let here = self.current_url().await;
        Url::parse(&here).ok()?.join(to).ok()
    }
}

/// Whether following the link `to` may do more than show a page.
fn changes_something(to: &str) -> bool {
    let to = to.to_ascii_lowercase();
    ["logout", "log-out", "signout", "sign-out", "delete", "remove", "unsubscribe"].iter().any(|word| to.contains(word))
}
