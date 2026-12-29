use super::*;
use crate::config::Config;

const PROXMOX: &str = r#"
[services.proxmox]
url = "https://203.0.113.7:8006"
projects = ["bookshop"]
env = "TEST_PROXMOX_URL"
about = "A real Proxmox for tests."
header_file = "/etc/andaime/services/proxmox.header"
cert_sha256 = "AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12:AB:12"
allow = ["GET /api2/json/**", "POST /api2/json/nodes/*/qemu"]
per_minute = 60
[[services.proxmox.places]]
addresses = "203.0.113.20,203.0.113.21"
ids = "9100-9119"
[[services.proxmox.places]]
addresses = "203.0.113.22,203.0.113.23"
ids = "9120-9139"
[services.proxmox.release]
command = "/etc/andaime/services/proxmox-release.sh"
"#;

const DATA: &str = r#"
[services.data]
url = "https://api.example.com/v2/"
projects = ["fieldwork"]
env = "DATA_API_URL"
header = "X-Api-Key"
key_env = "DATA_API_KEY"
allow = ["GET /count"]
at_once = 2
per_day = 2000
"#;

fn parse(text: &str) -> Result<Config, String> {
    toml::from_str::<Config>(text).map_err(|e| e.to_string())?.validated().map_err(|e| e.to_string())
}

/// What is said about the configuration `text` once `from` is replaced by `to`.
fn refused(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "{from}");
    parse(&text.replacen(from, to, 1)).unwrap_err()
}

#[test]
fn both_kinds_of_service_are_read() {
    let config = parse(&format!("{PROXMOX}{DATA}")).unwrap();
    let services = checked(&config.services).unwrap();
    let proxmox = &services["proxmox"];
    assert_eq!(proxmox.cert_sha256.as_deref(), Some("ab12".repeat(16).as_str()));
    assert_eq!(proxmox.key, KeySource::File("/etc/andaime/services/proxmox.header".into()));
    assert_eq!((proxmox.per_minute, proxmox.max_body), (Some(60), 1024 * 1024));
    assert_eq!(proxmox.release.as_ref().unwrap().timeout, Duration::from_secs(120));
    assert_eq!(proxmox.places.len(), 2);
    let data = &services["data"];
    let KeySource::Env { header, var, prefix } = &data.key else { panic!("a key in the environment") };
    assert_eq!((header.as_str(), var.as_str(), prefix.as_str()), ("x-api-key", "DATA_API_KEY", ""));
    assert!(data.release.is_none() && data.per_minute.is_none());
    assert_eq!((data.at_once, data.per_day), (Some(2), Some(2000)));
}

/// The commented services of the sample configuration, with their `#` taken off.
#[test]
fn the_sample_configurations_services_are_right() {
    let sample = include_str!("../../../../andaime.example.toml");
    let (_, from) = sample.split_once("\n# key. Nothing else passes.").unwrap();
    let (part, _) = from.split_once("\n\n").unwrap();
    let text: Vec<&str> = part
        .lines()
        .map(|l| l.strip_prefix("# ").unwrap_or_default())
        .filter(|l| l.starts_with(['[', ']', ' ']) || l.contains(" = "))
        .collect();
    let services = checked(&parse(&text.join("\n")).unwrap().services).unwrap();
    let (census, proxmox) = (&services["census"], &services["proxmox"]);
    assert_eq!(census.url.as_str(), "https://census.example/");
    let KeySource::Env { header, var, prefix } = &census.key else { panic!("a key in the environment") };
    assert_eq!((header.as_str(), var.as_str(), prefix.as_str()), ("x-api-key", "CENSUS_API_KEY", ""));
    let rules = |s: &Service| s.allow.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(rules(census), ["GET /api/v1/count"]);
    assert_eq!((census.at_once, census.per_day), (Some(2), Some(2000)));
    assert!(!rules(proxmox).iter().any(|r| r.contains("/access")), "{:?}", rules(proxmox));
    assert!(proxmox.cert_sha256.is_some() && proxmox.release.is_some());
    assert_eq!((proxmox.places.len(), proxmox.max_body), (2, 8 << 30));
}

