//! What the agents are told about the services of their project.

use super::settings::Service;
use super::{Ready, Services};
use andaime_proto::HELPER_PATH;
use std::fmt::Write as _;

/// How many of a service's rules an agent is shown; what it may do is also in each refusal.
const RULES_SHOWN: usize = 40;

impl Services {
    /// For the instructions of an agent of `project`: each service, how it is used, and the rules
    /// for all of them. `None` if the project has none.
    pub(crate) fn told(&self, project: &str) -> Option<String> {
        let mut text = String::new();
        for Ready { service, .. } in self.of(project) {
            let _ = write!(text, "- **{}**, at the address in `${}`.", service.name, service.env);
            if !service.about.is_empty() {
                let _ = write!(text, " {}", service.about);
            }
            let _ = write!(text, "\n  Allowed: {}.", rules(service));
            if let Some(limits) = limits(service) {
                let _ = write!(text, " At most {limits}, of all its users together: ask only what you need.");
            }
            if !service.places.is_empty() {
                let has: Vec<String> =
                    service.places.iter().take(1).flat_map(|p| p.keys()).map(|k| format!("`{k}`")).collect();
                let _ = write!(
                    text,
                    "\n  It has {} places, each for one command at a time. Before you make anything on it, take one: \
                     `curl -s \"${}/.place\"` answers {{\"place\": 1, ...}} with its {}. Stay within them. It is \
                     yours until that `shell` or `test` call ends: then everything in it is removed, and the next call \
                     finds none of it. So make it, use it and check it in one call, best in a script. It is given \
                     back earlier with `curl -X DELETE \"${}/.place\"`. With 503 none is free: wait and \
                     ask again.",
                    service.places.len(),
                    service.env,
                    has.join(" and "),
                    service.env
                );
            }
            if service.helper.is_some() {
                let _ = write!(
                    text,
                    "\n  A program that does the usual with it is ready: `curl -s \"${}/{HELPER_PATH}\"` prints it. Read \
                     how it is used at its top, and use it instead of writing your own; in the repository it may be \
                     kept beside the tests.",
                    service.env
                );
            }
            text.push('\n');
        }
        let pages = self.reading.of(project).map(|reader| reader.told(project));
        if text.is_empty() {
            return pages;
        }
        text.push_str(
            "\nYour `shell` and `test` calls, the server `look` starts and the checks have these variables; ask \
             `curl \"$NAME/path\"` as you would the service itself. The key is added on the way: you have none and \
             need none, and a sign-in or key of your own is replaced. A self-signed certificate is dealt with as \
             well: the address is plain http.\n\
             - A test that needs a service reads the variable. When it is not set, the test says so and is skipped \
             loudly (`SKIPPED: TEST_API_URL is not set`), never passed.\n\
             - The address changes with every call and is worthless afterwards. Never write it into a file, a \
             commit or a message.\n\
             - A refusal is JSON with `\"from\": \"andaime\"` and says what is allowed. Do not look for a way around \
             it: if the work needs more, say so to whoever gave it to you.\n",
        );
        if let Some(pages) = pages {
            text.push('\n');
            text.push_str(&pages);
        }
        Some(text)
    }

    /// For the planner and the auditors: what there is, in short.
    pub(crate) fn told_short(&self, project: &str) -> Option<String> {
        let mut text = String::new();
        for Ready { service, .. } in self.of(project) {
            let _ = write!(text, "- {} (`${}`)", service.name, service.env);
            if !service.about.is_empty() {
                let _ = write!(text, ": {}", service.about);
            }
            let _ = write!(text, " Allowed: {}.", rules(service));
            if let Some(limits) = limits(service) {
                let _ = write!(text, " At most {limits}, of all its users together.");
            }
            if !service.places.is_empty() {
                let _ = write!(text, " It has {} places, each for one command at a time.", service.places.len());
            }
            text.push('\n');
        }
        let pages = self.reading.of(project).map(|reader| reader.told_short(project));
        if text.is_empty() {
            return pages;
        }
        text.push_str(
            "The commands and tests of the agents and the checks have the variable; the key is added on the way and \
             no agent sees it. A test that needs a service reads the variable, and without it is skipped loudly, not \
             passed. The address changes with every call: it must be in no file.\n",
        );
        text.extend(pages);
        Some(text)
    }
}

/// `2 requests at once, 60 a minute and 2000 a day`.
fn limits(service: &Service) -> Option<String> {
    let limits = [(service.at_once, "at once"), (service.per_minute, "a minute"), (service.per_day, "a day")];
    let mut said: Vec<String> = limits.iter().filter_map(|(n, per)| n.map(|n| format!("{n} {per}"))).collect();
    let first = said.first_mut()?;
    *first = first.replacen(' ', " requests ", 1);
    let last = said.pop()?;
    Some(if said.is_empty() { last } else { format!("{} and {last}", said.join(", ")) })
}

fn rules(service: &Service) -> String {
    let shown: Vec<String> = service.allow.iter().take(RULES_SHOWN).map(|r| format!("`{r}`")).collect();
    let more = service.allow.len().saturating_sub(RULES_SHOWN);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    format!("{}{more}", shown.join(", "))
}
