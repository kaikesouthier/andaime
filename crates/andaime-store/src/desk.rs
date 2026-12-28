//! The owner's desk: cards that say in a few words what needs the owner, and the questions the
//! overseer asks the owner. A card is open until the owner answers it, or the rules in code
//! close it (what it covers is resolved, or a newer card replaces it). Cards survive a restart.
//!
//! The store keeps a card's options as JSON: what an option does is the controller's business.

use crate::query::{query_all, query_one, query_value};
use crate::{Sql, Store, StoreError, UnknownValue, json_column, now_ms};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// [`last_ok_call`]'s statement.
const LAST_OK_CALL: &str = "SELECT MAX(done_at) FROM execs WHERE requested_by = ?1 AND state = 'done'";

text_enum! {
    /// What a card asks of the owner.
    pub enum CardKind {
        /// A question with two or three options, one recommended.
        Decision = "decision",
        /// A headline and at most one short line: something the owner should know.
        Status = "status",
    }
}

text_enum! {
    /// Where a card stands.
    pub enum CardState {
        /// On the desk.
        Open = "open",
        /// The owner picked an option.
        Answered = "answered",
        /// The rules in code took it off: what it covers is resolved, or a newer card says it.
        Closed = "closed",
        /// Folded into another card, whose answer answers it too.
        Merged = "merged",
    }
}

text_enum! {
    /// The only matters a card may be about: what the owner alone decides. Everything else the
    /// machine resolves by itself and never reaches the desk.
    pub enum Matter {
        /// Spending: the budget, its cap, the account balance and its floor.
        Spend = "spend",
        /// The run's scope or goal, such as going past the stated milestone.
        Scope = "scope",
        /// Approvals only the owner gives: accounts, DNS, real payments, publishing, legal text,
        /// production machines, mail on port 25, research accounts.
        Approval = "approval",
        /// A security finding or a sandbox problem.
        Security = "security",
        /// A worker, machine or port that only the owner can provide or fix.
        Infrastructure = "infrastructure",
    }
}

impl Matter {
    /// Every matter, in the order the panel and the prompts list them.
    pub const ALL: [Self; 5] = [Self::Spend, Self::Scope, Self::Approval, Self::Security, Self::Infrastructure];
}

/// A card to put on the desk.
#[derive(Clone, Debug, PartialEq)]
pub struct NewCard {
    pub run_id: i64,
    pub kind: CardKind,
    pub matter: Matter,
    /// Who wrote it: `overseer` (its `ask_owner`), `desk` (the desk agent) or `rules`.
    pub source: String,
    /// The question, or the status headline.
    pub title: String,
    /// A status card's one short line; empty otherwise.
    pub line: String,
    /// The options, as the controller writes them (a JSON array).
    pub options: Value,
    /// Folded details.
    pub details: String,
    /// What waits on the answer, while the machine goes on with everything else.
    pub waiting: String,
    /// The attention items (event ids) the card covers: they fold under it.
    pub covers: Vec<i64>,
    /// The overseer's questions (card ids) this card answers; each is merged into it.
    pub asks: Vec<i64>,
}

/// A card as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct CardRow {
    pub id: i64,
    pub run_id: i64,
    pub kind: CardKind,
    pub matter: Matter,
    pub source: String,
    pub title: String,
    pub line: String,
    pub options: Value,
    pub details: String,
    pub waiting: String,
    pub covers: Vec<i64>,
    pub asks: Vec<i64>,
    pub state: CardState,
    pub created_at: i64,
    pub updated_at: i64,
    /// The option the owner picked.
    pub answer: Option<String>,
    pub answered_at: Option<i64>,
    /// Why the rules took it off, or which card it was merged into.
    pub closed_why: String,
}

/// Who answered a desk card, when attribution was recorded. Cards answered before schema v10
/// keep empty fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardAttribution {
    pub answered_by: Option<String>,
    pub answered_by_name: String,
    pub answered_role: String,
    pub answered_via: String,
}

