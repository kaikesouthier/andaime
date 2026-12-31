//! What the pages answer, with a run, without one and in the demo, and that they need a sign-in.

use crate::rig::{PLAYBOOK, Rig, ids};
use crate::schema::valid;
use crate::shapes::{
    fleet_schema, improve_schema, network_schema, playbook_text_schema, providers_schema, settings_schema,
    skill_detail_schema, skills_schema,
};
use andaime_controller::run::budget::utc_day;
use andaime_core::Usage;
use andaime_store::{NewTask, TaskData, TaskState};
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_providers_page_shows_accounts_providers_roles_and_the_budget() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let snapshots: Vec<_> = rig.limiters.iter().map(|l| l.snapshot()).collect();
    rig.pages.history().record(0, &snapshots);
    rig.pages.history().record(60_000, &snapshots);

    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["accounts"], "id"), ["deepseek", "driftwood", "spare"]);
    let driftwood = &p["accounts"][1];
    assert_eq!((&driftwood["providers"], &driftwood["burst"]), (&json!(["driftwood", "driftwood2"]), &json!(3)));
    assert_eq!(driftwood["limiter"]["provider"], "driftwood");
    assert_eq!((&driftwood["pool"]["total"], &driftwood["pool"]["waiting"]["normal"]), (&json!(24), &json!(0)));
    assert_eq!(driftwood["history"].as_array().unwrap().len(), 1, "a point a minute");
    let spare = &p["accounts"][2];
    assert_eq!((&spare["limiter"], &spare["pool"]), (&Value::Null, &Value::Null), "no provider of it has a client");

    assert_eq!(ids(&p["providers"], "id"), ["deepseek", "driftwood", "driftwood2", "spare"]);
    let deepseek = &p["providers"][0];
    assert_eq!(
        (&deepseek["host"], &deepseek["api_key_env"], &deepseek["ready"], &deepseek["lane"]),
        (&json!("api.deepseek.test"), &json!("T2_PAGES_DS_KEY"), &json!(true), &json!("control"))
    );
    assert_eq!((&deepseek["fast_model"], &deepseek["breaker"]["open"]), (&json!("deepseek-flash"), &json!(false)));
    assert_eq!(p["providers"][1]["host"], "127.0.0.1", "the host only: no scheme, port or path");
    let spare = &p["providers"][3];
    assert_eq!((&spare["host"], &spare["ready"], &spare["breaker"]), (&json!(""), &json!(false), &Value::Null));

    assert_eq!(ids(&p["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(ids(&p["roles"], "state"), ["ok", "ok", "ok", "ok", "ok"]);
    assert_eq!(p["roles"][1]["main"], p["roles"][0]["main"], "the desk takes the overseer's models");
    assert_eq!(p["roles"][2]["fallback"], json!({"provider": "driftwood", "model": "qwen-4-max"}));
    assert_eq!(
        (&p["roles"][4]["rescue"]["provider"], &p["roles"][0]["fallback"]),
        (&json!("driftwood2"), &Value::Null)
    );

    assert_eq!(p["spend"].as_array().unwrap().len(), 1);
    assert_eq!((&p["spend"][0]["provider"], &p["spend"][0]["state"]), (&json!("deepseek"), &json!("normal")));
    assert_eq!(p["spend"][0]["balance_checked_at"], Value::Null);
    assert_eq!((&p["spend"][0]["balance_shared"], &p["spend"][0]["balance_floor"]), (&json!(true), &json!(15.0)));
    assert_eq!(
        (&p["bad_turns"]["today"], &p["bad_turns"]["fixed"], &p["bad_turns"]["parked"]),
        (&json!(3), &json!(2), &json!(1))
    );
    assert_eq!(p["ladder"], json!({"max_retries": 5, "filter_streak": 3}));
    assert_eq!(p["breaker"]["window_secs"], 120);
    let o = &p["oversight"];
    assert_eq!(
        (&o["rules"]["stall_mins"], &o["rules"]["repeats"], &o["votes_to_pause"]),
        (&json!(20), &json!(3), &json!(2))
    );
    assert_eq!((&o["lenses"], &o["review_every_mins"]), (&json!(["progress", "scope", "safety"]), &json!(15)));
    assert_eq!(o["today"], json!({"flags": 2, "pauses": 1}));
    assert!(p.get("usage_by_role").is_none(), "nothing used today: left out");
    assert!(p.get("usage_by_project").is_none(), "nor by a project");

    // Today's usage per role and per project, priced where its provider has prices. Booked on today and the next
    // day, so a test that runs across midnight (UTC) still finds it.
    let now = andaime_store::now_ms();
    for day in [utc_day(now), utc_day(now + 86_400_000)] {
        let overseer = Usage { input_tokens: 1_000_000, cache_read_tokens: 500_000, ..Usage::default() };
        rig.store
            .add_usage(&day, "deepseek", "deepseek-flash", "overseer", Some("shop"), None, None, &overseer)
            .await
            .unwrap();
        let worker = Usage { input_tokens: 9_000, output_tokens: 300, ..Usage::default() };
        rig.store
            .add_usage(&day, "driftwood", "qwen-3.8-max", "worker", Some("blog"), None, None, &worker)
            .await
            .unwrap();
        rig.store.add_usage(&day, "driftwood", "qwen-3.8-max", "worker", None, None, None, &worker).await.unwrap();
    }
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(
        p["usage_by_role"],
        json!([
            // 0.5M cached at $0.1 and 0.5M missed at $1 per million.
            {"role": "overseer", "requests": 1, "input": 1_000_000, "cached": 500_000, "output": 0, "dollars": 0.55},
            {"role": "worker", "requests": 2, "input": 18_000, "cached": 0, "output": 600, "dollars": null},
        ])
    );

    assert_eq!(
        p["usage_by_project"],
        json!([
            {"project": "blog", "requests": 1, "input": 9_000, "cached": 0, "output": 300, "dollars": null},
            {"project": "shop", "requests": 1, "input": 1_000_000, "cached": 500_000, "output": 0, "dollars": 0.55},
        ]),
        "what no project asked for is in neither"
    );

    // Past the cap: masters move to the worker model, the watchdogs, the overseer and the desk
    // stop.
    rig.cap();
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["roles"], "state"), ["over_budget", "over_budget", "moved", "over_budget", "ok"]);
    assert_eq!(p["spend"][0]["state"], "capped");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_network_playbooks_and_settings_pages_show_the_configuration() {
    let rig = Rig::start(true).await;
    rig.seed().await;

    let n = rig.ok("/api/network").await;
    valid(&n, &network_schema());
    assert_eq!(n["enforced"], false);
    assert_eq!(ids(&n["clusters"], "id"), ["store", "bill", "audit"]);
    assert_eq!(n["clusters"][0], json!({"id": "store", "name": "Storefront", "agents": 1, "profile": "builders"}));
    assert_eq!(ids(&n["profiles"], "name"), ["builders", "direct", "offline"]);
    assert_eq!((&n["profiles"][0]["clusters"], &n["profiles"][0]["agents"]), (&json!(["store", "bill"]), &json!(2)));
    assert_eq!((&n["profiles"][0]["kind"], &n["profiles"][0]["hosts"]), (&json!("allowlist"), &json!(["pypi.org"])));
    assert_eq!((&n["profiles"][2]["kind"], &n["profiles"][0]["blocked_hour"]), (&json!("offline"), &Value::Null));
    assert_eq!((&n["blocked"], &n["always_blocked"]), (&json!([]), &json!([])));

    let i = rig.ok("/api/improve").await;
    valid(&i, &improve_schema());
    assert_eq!(ids(&i["playbooks"], "name"), ["build-web", "default"]);
    let web = &i["playbooks"][0];
    assert_eq!(web["clusters"], json!(["Storefront", "Billing"]));
    let hash = web["live"].as_str().unwrap().to_owned();
    assert_eq!((hash.len(), &web["versions"][0]["hash"]), (8, &json!(hash)));
    assert_eq!(web["versions"][0]["note"], "from andaime.toml");
    assert_eq!(
        (&i["playbooks"][1]["clusters"], &i["playbooks"][1]["versions"][0]["note"]),
        (&json!(["Audit"]), &json!("built in"))
    );
    let text = rig.ok(&format!("/api/playbooks/build-web/{hash}")).await;
    valid(&text, &playbook_text_schema());
    assert_eq!(text, json!({"name": "build-web", "hash": hash, "text": PLAYBOOK}));
    assert_eq!(rig.get("/api/playbooks/build-web/00000000").await.0, 404);
    assert_eq!(rig.get(&format!("/api/playbooks/nothing/{hash}")).await.0, 404);

    rig.post("/api/tokens", json!({"label": "rack 2", "uses": 3, "ttl_hours": 2})).await;
    let s = rig.ok("/api/settings").await;
    valid(&s, &settings_schema());
    assert_eq!(
        s["run"],
        json!({"project": "shop", "goal": "a shop with a checkout", "done_test": "make e2e",
               "checks": [{"name": "Unit", "command": "cargo test", "timeout_secs": 600}]})
    );
    assert_eq!((&s["budget"][0]["provider"], &s["budget"][0]["target"]), (&json!("deepseek"), &json!(2.0)));
    assert_eq!(ids(&s["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(s["roles"][3]["main"], json!({"provider": "deepseek", "model": "deepseek-flash"}));
    assert_eq!((&s["tokens"][0]["label"], &s["tokens"][0]["max_uses"]), (&json!("rack 2"), &json!(3)));
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_skills_say_what_they_are_and_how_work_with_them_went() {
    let rig = Rig::start(true).await;
    rig.seed().await;
    let task = |key: &str, skills: &[&str], opened: &[&str], send_backs: u32| NewTask {
        key: key.into(),
        cluster: "store".into(),
        title: format!("Task {key}"),
        kind: "build".into(),
        priority: "normal".into(),
        deps: Vec::new(),
        data: TaskData {
            skills: skills.iter().map(|s| (*s).to_owned()).collect(),
            skills_opened: opened.iter().map(|s| (*s).to_owned()).collect(),
            send_backs,
            ..TaskData::default()
        },
    };
    let ids_of = rig
        .store
        .add_tasks(
            rig.run_id,
            vec![
                task("a", &["backend@0000aaaa"], &[], 1),
                task("b", &["frontend@0000aaaa"], &["backend@0000bbbb"], 0),
                task("c", &["cooking@0000aaaa"], &[], 0),
            ],
        )
        .await
        .unwrap()
        .unwrap();
    rig.store.set_task_state(&ids_of[0], TaskState::Merged, None).await.unwrap();

    let page = rig.ok("/api/skills").await;
    valid(&page, &skills_schema());
    let names = ids(&page["skills"], "name");
    assert!(
        names.is_sorted() && !names.contains(&"cooking".into()),
        "those there are, not those there were: {names:?}"
    );
    let backend = page["skills"].as_array().unwrap().iter().find(|s| s["name"] == "backend").unwrap();
    assert_eq!((&backend["own"], &backend["comes"]), (&json!(false), &json!("programs")));
    let went = &backend["went"];
    assert_eq!(
        (&went["tasks"], &went["opened"], &went["landed"], &went["sent_back"]),
        (&json!(2), &json!(1), &json!(1), &json!(1))
    );

    let opened = rig.ok("/api/skills/backend").await;
    valid(&opened, &skill_detail_schema());
    assert_eq!(opened["skill"], *backend);
    assert!(opened["text"].as_str().unwrap().starts_with("# Backend"));
    let versions = ids(&opened["versions"], "version");
    assert_eq!(versions[0], backend["version"].as_str().unwrap(), "the one agents get now comes first");
    assert_eq!((versions.len(), &opened["versions"][0]["went"]["tasks"]), (3, &json!(0)));
    let mut recent = ids(&opened["recent"], "id");
    recent.sort();
    assert_eq!(recent, ids_of[..2]);
    assert_eq!(rig.get("/api/skills/cooking").await.0, 404);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_run_the_pages_are_empty_but_the_accounts_are_there() {
    let rig = Rig::start(false).await;
    let p = rig.ok("/api/providers").await;
    valid(&p, &providers_schema());
    assert_eq!(ids(&p["accounts"], "id"), ["deepseek", "driftwood", "spare"]);
    assert_eq!(p["accounts"][1]["pool"]["total"], 24);
    assert_eq!(ids(&p["providers"], "id"), ["deepseek", "driftwood", "driftwood2", "spare"]);
    assert_eq!((&p["providers"][0]["ready"], &p["providers"][3]["ready"]), (&json!(true), &json!(false)));
    assert_eq!(ids(&p["roles"], "state"), ["ok", "ok", "ok", "ok", "ok"], "what a run would find");
    assert_eq!((&p["spend"][0]["provider"], &p["spend"][0]["cap"]), (&json!("deepseek"), &json!(5.0)));
    let overview = rig.ok("/api/overview").await;
    assert_eq!(overview["spend"][0]["provider"], "deepseek", "the account's day is shown without a run too");
    assert_eq!(p["bad_turns"], json!({"today": 0, "kinds": [], "fixed": 0, "parked": 0}));
    assert_eq!((&p["ladder"]["max_retries"], &p["oversight"]["review_every_mins"]), (&json!(5), &json!(15)));

    let n = rig.ok("/api/network").await;
    valid(&n, &network_schema());
    assert_eq!((&n["profiles"], &n["clusters"], &n["enforced"]), (&json!([]), &json!([]), &json!(false)));
    let i = rig.ok("/api/improve").await;
    valid(&i, &improve_schema());
    assert_eq!(i["playbooks"], json!([]));
    assert_eq!(rig.get("/api/playbooks/default/12345678").await.0, 404);
    let skills = rig.ok("/api/skills").await;
    valid(&skills, &skills_schema());
    assert!(ids(&skills["skills"], "name").contains(&"backend".into()), "Andaime's are there before any run");

    rig.post("/api/tokens", json!({"label": "first", "uses": 1, "ttl_hours": 1})).await;
    let s = rig.ok("/api/settings").await;
    valid(&s, &settings_schema());
    assert_eq!(
        s["run"],
        json!({"project": "shop", "goal": "a shop with a checkout", "done_test": "make e2e",
               "checks": [{"name": "Unit", "command": "cargo test", "timeout_secs": 600}]}),
        "what its run will begin with"
    );
    assert_eq!(ids(&s["budget"], "provider"), ["deepseek"]);
    assert_eq!(
        s["search"],
        json!({
            "first_host": "", "first_api_key_env": null, "first_api_key_set": false,
            "searxng_host": "", "searxng_api_key_env": null, "searxng_api_key_set": false, "brave_configured": false
        })
    );
    assert_eq!(ids(&s["roles"], "role"), ["overseer", "desk", "master", "watchdog", "worker"]);
    assert_eq!(s["roles"][3]["main"], json!({"provider": "deepseek", "model": "deepseek-flash"}));
    assert_eq!(s["tokens"][0]["label"], "first", "workers enroll before any run");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn demo_answers_are_the_panels_sample_run() {
    let rig = Rig::start(false).await;
    let fleet = json!({
        "workers": rig.ok("/api/workers?demo=1").await,
        "tokens": rig.ok("/api/tokens?demo=1").await,
        "updates": rig.ok("/api/updates?demo=1").await,
    });
    valid(&fleet, &fleet_schema());
    assert_eq!(fleet["workers"]["enrolled"].as_array().unwrap().len(), 8);
    let p = rig.ok("/api/providers?demo=1").await;
    valid(&p, &providers_schema());
    assert_eq!(p["accounts"].as_array().unwrap().len(), 2);
    let n = rig.ok("/api/network?demo=1").await;
    valid(&n, &network_schema());
    assert_eq!(n["clusters"].as_array().unwrap().len(), 9);
    let i = rig.ok("/api/improve?demo=1").await;
    valid(&i, &improve_schema());
    let s = rig.ok("/api/settings?demo=1").await;
    valid(&s, &settings_schema());
    assert_eq!(s["run"]["project"], "hostforge");
    let skills = rig.ok("/api/skills?demo=1").await;
    valid(&skills, &skills_schema());
    for name in ids(&skills["skills"], "name") {
        valid(&rig.ok(&format!("/api/skills/{name}?demo=1")).await, &skill_detail_schema());
    }
    assert_eq!(rig.get("/api/skills/cooking?demo=1").await.0, 404);

    let pb = &i["playbooks"][0];
    let path = format!("/api/playbooks/{}/{}?demo=1", pb["name"].as_str().unwrap(), pb["live"].as_str().unwrap());
    valid(&rig.ok(&path).await, &playbook_text_schema());
    assert_eq!(rig.get("/api/playbooks/build-web/00000000?demo=1").await.0, 404);
    assert_eq!(rig.ok("/api/agents?demo=1").await["agents"].as_array().unwrap().len(), 14);
    assert_eq!(rig.ok("/api/tasks?demo=1").await["tasks"].as_array().unwrap().len(), 9);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_need_a_sign_in() {
    let rig = Rig::start(true).await;
    for path in [
        "/api/providers",
        "/api/network",
        "/api/improve",
        "/api/settings",
        "/api/skills",
        "/api/skills/backend",
        "/api/playbooks/default/12345678",
        "/api/providers?demo=1",
        "/api/workers?demo=1",
        "/api/tokens?demo=1",
    ] {
        let r = rig.http.get(format!("{}{path}", rig.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} needs a sign-in");
    }
    // One wrong token only: the login gate slows a client down after a few.
    let wrong = rig.http.get(format!("{}/api/providers", rig.base)).bearer_auth("nope").send().await.unwrap();
    assert_eq!(wrong.status(), 401, "a wrong token");
    rig.stop().await;
}
