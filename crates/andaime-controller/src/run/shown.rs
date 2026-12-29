//! How the pages of a project were shown. Each agent used to find out for itself how the project
//! is built, started and signed in to, a build at a time; now it is told what worked for others.

mod form;
mod session;

use super::RunCtx;
use super::shots::page;
use crate::sandbox::WORKDIR;
use andaime_store::{ShownLook, TaskRow, now_ms};
use serde_json::{Map, Value, json};
use std::fmt::Write as _;

/// The parts of a `look` that say how the pages are reached, not which ones or what is done there.
const HOW: [&str; 6] = ["build", "root", "start", "port", "sign_in", "cookies"];
/// Older looks than this say little about the project as it is now.
const KNOWN_FOR_MS: i64 = 2 * 24 * 3_600_000;
/// The most looks read, the latest first.
const READ: u32 = 200;
/// The most looks read to find the pages worth opening.
const READ_FOR_TOURS: u32 = 400;
/// The most ways told.
const TOLD: usize = 3;
/// A longer way than this is no help to read.
const MAX_CHARS: usize = 900;
/// The most pages named for each way.
const PAGES: usize = 4;

/// A way in which pages of the project were shown.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Way {
    how: Map<String, Value>,
    pages: Vec<String>,
    times: usize,
}

/// The ways in which pages of this run's project were shown lately, the most used first; none if
/// they cannot be read.
pub(super) async fn ways(ctx: &RunCtx) -> Vec<Way> {
    match ctx.store.looks_that_showed(ctx.run_id, now_ms() - KNOWN_FOR_MS, READ).await {
        Ok(looks) => counted(&looks),
        Err(error) => {
            tracing::warn!(%error, "could not read how the project's pages were shown");
            Vec::new()
        }
    }
}

/// Pages of the project, and the way in which they are shown.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Tour {
    pub how: Map<String, Value>,
    pub pages: Vec<String>,
}

/// The `most` pages that agents of this run opened most often lately, each with the way it was
/// shown most often; none if nobody opened any, or if that cannot be read. A page that has several
/// addresses in that way, such as one per language, is there with another of them every `turn`. `without`: ways
/// that showed nothing where they were tried last.
pub(super) async fn tours(ctx: &RunCtx, most: usize, turn: usize, without: &[Map<String, Value>]) -> Vec<Tour> {
    match ctx.store.looks_that_showed(ctx.run_id, now_ms() - KNOWN_FOR_MS, READ_FOR_TOURS).await {
        Ok(looks) => toured(&looks, most, turn, without),
        Err(error) => {
            tracing::warn!(%error, "could not read which pages the project has");
            Vec::new()
        }
    }
}

fn toured(looks: &[ShownLook], most: usize, turn: usize, without: &[Map<String, Value>]) -> Vec<Tour> {
    /// One way in which a page was shown.
    struct By {
        way: usize,
        times: usize,
        /// The addresses it was opened at, the latest first.
        at: Vec<String>,
    }
    struct Page {
        name: String,
        times: usize,
        by: Vec<By>,
    }
    let mut ways: Vec<Map<String, Value>> = Vec::new();
    let mut pages: Vec<Page> = Vec::new();
    for (look, how) in repeatable(looks) {
        if without.contains(&how) {
            continue;
        }
        let way = ways.iter().position(|w| *w == how).unwrap_or_else(|| {
            ways.push(how);
            ways.len() - 1
        });
        for path in opened(look) {
            let name = page(path);
            let at = pages.iter().position(|p| p.name == name).unwrap_or_else(|| {
                pages.push(Page { name, times: 0, by: Vec::new() });
                pages.len() - 1
            });
            let Some(page) = pages.get_mut(at) else { continue };
            page.times += 1;
            let at = page.by.iter().position(|b| b.way == way).unwrap_or_else(|| {
                page.by.push(By { way, times: 0, at: Vec::new() });
                page.by.len() - 1
            });
            let Some(by) = page.by.get_mut(at) else { continue };
            by.times += 1;
            if !by.at.iter().any(|p| p.split(['?', '#']).next() == path.split(['?', '#']).next()) {
                by.at.push(path.to_owned());
            }
        }
    }
    pages.sort_by_key(|p| std::cmp::Reverse(p.times));
    pages.truncate(most);
    let mut tours: Vec<Tour> = ways.iter().map(|how| Tour { how: how.clone(), pages: Vec::new() }).collect();
    for page in pages {
        let whole = |way: usize| ways.get(way).is_some_and(|how| !needs_more(how));
        let Some(by) = page.by.iter().rev().max_by_key(|by| (whole(by.way), by.times)) else { continue };
        let path = by.at.get(turn.checked_rem(by.at.len()).unwrap_or_default());
        if let (Some(tour), Some(path)) = (tours.get_mut(by.way), path) {
            tour.pages.push(path.clone());
        }
    }
    tours.retain(|t| !t.pages.is_empty());
    tours.sort_by_key(|t| std::cmp::Reverse(t.pages.len()));
    tours
}

