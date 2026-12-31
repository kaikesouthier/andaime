//! Who serves a role, and who serves it when the first cannot.

use super::*;
use crate::config::testkit::{RUN, WORKER_POOL, err};
use crate::config::written::project_config_toml;
use std::path::Path;

#[test]
fn a_projects_agents_work_with_one_of_the_models_the_settings_allow() {
    let text = "[providers.p]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
                [providers.q]\nbase_url = \"http://127.0.0.1:8/v1\"\nmodel = \"m\"\n\
                [roles.worker]\nprovider = \"p\"\nmodel = \"m\"\nfallback = { provider = \"p\", model = \"other\" }\n\
                pool = [{ provider = \"q\", model = \"theirs\" }, { provider = \"q\", model = \"m\" }]\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    project.roles = None;
    cfg.works_with(&mut project, "other").unwrap();
    let worker = cfg.effective_config(&project).roles.worker.unwrap();
    assert_eq!((worker.model.as_str(), worker.fallback), ("other", None), "it and no other");
    cfg.works_with(&mut project, "m").unwrap();
    let worker = cfg.effective_config(&project).roles.worker.unwrap();
    let pool: Vec<(&str, &str)> = worker.pool.iter().map(|r| (r.provider.as_str(), r.model.as_str())).collect();
    assert_eq!((worker.model.as_str(), &worker.fallback), ("m", &None), "the usual one, and still no other");
    assert_eq!(pool, [("q", "m")], "whoever serves it");
    let said = cfg.works_with(&mut project, "dear").unwrap_err();
    assert!(said.contains("the settings allow m, other, theirs"), "{said}");
    assert!(cfg.works_with(&mut project, "other,").is_err(), "a comma with nothing behind it");
    cfg.works_with(&mut project, "theirs, other, theirs").unwrap();
    let worker = cfg.effective_config(&project).roles.worker.unwrap();
    assert_eq!(
        (worker.models(), worker.fallback.as_ref()),
        (vec!["theirs", "other"], None),
        "two, and the first is preferred"
    );
    cfg.works_with(&mut project, "").unwrap();
    assert_eq!(project.roles, None, "all of them, like every project");
}

#[test]
fn a_project_tied_to_a_server_has_it_in_every_role_and_keeps_it() {
    let text = "[providers.own]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
                [providers.far]\nbase_url = \"http://127.0.0.1:8/v1\"\nmodel = \"n\"\n\
                [roles]\noverseer = { provider = \"far\", model = \"n\" }\n\
                audit = { provider = \"far\", model = \"n\", pool = [{ provider = \"own\", model = \"m\" }] }\n\
                worker = { provider = \"far\", model = \"n\", fallback = { provider = \"own\", model = \"m\" } }\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    project.project.ai_only = vec!["own".into()];
    cfg.validate_project_config(&mut project).unwrap();
    // What is stored is what the next start reads.
    let stored: toml::Value = toml::from_str(&project_config_toml(&project).unwrap()).unwrap();
    assert_eq!(stored["project"]["ai_only"].as_array().unwrap().len(), 1);
    let roles = cfg.effective_config(&project).roles;
    for role in [ModelRole::Overseer, ModelRole::Desk, ModelRole::Audit, ModelRole::Worker] {
        let held = roles.get(role).unwrap();
        assert_eq!((held.provider.as_str(), held.pool.len(), &held.fallback), ("own", 0, &None), "{role:?}");
    }
    project.project.ai_only = vec!["own".into(), "none".into()];
    let said = cfg.validate_project_config(&mut project).unwrap_err().to_string();
    assert!(said.contains("project.ai_only") && said.contains("far (n), own (m)"), "{said}");
}

#[test]
fn a_choice_is_only_for_the_project_that_names_it() {
    let text = "[providers.p]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
                [roles.worker]\nprovider = \"p\"\nmodel = \"m\"\nchoices = [{ provider = \"p\", model = \"rare\" }]\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    project.roles = None;
    assert_eq!(cfg.effective_config(&project).roles.worker.unwrap().models(), ["m"], "nobody gets it unasked");
    cfg.works_with(&mut project, "rare").unwrap();
    project.project.ai_only = vec!["rare".into()];
    assert_eq!(cfg.effective_config(&project).roles.worker.unwrap().models(), ["rare"]);
    assert!(cfg.works_with(&mut project, "dear").unwrap_err().contains("allow m, rare"));
    let twice = text.replace("\"rare\"", "\"m\"");
    assert!(err(&twice).starts_with("roles.worker.choices[0]"), "{}", err(&twice));
    let other = format!(
        "{text}[roles.planner]\nprovider = \"p\"\nmodel = \"m\"\n\
                         choices = [{{ provider = \"p\", model = \"rare\" }}]\n"
    );
    assert!(err(&other).starts_with("roles.planner.choices[0]"), "{}", err(&other));
}

