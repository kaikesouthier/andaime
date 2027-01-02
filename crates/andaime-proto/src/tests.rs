use super::*;
use proptest::prelude::*;

const FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn a_token_round_trips_and_its_fingerprint_is_lowercased() {
    let t = EnrollToken { id: "tok_01".into(), secret: "s3cr3t-x".into(), ca_fingerprint: FP.into() };
    assert_eq!(EnrollToken::parse(&t.encode()).unwrap(), t);
    let upper = format!("  andaime1.tok_01.s3cr3t-x.{}\n", FP.to_uppercase());
    assert_eq!(EnrollToken::parse(&upper).unwrap(), t);
}

#[test]
fn bad_tokens_say_what_is_wrong() {
    let cases = [
        ("", TokenError::Prefix),
        ("andaime2.a.b.c", TokenError::Prefix),
        ("andaime1", TokenError::Parts),
        (&format!("andaime1.a.b.{FP}.x"), TokenError::Parts),
        (&format!("andaime1.a b.c.{FP}"), TokenError::Characters),
        (&format!("andaime1..c.{FP}"), TokenError::Characters),
        (&format!("andaime1.a.b.{}", FP.trim_start_matches('0')), TokenError::Fingerprint),
        (&format!("andaime1.a.b.{}g", FP.trim_start_matches('0')), TokenError::Fingerprint),
    ];
    for (s, want) in cases {
        assert_eq!(EnrollToken::parse(s).unwrap_err(), want, "{s}");
    }
}

#[test]
fn the_secret_stays_out_of_debug_and_error_output() {
    let t = EnrollToken { id: "i".into(), secret: "very-secret".into(), ca_fingerprint: FP.into() };
    assert!(!format!("{t:?}").contains("very-secret"));
    let err = EnrollToken::parse("andaime1.i.very-secret.nothex").unwrap_err();
    assert!(!err.to_string().contains("very-secret"));
}

#[test]
fn messages_are_tagged_by_type_and_round_trip() {
    let m = ControllerMsg::Exec {
        exec_id: "x_1".into(),
        tool: "shell".into(),
        input: serde_json::json!({"command": "true"}),
        cwd: None,
        timeout_secs: 30,
        sandbox: None,
        web_proxy: None,
        services: None,
    };
    let text = m.to_json().unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["type"], "exec");
    assert!(v.get("sandbox").is_none(), "no sandbox, no field: older workers read it as before");
    assert_eq!(ControllerMsg::from_json(&text).unwrap(), m);

    let w = WorkerMsg::ExecDone { exec_id: "x_1".into(), output: ToolOutput::ok("hi"), duration_ms: 3 };
    let text = w.to_json().unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["type"], "exec_done");
    assert_eq!(v["output"]["content"], "hi");
    assert_eq!(WorkerMsg::from_json(&text).unwrap(), w);
}

fn sandbox() -> Sandbox {
    Sandbox {
        name: "builder-03".into(),
        dir: "agents/builder-03".into(),
        image: "andaime-sandbox:0.1.0".into(),
        cpus: 1.5,
        memory_mb: 2048,
        pids: 512,
        network: Network::Disabled,
        egress: None,
    }
}

#[test]
fn an_exec_with_a_sandbox_round_trips() {
    let m = ControllerMsg::Exec {
        exec_id: "builder-03.4.1".into(),
        tool: "shell".into(),
        input: serde_json::json!({"command": "make"}),
        cwd: Some("agents/builder-03/T-001".into()),
        timeout_secs: 600,
        sandbox: Some(sandbox()),
        web_proxy: None,
        services: None,
    };
    let text = m.to_json().unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["sandbox"]["network"], "none");
    assert_eq!(v["sandbox"]["dir"], "agents/builder-03");
    assert_eq!(ControllerMsg::from_json(&text).unwrap(), m);

    let remove = ControllerMsg::RemoveSandbox { name: "builder-03".into() };
    let text = remove.to_json().unwrap();
    assert_eq!(text, r#"{"type":"remove_sandbox","name":"builder-03"}"#);
    assert_eq!(ControllerMsg::from_json(&text).unwrap(), remove);
}

#[test]
fn an_exec_from_an_older_controller_has_no_sandbox() {
    let old = r#"{"type":"exec","exec_id":"x_1","tool":"list","input":{},"cwd":null,"timeout_secs":5}"#;
    let ControllerMsg::Exec { sandbox, web_proxy, services, .. } = ControllerMsg::from_json(old).unwrap() else {
        panic!("an exec")
    };
    assert_eq!(sandbox, None);
    assert_eq!(web_proxy, None);
    assert_eq!(services, None);
}

