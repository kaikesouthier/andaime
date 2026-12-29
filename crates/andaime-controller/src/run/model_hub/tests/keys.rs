//! Providers that cannot be built, are tied to a project or refuse the key.

use super::*;
use std::collections::HashMap;

#[test]
fn a_provider_that_cannot_be_built_stops_only_the_projects_that_name_it() {
    let providers = r#"
        [providers.good]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.bad]
        base_url = "http://127.0.0.1:9/v1"
        api_key_env = "MODEL_HUB_BAD_KEY"
        model = "m"
        "#;
    // No header can carry it.
    let env = Env::new(HashMap::from([("MODEL_HUB_BAD_KEY".to_owned(), "two\nlines".to_owned())]));
    let hub = ModelHub::in_memory(&Config::parse(providers).unwrap(), &env).unwrap();
    let roles = |text: &str| Config::parse(&format!("{providers}\n{text}")).unwrap().roles;
    let good = roles("[roles]\nworker = { provider = \"good\", model = \"m\" }");
    let run = hub.join(&good, Share::new("fine", 1.0), &Tie::default()).unwrap();
    assert!(run.routes(ModelRole::Worker).is_ok());
    for text in [
        "[roles]\nworker = { provider = \"bad\", model = \"m\" }",
        "[roles.master]\nprovider = \"good\"\nmodel = \"m\"\nrescue = { provider = \"bad\", model = \"m\" }",
        "[roles.audit]\nprovider = \"good\"\nmodel = \"m\"\npool = [{ provider = \"bad\", model = \"m\" }]",
    ] {
        let e = hub.join(&roles(text), Share::new("broken", 1.0), &Tie::default()).unwrap_err();
        assert!(matches!(&e, ModelsError::Provider { provider, .. } if provider == "bad"), "{e}");
    }
    assert!(hub.join(&good, Share::new("later", 1.0), &Tie::default()).is_ok());
    // A role that names a provider the controller does not have is that project's alone as well.
    let mut unknown = good.clone();
    unknown.worker.as_mut().unwrap().provider = "none".into();
    let odd = hub.join(&unknown, Share::new("odd", 1.0), &Tie::default()).unwrap();
    assert!(matches!(odd.routes(ModelRole::Worker), Err(Unavailable::NotConfigured(_))));
    assert!(run.routes(ModelRole::Worker).is_ok());
}

/// Whatever a role says by mistake, nothing leaves for a server the project is not tied to.
#[tokio::test(start_paused = true)]
async fn a_tied_projects_texts_go_nowhere_else() {
    let config = config(4, 2.0, 2);
    let client = Account::new(Some(Duration::from_secs(1)));
    let hub = hub_of(&config, &client);
    let tied = |names: &[&str]| {
        let tie = Tie::to(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        hub.join(&config.roles, Share::new("tied", 1.0), &tie).unwrap()
    };
    let e = turn(&tied(&["another"]), ModelRole::Worker, Priority::Normal).await.unwrap_err();
    assert!(e.to_string().contains("another only, not to m at acct"), "{e}");
    assert_eq!(client.starts("tied"), 0, "the server saw nothing of it");
    assert_unused(&hub);
    for name in ["acct", "m"] {
        turn(&tied(&[name]), ModelRole::Worker, Priority::Normal).await.unwrap();
    }
    assert_eq!(client.starts("tied"), 2);
}

/// A client whose key the provider refuses.
struct Refused;

#[async_trait]
impl Provider for Refused {
    fn id(&self) -> &str {
        "acct"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        Err(ProviderError::Status { status: 401, message: "no such key".into(), retry_after: None })
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_key_is_skipped_by_every_project_until_a_run_starts() {
    let config = Config::parse(
        r#"
        [providers.acct]
        base_url = "http://127.0.0.1:9/v1"
        model = "m"
        [providers.acct.limits]
        max_rps = 1000
        [[providers.acct.keys]]
        id = "k1"
        api_key_env = "K1"
        [[providers.acct.keys]]
        id = "k2"
        api_key_env = "K2"
        [roles]
        worker = { provider = "acct", model = "m" }
        "#,
    )
    .unwrap();
    let budget = Arc::new(Budget::new(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>));
    let good = Account::new(Some(Duration::from_secs(1)));
    let key = |id: &str, client: Arc<dyn Provider>| (("acct".to_owned(), id.to_owned()), client);
    let clients = BTreeMap::from([key("k1", Arc::new(Refused)), key("k2", good)]);
    let hub = ModelHub::with_pool_clients(&config, &clients, &[], budget).unwrap();
    let refused = || hub.key_statuses().iter().map(|k| k.quarantined).collect::<Vec<_>>();
    let a = join(&hub, &config, "a", 1.0);
    turn(&a, ModelRole::Worker, Priority::Normal).await.unwrap();
    assert_eq!(refused(), [true, false], "seen once, and so for every project");
    let _b = join(&hub, &config, "b", 1.0);
    assert_eq!(refused(), [false, false], "a run that starts tries it again");
}
