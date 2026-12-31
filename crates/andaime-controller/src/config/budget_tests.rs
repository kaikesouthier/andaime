//! A budget is one for all providers of its account.

use super::*;
use crate::config::roles::ModelRef;
use crate::config::testkit::{RUN, SECOND_KEY, WORKER_POOL, err};
use crate::run::ModelRole;

#[test]
fn a_budget_caps_every_provider_of_its_account() {
    let c = Config::parse(&format!("{RUN}{SECOND_KEY}")).unwrap();
    assert_eq!(c.budgeted_account("deepseek-fast"), Some("deepseek"));
    assert_eq!(c.budgeted_account("deepseek"), Some("deepseek"));
    assert!(!c.is_budgeted("bulk") && !c.is_budgeted("nowhere"));
    // Its spend is priced, so it must have prices.
    let unpriced = format!("{RUN}{}", SECOND_KEY.split("[providers.deepseek-fast.prices]").next().unwrap());
    let e = err(&unpriced);
    assert!(e.starts_with("providers.deepseek-fast.prices") && e.contains("budget.deepseek"), "{e}");
    // One budget per account.
    let twice =
        format!("{RUN}{SECOND_KEY}\n[budget.deepseek-fast]\ntarget_dollars_per_day = 1.0\ncap_dollars_per_day = 2.0\n");
    let e = err(&twice);
    assert!(e.starts_with("budget.deepseek-fast") && e.contains("one budget per account"), "{e}");
    // No worker route on the paid account, whichever key of it.
    let worker = format!("{RUN}{SECOND_KEY}").replacen(
        "worker = { provider = \"bulk\", model = \"qwen\",",
        "worker = { provider = \"bulk\", model = \"qwen\", fallback = { provider = \"deepseek-fast\", model = \"f\" },",
        1,
    );
    assert!(err(&worker).starts_with("roles.worker.fallback.provider"), "{}", err(&worker));
}

#[test]
fn budgets_cover_key_billing_accounts() {
    let base = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            billing_account = "acct-b"
            [providers.q]
            base_url = "https://y/v1"
            api_key_env = "Q_KEY"
            model = "m"
            [providers.q.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.q.keys]]
            id = "k1"
            billing_account = "acct-b"
            [budget.p]
            target_dollars_per_day = 2.0
            cap_dollars_per_day = 5.0
            [budget.acct-b]
            target_dollars_per_day = 1.0
            cap_dollars_per_day = 2.0
        "#;
    let c = Config::parse(base).unwrap();
    assert_eq!(c.budget_accounts()["p"], "p");
    assert_eq!(c.budget_accounts()["acct-b"], "acct-b");
    assert!(c.is_budgeted("p") && c.is_budgeted("q"));
    // Two budgets for one billing account (through its keys included) are refused.
    let dup = format!("{base}\n[budget.q]\ntarget_dollars_per_day = 1.0\ncap_dollars_per_day = 2.0\n");
    let e = err(&dup);
    assert!(e.starts_with("budget.q") && e.contains("one budget per account"), "{e}");
    // Every provider billing the account must be priced.
    let unpriced = base.replace(
        "            [providers.p.prices]\n            input_cache_hit = 0.0\n            input_cache_miss = 1.0\n            output = 2.0\n",
        "",
    );
    let e = err(&unpriced);
    assert!(e.starts_with("providers.p.prices") && e.contains("budget."), "{e}");
    // A billing account no provider/key has cannot be budgeted.
    let nobody = format!("{base}\n[budget.nobody]\ntarget_dollars_per_day = 1.0\ncap_dollars_per_day = 2.0\n");
    assert!(err(&nobody).starts_with("budget.nobody"), "{}", err(&nobody));
}