#[test]
fn control_roles_take_fallbacks_and_paid_fallback_needs_opt_in() {
    // An unbudgeted fallback is accepted for a control role without any opt-in.
    let free = RUN.replacen(
        "overseer = { provider = \"deepseek\", model = \"deepseek-v4-pro\" }",
        "overseer = { provider = \"deepseek\", model = \"x\", fallback = { provider = \"bulk\", model = \"q\" } }",
        1,
    );
    let c = Config::parse(&free).unwrap();
    let overseer = c.roles.get(ModelRole::Overseer).unwrap();
    assert_eq!(overseer.fallback, Some(ModelRef { provider: "bulk".into(), model: "q".into() }));
    // A paid fallback needs allow_budgeted = true, and then parses.
    let paid = RUN.replacen(
        "overseer = { provider = \"deepseek\", model = \"deepseek-v4-pro\" }",
        "overseer = { provider = \"deepseek\", model = \"x\", allow_budgeted = true, fallback = { provider = \"bulk\", model = \"q\" } }",
        1,
    );
    let c = Config::parse(&paid).unwrap();
    assert!(c.roles.get(ModelRole::Overseer).unwrap().allow_budgeted);
    // A master on an unbudgeted primary may opt in to a paid fallback and pool.
    let master = paid.replacen(
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
        "master = { provider = \"bulk\", model = \"qwen\", allow_budgeted = true, \
         fallback = { provider = \"deepseek\", model = \"deepseek-flash\" }, \
         pool = [{ provider = \"deepseek\", model = \"deepseek-v4-pro\" }] }",
        1,
    );
    let c = Config::parse(&master).unwrap();
    let m = c.roles.get(ModelRole::Master).unwrap();
    assert!(m.allow_budgeted && m.fallback.is_some() && m.pool.len() == 1);
}

