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
        .replace("        streams = 16\n", "        streams = 24\n        limits = { max_concurrency = 48 }\n");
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
            "[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\nstreams = 1024\nlimits = { max_concurrency = 1024 }\n\
             [[providers.p.keys]]\nid = \"k2\"\napi_key_env = \"P_KEY_2\"\nstreams = 1024\nlimits = { max_concurrency = 1024 }\n\
             [[providers.p.keys]]\nid = \"k3\"\napi_key_env = \"P_KEY_3\"\nstreams = 1024\nlimits = { max_concurrency = 1024 }\n\
             [[providers.p.keys]]\nid = \"k4\"\napi_key_env = \"P_KEY_4\"\nstreams = 1024\nlimits = { max_concurrency = 1024 }\n\
             [[providers.p.keys]]\nid = \"k5\"\napi_key_env = \"P_KEY_5\"\nstreams = 1",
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

#[test]
fn reasoning_pass_back_is_opt_in_and_round_trips() {
    let plain = "[providers.p]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"";
    let c = Config::parse(plain).unwrap();
    assert!(!c.providers["p"].send_reasoning, "off unless configured");
    assert!(!c.providers["p"].sends_reasoning("https://api.example.com/v1"));
    let on = format!("{plain}\nsend_reasoning = true");
    let c = Config::parse(&on).unwrap();
    assert!(c.providers["p"].send_reasoning);
    assert!(c.providers["p"].sends_reasoning("https://api.example.com/v1"));
    assert!(Config::parse(&format!("{plain}\nsend_reasoning = false")).is_ok());
    let e = err(&format!("{plain}\nsend_reasoning = \"yes\""));
    assert!(e.contains("send_reasoning"), "{e}");

    // DeepSeek's own API has it on without the setting; other hosts serving DeepSeek models do not.
    let deepseek = "[providers.ds]\nbase_url = \"https://api.deepseek.com/v1\"\nmodel = \"m\"";
    let c = Config::parse(deepseek).unwrap();
    assert!(!c.providers["ds"].send_reasoning, "the field's default is false");
    assert!(c.providers["ds"].sends_reasoning("https://api.deepseek.com/v1"));
    assert!(c.providers["ds"].sends_reasoning("https://api.deepseek.com"));
    assert!(!c.providers["ds"].sends_reasoning("https://api.deepseek.com.example/v1"));
    assert!(!c.providers["ds"].sends_reasoning("not a url"));

    // Serialization omits the default and keeps it when set; reading it back gives the same.
    let off = toml::to_string(&c.providers["ds"]).unwrap();
    assert!(!off.contains("send_reasoning"), "{off}");
    let back: ProviderSection = toml::from_str(&off).unwrap();
    assert!(!back.send_reasoning);
    let on = toml::to_string(&Config::parse(&on).unwrap().providers["p"]).unwrap();
    assert!(on.contains("send_reasoning = true"), "{on}");
    let back: ProviderSection = toml::from_str(&on).unwrap();
    assert!(back.send_reasoning);
}

#[test]
fn key_pools_must_agree_on_reasoning_pass_back() {
    let text = |provider_extra: &str, keys: &str| {
        format!(
            "[providers.p]\nbase_url = \"https://api.example.com/v1\"\nmodel = \"m\"\napi_key_env = \"P_KEY\"\n\
             {provider_extra}\n{keys}"
        )
    };
    let key = |id: &str, extra: &str| format!("[[providers.p.keys]]\nid = \"{id}\"\n{extra}\n");
    let deepseek_key = |id: &str| key(id, "base_url = \"https://api.deepseek.com/v1\"");
    // Mixed endpoints are refused, naming the key that overrides the endpoint.
    let mixed = text("", &format!("{}{}", key("k1", ""), deepseek_key("k2")));
    let e = err(&mixed);
    assert!(e.starts_with("providers.p.keys[1].base_url"), "{e}");
    assert!(e.contains("keys[0]") && e.contains("keys[1]") && e.contains("send_reasoning"), "{e}");
    // Reversed, the overriding key comes first: the error still names it.
    let reversed = text("", &format!("{}{}", deepseek_key("k1"), key("k2", "")));
    let e = err(&reversed);
    assert!(e.starts_with("providers.p.keys[0].base_url"), "{e}");
    assert!(e.contains("keys[0]") && e.contains("keys[1]"), "{e}");
    // DeepSeek's own endpoint for the provider and another endpoint for a key is refused too.
    let deepseek_provider = format!(
        "[providers.p]\nbase_url = \"https://api.deepseek.com/v1\"\nmodel = \"m\"\napi_key_env = \"P_KEY\"\n{}{}",
        key("k1", "base_url = \"https://other.example/v1\""),
        key("k2", "")
    );
    let e = err(&deepseek_provider);
    assert!(e.starts_with("providers.p.keys[0].base_url"), "{e}");
    // send_reasoning = true makes every key replay, so mixed endpoints are fine.
    let forced = text("send_reasoning = true", &format!("{}{}", key("k1", ""), deepseek_key("k2")));
    assert!(Config::parse(&forced).is_ok());
    // A disabled key is never built: its endpoint does not matter.
    let disabled = key("k2", "base_url = \"https://api.deepseek.com/v1\"\nenabled = false");
    assert!(Config::parse(&text("", &format!("{}{}", key("k1", ""), disabled))).is_ok());
    // Homogeneous pools stay valid: every key on DeepSeek's API (on automatically) or elsewhere (off).
    let deepseek_k2 = key("k2", "base_url = \"https://api.deepseek.com/v1\"\napi_key_env = \"P_KEY_2\"");
    assert!(Config::parse(&text("", &format!("{}{}", deepseek_key("k1"), deepseek_k2))).is_ok());
    let both_other = format!("{}{}", key("k1", ""), key("k2", "base_url = \"https://other.example/v1\""));
    assert!(Config::parse(&text("", &both_other)).is_ok());
    // An endpoint left to the environment cannot be checked from the file; the hub checks built keys.
    let env_key = format!("{}{}", key("k1", ""), key("k2", "base_url_env = \"P_URL\""));
    assert!(Config::parse(&text("", &env_key)).is_ok());
}

