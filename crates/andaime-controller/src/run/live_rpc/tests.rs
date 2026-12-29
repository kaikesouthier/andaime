//! One socket for everything, and nothing over it that its user may not see.

pub(crate) use super::testkit::Rig;
use super::testkit::{LiveSocket, entry_seqs, stored};
use crate::run::RunEvent;
use crate::serve;
use crate::serve::ServeLimits;
use andaime_core::ChatMessage;
use andaime_store::{GlobalRole, NewUser, ProjectRole};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::Instant;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_one_live_socket_multiplexes_watch_subscriptions_and_requests() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve::serve(
        listener,
        None,
        crate::panel::router(rig.state.clone()),
        ServeLimits::default(),
        rig.shutdown.clone(),
    ));
    let mut live = LiveSocket::connect(port).await;

    live.send(r#"{"type":"request","id":"r1","op":"status","args":{}}"#).await;
    let response = live.until(|m| m["type"] == "response" && m["id"] == "r1").await;
    assert_eq!((response["ok"].as_bool(), response["data"]["project"].as_str()), (Some(true), Some("demo")));

    live.send(r#"{"type":"subscribe","id":"agent:builder-01","what":"agent","agent":"builder-01"}"#).await;
    let initial = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
    assert_eq!(initial["data"]["agent"], "builder-01");

    live.send(r#"{"type":"watch","page":"agents","detail":"builder-01"}"#).await;
    let _ = live.until(|m| m["type"] == "agents").await;
    rig.store
        .put_message("builder-01", 1, 1, &stored(&ChatMessage::assistant_text("over the socket")), Some("qwen"))
        .await
        .unwrap();
    rig.ctx.as_ref().unwrap().emit(RunEvent::Agent { id: "builder-01".into() });
    let delta = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
    assert_eq!(entry_seqs(&delta), [1]);

    // Switching the watched page leaves the floating window's subscription alone.
    live.send(r#"{"type":"watch","page":"fleet","detail":null}"#).await;
    let _ = live.until(|m| m["type"] == "fleet").await;
    rig.store
        .put_message("builder-01", 1, 2, &stored(&ChatMessage::assistant_text("still subscribed")), Some("qwen"))
        .await
        .unwrap();
    rig.ctx.as_ref().unwrap().emit(RunEvent::Agent { id: "builder-01".into() });
    let delta = live.until(|m| m["type"] == "transcript" && m["id"] == "agent:builder-01").await;
    assert_eq!(entry_seqs(&delta), [2]);

    live.send(r#"{"type":"unsubscribe","id":"agent:builder-01"}"#).await;
    live.send(r#"{"type":"request","id":"r2","op":"agents","args":{}}"#).await;
    let after = live.until(|m| m["type"] == "response" && m["id"] == "r2").await;
    assert_eq!(after["ok"], true);

    rig.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_live_socket_enforces_permissions_revalidates_and_closes_on_revocation() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let s = &rig.store;
    s.create_user(NewUser {
        id: "u-viewer",
        username: "viewer",
        display_name: "Viewer",
        email: None,
        global_role: GlobalRole::Member,
        metadata: "{}",
    })
    .await
    .unwrap();
    s.set_member("demo", "u-viewer", ProjectRole::Viewer, "owner").await.unwrap();
    s.create_session_for_user("u-viewer", "viewer-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve::serve(
        listener,
        None,
        crate::panel::router(rig.state.clone()),
        ServeLimits::default(),
        rig.shutdown.clone(),
    ));
    let mut live = LiveSocket::connect_cookie(port, "viewer-cookie").await;

    // A viewer reads project pages.
    live.send(r#"{"type":"request","id":"r1","op":"agents","args":{}}"#).await;
    let ok = live.until(|m| m["type"] == "response" && m["id"] == "r1").await;
    assert_eq!(ok["ok"], true);

    // Global pages and worker subscriptions are denied.
    live.send(r#"{"type":"request","id":"r2","op":"fleet","args":{}}"#).await;
    let denied = live.until(|m| m["type"] == "response" && m["id"] == "r2").await;
    assert_eq!((denied["ok"].as_bool(), denied["status"].as_u64()), (Some(false), Some(403)));
    live.send(r#"{"type":"subscribe","id":"w","what":"worker","worker":"w-02"}"#).await;
    let refused_worker = live.until(|m| m["type"] == "subscription_error" && m["id"] == "w").await;
    assert_eq!(refused_worker["status"], 403);

    // An agent subscription is allowed while the membership stands.
    live.send(r#"{"type":"subscribe","id":"a1","what":"agent","agent":"builder-01"}"#).await;
    let transcript = live.until(|m| m["type"] == "transcript" && m["id"] == "a1").await;
    assert_eq!(transcript["data"]["agent"], "builder-01");

    // Removing the membership takes effect on the next tick (dropping the subscription) and
    // on the next frame.
    s.remove_member("demo", "u-viewer").await.unwrap();
    let dropped = live.until(|m| m["type"] == "subscription_error" && m["id"] == "a1").await;
    assert!(dropped["status"].as_u64().is_some_and(|status| status == 404 || status == 403), "{dropped}");
    live.send(r#"{"type":"request","id":"r3","op":"agents","args":{}}"#).await;
    let no_member = live.until(|m| m["type"] == "response" && m["id"] == "r3").await;
    assert_eq!((no_member["ok"].as_bool(), no_member["status"].as_u64()), (Some(false), Some(404)));

    // Revoking the session closes the socket with the auth close code within the five seconds
    // between two checks, though its client says nothing.
    s.revoke_session("viewer-cookie").await.unwrap();
    let code = tokio::time::timeout(Duration::from_secs(10), live.recv_close()).await.unwrap();
    assert_eq!(code, Some(crate::auth::WS_AUTH_CLOSE));

    rig.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
}

/// A store that fails is not a sign-in that ended, and not an empty panel: the socket stays,
/// the watched page and the Overview say what is wrong, and no empty list goes out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_store_shows_on_the_page_and_signs_nobody_out() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    rig.store.create_session("owner-cookie", Duration::from_secs(600), "token").await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve::serve(
        listener,
        None,
        crate::panel::router(rig.state.clone()),
        ServeLimits::default(),
        rig.shutdown.clone(),
    ));
    let mut live = LiveSocket::connect_cookie(port, "owner-cookie").await;
    live.until(|m| m["type"] == "projects").await;
    live.until(|m| m["type"] == "overview").await;
    live.send(r#"{"type":"watch","page":"tasks","detail":"T-001"}"#).await;
    live.until(|m| m["type"] == "task").await;

    rig.break_store().await;
    let ctx = rig.ctx.clone().unwrap();
    // The projects changed too: their list is due.
    rig.state.projects.install_runtime(
        "demo",
        crate::project::ProjectRuntime::new(
            ctx.clone(),
            Arc::new(crate::run::gate::GateControl::new()),
            None,
            None,
            rig.shutdown.clone(),
            None,
        ),
    );
    ctx.emit(RunEvent::Run);
    let mut failed = std::collections::BTreeSet::new();
    // Past a check of the sign-in: `recv` fails on a closed socket.
    let end = Instant::now() + Duration::from_secs(7);
    while let Ok(m) = tokio::time::timeout_at(end, live.recv()).await {
        assert_eq!(m["type"], "page_error", "{m}");
        assert_eq!((m["project"].as_str(), m["status"].as_u64()), (Some("demo"), Some(500)), "{m}");
        failed.insert(m["page"].as_str().unwrap().to_owned());
    }
    assert_eq!(failed.into_iter().collect::<Vec<_>>(), ["overview", "tasks"]);

    rig.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
}

/// The Tasks page is large and changes all the time in a busy run: it goes out at most every
/// two seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tasks_page_is_pushed_at_most_every_two_seconds() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(serve::serve(
        listener,
        None,
        crate::panel::router(rig.state.clone()),
        ServeLimits::default(),
        rig.shutdown.clone(),
    ));
    let mut live = LiveSocket::connect(port).await;
    live.send(r#"{"type":"watch","page":"tasks","detail":null}"#).await;
    live.until(|m| m["type"] == "tasks").await;
    let first = Instant::now();
    rig.store.set_task_state("T-001", andaime_store::TaskState::Paused, None).await.unwrap();
    rig.ctx.as_ref().unwrap().emit(RunEvent::Task { id: "T-001".into() });
    let next = live.until(|m| m["type"] == "tasks").await;
    assert_eq!(next["data"]["tasks"][0]["state"], "paused");
    // Less what the first one took to get here.
    assert!(first.elapsed() > Duration::from_millis(1500), "{:?}", first.elapsed());

    rig.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
}