#[test]
fn planner_and_audit_roles_are_optional_and_fall_back_to_the_master() {
    let c = Config::parse(RUN).unwrap();
    assert_eq!(c.roles.get(ModelRole::Planner), c.roles.get(ModelRole::Master), "planner falls back to master");
    assert_eq!(c.roles.get(ModelRole::Audit), c.roles.get(ModelRole::Master), "audit falls back to master");
    assert_eq!(role_key(ModelRole::Planner), "planner");
    assert_eq!(role_key(ModelRole::Audit), "audit");

    // Explicit planner and audit routes: own provider/model/pool/fallback/rescue.
    let explicit = RUN.replacen(
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }\n\
         planner = { provider = \"bulk\", model = \"qwen\", allow_budgeted = true, \
         pool = [{ provider = \"deepseek\", model = \"deepseek-flash\" }] }\n\
         audit = { provider = \"deepseek\", model = \"deepseek-v4-pro\", \
         fallback = { provider = \"bulk\", model = \"kimi\" }, rescue = { provider = \"bulk\", model = \"qwen\" } }",
        1,
    );
    let c = Config::parse(&explicit).unwrap();
    assert_eq!(c.roles.get(ModelRole::Planner).unwrap().provider, "bulk");
    assert_eq!(c.roles.get(ModelRole::Audit).unwrap().model, "deepseek-v4-pro");
    assert_eq!(c.roles.get(ModelRole::Master).unwrap().model, "deepseek-flash");
    assert_eq!(c.roles.audit.as_ref().unwrap().rescue.as_ref().unwrap().model, "qwen");

    // Per-project overrides replace planner and audit independently.
    let overrides =
        RolesSection { planner: c.roles.planner.clone(), audit: c.roles.audit.clone(), ..RolesSection::default() };
    let merged = Config::parse(RUN).unwrap().merged_roles(Some(&overrides));
    assert_eq!(merged.get(ModelRole::Planner).unwrap().provider, "bulk");
    assert_eq!(merged.get(ModelRole::Audit).unwrap().model, "deepseek-v4-pro");

    // The master's budget rules apply to explicit planner and audit sections.
    let paid_fallback = RUN.replacen(
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }\n\
         planner = { provider = \"deepseek\", model = \"x\", fallback = { provider = \"deepseek\", model = \"y\" } }",
        1,
    );
    let e = err(&paid_fallback);
    assert!(e.starts_with("roles.planner.fallback.provider"), "{e}");
    let paid_pool = RUN.replacen(
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
        "master = { provider = \"deepseek\", model = \"deepseek-flash\" }\n\
         audit = { provider = \"deepseek\", model = \"x\", pool = [{ provider = \"deepseek\", model = \"y\" }] }",
        1,
    );
    let e = err(&paid_pool);
    assert!(e.starts_with("roles.audit.pool[0].provider"), "{e}");
    let paid_planner_no_worker = RUN
        .replacen(
            "master = { provider = \"deepseek\", model = \"deepseek-flash\" }",
            "master = { provider = \"bulk\", model = \"qwen\" }\n\
             planner = { provider = \"deepseek\", model = \"x\" }",
            1,
        )
        .replacen(
            "worker = { provider = \"bulk\", model = \"qwen\", rescue = { provider = \"bulk\", model = \"kimi\" } }",
            "",
            1,
        );
    let e = err(&paid_planner_no_worker);
    assert!(e.starts_with("roles.worker"), "{e}");

    // Round trip through the project file keeps both roles.
    let base = Config::parse(RUN).unwrap();
    let mut p = base.legacy_project_config();
    p.project.goal = "a link shortener".into();
    p.roles = Some(RolesSection {
        planner: c.roles.planner.clone(),
        audit: c.roles.audit.clone(),
        ..RolesSection::default()
    });
    let text = project_config_toml(&p).unwrap();
    assert!(text.contains("[roles.planner]") && text.contains("[roles.audit]"), "{text}");
    let back = base.parse_project_config_text(Path::new("project.toml"), &text).unwrap();
    assert_eq!(back.roles.as_ref().unwrap().planner, c.roles.planner);
    assert_eq!(back.roles.as_ref().unwrap().audit, c.roles.audit);
}

#[test]
fn pool_routes_are_validated_and_must_be_unique() {
    let base = r#"
            [providers.a]
            base_url = "https://a.example/v1"
            model = "m1"
            [providers.b]
            base_url = "https://b.example/v1"
            model = "m2"
            [roles.worker]
            provider = "a"
            model = "m1"
            pool = [{ provider = "b", model = "m2" }]
        "#;
    let c = Config::parse(base).unwrap();
    assert_eq!(c.roles.worker.as_ref().unwrap().pool.len(), 1);
    // Absent pool is backward compatible and empty.
    let legacy = Config::parse(
        "[providers.a]\nbase_url = \"https://a.example/v1\"\nmodel = \"m1\"\n\
         [roles.worker]\nprovider = \"a\"\nmodel = \"m1\"",
    )
    .unwrap();
    assert!(legacy.roles.worker.unwrap().pool.is_empty());
    let cases = [
        (
            "pool = [{ provider = \"b\", model = \"m2\" }]",
            "pool = [{ provider = \"missing\", model = \"m2\" }]",
            "roles.worker.pool[0].provider",
        ),
        (
            "pool = [{ provider = \"b\", model = \"m2\" }]",
            "pool = [{ provider = \"b\", model = \"  \" }]",
            "roles.worker.pool[0].model",
        ),
        (
            "pool = [{ provider = \"b\", model = \"m2\" }]",
            "pool = [{ provider = \"a\", model = \"m1\" }]",
            "roles.worker.pool[0]",
        ),
        (
            "pool = [{ provider = \"b\", model = \"m2\" }]",
            "pool = [{ provider = \"b\", model = \"m2\" }, { provider = \"b\", model = \"m2\" }]",
            "roles.worker.pool[1]",
        ),
    ];
    for (from, to, key) in cases {
        assert!(base.contains(from), "{from}");
        let e = err(&base.replacen(from, to, 1));
        assert!(e.starts_with(key), "{to:?} gave {e:?}, expected {key}");
    }
}

