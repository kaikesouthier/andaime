//! What an agent reaches, and that no profile opens more than it says.

use super::*;
use crate::config::testkit::{SANDBOXED, err};
use std::path::Path;

#[test]
fn sandboxes_are_off_by_default_and_two_profiles_are_built_in() {
    let c = Config::parse("[[clusters]]\nid = \"build\"\n").unwrap();
    assert!(!c.sandbox.enabled);
    assert_eq!(c.sandbox.image, DEFAULT_IMAGE);
    assert_eq!(c.sandbox_plan().unwrap(), None);
    let profiles = c.profiles().unwrap();
    assert_eq!(profiles.keys().map(String::as_str).collect::<Vec<_>>(), ["direct", "offline"]);
    assert_eq!((&profiles["direct"], &profiles["offline"]), (&NetProfile::Direct, &NetProfile::Offline));
    assert_eq!(c.clusters[0].network_profile, "direct", "a cluster names no profile: what agents had before");
}

#[test]
fn a_project_that_reads_under_a_limit_has_no_way_around_it() {
    let text = r#"
            [project]
            name = "tables"
            goal = "g"
            sites = ["docs.example.org"]
            [project.gate]
            network_profile = "own-sites"
            [sandbox]
            enabled = true
            [reading.web]
            projects = ["tables", "later"]
            [[clusters]]
            id = "build"
            network_profile = "own-sites"
        "#;
    let plan = Config::parse(text).unwrap().sandbox_plan().unwrap().unwrap();
    assert_eq!(plan.profiles[OWN_SITES], NetProfile::Read { hosts: vec!["docs.example.org".into()] });
    assert!(!plan.profiles[OWN_SITES].searches());
    let (network, sites) = plan.network(OWN_SITES).unwrap();
    assert_eq!((network, sites.unwrap().allow), (Network::Proxy, vec![reading::NOWHERE.to_owned()]));

    let open = text.replace("id = \"build\"\n            network_profile = \"own-sites\"", "id = \"build\"");
    let problem = Config::parse(&open).unwrap_err().to_string();
    assert!(problem.contains("project.sites") && problem.contains("`direct` would lead around"), "{problem}");
    let checks = text.replace("[project.gate]\n            network_profile = \"own-sites\"", "");
    assert!(Config::parse(&checks).unwrap_err().to_string().contains("would lead around"));
    let bare = text.replace("enabled = true", "enabled = false");
    assert!(Config::parse(&bare).unwrap_err().to_string().contains("[reading.web] needs it"));
    assert!(Config::parse(&open.replace("\"tables\", ", "")).is_ok(), "it is not under the limit");
    let taken = format!("{text}\n[services.pages]\nurl = 'http://127.0.0.1:1'\nprojects = ['tables']\nenv = 'X_URL'\n");
    let problem = Config::parse(&taken).unwrap_err().to_string();
    assert!(problem.contains("services.pages"), "{problem}");
}

