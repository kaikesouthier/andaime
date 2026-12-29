use super::*;

fn unit(tool: &str, version: &str, path: &[&str], env: &[(&str, &str)]) -> Unit {
    let wanted = Wanted { tool: tool.into(), version: version.into(), components: Vec::new(), targets: Vec::new() };
    let env = env.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect();
    Unit::new(&wanted, path.iter().map(|p| (*p).to_owned()).collect(), env)
}

fn value<'e>(env: &'e [(String, String)], name: &str) -> &'e str {
    env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str()).unwrap_or_default()
}

#[test]
fn a_command_finds_its_tools_first_and_can_write_where_they_want_to() {
    let units = [
        unit("python", "3.12.4", &["/s/python@3.12.4/bin"], &[]),
        unit("python", "3.11.9", &["/s/python@3.11.9/bin"], &[]),
        unit(
            "rust",
            "1.83.0",
            &["/s/rust/cargo/bin"],
            &[("CARGO_HOME", "/s/rust/cargo"), ("RUSTUP_HOME", "/s/rust/rustup")],
        ),
    ];
    let env = variables(&units);
    assert_eq!(
        value(&env, "PATH"),
        format!(
            "/tmp/.local/bin:/tmp/.cargo/bin:/s/python@3.12.4/bin:/s/python@3.11.9/bin:/s/rust/cargo/bin:{BASE_PATH}"
        )
    );
    assert_eq!(value(&env, "CARGO_HOME"), "/tmp/.cargo", "the store is read-only");
    assert_eq!(value(&env, "RUSTUP_HOME"), "/s/rust/rustup");
    assert!(variables(&[]).is_empty(), "nothing declared, nothing changed");
}

#[test]
fn the_first_version_of_a_tool_sets_its_variables() {
    let java = |v: &str| unit("java", v, &[], &[("JAVA_HOME", v)]);
    assert_eq!(value(&variables(&[java("21"), java("17")]), "JAVA_HOME"), "21");
}

#[test]
fn a_declared_npm_comes_before_the_one_in_node() {
    let units = [unit("node", "22.12.0", &["/s/node"], &[]), unit("npm", "10.2.0", &["/s/npm"], &[])];
    assert!(value(&variables(&units), "PATH").contains(":/s/npm:/s/node:"));
}

#[test]
fn an_environment_is_known_by_all_that_is_in_it() {
    let node = [unit("node", "22.12.0", &[], &[])];
    let packages = ["jq".to_owned()];
    let all = [
        digest("i:1", &[], &[]),
        digest("i:2", &[], &[]),
        digest("i:1", &node, &[]),
        digest("i:1", &node, &packages),
        digest("i:1", &[], &packages),
    ];
    for (i, a) in all.iter().enumerate() {
        assert_eq!(a.len(), 32);
        assert!(all.iter().skip(i + 1).all(|b| a != b));
    }
    assert_eq!(digest("i:1", &node, &packages), all[3]);
    assert_eq!(Tools::bare_digest("i:1"), all[0]);
}

fn guard(root: &Path) -> PathGuard {
    PathGuard::new(Vec::new()).confined(root, None)
}

#[test]
fn a_checkouts_files_are_read_at_its_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let guard = guard(&root);
    assert!(Tools::read(&guard, &root).unwrap().is_empty());
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/.nvmrc"), "22").unwrap();
    assert!(Tools::read(&guard, &root).unwrap().is_empty());
    std::fs::write(root.join(".nvmrc"), "22").unwrap();
    std::fs::write(root.join("Aptfile"), "jq\n").unwrap();
    let read = Tools::read(&guard, &root).unwrap();
    assert_eq!((read.declared.tools.len(), read.declared.packages.len()), (1, 1));
}