#[test]
fn a_role_pool_round_trips_through_the_project_file() {
    let text = WORKER_POOL.replace(
        "pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]",
        "pool = [{ provider = \"yuca\", model = \"deepseek-v4.1-flash\" }]\n        allow_budgeted = true",
    );
    let c = Config::parse(&text).unwrap();
    let mut p = c.legacy_project_config();
    p.roles = Some(c.roles.clone());
    let encoded = project_config_toml(&p).unwrap();
    assert!(encoded.contains("pool"), "{encoded}");
    let back = c.parse_project_config_text(Path::new("project.toml"), &encoded).unwrap();
    let worker = back.roles.unwrap().worker.unwrap();
    assert!(worker.allow_budgeted);
    assert_eq!(worker.pool, [ModelRef { provider: "yuca".into(), model: "deepseek-v4.1-flash".into() }]);
}

#[test]
fn a_projects_own_worker_model_must_be_allowed_by_ai_only() {
    let text = "[providers.own]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
                [providers.far]\nbase_url = \"http://127.0.0.1:8/v1\"\nmodel = \"n\"\n\
                [roles]\nmaster = { provider = \"far\", model = \"n\" }\n\
                worker = { provider = \"own\", model = \"m\" }\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    cfg.works_with(&mut project, "m").unwrap();
    project.project.ai_only = vec!["n".into()];
    let said = cfg.validate_project_config(&mut project).unwrap_err().to_string();
    assert!(said.starts_with("project.ai_only"), "{said}");
    assert!(said.contains("`m`") && said.contains("worker model"), "{said}");
    // What is written stays refused when read back.
    let file = project_config_toml(&project).unwrap();
    let said = cfg.parse_project_config_text(Path::new("project.toml"), &file).unwrap_err().to_string();
    assert!(said.starts_with("project.ai_only"), "{said}");
    // Naming the agents' model keeps it.
    project.project.ai_only = vec!["m".into()];
    cfg.validate_project_config(&mut project).unwrap();
    let worker = cfg.roles_of(&project).worker.unwrap();
    assert_eq!((worker.provider.as_str(), worker.model.as_str()), ("own", "m"));
}

#[test]
fn a_project_without_its_own_worker_model_keeps_the_tie_fallback() {
    let text = "[providers.own]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
                [providers.far]\nbase_url = \"http://127.0.0.1:8/v1\"\nmodel = \"n\"\n\
                [roles]\nmaster = { provider = \"far\", model = \"n\" }\n\
                worker = { provider = \"own\", model = \"m\" }\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    project.roles = None;
    project.project.ai_only = vec!["n".into()];
    cfg.validate_project_config(&mut project).unwrap();
    let worker = cfg.roles_of(&project).worker.unwrap();
    assert_eq!((worker.provider.as_str(), worker.model.as_str()), ("far", "n"));
}

#[test]
fn a_deepseek_project_model_allowed_by_ai_only_passes() {
    let text = "[providers.deepseek]\nbase_url = \"https://ds.example\"\nmodel = \"deepseek-flash\"\n\
                [providers.deepseek.prices]\ninput_cache_hit = 0.07\ninput_cache_miss = 0.27\noutput = 1.1\n\
                [providers.bulk]\nbase_url = \"https://bulk.example/v1\"\nmodel = \"qwen\"\n\
                [budget.deepseek]\ntarget_dollars_per_day = 2.0\ncap_dollars_per_day = 5.0\n\
                [roles]\nmaster = { provider = \"deepseek\", model = \"deepseek-flash\" }\n\
                audit = { provider = \"bulk\", model = \"qwen\" }\n\
                worker = { provider = \"deepseek\", model = \"deepseek-flash\", allow_budgeted = true }\n";
    let cfg = Config::parse(text).unwrap();
    let mut project = cfg.legacy_project_config();
    cfg.works_with(&mut project, "deepseek-flash").unwrap();
    for names in [&["deepseek-flash"][..], &["deepseek-flash", "qwen"], &["deepseek"]] {
        project.project.ai_only = names.iter().map(|name| (*name).to_owned()).collect();
        cfg.validate_project_config(&mut project).unwrap();
        let worker = cfg.roles_of(&project).worker.unwrap();
        assert_eq!((worker.provider.as_str(), worker.model.as_str()), ("deepseek", "deepseek-flash"));
    }
}
