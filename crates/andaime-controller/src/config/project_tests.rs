//! Each setting of a project has a usual value, is checked, and comes back from the file as it went in.

use super::*;
use crate::config::Config;
use crate::config::testkit::err;
use crate::config::written::project_config_toml;

#[test]
fn agent_rebalancing_is_opt_in_and_its_interval_is_checked() {
    let default = Config::parse("").unwrap();
    assert!(!default.project.rebalance_agents, "fixed clusters stay the default");
    assert_eq!(default.project.rebalance_every_secs, 30);
    let on = Config::parse("[project]\nrebalance_agents = true\nrebalance_every_secs = 10\n").unwrap();
    assert!(on.project.rebalance_agents);
    assert_eq!(on.project.rebalance_every_secs, 10);
    for text in [
        "[project]\nrebalance_agents = true\nrebalance_every_secs = 0\n",
        "[project]\nrebalance_agents = true\nrebalance_every_secs = 3601\n",
    ] {
        let e = err(text);
        assert!(e.starts_with("project.rebalance_every_secs"), "{text:?} gave {e:?}");
    }
    // The per-project file round-trips the fields.
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert!(back.project.rebalance_agents);
    assert_eq!(back.project.rebalance_every_secs, 10);
}

/// An older controller refuses a file with a setting it does not know, so the usual is not written.
#[test]
fn a_second_opinion_on_tests_is_the_usual_and_only_its_absence_is_written() {
    let dir = tempfile::tempdir().unwrap();
    for (line, on) in [("", true), ("second_opinion = true\n", true), ("second_opinion = false\n", false)] {
        let config = Config::parse(&format!("[project]\ngoal = \"A shop\"\n{line}")).unwrap();
        assert_eq!(config.run_settings(dir.path()).unwrap().flow.second_opinion, on, "{line}");
        let written = project_config_toml(&config.legacy_project_config()).unwrap();
        assert_eq!(written.contains("second_opinion"), !on, "{written}");
    }
}

#[test]
fn helper_defaults_are_off_parse_validate_and_round_trip() {
    let default = Config::parse("").unwrap();
    assert!(!default.project.helper_tasks, "helpers stay off by default");
    assert_eq!(default.project.max_children_per_task, 3);
    assert_eq!(default.project.max_open_children_per_task, 2);
    assert_eq!(default.project.max_helper_depth, 0);
    assert_eq!(default.project.max_helper_tasks_per_run, 20);
    let dir = tempfile::tempdir().unwrap();
    let with_goal = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap();
    assert_eq!(with_goal.run_settings(dir.path()).unwrap().helpers, andaime_store::HelperLimits::default());

    let on = Config::parse(
        "[project]\ngoal = \"A shop\"\nhelper_tasks = true\nmax_children_per_task = 5\nmax_open_children_per_task = 4\n\
         max_helper_depth = 2\nmax_helper_tasks_per_run = 30\n",
    )
    .unwrap();
    assert!(on.project.helper_tasks);
    assert_eq!(
        (
            on.project.max_children_per_task,
            on.project.max_open_children_per_task,
            on.project.max_helper_depth,
            on.project.max_helper_tasks_per_run,
        ),
        (5, 4, 2, 30)
    );
    let settings = on.run_settings(dir.path()).unwrap();
    assert_eq!(
        settings.helpers,
        andaime_store::HelperLimits {
            enabled: true,
            max_children_per_task: 5,
            max_open_children_per_task: 4,
            max_helper_depth: 2,
            max_helper_tasks_per_run: 30,
        }
    );
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    for key in [
        "helper_tasks = true",
        "max_children_per_task = 5",
        "max_open_children_per_task = 4",
        "max_helper_depth = 2",
        "max_helper_tasks_per_run = 30",
    ] {
        assert!(text.contains(key), "missing {key:?} in {text}");
    }
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert!(back.project.helper_tasks);
    assert_eq!(
        (
            back.project.max_children_per_task,
            back.project.max_open_children_per_task,
            back.project.max_helper_depth,
            back.project.max_helper_tasks_per_run,
        ),
        (5, 4, 2, 30)
    );
    for (text, key) in [
        ("[project]\nmax_children_per_task = 0\n", "project.max_children_per_task"),
        ("[project]\nmax_children_per_task = 65\n", "project.max_children_per_task"),
        ("[project]\nmax_open_children_per_task = 0\n", "project.max_open_children_per_task"),
        (
            "[project]\nmax_children_per_task = 3\nmax_open_children_per_task = 4\n",
            "project.max_open_children_per_task",
        ),
        ("[project]\nmax_helper_depth = 5\n", "project.max_helper_depth"),
        ("[project]\nmax_helper_tasks_per_run = 0\n", "project.max_helper_tasks_per_run"),
        ("[project]\nmax_helper_tasks_per_run = 1001\n", "project.max_helper_tasks_per_run"),
    ] {
        let e = err(text);
        assert!(e.starts_with(key), "{text:?} gave {e:?}, expected it to name {key}");
    }
}

