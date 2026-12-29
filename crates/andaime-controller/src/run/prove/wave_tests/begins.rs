//! What begins once the plan is there: the pieces of the first slice, the tests, and what is built beside them.

use super::*;

#[tokio::test]
async fn with_the_plan_there_all_tests_and_the_whole_first_slice_begin_at_once() {
    let mut l = Loop::waving(20).await;
    l.kit.script.otherwise(|| crate::run::testkit::call_answer(&[("v", "verdict", json!({"decision": "approve"}))]));
    let store = l.kit.ctx.store.clone();
    l.look().await;
    for (rank, id, needs) in [(1, "A", &[][..]), (2, "B", &["A"]), (3, "C", &["B"])] {
        l.untested(id, rank, needs).await;
    }
    let plan_task = l.all_there().await;
    l.staff(4, 4);
    l.lands(&plan_task, &plan("None.")).await;
    l.look().await;

    // Nobody waits for a first test: the plan says how the product starts.
    let (version, recipe) = crate::run::prove::recipe(&l.kit.ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.build.as_str(), recipe.start.len()), (1, "sh ./build.sh", 1));
    let writers = l.writers().await;
    assert_eq!(writers.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["A", "B", "C"], "C needs B, B needs A");
    let told = crate::run::prove::write::tell_writer(&l.kit.ctx, &writers[1].1).await.unwrap().unwrap();
    for part in ["How the product starts is decided", "What it needs has no test yet", "**A: A works**"] {
        assert!(told.contains(part), "{part}\n---\n{told}");
    }

    let slices = l.slices().await;
    assert_eq!(slices.len(), 2, "the third part gives the first slice nothing: {slices:?}");
    assert_eq!(
        (
            slices[0].title.as_str(),
            slices[0].data.files.as_slice(),
            slices[0].cluster.as_str(),
            slices[0].kind.as_str()
        ),
        ("First slice 1: it finds two files.", &["core/**".to_owned()][..], "core", "build")
    );
    let (frame, other) = (l.told(&slices[0]).await, l.told(&slices[1]).await);
    for part in ["You make the frame too", "- output (out/): it prints them.", "build: \"sh ./build.sh\""] {
        assert!(frame.contains(part), "{part}\n---\n{frame}");
    }
    assert!(other.contains("Somebody else makes the frame") && other.contains("> it prints them."), "{other}");
    assert_eq!(l.state().await.line(), "the plan is there: docs/PLAN.md; 0 of 2 pieces of the first slice are built");
    l.restart();
    l.look().await;
    assert_eq!((l.slices().await.len(), l.writers().await.len()), (2, 3), "a restart begins nothing twice");

    // The tests are there first: the goals wait for the first slice, and that is no rest.
    for (id, task) in l.writers().await {
        l.new_test(&id, 30).await;
        store.set_task_state(&task.id, TaskState::Merged, None).await.unwrap();
    }
    assert!(l.look().await.is_empty());
    let told = store.recent_events(20).await.unwrap();
    assert!(!told.iter().any(|e| e.title.starts_with("Nothing is worked on")), "{told:?}");

    // The frame goes to the next builder when the first got nowhere.
    let caller = l.build(&slices[0].id, &[("core/half.rs", "x = 1\n")]).await;
    let r = l.finish(&caller, "h1", json!({"outcome": "blocked", "reason": "there is no compiler"})).await;
    assert!(r.end && !r.is_error && !r.content.contains("overseer"), "{}", r.content);
    l.look().await;
    l.look().await;
    let again = l.slices().await.into_iter().find(|t| t.title == slices[0].title).unwrap();
    assert_ne!(again.id, slices[0].id);
    let told = l.told(&again).await;
    assert!(told.contains("before you did not get it to main: there is no compiler"), "{told}");
    assert!(told.contains(&format!("What {} wrote is pushed", slices[0].id)), "{told}");

    // It is on main: A is worked on, and what needs A is begun beside it.
    l.git.land("core/a.rs", "x = 1\n").await;
    store.set_task_state(&again.id, TaskState::Merged, None).await.unwrap();
    let mut pieces = l.look().await;
    let of = |p: &Piece| (p.task.data.outcome.clone().unwrap(), p.task.data.in_advance);
    let on: Vec<(String, bool)> = pieces.iter().map(of).collect();
    assert_eq!(on, [("A".to_owned(), false), ("B".to_owned(), true), ("C".to_owned(), true)]);
    assert_eq!((pieces[0].task.priority.as_str(), pieces[1].task.priority.as_str()), ("path", "normal"));
    let text = &pieces[1].text;
    assert!(text.contains("### Built in advance") && text.contains("stands on A (\"A works\")"), "{text}");
    // Its steps are built one after the other, and none of it is a try.
    let mut pieces = pieces.split_off(1);
    for step in ["step 1: the page opens", "step 2: the account is made", "step 3: they are signed in"] {
        let titles: Vec<&str> = pieces.iter().map(|p| p.task.title.as_str()).collect();
        assert_eq!(titles, [format!("B {step}"), format!("C {step}")]);
        for piece in &pieces {
            l.merge(&piece.task.id).await;
        }
        pieces = l.look().await;
    }
    let run = l.kit.ctx.run_id;
    let of_b = crate::run::prove::write::pieces(store.outcome_tasks(run, "B").await.unwrap());
    let ended = of_b.iter().filter(|t| !t.state.is_open()).count();
    assert_eq!((ended, crate::run::prove::next::tries(&l.row("B").await, &of_b)), (3, 0));
    assert!(pieces.is_empty(), "nobody tried them yet: {pieces:?}");

    // Seen live: twenty goals waited so for others while their tests named a fault for hours. Each is mended,
    // but not for ever: the cause may be what it waits for.
    l.land("A").await;
    pieces = l.look().await;
    for _ in 0..2 {
        assert_eq!(asked_for(&pieces).into_iter().collect::<HashSet<_>>(), HashSet::from(["A", "B", "C"]));
        l.land("A").await;
        for piece in pieces.iter().filter(|p| p.outcome() != "A") {
            assert!(!piece.task.data.in_advance);
            assert_eq!(piece.task.priority, "normal", "what waits for nobody goes first");
            for part in ["### What it stands on is not finished", "which others build at the same time"] {
                assert!(piece.text.contains(part), "{part}\n---\n{}", piece.text);
            }
            l.merge(&piece.task.id).await;
        }
        pieces = l.look().await;
    }
    assert!(!asked_for(&pieces).contains(&"B"), "{pieces:?}");

    // A works: B goes on like any other.
    l.bench.of.lock().unwrap().push(("A", 3));
    l.land("A").await;
    let pieces = l.look().await;
    assert_eq!(pieces.iter().map(of).collect::<Vec<_>>(), [("B".to_owned(), false)]);
    assert!(!pieces[0].text.contains("### Built in advance"));
}