/// The `looks` that anybody can make again, each with how it was made. One that neither builds nor starts anything
/// found what an earlier one had left, and one with a session that only its agent had ends at the sign-in page.
fn repeatable(looks: &[ShownLook]) -> impl Iterator<Item = (&ShownLook, Map<String, Value>)> {
    let dead = session::dead(looks);
    looks.iter().filter_map(move |look| {
        let how = how(&look.input, look.cwd.as_deref());
        let starts = how.contains_key("build") || how.contains_key("start");
        (starts && !session::handed_out(&how).iter().any(|s| dead.contains(s))).then_some((look, how))
    })
}

/// Whether the call `input` signs in with a session that nobody else has.
pub(super) fn signs_in_alone(input: &Value) -> bool {
    input.as_object().is_some_and(|how| !session::handed_out(how).is_empty())
}

/// The pages that `look` named and the project had, as far as it says so: a way that shows one part of a
/// product answers "not found" for the pages of the others. Where the sign-in page came up, nobody saw them.
fn opened(look: &ShownLook) -> impl Iterator<Item = &str> {
    let pages = look.input.get("pages").and_then(Value::as_array).into_iter().flatten();
    let named = pages.filter_map(|page| page.as_str().or_else(|| page.get("path")?.as_str()));
    named
        .filter(|path| look.opened.as_ref().is_none_or(|opened| opened.iter().any(|o| o == path)))
        .filter(|path| !look.turned_away.iter().any(|away| away == path))
}

/// How the call `input`, made in the checkout `cwd`, reached its pages. A command that names the
/// checkout says `.` instead: the reader has another one. What was given empty was not given.
fn how(input: &Value, cwd: Option<&str>) -> Map<String, Value> {
    let place = cwd.and_then(|c| c.rsplit('/').next()).map(|task| format!("{WORKDIR}/{task}"));
    let own = |v: &Value| match (v, &place) {
        (Value::String(s), Some(place)) => {
            Value::String(s.replace(&format!("{place}/"), "").replace(place.as_str(), ".").replace("cd ./", "cd "))
        }
        _ => v.clone(),
    };
    let given = |v: &&Value| !v.is_null() && **v != json!("") && **v != json!({});
    let mut how: Map<String, Value> =
        HOW.iter().filter_map(|key| Some(((*key).to_owned(), own(input.get(*key).filter(given)?)))).collect();
    form::takes_the_form(&mut how, input);
    how
}

/// `looks`, the latest first, by how they were made.
fn counted(looks: &[ShownLook]) -> Vec<Way> {
    let mut ways: Vec<Way> = Vec::new();
    for (look, how) in repeatable(looks) {
        if opened(look).next().is_none() {
            continue;
        }
        let at = ways.iter().position(|w| w.how == how).unwrap_or_else(|| {
            ways.push(Way { how, pages: Vec::new(), times: 0 });
            ways.len() - 1
        });
        let Some(way) = ways.get_mut(at) else { continue };
        way.times += 1;
        for path in opened(look) {
            if way.pages.len() < PAGES && !way.pages.iter().any(|w| w == path) {
                way.pages.push(path.to_owned());
            }
        }
    }
    ways.retain(|w| Value::Object(w.how.clone()).to_string().len() <= MAX_CHARS);
    ways.sort_by_key(|w| (needs_more(&w.how), std::cmp::Reverse(w.times)));
    ways
}

