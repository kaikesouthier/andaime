//! Events: what happened, for the panel's "Needs you" list and activity feeds.

use crate::query::query_all;
use crate::{Level, Sql, Store, StoreError, now_ms};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    pub at: i64,
    pub level: Level,
    /// What area it concerns: `enroll`, `worker`, `exec`, …
    pub kind: String,
    /// What it is about, such as a worker id.
    pub subject: String,
    pub title: String,
    pub detail: String,
    /// The panel page to open for it.
    pub link: String,
    /// The run it is news of; `None` when it is about the whole controller, or from before events
    /// said so and not certain.
    #[serde(skip)]
    pub run_id: Option<i64>,
}

/// An event to record.
#[derive(Clone, Debug)]
pub struct NewEvent {
    pub level: Level,
    pub kind: &'static str,
    pub subject: String,
    pub title: String,
    pub detail: String,
    pub link: &'static str,
}

/// What [`event_row`] reads.
pub(crate) const EVENT_COLS: &str = "id, at, level, kind, subject, title, detail, link, run_id";

/// The newest `?1` events that meet `cond`, newest first: of every run, or of `run` and of none.
/// Those two are read apart, each from the end of the index `by`: a quiet run beside a busy one
/// would else read through all of the other's. The index is named because the planner goes by how
/// the rows lay when it last counted them, and shifts to the whole table where most had no run.
fn newest(run: Option<i64>, by: &str, cond: &str) -> String {
    let Some(run) = run else {
        return format!("SELECT {EVENT_COLS} FROM events WHERE {cond} ORDER BY id DESC LIMIT ?1");
    };
    let of = |whose: &str| {
        format!(
            "SELECT * FROM (SELECT {EVENT_COLS} FROM events INDEXED BY {by} WHERE {whose} AND {cond} ORDER BY id DESC LIMIT ?1)"
        )
    };
    format!(
        "SELECT * FROM ({} UNION ALL {}) ORDER BY id DESC LIMIT ?1",
        of(&format!("run_id = {run}")),
        of("run_id IS NULL")
    )
}

impl Store {
    /// Records an event and returns its id. It is the news of the run this handle is for
    /// ([`Store::for_run`]).
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_event(&self, event: NewEvent) -> Result<i64, StoreError> {
        let run = self.run;
        self.db
            .write(move |c| {
                c.execute(
                    "INSERT INTO events (at, level, kind, subject, title, detail, link, run_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        now_ms(),
                        event.level,
                        event.kind,
                        event.subject,
                        event.title,
                        event.detail,
                        event.link,
                        run
                    ],
                )
                .ctx("insert an event")?;
                Ok(c.last_insert_rowid())
            })
            .await
    }

    /// The latest events, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn recent_events(&self, limit: u32) -> Result<Vec<EventRow>, StoreError> {
        let sql = newest(self.run, "events_by_run", "TRUE");
        self.db.read(move |c| query_all(c, &sql, [limit], event_row, ("prepare events", "list events"))).await
    }

    /// The latest events above [`Level::Info`], newest first: what the panel lists under "Needs
    /// attention". Info events (a worker came online, a token was made) are routine and only appear
    /// in the activity feed.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn notable_events(&self, limit: u32) -> Result<Vec<EventRow>, StoreError> {
        // `level <> 'info'` as written, so a partial index serves the order.
        let sql = newest(self.run, "events_notable_by_run", "level <> 'info'");
        self.db.read(move |c| query_all(c, &sql, [limit], event_row, ("prepare notable events", "list events"))).await
    }

    /// [`Store::notable_events`] without those of `kind`: for an alarm the panel shows from live
    /// state while it lasts instead.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn notable_events_except(&self, kind: &str, limit: u32) -> Result<Vec<EventRow>, StoreError> {
        let kind = kind.to_owned();
        let sql = newest(self.run, "events_notable_by_run", "level <> 'info' AND kind <> ?2");
        self.db
            .read(move |c| {
                query_all(c, &sql, params![limit, kind], event_row, ("prepare notable events", "list events"))
            })
            .await
    }

    /// [`Store::notable_events`] of these kinds only: what the desk's rules read apart, so a
    /// burst of other events never hides them.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn notable_events_of(&self, kinds: Vec<String>, limit: u32) -> Result<Vec<EventRow>, StoreError> {
        let kinds = serde_json::to_string(&kinds).map_err(|_| StoreError::Encode("the event kinds"))?;
        // Each kind from its own end of the index. The planner takes the index without the kinds: it
        // then reads every notable event of the run, 75,000 at one, for the few that are asked for.
        let (by, whose) = match self.run {
            Some(run) => ("events_notable_by_run_kind", vec![format!("run_id = {run}"), "run_id IS NULL".to_owned()]),
            None => ("events_notable_by_kind", vec!["TRUE".to_owned()]),
        };
        let of = |whose: &String| {
            format!(
                "SELECT e.id FROM json_each(?2) AS k CROSS JOIN events AS e INDEXED BY {by}
                 WHERE {whose} AND e.kind = k.value AND e.level <> 'info'"
            )
        };
        let ids = whose.iter().map(of).collect::<Vec<_>>().join(" UNION ALL ");
        let sql = format!(
            "SELECT {EVENT_COLS} FROM events WHERE id IN (SELECT id FROM ({ids}) ORDER BY id DESC LIMIT ?1)
             ORDER BY id DESC"
        );
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &sql,
                    params![limit, kinds],
                    event_row,
                    ("prepare notable events of kinds", "list events of kinds"),
                )
            })
            .await
    }

    /// How many events of `kind` were recorded since `since_ms`, by level.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn event_counts(&self, kind: &str, since_ms: i64) -> Result<Vec<(Level, u32)>, StoreError> {
        let kind = kind.to_owned();
        let whose = self.whose();
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT level, COUNT(*) FROM events WHERE kind = ?1 AND at >= ?2{whose}
                         GROUP BY level ORDER BY level"
                    ),
                    params![kind, since_ms],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    ("prepare event counts", "count events"),
                )
            })
            .await
    }
}

