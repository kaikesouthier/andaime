//! A whole file is read, and what is wrong in it is named.

use super::testkit::{RUN, err};
use super::*;
use crate::run::{GateSettings, ModelRole};
use crate::sandbox::NetProfile;
use andaime_agent::{LadderConfig, Playbook, Role};
use andaime_provider::{Lane, Limits};
use std::time::Duration;

#[test]
fn a_port_bound_to_one_address_puts_it_in_the_certificate() {
    let c =
        Config::parse("[controller]\npanel_listen = \"10.0.0.5:7300\"\nworker_listen = \"0.0.0.0:7301\"\n").unwrap();
    let names = c.cert_names();
    assert!(names.contains(&"10.0.0.5".to_owned()), "audit 17: the admin CLI dials it");
    assert!(!names.contains(&"0.0.0.0".to_owned()));
}

#[test]
fn a_file_is_known_to_name_no_project() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("andaime.toml");
    let none = |text: &str| {
        std::fs::write(&path, text).unwrap();
        Config::load(&path).unwrap().names_no_project
    };
    assert!(none("") && none("[controller]\npanel_tls = false\n[sandbox]\nenabled = true\n"));
    assert!(!none("[project]\nname = \"linkshort\"\n"));
    assert!(!none("[[clusters]]\nid = \"build\"\nmaster = \"build\"\n"));
}

#[test]
fn an_empty_file_gives_defaults() {
    let c = Config::parse("").unwrap();
    assert_eq!(c.controller.panel_listen.port(), 7300);
    assert_eq!(c.controller.store_sync, StoreSync::Full);
    assert_eq!(c.clusters.len(), 6);
    assert_eq!(c.project.phases, ["discover", "build", "harden", "run"]);
}

#[test]
fn store_sync_is_an_explicit_opt_in() {
    let c = Config::parse("[controller]\nstore_sync = \"normal\"").unwrap();
    assert_eq!(c.controller.store_sync, StoreSync::Normal);
    assert!(err("[controller]\nstore_sync = \"off\"").contains("store_sync"));
}

#[test]
fn clusters_and_providers_are_read() {
    let c = Config::parse(
        r#"
            [project]
            name = "hostforge"
            [[clusters]]
            id = "store"
            master = "build"
            [providers.main]
            base_url = "https://bulk.example/v1"
            api_key_env = "ANDAIME_MAIN_KEY"
            model = "big"
            [providers.main.limits]
            max_concurrency = 64
            max_rps = 10
            reserve_for_control = 4
            "#,
    )
    .unwrap();
    assert_eq!(c.clusters[0].name, "store", "the name defaults to the id");
    assert_eq!(c.clusters[0].master, Master::Build);
    assert_eq!(c.providers["main"].limits.max_concurrency, 64);
    assert_eq!(c.providers["main"].lane, Lane::Bulk);
}

#[test]
fn the_example_file_is_valid() {
    let c = Config::parse(include_str!("../../../../andaime.example.toml")).unwrap();
    assert_eq!(c.clusters.len(), 9);
    let bulk = &c.providers["bulk"];
    assert_eq!(bulk.account_id("bulk"), "bulk");
    // The example spells out the measured defaults, so the two cannot drift apart.
    assert_eq!(bulk.limits, Limits { reserve_for_control: 4, ..Limits::default() });
    assert_eq!(c.providers["deepseek"].lane, Lane::Control);
    assert!(c.providers["deepseek"].send_reasoning);
    assert_eq!(c.accounts().keys().collect::<Vec<_>>(), ["bulk", "deepseek"]);
    // Every profile its clusters name is defined; sandboxes stay off until the owner turns them on.
    let profiles = c.profiles().unwrap();
    let names: Vec<&str> = profiles.keys().map(String::as_str).collect();
    assert_eq!(names, ["builders-allowlist", "direct", "offline", "research-pool", "wg-staging"]);
    assert!(
        matches!(&profiles["builders-allowlist"], NetProfile::Allowlist { hosts, .. } if hosts.contains(&"pypi.org".to_owned()))
    );
    assert_eq!(c.sandbox, SandboxSection { cpus: 2.0, ..SandboxSection::default() });
    assert_eq!(c.sandbox_plan().unwrap(), None);
}

