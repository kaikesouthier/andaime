//! What is said to agents: how pages are read here, and why one was not.

use super::{No, PAGES_ENV, Reader, clock};
use std::fmt::Write as _;

/// How many sites an agent is shown.
const SITES_SHOWN: usize = 60;

impl Reader {
    /// The sites `project` may read, for people and agents.
    fn sites_of(&self, project: &str) -> String {
        let list = super::lock(&self.allowed).get(project).cloned();
        let sites: Vec<String> = list.map(|l| l.rules().iter().map(ToString::to_string).collect()).unwrap_or_default();
        some_of(&sites)
    }

    /// For the instructions of an agent of `project`.
    pub(crate) fn told(&self, project: &str) -> String {
        let usual = format!(
            "- **Pages of the web** come through Andaime. It asks a site for one page at a time and keeps every page it \
             has read, for all agents. The only sites this project may read: {}.\n  \
             - `web_fetch` does this by itself: give it the page's own address.\n  \
             - In a `shell` or `test` call the page stands behind a variable: `curl -sS --fail-with-body --retry 5 -L \
             \"${PAGES_ENV}/https://example.org/page\"`. Every other way to a site is closed.\n  \
             - Only the first request for a page goes to its site, so read it again whenever you need it.\n  \
             - A page that has to wait its turn is fetched meanwhile: do something else and ask for it again.\n  \
             - \"Refused by the site\" means that nobody asks this site any more until the owner allows it. Do not look \
             for a way around it: go on with what the other sites say, and write down what is missing.\n  \
             - The address in the variable changes with every call. In files write the page's own address.\n",
            self.sites_of(project)
        );
        usual + &self.also_holds()
    }

    /// The rules only some limits have, a line each.
    fn also_holds(&self) -> String {
        let mut s = String::new();
        if let Some(most) = self.limit.pages_per_site {
            let _ = writeln!(
                s,
                "  - **At most {most} pages are ever asked of one site**, by all agents of all teams together. Every new \
                 address counts, also one that leads on to another or is not there; a page that was read before does not. \
                 So begin with the pages that name the most, and do not try addresses you only guess."
            );
        }
        if self.limit.web_pages_only {
            s.push_str(
                "  - Only web pages are read, HTML and plain text. A PDF, a picture, an archive or any other file is \
                 dropped unread, and has cost its request all the same.\n",
            );
        }
        if self.limit.refusals_are_final {
            s.push_str(
                "  - A site that refuses once, or asks for a sign-in, is closed for good. Open no address that is there \
                 to sign in, for an account or for partners.\n",
            );
        }
        s
    }

    /// For the planner and the auditors: the same, in short.
    pub(crate) fn told_short(&self, project: &str) -> String {
        format!(
            "- Pages of the web are read through Andaime, one at a time from each site. The only sites: {}. `web_fetch` \
             does it by itself; a command or a test asks `${PAGES_ENV}/https://example.org/page`.\n{}",
            self.sites_of(project),
            self.also_holds()
        )
    }
}

fn some_of(sites: &[String]) -> String {
    if sites.is_empty() {
        return "none".to_owned();
    }
    let shown: Vec<String> = sites.iter().take(SITES_SHOWN).map(|s| format!("`{s}`")).collect();
    let more = sites.len().saturating_sub(SITES_SHOWN);
    if more > 0 { format!("{} and {more} more", shown.join(", ")) } else { shown.join(", ") }
}

impl No {
    /// What whoever asked reads.
    pub(crate) fn told(&self) -> String {
        let mut s = String::new();
        let _ = match self {
            Self::Url(why) => write!(s, "{why}"),
            Self::NotYet => write!(s, "the project has just been started: ask again in a few seconds"),
            Self::NotListed { host, sites } => {
                write!(s, "{host} is not one of the sites this project may read. The only ones: {}", some_of(sites))
            }
            Self::Stopped { host, stop, for_good } => write!(
                s,
                "refused by the site: {host} is left alone since {} UTC, because {} when {} was asked for. Nothing more \
                 goes to it{}. Pages of it that were read before are still here. Do not look for a way around this: use \
                 another source, and say what is missing",
                clock(stop.at).split('.').next().unwrap_or_default(),
                stop.why,
                stop.url,
                if *for_good { ", for good" } else { " until the owner releases it" }
            ),
            Self::Spent { host, most } => write!(
                s,
                "no page of {host} is left: it was asked for {most}, by all agents together, and more it is never asked \
                 for. Pages of it that were read before are still here: ask for those again. Do not look for a way \
                 around this: go on with what they say, and write down what is missing"
            ),
            Self::NotAPage { host, what } => write!(
                s,
                "what {host} sends there is {what}, and only web pages are read here (HTML and plain text). It was \
                 dropped unread, and is not asked for again: use another page"
            ),
            Self::Robots { host, path } => {
                write!(
                    s,
                    "the robots.txt of {host} asks robots not to read {path}, so it is not read: use another page"
                )
            }
            Self::Waiting { host, before, secs, every } => write!(
                s,
                "not yet: {host} is asked for one page every {every} s, and {before} are before this one. It is being \
                 fetched. Go on with something else and ask for it again in about {secs} s"
            ),
            Self::Full { host, secs } => {
                write!(s, "not yet: too many pages of {host} are waited for already. Ask again in {secs} s")
            }
            Self::Failed { host, why } => write!(s, "{host} gave no whole answer: {why}. Ask once more later"),
            Self::TooLarge { host, most_mb } => {
                write!(s, "what {host} sends there is larger than {most_mb} MB, which is the most that is read")
            }
            Self::NotStored { url, days } => write!(
                s,
                "{url} was not read in the last {days} days, and only the store was asked. Nothing went to its site: read \
                 the page once, and it is there"
            ),
        };
        s
    }
}
