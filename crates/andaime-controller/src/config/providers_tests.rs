//! Keys of one account, and what they share.

use super::*;
use crate::config::Config;
use crate::config::testkit::{POOL, RUN, err};

#[test]
fn providers_of_one_account_share_its_limits() {
    let provider = |id: &str, rps: u32| {
        format!(
            "[providers.{id}]\nbase_url = \"https://x\"\nmodel = \"m\"\naccount = \"acct\"\n\
             [providers.{id}.limits]\nmax_rps = {rps}\n"
        )
    };
    let same = Config::parse(&(provider("a", 3) + &provider("b", 3))).unwrap();
    assert_eq!(same.accounts().len(), 1);
    assert_eq!(same.providers["b"].account_id("b"), "acct");
    let e = err(&(provider("a", 3) + &provider("b", 4)));
    assert!(e.starts_with("providers.b.limits") && e.contains("account `acct`"), "{e}");
    let solo = Config::parse("[providers.solo]\nbase_url = \"https://x\"\nmodel = \"m\"").unwrap();
    assert_eq!(solo.accounts().keys().collect::<Vec<_>>(), ["solo"]);
    let bad = err("[providers.p]\nbase_url = \"https://x\"\nmodel = \"m\"\naccount = \"Bad Name\"");
    assert!(bad.starts_with("providers.p.account"), "{bad}");
}

#[test]
fn a_provider_key_pool_merges_defaults_and_names_limiters() {
    let c = Config::parse(POOL).unwrap();
    let p = &c.providers["driftwood"];
    let keys = p.resolved_keys("driftwood");
    assert_eq!(keys.len(), 2);
    let k1 = &keys[0];
    assert_eq!((k1.id.as_str(), k1.api_key_env.as_deref()), ("k1", Some("DRIFTWOOD_API_KEY")));
    assert_eq!(k1.streams, 24);
    assert_eq!(k1.limits.max_concurrency, 48);
    assert_eq!(k1.limits.max_rps, 3.0, "omitted key limits inherit the provider's");
    assert_eq!(k1.limits.reserve_for_control, 4);
    assert_eq!(k1.billing_account, "driftwood");
    let k2 = &keys[1];
    assert_eq!(
        (k2.api_key_env.as_deref(), k2.base_url.as_str()),
        (Some("DRIFTWOOD_API_KEY_2"), "https://second.example/v1")
    );
    assert_eq!((k2.streams, k2.weight, k2.billing_account.as_str()), (16, 2, "driftwood-b"));
    assert_eq!(k2.limits.max_concurrency, 64);
    // Per-key limiters by default: provider/key, unique across providers.
    let limiters = c.limiter_specs();
    assert_eq!(limiters.keys().map(String::as_str).collect::<Vec<_>>(), ["bulk", "driftwood/k1", "driftwood/k2"]);
    assert_eq!(limiters["driftwood/k2"].max_concurrency, 64);
    assert_eq!(c.providers["driftwood"].billing_accounts("driftwood"), ["driftwood", "driftwood-b"]);
    // Budgets resolve provider accounts and key billing accounts.
    assert_eq!(c.budget_account("bulk"), Some("bulk".into()));
    assert_eq!(c.budget_account("driftwood-b"), Some("driftwood-b".into()));
    assert_eq!(c.budget_account("driftwood"), Some("driftwood".into()));
    assert!(c.is_budgeted("bulk"));
    assert!(!c.is_budgeted("driftwood"));
}

#[test]
fn account_rate_scope_shares_limiters_and_requires_equal_limits() {
    let account = POOL
        .replace(
            "        account = \"driftwood\"\n        streams = 24",
            "        account = \"driftwood\"\n        rate_scope = \"account\"\n        streams = 24",
        )
        .replace("billing_account = \"driftwood-b\"\n", "")
        .replace("        streams = 16\n", "        streams = 16\n        limits = { max_concurrency = 48 }\n");
    // Both keys bill one account; k2's limits equal k1's after the edit.
    let c = Config::parse(&account).unwrap();
    let limiters = c.limiter_specs();
    assert_eq!(limiters.keys().map(String::as_str).collect::<Vec<_>>(), ["bulk", "driftwood"]);
    assert_eq!(c.providers["driftwood"].rate_scope, RateScope::Account);
    assert_eq!(c.providers["driftwood"].resolved_keys("driftwood")[1].billing_account, "driftwood");
    let differing = account.replacen(
        "limits = { max_concurrency = 48 }\n        weight = 2",
        "limits = { max_concurrency = 40 }\n        weight = 2",
        1,
    );
    let e = err(&differing);
    assert!(e.starts_with("providers.driftwood.keys[1].limits"), "{e}");
    // In key scope differing limits are allowed: each key has its own limiter.
    assert!(Config::parse(POOL).is_ok());
}