#[test]
fn every_error_names_its_key() {
    assert!(err("[controller]\npanel_listn = \"x\"").contains("panel_listn"));
    assert!(err("[controller]\npanel_listen = \"nowhere\"").contains("panel_listen"));
    assert!(err("[[clusters]]\nid = \"x\"\nmaster = \"boss\"").contains("master"));
    let cases = [
        ("[controller]\ndata_dir = \"relative\"", "controller.data_dir"),
        ("[controller]\nworker_listen = \"0.0.0.0:7300\"", "controller.worker_listen"),
        ("[controller]\nheartbeat_secs = 0", "controller.heartbeat_secs"),
        ("[controller]\nkeep_output_days = 0", "controller.keep_output_days"),
        ("[controller]\nkeep_messages_days = 0", "controller.keep_messages_days"),
        ("[controller]\noffline_after_secs = 15", "controller.offline_after_secs"),
        ("[controller]\nmax_running_projects = 0", "controller.max_running_projects"),
        ("[project]\nname = \"Has Spaces\"", "project.name"),
        ("[desk]\nevery_secs = 0", "desk.every_secs"),
        ("[desk]\nevery_secs = 3601", "desk.every_secs"),
        ("[critic]\nspecialists = [\"words\", \"nobody\"]", "critic.specialists: there is no `nobody`"),
        ("[[clusters]]\nid = \"a\"\n[[clusters]]\nid = \"a\"", "clusters[1].id"),
        ("[providers.p]\nmodel = \"m\"", "providers.p.base_url"),
        ("[providers.p]\nbase_url = \"ftp://x\"\nmodel = \"m\"", "providers.p.base_url"),
        ("[providers.p]\nbase_url = \"https://x\"\nbase_url_env = \"X\"\nmodel = \"m\"", "providers.p.base_url"),
        ("[providers.p]\nbase_url = \"https://x\"\napi_key_env = \"lower\"\nmodel = \"m\"", "providers.p.api_key_env"),
        ("[providers.p]\nbase_url = \"https://x\"", "providers.p.model"),
        (
            "[providers.p]\nbase_url = \"https://x\"\nmodel = \"m\"\n[providers.p.limits]\nmax_concurrency = 0",
            "providers.p.limits",
        ),
    ];
    for (text, key) in cases {
        let e = err(text);
        assert!(e.starts_with(key), "{text:?} gave {e:?}, expected it to name {key}");
    }
}

#[test]
fn all_types_of_agents_are_on_until_somebody_names_them() {
    let all = Config::parse("").unwrap();
    assert!(all.critic.has("facts") && all.critic.has("words"));
    let some = Config::parse("[critic]\nspecialists = [\"words\"]").unwrap();
    assert!(!some.critic.has("facts") && some.critic.has("words"));
    assert!(!Config::parse("[critic]\nspecialists = []").unwrap().critic.has("words"));
}