#[test]
fn long_files_are_read_in_part_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let guard = guard(&root);
    let long = "\n// dependencies".repeat(MAX_FILE / 8);
    std::fs::write(root.join("go.mod"), format!("module x\ngo 1.22\n{long}")).unwrap();
    std::fs::write(root.join("package.json"), format!("{{\"packageManager\": \"pnpm@9.0.0\"{long}}}")).unwrap();
    let read = Tools::read(&guard, &root).unwrap();
    assert_eq!(read.declared.tools.iter().map(|t| t.tool.as_str()).collect::<Vec<_>>(), ["go"]);
    std::fs::write(root.join("mise.toml"), "#".repeat(MAX_FILE + 1)).unwrap();
    assert_eq!(Tools::read(&guard, &root).unwrap_err(), Unready::Invalid("mise.toml: it is longer than 64 KB".into()));
    std::fs::write(root.join("mise.toml"), [0xff, 0xfe]).unwrap();
    assert_eq!(Tools::read(&guard, &root).unwrap_err(), Unready::Invalid("mise.toml: it is not text in UTF-8".into()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_link_is_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("agent/task")).unwrap();
    std::fs::write(root.join("secret"), "[tools]\nnode = \"secret-token\"\n").unwrap();
    let agent = root.join("agent");
    let guard = guard(&agent);
    std::os::unix::fs::symlink("../../secret", agent.join("task/mise.toml")).unwrap();
    let said = Tools::read(&guard, &agent.join("task")).unwrap_err().to_string();
    assert!(said.contains("mise.toml: ") && said.contains("link") && !said.contains("secret-token"), "{said}");
    // The checkout itself turned into a link: nothing is read through it either.
    std::fs::rename(agent.join("task"), agent.join("old")).unwrap();
    std::os::unix::fs::symlink("..", agent.join("task")).unwrap();
    assert!(Tools::read(&guard, &agent.join("task")).is_err());
}

/// What an agent writes into the files of its sealed checkout asks for nothing.
#[test]
fn a_sealed_checkout_stays_at_what_it_declared_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (one, two) = (root.join("one"), root.join("two"));
    let tools = Tools::new(Docker::new(root.join("no-docker")), "w", 4, &root);
    let packages = |checkout: &Path, sealed: bool| -> Vec<String> {
        let declaration = tools.declared_in(&guard(&root), checkout, sealed).unwrap();
        declaration.declared.packages.iter().map(|p| p.name.clone()).collect()
    };
    for checkout in [&one, &two] {
        std::fs::create_dir(checkout).unwrap();
        std::fs::write(checkout.join("Aptfile"), "jq\n").unwrap();
        assert_eq!(packages(checkout, true), ["jq"]);
        std::fs::write(checkout.join("Aptfile"), "nmap\n").unwrap();
        std::fs::write(checkout.join("mise.toml"), "no table").unwrap();
        assert_eq!(packages(checkout, true), ["jq"]);
        std::fs::remove_file(checkout.join("mise.toml")).unwrap();
        assert_eq!(packages(checkout, false), ["nmap"], "an open one is read at every call");
    }
    std::fs::remove_dir_all(&one).unwrap();
    let three = root.join("three");
    std::fs::create_dir(&three).unwrap();
    assert!(packages(&three, true).is_empty());
    let kept: Vec<PathBuf> = lock(&tools.sealed).keys().cloned().collect();
    assert!(kept.len() == 2 && !kept.contains(&one), "one that is thrown away is forgotten: {kept:?}");
}

#[tokio::test]
async fn a_failure_answers_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    // No such program: every install fails at once.
    let docker = Docker::new(dir.path().join("no-docker"));
    let tools = Arc::new(Tools::new(docker, "w", 4, dir.path()));
    std::fs::write(dir.path().join(".nvmrc"), "22").unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let declaration = Tools::read(&guard(&root), &root).unwrap();
    let base = Base { name: "i:1".into(), id: "sha256:a".into() };
    assert!(tools.ready(&declaration, &base, "1000:1000").is_none());
    tokio::time::pause();
    let failure = tools.prepare(&declaration, &base, "1000:1000").await.unwrap_err();
    assert!(matches!(&failure, Unready::Unavailable(why) if why.contains("cannot run")), "{failure}");
    assert_eq!(lock(&tools.failed).len(), 1);
    assert_eq!(tools.prepare(&declaration, &base, "1000:1000").await.unwrap_err(), failure);
    tokio::time::advance(UNAVAILABLE_FOR).await;
    assert!(tools.failed_lately("other").is_none() && lock(&tools.failed).is_empty(), "it may work by now");
}
