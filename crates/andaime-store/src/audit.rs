//! The append-only audit log: who did what, where, and how it ended. Rows are never updated or
//! deleted by the store API. Details are bounded so growth stays predictable, and callers must
//! never put secrets, passwords or tokens in them.

use crate::query::query_all;
use crate::{AuditActorKind, AuditOutcome, Sql, Store, StoreError, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// The most detail text one audit row keeps, in bytes.
pub const MAX_AUDIT_DETAIL: usize = 4 * 1024;

/// An audit row to append. `Default` gives a system actor with an empty detail and `ok` outcome.
#[derive(Clone, Debug, Default)]
pub struct NewAudit<'a> {
    /// When the action happened; `None` uses the current time.
    pub at: Option<i64>,
    pub actor_user_id: Option<&'a str>,
    pub actor_kind: AuditActorKind,
    pub actor_name: &'a str,
    pub actor_role: &'a str,
    pub actor_via: &'a str,
    pub project_id: Option<&'a str>,
    pub action: &'a str,
    pub target: &'a str,
    pub outcome: AuditOutcome,
    pub detail: &'a str,
    pub request_id: &'a str,
    pub peer_ip: &'a str,
}

/// A stored audit row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRow {
    pub id: i64,
    pub at: i64,
    pub actor_user_id: Option<String>,
    pub actor_kind: AuditActorKind,
    pub actor_name: String,
    pub actor_role: String,
    pub actor_via: String,
    pub project_id: Option<String>,
    pub action: String,
    pub target: String,
    pub outcome: AuditOutcome,
    pub detail: String,
    pub request_id: String,
    pub peer_ip: String,
}

/// Filters for reading the audit log. Every `None` filter matches everything.
#[derive(Clone, Debug, Default)]
pub struct AuditFilter<'a> {
    pub project_id: Option<&'a str>,
    pub actor_user_id: Option<&'a str>,
    pub action: Option<&'a str>,
    /// Only rows with an id strictly below this cursor.
    pub before_id: Option<i64>,
    /// Maximum rows returned; 0 uses [`AuditFilter::DEFAULT_LIMIT`].
    pub limit: u32,
}

impl AuditFilter<'_> {
    pub const DEFAULT_LIMIT: u32 = 50;
    /// The largest page the store returns, however big a limit the caller passes.
    pub const MAX_LIMIT: u32 = 500;
}

const AUDIT_COLS: &str = "id, at, actor_user_id, actor_kind, actor_name, actor_role, actor_via, project_id, \
                          action, target, outcome, detail, request_id, peer_ip";

fn audit_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRow> {
    Ok(AuditRow {
        id: r.get(0)?,
        at: r.get(1)?,
        actor_user_id: r.get(2)?,
        actor_kind: r.get(3)?,
        actor_name: r.get(4)?,
        actor_role: r.get(5)?,
        actor_via: r.get(6)?,
        project_id: r.get(7)?,
        action: r.get(8)?,
        target: r.get(9)?,
        outcome: r.get(10)?,
        detail: r.get(11)?,
        request_id: r.get(12)?,
        peer_ip: r.get(13)?,
    })
}

/// Bounds detail to [`MAX_AUDIT_DETAIL`] bytes without splitting a UTF-8 character.
fn cap_detail(detail: &str) -> String {
    if detail.len() <= MAX_AUDIT_DETAIL {
        return detail.to_owned();
    }
    let mut out = String::new();
    for ch in detail.chars() {
        if out.len() + ch.len_utf8() > MAX_AUDIT_DETAIL {
            break;
        }
        out.push(ch);
    }
    out
}