#[test]
fn lease_model_and_max_conflict_send_backs_defaults_parse_validate_and_round_trip() {
    let default = Config::parse("").unwrap();
    assert_eq!(default.project.lease_model, LeasePolicy::Legacy, "the legacy policy stays the default");
    assert_eq!(default.project.max_conflict_send_backs, 0);
    let dir = tempfile::tempdir().unwrap();
    let settings = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap().run_settings(dir.path()).unwrap();
    assert_eq!(
        (settings.lease_policy, settings.max_conflict_send_backs),
        (LeasePolicy::Legacy, 0),
        "defaults preserve the serial behavior"
    );

    let on =
        Config::parse("[project]\ngoal = \"A shop\"\nlease_model = \"optimistic\"\nmax_conflict_send_backs = 25\n")
            .unwrap();
    assert_eq!(on.project.lease_model, LeasePolicy::Optimistic);
    assert_eq!(on.project.max_conflict_send_backs, 25);
    let settings = on.run_settings(dir.path()).unwrap();
    assert_eq!((settings.lease_policy, settings.max_conflict_send_backs), (LeasePolicy::Optimistic, 25));
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    assert!(text.contains("lease_model = \"optimistic\""), "{text}");
    assert!(text.contains("max_conflict_send_backs = 25"), "{text}");
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert_eq!(
        (back.project.lease_model, back.project.max_conflict_send_backs),
        (LeasePolicy::Optimistic, 25),
        "the per-project file round-trips both keys"
    );

    for (text, key, want) in [
        ("[project]\nlease_model = \"eager\"\n", "project.lease_model", "unknown lease model"),
        ("[project]\nmax_conflict_send_backs = 101\n", "project.max_conflict_send_backs", "between 0 and 100"),
        ("[project]\nmax_conflict_send_backs = 1000\n", "project.max_conflict_send_backs", "between 0 and 100"),
    ] {
        let e = err(text);
        assert!(e.contains(key), "{text:?} gave {e:?}, expected it to name {key}");
        assert!(e.contains(want), "{text:?} gave {e:?}, expected {want}");
    }
    assert_eq!(
        Config::parse("[project]\nmax_conflict_send_backs = 0\n").unwrap().project.max_conflict_send_backs,
        0,
        "0 is the default: same limit as max_send_backs"
    );
    assert_eq!(
        Config::parse("[project]\nmax_conflict_send_backs = 100\n").unwrap().project.max_conflict_send_backs,
        100
    );
}

#[test]
fn gate_parallelism_validates_and_round_trips() {
    let default = Config::parse("").unwrap();
    assert_eq!(default.project.gate_parallelism, 4, "a new project uses the workers it has");
    let dir = tempfile::tempdir().unwrap();
    let settings = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap().run_settings(dir.path()).unwrap();
    assert_eq!(settings.gate_parallelism, 4);
    let on = Config::parse("[project]\ngoal = \"A shop\"\ngate_parallelism = 2\n").unwrap();
    assert_eq!(on.project.gate_parallelism, 2);
    assert_eq!(on.run_settings(dir.path()).unwrap().gate_parallelism, 2);
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    assert!(text.contains("gate_parallelism = 2"), "{text}");
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert_eq!(back.project.gate_parallelism, 2, "the per-project file round-trips gate_parallelism");
    for value in [0, 65] {
        let e = err(&format!("[project]\ngate_parallelism = {value}\n"));
        assert!(e.starts_with("project.gate_parallelism") && e.contains("between 1 and 64"), "{value}: {e}");
    }
}

#[test]
fn a_projects_weight_is_one_validates_and_round_trips() {
    let of = |weight: &str| format!("[project]\nname = \"shop\"\n{weight}\n");
    let plain = Config::parse(&of("")).unwrap();
    assert!((plain.project.share().weight() - 1.0).abs() < f64::EPSILON, "every project counts the same");
    for (text, weight) in [("weight = 2", 2.0), ("weight = 0.1", 0.1), ("weight = 10.0", 10.0)] {
        let c = Config::parse(&of(text)).unwrap();
        let share = c.project.share();
        assert_eq!(&**share.name(), "shop");
        assert!((share.weight() - weight).abs() < f64::EPSILON, "{text}");
        let text = project_config_toml(&c.legacy_project_config()).unwrap();
        let back = c.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
        assert!((back.project.weight - weight).abs() < f64::EPSILON, "{text}");
    }
    for text in ["weight = 0", "weight = 0.09", "weight = 10.5", "weight = -1", "weight = nan", "weight = inf"] {
        let e = err(&of(text));
        assert!(e.starts_with("project.weight") && e.contains("between 0.1 and 10"), "{text}: {e}");
    }
}

