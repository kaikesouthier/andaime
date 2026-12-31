//! Users, their roles and sessions, and what the audit keeps of them.

use crate::rig::Rig;
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_users_roles_sessions_audit_and_csrf() {
    use andaime_store::ProjectRole;
    let rig = Rig::start(true).await;
    rig.seed().await;
    let (base, http) = (rig.base.clone(), rig.http.clone());
    let bearer = format!("Bearer {}", rig.token);

    // No credential: 401.
    assert_eq!(http.get(format!("{base}/api/agents")).send().await.unwrap().status(), 401);
    let me: Value = http
        .get(format!("{base}/api/auth/me"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!((me["global_role"].as_str(), me["user"]["username"].as_str()), (Some("admin"), Some("owner")));

    // Admin creates a user with a password and adds them as a viewer of the legacy project.
    let created: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "alice", "display_name": "Alice", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alice_id = created["user"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["user"]["global_role"], "member");
    let added = http
        .post(format!("{base}/api/projects/demo/members"))
        .header("authorization", &bearer)
        .json(&json!({"user_id": alice_id, "role": "viewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 200);

    // Password sign-in: a wrong password is the same generic 401, the right one gives a session.
    let wrong = http
        .post(format!("{base}/api/login"))
        .json(&json!({"username": "alice", "password": "wrong password 12345"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let ok = http
        .post(format!("{base}/api/login"))
        .json(&json!({"username": "alice", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let set = ok.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
    let alice_cookie = set.split(';').next().unwrap().to_owned();

    let me: Value = http
        .get(format!("{base}/api/auth/me"))
        .header("cookie", &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["memberships"][0]["project"], "demo");
    assert_eq!(me["memberships"][0]["role"], "viewer");

    // A viewer reads the project, but mutations need CSRF and a role that allows them.
    assert_eq!(
        http.get(format!("{base}/api/agents")).header("cookie", &alice_cookie).send().await.unwrap().status(),
        200
    );
    let pause = || {
        http.post(format!("{base}/api/agents/builder-01/pause"))
            .header("cookie", &alice_cookie)
            .header("x-andaime-request", "1")
    };
    assert_eq!(
        http.post(format!("{base}/api/agents/builder-01/pause"))
            .header("cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403,
        "a cookie mutation without X-Andaime-Request"
    );
    assert_eq!(pause().send().await.unwrap().status(), 403, "viewer cannot pause an agent");
    let retire = || {
        http.post(format!("{base}/api/tasks/T-002/retire"))
            .header("cookie", &alice_cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"reason": "viewer attempt"}))
    };
    assert_eq!(retire().send().await.unwrap().status(), 403, "viewer cannot retire a task");
    assert_eq!(
        pause().header("origin", "https://evil.example").send().await.unwrap().status(),
        403,
        "a foreign Origin is refused even with the header"
    );
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", &alice_cookie).send().await.unwrap().status(),
        403,
        "project roles get no global fleet access"
    );

    // Promote to operator: pause and retire now work, and the change is audited.
    let promoted = http
        .patch(format!("{base}/api/projects/demo/members/{alice_id}"))
        .header("authorization", &bearer)
        .json(&json!({"role": "operator"}))
        .send()
        .await
        .unwrap();
    assert_eq!(promoted.status(), 200);
    assert_eq!(pause().send().await.unwrap().status(), 200);
    assert_eq!(retire().send().await.unwrap().status(), 200, "operator may retire a task");

    // Audit rows name the actor and never contain passwords or session values.
    let audit: Value = http
        .get(format!("{base}/api/audit"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = audit.as_array().unwrap();
    assert!(rows.iter().any(|r| r["action"] == "user.create" && r["actor_user_id"] == "owner"), "{rows:?}");
    assert!(rows.iter().any(|r| r["action"] == "auth.login" && r["outcome"] == "failed"), "{rows:?}");
    assert!(rows.iter().any(|r| r["action"] == "auth.login" && r["outcome"] == "ok" && r["actor_user_id"] == alice_id));
    assert!(rows.iter().any(|r| r["action"] == "project.member.update" && r["actor_user_id"] == "owner"));
    assert!(rows.iter().any(|r| r["action"] == "agent.pause" && r["actor_user_id"] == alice_id));
    assert!(rows.iter().any(|r| r["action"] == "task.retire" && r["actor_user_id"] == alice_id), "{rows:?}");
    let audit_text = audit.to_string();
    assert!(!audit_text.contains("correct horse"));
    assert!(!audit_text.contains("wrong password"));
    assert!(!audit_text.contains(&alice_cookie));
    let cookie_value = alice_cookie.split_once('=').unwrap().1;
    assert!(!audit_text.contains(cookie_value));

    // A non-member gets 404 for project resources and 403 for globals.
    let bob: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "bob", "display_name": "Bob"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bob_id = bob["user"]["id"].as_str().unwrap().to_owned();
    rig.store
        .create_session_for_user(&bob_id, "bob-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    assert_eq!(
        http.get(format!("{base}/api/agents"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(format!("{base}/api/workers"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // A global auditor reads global pages and the audit log but cannot mutate.
    let carol: Value = http
        .post(format!("{base}/api/users"))
        .header("authorization", &bearer)
        .json(&json!({"username": "carol", "display_name": "Carol", "global_role": "auditor"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let carol_id = carol["user"]["id"].as_str().unwrap().to_owned();
    rig.store
        .create_session_for_user(&carol_id, "carol-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    let carol_cookie = "andaime_session=carol-cookie";
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/api/audit")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        http.post(format!("{base}/api/tokens"))
            .header("cookie", carol_cookie)
            .header("x-andaime-request", "1")
            .json(&json!({"uses": 1}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // Disabling a user revokes their sessions; enabling again does not revive them.
    let disabled =
        http.post(format!("{base}/api/users/{bob_id}/disable")).header("authorization", &bearer).send().await.unwrap();
    assert_eq!(disabled.status(), 200);
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(format!("{base}/api/users/{bob_id}/enable"))
            .header("authorization", &bearer)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=bob-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // Admin session revocation takes effect on the next request.
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        200
    );
    let revoked = http
        .delete(format!("{base}/api/users/{carol_id}/sessions"))
        .header("authorization", &bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    assert_eq!(
        http.get(format!("{base}/api/workers")).header("cookie", carol_cookie).send().await.unwrap().status(),
        401
    );

    // A project invitation is single-use and grants the role; it can be revoked before use.
    let invite: Value = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("authorization", &bearer)
        .json(&json!({"project_role": "developer"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = invite["token"].as_str().unwrap().to_owned();
    let accepted: Value = http
        .post(format!("{base}/api/invitations/accept"))
        .json(&json!({"token": token, "username": "dave", "display_name": "Dave", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let dave_id = accepted["user"]["id"].as_str().unwrap().to_owned();
    assert_eq!(rig.store.project_role("demo", &dave_id).await.unwrap(), Some(ProjectRole::Developer));
    let again = http
        .post(format!("{base}/api/invitations/accept"))
        .json(&json!({"token": token, "username": "dave2", "display_name": "Dave", "password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 400);
    let invite2: Value = http
        .post(format!("{base}/api/projects/demo/invitations"))
        .header("authorization", &bearer)
        .json(&json!({"project_role": "viewer"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let invite2_id = invite2["invitation"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        http.delete(format!("{base}/api/invitations/{invite2_id}"))
            .header("authorization", &bearer)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Changing a password rotates the current session cookie and revokes the old one.
    rig.store
        .create_user(andaime_store::NewUser {
            id: "u-erin",
            username: "erin",
            display_name: "Erin",
            email: None,
            global_role: andaime_store::GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
    rig.store
        .create_session_for_user("u-erin", "erin-cookie", Duration::from_secs(600), "password", "password")
        .await
        .unwrap();
    let changed = http
        .post(format!("{base}/api/auth/password"))
        .header("cookie", "andaime_session=erin-cookie")
        .header("x-andaime-request", "1")
        .json(&json!({"new_password": "correct horse battery staple"}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    let rotated = changed.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    assert_ne!(rotated, "andaime_session=erin-cookie");
    assert_eq!(
        http.get(format!("{base}/api/auth/me"))
            .header("cookie", "andaime_session=erin-cookie")
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "the old session is gone"
    );
    assert_eq!(
        http.get(format!("{base}/api/auth/me")).header("cookie", &rotated).send().await.unwrap().status(),
        200,
        "the rotated cookie works"
    );
    rig.stop().await;
}

/// Whoever tries names learns nothing from the answers; the owner reads in the records which of them exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_sign_in_does_not_tell_whether_there_is_such_a_user() {
    let rig = Rig::start(true).await;
    let new = json!({"username": "alice", "display_name": "Alice", "password": "correct horse battery staple"});
    let users = format!("{}/api/users", rig.base);
    let created: Value =
        rig.http.post(users).bearer_auth(&rig.token).json(&new).send().await.unwrap().json().await.unwrap();
    let sign_in = async |body: Value| {
        let answer = rig.http.post(format!("{}/api/login", rig.base)).json(&body).send().await.unwrap();
        (answer.status().as_u16(), answer.json::<Value>().await.unwrap())
    };
    let known = sign_in(json!({"username": "alice", "password": "wrong password 12345"})).await;
    let unknown = sign_in(json!({"username": "nobody", "password": "wrong password 12345"})).await;
    assert_eq!(known, (401, json!({"error": "Wrong credentials."})));
    assert_eq!(known, unknown);
    for _ in 0..3 {
        assert_eq!(sign_in(json!({"token": "wrong"})).await.0, 401);
    }
    // Five attempts are used up, but for those that came back meanwhile: a slow machine takes its time for a password.
    let mut more = 0;
    while sign_in(json!({"username": "alice", "password": "x".repeat(5000)})).await.0 == 401 {
        more += 1;
        assert!(more < 40, "they are never used up");
    }

    let failed: Vec<_> = rig.store.audit_recent(50).await.unwrap();
    let failed: Vec<_> = failed
        .iter()
        .rev()
        .filter(|row| row.action == "auth.login" && row.outcome == andaime_store::AuditOutcome::Failed)
        .map(|row| (row.target.as_str(), row.detail.as_str()))
        .collect();
    let alice = created["user"]["id"].as_str().unwrap();
    let (token, nobody) = (("owner", "method=token"), ("", "method=password"));
    let mut expected = vec![(alice, "method=password"), nobody, token, token, token];
    expected.extend(std::iter::repeat_n(nobody, more));
    expected.push(("", "rate limited"));
    assert_eq!(failed, expected);
}
