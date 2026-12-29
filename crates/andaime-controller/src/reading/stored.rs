//! Pages that were read before, for who wants no request to go out: a project's check that holds what a file
//! says against the page it names.
//!
//! It is asked for as of any HTTP cache: with `Cache-Control: only-if-cached`.

use super::{No, Read, Reader, Who};
use axum::http::HeaderMap;
use axum::http::header::CACHE_CONTROL;
use std::sync::Arc;
use url::Url;

/// Whether a request with `headers` wants a page only from the store.
pub(super) fn is_asked_for(headers: &HeaderMap) -> bool {
    let words = headers.get_all(CACHE_CONTROL).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    words.into_iter().any(|word| word.trim().eq_ignore_ascii_case("only-if-cached"))
}

impl Reader {
    /// The page at `url` as it was read before, at once and without a request to its site. That it moved or
    /// is not there is said as long as a page is kept, longer than to who can have the site asked again.
    ///
    /// # Errors
    /// [`No::NotStored`] where there is none, or only one that is too old.
    pub(super) async fn stored_only(self: &Arc<Self>, url: &Url, who: &Who) -> Result<Read, No> {
        let (site, url) = self.of_the_list(url, who)?;
        let page = self.kept.get_of_any_kind(url.as_str()).await;
        let Some(page) = page.and_then(|page| self.given(&site, page)) else {
            return Err(No::NotStored { url: url.into(), days: self.limit.keep.as_secs() / (24 * 3600) });
        };
        site.known().from_store += 1;
        self.note();
        Ok(Read { page: page?, from_store: true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_only_the_store_is_asked() {
        let asks = |value: &'static str| {
            is_asked_for(&HeaderMap::from_iter([(CACHE_CONTROL, axum::http::HeaderValue::from_static(value))]))
        };
        assert!(asks("only-if-cached") && asks("max-stale=60, Only-If-Cached"));
        assert!(!asks("no-cache") && !asks("only-if-cached-x") && !is_asked_for(&HeaderMap::new()));
    }
}
