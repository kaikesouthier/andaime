use super::*;
use andaime_store::ProjectRole;

fn principal(global_role: GlobalRole, memberships: &[(&str, ProjectRole)]) -> Principal {
    Principal {
        user_id: "u-test".into(),
        username: "tester".into(),
        display_name: "Tester".into(),
        email: None,
        global_role,
        memberships: memberships.iter().map(|(p, r)| ((*p).to_owned(), *r)).collect(),
        via: Via::Cookie,
        auth_level: AuthLevel::Password,
        session_id_hash: None,
        request_id: "req".into(),
        peer_ip: String::new(),
        credential: None,
    }
}

#[test]
fn authorization_is_deny_by_default_and_hides_non_members() {
    let member = principal(GlobalRole::Member, &[]);
    assert!(matches!(authorize(&member, Permission::SystemFleetRead, None), Err(ApiError::Forbidden(_))));
    assert!(matches!(authorize(&member, Permission::AgentRead, Some("p")), Err(ApiError::NotFound(_))));

    let viewer = principal(GlobalRole::Member, &[("p", ProjectRole::Viewer)]);
    assert!(authorize(&viewer, Permission::AgentRead, Some("p")).is_ok());
    assert!(matches!(authorize(&viewer, Permission::AgentPause, Some("p")), Err(ApiError::Forbidden(_))));
    assert!(matches!(authorize(&viewer, Permission::AgentRead, Some("other")), Err(ApiError::NotFound(_))));

    let operator = principal(GlobalRole::Member, &[("p", ProjectRole::Operator)]);
    assert!(authorize(&operator, Permission::AgentPause, Some("p")).is_ok());
    assert!(matches!(authorize(&operator, Permission::ProjectSpendApprove, Some("p")), Err(ApiError::Forbidden(_))));

    let admin = principal(GlobalRole::Admin, &[]);
    for perm in Permission::ALL {
        assert!(authorize(&admin, *perm, Some("any")).is_ok(), "{perm}");
    }

    let auditor = principal(GlobalRole::Auditor, &[]);
    assert!(authorize(&auditor, Permission::ProjectAuditRead, Some("any")).is_ok());
    assert!(authorize(&auditor, Permission::SystemAuditRead, None).is_ok());
    assert!(matches!(authorize(&auditor, Permission::AgentPause, Some("any")), Err(ApiError::Forbidden(_))));
    assert!(matches!(authorize(&auditor, Permission::SystemFleetManage, None), Err(ApiError::Forbidden(_))));
}

/// A hidden tab keeps its socket: left open, it would never be signed out.
#[tokio::test]
async fn only_a_panel_that_is_used_keeps_its_session_alive() {
    let rig = crate::run::live_rpc::tests::Rig::start(true).await;
    let store = &rig.state.store;
    store.create_session("c", SESSION_TTL, "password").await.unwrap();
    let mut p = principal(GlobalRole::Admin, &[]);
    p.credential = Some("c".into());
    p.revalidate(&rig.state, false).await.unwrap();
    assert_eq!(store.get_session("c").await.unwrap().unwrap().last_seen_at, 0);
    p.revalidate(&rig.state, true).await.unwrap();
    assert!(store.get_session("c").await.unwrap().unwrap().last_seen_at > 0);
    rig.shutdown.cancel();
}

#[test]
fn cookie_mutations_require_the_header_and_same_origin() {
    let mut p = principal(GlobalRole::Member, &[]);
    p.via = Via::Cookie;
    let mut headers = HeaderMap::new();
    assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));
    assert!(check_csrf(&p, &Method::GET, &headers).is_ok());
    headers.insert("x-andaime-request", "1".parse().unwrap());
    assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
    headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
    headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));
    headers.insert(header::ORIGIN, "http://127.0.0.1:8080".parse().unwrap());
    assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
    headers.remove(header::ORIGIN);
    headers.insert(header::REFERER, "http://127.0.0.1:8080/agents?x=1".parse().unwrap());
    assert!(check_csrf(&p, &Method::POST, &headers).is_ok());
    headers.insert(header::REFERER, "https://evil.example/x".parse().unwrap());
    assert!(matches!(check_csrf(&p, &Method::POST, &headers), Err(ApiError::Forbidden(_))));

    p.via = Via::Bearer;
    assert!(check_csrf(&p, &Method::POST, &HeaderMap::new()).is_ok());
}

#[test]
fn project_ids_are_read_from_explicit_paths() {
    assert_eq!(project_from_path("/api/projects/linkshort/members").as_deref(), Some("linkshort"));
    assert_eq!(project_from_path("/api/projects/x").as_deref(), Some("x"));
    assert_eq!(project_from_path("/api/agents"), None);
    assert_eq!(project_from_path("/api/projects/"), None);
}

#[tokio::test]
async fn the_bearer_owner_stays_admin_after_accepting_a_member_invitation() {
    let rig = crate::run::live_rpc::tests::Rig::start(false).await;
    let store = &rig.state.store;
    let hash = andaime_store::hash_secret("owner-accepts-member");
    store
        .create_invitation(andaime_store::NewInvitation {
            id: "inv-owner-member",
            token_hash: &hash,
            project_id: None,
            global_role: Some(GlobalRole::Member),
            project_role: None,
            email: None,
            target_username: None,
            invited_by: "owner",
            ttl: Duration::from_secs(60),
        })
        .await
        .unwrap();
    assert!(matches!(
        store.accept_invitation(&hash, "owner").await.unwrap(),
        andaime_store::InvitationOutcome::Accepted(_)
    ));
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, format!("Bearer {}", rig.state.owner_token).parse().unwrap());
    let principal = Principal::load(&rig.state, &headers, &axum::http::Extensions::new()).await.unwrap();
    assert_eq!(principal.global_role, GlobalRole::Admin);
    assert!(principal.is_system_owner());
    rig.shutdown.cancel();
}