impl Store {
    /// Appends an audit row and returns its id. Ids increase strictly, so reading newest first is
    /// a stable order of events.
    ///
    /// # Errors
    /// The write failed.
    pub async fn append_audit(&self, entry: NewAudit<'_>) -> Result<i64, StoreError> {
        let at = entry.at.unwrap_or_else(now_ms);
        let actor_user_id = entry.actor_user_id.map(str::to_owned);
        let actor_kind = entry.actor_kind;
        let actor_name = entry.actor_name.to_owned();
        let actor_role = entry.actor_role.to_owned();
        let actor_via = entry.actor_via.to_owned();
        let project_id = entry.project_id.map(str::to_owned);
        let action = entry.action.to_owned();
        let target = entry.target.to_owned();
        let outcome = entry.outcome;
        let detail = cap_detail(entry.detail);
        let request_id = entry.request_id.to_owned();
        let peer_ip = entry.peer_ip.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO audit_log (at, actor_user_id, actor_kind, actor_name, actor_role, actor_via,
                                            project_id, action, target, outcome, detail, request_id, peer_ip)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        at,
                        actor_user_id,
                        actor_kind,
                        actor_name,
                        actor_role,
                        actor_via,
                        project_id,
                        action,
                        target,
                        outcome,
                        detail,
                        request_id,
                        peer_ip
                    ],
                )
                .ctx("append an audit row")?;
                Ok(c.last_insert_rowid())
            })
            .await
    }

    /// The newest audit rows, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn audit_recent(&self, limit: u32) -> Result<Vec<AuditRow>, StoreError> {
        self.audit_filtered(AuditFilter { limit, ..AuditFilter::default() }).await
    }

    /// One project's newest audit rows, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn audit_for_project(&self, project_id: &str, limit: u32) -> Result<Vec<AuditRow>, StoreError> {
        let project_id = project_id.to_owned();
        self.audit_filtered(AuditFilter { project_id: Some(&project_id), limit, ..AuditFilter::default() }).await
    }

    /// Audit rows matching `filter`, newest first, bounded to at most
    /// [`AuditFilter::MAX_LIMIT`] rows.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn audit_filtered(&self, filter: AuditFilter<'_>) -> Result<Vec<AuditRow>, StoreError> {
        let limit =
            if filter.limit == 0 { AuditFilter::DEFAULT_LIMIT } else { filter.limit }.min(AuditFilter::MAX_LIMIT);
        let project_id = filter.project_id.map(str::to_owned);
        let actor_user_id = filter.actor_user_id.map(str::to_owned);
        let action = filter.action.map(str::to_owned);
        let before_id = filter.before_id;
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {AUDIT_COLS} FROM audit_log
                         WHERE (?1 IS NULL OR project_id = ?1)
                           AND (?2 IS NULL OR actor_user_id = ?2)
                           AND (?3 IS NULL OR action = ?3)
                           AND (?4 IS NULL OR id < ?4)
                         ORDER BY id DESC LIMIT ?5"
                    ),
                    params![project_id, actor_user_id, action, before_id, limit],
                    audit_from_row,
                    ("prepare the audit log", "list audit rows"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    fn entry<'a>(actor: Option<&'a str>, project: Option<&'a str>, action: &'a str, detail: &'a str) -> NewAudit<'a> {
        NewAudit {
            at: Some(100),
            actor_user_id: actor,
            actor_kind: if actor.is_some() { AuditActorKind::User } else { AuditActorKind::System },
            actor_name: "Alice",
            actor_role: "operator",
            actor_via: "session",
            project_id: project,
            action,
            target: "D-1",
            outcome: AuditOutcome::Ok,
            detail,
            request_id: "req-1",
            peer_ip: "127.0.0.1",
        }
    }

    #[tokio::test]
    async fn audit_rows_append_in_order_and_filter() {
        let (_d, s) = store().await;
        let first = s
            .append_audit(entry(Some("u-alice"), Some("linkshort"), "desk.answer", r#"{"option":"a"}"#))
            .await
            .unwrap();
        let second = s.append_audit(entry(Some("u-bob"), Some("linkshort"), "run.pause", "")).await.unwrap();
        let third = s.append_audit(entry(None, None, "auth.login", r#"{"ok":true}"#)).await.unwrap();
        assert!(first < second && second < third, "ids increase");

        let recent = s.audit_recent(10).await.unwrap();
        assert_eq!(recent.iter().map(|r| r.id).collect::<Vec<_>>(), [third, second, first], "newest first");
        assert_eq!((recent[2].action.as_str(), recent[2].detail.as_str()), ("desk.answer", r#"{"option":"a"}"#));
        assert_eq!(recent[0].actor_kind, AuditActorKind::System);
        assert_eq!(recent[2].actor_user_id.as_deref(), Some("u-alice"));

        let project: Vec<i64> = s.audit_for_project("linkshort", 10).await.unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(project, [second, first]);
        assert!(s.audit_for_project("other", 10).await.unwrap().is_empty());

        let by_actor =
            s.audit_filtered(AuditFilter { actor_user_id: Some("u-bob"), ..AuditFilter::default() }).await.unwrap();
        assert_eq!(by_actor.iter().map(|r| r.id).collect::<Vec<_>>(), [second]);
        let by_action =
            s.audit_filtered(AuditFilter { action: Some("desk.answer"), ..AuditFilter::default() }).await.unwrap();
        assert_eq!(by_action.iter().map(|r| r.id).collect::<Vec<_>>(), [first]);
        let before = s
            .audit_filtered(AuditFilter { before_id: Some(second), limit: 10, ..AuditFilter::default() })
            .await
            .unwrap();
        assert_eq!(before.iter().map(|r| r.id).collect::<Vec<_>>(), [first]);
        assert_eq!(s.audit_recent(0).await.unwrap().len(), 3, "0 uses the default limit");
    }

    #[tokio::test]
    async fn audit_details_are_bounded_without_breaking_utf8() {
        let (_d, s) = store().await;
        let long = "é".repeat(MAX_AUDIT_DETAIL);
        let id = s.append_audit(entry(None, None, "test.long", &long)).await.unwrap();
        let rows = s.audit_recent(1).await.unwrap();
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].detail.len(), MAX_AUDIT_DETAIL, "two-byte characters fit in a 4 KiB cap");
        assert!(rows[0].detail.chars().all(|c| c == 'é'));
    }
}
