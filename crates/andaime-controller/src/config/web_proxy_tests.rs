//! The proxy keeps its credentials to itself, and a call keeps its address.

use super::*;
use std::collections::HashMap;

#[test]
fn the_web_proxy_keeps_its_credentials_out_of_summaries_and_is_stable_per_call() {
    let web = WebSection { proxy_url_env: Some("PROXY_URL".into()), proxy_session_ttl_secs: 600 };
    let env = Env::new(HashMap::from([(
        "PROXY_URL".to_owned(),
        "http://axl-sid-{sid}-ttl-{ttl}:secret@proxy.example:8080".to_owned(),
    )]));
    let proxy = WebProxy::new(&web, &env);
    let a = proxy.for_call("x_1").unwrap();
    let b = proxy.for_call("x_1").unwrap();
    let c = proxy.for_call("x_2").unwrap();
    assert_eq!(a, b, "the same call keeps its sticky exit");
    assert_ne!(a, c, "another call gets another session");
    assert!(a.contains("-sid-") && a.ends_with(":secret@proxy.example:8080"), "{a}");
    assert!(a.contains("-ttl-600:"));
    let summary = proxy.summary();
    assert!(summary.configured);
    assert_eq!((summary.host.as_deref(), summary.port), (Some("proxy.example"), Some(8080)));
    let shown = format!("{summary:?} {proxy:?}");
    assert!(!shown.contains("secret") && !shown.contains("axl-"), "{shown}");
    assert!(!format!("{proxy:?}").contains("proxy.example"), "{proxy:?}");
    // No variable or an empty one: no proxy.
    let off = WebProxy::new(&web, &Env::default());
    assert!(off.for_call("x_1").is_none() && !off.summary().configured);
}

#[test]
fn a_proxy_list_spreads_calls_and_keeps_each_call_pinned() {
    let web = WebSection { proxy_url_env: Some("PROXY_URL".into()), proxy_session_ttl_secs: 600 };
    let env = Env::new(HashMap::from([(
        "PROXY_URL".to_owned(),
        "http://u:p@one.example:8080, http://u:p@two.example:8081; http://u:p@three.example:8082".to_owned(),
    )]));
    let proxy = WebProxy::new(&web, &env);
    let a = proxy.for_call("x_1").unwrap();
    assert_eq!(a, proxy.for_call("x_1").unwrap(), "the same call keeps its entry");
    let seen: std::collections::HashSet<String> =
        (0..64).map(|i| proxy.for_call(&format!("call-{i}")).unwrap()).collect();
    assert!(seen.len() > 1, "calls spread over the list: {seen:?}");
    assert!(seen.iter().all(|u| u.starts_with("http://u:p@")), "{seen:?}");
    let summary = proxy.summary();
    assert!(summary.configured);
    assert_eq!(summary.host.as_deref(), Some("one.example"));
    let proxy_debug = format!("{proxy:?}");
    assert!(!proxy_debug.contains("one.example") && !proxy_debug.contains("u:p"), "{proxy_debug}");
    let summary_debug = format!("{summary:?}");
    assert!(!summary_debug.contains("u:p"), "{summary_debug}");
}