#[test]
fn disabled_keys_are_ignored_under_account_scope_and_leave_billing_accounts() {
    let config = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            rate_scope = "account"
            streams = 16
            [providers.p.limits]
            max_concurrency = 16
            [[providers.p.keys]]
            id = "k1"
            api_key_env = "P_KEY_1"
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            enabled = false
            streams = 32
            limits = { max_concurrency = 32, max_rps = 5.0 }
        "#;
    let c = Config::parse(config).unwrap();
    assert_eq!(c.providers["p"].billing_accounts("p"), ["p"]);
    assert_eq!(c.accounts().keys().map(String::as_str).collect::<Vec<_>>(), ["p"]);
    assert_eq!(c.limiter_specs().keys().map(String::as_str).collect::<Vec<_>>(), ["p"]);
    // Enabled keys with different limits are still rejected under account scope.
    let enabled = config.replace("            enabled = false\n", "");
    let e = err(&enabled);
    assert!(e.starts_with("providers.p.keys[1].limits"), "{e}");
    // Streams may differ: they size each provider's own pool while the account's limiter is shared.
    let streams = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            rate_scope = "account"
            [providers.p.limits]
            max_concurrency = 64
            [[providers.p.keys]]
            id = "k1"
            api_key_env = "P_KEY_1"
            streams = 16
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            streams = 32
        "#;
    assert!(Config::parse(streams).is_ok());
    // Key scope allows different limits and streams, and a disabled key never conflicts.
    let key_scope = config.replace("            rate_scope = \"account\"\n", "");
    assert!(Config::parse(&key_scope).is_ok());
}

#[test]
fn account_scope_keys_across_providers_must_agree_on_limits_not_streams() {
    let provider = |id: &str, streams: u32, max_concurrency: u32| {
        let env = format!("{}_KEY", id.to_ascii_uppercase());
        format!(
            "[providers.{id}]\nbase_url = \"https://x/v1\"\nmodel = \"m\"\nrate_scope = \"account\"\n\
             [[providers.{id}.keys]]\nid = \"k1\"\napi_key_env = \"{env}\"\nbilling_account = \"shared\"\n\
             streams = {streams}\nlimits = {{ max_concurrency = {max_concurrency} }}\n"
        )
    };
    let same = Config::parse(&(provider("a", 8, 8) + &provider("b", 8, 8))).unwrap();
    assert_eq!(same.limiter_specs().keys().map(String::as_str).collect::<Vec<_>>(), ["shared"]);
    assert_eq!(same.accounts().keys().map(String::as_str).collect::<Vec<_>>(), ["shared"]);
    // Providers sharing one account limiter may size their own pools differently.
    let differing = Config::parse(&(provider("a", 8, 8) + &provider("b", 4, 8))).unwrap();
    assert_eq!(differing.limiter_specs().keys().map(String::as_str).collect::<Vec<_>>(), ["shared"]);
    let e = err(&(provider("a", 8, 8) + &provider("b", 8, 16)));
    assert!(e.starts_with("providers.b.keys[0].limits"), "{e}");
    // An explicit account-scope key beside a legacy provider of the account agrees on limits; streams may differ.
    let legacy = "[providers.a]\nbase_url = \"https://x/v1\"\nmodel = \"m\"\naccount = \"shared\"\nstreams = 8\n\
                  [providers.b]\nbase_url = \"https://x/v1\"\nmodel = \"m\"\nrate_scope = \"account\"\n\
                  [[providers.b.keys]]\nid = \"k1\"\napi_key_env = \"B_KEY\"\nbilling_account = \"shared\"\n\
                  streams = 4\n";
    assert!(Config::parse(legacy).is_ok());
    let bad_limits = legacy
        .replace("billing_account = \"shared\"\n", "billing_account = \"shared\"\nlimits = { max_concurrency = 16 }\n");
    let e = err(&bad_limits);
    assert!(e.starts_with("providers.b.keys[0].limits"), "{e}");
}

