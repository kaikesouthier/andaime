//! Signing out: a cookie or a browser's headers must prove the page is the panel's own; a bearer
//! or plain no-cookie, no-Origin caller stays idempotent.

use crate::rig::Rig;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cookie_logout_needs_the_request_header_and_the_panels_own_origin() {
    let rig = Rig::start(true).await;
    let (base, http) = (rig.base.clone(), rig.http.clone());
    rig.store
        .create_session_for_user("owner", "logout-cookie", Duration::from_secs(600), "token", "token")
        .await
        .unwrap();
    let cookie = "andaime_session=logout-cookie";

    // Without X-Andaime-Request: 403, no Set-Cookie, and the session still works.
    let refused = http.post(format!("{base}/api/logout")).header("cookie", cookie).send().await.unwrap();
    assert_eq!(refused.status(), 403);
    assert!(refused.headers().get("set-cookie").is_none(), "a refused logout must not clear the cookie");
    assert_eq!(
        http.get(format!("{base}/api/overview")).header("cookie", cookie).send().await.unwrap().status(),
        200,
        "the session is still signed in"
    );
    assert!(rig.store.get_session("logout-cookie").await.unwrap().is_some());

    // A foreign Origin is refused even with the request header.
    let foreign = http
        .post(format!("{base}/api/logout"))
        .header("cookie", cookie)
        .header("x-andaime-request", "1")
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 403);
    assert!(foreign.headers().get("set-cookie").is_none(), "a refused logout must not clear the cookie");
    assert_eq!(
        http.get(format!("{base}/api/overview")).header("cookie", cookie).send().await.unwrap().status(),
        200,
        "the session is still signed in"
    );

    // Same-origin with the request header: 200, the cookie is cleared and the session is gone.
    let origin = format!("http://127.0.0.1:{}", rig.port);
    let out = http
        .post(format!("{base}/api/logout"))
        .header("cookie", cookie)
        .header("x-andaime-request", "1")
        .header("origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    let cleared = out.headers().get("set-cookie").and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(cleared.contains("Max-Age=0"), "the cookie is cleared: {cleared}");
    assert_eq!(
        http.get(format!("{base}/api/overview")).header("cookie", cookie).send().await.unwrap().status(),
        401,
        "the session was revoked"
    );
    assert!(rig.store.get_session("logout-cookie").await.unwrap().is_none());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cross_site_logout_without_a_cookie_clears_nothing() {
    let rig = Rig::start(true).await;
    let (base, http) = (rig.base.clone(), rig.http.clone());

    // SameSite=Strict keeps the cookie off a cross-site post, but the browser still applies the
    // answer's Set-Cookie: refuse it and clear nothing.
    let cross = http.post(format!("{base}/api/logout")).header("origin", "https://evil.example").send().await.unwrap();
    assert_eq!(cross.status(), 403);
    assert!(cross.headers().get("set-cookie").is_none());
    // Claiming the request header does not make a foreign origin the panel's own.
    let claimed = http
        .post(format!("{base}/api/logout"))
        .header("origin", "https://evil.example")
        .header("x-andaime-request", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(claimed.status(), 403);
    assert!(claimed.headers().get("set-cookie").is_none());

    // A bearer or plain no-cookie, no-Origin caller stays idempotent.
    let bearer = http.post(format!("{base}/api/logout")).bearer_auth(&rig.token).send().await.unwrap();
    assert_eq!(bearer.status(), 200);
    let plain = http.post(format!("{base}/api/logout")).send().await.unwrap();
    assert_eq!(plain.status(), 200);
    rig.stop().await;
}

/// A logout whose session row cannot be deleted reports the failure and does not clear the
/// cookie while the server-side session remains valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logout_that_cannot_delete_its_session_reports_the_error() {
    let rig = Rig::start(true).await;
    let (base, http) = (rig.base.clone(), rig.http.clone());
    rig.store
        .create_session_for_user("owner", "logout-fails", Duration::from_secs(600), "token", "token")
        .await
        .unwrap();
    // Reads still work; every write now fails as on a disk that went away.
    rig.store.close().await;
    let origin = format!("http://127.0.0.1:{}", rig.port);
    let out = http
        .post(format!("{base}/api/logout"))
        .header("cookie", "andaime_session=logout-fails")
        .header("x-andaime-request", "1")
        .header("origin", &origin)
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 500, "the session could not be deleted");
    assert!(out.headers().get("set-cookie").is_none(), "the cookie stays until the server-side session is gone");
    assert!(rig.store.get_session("logout-fails").await.unwrap().is_some(), "the session row is still there");
    rig.stop().await;
}