#[test]
fn every_error_names_its_key() {
    for (from, to, key) in [
        ("https://203.0.113.7:8006", "ftp://203.0.113.7", "services.proxmox.url"),
        ("https://203.0.113.7:8006", "https://root:pw@203.0.113.7", "services.proxmox.url"),
        ("https://203.0.113.7:8006", "http://203.0.113.7", "services.proxmox.cert_sha256"),
        ("[\"bookshop\"]", "[]", "services.proxmox.projects"),
        ("[\"bookshop\"]", "[\"Not One\"]", "services.proxmox.projects"),
        ("\"TEST_PROXMOX_URL\"", "\"PATH\"", "services.proxmox.env"),
        ("/etc/andaime/services/proxmox.header", "proxmox.header", "services.proxmox.header_file"),
        ("per_minute = 60", "header = \"X-Key\"", "services.proxmox.header"),
        ("per_minute = 60", "key_env = \"X_KEY\"", "services.proxmox.key_env"),
        ("per_minute = 60", "per_minute = 0", "services.proxmox.per_minute"),
        ("per_minute = 60", "max_body_kb = 0", "services.proxmox.max_body_kb"),
        ("per_minute = 60", "per_day = 0", "services.proxmox.per_day"),
        ("per_minute = 60", "at_once = 0", "services.proxmox.at_once"),
        ("per_minute = 60", "answer_headers = [\"Connection\"]", "services.proxmox.answer_headers"),
        ("AB:12:AB", "AB:12", "services.proxmox.cert_sha256"),
        ("GET /api2/json/**", "GET api2", "services.proxmox.allow[0]"),
        ("\"POST /api2/json/nodes/*/qemu\"", "\"/api2\"", "services.proxmox.allow[1]"),
        ("ids = \"9120-9139\"", "ids = \"9100-9119\"", "services.proxmox.places[1]"),
        ("203.0.113.22,", "203.0.113.21,", "services.proxmox.places[1]"),
        ("ids = \"9100-9119\"", "Ids = \"9100-9119\"", "services.proxmox.places[0].Ids"),
        ("ids = \"9100-9119\"", "place = \"1\"", "services.proxmox.places[0].place"),
        ("/etc/andaime/services/proxmox-release.sh", "release.sh", "services.proxmox.release.command"),
        ("proxmox-release.sh\"", "proxmox-release.sh\"\ntimeout_secs = 0", "services.proxmox.release.timeout_secs"),
    ] {
        let said = refused(PROXMOX, from, to);
        assert!(said.starts_with(&format!("{key}: ")), "{from} -> {to}: {said}");
    }
    for (from, to, key) in [
        ("header = \"X-Api-Key\"", "", "services.data.header"),
        ("key_env = \"DATA_API_KEY\"", "", "services.data.key_env"),
        ("header = \"X-Api-Key\"\nkey_env = \"DATA_API_KEY\"", "", "services.data.header_file"),
        ("\"DATA_API_KEY\"", "\"data key\"", "services.data.key_env"),
        ("X-Api-Key", "Host", "services.data.header"),
        ("X-Api-Key", "X-Api-Key: 5ecre7", "services.data.header"),
        ("X-Api-Key", "Transfer-Encoding", "services.data.header"),
        ("allow = [\"GET /count\"]", "", "services.data.allow"),
        ("[services.data]", "[services.Data]", "services.Data"),
    ] {
        let said = refused(DATA, from, to);
        assert!(said.starts_with(&format!("{key}: ")), "{from} -> {to}: {said}");
        assert!(!said.contains("5ecre7"), "{said}");
    }
    assert!(refused(DATA, "allow", "alow").contains("alow"), "an unknown key is refused");
    let no_places = format!("{DATA}[services.data.release]\ncommand = \"/bin/true\"\n");
    assert!(parse(&no_places).unwrap_err().starts_with("services.data.release: "));
}

#[test]
fn a_variable_holds_one_address_per_project() {
    let same = DATA.replace("services.data", "services.other");
    let said = parse(&format!("{DATA}{same}")).unwrap_err();
    assert!(said.starts_with("services.other.env: "), "{said}");
    let elsewhere = same.replace("fieldwork", "bookshop");
    assert!(parse(&format!("{DATA}{elsewhere}")).is_ok(), "another project may use the same name");
}