/// Whether the commands of `how` use a place for temporary files that none of them makes: an earlier command of
/// that agent did, and nobody else has it. What only takes the output, such as `> /tmp/log`, is none.
fn needs_more(how: &Map<String, Value>) -> bool {
    let commands = ["build", "start"].map(|key| how.get(key).and_then(Value::as_str).unwrap_or_default()).join(" ");
    if ["mkdir", "mktemp", "install -d"].iter().any(|makes| commands.contains(makes)) {
        return false;
    }
    let mut before = "";
    commands.split_whitespace().any(|word| {
        let output = word.contains('>') || before.ends_with('>');
        before = word;
        !output && word.contains("/tmp/")
    })
}

/// `ways` as a list for an agent, without the one that the call `tried` just took; nothing if
/// there is no other.
pub(super) fn told(ways: &[Way], tried: Option<(&Value, &str)>) -> Option<String> {
    let tried = tried.map(|(input, cwd)| how(input, Some(cwd)));
    let mut list = String::new();
    for way in ways.iter().filter(|w| Some(&w.how) != tried.as_ref()).take(TOLD) {
        let pages = way.pages.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
        let _ = writeln!(list, "- `{}` showed {pages}", Value::Object(way.how.clone()));
    }
    if list.is_empty() {
        return None;
    }
    Some(format!(
        "Pages of this project were shown lately by calling `look` with these. Build, start and sign in the same \
         way, and choose pages, widths, themes and actions yourself:\n\n{list}"
    ))
}