#[tokio::test]
async fn a_project_that_began_with_work_builds_its_outcomes_side_by_side() {
    for (stands, first) in [(false, vec!["A"]), (true, vec!["A", "B"])] {
        let mut l = Loop::new(&["A", "B"]).await;
        let ctx = l.kit.ctx.clone();
        let policy = andaime_store::LeasePolicy::Optimistic;
        brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), stands, ..Brief::default() }).await.unwrap();
        assert_eq!(asked_for(&l.look().await), first, "it stands: {stands}");
        assert_eq!(ground(&ctx).await.unwrap().ground, if stands { Ground::There } else { Ground::Unplanned });

        // What has no test yet is begun too, and nobody is sent to a plan that is not there.
        l.untested("D", 3, &[]).await;
        assert!(l.look().await.is_empty(), "who writes its test is not known yet");
        for (_, task) in l.writers().await {
            l.kit.add_agent("research-01").await;
            let given = ctx.store.dispatch_task_leased(&task.id, "research-01", "w-1", task.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
        }
        l.pool(20);
        let pieces = l.look().await;
        assert_eq!(asked_for(&pieces), if stands { vec!["D"] } else { vec![] });
        for Piece { text, .. } in &pieces {
            assert!(text.contains("Build on what the repository has") && !text.contains(PLAN), "{text}");
        }

        // Seen live: its builder found the step done, and one more was sent to find the same, until there was
        // a test. The next step is begun, and the test has the last word.
        for piece in pieces {
            let id = piece.task.id.clone();
            l.kit.add_agent("builder-01").await;
            let given = ctx.store.dispatch_task_leased(&id, "builder-01", "w-1", piece.task.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
            let cause = crate::run::prove::ahead::FOUND_DONE;
            let result = json!({"summary": "nothing to do"});
            let back = ctx.store.hand_back_task(ctx.run_id, &id, "builder-01", &result, cause, "/api answers so").await;
            assert!(matches!(back.unwrap(), FinishOutcome::Done(_)));
            assert!(l.look().await.is_empty(), "that one is ended first");
            assert_eq!(ctx.store.task(&id).await.unwrap().unwrap().state, TaskState::Replaced);
            let next = l.look().await.remove(0).task;
            assert_eq!((next.data.outcome.as_deref(), next.data.step), (Some("D"), Some(2)), "{next:?}");
            // It works meanwhile: what was handed back is not left over.
            l.kit.add_agent("builder-02").await;
            let given = ctx.store.dispatch_task_leased(&next.id, "builder-02", "w-1", next.data, policy).await;
            assert!(matches!(given.unwrap(), DispatchOutcome::Claimed));
            let back = ctx.store.hand_back_task(ctx.run_id, &next.id, "builder-02", &result, "blocked", "no").await;
            assert!(matches!(back.unwrap(), FinishOutcome::Done(_)));
            l.new_test("D", 30).await;
            l.bench.of.lock().unwrap().push(("D", 3));
            for _ in 0..3 {
                l.look().await;
            }
            assert_eq!(ctx.store.task(&next.id).await.unwrap().unwrap().state, TaskState::Replaced);
        }
    }
}