/// An answer to record on an open card, with the acting user's attribution written in the same
/// atomic claim as the answer itself.
#[derive(Clone, Debug)]
pub struct CardAnswer<'a> {
    pub option: &'a str,
    /// The acting user id; `None` for an unattributed legacy answer.
    pub answered_by: Option<&'a str>,
    pub answered_by_name: &'a str,
    pub answered_role: &'a str,
    pub answered_via: &'a str,
}

/// What the rules in code need to tell a resolved attention item from one still open, read in
/// one go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttentionFacts {
    /// The run's agents: state, worker, task, and when their latest session started (0: none).
    pub agents: HashMap<String, AgentFact>,
    /// The run's tasks: state and when they last changed.
    pub tasks: HashMap<String, (crate::TaskState, i64)>,
    /// Per agent, when its latest successful call finished.
    pub last_ok_call: HashMap<String, i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentFact {
    pub state: crate::AgentState,
    pub worker_id: Option<String>,
    pub task_id: Option<String>,
    pub session_started: i64,
}

/// Most cards one run keeps open: past it the oldest open status card makes room.
pub const MAX_OPEN_CARDS: u32 = 64;

const CARD_COLS: &str = "id, run_id, kind, matter, source, title, line, options, details, waiting, covers, asks, \
                         state, created_at, updated_at, answer, answered_at, closed_why";

fn card_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CardRow> {
    Ok(CardRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        kind: r.get(2)?,
        matter: r.get(3)?,
        source: r.get(4)?,
        title: r.get(5)?,
        line: r.get(6)?,
        options: json_column(r, 7)?,
        details: r.get(8)?,
        waiting: r.get(9)?,
        covers: json_column(r, 10)?,
        asks: json_column(r, 11)?,
        state: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        answer: r.get(15)?,
        answered_at: r.get(16)?,
        closed_why: r.get(17)?,
    })
}

fn json(v: &impl serde::Serialize, what: &'static str) -> Result<String, StoreError> {
    serde_json::to_string(v).map_err(|_| StoreError::Encode(what))
}

