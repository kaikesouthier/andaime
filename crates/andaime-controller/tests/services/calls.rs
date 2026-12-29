//! Commands that use the services, and calls that get none.

use crate::stand_in::LONG;
use crate::worker::{Worker, raw};
use crate::world::{CENSUS_KEY, PATIENCE, PVE_SECRET, World, holds};
use andaime_controller::sandbox::{DEFAULT_IMAGE, GateSandbox, NetProfile, SandboxPlan};
use andaime_proto::{ControllerMsg, Network};
use andaime_store::NewExec;
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_api_answers_its_one_question_and_no_key_comes_near_the_command() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, false).await;
    w.command("fieldwork", &who.worker_id, "builder-01.1.1.0", "sh test.sh").await;
    let (vars, code) = worker.variables("builder-01.1.1.0").await;
    assert_eq!(vars.keys().collect::<Vec<_>>(), ["CENSUS_URL"], "the other service is another project's");
    let url = &vars["CENSUS_URL"];

    let count = raw(url, "GET", "/api/v1/count?country=BR&name=a%20b", "X-API-Key: my-own\r\n", b"").await;
    assert_eq!((count.status, &count.json()["count"]), (200, &json!(42)), "{count:?}");
    // The service got the key alone in its header, and repeated it: the command sees stars.
    let (line, headers, _) = w.census.last();
    assert_eq!(line, "GET /api/v1/count?country=BR&name=a%20b");
    assert_eq!(headers.get_all("x-api-key").iter().collect::<Vec<_>>(), [CENSUS_KEY]);
    assert_eq!(count.json()["sent"]["x-api-key"], "*".repeat(CENSUS_KEY.len()));
    assert!(count.head.contains("link: ") && !count.head.contains("x-account"), "{}", count.head);

    for (method, rest, code) in [
        ("GET", "/api/v1/search?q=a", "not_allowed"),
        ("GET", "/api/v1/count/../search", "bad_path"),
        ("GET", "/api/v1/./count", "bad_path"),
        ("GET", "/api/v1/count/%2e%2e/search", "bad_path"),
        ("GET", "/api/v1/count%2F..%2Fsearch", "bad_path"),
        ("GET", "/api/v1%2Fcount", "not_allowed"),
        ("GET", "//api/v1/count", "bad_path"),
        ("GET", "/api//v1/count", "bad_path"),
        ("GET", "/api/v1/count/", "not_allowed"),
        ("GET", "/API/v1/count", "not_allowed"),
        ("GET", "/api/v1/COUNT", "not_allowed"),
        ("GET", "", "not_allowed"),
        ("POST", "/api/v1/count", "not_allowed"),
        ("HEAD", "/api/v1/count", ""),
        ("OPTIONS", "/api/v1/count", "not_allowed"),
        ("TRACE", "/api/v1/count", "not_allowed"),
        ("get", "/api/v1/count", "not_allowed"),
        ("GET", "/.place", "no_places"),
    ] {
        let got = raw(url, method, rest, "", b"").await;
        if method == "HEAD" {
            assert_eq!((got.status, got.body.len()), (403, 0), "an answer to HEAD has no body");
            continue;
        }
        assert_eq!(got.refusal().1, code, "{method} {rest}");
        if code == "not_allowed" {
            assert_eq!(got.json()["allowed"], json!(["GET /api/v1/count"]), "it says what is");
        }
    }
    // Out of the service's address altogether: that is no address of a call.
    let base = url.strip_suffix("/census").unwrap();
    assert_eq!(raw(base, "GET", "/proxmox/api2/json/version", "", b"").await.refusal().1, "no_such_service");
    assert_eq!(raw(base, "GET", "/../git/fieldwork.git", "", b"").await.status, 404);
    assert_eq!(w.census.lines().len(), 1, "nothing else reached the service: {:?}", w.census.lines());

    // Three a day, of which one is gone.
    for _ in 0..2 {
        assert_eq!(raw(url, "GET", "/api/v1/count?q=a", "", b"").await.status, 200);
    }
    let spent = raw(url, "GET", "/api/v1/count?q=a", "", b"").await;
    assert_eq!(spent.refusal(), (429, "too_many_today".into()));
    let said = spent.json()["error"].as_str().unwrap().to_owned();
    assert!(said.contains("3 requests a day") && spent.head.contains("retry-after: "), "{said}");

    worker.done("builder-01.1.1.0");
    w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    assert_eq!(raw(url, "GET", "/api/v1/count?q=a", "", b"").await.refusal(), (403, "call_ended".into()));
    assert_eq!(w.census.lines().len(), 3);
    worker.relay.close().await;
    w.nothing_leaked(&[&code]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxmox_with_its_own_certificate_takes_long_uploads_and_gives_out_places() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, false).await;
    w.command("bookshop", &who.worker_id, "builder-01.1.1.0", "make test").await;
    let (vars, code) = worker.variables("builder-01.1.1.0").await;
    w.command("second", &who.worker_id, "tester-01.1.1.0", "make test").await;
    let (other, other_code) = worker.variables("tester-01.1.1.0").await;
    let (url, other) = (&vars["PROXMOX_URL"], &other["PROXMOX_URL"]);

    let version = raw(url, "GET", "/api2/json/version", "Authorization: Bearer mine\r\n", b"").await;
    assert_eq!(version.status, 200, "{version:?}");
    let (_, headers, _) = w.proxmox.last();
    assert_eq!(headers["authorization"], format!("PVEAPIToken=tester@pve!andaime={PVE_SECRET}"));
    // A task's id and a volume's name go through as Proxmox writes them.
    let task = "/api2/json/nodes/pve/tasks/UPID:pve:000A:00B1:6789:qmcreate:9100:tester@pve!andaime:/status";
    let volume = "/api2/json/nodes/pve/storage/local/content/local:iso%2Fa.iso";
    for path in [task, volume] {
        assert_eq!(raw(url, "GET", path, "", b"").await.status, 200);
        assert_eq!(w.proxmox.last().0, format!("GET {path}"));
    }
    assert_eq!(raw(url, "DELETE", "/api2/json/nodes/pve/qemu/9100?purge=1", "", b"").await.status, 200);
    let keys = raw(url, "POST", "/api2/json/access/users/tester@pve/token/more", "Content-Length: 0\r\n", b"").await;
    assert_eq!(keys.refusal(), (403, "not_allowed".into()));

    // Larger than what is held in memory, so it can only have gone through piece by piece.
    let image = vec![b'i'; 40 << 20];
    let upload = "/api2/json/nodes/pve/storage/local/upload";
    let length = format!("Content-Length: {}\r\n", image.len());
    let up = raw(url, "POST", upload, &length, &image).await;
    assert_eq!(up.status, 200, "{}", up.head);
    let (_, headers, got) = w.proxmox.last();
    assert_eq!(got, image.len());
    // Proxmox takes no chunked body: it is told the length its sender gave.
    assert_eq!(headers["content-length"], image.len().to_string());
    assert!(headers.get("transfer-encoding").is_none());
    let long = raw(url, "GET", "/api2/json/long", "", b"").await;
    assert_eq!((long.status, long.body.len()), (200, LONG));

    // One place, two projects.
    let mine = raw(url, "GET", "/.place", "", b"").await;
    let place = mine.json();
    assert_eq!((&place["place"], &place["ids"]), (&json!(1), &json!("9100-9119")));
    assert!(place["until"].as_str().unwrap().contains("this command ends"), "{place}");
    let theirs = async { raw(other, "GET", "/.place", "", b"").await };
    let ends = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        worker.done("builder-01.1.1.0");
    };
    let (theirs, ()) = tokio::time::timeout(PATIENCE, async { tokio::join!(theirs, ends) }).await.unwrap();
    assert_eq!(theirs.json(), mine.json(), "it waited until the first call ended");
    assert_eq!(raw(url, "GET", "/api2/json/version", "", b"").await.refusal(), (403, "call_ended".into()));

    // The worker is revoked: its certificate opens nothing any more, whatever the token.
    assert!(w.ctl.hub.revoke(&who.worker_id).await.unwrap());
    assert_ne!(raw(other, "GET", "/api2/json/version", "", b"").await.status, 200);
    worker.relay.close().await;
    w.nothing_leaked(&[&code, &other_code]).await;
}