#[test]
fn the_linkshort_example_is_valid() {
    let c = Config::parse(include_str!("../../../../examples/linkshort/andaime.toml")).unwrap();
    assert_eq!(c.project.exclude_workers, ["w-01"]);
    assert_eq!((c.providers["bulk"].streams, c.providers["deepseek"].streams), (24, 4));
    assert!(c.providers["deepseek"].send_reasoning);
    let b = &c.budget["deepseek"];
    assert_eq!((b.target_dollars_per_day, b.cap_dollars_per_day), (2.0, 5.0));
    for role in [ModelRole::Overseer, ModelRole::Desk, ModelRole::Master, ModelRole::Watchdog] {
        assert_eq!(c.roles.get(role).unwrap().provider, "deepseek", "DeepSeek runs every control role");
    }
    assert_eq!(c.roles.get(ModelRole::Desk), c.roles.get(ModelRole::Overseer), "the desk takes the overseer's");
    assert_eq!(c.desk, DeskSection { enabled: true, every_secs: 60 }, "the desk is on by default");
    let off = Config::parse("[desk]\nenabled = false").unwrap();
    assert!(!off.desk.enabled);
    assert_eq!(c.roles.get(ModelRole::Worker).unwrap().provider, "bulk", "the bulk provider runs the workers");
    let r = c.run_settings(Path::new("examples/linkshort")).unwrap();
    assert_eq!(r.clusters.iter().map(|c| (c.role, c.agents)).collect::<Vec<_>>(), [(Role::Builder, 6)]);
    assert_eq!(r.done_test.as_deref(), Some("python3 -m unittest discover -s acceptance -t ."));
    let checks: Vec<(&str, u32)> = r.checks.iter().map(|c| (c.name.as_str(), c.timeout_secs)).collect();
    assert_eq!(checks, [("unit", 300), ("acceptance-unchanged", 30)]);
    let prices = c.providers["deepseek"].prices.unwrap();
    assert_eq!((prices.input_cache_hit, prices.input_cache_miss, prices.output), (0.006, 0.30, 1.20));
}

#[test]
fn roles_budgets_and_run_settings_are_read() {
    let c = Config::parse(RUN).unwrap();
    assert_eq!(c.providers["bulk"].streams, 24);
    assert_eq!(c.providers["deepseek"].streams, 4, "streams default to 4");
    assert_eq!(c.providers["deepseek"].prices.unwrap().output, 1.1);
    assert_eq!(
        c.budget["deepseek"].balance_url("https://ds.example/").as_deref(),
        Some("https://ds.example/user/balance")
    );
    assert_eq!(c.budget["deepseek"].balance_floor, 20.0);
    let unset = Config::parse(&RUN.replacen("balance_floor = 20.0", "", 1)).unwrap();
    assert_eq!(unset.budget["deepseek"].balance_floor, DEFAULT_BALANCE_FLOOR, "$15 unless set");
    let off = Config::parse(&RUN.replacen("balance_floor = 20.0", "balance_floor = 0", 1)).unwrap();
    assert_eq!(off.budget["deepseek"].balance_floor, 0.0, "0 turns the alarm off");
    let worker = c.roles.get(ModelRole::Worker).unwrap();
    assert_eq!(worker.main(), ModelRef { provider: "bulk".into(), model: "qwen".into() });
    assert_eq!(worker.rescue.as_ref().unwrap().model, "kimi");
    assert_eq!(c.roles.get(ModelRole::Watchdog).unwrap().model, "deepseek-flash");
    assert_eq!(c.clusters[0].role, Some(Role::Builder), "validation fills in the role");
    assert_eq!(c.clusters[1].role, Some(Role::Researcher), "a research master gives researchers");

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("playbooks")).unwrap();
    std::fs::write(dir.path().join("playbooks/audit.md"), "Read the diff twice.").unwrap();
    let r = c.run_settings(dir.path()).unwrap();
    assert_eq!((r.project.as_str(), r.goal.as_str()), ("linkshort", "a link shortener"));
    assert_eq!(r.done_test.as_deref(), Some("pytest -q"));
    assert_eq!(r.checks.len(), 2);
    assert_eq!((r.checks[0].timeout_secs, r.checks[1].timeout_secs), (600, 900));
    assert_eq!(r.exclude_workers, ["w-01"]);
    assert_eq!(
        (r.max_send_backs, r.review_every, r.max_turns, r.compact_at_pct),
        (3, Duration::from_secs(900), 200, 60)
    );
    assert_eq!(r.ladder, LadderConfig::default());
    assert_eq!(r.gate, GateSettings::default(), "gate preflight and cache stay off by default");
    assert!(r.checks.iter().all(|c| !c.pre_gate && c.cache.is_none()));
    let roles: Vec<(Role, u32)> = r.clusters.iter().map(|c| (c.role, c.agents)).collect();
    assert_eq!(roles, [(Role::Builder, 6), (Role::Researcher, 2), (Role::Auditor, 0)]);
    assert_eq!(r.clusters[0].playbook.name, "default");
    assert_eq!(r.clusters[0].playbook.text, DEFAULT_PLAYBOOK);
    assert_eq!(r.clusters[2].playbook, Playbook { name: "audit".into(), text: "Read the diff twice.".into() });
}