#[test]
fn legacy_providers_resolve_one_synthesized_key() {
    let c = Config::parse(RUN).unwrap();
    let keys = c.providers["bulk"].resolved_keys("bulk");
    assert_eq!(keys.len(), 1);
    assert!(keys[0].legacy);
    assert_eq!(keys[0].id, "default");
    assert_eq!(keys[0].limiter_name(c.providers["bulk"].rate_scope), "bulk");
    assert_eq!(c.limiter_specs().keys().map(String::as_str).collect::<Vec<_>>(), ["bulk", "deepseek"]);
    assert_eq!(c.limiter_specs(), c.accounts());
}

#[test]
fn key_pool_mistakes_name_their_key() {
    let provider = |keys: &str| {
        format!("[providers.p]\nbase_url = \"https://x/v1\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n{keys}")
    };
    let cases = [
        ("[[providers.p.keys]]\nid = \"k1\"\n[[providers.p.keys]]\nid = \"k1\"", "providers.p.keys[1].id"),
        ("[[providers.p.keys]]\nid = \"Bad\"", "providers.p.keys[0].id"),
        ("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"lower\"", "providers.p.keys[0].api_key_env"),
        (
            "[[providers.p.keys]]\nid = \"k1\"\nbase_url = \"https://x\"\nbase_url_env = \"X\"",
            "providers.p.keys[0].base_url",
        ),
        ("[[providers.p.keys]]\nid = \"k1\"\nbase_url = \"ftp://x\"", "providers.p.keys[0].base_url"),
        ("[[providers.p.keys]]\nid = \"k1\"\nbilling_account = \"Bad\"", "providers.p.keys[0].billing_account"),
        ("[[providers.p.keys]]\nid = \"k1\"\nweight = 0", "providers.p.keys[0].weight"),
        ("[[providers.p.keys]]\nid = \"k1\"\nstreams = 0", "providers.p.keys[0].streams"),
        ("[[providers.p.keys]]\nid = \"k1\"\nlimits = { max_concurrency = 0 }", "providers.p.keys[0].limits"),
        ("[[providers.p.keys]]\nid = \"k1\"\nlimits = { reserve_for_control = 64 }", "providers.p.keys[0].limits"),
        (
            "[[providers.p.keys]]\nid = \"k1\"\nstreams = 1024\n[[providers.p.keys]]\nid = \"k2\"\nstreams = 1024\n[[providers.p.keys]]\nid = \"k3\"\nstreams = 1024\n[[providers.p.keys]]\nid = \"k4\"\nstreams = 1024\n[[providers.p.keys]]\nid = \"k5\"\nstreams = 1",
            "providers.p.streams",
        ),
    ];
    for (keys, expected) in cases {
        let text = provider(keys);
        let e = err(&text);
        assert!(e.starts_with(expected), "{keys:?} gave {e:?}, expected it to name {expected}");
    }
    // Explicit keys need key and endpoint sources (provider defaults allowed).
    let no_endpoint = "[providers.p]\nmodel = \"m\"\napi_key_env = \"P_KEY\"\n[[providers.p.keys]]\nid = \"k1\"\n";
    assert!(err(no_endpoint).starts_with("providers.p.keys[0].base_url"), "{}", err(no_endpoint));
    let no_key_env = "[providers.p]\nbase_url = \"https://x\"\nmodel = \"m\"\n[[providers.p.keys]]\nid = \"k1\"\n";
    assert!(err(no_key_env).starts_with("providers.p.keys[0].api_key_env"), "{}", err(no_key_env));
    // Unknown keys are refused.
    let unknown = provider("[[providers.p.keys]]\nid = \"k1\"\nsecret = \"sk-nope\"\n");
    assert!(err(&unknown).contains("secret"), "{}", err(&unknown));
}
