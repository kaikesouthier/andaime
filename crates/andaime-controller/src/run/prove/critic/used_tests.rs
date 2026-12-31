//! What the critic does with those who use the product.

use super::memory::{FAILS, Judged};
use super::tests::{Shows, worked};
use super::trial::tests::{Closed, FAULT, FINE, SHOWS, found, recipe};
use super::*;
use crate::git::MAIN;
use crate::run::plan::testkit::{Kit, call_answer};
use crate::run::tools::testgit::TestGit;
use crate::run::{RunSettings, repo};
use andaime_store::AgentState;
use serde_json::{Value, json};

/// A project in which A1 works, whose product can be started and closed off, with these types of agents
/// alone: the critic's own questions are asked. Beside it is the main that A1 was seen on.
async fn used_by(types: &[&str], exec: &Arc<Closed>) -> (Kit, TestGit, Critic) {
    let kit = Kit::new().await;
    let git = TestGit::new(&kit).await;
    let store = kit.ctx.store.clone();
    let steps = vec![andaime_store::OutcomeStep { says: "They see it.".into(), ..Default::default() }];
    let data = andaime_store::OutcomeData {
        says: "People keep notes.".into(),
        kind: "journey".into(),
        steps,
        ..Default::default()
    };
    store.put_outcome("demo", "A1", 1, data).await.unwrap();
    store.put_proof("demo", None, serde_json::to_value(recipe()).unwrap(), "owner").await.unwrap();
    let test = json!({"run": "sh \"$PROOF/a1.sh\"", "files": {"a1.sh": "true"}, "secs": 5});
    store.put_proof("demo", Some("A1"), test, "owner").await.unwrap();
    let main = kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    store.add_proof_run(worked(&main)).await.unwrap();
    let mut settings = (*kit.ctx.settings).clone();
    settings.critic.specialists = Some(types.iter().map(|t| (*t).to_owned()).collect());
    settings.clusters[0].agents = 8;
    settings.sandbox = Some(crate::sandbox::SandboxPlan {
        image: crate::sandbox::DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 4096,
        pids: 512,
        profiles: crate::sandbox::NetProfile::built_in(),
        gate: crate::sandbox::GateSandbox::default(),
    });
    let ctx = RunCtx { settings: Arc::new(settings), ..kit.ctx.clone() };
    let critic = Critic::new(ctx, Arc::clone(exec) as Arc<dyn GateExec>);
    let over = Judged { over: true, ..Judged::default() };
    let asked = ["A1 safe", "A1 wrong", "A1 tests", "A1 quick", "The project clear"];
    let parts = asked.map(|name| (name.to_owned(), over.clone())).into();
    critic.keep(&Memory { parts, ..Memory::default() }).await.unwrap();
    (kit, git, critic)
}

async fn all_said(critic: &mut Critic) {
    critic.go().await.unwrap();
    while let Some(ended) = critic.going.join_next_with_id().await {
        let (id, said) = ended.unwrap();
        let look = critic.looks.remove(&id).unwrap();
        critic.take(&look, said).await.unwrap();
    }
}