#[test]
fn an_exec_carries_its_services_only_when_it_has_some() {
    /// What a worker from before this field reads.
    #[derive(Deserialize)]
    struct Before {
        exec_id: String,
    }
    let exec = |services| ControllerMsg::Exec {
        exec_id: "x_1".into(),
        tool: "shell".into(),
        input: serde_json::json!({"command": "make test"}),
        cwd: None,
        timeout_secs: 30,
        sandbox: None,
        web_proxy: None,
        services,
    };
    assert!(!exec(None).to_json().unwrap().contains("services"), "nothing new without services");
    let access = ServiceAccess {
        token: "x_1.code".into(),
        vars: vec![ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }],
    };
    let with = exec(Some(Box::new(access)));
    let text = with.to_json().unwrap();
    assert_eq!(ControllerMsg::from_json(&text).unwrap(), with);
    assert_eq!(serde_json::from_str::<Before>(&text).unwrap().exec_id, "x_1");
    assert!(!format!("{with:?}").contains("x_1.code"), "the token is not printed");
}

#[test]
fn an_unknown_network_profile_still_decodes_so_the_worker_can_refuse_the_exec() {
    let mut v = serde_json::to_value(ControllerMsg::Exec {
        exec_id: "x".into(),
        tool: "shell".into(),
        input: serde_json::json!({}),
        cwd: None,
        timeout_secs: 5,
        sandbox: Some(sandbox()),
        web_proxy: None,
        services: None,
    })
    .unwrap();
    v["sandbox"]["network"] = "tor".into();
    let ControllerMsg::Exec { sandbox: Some(s), .. } = ControllerMsg::from_json(&v.to_string()).unwrap() else {
        panic!("an exec with a sandbox")
    };
    assert_eq!(s.network, Network::Unknown("tor".into()));
    assert_eq!(s.validate().unwrap_err().field, "network");
}

