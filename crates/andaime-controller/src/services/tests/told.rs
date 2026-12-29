//! What agents are told of the services, and the program they are handed.

use super::*;

#[tokio::test]
async fn the_agents_are_told_what_they_have() {
    let w = world(
        "about = 'A test service.'\nper_minute = 60\nper_day = 2000\nat_once = 2\n\
         [[services.api.places]]\nids = '9100-9119'\n",
    )
    .await;
    let told = w.services.told("mine").unwrap();
    for part in [
        "$TEST_API_URL",
        "A test service.",
        "`GET /api/**`",
        "2 requests at once, 60 a minute and 2000 a day",
        "/.place",
        "`ids`",
        "SKIPPED",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    let short = w.services.told_short("mine").unwrap();
    assert!(short.len() < told.len() && short.contains("$TEST_API_URL") && short.contains("`POST /api/vms/*`"));
    for text in [&told, &short] {
        assert!(!text.contains("127.0.0.1") && !text.contains(SECRET) && !text.contains("api.header"), "{text}");
    }
    assert!(w.services.told("theirs").is_none() && w.services.told_short("theirs").is_none());
}

/// Each agent wrote its own program to make a machine, and each made the same mistakes.
#[tokio::test]
async fn a_ready_program_is_handed_to_whoever_asks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("machine.py");
    std::fs::write(&file, "def make(): ...\n").unwrap();
    let mut w = world(&format!("helper = '{}'\n", file.display())).await;
    let one = w.call("builder-01.1.1.0").await;
    let got = w.get(&one, "api/.helper").await;
    assert_eq!((got.status, got.body.as_str()), (200, "def make(): ...\n"));
    std::fs::write(&file, "def make(): pass\n").unwrap();
    assert_eq!(w.get(&one, "api/.helper").await.body, "def make(): pass\n", "as it is now");
    assert_eq!(w.asked(), 0, "none of this is the service's business");
    assert!(w.services.told("mine").unwrap().contains("$TEST_API_URL/.helper"));
    assert!(w.services.with_places("mine").is_empty());
    std::fs::remove_file(&file).unwrap();
    assert_eq!(w.get(&one, "api/.helper").await.refusal(), (503, "try_again".into()));

    let (mut w, _scripts) = world_with_places(&["9100-9119"]).await;
    let one = w.call("builder-01.1.1.0").await;
    assert_eq!(w.get(&one, "api/.helper").await.refusal(), (404, "no_helper".into()));
    assert!(!w.services.told("mine").unwrap().contains(".helper"));
    assert_eq!(w.services.with_places("mine"), ["TEST_API_URL"]);
    assert!(w.services.with_places("theirs").is_empty());
}

#[tokio::test]
async fn a_configuration_without_services_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_with_worker(dir.path()).await;
    let config = toml::from_str::<Config>(&format!("[controller]\ndata_dir = '{}'\n", dir.path().display())).unwrap();
    let services = Services::open(&config, &Env::default(), hub.store().clone()).await.unwrap();
    assert!(services.is_none());
    assert!(!dir.path().join(SERVICES_KEY_FILE).exists(), "no key is made for nobody");
}