/// An event read back from [`EVENT_COLS`].
pub(crate) fn event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        id: r.get(0)?,
        at: r.get(1)?,
        level: r.get(2)?,
        kind: r.get(3)?,
        subject: r.get(4)?,
        title: r.get(5)?,
        detail: r.get(6)?,
        link: r.get(7)?,
        run_id: r.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    fn event(title: &str) -> NewEvent {
        at(Level::Warn, title)
    }

    fn at(level: Level, title: &str) -> NewEvent {
        NewEvent {
            level,
            kind: "worker",
            subject: "w-01".into(),
            title: title.into(),
            detail: String::new(),
            link: "fleet",
        }
    }

    /// What a run records is its own, and it reads its own and what is about the whole controller.
    #[tokio::test]
    async fn a_runs_store_records_and_reads_its_own_events_and_the_shared_ones() {
        let (_d, s) = store().await;
        let one = s.for_run(s.current_run("one").await.unwrap().id);
        let two = s.for_run(s.current_run("two").await.unwrap().id);
        one.add_event(event("of one")).await.unwrap();
        s.add_event(event("shared")).await.unwrap();
        for _ in 0..20 {
            two.add_event(event("of two")).await.unwrap();
        }
        let titles = |rows: Vec<EventRow>| rows.into_iter().map(|e| e.title).collect::<Vec<_>>();
        let ours = ["shared", "of one"];
        assert_eq!(titles(one.recent_events(10).await.unwrap()), ours, "however much the other says");
        assert_eq!(titles(one.recent_events(1).await.unwrap()), ["shared"]);
        assert_eq!(titles(one.notable_events(10).await.unwrap()), ours);
        assert_eq!(titles(one.notable_events_except("task", 10).await.unwrap()), ours);
        assert_eq!(titles(one.notable_events_of(vec!["worker".into()], 10).await.unwrap()), ours);
        assert_eq!(titles(one.events_titled("worker", 0, "of", 10).await.unwrap()), ["of one"]);
        assert_eq!(titles(one.subject_events("w-01", 10).await.unwrap()), ["of one", "shared"]);
        assert_eq!(one.notable_events_titled("worker", 0, "of").await.unwrap(), 1);
        assert_eq!(one.event_counts("worker", 0).await.unwrap(), [(Level::Warn, 2)]);
        assert_eq!(s.event_counts("worker", 0).await.unwrap(), [(Level::Warn, 22)], "the controller sees all");
        assert_eq!(titles(s.for_run(None).recent_events(30).await.unwrap()).len(), 22);
    }

    #[tokio::test]
    async fn events_come_back_newest_first_and_are_pruned() {
        let (_d, s) = store().await;
        s.add_event(event("first")).await.unwrap();
        s.add_event(event("second")).await.unwrap();
        let titles: Vec<_> = s.recent_events(10).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles, ["second", "first"]);
        assert_eq!(s.recent_events(10).await.unwrap()[0].level, Level::Warn);
        let pruned = s.prune(now_ms() + 1).await.unwrap();
        assert_eq!(pruned.events, 2);
        assert!(s.recent_events(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_events_above_info_need_attention() {
        let (_d, s) = store().await;
        for (level, title) in [(Level::Bad, "bad"), (Level::Info, "info"), (Level::Note, "note"), (Level::Warn, "warn")]
        {
            s.add_event(at(level, title)).await.unwrap();
        }
        let titles: Vec<_> = s.notable_events(10).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles, ["warn", "note", "bad"]);
        assert_eq!(s.notable_events(1).await.unwrap().len(), 1);
        assert_eq!(s.recent_events(10).await.unwrap().len(), 4);
        s.add_event(NewEvent { kind: "balance", ..at(Level::Warn, "low") }).await.unwrap();
        let titles: Vec<_> =
            s.notable_events_except("balance", 10).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles, ["warn", "note", "bad"], "the balance alarm is left out");
        assert_eq!(s.notable_events_except("balance", 2).await.unwrap().len(), 2);
        assert_eq!(s.notable_events(10).await.unwrap()[0].title, "low");
        let kinds = vec!["balance".to_owned(), "budget".to_owned()];
        let titles: Vec<_> = s.notable_events_of(kinds, 10).await.unwrap().into_iter().map(|e| e.title).collect();
        assert_eq!(titles, ["low"], "only those kinds, above info");
    }

    #[tokio::test]
    async fn events_of_one_kind_are_counted_by_level() {
        let (_d, s) = store().await;
        for level in [Level::Warn, Level::Info, Level::Warn] {
            s.add_event(NewEvent { kind: "watch", ..at(level, "judged") }).await.unwrap();
        }
        s.add_event(at(Level::Warn, "another kind")).await.unwrap();
        assert_eq!(s.event_counts("watch", 0).await.unwrap(), [(Level::Info, 1), (Level::Warn, 2)]);
        assert!(s.event_counts("watch", now_ms() + 1000).await.unwrap().is_empty());
        assert!(s.event_counts("nothing", 0).await.unwrap().is_empty());
    }
}
