//! The search services are checked, and no key stands in the file.

use super::*;
use crate::config::Config;
use std::collections::HashMap;

#[test]
fn the_searxng_gateway_settings_are_checked_and_never_hold_a_key() {
    let err = |text: &str| Config::parse(text).unwrap_err().to_string();
    let ok = Config::parse(
        r#"
            [search]
            searxng_url = "http://10.0.0.5:8080/v1/search"
            searxng_api_key_env = "SEARXNG_API_KEY"
            searxng_auth = "bearer"
            "#,
    )
    .unwrap();
    assert_eq!(ok.search.searxng_url, "http://10.0.0.5:8080/v1/search");
    assert_eq!(ok.search.searxng_key_var(), Some("SEARXNG_API_KEY"));
    assert_eq!(ok.search.searxng_auth, SearxngAuth::Bearer);
    let url = ok.search.searxng().unwrap().unwrap();
    assert_eq!(url.as_str(), "http://10.0.0.5:8080/v1/search/");
    let defaults = Config::parse("[search]\nsearxng_url = \"http://10.0.0.5:8888\"\n").unwrap();
    assert_eq!(defaults.search.searxng_auth, SearxngAuth::ApiKey);
    assert_eq!(defaults.search.searxng_key_var(), None);
    for (text, expected) in [
        ("[search]\nsearxng_url = \"http://x\"\nsearxng_api_key_env = \"lowercase\"\n", "search.searxng_api_key_env"),
        ("[search]\nsearxng_url = \"http://x\"\nsearxng_api_key_env = \"1KEY\"\n", "search.searxng_api_key_env"),
        ("[search]\nsearxng_api_key_env = \"SEARXNG_API_KEY\"\n", "search.searxng_api_key_env"),
        ("[search]\nsearxng_url = \"http://u:p@x\"\n", "search.searxng_url"),
        ("[search]\nsearxng_url = \"http://x/?q=1\"\n", "search.searxng_url"),
    ] {
        let e = err(text);
        assert!(e.starts_with(expected), "{text:?} gave {e:?}, expected it to name {expected}");
    }
    assert!(err("[search]\nsearxng_auth = \"basic\"\n").contains("basic"));
    let first = "[search.first]\nurl = \"https://search.example\"\napi_key_env = \"OWN_SEARCH_KEY\"\n";
    let own = Config::parse(first).unwrap().search.first;
    assert_eq!(
        (own.address().unwrap().unwrap().as_str(), own.key_var()),
        ("https://search.example/", Some("OWN_SEARCH_KEY"))
    );
    assert!(err(&first.replace("https://", "https://u:p@")).contains("search.first.url"));
    assert!(err(&first.replace("OWN_SEARCH_KEY", "own key")).contains("search.first.api_key_env"));
    assert!(err("[search.first]\napi_key_env = \"OWN_SEARCH_KEY\"\n").contains("search.first.api_key_env"));
    assert!(err("[search]\nsearxng_token = \"x\"\n").contains("searxng_token"), "unknown keys are refused");
    // The environment holds the key, never the file.
    let env = Env::new(HashMap::from([("SEARXNG_API_KEY".to_owned(), "sx_secret".to_owned())]));
    assert_eq!(ok.search.searxng_api_key(&env).as_deref(), Some("sx_secret"));
    assert!(!format!("{ok:?}").contains("sx_secret"));
}