/// Whether `task` may change a page: one of its files is a page file, or a pattern leaves open what kind
/// of file it is, or it may change any.
pub(super) fn may_show(ctx: &RunCtx, task: &TaskRow) -> bool {
    let files = &task.data.files;
    (files.is_empty() && task.kind != "research")
        || files.iter().any(|f| {
            let name = f.rsplit('/').next().unwrap_or(f);
            ctx.settings.pages.shows(f) || (name.contains('*') && !name.contains('.'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(input: Value, task: &str) -> ShownLook {
        ShownLook { input, cwd: Some(format!("agents/builder-01/{task}")), opened: None, turned_away: Vec::new() }
    }

    /// Seen live: the cookie of one agent's test copy was told to twenty-four others, who all stood before the
    /// sign-in page, and so did the machine for half of a day.
    #[test]
    fn a_session_that_only_one_agent_had_is_told_to_nobody() {
        const OWN: &str = "e3fac48d32615f3c0c8e7eea2af6a77c";
        let with = |cookie: &str, start: &str, page: &str, task: &str| {
            look(json!({"start": start, "port": 1, "cookies": {"session": cookie}, "pages": [page]}), task)
        };
        let away = |mut look: ShownLook, page: &str| {
            look.turned_away = vec![page.to_owned()];
            look
        };
        let seeded = format!("python3 seed.py {OWN} && python3 web.py");
        let looks = [
            with(OWN, "python3 web.py", "/sites", "T-1"),
            with(OWN, &seeded, "/mail", "T-1"),
            with("tok-alice", "npm start", "/users", "T-2"),
            away(with("tok-bob", "npm start", "/staff", "T-2"), "/staff"),
        ];
        let told = |looks: &[ShownLook]| counted(looks).iter().map(|w| w.pages.join(" ")).collect::<Vec<_>>();
        assert_eq!(told(&looks), ["/mail", "/users"], "a page behind a sign-in was seen by nobody");
        let toured: Vec<String> = toured(&looks, 9, 0, &[]).into_iter().map(|t| t.pages.join(" ")).collect();
        assert_eq!(toured, ["/mail", "/users"]);

        // One that let two in is the project's own, until it turns somebody away.
        let shared = [with(OWN, "a", "/sites", "T-1"), with(OWN, "a", "/sites", "T-2"), with(OWN, "a", "/apps", "T-3")];
        assert_eq!(told(&shared), ["/sites /apps"]);
        let [first, second, third] = shared;
        assert!(told(&[first, second, away(third, "/apps")]).is_empty());
        assert!(
            signs_in_alone(&looks[0].input) && !signs_in_alone(&looks[1].input) && !signs_in_alone(&looks[2].input)
        );
    }

    /// Seen live: an agent had signed in on the form for its one page. The machine left that out of the way there, and
    /// its own tour took a picture of the sign-in page for each such page.
    #[test]
    fn a_page_behind_the_form_is_opened_by_signing_in_on_it() {
        let form = json!([{"type": "#password", "text": "test"}, {"click": "button"}]);
        let looks = [
            look(json!({"start": "a", "port": 1, "pages": ["/plans"], "actions": form, "cookies": {}}), "T-1"),
            look(json!({"start": "a", "port": 1, "pages": ["/about"], "build": ""}), "T-2"),
        ];
        let tours = toured(&looks, 9, 0, &[]);
        let ways: Vec<_> = tours.iter().map(|t| (t.pages.join(" "), t.how.get("sign_in").cloned())).collect();
        assert_eq!(
            ways,
            [("/plans".into(), Some(json!({"page": "/plans", "actions": form}))), ("/about".into(), None)]
        );
        assert!(tours.iter().all(|t| t.how.len() == 2 + usize::from(t.how.contains_key("sign_in"))), "{tours:?}");
    }

    #[test]
    fn each_page_is_opened_once_the_way_it_was_shown_most_often() {
        let site = |pages: &[&str]| look(json!({"build": "make", "root": "dist", "pages": pages}), "T-1");
        let panel = |pages: &[&str]| look(json!({"start": "npm run dev", "port": 3000, "pages": pages}), "T-2");
        let looks = [
            panel(&["/users", "/pricing"]),
            site(&["/en/", "/en/pricing"]),
            site(&["/pt-BR/", "/nl/pricing?plan=2"]),
            look(json!({"root": "dist", "pages": ["/left-over"]}), "T-1"),
            site(&["/en/once"]),
            look(json!({"start": "npm start", "port": 3000, "pages": ["/users"]}), "T-3"),
        ];
        let tours = toured(&looks, 3, 0, &[]);
        let pages: Vec<&[String]> = tours.iter().map(|t| &t.pages[..]).collect();
        assert_eq!(
            pages,
            [&["/en/pricing".to_owned(), "/en/".into()][..], &["/users".to_owned()][..]][..],
            "{tours:?}"
        );
        assert_eq!((&tours[0].how["root"], &tours[1].how["start"]), (&json!("dist"), &json!("npm run dev")));
        let next: Vec<Vec<String>> = toured(&looks, 3, 1, &[]).into_iter().map(|t| t.pages).collect();
        assert_eq!(next, [vec!["/nl/pricing?plan=2", "/pt-BR/"], vec!["/users"]], "its other address there");
        assert!(toured(&[], 3, 0, &[]).is_empty());
    }

    /// Seen live: agents had asked the panel of a hosting company for pages that only its site has. Tours then opened
    /// them in the panel too: a picture of "Page not found", and nobody saw the page itself.
    #[test]
    fn a_page_is_opened_where_it_is_and_not_where_it_was_only_looked_for() {
        let of = |way: Value, pages: &[&str], opened: &[&str]| {
            let mut input = way;
            input["pages"] = json!(pages);
            ShownLook { opened: Some(opened.iter().map(|o| (*o).to_owned()).collect()), ..look(input, "T-1") }
        };
        let (panel, site) = (json!({"start": "npm run dev", "port": 3000}), json!({"build": "make", "root": "dist"}));
        let looks = [
            of(panel.clone(), &["/users", "/pt-BR/metal", "/nl/help"], &["/users"]),
            of(panel.clone(), &["/users", "/pt-BR/metal", "/help"], &["/users", "/help"]),
            of(json!({"start": "npm run old"}), &["/gone"], &[]),
            of(site, &["/en/metal", "/pt-BR/metal", "/en/help"], &["/en/metal", "/pt-BR/metal", "/en/help"]),
        ];
        let at = |turn| toured(&looks, 9, turn, &[]).into_iter().map(|t| t.pages.join(" ")).collect::<Vec<_>>();
        assert_eq!(at(0), ["/users /help", "/en/metal"], "each where it opened");
        assert_eq!(at(1), ["/users /help", "/pt-BR/metal"], "and only at addresses that this way has");
        let ways = counted(&looks);
        assert_eq!(
            ways.iter().map(|w| w.pages.join(" ")).collect::<Vec<_>>(),
            ["/users /help", "/en/metal /pt-BR/metal /en/help"]
        );
    }

    /// Seen live: the pages of a panel were not opened for twelve hours, 118 times, each time because the folder
    /// for its data had been made by an earlier command of the agent that looked.
    #[test]
    fn a_way_that_makes_what_it_uses_comes_first_and_one_that_failed_not_at_all() {
        let start = |start: &str, task: &str| look(json!({"start": start, "port": 1, "pages": ["/host"]}), task);
        let bare = "DATA=/tmp/look/data python3 web.py";
        let whole = "mkdir -p /tmp/own/data && DATA=/tmp/own/data python3 web.py";
        let looks = [start(bare, "T-1"), start(bare, "T-2"), start(whole, "T-3"), start("python3 old.py", "T-4")];
        let first = |without: &[Map<String, Value>]| toured(&looks, 3, 0, without).remove(0).how;
        assert_eq!(first(&[])["start"], json!(whole));
        assert_eq!(
            counted(&looks).iter().map(|w| w.how["start"].as_str().unwrap()).collect::<Vec<_>>(),
            [whole, "python3 old.py", bare]
        );
        let plain = first(&[first(&[])]);
        assert_eq!(plain["start"], json!("python3 old.py"));
        assert_eq!(first(&[first(&[]), plain])["start"], json!(bare), "better than nothing");
        let logs = json!({"start": "npm start > /tmp/log 2> /tmp/errors"});
        assert!(!needs_more(logs.as_object().unwrap()), "that is only where the output goes");
    }

    #[test]
    fn the_ways_that_worked_most_come_first_and_name_no_ones_checkout() {
        let looks = [
            look(json!({"start": "npx next start", "port": 3000, "pages": ["/once"]}), "T-1"),
            look(json!({"start": "cd /work/T-2/panel && npm run dev", "port": 3000, "pages": ["/a", "/b"]}), "T-2"),
            look(json!({"root": "site/dist", "pages": ["/left-over"]}), "T-2"),
            look(json!({"start": "cd panel && npm run dev", "port": 3000, "pages": [{"path": "/c"}, "/a"]}), "T-3"),
            look(
                json!({"start": "cd ./panel && npm run dev", "port": 3000, "pages": ["/d", "/e"], "build": null}),
                "T-4",
            ),
            look(json!({"start": "x".repeat(1000), "port": 1, "pages": ["/long"]}), "T-5"),
        ];
        let ways = counted(&looks);
        assert_eq!(ways.len(), 2, "{ways:?}");
        assert_eq!(ways[0].how, *json!({"start": "cd panel && npm run dev", "port": 3000}).as_object().unwrap());
        assert_eq!((ways[0].times, ways[0].pages.join(" ")), (3, "/a /b /c /d".into()));

        let text = told(&ways, None).unwrap();
        assert!(
            text.contains("npm run dev") && text.contains("showed `/a`, `/b`") && text.contains("next start"),
            "{text}"
        );
        let same =
            json!({"start": "cd /work/T-9/panel && npm run dev", "port": 3000, "pages": ["/z"], "widths": [375]});
        let other = told(&ways, Some((&same, "agents/builder-09/T-9"))).unwrap();
        assert!(!other.contains("npm run dev") && other.contains("next start"), "it just tried that one: {other}");
        assert_eq!(told(&ways[..1], Some((&same, "agents/builder-09/T-9"))), None);
        assert_eq!(told(&[], None), None);
    }
}