#[tokio::test]
async fn a_project_that_is_being_built_is_not_cut_into_pieces_any_more() {
    let mut l = Loop::new(&["A"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    assert_eq!(l.look().await.len(), 1);
    l.land("A").await;
    save(&ctx.store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land(PLAN, &plan("None.")).await;
    l.look().await;
    assert!(l.slices().await.is_empty() && l.papers().await.is_empty());
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::There);
    let (version, recipe) = crate::run::prove::recipe(&ctx).await.unwrap().unwrap();
    assert_eq!((version, recipe.build.as_str()), (1, "make"), "what is so today stays so");
}

/// Seen live: a first goal was begun before the plan was there. So nothing was cut, and one agent after the
/// other, seven in all, tried to make alone what the whole project stands on, while a hundred waited.
#[tokio::test]
async fn goals_that_brought_nothing_yet_make_way_for_the_first_slice() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let begun = l.look().await.remove(0).task;
    // As the version before this one left it.
    save(&ctx.store, "demo", &Wave { there: true, cut: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land(PLAN, &plan("None.")).await;
    let caller = l.build(&begun.id, &[("core/half.rs", "x = 1\n")]).await;
    assert!(l.look().await.is_empty());
    let titles: Vec<String> = l.slices().await.into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["First slice 2: it prints them."], "its builder makes the frame, and nobody waits for them");
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::Slice);

    let r = l.finish(&caller, "h1", json!({"outcome": "blocked", "reason": "all of it is missing"})).await;
    assert!(r.end && !r.is_error, "{}", r.content);
    assert!(l.look().await.is_empty(), "no goal is begun beside the first slice");
    l.look().await;
    assert_eq!(ctx.store.task(&begun.id).await.unwrap().unwrap().state, TaskState::Replaced);
    let mut slices = l.slices().await;
    slices.sort_by(|a, b| a.title.cmp(&b.title));
    assert_eq!(slices.len(), 2, "{slices:?}");
    let (frame, other) = (l.told(&slices[0]).await, l.told(&slices[1]).await);
    for part in ["did not get it to main: all of it is missing", &format!("What {} wrote is pushed", begun.id)] {
        assert!(frame.contains(part) && !other.contains(part), "{part}\n---\n{frame}");
    }
    l.look().await;
    assert_eq!(l.slices().await.len(), 2, "it is cut once");
}

/// Seen live: a goal passed its test on an empty main, for the recipe started what the test had brought, and
/// somebody who was to mend it ended with "there is nothing here". So the project was taken for one that is
/// being built. For five hours one agent after the other went at its first goal, and the rest waited.
#[tokio::test]
async fn a_project_with_nothing_on_main_is_never_taken_for_one_that_is_being_built() {
    let mut l = Loop::of_brief(Brief { text: BRIEF.into(), ..Brief::default() }).await;
    let ctx = l.kit.ctx.clone();
    let recipe = Recipe { build: "make".into(), build_secs: 60, ..Recipe::default() };
    ctx.store.put_proof("demo", None, serde_json::to_value(recipe).unwrap(), "owner").await.unwrap();
    l.tested("A", 0, &[]).await;
    l.tested("B", 1, &["A"]).await;
    let first = l.look().await.remove(0).task;
    l.ends(&first, TaskState::Merged).await;
    ctx.store.outcome_reached("demo", "B", 1).await.unwrap();
    let passed_over = Wave { there: true, cut: true, looked_back: true, version: 1, ..Wave::default() };
    save(&ctx.store, "demo", &passed_over).await.unwrap();
    // Its plan does not say what its parts give the first slice: that is asked for once.
    l.git.land(PLAN, "# Plan\n\n## Parts\n\nOne does the work, one prints it.\n").await;
    l.look().await;
    assert_eq!(l.papers().await.len(), 1);
    assert_eq!(l.row("B").await.best, 0, "nothing worked");
    l.look().await;
    assert_eq!((l.papers().await.len(), l.slices().await.len()), (1, 0));
    assert_eq!(ground(&ctx).await.unwrap().ground, Ground::Slice);
}

/// Seen live: ninety agents of four projects wrote tests at once, builders among them. Each turn at a model
/// took three times as long for everybody, and nobody was left to begin on a goal.
#[tokio::test]
async fn a_few_tests_are_written_at_once_and_builders_are_kept_for_what_can_begin() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    let wave = Wave { there: true, cut: true, looked_back: true, version: 1, ..Wave::default() };
    save(&ctx.store, "demo", &wave).await.unwrap();
    for (rank, id) in (3..).zip(["C", "D", "E", "F", "G", "H"]) {
        l.untested(id, rank, &["A"]).await;
    }
    let pieces = l.look().await;
    let on: Vec<bool> = pieces.iter().map(|p| p.task.data.in_advance).collect();
    assert_eq!(on, [false, true], "A is worked on, and B is begun beside it");
    let writers = l.writers().await;
    let on: Vec<(&str, &str)> = writers.iter().map(|(id, t)| (id.as_str(), t.cluster.as_str())).collect();
    assert_eq!(on, [("C", "study"), ("D", "study"), ("E", "study"), ("F", "study")], "both builders are taken");

    // Many more agents have nothing to do, and one more test is begun: a quarter of the team is at them.
    l.staff(2, 20);
    l.look().await;
    assert_eq!(l.writers().await.len(), 5);
    l.new_test("C", 30).await;
    ctx.store.set_task_state(&writers[0].1.id, TaskState::Merged, None).await.unwrap();
    l.look().await;
    let ids: Vec<String> = l.writers().await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["D", "E", "F", "G", "H"], "the next takes its place");
}

