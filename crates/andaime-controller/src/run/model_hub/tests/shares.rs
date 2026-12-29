//! How projects share what an account allows.

use super::*;

#[tokio::test(start_paused = true)]
async fn projects_together_never_pass_what_the_account_allows() {
    let (streams, rate, burst) = (6, 2.0, 3);
    for projects in [2, 3] {
        let config = config(streams, rate, burst);
        let client = Account::new(Some(Duration::from_millis(4_100)));
        let hub = hub_of(&config, &client);
        let runs: Vec<_> = (0..projects).map(|i| join(&hub, &config, &format!("p{i}"), 1.0)).collect();
        let mut set = JoinSet::new();
        for run in &runs {
            workers(&mut set, run, 20);
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
        set.shutdown().await;

        assert_eq!(client.most_open(), streams, "{projects} projects: all of the streams, and none more");
        let starts: Vec<Instant> = client.seen.lock().unwrap().starts.iter().map(|(at, _)| *at).collect();
        assert!(starts.len() > 150, "{}", starts.len());
        for (i, from) in starts.iter().enumerate() {
            for (n, to) in starts[i..].iter().enumerate() {
                let allowed = f64::from(burst) + rate * (*to - *from).as_secs_f64() + 0.01;
                assert!((n + 1) as f64 <= allowed, "{} starts in {:?}", n + 1, *to - *from);
            }
        }
        settle().await;
        assert_unused(&hub);
    }
}

#[tokio::test(start_paused = true)]
async fn a_project_with_few_agents_gets_its_part_and_the_other_the_rest() {
    let config = config(8, 1000.0, 1000);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let (many, few) = (join(&hub, &config, "many", 1.0), join(&hub, &config, "few", 1.0));
    let mut set = JoinSet::new();
    // Alone, a project has the whole account.
    workers(&mut set, &many, 60);
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    let alone = client.held("many");
    assert!(alone > 79.0, "all 8 streams while nobody else wants one: {alone}");
    // Two agents want less than half of it: they get all they ask for, the other keeps the rest.
    workers(&mut set, &few, 2);
    tokio::time::sleep(Duration::from_secs(40)).await;
    let (many_held, few_held) = (client.held("many") - alone, client.held("few"));
    // An agent's stream goes to whoever waits when its turn ends, so its next turn may wait for
    // another to come back. By numbers alone, 2 of 62 agents would get 10 of these 320 seconds.
    assert!(few_held > 0.8 * 2.0 * 40.0, "2 streams for 40 s, nearly: {few_held}");
    assert!(many_held + few_held > 8.0 * 39.0, "no stream stays empty: {many_held} + {few_held}");
    set.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn weights_divide_the_streams_and_the_starts() {
    // Streams are what is short.
    let short_of_streams = config(8, 1000.0, 1000);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&short_of_streams, &client);
    let (heavy, light) = (join(&hub, &short_of_streams, "heavy", 3.0), join(&hub, &short_of_streams, "light", 1.0));
    let mut set = JoinSet::new();
    workers(&mut set, &light, 30);
    workers(&mut set, &heavy, 30);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let ratio = client.held("heavy") / client.held("light");
    assert!((2.7..3.3).contains(&ratio), "6 streams to 2: {ratio}");
    set.shutdown().await;

    // Starts are: every agent has a stream, and they wait for the rate.
    let short_of_starts = config(60, 2.0, 1);
    let client = Account::new(Some(Duration::from_millis(50)));
    let hub = hub_of(&short_of_starts, &client);
    let (heavy, light) = (join(&hub, &short_of_starts, "heavy", 3.0), join(&hub, &short_of_starts, "light", 1.0));
    let mut set = JoinSet::new();
    workers(&mut set, &light, 30);
    workers(&mut set, &heavy, 30);
    tokio::time::sleep(Duration::from_secs(120)).await;
    let (heavy, light) = (client.starts("heavy"), client.starts("light"));
    assert!((170..=190).contains(&heavy) && (55..=70).contains(&light), "{heavy} to {light} of 240 starts");
    set.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_control_turn_goes_before_the_workers_of_every_project() {
    let mut config = config(1, 1000.0, 1000);
    config.roles.overseer = config.roles.worker.clone();
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    let first = spawn_turn(&a, ModelRole::Worker, Priority::Normal);
    settle().await;
    let waiting: Vec<_> = [&a, &b, &a, &b].map(|run| spawn_turn(run, ModelRole::Worker, Priority::Normal)).into();
    settle().await;
    let control = spawn_turn(&a, ModelRole::Overseer, Priority::Control);
    settle().await;
    let begun = Instant::now();
    first.await.unwrap().unwrap();
    control.await.unwrap().unwrap();
    assert_eq!(begun.elapsed(), Duration::from_secs(2), "right after the turn that was under way");
    for turn in waiting {
        turn.await.unwrap().unwrap();
    }
    let order: Vec<String> = client.seen.lock().unwrap().starts.iter().skip(2).map(|(_, p)| p.clone()).collect();
    assert_eq!(order, ["b", "a", "b", "a"], "the workers take turns, the project that had none first");
}

#[test]
fn the_control_reserve_lasts_as_long_as_a_run_with_a_control_role() {
    let workers = config(4, 1000.0, 1000);
    let mut control = workers.clone();
    control.roles.overseer = control.roles.worker.clone();
    let hub = hub_of(&workers, &Account::new(None));
    let reserve = || hub.pools().next().unwrap().control_reserve();
    let alone = join(&hub, &workers, "w", 1.0);
    let _looked_at = hub.view(&control.roles);
    assert_eq!(reserve(), 0, "neither a run without a control role nor a look keeps one");
    let (a, b) = (join(&hub, &control, "a", 1.0), join(&hub, &control, "b", 1.0));
    assert_eq!(reserve(), 1);
    a.close();
    a.close();
    drop(a);
    assert_eq!(reserve(), 1, "b still runs, and a gave its part back once");
    b.give_up_reserve();
    assert_eq!(reserve(), 0, "a done run starts no control turn");
    let again = join(&hub, &control, "a", 1.0);
    assert_eq!(reserve(), 1);
    drop((again, b, alone));
    assert_eq!(reserve(), 0);
}

#[test]
fn what_an_account_showed_stays_when_a_run_ends() {
    let config = config(4, 1000.0, 1000);
    let hub = hub_of(&config, &Account::new(None));
    let breaker = |run: &ProviderModels| run.routes(ModelRole::Worker).unwrap().main.breaker;
    let (a, b) = (join(&hub, &config, "a", 1.0), join(&hub, &config, "b", 1.0));
    assert!(breaker(&a).reach().saw(118_000, 8_000));
    let learned = breaker(&a).reach().limit();
    assert!(learned.is_some());
    assert_eq!(breaker(&b).reach().limit(), learned, "the other project knows it too");
    drop((a, b));
    assert_eq!(breaker(&join(&hub, &config, "a", 1.0)).reach().limit(), learned, "and so does the next run");
}