impl Store {
    /// Puts a card on the desk and returns its id. The overseer's questions it answers (`asks`)
    /// are merged into it in the same write, if they are still open; any other is left alone.
    /// Past [`MAX_OPEN_CARDS`] open cards of the run, the oldest open status card is closed.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_card(&self, card: NewCard) -> Result<i64, StoreError> {
        let options = json(&card.options, "the card's options")?;
        let covers = json(&card.covers, "the card's covered items")?;
        let asks = json(&card.asks, "the card's questions")?;
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "INSERT INTO desk_cards (run_id, kind, matter, source, title, line, options, details, waiting,
                         covers, asks, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'open', ?12, ?12)",
                    params![
                        card.run_id,
                        card.kind,
                        card.matter,
                        card.source,
                        card.title,
                        card.line,
                        options,
                        card.details,
                        card.waiting,
                        covers,
                        asks,
                        now
                    ],
                )
                .ctx("insert a card")?;
                let id = c.last_insert_rowid();
                let why = format!("merged into D-{id}");
                for ask in &card.asks {
                    c.execute(
                        "UPDATE desk_cards SET state = 'merged', closed_why = ?3, updated_at = ?4
                         WHERE id = ?1 AND run_id = ?2 AND state = 'open' AND id <> ?5",
                        params![ask, card.run_id, why, now, id],
                    )
                    .ctx("merge a question into a card")?;
                }
                c.execute(
                    "UPDATE desk_cards SET state = 'closed', closed_why = 'too many cards', updated_at = ?3
                     WHERE id = (SELECT id FROM desk_cards WHERE run_id = ?1 AND state = 'open' AND kind = 'status'
                                 ORDER BY id LIMIT 1)
                       AND (SELECT COUNT(*) FROM desk_cards WHERE run_id = ?1 AND state = 'open') > ?2",
                    params![card.run_id, MAX_OPEN_CARDS, now],
                )
                .ctx("make room on the desk")?;
                Ok(id)
            })
            .await
    }

    /// A card, if there is one with that id.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn card(&self, id: i64) -> Result<Option<CardRow>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    &format!("SELECT {CARD_COLS} FROM desk_cards WHERE id = ?1"),
                    [id],
                    card_row,
                    "read a card",
                )
            })
            .await
    }

    /// The run's open cards, oldest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn open_cards(&self, run_id: i64) -> Result<Vec<CardRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {CARD_COLS} FROM desk_cards WHERE run_id = ?1 AND state = 'open' ORDER BY id"),
                    [run_id],
                    card_row,
                    ("prepare open cards", "list open cards"),
                )
            })
            .await
    }

    /// The attention items (event ids) covered by cards the owner answered or the rules closed
    /// or merged: those items are settled and stay off the attention list. An item of the machine is
    /// before every project's desk, and one answer of the owner settles it for all of them.
    ///
    /// # Errors
    /// The read failed.
    pub async fn settled_covers(&self, run_id: i64) -> Result<HashSet<i64>, StoreError> {
        let rows: Vec<String> = self
            .db
            .read(move |c| {
                query_all(
                    c,
                    "SELECT covers FROM desk_cards
                     WHERE state = 'answered' OR (run_id = ?1 AND state IN ('closed', 'merged'))",
                    [run_id],
                    |r| r.get(0),
                    ("prepare settled covers", "read settled covers"),
                )
            })
            .await?;
        Ok(rows.iter().filter_map(|raw| serde_json::from_str::<Vec<i64>>(raw).ok()).flatten().collect())
    }

    /// The run's newest cards in any state, newest first.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn recent_cards(&self, run_id: i64, limit: u32) -> Result<Vec<CardRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {CARD_COLS} FROM desk_cards WHERE run_id = ?1 ORDER BY id DESC LIMIT ?2"),
                    params![run_id, limit],
                    card_row,
                    ("prepare recent cards", "list recent cards"),
                )
            })
            .await
    }

    /// The cards merged into `id`: the overseer's questions its answer answers.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn merged_cards(&self, id: i64) -> Result<Vec<CardRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!(
                        "SELECT {CARD_COLS} FROM desk_cards WHERE state = 'merged' AND closed_why = ?1 ORDER BY id"
                    ),
                    [format!("merged into D-{id}")],
                    card_row,
                    ("prepare merged cards", "list merged cards"),
                )
            })
            .await
    }

    /// Records the owner's answer to an open card through the legacy single-owner path. It writes
    /// the owner attribution (`owner` / `Owner` / `owner` / `owner_token`) and returns false when
    /// the card is not open (it was answered already, or taken off), so an answer is recorded
    /// once.
    ///
    /// # Errors
    /// The write failed.
    pub async fn answer_card(&self, id: i64, option: &str) -> Result<bool, StoreError> {
        self.answer_card_as(
            id,
            CardAnswer {
                option,
                answered_by: Some("owner"),
                answered_by_name: "Owner",
                answered_role: "owner",
                answered_via: "owner_token",
            },
        )
        .await
    }

    /// Records an answer and its actor attribution on an open card in one atomic claim. Returns
    /// false when the card is not open (it was answered already, or taken off), so an answer is
    /// recorded once.
    ///
    /// # Errors
    /// The write failed.
    pub async fn answer_card_as(&self, id: i64, answer: CardAnswer<'_>) -> Result<bool, StoreError> {
        let option = answer.option.to_owned();
        let answered_by = answer.answered_by.map(str::to_owned);
        let answered_by_name = answer.answered_by_name.to_owned();
        let answered_role = answer.answered_role.to_owned();
        let answered_via = answer.answered_via.to_owned();
        self.db
            .write(move |c| {
                let now = now_ms();
                c.execute(
                    "UPDATE desk_cards
                     SET state = 'answered', answer = ?2, answered_at = ?3, updated_at = ?3,
                         answered_by = ?4, answered_by_name = ?5, answered_role = ?6, answered_via = ?7
                     WHERE id = ?1 AND state = 'open'",
                    params![id, option, now, answered_by, answered_by_name, answered_role, answered_via],
                )
                .ctx("answer a card")
                .map(|n| n > 0)
            })
            .await
    }

    /// The attribution recorded on a card, if the card exists.
    ///
    /// # Errors
    /// The read failed or the row is corrupt.
    pub async fn card_attribution(&self, id: i64) -> Result<Option<CardAttribution>, StoreError> {
        self.db
            .read(move |c| {
                query_one(
                    c,
                    "SELECT answered_by, COALESCE(answered_by_name, ''), COALESCE(answered_role, ''),
                            COALESCE(answered_via, '')
                     FROM desk_cards WHERE id = ?1",
                    [id],
                    |r| {
                        Ok(CardAttribution {
                            answered_by: r.get(0)?,
                            answered_by_name: r.get(1)?,
                            answered_role: r.get(2)?,
                            answered_via: r.get(3)?,
                        })
                    },
                    "read a card's attribution",
                )
            })
            .await
    }

    /// Puts an answered card back on the desk: what its answer does failed, so the owner can
    /// answer again. Returns whether it was answered.
    ///
    /// # Errors
    /// The write failed.
    pub async fn reopen_card(&self, id: i64) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE desk_cards
                     SET state = 'open', answer = NULL, answered_at = NULL, answered_by = NULL,
                         answered_by_name = '', answered_role = NULL, answered_via = NULL, updated_at = ?2
                     WHERE id = ?1 AND state = 'answered'",
                    params![id, now_ms()],
                )
                .ctx("reopen a card")
                .map(|n| n > 0)
            })
            .await
    }

    /// Takes an open card off the desk, saying why. Returns whether it was open.
    ///
    /// # Errors
    /// The write failed.
    pub async fn close_card(&self, id: i64, why: &str) -> Result<bool, StoreError> {
        let why = why.to_owned();
        self.db
            .write(move |c| {
                c.execute(
                    "UPDATE desk_cards SET state = 'closed', closed_why = ?2, updated_at = ?3
                     WHERE id = ?1 AND state = 'open'",
                    params![id, why, now_ms()],
                )
                .ctx("close a card")
                .map(|n| n > 0)
            })
            .await
    }

    /// What the rules in code read to tell which attention items are resolved, for the agents and
    /// tasks the items name: each agent of the run among `subjects` with its latest successful
    /// call, and each task among them or in one of those agents' hands. Every one is a few
    /// lookups by key; the run's other rows are not read.
    ///
    /// # Errors
    /// The read failed or a row is corrupt.
    pub async fn attention_facts(&self, run_id: i64, subjects: Vec<String>) -> Result<AttentionFacts, StoreError> {
        self.db
            .read(move |c| {
                let mut facts = AttentionFacts::default();
                for subject in subjects {
                    let Some(agent) = agent_fact(c, run_id, &subject)? else {
                        add_task_fact(c, run_id, subject, &mut facts)?;
                        continue;
                    };
                    if let Some(at) = last_ok_call(c, &subject)? {
                        facts.last_ok_call.insert(subject.clone(), at);
                    }
                    if let Some(task) = agent.task_id.clone() {
                        add_task_fact(c, run_id, task, &mut facts)?;
                    }
                    facts.agents.insert(subject, agent);
                }
                Ok(facts)
            })
            .await
    }
}

