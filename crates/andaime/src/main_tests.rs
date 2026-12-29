//! What a command does before it asks the controller.

use super::*;

#[test]
fn the_owner_signs_a_release_and_the_controller_stores_it() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let run = |args: &[&str]| offline(&Cli::try_parse_from([&["andaime"], args].concat()).unwrap()).unwrap();

    run(&["release", "keygen", "--out", &at("release.key")]).unwrap();
    let mark = "andaime-build-mark-1|0.2.0|7ca4855|1766390000|x86_64-unknown-linux-gnu|";
    std::fs::write(at("andaime"), format!("a Linux binary, wherever this runs {mark:192}")).unwrap();
    run(&["release", "sign", "--key", &at("release.key"), "--binary", &at("andaime"), "--out", &at("out")]).unwrap();

    let key = at("release.key.pub");
    std::fs::write(at("andaime.toml"), format!("[controller]\nrelease_key = {key:?}\n")).unwrap();
    let add = ["--config", &at("andaime.toml"), "--data-dir", &at("data"), "release", "add", &at("out")];
    let stored = run(&add).unwrap();
    assert!(stored.starts_with("Stored andaime 0.2.0 (build 1766390000, commit 7ca4855)"), "{stored}");
    assert_eq!(std::fs::read_dir(at("data/releases")).unwrap().count(), 1);

    std::fs::write(at("out/andaime"), "another binary").unwrap();
    assert!(run(&add).is_err(), "only what the owner signed is stored");
    std::fs::remove_file(at("out/manifest.json")).unwrap();
    let missing = format!("{:#}", run(&add).unwrap_err());
    assert_eq!(missing.matches("os error").count(), 1, "{missing}");
}

#[test]
fn a_missing_default_env_file_is_fine_but_a_named_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_env_files(&[dir.path().join("missing.env")]).is_err());
    let (x, y) = (dir.path().join("x.env"), dir.path().join("y.env"));
    std::fs::write(&x, "A=1\nB=1\n").unwrap();
    std::fs::write(&y, "B=2\n").unwrap();
    let vars = read_env_files(&[x, y]).unwrap();
    assert_eq!((vars.get("A").map(String::as_str), vars.get("B").map(String::as_str)), (Some("1"), Some("2")));
}