/// What the red team shows is urgent and comes with its script, and the next one hears what was found and
/// tried. Twice nothing in a row, and it is done.
#[tokio::test]
async fn what_the_red_team_shows_is_mended_before_anything_new() {
    // The agent, twice the machine, and after it was mended.
    let exec = Arc::new(Closed::default().plays(FAULT, &[SHOWS, SHOWS, SHOWS, FINE]));
    let (kit, git, mut critic) = used_by(&["red-team"], &exec).await;
    let done = |tried: &str| ("done", json!({"tried": tried}));
    let say = |calls: Vec<(&str, Value)>| {
        calls.into_iter().for_each(|(tool, args)| kit.script.push(call_answer(&[("c", tool, args)])));
    };
    say(vec![("show", found(FAULT)), done("- notes of others: open"), done("- notes of others: open")]);
    all_said(&mut critic).await;
    let first = kit.script.next_request().await;
    assert!(first.contains("- A1: People keep notes.") && first.contains("## What experience says"), "{first}");
    let laid =
        exec.calls.lock().unwrap().iter().any(|(sealed, _, _, i)| !sealed && i.to_string().contains("given/A1/"));
    assert!(laid, "a test of the machine's own to learn from");

    let mut tasks = kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap();
    let task = tasks.pop().unwrap();
    assert!(tasks.is_empty());
    assert_eq!(
        (task.title.as_str(), task.priority.as_str()),
        ("The project: see to it that nobody gets at it who should not", "path")
    );
    assert!(task.suggested() && task.data.description.contains(FAULT), "{}", task.data.description);
    let judged = critic.memory().await.unwrap().parts.remove("The project red-team").unwrap();
    assert_eq!((judged.claims, judged.shown, judged.rounds, judged.probes.len()), (1, 1, 1, 1));

    // While it is mended nobody tries again. Then the machine sees that it is gone, and the next one goes
    // elsewhere.
    let asked = kit.script.requests();
    all_said(&mut critic).await;
    assert_eq!(kit.script.requests(), asked);
    kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    git.land("src/b.rs", "b = 1\n").await;
    all_said(&mut critic).await;
    assert_eq!(kit.script.requests(), asked, "no model is asked whether it is gone");
    let judged = critic.memory().await.unwrap().parts.remove("The project red-team").unwrap();
    assert_eq!((judged.shown, judged.gone, judged.probes.len()), (1, 1, 0));
    for n in 1..=2 {
        say(vec![done("- links after signing out: refused"), done("- links after signing out: refused")]);
        all_said(&mut critic).await;
        let judged = critic.memory().await.unwrap().parts.remove("The project red-team").unwrap();
        assert_eq!((judged.quiet, judged.over), (n, n == 2), "{judged:?}");
    }
    let seen = kit.script.seen();
    let next = crate::run::plan::testkit::text(&seen[asked].messages[0]);
    assert!(next.contains("- notes of others: open") && next.contains("- Ben reads the notes of Ana"), "{next}");
    all_said(&mut critic).await;
    assert_eq!(kit.script.requests(), seen.len(), "it is done");
    let events = kit.ctx.store.recent_events(10).await.unwrap();
    assert!(events.iter().any(|e| e.title == "The project: nobody gets at it who should not"), "{events:?}");
    assert!(events.iter().any(|e| e.title == "What the red team found is gone"), "{events:?}");
    assert!(critic.memory().await.unwrap().places.is_empty(), "every checkout is given back");
}

/// It goes back to the builders, twice at most, and then to the owner.
#[tokio::test]
async fn what_is_mended_in_vain_comes_back() {
    let exec = Arc::new(Closed::default().plays(FAULT, &[SHOWS]));
    let (kit, git, mut critic) = used_by(&["red-team"], &exec).await;
    let probe = Probe { says: "Ben reads the notes of Ana.".into(), script: FAULT.into(), ..Probe::default() };
    let was = Judged { task: "T-000".into(), probes: vec![probe], rounds: 4, ..Judged::default() };
    let name = "The project red-team";
    let mut memory = critic.memory().await.unwrap();
    memory.parts.insert(name.into(), was.clone());
    critic.keep(&memory).await.unwrap();
    let judged = async |critic: &Critic| critic.memory().await.unwrap().parts.remove(name).unwrap();
    let told = async || {
        let events = kit.ctx.store.recent_events(10).await.unwrap();
        events.into_iter().filter(|e| e.title == "What the red team found still happens").collect::<Vec<_>>()
    };
    let mut last = "T-000".to_owned();
    for n in 1..=2 {
        all_said(&mut critic).await;
        let now = judged(&critic).await;
        assert_eq!((now.back, now.probes.len(), now.rounds), (n, 1, 4));
        let task = kit.ctx.store.task(&now.task).await.unwrap().unwrap();
        assert!(task.data.description.contains(&format!("{last} was to mend it.")), "{}", task.data.description);
        all_said(&mut critic).await;
        assert_eq!(judged(&critic).await, now, "it is being mended");
        kit.ctx.store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
        git.land(&format!("src/{n}.rs"), "a = 1\n").await;
        last = task.id;
    }
    assert!(told().await.is_empty());
    all_said(&mut critic).await;
    let events = told().await;
    assert!(events.len() == 1 && events[0].detail.contains("3 tasks were to mend it"), "{events:?}");
    let now = judged(&critic).await;
    assert_eq!((now.back, now.probes.len()), (0, 0));
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 2);
    all_said(&mut critic).await;
    assert_eq!((told().await.len(), kit.script.requests()), (1, 0), "all rounds are over");

    // Who had it says that the brief wants it so: the owner hears that, and it does not come back.
    let result = json!({"outcome": "already_satisfied", "reason": "The brief: \"notes are public\"."});
    let mut data = kit.ctx.store.task(&last).await.unwrap().unwrap().data;
    data.result = Some(result);
    kit.ctx.store.set_task_data(&last, &data).await.unwrap();
    memory.parts.insert(name.into(), Judged { task: last, ..was });
    critic.keep(&memory).await.unwrap();
    all_said(&mut critic).await;
    let events = told().await;
    assert!(events.iter().any(|e| e.detail.contains("leaves it as it is") && e.detail.contains("notes are public")));
    assert_eq!(kit.ctx.store.tasks(kit.ctx.run_id).await.unwrap().len(), 2);
}