#[test]
fn heartbeats_carry_egress_totals_that_older_peers_do_without() {
    let load = Load { running: 1, egress: EgressTotals { allowed: 7, blocked: 2 }, ..Load::default() };
    let text = WorkerMsg::Heartbeat { load }.to_json().unwrap();
    assert!(text.contains(r#""egress":{"allowed":7,"blocked":2}"#), "{text}");
    assert_eq!(WorkerMsg::from_json(&text).unwrap(), WorkerMsg::Heartbeat { load });
    // From an older worker: no totals.
    let old = r#"{"type":"heartbeat","load":{"running":1,"load_avg_1m":0.5,"memory_used_mb":9}}"#;
    let WorkerMsg::Heartbeat { load } = WorkerMsg::from_json(old).unwrap() else { panic!("a heartbeat") };
    assert_eq!(load.egress, EgressTotals::default());
    assert!(!load.short_of_disk(), "nothing is known of its disk");
}

#[test]
fn a_disk_is_nearly_full_when_little_is_left_as_such_and_for_its_size() {
    let short = |free_gb: u64, total_gb: u64| {
        let load = Load { disk_free_mb: free_gb * 1024, disk_total_mb: total_gb * 1024, ..Load::default() };
        load.short_of_disk()
    };
    assert!(short(5, 148) && short(9, 148) && short(0, 20));
    assert!(short(14, 148) && !short(15, 148), "a large disk has more calls that need room at once");
    assert!(!short(20, 2_000) && !short(100, 2_000), "enough, however large the disk");
    assert!(!short(8, 40), "a small disk with a fifth free");
}

#[test]
fn a_disk_that_takes_few_more_files_is_nearly_full_too() {
    let short = |free: u64, total: u64| {
        let space = Load { disk_free_mb: 31 * 1024, disk_total_mb: 148 * 1024, ..Load::default() };
        Load { disk_free_files: free, disk_total_files: total, ..space }.short_of_disk()
    };
    assert!(short(353_000, 9_822_000) && short(0, 1_300_000));
    assert!(!short(2_740_000, 9_822_000) && !short(2_000_000, 60_000_000), "enough, however many it takes in all");
    assert!(!short(0, 0), "a file system without such a limit");
}

/// What an old controller knows of a heartbeat: the fields it had then.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OldWorkerMsg {
    Heartbeat { load: OldLoad },
}

#[derive(Deserialize)]
#[allow(dead_code)] // only decoded
struct OldLoad {
    running: u32,
    load_avg_1m: f32,
    memory_used_mb: u64,
}

#[test]
fn an_older_controller_still_reads_a_heartbeat_with_egress_totals() {
    let load = Load { running: 3, egress: EgressTotals { allowed: 1, blocked: 1 }, ..Load::default() };
    let text = WorkerMsg::Heartbeat { load }.to_json().unwrap();
    let OldWorkerMsg::Heartbeat { load: old } = serde_json::from_str(&text).unwrap();
    assert_eq!(old.running, 3);
}

#[test]
fn capabilities_from_an_older_worker_have_sandboxes_not_ready() {
    let mut v = serde_json::to_value(Capabilities::default()).unwrap();
    v.as_object_mut().unwrap().remove("sandbox");
    let caps: Capabilities = serde_json::from_value(v).unwrap();
    assert!(!caps.sandbox.ready);
    let caps = Capabilities {
        sandbox: SandboxCaps { ready: true, image: "andaime-sandbox:0.1.0".into(), ..SandboxCaps::default() },
        ..Capabilities::default()
    };
    let text = serde_json::to_string(&caps).unwrap();
    assert_eq!(serde_json::from_str::<Capabilities>(&text).unwrap(), caps);
}

#[test]
fn renewal_messages_round_trip() {
    let renew = WorkerMsg::Renew { csr_pem: "-----BEGIN CERTIFICATE REQUEST-----".into() };
    let text = renew.to_json().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["type"], "renew");
    assert_eq!(WorkerMsg::from_json(&text).unwrap(), renew);
    for m in [
        ControllerMsg::Renewed { cert_pem: "-----BEGIN CERTIFICATE-----".into() },
        ControllerMsg::RenewRefused { reason: "one renewal an hour".into() },
        ControllerMsg::Rekey,
    ] {
        assert_eq!(ControllerMsg::from_json(&m.to_json().unwrap()).unwrap(), m);
    }
    assert_eq!(ControllerMsg::Rekey.to_json().unwrap(), r#"{"type":"rekey"}"#);
    assert_eq!(
        ControllerMsg::RenewRefused { reason: "r".into() }.to_json().unwrap(),
        r#"{"type":"renew_refused","reason":"r"}"#
    );
}

#[test]
fn capabilities_from_an_older_worker_do_not_renew() {
    let mut v = serde_json::to_value(Capabilities { cert_renewal: true, ..Capabilities::default() }).unwrap();
    assert_eq!(v["cert_renewal"], true);
    v.as_object_mut().unwrap().remove("cert_renewal");
    assert!(!serde_json::from_value::<Capabilities>(v).unwrap().cert_renewal);
}

#[test]
fn older_capabilities_without_boot_id_deserialize() {
    let mut v = serde_json::to_value(Capabilities::default()).unwrap();
    for field in ["boot_id", "shell_env_digest", "checkout_commit", "verify_checkout", "gate_cleanup", "services"] {
        v.as_object_mut().unwrap().remove(field);
    }
    let caps: Capabilities = serde_json::from_value(v).unwrap();
    assert_eq!(
        (caps.boot_id.as_str(), caps.shell_env_digest.as_str()),
        ("", ""),
        "older workers know no boot or shell environment"
    );
    assert!(!caps.checkout_commit && !caps.verify_checkout && !caps.gate_cleanup);
}

#[test]
fn capabilities_with_boot_identity_round_trip() {
    let caps = Capabilities {
        boot_id: "0123456789abcdef0123456789abcdef".into(),
        shell_env_digest: "0123456789abcdef".into(),
        checkout_commit: true,
        verify_checkout: true,
        gate_cleanup: true,
        ..Capabilities::default()
    };
    let text = serde_json::to_string(&caps).unwrap();
    assert_eq!(serde_json::from_str::<Capabilities>(&text).unwrap(), caps);
}

#[test]
fn workers_and_controllers_from_before_updates_are_still_understood() {
    // An older worker says nothing of its build, so it is never sent an update.
    let build = BuildInfo { version: "0.1.0".into(), build: 1_766_390_000, updates: true, ..BuildInfo::default() };
    let mut v = serde_json::to_value(Capabilities { build, ..Capabilities::default() }).unwrap();
    assert_eq!((&v["build"]["build"], &v["build"]["updates"]), (&1_766_390_000.into(), &true.into()));
    v.as_object_mut().unwrap().remove("build");
    assert_eq!(serde_json::from_value::<Capabilities>(v).unwrap().build, BuildInfo::default());
    // Later versions may say more about their build, or less.
    let caps = r#"{"build": 7, "channel": "new"}"#;
    assert_eq!(serde_json::from_str::<BuildInfo>(caps).unwrap(), BuildInfo { build: 7, ..BuildInfo::default() });
}

#[test]
fn update_messages_round_trip() {
    // The manifest travels as the text that was signed: every byte of it counts.
    let manifest = "{ \"format\": 1,\r\n \"product\":\"andaime\" }\n".to_owned();
    let offer = ControllerMsg::Update { request: "wop_1".into(), manifest, signature: "ab".into() };
    assert_eq!(ControllerMsg::from_json(&offer.to_json().unwrap()).unwrap(), offer);
    let cancel = ControllerMsg::CancelUpdate { request: "wop_1".into() };
    assert_eq!(cancel.to_json().unwrap(), r#"{"type":"cancel_update","request":"wop_1"}"#);
    assert_eq!(ControllerMsg::from_json(&cancel.to_json().unwrap()).unwrap(), cancel);

    let ended = |outcome| UpdateStatus::Ended { outcome, reason: "it crashed".into() };
    for status in [
        UpdateStatus::Downloading { received: 1, total: 2 },
        UpdateStatus::Staged,
        UpdateStatus::Refused { reason: "no space".into() },
        UpdateStatus::Cancelled,
        ended(UpdateOutcome::Installed),
        ended(UpdateOutcome::RolledBack),
    ] {
        let msg = WorkerMsg::Update { request: "wop_1".into(), status };
        assert_eq!(WorkerMsg::from_json(&msg.to_json().unwrap()).unwrap(), msg);
    }
    let msg = WorkerMsg::Update { request: "r".into(), status: ended(UpdateOutcome::RolledBack) };
    assert_eq!(
        msg.to_json().unwrap(),
        r#"{"type":"update","request":"r","status":{"state":"ended","outcome":"rolled_back","reason":"it crashed"}}"#
    );
}

#[test]
fn capabilities_name_isolation_in_snake_case() {
    let caps = Capabilities { isolation: Isolation::Vm, ..Capabilities::default() };
    let v = serde_json::to_value(&caps).unwrap();
    assert_eq!(v["isolation"], "vm");
    assert_eq!(Isolation::Container.to_string(), "container");
}

#[test]
fn tool_manifests_and_runtimes_round_trip_and_default_missing_fields() {
    let manifest = ToolManifest {
        name: "apply_patch".into(),
        description: "Apply a patch.".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"changes": {"type": "array"}},
            "additionalProperties": false
        }),
        read_only: false,
        mutates_files: true,
        requires: vec!["fs".into()],
        custom: true,
    };
    let text = serde_json::to_string(&manifest).unwrap();
    assert_eq!(serde_json::from_str::<ToolManifest>(&text).unwrap(), manifest);
    let minimal: ToolManifest = serde_json::from_str(r#"{"name":"read","description":"Read."}"#).unwrap();
    assert_eq!(minimal.parameters, Value::Null);
    assert!(!minimal.read_only && !minimal.mutates_files && !minimal.custom);
    assert!(minimal.requires.is_empty());

    let runtime = RuntimeInfo { name: "python3".into(), path: "/usr/bin/python3".into(), version: "3.11".into() };
    let text = serde_json::to_string(&runtime).unwrap();
    assert_eq!(serde_json::from_str::<RuntimeInfo>(&text).unwrap(), runtime);
    let bare: RuntimeInfo = serde_json::from_str(r#"{"name":"make"}"#).unwrap();
    assert_eq!((bare.path.as_str(), bare.version.as_str()), ("", ""));
    // Empty optional fields are left out, so older peers see the same JSON as before.
    let bare = serde_json::to_string(&RuntimeInfo { name: "make".into(), ..RuntimeInfo::default() }).unwrap();
    assert_eq!(bare, r#"{"name":"make"}"#);
}

#[test]
fn overlong_token_parts_are_refused() {
    let long = "a".repeat(TOKEN_WORD_MAX + 1);
    assert_eq!(EnrollToken::parse(&format!("andaime1.{long}.s.{FP}")), Err(TokenError::Length));
    assert_eq!(EnrollToken::parse(&format!("andaime1.i.{long}.{FP}")), Err(TokenError::Length));
    let edge = "a".repeat(TOKEN_WORD_MAX);
    assert!(EnrollToken::parse(&format!("andaime1.{edge}.{edge}.{FP}")).is_ok());
}

#[test]
fn unknown_messages_are_refused() {
    assert!(WorkerMsg::from_json(r#"{"type":"format_disk"}"#).is_err());
    assert!(ControllerMsg::from_json("not json").is_err());
}

proptest! {
    #[test]
    fn any_well_formed_token_round_trips(
        id in "[A-Za-z0-9_-]{1,40}",
        secret in "[A-Za-z0-9_-]{1,64}",
        fp in "[0-9a-f]{64}",
    ) {
        let t = EnrollToken { id, secret, ca_fingerprint: fp };
        prop_assert_eq!(EnrollToken::parse(&t.encode()).unwrap(), t);
    }

    #[test]
    fn parsing_never_panics(s in "\\PC{0,200}") {
        let _ = EnrollToken::parse(&s);
    }
}