/// A project that was done and is started again has a new run, and none of the tasks that built it.
#[tokio::test]
async fn what_an_earlier_run_built_is_not_begun_anew() {
    let mut l = Loop::new(&["A", "B"]).await;
    let ctx = l.kit.ctx.clone();
    brief::keep(&ctx.store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
    ctx.store.outcome_reached("demo", "A", 1).await.unwrap();
    save(&ctx.store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
    l.git.land("src/a.rs", "x = 2\n").await;
    l.git.land(PLAN, &plan("None.")).await;
    assert!(!l.look().await.is_empty(), "the goals go on at once");
    assert!(l.slices().await.is_empty() && l.papers().await.is_empty());
}

impl Loop {
    /// A project in which A worked once, with a plan on main, and `builders` agents that build beside one
    /// that looks things up. The pool may add `more`.
    async fn planned(builders: u32, more: u32) -> Self {
        let mut l = Self::new(&["A"]).await;
        let store = l.kit.ctx.store.clone();
        brief::keep(&store, "demo", Brief { text: BRIEF.into(), ..Brief::default() }).await.unwrap();
        store.outcome_reached("demo", "A", 1).await.unwrap();
        save(&store, "demo", &Wave { there: true, version: 1, ..Wave::default() }).await.unwrap();
        l.git.land(PLAN, &plan("None.")).await;
        l.staff(builders, 1);
        l.pool(more);
        l
    }

    fn pool(&mut self, more: u32) {
        let mut settings = (*self.kit.ctx.settings).clone();
        (settings.pool.autoscale, settings.pool.max_extra) = (more > 0, more);
        self.kit.ctx.settings = Arc::new(settings);
        self.restart();
    }

    async fn ends(&self, task: &TaskRow, state: TaskState) {
        self.kit.ctx.store.set_task_state(&task.id, state, None).await.unwrap();
    }
}

/// Seen live: of 35 outcomes 9 had a task, for the pool adds no builder before work waits for one, and no
/// work was handed out before a builder was free.
#[tokio::test]
async fn what_has_no_test_yet_is_built_while_it_is_written_by_as_many_as_the_team_may_have() {
    let mut l = Loop::planned(2, 0).await;
    for (rank, id) in [(1, "B"), (2, "C"), (3, "D"), (4, "E")] {
        l.untested(id, rank, &[]).await;
    }
    assert_eq!(asked_for(&l.look().await), ["A"], "who writes the tests is not known yet");
    assert_eq!(l.writers().await.len(), 4);
    for (_, task) in l.writers().await {
        l.give(&task).await;
    }
    l.kit.add_agent("builder-01").await;
    assert!(l.look().await.is_empty(), "both builders have work, and nobody comes to help them");

    l.pool(20);
    let pieces = l.look().await;
    assert_eq!(asked_for(&pieces), ["B", "C", "D", "E"]);
    let Piece { task, text } = &pieces[0];
    assert_eq!((task.title.as_str(), task.priority.as_str()), ("B step 1: the page opens", "normal"));
    assert_eq!(task.data.not_by, ["research-01"], "whoever knows the test builds nothing for it");
    assert!(text.contains("### Built in advance") && text.contains("Its test is written at the same time"), "{text}");
    assert!(!text.contains("stands on"), "{text}");

    // A step that two builders gave up waits until the machine can try it.
    l.ends(task, TaskState::Replaced).await;
    let again = l.look().await;
    assert_eq!(asked_for(&again), ["B"]);
    l.ends(&again[0].task, TaskState::Replaced).await;
    assert!(l.look().await.is_empty());

    // The test is there: from now on it says what is next, and what was built in advance is no try.
    let writer = l.writers().await.remove(0).1;
    l.new_test("B", 30).await;
    l.ends(&writer, TaskState::Merged).await;
    l.bench.of.lock().unwrap().push(("B", 1));
    let pieces = l.look().await;
    assert_eq!(pieces.iter().map(|p| p.task.title.as_str()).collect::<Vec<_>>(), ["B step 2: the account is made"]);
    assert!(!pieces[0].task.data.in_advance && !pieces[0].text.contains("### Built in advance"));
}

/// A builder who waited for a test that is mended would wait for hours.
#[tokio::test]
async fn what_has_a_wrong_test_is_built_while_it_is_mended() {
    let mut l = Loop::planned(4, 0).await;
    l.tested("B", 1, &[]).await;
    l.bench.of.lock().unwrap().push(("B", 0));
    l.bench.says_of.lock().unwrap().push(("B", "broken the test has no address"));
    let pieces = l.look().await;
    let of: Vec<(&str, bool)> = pieces.iter().map(|p| (p.task.title.as_str(), p.task.data.in_advance)).collect();
    assert_eq!(of, [("A step 1: the page opens", false), ("B step 1: the page opens", true)]);
    assert!(!pieces[1].text.contains("the test has no address"), "{}", pieces[1].text);
}
