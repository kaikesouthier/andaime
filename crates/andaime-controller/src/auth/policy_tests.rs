use super::*;

fn read_project(perm: Permission) -> bool {
    matches!(
        perm,
        Permission::ProjectRead
            | Permission::ProjectMembersRead
            | Permission::ProjectAuditRead
            | Permission::ProjectUsageRead
            | Permission::RunRead
            | Permission::AgentRead
            | Permission::TaskRead
            | Permission::GateRead
            | Permission::DeskRead
            | Permission::NoteRead
    )
}

#[test]
fn the_catalogue_round_trips_and_rejects_unknown_names() {
    for perm in Permission::ALL {
        assert_eq!(perm.as_str().parse::<Permission>().unwrap(), *perm);
        let json = serde_json::to_string(perm).unwrap();
        assert_eq!(serde_json::from_str::<Permission>(&json).unwrap(), *perm);
        assert!(!perm.as_str().is_empty());
    }
    assert!("system.nope".parse::<Permission>().is_err());
    assert!(serde_json::from_str::<Permission>("\"nope\"").is_err());
    assert!("superuser".parse::<GlobalRole>().is_err());
    assert!("maintainer".parse::<ProjectRole>().is_err());
}

#[test]
fn every_permission_has_a_scope_and_no_duplicate_names() {
    for (i, perm) in Permission::ALL.iter().enumerate() {
        assert!(!Permission::ALL[..i].iter().any(|p| p.as_str() == perm.as_str()));
    }
    for perm in Permission::ALL {
        match perm.scope() {
            Scope::Global => assert!(perm.as_str().starts_with("system."), "{perm}"),
            Scope::Project => {
                assert!(
                    ["project.", "run.", "cluster.", "agent.", "task.", "gate.", "desk.", "note."]
                        .iter()
                        .any(|p| perm.as_str().starts_with(p)),
                    "{perm}"
                );
            }
        }
    }
}

#[test]
fn admin_has_every_permission_and_member_has_no_global_or_project_grants() {
    for perm in Permission::ALL {
        assert!(global_role_grants(GlobalRole::Admin, *perm), "admin: {perm}");
        assert!(!global_role_grants(GlobalRole::Member, *perm), "member: {perm}");
        assert!(
            !global_role_grants(GlobalRole::Auditor, *perm) || {
                match perm.scope() {
                    Scope::Global => perm.is_global_read(),
                    Scope::Project => read_project(*perm),
                }
            }
        );
        for role in ProjectRole::ALL {
            if perm.scope() == Scope::Global {
                assert!(!project_role_grants(role, *perm), "{role} must not grant global {perm}");
            }
        }
    }
}

#[test]
fn auditor_grants_are_read_only() {
    for perm in Permission::ALL {
        let granted = global_role_grants(GlobalRole::Auditor, *perm);
        match perm.scope() {
            Scope::Global => {
                assert_eq!(granted, perm.is_global_read(), "{perm}");
                assert_eq!(
                    granted,
                    !perm.as_str().ends_with(".manage") && !matches!(perm, Permission::SystemProjectsCreate),
                    "{perm}"
                );
            }
            Scope::Project => assert_eq!(granted, read_project(*perm), "{perm}"),
        }
        assert!(!granted || !perm.as_str().ends_with(".manage"));
    }
    for perm in Permission::ALL {
        if perm.scope() == Scope::Project {
            assert_eq!(project_role_grants(ProjectRole::Auditor, *perm), read_project(*perm), "{perm}");
            assert!(!project_role_grants(ProjectRole::Auditor, *perm) || perm.is_project_read());
        }
    }
}

