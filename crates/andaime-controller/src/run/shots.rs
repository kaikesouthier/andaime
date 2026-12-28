//! The newest pictures of a project's pages, as its agents saw them while they worked: each page
//! once, for the Overview.

use super::repo::settle_dirs;
use crate::pictures::KEEP_DAYS;
use andaime_core::Picture;
use andaime_store::{LookRow, Store, StoreError, now_ms};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The pages shown.
const PAGES: usize = 6;
/// The pictures of a page: wide, narrow, and one more.
const PICTURES: usize = 3;
/// The latest looks that are read, and how many of those that showed something are kept: some show
/// nothing, for a page that did not come up.
const AMONG: u32 = 120;
const LOOKS: u32 = 40;
/// The same for the pages of main, and how many of them are known.
const PAGES_OF_MAIN: usize = 40;
const AMONG_MAIN: u32 = 200;
const LOOKS_AT_MAIN: u32 = 100;
/// How long what was read is good for: the Overview is built every couple of seconds.
const GOOD_FOR: Duration = Duration::from_secs(15);

/// A page and how it looked last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shot {
    /// The page's path, without its language, its query and its file name: `/pricing`.
    pub page: String,
    pub at: i64,
    pub agent: String,
    /// The task it was looked at for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The widest first, light before dark.
    pub pictures: Vec<ShotPicture>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShotPicture {
    /// What `GET /api/pictures/{file}` reads.
    pub file: String,
    pub label: String,
}

/// A run, and whether only its pages on main are meant.
type Which = (i64, bool);

/// The shots of each run, read again when they are old: those its agents took, and those of main.
#[derive(Debug, Default)]
pub(crate) struct Shots(Mutex<HashMap<Which, (Instant, Vec<Shot>)>>);

impl Shots {
    /// The pages of `run_id`, the one seen last first.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn newest(&self, store: &Store, run_id: i64) -> Result<Vec<Shot>, StoreError> {
        let key = (run_id, false);
        if let Some(shots) = self.kept(key) {
            return Ok(shots);
        }
        Ok(self.keep(key, by_page(store.newest_looks(run_id, AMONG, LOOKS).await?, PAGES)))
    }

    /// The pages as they are on `project`'s main, as whoever goes over the finished pages saw them, the
    /// one seen last first.
    ///
    /// # Errors
    /// The store failed.
    pub(crate) async fn of_main(&self, store: &Store, project: &str, run_id: i64) -> Result<Vec<Shot>, StoreError> {
        let key = (run_id, true);
        if let Some(shots) = self.kept(key) {
            return Ok(shots);
        }
        let folder = settle_dirs(project, run_id);
        let since = now_ms() - i64::try_from(KEEP_DAYS).unwrap_or(1) * 86_400_000;
        let looks = store.looks_in(("gate", &folder), since, AMONG_MAIN, LOOKS_AT_MAIN).await?;
        Ok(self.keep(key, by_page(looks, PAGES_OF_MAIN)))
    }

    fn kept(&self, key: Which) -> Option<Vec<Shot>> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.get(&key).filter(|(read, _)| read.elapsed() < GOOD_FOR).map(|(_, shots)| shots.clone())
    }

    fn keep(&self, key: Which, shots: Vec<Shot>) -> Vec<Shot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(key, (Instant::now(), shots.clone()));
        shots
    }
}

/// What a picture's label says: `2. /en/pricing?plan=1 at 375 px, dark, in 2 columns`.
struct Seen<'a> {
    label: &'a str,
    path: &'a str,
    width: u32,
    dark: bool,
}

fn seen(label: &str) -> Option<Seen<'_>> {
    let label = match label.split_once(". ") {
        Some((no, rest)) if !no.is_empty() && no.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => label,
    };
    let (path, how) = label.split_once(" at ")?;
    let (width, how) = how.split_once(" px, ")?;
    Some(Seen { label, path, width: width.parse().ok()?, dark: how.starts_with("dark") })
}

/// The page behind an address: one page in five languages is one page.
pub(super) fn page(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.first().is_some_and(|p| is_language(p)) {
        parts.remove(0);
    }
    let last = parts.pop().map(|p| p.strip_suffix(".html").unwrap_or(p)).filter(|p| *p != "index");
    parts.extend(last);
    format!("/{}", parts.join("/"))
}

/// `en`, `pt-BR` or `zh-hant`.
fn is_language(part: &str) -> bool {
    let letters =
        |s: &str, from: usize, to: usize| (from..=to).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic());
    match part.split_once('-') {
        Some((language, place)) => letters(language, 2, 2) && letters(place, 2, 4),
        None => letters(part, 2, 2),
    }
}

