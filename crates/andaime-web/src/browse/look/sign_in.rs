//! Signing in once, before the pages are shown: on the project's own form, as a visitor does. The session stays in
//! the browser for every page after it. A cookie serves only where the server knows its session from the start.

use super::{
    BrowseError, Driver, Kind, Once, PATIENCE, Problem, SETTLE_JS, Seen, Settled, Theme, View, Visit, signs_in,
};
use crate::browse::Action;
use crate::cdp::Transport;
use serde_json::json;
use std::time::Duration;
use tokio::time::Instant;
use url::Url;

/// How a visitor signs in: the page with the form, and what is done there.
#[derive(Clone, Debug)]
pub struct SignIn {
    /// The page's path, starting with `/`.
    pub page: String,
    pub actions: Vec<Action>,
}

/// A form is filled in at a desk: nothing there is behind a menu.
const WIDTH: u32 = 1440;
/// How long the browser may stay on the sign-in page after the last action: a script may lead away from it.
const LEAVES: Duration = Duration::from_secs(5);
/// The most of the page's words told when the sign-in did not work, in characters.
const SAYS: usize = 300;

impl<T: Transport> Driver<'_, T> {
    /// Signs in as `visit` says, if it does. Something is returned only when that did not work: what it came to.
    pub(super) async fn sign_in(&mut self, visit: &Visit, once: &mut Once) -> Result<Option<Seen>, BrowseError> {
        let Some(how) = &visit.sign_in else { return Ok(None) };
        let view = View { path: how.page.clone(), width: WIDTH, theme: Theme::Light };
        self.begin(visit);
        self.pretend(&view, 0).await?;
        let url = match visit.origin.join(&how.page) {
            Ok(url) => url,
            Err(e) => return Ok(Some(failed(&view, &format!("`{}` is not a path: {e}", how.page), Vec::new()))),
        };
        let opened = self.open(&url, visit, once).await;
        if let Some(why) = self.lost(opened)?.err().or_else(|| self.out.refused.take()) {
            return Ok(Some(failed(&view, &why, std::mem::take(&mut self.out.notes))));
        }
        let patience = json!({"patience": u64::try_from(PATIENCE.as_millis()).unwrap_or(u64::MAX)});
        let settled = self.script(SETTLE_JS, &[patience]).await;
        let _: Settled = self.answer(settled, "the sign-in page did not come to rest")?;
        let all = self.actions(&how.actions, visit.load_timeout).await?;
        let until = Instant::now() + LEAVES;
        let mut at = self.where_it_is(&url).await;
        while all && signs_in(&at) && Instant::now() < until {
            self.sleep(Duration::from_millis(250)).await?;
            at = self.where_it_is(&url).await;
        }
        if all && !signs_in(&at) {
            return Ok(None);
        }
        let says = self.eval("(document.body?.innerText ?? '').replace(/\\s+/g, ' ').trim()").await;
        let says = self.lost(says)?.ok().and_then(|says| says.as_str().map(str::to_owned)).unwrap_or_default();
        let says: String = says.chars().take(SAYS).collect();
        let what = if all { "the browser is still at" } else { "not all of its actions could be done at" };
        let why = format!("{what} {}, which says: {says}", at.path());
        Ok(Some(failed(&view, &why, std::mem::take(&mut self.out.notes))))
    }

    /// The address the tab shows now, or `usual` if it does not say.
    async fn where_it_is(&mut self, usual: &Url) -> Url {
        Url::parse(&self.current_url().await).unwrap_or_else(|_| usual.clone())
    }
}

/// A sign-in that did not work: `why`.
fn failed(view: &View, why: &str, notes: Vec<String>) -> Seen {
    let mut seen = Seen::failed(view, "the sign-in did not work, so no page was opened".to_owned(), notes);
    seen.problems.push(Problem::new(Kind::SignIn, why.to_owned(), 1));
    seen
}