#[test]
fn disabled_keys_add_no_billing_accounts_or_budget_requirements() {
    let base = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            billing_account = "acct-a"
            [[providers.p.keys]]
            id = "k2"
            billing_account = "acct-d"
            enabled = false
        "#;
    let c = Config::parse(base).unwrap();
    assert_eq!(c.providers["p"].billing_accounts("p"), ["acct-a"]);
    assert_eq!(c.accounts().keys().map(String::as_str).collect::<Vec<_>>(), ["acct-a"]);
    assert_eq!(c.limiter_specs().keys().map(String::as_str).collect::<Vec<_>>(), ["p/k1"]);
    assert!(!c.provider_bills_account("p", "acct-d"));
    assert_eq!(c.budget_account("acct-d"), None);
    assert_eq!(c.budget_account("acct-a"), Some("acct-a".into()));
    // A budget naming only the disabled key's account fails clearly, naming the provider.
    let e = err(&format!("{base}\n[budget.acct-d]\ntarget_dollars_per_day = 1.0\ncap_dollars_per_day = 2.0\n"));
    assert!(e.starts_with("budget.acct-d"), "{e}");
    assert!(e.contains("providers.p") && e.contains("disabled"), "{e}");
    // The disabled key's account needs no price or budget; an enabled key's account does.
    let unpriced = base.replace(
        "            [providers.p.prices]\n            input_cache_hit = 0.0\n            input_cache_miss = 1.0\n            output = 2.0\n",
        "",
    );
    assert!(Config::parse(&unpriced).is_ok());
    let e = err(&format!("{unpriced}\n[budget.acct-a]\ntarget_dollars_per_day = 1.0\ncap_dollars_per_day = 2.0\n"));
    assert!(e.starts_with("providers.p.prices"), "{e}");
}

#[test]
fn a_budget_named_after_a_split_provider_says_which_accounts_to_budget() {
    let base = r#"
            [providers.p]
            base_url = "https://x/v1"
            api_key_env = "P_KEY"
            model = "m"
            [providers.p.prices]
            input_cache_hit = 0.0
            input_cache_miss = 1.0
            output = 2.0
            [[providers.p.keys]]
            id = "k1"
            api_key_env = "P_KEY_1"
            billing_account = "acct-a"
            [[providers.p.keys]]
            id = "k2"
            api_key_env = "P_KEY_2"
            billing_account = "acct-b"
            [budget.p]
            target_dollars_per_day = 1.0
            cap_dollars_per_day = 2.0
        "#;
    let e = err(base);
    assert!(e.starts_with("budget.p"), "{e}");
    assert!(e.contains("acct-a") && e.contains("acct-b"), "{e}");
    assert!(e.contains("[budget.acct-a]") && e.contains("[budget.acct-b]"), "{e}");
}

#[test]
fn a_worker_pool_route_on_a_budgeted_provider_needs_explicit_opt_in() {
    let e = err(WORKER_POOL);
    assert!(e.starts_with("roles.worker.pool[0].provider"), "{e}");
    assert!(e.contains("allow_budgeted"), "{e}");
    // Default false preserves the old rule: no paid route for workers.
    let inline = WORKER_POOL.replace(
        "pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]",
        "pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]\n        allow_budgeted = true",
    );
    let c = Config::parse(&inline).unwrap();
    let worker = c.roles.get(ModelRole::Worker).unwrap();
    assert!(worker.allow_budgeted);
    assert_eq!(worker.pool, [ModelRef { provider: "yuca".into(), model: "deepseek-v4.1-flash".into() }]);
    // Also accepted as [[roles.worker.pool]] array-of-tables form.
    let tables = WORKER_POOL.replace(
        "        pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]",
        "        allow_budgeted = true\n        [[roles.worker.pool]]\n        provider = \"yuca\"\n        model = \"deepseek-v4.1-flash\"",
    );
    assert_eq!(Config::parse(&tables).unwrap().roles.worker.unwrap().pool, worker.pool);
    // A master pool route on another budgeted provider needs allow_budgeted = true.
    let master_pool = format!(
        "{}\n[providers.master-paid]\nbase_url = \"https://m.example/v1\"\nmodel = \"m\"\naccount = \"yuca\"\nstreams = 32\n\
         [providers.master-paid.prices]\ninput_cache_hit = 0.05\ninput_cache_miss = 0.5\noutput = 1.5\n",
        WORKER_POOL.replace(
            "        pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]",
            "        allow_budgeted = true"
        )
    ) + "\n[roles.master]\nprovider = \"yuca\"\nmodel = \"deepseek-v4.1-flash\"\n\
         pool = [{ provider = \"master-paid\", model = \"m\" }]\n";
    let e = err(&master_pool);
    assert!(e.starts_with("roles.master.pool[0].provider") && e.contains("allow_budgeted"), "{e}");
    let allowed = master_pool.replacen(
        "provider = \"yuca\"\nmodel = \"deepseek-v4.1-flash\"\n",
        "provider = \"yuca\"\nmodel = \"deepseek-v4.1-flash\"\nallow_budgeted = true\n",
        1,
    );
    let c = Config::parse(&allowed).unwrap();
    assert!(c.roles.master.as_ref().unwrap().allow_budgeted);
    assert_eq!(c.roles.master.unwrap().pool.len(), 1, "a budgeted second control route is allowed with opt-in");
}