/// `looks`, the latest first, by the pages they showed, at most `most` of them.
fn by_page(looks: Vec<LookRow>, most: usize) -> Vec<Shot> {
    let mut shots: Vec<Shot> = Vec::new();
    for look in looks {
        // A look at a page in two languages shows it once.
        let mut pages: Vec<(String, Vec<(Seen<'_>, &Picture)>)> = Vec::new();
        for picture in &look.pictures {
            let Some(seen) = seen(&picture.label) else { continue };
            let page = page(seen.path);
            match pages.iter_mut().find(|(p, _)| *p == page) {
                Some((_, list)) if list.first().is_some_and(|(first, _)| first.path == seen.path) => {
                    list.push((seen, picture));
                }
                Some(_) => {}
                None => pages.push((page, vec![(seen, picture)])),
            }
        }
        for (page, mut list) in pages {
            if shots.len() == most {
                return shots;
            }
            if shots.iter().any(|s| s.page == page) {
                continue;
            }
            list.sort_by_key(|(seen, _)| (seen.dark, std::cmp::Reverse(seen.width)));
            let pictures = list.into_iter().filter_map(|(seen, picture)| {
                Some(ShotPicture { file: picture.file.clone()?, label: seen.label.to_owned() })
            });
            let pictures: Vec<ShotPicture> = pictures.take(PICTURES).collect();
            if !pictures.is_empty() {
                let task = look.cwd.as_deref().and_then(|c| c.rsplit('/').next()).filter(|t| t.starts_with("T-"));
                let task = task.map(str::to_owned);
                shots.push(Shot { page, at: look.at, agent: look.agent.clone(), task, pictures });
            }
        }
    }
    shots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(at: i64, task: &str, labels: &[&str]) -> LookRow {
        let picture = |label: &&str| Picture {
            label: (*label).into(),
            file: Some(format!("{at}-{label}.jpg")),
            ..Picture::default()
        };
        LookRow {
            agent: "builder-01".into(),
            cwd: Some(format!("agents/builder-01/{task}")),
            at,
            pictures: labels.iter().map(picture).collect(),
        }
    }

    #[test]
    fn each_page_shows_once_as_it_was_seen_last() {
        let shots = by_page(
            vec![
                look(
                    9,
                    "T-2",
                    &[
                        "1. /en/pricing at 375 px, light, in 4 columns to read from left to right",
                        "2. /en/pricing at 1440 px, dark",
                        "3. /en/pricing at 1440 px, light, in 2 columns to read from left to right",
                        "4. /nl/pricing at 1440 px, light",
                    ],
                ),
                look(8, "T-1", &["1. /pt-BR/ at 768 px, light", "2. /pricing at 1440 px, light"]),
                look(7, "gate", &["1. /servers/7?token=x at 375 px, light", "no such label"]),
                look(6, "T-1", &["1. /index.html at 1440 px, light"]),
            ],
            PAGES,
        );
        let told: Vec<_> = shots.iter().map(|s| (s.page.as_str(), s.at, s.task.as_deref())).collect();
        assert_eq!(told, [("/pricing", 9, Some("T-2")), ("/", 8, Some("T-1")), ("/servers/7", 7, None)]);
        let labels: Vec<_> = shots[0].pictures.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "/en/pricing at 1440 px, light, in 2 columns to read from left to right",
                "/en/pricing at 375 px, light, in 4 columns to read from left to right",
                "/en/pricing at 1440 px, dark"
            ],
            "the widest first, light before dark, one language"
        );
    }

    #[test]
    fn the_card_holds_a_few_pages_and_none_without_a_kept_picture() {
        let paths: Vec<String> = (0..9).map(|n| format!("/p{n} at 1440 px, light")).collect();
        let labels: Vec<&str> = paths.iter().map(String::as_str).collect();
        assert_eq!(by_page(vec![look(1, "T-1", &labels)], PAGES).len(), PAGES);
        let mut gone = look(1, "T-1", &["/a at 1440 px, light"]);
        gone.pictures[0].file = None;
        assert_eq!(by_page(vec![gone], PAGES), []);
    }

    #[test]
    fn a_page_is_the_same_in_every_language() {
        for (path, is) in [
            ("/", "/"),
            ("/en/", "/"),
            ("/pt-BR", "/"),
            ("/zh-hant/docs/api.html", "/docs/api"),
            ("/docs/index.html#top", "/docs"),
            ("/api/keys", "/api/keys"),
            ("/account/profile/", "/account/profile"),
        ] {
            assert_eq!(page(path), is, "{path}");
        }
    }
}
