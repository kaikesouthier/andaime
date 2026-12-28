//! Shared notes: short facts agents leave for each other, found again by full-text search
//! (SQLite FTS5) for the task packets of later tasks.
//!
//! Every note shares some word with every task, so a match says nothing by itself. A note is
//! given to a task only if it fits ([`Store::notes_for`]): it names a file of the task, or was left
//! by a task this one builds on, or shares enough words with it that few other notes have.

use crate::lease::literal_prefix;
use crate::query::{query_all, query_value};
use crate::{Sql, Store, StoreError, now_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::HashSet;

/// The most words of a task's title that are looked up.
const TITLE_WORDS: usize = 12;
/// The most words of its other text that are counted, and how many of them are looked up: those
/// that the fewest notes have.
const TEXT_WORDS: usize = 200;
const TELLING_WORDS: usize = 16;
/// The most files of a task that are looked for in the notes.
const MAX_PLACES: usize = 24;
/// The best matches of the full-text search that are weighed.
const CANDIDATES: u32 = 100;
/// What a note needs to fit a task. A word both have counts 1 if no other note has it and next to
/// nothing if all have; twice if it is in the task's title, and twice again if it is in the note's.
/// So one rare word in both titles is enough, and so are three rare words of the task's text, but
/// no number of words such as `page` and `test`.
const FITS: f64 = 2.5;
/// Words too common to say what a note is about.
const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "are", "was", "not", "but", "its", "you", "your",
    "all", "any", "can", "has", "have", "use", "when", "then", "than", "them", "they", "each", "make", "must",
];

/// One shared note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRow {
    pub id: i64,
    pub run_id: i64,
    pub at: i64,
    pub agent_id: String,
    pub task_id: Option<String>,
    pub title: String,
    pub body: String,
}

/// A note to add.
#[derive(Clone, Debug, Default)]
pub struct NewNote {
    pub run_id: i64,
    pub agent_id: String,
    pub task_id: Option<String>,
    pub title: String,
    pub body: String,
}

/// What a task is about, to find the notes that fit it.
#[derive(Clone, Debug, Default)]
pub struct NotesFor {
    pub run_id: i64,
    pub title: String,
    /// What else says what it is about: its description and its contract.
    pub text: String,
    /// The files it is expected to change, as globs.
    pub files: Vec<String>,
    /// The tasks it builds on, and itself: an agent before this one may have left notes for it.
    pub tasks: Vec<String>,
}

const NOTE_COLS: &str = "n.id, n.run_id, n.at, n.agent_id, n.task_id, n.title, n.body";

fn note_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NoteRow> {
    Ok(NoteRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        at: r.get(2)?,
        agent_id: r.get(3)?,
        task_id: r.get(4)?,
        title: r.get(5)?,
        body: r.get(6)?,
    })
}

/// The distinct words of `text` worth looking up, in small letters.
fn words(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| !STOP_WORDS.contains(&w.as_str()) && seen.insert(w.clone()))
        .collect()
}

/// `text` as one FTS5 phrase: nothing in it is read as query syntax.
fn phrase(text: &str) -> String {
    format!("\"{}\"", text.replace('"', " "))
}

/// The files and folders `about` names, as a note would name them: those it is expected to change,
/// and the paths in its text, but no addresses and nothing like `and/or`.
fn places(about: &NotesFor) -> Vec<String> {
    let quoted = |c: char| c.is_whitespace() || "`'\"()<>,;".contains(c);
    let named = about.text.split(quoted).map(|t| t.trim_end_matches(['.', ':'])).filter(|t| {
        let last = t.rsplit('/').next().unwrap_or_default();
        !t.contains("://") && t.contains('/') && (last.is_empty() || last.contains('.'))
    });
    let mut places: Vec<String> = Vec::new();
    for glob in about.files.iter().map(String::as_str).chain(named) {
        let path = literal_prefix(glob);
        let last = path.rsplit('/').next().unwrap_or_default();
        let whole = path.len() == glob.trim().trim_start_matches("./").len() && last.contains('.');
        // Of `src/links/st*.py` the folder is what a note can name.
        let path = if whole { path } else { path.strip_suffix(last).unwrap_or(path) };
        if path.contains(char::is_alphanumeric) && !places.iter().any(|p| p == path) {
            places.push(path.to_owned());
        }
    }
    places.truncate(MAX_PLACES);
    places
}

