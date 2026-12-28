//! Project memberships: which user holds which role in which project. One role per user per
//! project; the global admin role bypasses membership checks in the controller.

use crate::query::{query_all, query_one};
use crate::{ProjectRole, Sql, Store, StoreError, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// One membership row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRow {
    pub project_id: String,
    pub user_id: String,
    pub role: ProjectRole,
    pub invited_by: String,
    pub created_at: i64,
    pub updated_at: i64,
}

const MEMBER_COLS: &str = "project_id, user_id, role, invited_by, created_at, updated_at";

fn member_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MemberRow> {
    Ok(MemberRow {
        project_id: r.get(0)?,
        user_id: r.get(1)?,
        role: r.get(2)?,
        invited_by: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

impl Store {
    /// Adds a member or replaces their role. The `(project_id, user_id)` pair is unique: a second
    /// call updates the role and keeps `created_at` and `invited_by` unchanged. Returns the row.
    ///
    /// # Errors
    /// The user does not exist, or the write failed.
    pub async fn set_member(
        &self,
        project_id: &str,
        user_id: &str,
        role: ProjectRole,
        invited_by: &str,
    ) -> Result<MemberRow, StoreError> {
        let (project_id, user_id, invited_by) = (project_id.to_owned(), user_id.to_owned(), invited_by.to_owned());
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT INTO project_members (project_id, user_id, role, invited_by, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                     ON CONFLICT (project_id, user_id) DO UPDATE SET
                         role = excluded.role,
                         updated_at = excluded.updated_at",
                    params![project_id, user_id, role, invited_by, now],
                )
                .ctx("set a project member")?;
                let row = query_one(
                    c,
                    &format!("SELECT {MEMBER_COLS} FROM project_members WHERE project_id = ?1 AND user_id = ?2"),
                    params![project_id, user_id],
                    member_from_row,
                    "read a project member",
                )?;
                row.ok_or(StoreError::Refused("the project member could not be read back"))
            })
            .await
    }

    /// Updates an existing member's role, leaving `created_at` and `invited_by` alone. Returns
    /// `false` when the user is not a member of that project.
    ///
    /// # Errors
    /// The write failed.
    pub async fn update_member_role(
        &self,
        project_id: &str,
        user_id: &str,
        role: ProjectRole,
    ) -> Result<bool, StoreError> {
        let (project_id, user_id) = (project_id.to_owned(), user_id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE project_members SET role = ?3, updated_at = ?4 WHERE project_id = ?1 AND user_id = ?2",
                    params![project_id, user_id, role, now_ms()],
                )
                .ctx("update a project member's role")
                .map(|n| n > 0)
            })
            .await
    }

    /// A user's role in one project, if they are a member.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn project_role(&self, project_id: &str, user_id: &str) -> Result<Option<ProjectRole>, StoreError> {
        let (project_id, user_id) = (project_id.to_owned(), user_id.to_owned());
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT role FROM project_members WHERE project_id = ?1 AND user_id = ?2",
                    params![project_id, user_id],
                    |r| r.get(0),
                    "read a project role",
                )
            })
            .await
    }

    /// One project's members, ordered by user id.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn project_members(&self, project_id: &str) -> Result<Vec<MemberRow>, StoreError> {
        let project_id = project_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {MEMBER_COLS} FROM project_members WHERE project_id = ?1 ORDER BY user_id"),
                    [project_id],
                    member_from_row,
                    ("prepare project members", "list project members"),
                )
            })
            .await
    }

    /// Every membership of one user, ordered by project id.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn memberships(&self, user_id: &str) -> Result<Vec<MemberRow>, StoreError> {
        let user_id = user_id.to_owned();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {MEMBER_COLS} FROM project_members WHERE user_id = ?1 ORDER BY project_id"),
                    [user_id],
                    member_from_row,
                    ("prepare memberships", "list memberships"),
                )
            })
            .await
    }

    /// Removes a member from a project. Returns whether there was such a membership.
    ///
    /// # Errors
    /// The write failed.
    pub async fn remove_member(&self, project_id: &str, user_id: &str) -> Result<bool, StoreError> {
        let (project_id, user_id) = (project_id.to_owned(), user_id.to_owned());
        self.db
            .write(move |c| {
                c.execute(
                    "DELETE FROM project_members WHERE project_id = ?1 AND user_id = ?2",
                    params![project_id, user_id],
                )
                .ctx("remove a project member")
                .map(|n| n > 0)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{GlobalRole, NewUser};

    async fn user(s: &Store, id: &str) {
        s.create_user(NewUser {
            id,
            username: id,
            display_name: id,
            email: None,
            global_role: GlobalRole::Member,
            metadata: "{}",
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn memberships_are_unique_and_roles_can_be_changed_and_removed() {
        let (_d, s) = store().await;
        user(&s, "alice").await;
        user(&s, "bob").await;
        let first = s.set_member("linkshort", "alice", ProjectRole::Viewer, "owner").await.unwrap();
        assert_eq!(first.role, ProjectRole::Viewer);
        let second = s.set_member("linkshort", "alice", ProjectRole::Operator, "owner").await.unwrap();
        assert_eq!(second.role, ProjectRole::Operator);
        assert_eq!(second.created_at, first.created_at, "one membership per project and user");
        assert_eq!(s.project_members("linkshort").await.unwrap().len(), 1);
        assert_eq!(s.project_role("linkshort", "alice").await.unwrap(), Some(ProjectRole::Operator));
        assert_eq!(s.project_role("linkshort", "bob").await.unwrap(), None);

        assert!(s.update_member_role("linkshort", "alice", ProjectRole::Developer).await.unwrap());
        assert!(!s.update_member_role("linkshort", "bob", ProjectRole::Developer).await.unwrap());
        assert_eq!(s.project_role("linkshort", "alice").await.unwrap(), Some(ProjectRole::Developer));

        s.set_member("hostforge", "alice", ProjectRole::Owner, "owner").await.unwrap();
        s.set_member("linkshort", "bob", ProjectRole::Viewer, "alice").await.unwrap();
        let roles: Vec<(String, ProjectRole)> =
            s.memberships("alice").await.unwrap().into_iter().map(|m| (m.project_id, m.role)).collect();
        assert_eq!(roles, [("hostforge".into(), ProjectRole::Owner), ("linkshort".into(), ProjectRole::Developer)]);

        assert!(s.remove_member("linkshort", "alice").await.unwrap());
        assert!(!s.remove_member("linkshort", "alice").await.unwrap());
        assert_eq!(s.project_role("linkshort", "alice").await.unwrap(), None);
        assert_eq!(s.memberships("alice").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_membership_needs_an_existing_user() {
        let (_d, s) = store().await;
        let err = s.set_member("linkshort", "nobody", ProjectRole::Viewer, "owner").await;
        assert!(err.is_err(), "the user_id foreign key holds");
    }
}