#[test]
fn project_roles_are_nested_and_match_the_documented_matrix() {
    for perm in Permission::ALL {
        if perm.scope() != Scope::Project {
            continue;
        }
        let v = project_role_grants(ProjectRole::Viewer, *perm);
        let d = project_role_grants(ProjectRole::Developer, *perm);
        let o = project_role_grants(ProjectRole::Operator, *perm);
        let owner = project_role_grants(ProjectRole::Owner, *perm);
        assert!(!v || d, "viewer is included in developer: {perm}");
        assert!(!d || o, "developer is included in operator: {perm}");
        assert!(!o || owner, "operator is included in owner: {perm}");
    }
    let p = |x: Permission| project_role_grants(ProjectRole::Viewer, x);
    assert!(
        p(Permission::ProjectRead)
            && p(Permission::AgentRead)
            && p(Permission::TaskRead)
            && p(Permission::DeskRead)
            && p(Permission::NoteRead)
    );
    assert!(!p(Permission::AgentPause) && !p(Permission::TaskAdd) && !p(Permission::DeskAnswer));
    assert!(project_role_grants(ProjectRole::Developer, Permission::TaskAdd));
    assert!(project_role_grants(ProjectRole::Developer, Permission::AgentMessage));
    assert!(!project_role_grants(ProjectRole::Developer, Permission::AgentPause));
    assert!(project_role_grants(ProjectRole::Operator, Permission::AgentPause));
    assert!(project_role_grants(ProjectRole::Operator, Permission::DeskAnswer));
    assert!(!project_role_grants(ProjectRole::Operator, Permission::ProjectSpendApprove));
    assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectSpendApprove));
    assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectConfigure));
    assert!(!project_role_grants(ProjectRole::Owner, Permission::ProjectImport), "import stays admin-only in the MVP");
    assert!(project_role_grants(ProjectRole::Owner, Permission::ProjectLifecycleArchive));
    // Lease edits follow the task-write roles: developer and above, never read-only roles.
    assert!(project_role_grants(ProjectRole::Developer, Permission::TaskLease));
    assert!(project_role_grants(ProjectRole::Operator, Permission::TaskLease));
    assert!(project_role_grants(ProjectRole::Owner, Permission::TaskLease));
    assert!(!project_role_grants(ProjectRole::Viewer, Permission::TaskLease));
    assert!(!project_role_grants(ProjectRole::Auditor, Permission::TaskLease));
    assert_eq!(Permission::TaskLease.as_str(), "task.lease");
    // Retiring follows reassigning: developer and above, never read-only roles.
    assert!(project_role_grants(ProjectRole::Developer, Permission::TaskRetire));
    assert!(project_role_grants(ProjectRole::Operator, Permission::TaskRetire));
    assert!(project_role_grants(ProjectRole::Owner, Permission::TaskRetire));
    assert!(!project_role_grants(ProjectRole::Viewer, Permission::TaskRetire));
    assert!(!project_role_grants(ProjectRole::Auditor, Permission::TaskRetire));
    assert_eq!(Permission::TaskRetire.as_str(), "task.retire");
    assert_eq!(Permission::TaskRetire.scope(), Scope::Project);
    assert!(ROUTE_POLICY.iter().any(|r| r.method == "POST"
        && r.path == "/api/tasks/{id}/retire"
        && r.permission == Some(Permission::TaskRetire)));
    assert!(ROUTE_POLICY.iter().any(|r| r.method == "POST"
        && r.path == "/api/projects/{project}/tasks/{id}/retire"
        && r.permission == Some(Permission::TaskRetire)));
}

#[test]
fn the_route_policy_table_is_consistent() {
    for (i, row) in ROUTE_POLICY.iter().enumerate() {
        assert!(
            !ROUTE_POLICY[..i].iter().any(|r| r.method == row.method && r.path == row.path),
            "duplicate policy {} {}",
            row.method,
            row.path
        );
        assert!(["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&row.method), "{} {}", row.method, row.path);
        if let Some(permission) = row.permission {
            assert!(Permission::ALL.contains(&permission), "{}", row.path);
            assert!(global_role_grants(GlobalRole::Admin, permission), "admin reaches {}", row.path);
        }
    }
}