/// A word or a place of a task, and how much a note says by having it.
struct Sign {
    text: String,
    weight: f64,
}

/// How many of a run's notes have a word. Which run a note is of is read from the index: a task asks this
/// for some hundred words, and each note's row holds its whole text.
const NOTES_WITH: &str = "SELECT COUNT(*) FROM notes_fts f CROSS JOIN notes n INDEXED BY notes_by_run ON n.id = f.rowid
     WHERE notes_fts MATCH ?1 AND n.run_id = ?2";

/// Weighs each of `texts` by how many of the run's `total` notes have it: 1 if a single one does.
/// What no note has is left out.
fn weighed(c: &Connection, run_id: i64, total: f64, texts: Vec<String>) -> Result<Vec<Sign>, StoreError> {
    let rarity = |notes: f64| (1.0 + (total - notes + 0.5) / (notes + 0.5)).ln();
    let mut signs = Vec::new();
    for text in texts {
        let notes: u32 = query_value(
            c,
            NOTES_WITH,
            params![phrase(&text), run_id],
            |r| r.get(0),
            "count the notes that have a word",
        )?;
        if notes > 0 {
            signs.push(Sign { text, weight: rarity(f64::from(notes)) / rarity(1.0) });
        }
    }
    Ok(signs)
}

/// What a task is looked up by.
struct Wanted {
    title: Vec<Sign>,
    text: Vec<Sign>,
    places: Vec<Sign>,
    tasks: Vec<String>,
}

impl Wanted {
    fn of(c: &Connection, about: NotesFor) -> Result<Self, StoreError> {
        let run_id = about.run_id;
        let total: u32 = query_value(
            c,
            "SELECT COUNT(*) FROM notes WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
            "count the notes of a run",
        )?;
        let total = f64::from(total);
        let mut title = words(&about.title);
        title.truncate(TITLE_WORDS);
        let mut text = words(&about.text);
        text.retain(|w| !title.contains(w));
        text.truncate(TEXT_WORDS);
        let mut text = weighed(c, run_id, total, text)?;
        text.sort_by(|a, b| b.weight.total_cmp(&a.weight));
        text.truncate(TELLING_WORDS);
        let places = weighed(c, run_id, total, places(&about))?;
        Ok(Self { title: weighed(c, run_id, total, title)?, text, places, tasks: about.tasks })
    }

    /// The query for every note that has one of the words or places; `None` if there is nothing
    /// to look for.
    fn query(&self) -> Option<String> {
        let all: Vec<String> =
            self.title.iter().chain(&self.text).chain(&self.places).map(|sign| phrase(&sign.text)).collect();
        (!all.is_empty()).then(|| all.join(" OR "))
    }

    /// How well `note` fits.
    fn weigh(&self, note: &NoteRow) -> f64 {
        let (title, body) = (words(&note.title), words(&note.body));
        let of = |signs: &[Sign]| -> f64 {
            let times = |word: &String| match (title.contains(word), body.contains(word)) {
                (true, _) => 2.0,
                (false, true) => 1.0,
                (false, false) => 0.0,
            };
            signs.iter().map(|sign| times(&sign.text) * sign.weight).sum()
        };
        // A place says as much as a word in both titles, but a list of files no more than the
        // rarest of them.
        let named = self.places.iter().filter(|p| note.body.contains(&p.text) || note.title.contains(&p.text));
        let place = 4.0 * named.map(|p| p.weight).fold(0.0, f64::max);
        let from = note.task_id.as_ref().is_some_and(|id| self.tasks.contains(id));
        2.0 * of(&self.title) + of(&self.text) + place + if from { FITS } else { 0.0 }
    }
}

impl Store {
    /// Adds a note, unless the same agent already left the same note for the same task (a
    /// tool call repeated after a restart). Returns whether it was added.
    ///
    /// # Errors
    /// The write failed.
    pub async fn add_note(&self, note: NewNote) -> Result<bool, StoreError> {
        self.db
            .write(move |c| {
                let n = c
                    .execute(
                        "INSERT INTO notes (run_id, at, agent_id, task_id, title, body)
                         SELECT ?1, ?2, ?3, ?4, ?5, ?6
                         WHERE NOT EXISTS (SELECT 1 FROM notes WHERE run_id = ?1 AND agent_id = ?3
                                           AND task_id IS ?4 AND title = ?5 AND body = ?6)",
                        params![note.run_id, now_ms(), note.agent_id, note.task_id, note.title, note.body],
                    )
                    .ctx("add a note")?;
                Ok(n == 1)
            })
            .await
    }

