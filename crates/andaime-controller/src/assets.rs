//! The web panel's files, built into the binary by `build.rs`, each also packed.
//!
//! The pages name the code, the styles and the fonts with their version
//! (`/assets/app.js?v=<version>`), so a browser keeps those for good and asks for them again only
//! when a page names another version. The pages themselves carry an ETag: a browser asks with one
//! small request and gets `304 Not Modified` when nothing changed.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// One embedded file.
pub(crate) struct Asset {
    pub(crate) path: &'static str,
    pub(crate) mime: &'static str,
    /// What tells this version of the file from another; the ETag holds the same.
    pub(crate) version: &'static str,
    pub(crate) etag: &'static str,
    pub(crate) bytes: &'static [u8],
    /// The same in gzip, for a text.
    pub(crate) gz: Option<&'static [u8]>,
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// The panel's pages: each serves the same shell, which shows the page for its path.
pub(crate) const PAGES: [&str; 11] = [
    "/",
    "/all",
    "/agents",
    "/tasks",
    "/findings",
    "/fleet",
    "/network",
    "/providers",
    "/improve",
    "/skills",
    "/settings",
];

/// The file served at `/assets/<path>`.
pub(crate) fn find(path: &str) -> Option<&'static Asset> {
    if path == APP_CSS.path {
        return Some(&APP_CSS);
    }
    DIST.iter().find(|a| a.path == path)
}

/// The file, or `304 Not Modified` when the request already has this version. The browser asks each
/// time whether it is still the same.
pub(crate) fn response(asset: &Asset, request: &HeaderMap) -> Response {
    version(asset, None, request)
}

/// The same for an address that names a version. What it names never changes, so it is kept for
/// good. One that names another version, as a page from before an update does, is served what is
/// there now, and asks again the next time.
pub(crate) fn version(asset: &Asset, named: Option<&str>, request: &HeaderMap) -> Response {
    let fresh = request
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tags| tags.split(',').any(|t| t.trim() == asset.etag || t.trim() == "*"));
    let etag = HeaderValue::from_static(asset.etag);
    let cache = HeaderValue::from_static(if named == Some(asset.version) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    });
    if fresh {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag), (header::CACHE_CONTROL, cache)]).into_response();
    }
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static(asset.mime)),
        (header::ETAG, etag),
        (header::CACHE_CONTROL, cache),
    ];
    let mut resp = (headers, asset.bytes).into_response();
    if let Some(gz) = asset.gz {
        if crate::packed::accepted(request) {
            *resp.body_mut() = gz.into();
            resp.headers_mut().insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            resp.headers_mut().remove(header::CONTENT_LENGTH);
        }
        resp.headers_mut().insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_asset_has_a_type_and_a_quoted_etag() {
        for a in [&INDEX_HTML, &LOGIN_HTML, &FAVICON, &APP_CSS].into_iter().chain(DIST) {
            assert!(!a.mime.is_empty(), "{}", a.path);
            assert_eq!(a.etag, format!("W/\"{}\"", a.version), "{}", a.path);
        }
        assert!(find("app.css").is_some());
        assert!(find("../Cargo.toml").is_none());
    }

    #[test]
    fn a_known_version_gets_304() {
        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static(INDEX_HTML.etag));
        assert_eq!(response(&INDEX_HTML, &h).status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response(&INDEX_HTML, &HeaderMap::new()).status(), StatusCode::OK);
    }

    #[test]
    fn the_pages_name_every_file_with_its_version() {
        for text in [&INDEX_HTML, &LOGIN_HTML, &APP_CSS] {
            let body = std::str::from_utf8(text.bytes).unwrap();
            // A build without the panel has no page.
            for named in body.split("/assets/").skip(1) {
                let address = named.split(['"', ')']).next().unwrap();
                let (path, v) = address.split_once("?v=").unwrap_or_else(|| panic!("{address} has no version"));
                assert_eq!(find(path).unwrap().version, v, "{path} in {}", text.path);
            }
        }
    }

    #[test]
    fn a_named_version_is_kept_for_good_and_another_is_not() {
        let kept = |named| {
            let resp = version(&APP_CSS, named, &HeaderMap::new());
            resp.headers()[header::CACHE_CONTROL].to_str().unwrap().contains("immutable")
        };
        assert!(kept(Some(APP_CSS.version)));
        assert!(!kept(Some("0123456789abcdef")));
        assert!(!kept(None));
    }

    #[test]
    fn a_text_goes_packed_to_who_takes_it() {
        let mut h = HeaderMap::new();
        assert!(!response(&APP_CSS, &h).headers().contains_key(header::CONTENT_ENCODING));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, br"));
        let packed = response(&APP_CSS, &h);
        assert_eq!(packed.headers()[header::CONTENT_ENCODING], "gzip");
        let mut text = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(APP_CSS.gz.unwrap()), &mut text).unwrap();
        assert_eq!(text, APP_CSS.bytes);
        for font in DIST.iter().filter(|a| a.mime == "font/woff2") {
            assert!(font.gz.is_none(), "{} is packed already", font.path);
        }
    }
}
