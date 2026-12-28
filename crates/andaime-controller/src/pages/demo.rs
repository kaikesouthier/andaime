//! The mockup's sample run, from the panel's demo files, for `?demo=1`. The panel's own tests
//! check the files against its schemas; the tests below check that each holds what is served.

use super::{Page, PageError};
use serde_json::Value;

/// `FleetData`: `{"workers": WorkersResponse, "tokens": TokenRow[], "updates": UpdatesResponse}`.
const FLEET: &str = include_str!("../../../../panel/demo/fleet.json");
/// `ProvidersPage`.
const PROVIDERS: &str = include_str!("../../../../panel/demo/providers.json");
/// `{"page": NetworkPage}`.
const NETWORK: &str = include_str!("../../../../panel/demo/network.json");
/// `{"page": ImprovePage, "texts": {"<name>/<hash>": PlaybookText}}`.
const IMPROVE: &str = include_str!("../../../../panel/demo/improve.json");
/// `{"page": SettingsPage}`.
const SETTINGS: &str = include_str!("../../../../panel/demo/settings.json");
/// `{"page": AllPage}`.
const ALL: &str = include_str!("../../../../panel/demo/all.json");

/// `{"page": SkillsPage, "details": {"<name>": SkillDetail}}`.
const SKILLS: &str = include_str!("../../../../panel/demo/skills.json");

fn parse(file: &'static str, text: &str) -> Result<Value, PageError> {
    serde_json::from_str(text).map_err(|e| PageError::Demo { file, problem: e.to_string() })
}

/// The member `key` of a demo file's object.
fn member(file: &'static str, text: &str, key: &str) -> Result<Value, PageError> {
    let mut v = parse(file, text)?;
    v.get_mut(key).map(Value::take).ok_or_else(|| PageError::Demo { file, problem: format!("no `{key}`") })
}

/// The page as the demo shows it.
pub(super) fn page(page: Page) -> Result<Value, PageError> {
    match page {
        Page::Fleet => parse("fleet.json", FLEET),
        Page::Providers => parse("providers.json", PROVIDERS),
        Page::Network => member("network.json", NETWORK, "page"),
        Page::Improve => member("improve.json", IMPROVE, "page"),
        Page::Settings => member("settings.json", SETTINGS, "page"),
    }
}

/// "All work" as the demo shows it.
pub(super) fn all() -> Result<Value, PageError> {
    member("all.json", ALL, "page")
}

pub(super) fn workers() -> Result<Value, PageError> {
    member("fleet.json", FLEET, "workers")
}

pub(super) fn tokens() -> Result<Value, PageError> {
    member("fleet.json", FLEET, "tokens")
}

pub(super) fn updates() -> Result<Value, PageError> {
    member("fleet.json", FLEET, "updates")
}

/// The demo's text of one playbook version or proposal; `None` if it has none.
pub(super) fn playbook_text(name: &str, hash: &str) -> Result<Option<Value>, PageError> {
    let mut texts = member("improve.json", IMPROVE, "texts")?;
    Ok(texts.get_mut(format!("{name}/{hash}")).map(Value::take))
}

pub(super) fn skills() -> Result<Value, PageError> {
    member("skills.json", SKILLS, "page")
}

/// The demo's skill `name`; `None` if it has none.
pub(super) fn skill(name: &str) -> Result<Option<Value>, PageError> {
    let mut details = member("skills.json", SKILLS, "details")?;
    Ok(details.get_mut(name).map(Value::take))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_demo_file_holds_what_is_served() {
        for p in Page::ALL {
            assert!(page(p).unwrap().is_object(), "{p:?}");
        }
        assert!(page(Page::Fleet).unwrap()["workers"]["enrolled"].is_array());
        assert!(workers().unwrap()["live"].is_array());
        assert!(tokens().unwrap().is_array());
        assert!(page(Page::Providers).unwrap()["accounts"].is_array());
        assert!(page(Page::Network).unwrap()["profiles"].is_array());
        assert!(page(Page::Settings).unwrap()["tokens"].is_array());
        assert!(all().unwrap()["projects"].is_array());
    }

    #[test]
    fn every_demo_skill_opens() {
        for listed in skills().unwrap()["skills"].as_array().unwrap() {
            let name = listed["name"].as_str().unwrap();
            let opened = skill(name).unwrap().unwrap_or_else(|| panic!("{name} does not open"));
            assert_eq!(opened["skill"], *listed, "{name} says the same in the list and opened");
        }
        assert_eq!(skill("cooking").unwrap(), None);
    }

    #[test]
    fn every_demo_playbook_version_has_its_text() {
        let improve = page(Page::Improve).unwrap();
        for pb in improve["playbooks"].as_array().unwrap() {
            let name = pb["name"].as_str().unwrap();
            for v in pb["versions"].as_array().unwrap() {
                let hash = v["hash"].as_str().unwrap();
                let text = playbook_text(name, hash).unwrap().unwrap_or_else(|| panic!("{name}/{hash}"));
                assert_eq!((text["name"].as_str(), text["hash"].as_str()), (Some(name), Some(hash)));
            }
        }
        assert_eq!(playbook_text("build-web", "00000000").unwrap(), None);
    }
}