    /// At most `limit` notes that fit a task, the best first: fewer, or none, when fewer do. Of
    /// several notes with one title only the best is taken.
    ///
    /// # Errors
    /// The read failed.
    pub async fn notes_for(&self, about: NotesFor, limit: usize) -> Result<Vec<NoteRow>, StoreError> {
        self.db
            .read(move |c| {
                let run_id = about.run_id;
                let wanted = Wanted::of(c, about)?;
                let tasks = serde_json::to_string(&wanted.tasks).map_err(|_| StoreError::Encode("task ids"))?;
                let mut notes = query_all(
                    c,
                    &format!(
                        "SELECT {NOTE_COLS} FROM notes n
                         WHERE n.run_id = ?1 AND n.task_id IN (SELECT value FROM json_each(?2))"
                    ),
                    params![run_id, tasks],
                    note_from_row,
                    ("prepare the notes of tasks", "list the notes of tasks"),
                )?;
                if let Some(query) = wanted.query() {
                    notes.extend(query_all(
                        c,
                        &format!(
                            "SELECT {NOTE_COLS} FROM notes_fts f JOIN notes n ON n.id = f.rowid
                             WHERE notes_fts MATCH ?1 AND n.run_id = ?2 ORDER BY bm25(notes_fts), n.id DESC LIMIT ?3"
                        ),
                        params![query, run_id, CANDIDATES],
                        note_from_row,
                        ("prepare a note search", "search notes"),
                    )?);
                }
                let weigh = |note: NoteRow| (wanted.weigh(&note), note);
                let mut fitting: Vec<(f64, NoteRow)> =
                    notes.into_iter().map(weigh).filter(|(weight, _)| *weight >= FITS).collect();
                fitting.sort_by(|(a, x), (b, y)| b.total_cmp(a).then_with(|| Reverse(x.id).cmp(&Reverse(y.id))));
                let mut titles = HashSet::new();
                fitting.retain(|(_, note)| titles.insert(note.title.to_lowercase()));
                Ok(fitting.into_iter().take(limit).map(|(_, note)| note).collect())
            })
            .await
    }