#[test]
fn run_settings_need_a_goal_and_readable_playbooks() {
    let dir = tempfile::tempdir().unwrap();
    let c = Config::parse(RUN).unwrap();
    let e = c.run_settings(dir.path()).unwrap_err();
    assert!(matches!(&e, ConfigError::Read { path, .. } if path.ends_with("audit.md")), "{e}");
    let e = Config::parse("").unwrap().run_settings(dir.path()).unwrap_err().to_string();
    assert!(e.starts_with("project.goal"), "{e}");
}

#[test]
fn every_new_rule_names_its_key() {
    let run = |from: &str, to: &str| {
        assert!(RUN.contains(from), "{from}");
        err(&RUN.replacen(from, to, 1))
    };
    let cases = [
        ("done_test = \"pytest -q\"", "done_test = \" \"", "project.done_test"),
        ("timeout_secs = 900", "timeout_secs = 0", "project.checks[1].timeout_secs"),
        ("name = \"unit\"", "name = \"lint\"", "project.checks[1].name"),
        ("command = \"ruff check .\"", "command = \"\"", "project.checks[0].command"),
        ("exclude_workers = [\"w-01\"]", "exclude_workers = [\"\"]", "project.exclude_workers[0]"),
        ("goal = \"a link shortener\"", "goal = \"x\"\nreview_every_mins = 0", "project.review_every_mins"),
        ("goal = \"a link shortener\"", "goal = \"x\"\nmax_turns = 0", "project.max_turns"),
        ("goal = \"a link shortener\"", "goal = \"x\"\ncompact_at_pct = 99", "project.compact_at_pct"),
        ("goal = \"a link shortener\"", "goal = \"x\"\ngate_parallelism = 0", "project.gate_parallelism"),
        ("goal = \"a link shortener\"", "goal = \"x\"\ngate_batch_size = 9", "project.gate_batch_size"),
        ("goal = \"a link shortener\"", "goal = \"x\"\ngate_per_worker = 17", "project.gate_per_worker"),
        ("role = \"auditor\"", "role = \"overseer\"", "clusters[2].role"),
        ("agents = 6", "agents = 1000", "clusters[0].agents"),
        ("streams = 24", "streams = 0", "providers.bulk.streams"),
        ("context_window = 50000", "context_window = 100", "providers.bulk.context_window"),
        ("max_tokens = 8000", "max_tokens = 60000", "providers.bulk.max_tokens"),
        ("output = 1.1", "output = -1", "providers.deepseek.prices.output"),
        ("[budget.deepseek]", "[budget.nobody]", "budget.nobody"),
        ("target_dollars_per_day = 2.0", "target_dollars_per_day = 0.0", "budget.deepseek.target_dollars_per_day"),
        ("cap_dollars_per_day = 5.0", "cap_dollars_per_day = 1.0", "budget.deepseek.cap_dollars_per_day"),
        ("balance_url = \"/user/balance\"", "balance_url = \"user/balance\"", "budget.deepseek.balance_url"),
        ("balance_floor = 20.0", "balance_floor = -1.0", "budget.deepseek.balance_floor"),
        ("balance_floor = 20.0", "balance_floor = nan", "budget.deepseek.balance_floor"),
        ("overseer = { provider = \"deepseek\"", "overseer = { provider = \"nowhere\"", "roles.overseer.provider"),
        (
            "watchdog = { provider = \"deepseek\", model = \"deepseek-flash\" }",
            "watchdog = { provider = \"deepseek\", model = \" \" }",
            "roles.watchdog.model",
        ),
        (
            "overseer = { provider = \"deepseek\", model = \"deepseek-v4-pro\" }",
            "overseer = { provider = \"deepseek\", model = \"x\", fallback = { provider = \"deepseek\", model = \"f\" } }",
            "roles.overseer.fallback.provider",
        ),
        ("rescue = { provider = \"bulk\"", "rescue = { provider = \"deepseek\"", "roles.worker.rescue"),
        (
            "rescue = { provider = \"bulk\", model = \"kimi\" }",
            "rescue = { provider = \"gone\", model = \"kimi\" }",
            "roles.worker.rescue.provider",
        ),
        ("worker = { provider = \"bulk\"", "worker = { provider = \"deepseek\"", "roles.worker.provider"),
        (
            "worker = { provider = \"bulk\", model = \"qwen\",",
            "worker = { provider = \"bulk\", model = \"qwen\", fallback = { provider = \"deepseek\", model = \"f\" },",
            "roles.worker.fallback.provider",
        ),
        (
            "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
            "master = { provider = \"deepseek\", model = \"m\", fallback = { provider = \"deepseek\", model = \"f\" } }",
            "roles.master.fallback.provider",
        ),
    ];
    for (from, to, key) in cases {
        let e = run(from, to);
        assert!(e.starts_with(key), "{to:?} gave {e:?}, expected it to name {key}");
    }
    let no_worker = RUN.replacen(
        "worker = { provider = \"bulk\", model = \"qwen\", rescue = { provider = \"bulk\", model = \"kimi\" } }",
        "",
        1,
    );
    assert!(err(&no_worker).starts_with("roles.worker"), "a budgeted master needs a worker to move to");
    let unpriced = RUN.replacen("[providers.deepseek.prices]", "[providers.deepseek.unpriced]", 1);
    assert!(err(&unpriced).contains("unpriced"), "unknown keys are refused");
    let no_prices = RUN
        .replacen("[providers.deepseek.prices]\n        input_cache_hit = 0.07\n        input_cache_miss = 0.27\n        output = 1.1\n", "", 1);
    assert!(err(&no_prices).starts_with("budget.deepseek"), "a budget needs prices: {}", err(&no_prices));
    let missing_price = RUN.replacen("        output = 1.1\n", "", 1);
    assert!(err(&missing_price).contains("output"), "every price is required");
    let split = "[providers.a]\nbase_url = \"https://x\"\nmodel = \"m\"\naccount = \"acct\"\nstreams = 2\n\
                 [providers.b]\nbase_url = \"https://x\"\nmodel = \"m\"\naccount = \"acct\"\nstreams = 3\n";
    assert!(err(split).starts_with("providers.b.streams"), "{}", err(split));
}

#[test]
fn a_run_needs_roles_and_a_goal_and_playbooks_are_read_next_to_the_file() {
    let mut cfg = Config::default();
    assert!(!cfg.wants_run());
    cfg.project.goal = "Build it.".into();
    assert!(!cfg.wants_run(), "no [roles]: the panel and the workers only");
    cfg.roles.worker = Some(RoleSection {
        provider: "p".into(),
        model: "m".into(),
        pool: Vec::new(),
        fallback: None,
        rescue: None,
        choices: Vec::new(),
        allow_budgeted: false,
    });
    assert!(cfg.wants_run());
    cfg.project.goal = "  ".into();
    assert!(!cfg.wants_run());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("andaime.toml");
    std::fs::write(&path, "[project]\nname = \"demo\"\n").unwrap();
    assert_eq!(Config::load(&path).unwrap().base_dir, dir.path());
}
