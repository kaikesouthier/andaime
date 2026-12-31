//! Providers that cannot be built, are tied to a project or refuse the key.

use super::*;
use crate::run::models::KeyState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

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
struct Refused {
    status: u16,
    asked: AtomicUsize,
}

impl Refused {
    fn new(status: u16) -> Arc<Self> {
        Arc::new(Self { status, asked: AtomicUsize::new(0) })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for Refused {
    fn id(&self) -> &str {
        "acct"
    }

    async fn stream(&self, _: ChatRequest, _: CancellationToken) -> Result<EventStream, ProviderError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Err(ProviderError::Status { status: self.status, message: "no such key".into(), retry_after: None })
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_key_is_skipped_by_every_project_and_is_not_reset_by_a_run_start() {
    for status in [401, 403] {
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
        let (budget, _booked) = Budget::listened(&config, &Env::default(), ManualClock::new(NOON) as Arc<dyn Clock>);
        let refused = Refused::new(status);
        let good = Account::new(Some(Duration::from_secs(1)));
        let key = |id: &str, client: Arc<dyn Provider>| (("acct".to_owned(), id.to_owned()), client);
        let clients = BTreeMap::from([
            key("k1", Arc::clone(&refused) as Arc<dyn Provider>),
            key("k2", Arc::clone(&good) as Arc<dyn Provider>),
        ]);
        let hub = ModelHub::with_pool_clients(&config, &clients, &[], budget).unwrap();
        let states = || hub.key_statuses().into_iter().map(|k| k.state).collect::<Vec<_>>();
        let a = join(&hub, &config, "a", 1.0);
        turn(&a, ModelRole::Worker, Priority::Normal).await.unwrap();
        assert_eq!(refused.asked(), 1);
        let keys = hub.key_statuses();
        let k1 = keys.iter().find(|k| k.id == "k1").unwrap();
        assert_eq!((k1.state, k1.quarantined, k1.attempts, k1.retry_in_ms), (KeyState::Refused, true, 0, None));
        assert!(
            k1.reason.as_deref().is_some_and(|r| r.contains(&format!("HTTP {status}")) && r.contains("no such key")),
            "{k1:?}"
        );
        assert_eq!(states(), [KeyState::Refused, KeyState::Ready]);
        // A new run does not try the refused key again; nor does a balance check change a refusal.
        let b = join(&hub, &config, "b", 1.0);
        turn(&b, ModelRole::Worker, Priority::Normal).await.unwrap();
        assert_eq!(refused.asked(), 1, "a run start does not retry a refused key");
        assert_eq!(hub.retry_unpaid_for_account("acct"), 0);
        assert_eq!(states(), [KeyState::Refused, KeyState::Ready]);
        assert_eq!(good.starts("a") + good.starts("b"), 2);
    }
}