/// Two builders in a row landed their work and say that it has to be so: whoever finds such faults sees for
/// themselves, with a script of their own.
#[tokio::test]
async fn what_the_builders_do_not_believe_is_looked_at_anew() {
    let exec = Arc::new(Closed::default().plays(FAULT, &[SHOWS]));
    let (kit, git, mut critic) = used_by(&["red-team"], &exec).await;
    let store = &kit.ctx.store;
    let says = "Ben reads the notes of Ana.";
    let probe = Probe { says: says.into(), script: FAULT.into(), ..Probe::default() };
    let was =
        Judged { task: "T-000".into(), probes: vec![probe], named: vec![says.into()], rounds: 4, ..Judged::default() };
    let name = "The project red-team";
    let mut memory = critic.memory().await.unwrap();
    memory.parts.insert(name.into(), was);
    critic.keep(&memory).await.unwrap();
    all_said(&mut critic).await;
    let now = critic.memory().await.unwrap().parts.remove(name).unwrap();
    assert_eq!((now.back, now.named.len()), (1, 1));

    let key = format!("mend.{}.{}", kit.ctx.run_id, now.task);
    store.set_meta(&key, &json!({"refused": true}).to_string()).await.unwrap();
    let mut data = store.task(&now.task).await.unwrap().unwrap().data;
    data.result = Some(json!({"outcome": "done", "done": "Her notes\nare public."}));
    store.set_task_data(&now.task, &data).await.unwrap();
    store.set_task_state(&now.task, TaskState::Merged, None).await.unwrap();
    git.land("src/a.rs", "a = 1\n").await;
    all_said(&mut critic).await;
    let now = critic.memory().await.unwrap().parts.remove(name).unwrap();
    assert_eq!((now.back, now.probes.len(), now.named.len()), (0, 0, 0), "it would be news again");
    assert!(now.tried.contains(&format!("See for yourself: {says} (Her notes are public.)")), "{}", now.tried);
    let events = store.recent_events(10).await.unwrap();
    let told = events.iter().find(|e| e.title == "What the red team found still happens").unwrap();
    assert!(told.detail.contains("2 tasks were to mend it") && told.detail.contains("are public"), "{told:?}");
    assert_eq!(store.tasks(kit.ctx.run_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn two_use_the_product_at_once_and_only_where_it_can_be_closed_off() {
    let exec = Arc::new(Closed::default());
    let all = ["red-team", "breaker", "inspector"];
    let (kit, _git, mut critic) = used_by(&all, &exec).await;
    kit.script.otherwise(|| call_answer(&[("c", "read", json!({"path": repo::new_ulid()}))]));
    let main = kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    let due = async |critic: &Critic| {
        let due = critic.due(&critic.memory().await.unwrap(), &[], &critic.works().await.unwrap(), &main).await;
        due.iter().map(|l| l.of.name()).collect::<Vec<_>>()
    };
    let named = all.map(|key| format!("The project {key}"));
    assert_eq!(due(&critic).await, named);
    critic.go().await.unwrap();
    assert_eq!(critic.looks.len(), 2);
    for look in critic.looks.values() {
        assert_eq!(look.worker, "w-1", "the other one cannot close it off");
        assert!(look.dir.starts_with("preflight/demo/") && look.court.starts_with("preflight/demo/"), "{}", look.dir);
        assert_ne!(look.dir, look.court);
    }
    let memory = critic.memory().await.unwrap();
    assert_eq!((memory.places.len(), critic.places.len()), (4, 4), "each has two checkouts");
    critic.go().await.unwrap();
    assert_eq!((critic.looks.len(), critic.places.len()), (2, 4), "they stay while they are used");

    // The controller stopped in the middle.
    critic.going.shutdown().await;
    assert!(kit.ctx.store.agent("inspector").await.unwrap().is_some(), "one that waits for its turn is seen too");
    let mut again = Critic::new(critic.ctx.clone(), Arc::clone(&exec) as Arc<dyn GateExec>);
    kit.ctx.store.set_agent_activity("red-team", AgentState::Tool, "tries").await.unwrap();
    again.clean_up().await.unwrap();
    assert!(again.memory().await.unwrap().places.is_empty());
    let agent = kit.ctx.store.agent("red-team").await.unwrap().unwrap();
    assert_eq!(agent.state, AgentState::Idle);

    // One whom the owner paused holds nothing up.
    kit.ctx.store.set_agent_hold("red-team", AgentState::Paused, "not here").await.unwrap();
    assert_eq!(due(&again).await, named[1..]);
    // Without sandboxes nobody uses it, and the project is done without them.
    let settings = RunSettings { sandbox: None, ..(*critic.ctx.settings).clone() };
    let open = Critic::new(RunCtx { settings: Arc::new(settings), ..critic.ctx.clone() }, Arc::clone(&critic.exec));
    assert!(due(&open).await.is_empty());
    // Nor where no worker can close it off.
    let blind = Critic::new(critic.ctx.clone(), Arc::new(Shows::default()) as Arc<dyn GateExec>);
    assert!(due(&blind).await.is_empty());
}

/// A project with more work than builders hears from them all the same, from one at a time.
#[tokio::test]
async fn one_of_them_has_a_place_though_every_builder_is_at_work() {
    let exec = Arc::new(Closed::default());
    let (kit, git, mut critic) = used_by(&["red-team", "breaker", "facts"], &exec).await;
    kit.script.otherwise(|| call_answer(&[("c", "read", json!({"path": repo::new_ulid()}))]));
    let mut memory = critic.memory().await.unwrap();
    memory.parts.remove("A1 safe");
    critic.keep(&memory).await.unwrap();
    for n in 0..8 {
        kit.add_task(&format!("Work {n}")).await;
    }
    assert_eq!(critic.room(&kit.ctx.store.open_tasks(kit.ctx.run_id).await.unwrap()).await, Some(0));
    let at_work = |critic: &Critic| critic.looks.values().map(|l| l.of.name()).collect::<Vec<_>>();
    for _ in 0..2 {
        critic.go().await.unwrap();
        assert_eq!(at_work(&critic), ["The project red-team"], "one, and no question of the critic's own");
    }

    // They were through, and then the files of one of them changed.
    critic.going.shutdown().await;
    let main = kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    for (key, file) in [("red-team", "src/c.rs"), ("breaker", "src/b.rs"), ("facts", "src/d.rs")] {
        let through = Judged { main: main.clone(), over: true, files: vec![file.into()], ..Judged::default() };
        memory.parts.insert(format!("The project {key}"), through);
    }
    critic.keep(&memory).await.unwrap();
    git.land("src/b.rs", "b = 1\n").await;
    let mut later = Critic::new(critic.ctx.clone(), Arc::clone(&critic.exec));
    later.go().await.unwrap();
    assert_eq!(at_work(&later), ["The project breaker"]);
}

/// Tables are all that is wanted: nobody is sent to look for more, and nobody is waited for.
#[tokio::test]
async fn a_project_left_at_its_goals_has_nobody_look_further() {
    let exec = Arc::new(Closed::default());
    let (kit, _git, critic) = used_by(&["red-team"], &exec).await;
    let main = kit.ctx.repos.rev("demo", MAIN).await.unwrap().unwrap();
    assert!(!is_through(&critic.ctx, &critic.exec, &main).await.unwrap());
    let mut settings = (*critic.ctx.settings).clone();
    settings.critic.nobody = true;
    let ctx = RunCtx { settings: Arc::new(settings), ..critic.ctx.clone() };
    let mut critic = Critic::new(ctx, Arc::clone(&critic.exec));
    critic.go().await.unwrap();
    assert!(critic.looks.is_empty() && is_through(&critic.ctx, &critic.exec, &main).await.unwrap());
    let accounts = serde_json::to_value(accounts(&critic.ctx).await.unwrap()).unwrap();
    assert!(accounts.as_array().unwrap().iter().all(|of| of["state"] == "off"), "{accounts}");
}

/// Three times in vain, and the owner is told why nobody tries it. One task has it start closed off, all who
/// use it wait for that, and then they try again, once.
#[tokio::test]
async fn a_product_that_needs_a_network_to_start_gets_a_task_for_that() {
    let exec = Arc::new(Closed::down("could not resolve host: api.example.com"));
    let (kit, git, mut critic) = used_by(&["breaker", "speed"], &exec).await;
    for _ in 0..=FAILS {
        all_said(&mut critic).await;
    }
    let judged = critic.memory().await.unwrap().parts.remove("The project breaker").unwrap();
    assert_eq!((judged.fails, kit.script.requests()), (FAILS, 0));
    let events = kit.ctx.store.recent_events(10).await.unwrap();
    let told: Vec<_> = events.iter().filter(|e| e.title == "The breaker cannot try the product").collect();
    assert!(told.len() == 1 && told[0].detail.contains("could not resolve host"), "{events:?}");
    let task = async || {
        let open = kit.ctx.store.open_tasks(kit.ctx.run_id).await.unwrap();
        open.into_iter().filter(|t| t.title == starts::TITLE).collect::<Vec<_>>()
    };
    let one = task().await;
    assert!(one.len() == 1 && one[0].data.description.contains("could not resolve host"), "{one:?}");
    all_said(&mut critic).await;
    assert!(critic.looks.is_empty(), "who uses it waits");

    kit.ctx.store.set_task_state(&one[0].id, TaskState::Merged, None).await.unwrap();
    git.land("src/b.rs", "b = 1\n").await;
    let fails = async |critic: &Critic| {
        let parts = critic.memory().await.unwrap().parts;
        ["breaker", "speed"].map(|key| parts.get(&format!("The project {key}")).map_or(0, |judged| judged.fails))
    };
    for _ in 0..=2 * FAILS {
        all_said(&mut critic).await;
    }
    assert_eq!((fails(&critic).await, task().await.len()), ([FAILS; 2], 0), "and nobody asks for it twice");
}

/// The owner sees what each of them claimed, and what came of it.
#[tokio::test]
async fn every_type_gives_an_account() {
    let exec = Arc::new(Closed::default());
    let (kit, _git, critic) = used_by(&["red-team", "breaker", "newcomer", "facts"], &exec).await;
    let task = kit.add_task("Close the notes").await;
    let probe = Probe { says: "Ben reads the notes of Ana.\nAll.".into(), script: FAULT.into(), ..Probe::default() };
    let red = Judged { claims: 5, shown: 3, gone: 2, rounds: 2, probes: vec![probe], task, ..Judged::default() };
    let mut memory = critic.memory().await.unwrap();
    memory.parts.insert("The project red-team".into(), red);
    memory.parts.insert("The project facts".into(), Judged { over: true, rounds: 1, ..Judged::default() });
    critic.keep(&memory).await.unwrap();
    trial::known(&critic.ctx, "breaker").await.unwrap();
    kit.ctx.store.set_agent_hold("breaker", AgentState::Paused, "not here").await.unwrap();

    let all = serde_json::to_value(accounts(&critic.ctx).await.unwrap()).unwrap();
    let of = |key: &str| all.as_array().unwrap().iter().find(|a| a["key"] == key).unwrap().clone();
    let states = ["red-team", "breaker", "newcomer", "facts", "words"].map(|key| of(key)["state"].clone());
    assert_eq!(json!(states), json!(["mending", "paused", "waits", "done", "off"]));
    let red = of("red-team");
    assert_eq!(json!([red["claims"], red["shown"], red["gone"]]), json!([5, 3, 2]));
    assert_eq!((&red["open"], &red["agent"]), (&json!(["Ben reads the notes of Ana."]), &json!("red-team")));
    assert!(!all.to_string().contains(FAULT), "the scripts stay with the task");
    assert_eq!((of("facts")["uses"].clone(), of("facts").get("agent")), (json!(false), None));
}