#[test]
fn sandboxes_and_network_profiles_reach_the_run() {
    let c = Config::parse(SANDBOXED).unwrap();
    let plan = c.sandbox_plan().unwrap().unwrap();
    assert_eq!((plan.image.as_str(), plan.cpus, plan.memory_mb, plan.pids), (DEFAULT_IMAGE, 1.5, 2048, 256));
    let hosts = vec!["pypi.org".to_owned(), "*.pythonhosted.org:443".to_owned(), "192.0.2.7:8080".to_owned()];
    assert_eq!(plan.profiles["builders"], NetProfile::Allowlist { hosts: hosts.clone(), web_search: false });
    assert_eq!(plan.profiles["research"], NetProfile::Direct);

    let of_one = SANDBOXED.replace("[sandbox]", "[project.gate]\nnetwork_profile = \"builders\"\n[sandbox]");
    let held = Config::parse(&of_one).unwrap().run_settings(Path::new(".")).unwrap();
    assert_eq!((plan.gate.profile.as_str(), held.sandbox.unwrap().gate.profile.as_str()), ("direct", "builders"));
    let unknown = Config::parse(&of_one.replace("= \"builders\"\n[sandbox]", "= \"none\"\n[sandbox]"));
    assert!(unknown.unwrap_err().to_string().contains("project.gate.network_profile"));

    let r = c.run_settings(Path::new(".")).unwrap();
    let builder = r.agent_sandbox("builder-02", "build").unwrap().unwrap();
    assert_eq!((builder.name.as_str(), builder.dir.as_str()), ("builder-02", "agents/builder-02"));
    assert_eq!((builder.cpus, builder.memory_mb, builder.pids), (1.5, 2048, 256));
    assert_eq!(builder.network, Network::Proxy);
    assert_eq!(builder.egress, Some(EgressProfile { name: "builders".into(), allow: hosts }));
    let auditor = r.agent_sandbox("auditor-01", "audit").unwrap().unwrap();
    assert_eq!((auditor.network, auditor.egress), (Network::Disabled, None));
    assert_eq!(
        r.agent_sandbox("builder-09", "gone"),
        Err(crate::sandbox::NoSandbox::NoCluster("gone".into())),
        "an agent of no configured cluster gets no sandbox, so it runs nothing"
    );

    let off = Config::parse(&SANDBOXED.replacen("enabled = true", "enabled = false", 1)).unwrap();
    assert_eq!(off.run_settings(Path::new(".")).unwrap().agent_sandbox("builder-01", "build"), Ok(None));
}

#[test]
fn sandbox_and_profile_mistakes_name_their_key() {
    let hosts = "hosts = [\"pypi.org\", \" *.pythonhosted.org:443 \", \"192.0.2.7:8080\"]";
    let cases = [
        ("cpus = 1.5", "cpus = 0", "sandbox.cpus"),
        ("memory_mb = 2048", "memory_mb = 16", "sandbox.memory_mb"),
        ("pids = 256", "pids = 1", "sandbox.pids"),
        ("enabled = true", "enabled = true\nimage = \"-x\"", "sandbox.image"),
        ("network_profile = \"builders\"", "network_profile = \"open\"", "clusters[0].network_profile"),
        (hosts, "hosts = []", "network.profiles.builders.hosts"),
        (hosts, "hosts = [\"pypi.org\", \"bad host\"]", "network.profiles.builders.hosts"),
        (hosts, "hosts = [\"*\"]", "network.profiles.builders.hosts"),
        (hosts, "hosts = [\"[::1\"]", "network.profiles.builders.hosts"),
        (hosts, "", "network.profiles.builders.hosts"),
        ("kind = \"direct\"", "kind = \"direct\"\nhosts = [\"x.org\"]", "network.profiles.research.hosts"),
        ("[network.profiles.research]", "[network.profiles.offline]", "network.profiles.offline"),
        ("[network.profiles.research]", "[network.profiles.\"-x\"]", "network.profiles.-x"),
    ];
    for (from, to, key) in cases {
        assert!(SANDBOXED.contains(from), "{from}");
        let e = err(&SANDBOXED.replacen(from, to, 1));
        assert!(e.starts_with(key), "{to:?} gave {e:?}, expected it to name {key}");
    }
    let unknown = err(&SANDBOXED.replacen("enabled = true", "enabled = true\nswap_mb = 1", 1));
    assert!(unknown.contains("swap_mb"), "unknown keys are refused: {unknown}");
    let kind = err(&SANDBOXED.replacen("kind = \"direct\"", "kind = \"vpn\"", 1));
    assert!(kind.contains("vpn"), "{kind}");
    // A profile no one defined is a mistake with sandboxes off too: the name would mean nothing.
    let off = SANDBOXED.replacen("enabled = true", "enabled = false", 1);
    let e = err(&off.replacen("network_profile = \"offline\"", "network_profile = \"open\"", 1));
    assert!(e.starts_with("clusters[1].network_profile") && e.contains("direct, offline"), "{e}");
}