    /// The run's newest notes, newest first.
    ///
    /// # Errors
    /// The read failed.
    pub async fn recent_notes(&self, run_id: i64, limit: u32) -> Result<Vec<NoteRow>, StoreError> {
        self.db
            .read(move |c| {
                query_all(
                    c,
                    &format!("SELECT {NOTE_COLS} FROM notes n WHERE n.run_id = ?1 ORDER BY n.id DESC LIMIT ?2"),
                    params![run_id, limit],
                    note_from_row,
                    ("prepare notes", "list notes"),
                )
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store;

    fn note(run_id: i64, title: &str, body: &str) -> NewNote {
        NewNote {
            run_id,
            agent_id: "builder-01".into(),
            task_id: Some("T-001".into()),
            title: title.into(),
            body: body.into(),
        }
    }

    /// The titles of the notes that fit, for a run with `notes` (the task, the title, the body)
    /// among many others.
    async fn fitting(notes: &[(&str, &str, &str)], about: NotesFor) -> Vec<String> {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        for i in 0..40 {
            let body = format!("The page of part{i} uses the shared table and the button. Add a test for the page.");
            assert!(s.add_note(note(run, &format!("Part {i} of the panel"), &body)).await.unwrap());
        }
        for (task, title, body) in notes {
            let new = NewNote { task_id: Some((*task).to_owned()), ..note(run, title, body) };
            assert!(s.add_note(new).await.unwrap());
        }
        let found = s.notes_for(NotesFor { run_id: run, ..about }, 5).await.unwrap();
        found.into_iter().map(|n| n.title).collect()
    }

    fn short_links() -> NotesFor {
        NotesFor {
            title: "Short links expire".into(),
            text: "The page shows when a link ends. Add a button to the table, and a test for the page.".into(),
            files: vec!["backend/src/links/**".into(), "web/links.html".into()],
            tasks: vec!["T-009".into(), "T-003".into()],
            ..NotesFor::default()
        }
    }

    #[tokio::test]
    async fn the_notes_that_have_a_word_are_counted_without_their_texts() {
        let (_d, s) = store().await;
        let plan: Vec<String> =
            s.db.read(|c| {
                let sql = format!("EXPLAIN QUERY PLAN {NOTES_WITH}");
                query_all(c, &sql, params!["\"links\"", 1], |r| r.get(3), ("prepare", "explain"))
            })
            .await
            .unwrap();
        assert!(plan.first().is_some_and(|l| l.contains("SCAN f VIRTUAL TABLE")), "{plan:?}");
        assert!(plan.iter().any(|l| l.contains("SEARCH n USING COVERING INDEX notes_by_run")), "{plan:?}");
    }

    #[tokio::test]
    async fn a_note_comes_with_a_task_only_if_it_fits() {
        let notes = [
            ("T-050", "Where links are kept", "Short links live in links.json, by their code."),
            ("T-051", "A pitfall of the server", "web/links.html is served without its style below a folder."),
            ("T-003", "What the clock says", "now() counts in seconds."),
            ("T-052", "Invoices", "An invoice is short: a table with a button. The page has a test."),
            ("T-053", "Rust modules", "backend/src/invoices/mod.rs holds the totals."),
            ("T-054", "How modules are laid out", "backend/src/links/ has one file for each route."),
        ];
        let mut found = fitting(&notes, short_links()).await;
        found.sort_unstable();
        assert_eq!(
            found,
            ["A pitfall of the server", "How modules are laid out", "What the clock says", "Where links are kept"]
        );

        // Words that many notes have make none of them fit, however many they are.
        let plain = NotesFor { files: Vec::new(), tasks: Vec::new(), title: "Add a page".into(), ..short_links() };
        assert_eq!(fitting(&notes[3..4], plain).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn of_notes_with_one_title_the_newest_is_taken_and_never_more_than_asked_for() {
        let bodies: Vec<String> = (0..9).map(|i| format!("Short links, take {i}.")).collect();
        let mut notes: Vec<(&str, &str, &str)> =
            vec![("T-050", "Short links", &bodies[0]), ("T-051", "short LINKS", &bodies[0])];
        assert_eq!(fitting(&notes, short_links()).await, ["short LINKS"]);
        let titles: Vec<String> = (0..9).map(|i| format!("Short links {i}")).collect();
        notes.extend(titles.iter().zip(&bodies).map(|(t, b)| ("T-052", t.as_str(), b.as_str())));
        assert_eq!(fitting(&notes, short_links()).await.len(), 5);
    }

    #[tokio::test]
    async fn notes_belong_to_a_run_and_are_added_once() {
        let (_d, s) = store().await;
        let run = s.current_run("p").await.unwrap().id;
        assert!(s.add_note(note(run, "Database layout", "short links live in links.json")).await.unwrap());
        assert!(!s.add_note(note(run, "Database layout", "short links live in links.json")).await.unwrap(), "a repeat");
        assert!(s.add_note(note(run, "Picker", "the plan picker reads plans.toml")).await.unwrap());
        let about = |title: &str, run_id| NotesFor { run_id, title: title.into(), ..NotesFor::default() };
        let found = s.notes_for(about("Store the short LINKS somewhere", run), 5).await.unwrap();
        assert_eq!(found.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["Database layout"]);
        let odd = s.notes_for(about("picker\" OR NEAR(plan", run), 5).await.unwrap();
        assert_eq!(odd.len(), 1, "nothing in a title is query syntax");
        assert!(s.notes_for(about("a b", run), 5).await.unwrap().is_empty(), "short words are skipped");
        assert!(s.notes_for(about("Store the short links", run + 1), 5).await.unwrap().is_empty());
        assert_eq!(s.recent_notes(run, 10).await.unwrap()[0].title, "Picker");
    }

    #[test]
    fn a_task_names_places_by_its_files_and_in_its_text() {
        let about = NotesFor {
            text: "Mend `web/app/nav.tsx` (see docs/ui/). Read https://example.org/a/b, then and/or.".into(),
            files: ["src/**", "src/links/st*.py", "./README.md", "app/[id]/page.tsx", "**", "resource:db"]
                .map(str::to_owned)
                .into(),
            ..NotesFor::default()
        };
        let want = ["src/", "src/links/", "README.md", "app/[id]/page.tsx", "web/app/nav.tsx", "docs/ui/"];
        assert_eq!(places(&about), want);
    }
}