fn agent_fact(c: &Connection, run_id: i64, id: &str) -> Result<Option<AgentFact>, StoreError> {
    query_one(
        c,
        "SELECT a.state, a.worker_id, a.task_id,
                COALESCE((SELECT MAX(s.started_at) FROM agent_sessions s WHERE s.agent_id = a.id), 0)
         FROM agents a WHERE a.id = ?1 AND a.run_id = ?2",
        params![id, run_id],
        |r| Ok(AgentFact { state: r.get(0)?, worker_id: r.get(1)?, task_id: r.get(2)?, session_started: r.get(3)? }),
        "read an agent fact",
    )
}

/// When the agent's latest successful call finished: one step in the `execs_last_ok` index.
fn last_ok_call(c: &Connection, agent: &str) -> Result<Option<i64>, StoreError> {
    query_value(c, LAST_OK_CALL, [agent], |r| r.get(0), "read a call fact")
}

fn add_task_fact(c: &Connection, run_id: i64, id: String, facts: &mut AttentionFacts) -> Result<(), StoreError> {
    let fact = query_one(
        c,
        "SELECT state, updated_at FROM tasks WHERE id = ?1 AND run_id = ?2",
        params![id, run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
        "read a task fact",
    )?;
    if let Some(fact) = fact {
        facts.tasks.insert(id, fact);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;
    use crate::{AgentState, NewAgent};
    use serde_json::json;

    fn card(run_id: i64, kind: CardKind, title: &str) -> NewCard {
        NewCard {
            run_id,
            kind,
            matter: Matter::Spend,
            source: "desk".into(),
            title: title.into(),
            line: String::new(),
            options: json!([{"key": "a", "label": "Raise it"}]),
            details: String::new(),
            waiting: String::new(),
            covers: vec![3, 4],
            asks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_card_is_answered_once_and_leaves_the_desk() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let id = s.add_card(card(run, CardKind::Decision, "Raise the cap?")).await.unwrap();
        let open = s.open_cards(run).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].id, open[0].kind, open[0].matter), (id, CardKind::Decision, Matter::Spend));
        assert_eq!(open[0].covers, [3, 4]);
        assert_eq!(open[0].options[0]["label"], "Raise it");
        assert!(s.answer_card(id, "a").await.unwrap());
        assert!(!s.answer_card(id, "a").await.unwrap(), "a second answer is refused");
        assert!(!s.close_card(id, "late").await.unwrap());
        let row = s.card(id).await.unwrap().unwrap();
        assert_eq!((row.state, row.answer.as_deref()), (CardState::Answered, Some("a")));
        assert!(s.open_cards(run).await.unwrap().is_empty());
        assert!(s.card(id + 100).await.unwrap().is_none());
        assert!(s.reopen_card(id).await.unwrap(), "an answer whose action failed is taken back");
        assert!(!s.reopen_card(id).await.unwrap(), "only an answered card reopens");
        let row = s.card(id).await.unwrap().unwrap();
        assert_eq!((row.state, row.answer), (CardState::Open, None));
        assert!(s.answer_card(id, "b").await.unwrap());
    }

    #[tokio::test]
    async fn one_answer_settles_an_item_for_every_project() {
        let (_d, s) = store().await;
        let (one, two) = (s.current_run("one").await.unwrap().id, s.current_run("two").await.unwrap().id);
        let asked = s.add_card(card(one, CardKind::Decision, "Pay it?")).await.unwrap();
        let closed = NewCard { covers: vec![9], ..card(one, CardKind::Status, "Workers are away") };
        let closed = s.add_card(closed).await.unwrap();
        assert!(s.close_card(closed, "resolved").await.unwrap());
        assert!(s.settled_covers(two).await.unwrap().is_empty(), "nobody answered, and a closed card is its run's own");
        assert!(s.answer_card(asked, "a").await.unwrap());
        assert_eq!(s.settled_covers(two).await.unwrap(), HashSet::from([3, 4]));
        assert_eq!(s.settled_covers(one).await.unwrap(), HashSet::from([3, 4, 9]));
        assert!(s.reopen_card(asked).await.unwrap(), "its action failed");
        assert!(s.settled_covers(two).await.unwrap().is_empty(), "so it is open for all again");
    }

    #[tokio::test]
    async fn a_card_that_answers_questions_merges_them() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let ask = s.add_card(NewCard { source: "overseer".into(), ..card(run, CardKind::Decision, "Go past M0?") });
        let ask = ask.await.unwrap();
        let other = s.add_card(card(run, CardKind::Status, "Spend past target")).await.unwrap();
        let merged = NewCard { asks: vec![ask], ..card(run, CardKind::Decision, "Continue into M1?") };
        let id = s.add_card(merged).await.unwrap();
        let open: Vec<i64> = s.open_cards(run).await.unwrap().iter().map(|c| c.id).collect();
        assert_eq!(open, [other, id]);
        let folded = s.merged_cards(id).await.unwrap();
        assert_eq!(folded.len(), 1);
        let recent: Vec<i64> = s.recent_cards(run, 2).await.unwrap().iter().map(|c| c.id).collect();
        assert_eq!(recent, [id, other], "newest first, any state");
        assert_eq!((folded[0].id, folded[0].state), (ask, CardState::Merged));
        assert!(s.close_card(other, "resolved").await.unwrap());
        assert_eq!(s.card(other).await.unwrap().unwrap().closed_why, "resolved");
    }

    #[tokio::test]
    async fn the_desk_keeps_a_bounded_number_of_open_cards() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let first = s.add_card(card(run, CardKind::Status, "first")).await.unwrap();
        for i in 0..MAX_OPEN_CARDS {
            s.add_card(card(run, CardKind::Status, &format!("status {i}"))).await.unwrap();
        }
        let open = s.open_cards(run).await.unwrap();
        assert_eq!(open.len(), MAX_OPEN_CARDS as usize);
        assert!(open.iter().all(|c| c.id != first), "the oldest status card made room");
    }

    #[tokio::test]
    async fn card_answers_record_actor_attribution_and_reopen_clears_it() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let id = s.add_card(card(run, CardKind::Decision, "Raise the cap?")).await.unwrap();
        assert_eq!(s.card_attribution(id).await.unwrap().unwrap(), CardAttribution::default());
        assert!(
            s.answer_card_as(
                id,
                CardAnswer {
                    option: "a",
                    answered_by: Some("u-maya"),
                    answered_by_name: "Maya",
                    answered_role: "operator",
                    answered_via: "session",
                },
            )
            .await
            .unwrap()
        );
        let attribution = s.card_attribution(id).await.unwrap().unwrap();
        assert_eq!(attribution.answered_by.as_deref(), Some("u-maya"));
        assert_eq!(attribution.answered_by_name, "Maya");
        assert_eq!(attribution.answered_role, "operator");
        assert_eq!(attribution.answered_via, "session");
        assert!(s.reopen_card(id).await.unwrap());
        assert_eq!(s.card_attribution(id).await.unwrap().unwrap(), CardAttribution::default());
        assert!(s.card_attribution(id + 100).await.unwrap().is_none());

        // The legacy wrapper attributes the answer to the owner token.
        assert!(s.answer_card(id, "b").await.unwrap());
        let owner = s.card_attribution(id).await.unwrap().unwrap();
        assert_eq!(
            (owner.answered_by.as_deref(), owner.answered_by_name.as_str(), owner.answered_via.as_str()),
            (Some("owner"), "Owner", "owner_token")
        );
    }

    #[tokio::test]
    async fn attention_facts_read_agents_tasks_and_good_calls() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        s.upsert_agent(NewAgent { id: "builder-01".into(), run_id: run, cluster: "c".into(), role: "builder".into() })
            .await
            .unwrap();
        let facts = s.attention_facts(run, vec!["builder-01".into(), "T-404".into()]).await.unwrap();
        let agent = &facts.agents["builder-01"];
        assert_eq!((agent.state, agent.session_started), (AgentState::Idle, 0));
        assert!(facts.tasks.is_empty() && facts.last_ok_call.is_empty());
    }

    /// What is looked up for a subject is what a read of every agent, task and call of the run
    /// says about it, and the last good call is one step in its index.
    #[tokio::test]
    async fn attention_facts_by_subject_are_the_whole_runs_facts_about_it() {
        let (_d, s) = store().await;
        let run = s.current_run("demo").await.unwrap().id;
        let other = s.current_run("other").await.unwrap().id;
        s.db.write(move |c| {
            c.execute_batch(&format!(
                "INSERT INTO workers (id, seq, name, cert_fingerprint, token_id, enrolled_at) VALUES ('w-01', 1, 'n', 'f', 't', 1);
                 INSERT INTO tasks (id, run_id, cluster, title, state, updated_at) VALUES
                     ('T-001', {run}, 'c', 't', 'running', 10), ('T-002', {run}, 'c', 't', 'merged', 20),
                     ('T-003', {run}, 'c', 't', 'gate', 30), ('T-004', {other}, 'c', 't', 'running', 40);
                 INSERT INTO agents (id, run_id, cluster, role, state, updated_at, worker_id, task_id) VALUES
                     ('builder-01', {run}, 'c', 'builder', 'tool', 1, 'w-01', 'T-001'),
                     ('builder-02', {run}, 'c', 'builder', 'paused', 1, NULL, NULL),
                     ('builder-03', {run}, 'c', 'builder', 'idle', 1, NULL, 'T-404'),
                     ('builder-04', {other}, 'c', 'builder', 'tool', 1, 'w-01', 'T-004');
                 INSERT INTO agent_sessions (agent_id, session, kind, started_at) VALUES
                     ('builder-01', 1, 'task', 5), ('builder-01', 2, 'task', 15), ('builder-02', 1, 'task', 7);
                 INSERT INTO execs (id, worker_id, tool, input, timeout_secs, state, requested_by, created_at, done_at) VALUES
                     ('a', 'w-01', 'shell', '{{}}', 1, 'done', 'builder-01', 11, 12),
                     ('b', 'w-01', 'shell', '{{}}', 1, 'done', 'builder-01', 13, 14),
                     ('c', 'w-01', 'shell', '{{}}', 1, 'failed', 'builder-01', 15, 16),
                     ('d', 'w-01', 'shell', '{{}}', 1, 'sent', 'builder-02', 17, NULL),
                     ('e', 'w-01', 'shell', '{{}}', 1, 'done', 'gate', 18, 19);"
            ))
            .ctx("seed")
        })
        .await
        .unwrap();

        let whole =
            s.db.read(move |c| {
                let mut whole = AttentionFacts::default();
                let read = ("prepare", "read");
                let agents = query_all(
                    c,
                    "SELECT a.id, a.state, a.worker_id, a.task_id,
                            COALESCE((SELECT MAX(s.started_at) FROM agent_sessions s WHERE s.agent_id = a.id), 0)
                     FROM agents a WHERE a.run_id = ?1",
                    [run],
                    |r| {
                        let fact = AgentFact {
                            state: r.get(1)?,
                            worker_id: r.get(2)?,
                            task_id: r.get(3)?,
                            session_started: r.get(4)?,
                        };
                        Ok((r.get(0)?, fact))
                    },
                    read,
                )?;
                whole.agents = agents.into_iter().collect();
                let tasks = "SELECT id, state, updated_at FROM tasks WHERE run_id = ?1";
                whole.tasks = query_all(c, tasks, [run], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))), read)?
                    .into_iter()
                    .collect();
                let calls = "SELECT requested_by, MAX(done_at) FROM execs WHERE state = 'done' GROUP BY requested_by";
                whole.last_ok_call =
                    query_all(c, calls, [], |r| Ok((r.get(0)?, r.get(1)?)), read)?.into_iter().collect();
                Ok(whole)
            })
            .await
            .unwrap();
        for subject in
            ["builder-01", "builder-02", "builder-03", "builder-04", "T-001", "T-002", "T-003", "T-004", "w-01"]
        {
            let facts = s.attention_facts(run, vec![subject.into()]).await.unwrap();
            assert_eq!(facts.agents.get(subject), whole.agents.get(subject), "{subject}");
            let agent = whole.agents.get(subject);
            // Only an agent's own calls are asked about.
            let ok = agent.and_then(|_| whole.last_ok_call.get(subject));
            assert_eq!(facts.last_ok_call.get(subject), ok, "{subject}");
            for task in [Some(subject), agent.and_then(|a| a.task_id.as_deref())].into_iter().flatten() {
                assert_eq!(facts.tasks.get(task), whole.tasks.get(task), "{subject}: {task}");
            }
        }
        assert_eq!(whole.last_ok_call["builder-01"], 14);
        assert!(s.attention_facts(run, Vec::new()).await.unwrap().agents.is_empty(), "nothing else is read");

        let plan: Vec<String> =
            s.db.read(|c| {
                query_all(
                    c,
                    &format!("EXPLAIN QUERY PLAN {LAST_OK_CALL}"),
                    ["builder-01"],
                    |r| r.get(3),
                    ("prepare a plan", "read a plan"),
                )
            })
            .await
            .unwrap();
        assert!(plan.iter().any(|l| l.contains("COVERING INDEX execs_last_ok (requested_by=?)")), "{plan:?}");
    }
}