/// What an agent tries in a sealed checkout gets no address of a service, no place and no token, also where
/// the gate's own calls in a checkout like it get them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sealed_call_gets_no_services() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, false).await;
    let plan = SandboxPlan {
        image: DEFAULT_IMAGE.into(),
        cpus: 2.0,
        memory_mb: 4096,
        pids: 512,
        profiles: NetProfile::built_in(),
        gate: GateSandbox::default(),
    };
    let dir = "preflight/bookshop/red-team/0123456789ab-01abc";
    let run = w.ctl.store.current_run("bookshop").await.unwrap().id;
    for (id, sandbox) in [("open", plan.gate_sandbox(dir)), ("sealed", plan.sealed_sandbox(dir))] {
        let new = NewExec {
            id: Some(id.to_owned()),
            worker_id: who.worker_id.clone(),
            tool: "shell".into(),
            input: json!({"command": "python3 try.py"}),
            cwd: Some(dir.to_owned()),
            timeout_secs: 60,
            requested_by: "gate".into(),
        };
        w.ctl.hub.exec_of(Some(run), new, sandbox.unwrap()).await.unwrap();
        let (text, services) = worker.call(id).await;
        let ControllerMsg::Exec { sandbox, web_proxy, .. } = ControllerMsg::from_json(&text).unwrap() else {
            panic!("{text}");
        };
        let network = sandbox.unwrap().network;
        if id == "open" {
            assert!(services.is_some() && network == Network::Default, "this test would see them");
        } else {
            assert_eq!((services, web_proxy, network), (None, None, Network::Sealed));
            assert!(!text.contains("PROXMOX_URL") && !text.contains("token"), "{text}");
        }
        worker.done(id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_from_before_this_runs_its_calls_as_ever() {
    let w = World::start().await;
    let who = w.enroll("scripted").await;
    let mut worker = Worker::open(&w, &who, true).await;
    w.command("fieldwork", &who.worker_id, "builder-01.1.1.0", "make test").await;
    let (text, access) = worker.call("builder-01.1.1.0").await;
    assert!(access.is_none());
    let message: Value = serde_json::from_str(&text).unwrap();
    assert!(message.get("services").is_none(), "it is sent nothing it does not know: {message}");
    assert_eq!(message["input"]["command"], "make test");
    worker.done("builder-01.1.1.0");
    let row = w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    assert_eq!(row.output.unwrap().content, "done");
    worker.relay.close().await;
    w.stop.cancel();
}

/// The whole of it: a worker runs a command with its own `shell`, and the command asks with curl
/// and prints all it can see.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_workers_command_uses_the_service_and_sees_no_key() {
    if !cfg!(unix) {
        eprintln!("skipped: a worker runs commands only on Unix");
        return;
    }
    let w = World::start().await;
    let worker = tokio::spawn(andaime_worker::run(w.worker("box").await, w.stop.clone()));
    let live = async {
        while w.ctl.hub.live_workers().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(PATIENCE, live).await.expect("the worker comes online");
    let id = w.ctl.hub.live_workers()[0].id.clone();
    // The last line gives the address away in a form that is not masked: that is how this test knows it.
    let command = "env; echo \"url=$CENSUS_URL\"; curl -sS \"$CENSUS_URL/api/v1/count?q=a\"; echo; \
                   curl -sS \"$CENSUS_URL/api/v1/search\"; echo; echo \"$CENSUS_URL\" | rev";
    w.command("fieldwork", &id, "builder-01.1.1.0", command).await;
    let row = w.ctl.hub.wait_exec("builder-01.1.1.0", PATIENCE).await.unwrap().unwrap();
    let said = row.output.unwrap().content;
    assert!(said.contains("\"count\":42") && said.contains("not_allowed"), "{said}");
    assert!(said.contains("url=http://127.0.0.1:"), "{said}");
    assert_eq!(w.census.lines(), ["GET /api/v1/count?q=a"]);
    // The address is good for this one call; what it prints of it has stars for the code.
    assert!(said.contains("builder-01.1.1.0.***") && !holds(said.as_bytes(), CENSUS_KEY), "{said}");
    let address: String = said.lines().find(|l| l.starts_with("susnec/")).unwrap().chars().rev().collect();
    let code = address.rsplit_once('.').unwrap().1.strip_suffix("/census").unwrap();
    assert!(code.len() > 40 && !holds(said.as_bytes(), code), "{said}");
    w.stop.cancel();
    tokio::time::timeout(PATIENCE, worker).await.expect("the worker stops").unwrap().unwrap();
    w.nothing_leaked(&[code]).await;
}