#[test]
fn gate_batch_size_validates_and_round_trips() {
    let default = Config::parse("").unwrap();
    assert_eq!(default.project.gate_batch_size, 8, "what passed stays passed by default");
    let dir = tempfile::tempdir().unwrap();
    let settings = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap().run_settings(dir.path()).unwrap();
    assert_eq!(settings.gate_batch_size, 8);
    let on = Config::parse("[project]\ngoal = \"A shop\"\ngate_batch_size = 4\n").unwrap();
    assert_eq!(on.project.gate_batch_size, 4);
    assert_eq!(on.run_settings(dir.path()).unwrap().gate_batch_size, 4);
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    assert!(text.contains("gate_batch_size = 4"), "{text}");
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert_eq!(back.project.gate_batch_size, 4, "the per-project file round-trips gate_batch_size");
    for value in [0, 9] {
        let e = err(&format!("[project]\ngate_batch_size = {value}\n"));
        assert!(e.starts_with("project.gate_batch_size") && e.contains("between 1 and 8"), "{value}: {e}");
    }
}

#[test]
fn gate_per_worker_defaults_to_one_validates_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap().run_settings(dir.path()).unwrap();
    assert_eq!(settings.gate_per_worker, 1, "each attempt has its worker to itself by default");
    let on = Config::parse("[project]\ngoal = \"A shop\"\ngate_per_worker = 2\n").unwrap();
    assert_eq!(on.run_settings(dir.path()).unwrap().gate_per_worker, 2);
    let text = project_config_toml(&on.legacy_project_config()).unwrap();
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert_eq!(back.project.gate_per_worker, 2, "the per-project file round-trips gate_per_worker");
    for value in [0, 17] {
        let e = err(&format!("[project]\ngate_per_worker = {value}\n"));
        assert!(e.starts_with("project.gate_per_worker") && e.contains("between 1 and 16"), "{value}: {e}");
    }
}

#[test]
fn dynamic_pool_is_opt_in_and_its_limits_are_checked() {
    let default = Config::parse("").unwrap();
    assert!(!default.project.pool_autoscale, "dynamic extras stay off by default");
    let d = scale::PoolSettings::default();
    assert_eq!(
        (
            default.project.pool_max_extra,
            default.project.pool_max_extra_per_cluster,
            default.project.pool_scale_step,
            default.project.pool_scale_every_secs,
            default.project.pool_scale_down_after_secs,
            default.project.pool_max_queue_wait_ms,
        ),
        (d.max_extra, d.max_extra_per_cluster, d.step, 30, 180, 60_000),
        "the project defaults match PoolSettings::default()"
    );
    assert_eq!((d.max_extra, d.max_extra_per_cluster, d.step), (8, 2, 1));
    let dir = tempfile::tempdir().unwrap();
    let with_goal = Config::parse("[project]\ngoal = \"A shop\"\n").unwrap();
    assert_eq!(with_goal.run_settings(dir.path()).unwrap().pool, d);

    let on = Config::parse(
        "[project]\npool_autoscale = true\npool_max_extra = 4\npool_max_extra_per_cluster = 3\n\
         pool_scale_step = 2\npool_scale_every_secs = 15\npool_scale_down_after_secs = 300\n\
         pool_max_queue_wait_ms = 120000\n",
    )
    .unwrap();
    assert!(on.project.pool_autoscale);
    assert_eq!(
        (on.project.pool_max_extra, on.project.pool_max_extra_per_cluster, on.project.pool_scale_step),
        (4, 3, 2)
    );
    assert_eq!(
        (on.project.pool_scale_every_secs, on.project.pool_scale_down_after_secs, on.project.pool_max_queue_wait_ms),
        (15, 300, 120_000)
    );
    let p = on.legacy_project_config();
    let text = project_config_toml(&p).unwrap();
    let back = on.parse_project_config_text(std::path::Path::new("project.toml"), &text).unwrap();
    assert!(back.project.pool_autoscale);
    assert_eq!(
        (
            back.project.pool_max_extra,
            back.project.pool_max_extra_per_cluster,
            back.project.pool_scale_step,
            back.project.pool_scale_every_secs,
            back.project.pool_scale_down_after_secs,
            back.project.pool_max_queue_wait_ms,
        ),
        (4, 3, 2, 15, 300, 120_000),
        "the per-project file round-trips every dynamic pool key"
    );
    for (text, key) in [
        ("[project]\npool_autoscale = true\npool_max_extra = 0\n", "project.pool_max_extra"),
        ("[project]\npool_max_extra = 257\n", "project.pool_max_extra"),
        ("[project]\npool_max_extra_per_cluster = 0\n", "project.pool_max_extra_per_cluster"),
        ("[project]\npool_max_extra_per_cluster = 257\n", "project.pool_max_extra_per_cluster"),
        ("[project]\npool_scale_step = 0\n", "project.pool_scale_step"),
        ("[project]\npool_scale_step = 65\n", "project.pool_scale_step"),
        ("[project]\npool_scale_every_secs = 0\n", "project.pool_scale_every_secs"),
        ("[project]\npool_scale_every_secs = 3601\n", "project.pool_scale_every_secs"),
        ("[project]\npool_scale_down_after_secs = 0\n", "project.pool_scale_down_after_secs"),
        ("[project]\npool_scale_down_after_secs = 86401\n", "project.pool_scale_down_after_secs"),
        ("[project]\npool_max_queue_wait_ms = 3600001\n", "project.pool_max_queue_wait_ms"),
    ] {
        let e = err(text);
        assert!(e.starts_with(key), "{text:?} gave {e:?}");
    }
}
