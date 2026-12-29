//! Small parts of a request: its cookie, its way back, its errors.

use super::*;
use axum::http::{HeaderValue, StatusCode, header};

#[test]
fn the_session_cookie_is_found_among_others() {
    let mut h = HeaderMap::new();
    h.append(header::COOKIE, HeaderValue::from_static("a=1; andaime_session=abc; b=2"));
    assert_eq!(cookie_value(&h).as_deref(), Some("abc"));
    let mut empty = HeaderMap::new();
    empty.append(header::COOKIE, HeaderValue::from_static("andaime_session="));
    assert_eq!(cookie_value(&empty), None);
}

#[test]
fn the_way_back_is_encoded() {
    assert_eq!(percent_encode("/agents?demo"), "%2Fagents%3Fdemo");
}

#[test]
fn api_errors_hide_internal_details() {
    let r = ApiError::Internal.into_response();
    assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(ApiError::Unauthorized.into_response().status(), StatusCode::UNAUTHORIZED);
}