#[test]
fn streams_may_not_exceed_the_effective_max_concurrency() {
    let legacy = "[providers.p]\nbase_url = \"https://x/v1\"\nmodel = \"m\"\nstreams = 9\n\
                  [providers.p.limits]\nmax_concurrency = 8\n";
    let e = err(legacy);
    assert!(e.starts_with("providers.p.streams"), "{e}");
    assert!(e.contains("9") && e.contains("8"), "{e}");
    let equal = "[providers.p]\nbase_url = \"https://x/v1\"\nmodel = \"m\"\nstreams = 8\n\
                 [providers.p.limits]\nmax_concurrency = 8\n";
    assert!(Config::parse(equal).is_ok(), "the boundary is allowed");

    let pool = |keys: &str| {
        format!(
            "[providers.p]\nbase_url = \"https://x/v1\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n\
             streams = 64\n[providers.p.limits]\nmax_concurrency = 8\n{keys}"
        )
    };
    // Inherited provider defaults: 64 streams over 8 concurrency is rejected with the key and numbers.
    let inherited = pool("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\n");
    let e = err(&inherited);
    assert!(e.starts_with("providers.p.keys[0].streams"), "{e}");
    assert!(e.contains("k1") && e.contains("64") && e.contains("8"), "{e}");
    // A key override of max_concurrency allows the inherited streams; a key streams override at the
    // concurrency boundary is allowed, and one above it is rejected.
    let raised =
        pool("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\nlimits = { max_concurrency = 64 }\n");
    assert!(Config::parse(&raised).is_ok());
    let boundary = pool("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\nstreams = 8\n");
    assert!(Config::parse(&boundary).is_ok());
    let too_many = pool("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\nstreams = 9\n");
    let e = err(&too_many);
    assert!(e.starts_with("providers.p.keys[0].streams"), "{e}");
    assert!(e.contains("k1") && e.contains("9") && e.contains("8"), "{e}");
    // A disabled key is not checked.
    let disabled = pool("[[providers.p.keys]]\nid = \"k1\"\napi_key_env = \"P_KEY_1\"\nenabled = false\n");
    assert!(Config::parse(&disabled).is_ok());
}

#[test]
fn enabled_keys_of_one_provider_may_not_share_a_credential() {
    let provider = |keys: &str| {
        format!(
            "[providers.p]\nbase_url = \"https://api.example.com/v1\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n{keys}"
        )
    };
    let key = |id: &str, extra: &str| format!("[[providers.p.keys]]\nid = \"{id}\"\n{extra}\n");
    // Both inherit the provider's endpoint and key variable.
    let duplicate = provider(&format!("{}{}", key("k1", ""), key("k2", "")));
    let e = err(&duplicate);
    assert!(e.starts_with("providers.p.keys[1].api_key_env"), "{e}");
    assert!(e.contains("k1") && e.contains("k2") && e.contains("P_KEY"), "{e}");
    // One inherits and the other spells the same env var explicitly.
    let explicit = provider(&format!("{}{}", key("k1", ""), key("k2", "api_key_env = \"P_KEY\"")));
    assert!(err(&explicit).starts_with("providers.p.keys[1].api_key_env"));
    // Different spellings of one endpoint host are the same credential.
    let reworded = provider(&format!(
        "{}{}",
        key("k1", "base_url = \"https://API.EXAMPLE.com/v1\""),
        key("k2", "base_url = \"https://api.example.com/v2\"")
    ));
    assert!(err(&reworded).starts_with("providers.p.keys[1].api_key_env"));
    // A different env var or a different endpoint is a different credential.
    assert!(Config::parse(&provider(&format!("{}{}", key("k1", ""), key("k2", "api_key_env = \"P_KEY_2\"")))).is_ok());
    assert!(
        Config::parse(&provider(&format!("{}{}", key("k1", ""), key("k2", "base_url = \"https://other.example/v1\""))))
            .is_ok()
    );
    // A disabled duplicate is ignored.
    assert!(Config::parse(&provider(&format!("{}{}", key("k1", ""), key("k2", "enabled = false")))).is_ok());
    // An endpoint that comes only from base_url_env is not guessed at parse time.
    let env_provider = "[providers.p]\nbase_url_env = \"P_URL\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n\
                        [[providers.p.keys]]\nid = \"k1\"\n[[providers.p.keys]]\nid = \"k2\"\n";
    assert!(Config::parse(env_provider).is_ok());
    let env_key = provider(&format!("{}{}", key("k1", ""), key("k2", "base_url_env = \"P_URL\"")));
    assert!(Config::parse(&env_key).is_ok());
    // The same credential across two providers is allowed: only one provider's pool is checked.
    let cross = "[providers.p]\nbase_url = \"https://api.example.com/v1\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n\
                 [[providers.p.keys]]\nid = \"k1\"\n\
                 [providers.q]\nbase_url = \"https://api.example.com/v1\"\napi_key_env = \"P_KEY\"\nmodel = \"m\"\n\
                 [[providers.q.keys]]\nid = \"k1\"\n";
    assert!(Config::parse(cross).is_ok());
}
