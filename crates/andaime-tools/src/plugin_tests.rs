use super::*;
use crate::testutil::ctx_in;
use serde_json::json;

fn manifest_json(name: &str) -> String {
    json!({
        "name": name,
        "description": "A test tool.",
        "parameters": {"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": false},
        "command": ["/bin/echo", "{input}"],
        "allow_host": true,
        "read_only": true
    })
    .to_string()
}

#[test]
fn manifests_validate_names_schemas_and_commands() {
    let ok = PluginManifest::parse(&manifest_json("my_tool")).unwrap();
    assert_eq!(ok.timeout_secs, 60);
    let tm = ok.tool_manifest();
    assert!(tm.custom && tm.read_only && tm.requires.iter().any(|r| r == "custom"));
    assert!(!tm.requires.iter().any(|r| r == "sandbox"), "allow_host");
    let sandboxed = PluginManifest { allow_host: false, ..PluginManifest::parse(&manifest_json("my_tool")).unwrap() };
    assert!(sandboxed.tool_manifest().requires.iter().any(|r| r == "sandbox"));
    for (text, want) in [
        (manifest_json("BadName"), "lowercase letters"),
        (manifest_json("read"), "built-in"),
        (manifest_json(&"a".repeat(41)), "name `"),
        (r#"{"name":"t","description":"d","command":[]}"#.to_owned(), "command is empty"),
        (r#"{"name":"t","description":" ","command":["x"]}"#.to_owned(), "description is empty"),
        (
            r#"{"name":"t","description":"d","parameters":{"type":"string"},"command":["x"]}"#.to_owned(),
            "parameters must be",
        ),
        (r#"{"name":"t","description":"d","command":["x"],"timeout_secs":0}"#.to_owned(), "timeout_secs"),
        (r#"{"name":"t","description":"d","command":["x"],"timeout_secs":99999}"#.to_owned(), "timeout_secs"),
        (r#"{"name":"t","description":"d","command":["x"],"surprise":1}"#.to_owned(), "unknown field"),
        (r#"{"name":"t","description":"d","command":["x"],"requires":["bad label"]}"#.to_owned(), "requires"),
    ] {
        let err = PluginManifest::parse(&text).unwrap_err().to_string();
        assert!(err.contains(want), "missing {want:?} in {err}");
    }
    let nul = PluginManifest { command: vec!["x".into(), "a\0b".into()], ..ok };
    assert!(nul.validate().unwrap_err().to_string().contains("NUL"));
}

#[test]
fn scripts_quote_arguments_and_place_the_input_safely() {
    let m = PluginManifest {
        name: "echo_tool".into(),
        description: "d".into(),
        parameters: default_parameters(),
        command: vec!["/bin/echo".into(), "it's".into()],
        read_only: true,
        mutates_files: false,
        timeout_secs: 30,
        allow_host: true,
        requires: Vec::new(),
    };
    let tool = CustomTool::new(m.clone()).unwrap();
    let script = tool.script(r#"{"q":"a b"}"#);
    assert_eq!(script, r#"exec '/bin/echo' 'it'\''s' '{"q":"a b"}'"#);
    let with_placeholder = CustomTool::new(PluginManifest {
        command: vec!["/bin/tool".into(), "--json".into(), "{input}".into(), "--end".into()],
        ..m
    })
    .unwrap();
    assert_eq!(with_placeholder.script(r#"{"a":1}"#), r#"exec '/bin/tool' '--json' '{"a":1}' '--end'"#);
}

#[test]
fn loading_a_directory_sorts_and_reports_bad_or_duplicate_manifests() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load_plugins(&dir.path().join("missing")).unwrap().is_empty());
    std::fs::write(dir.path().join("b.json"), manifest_json("tool_b")).unwrap();
    std::fs::write(dir.path().join("a.json"), manifest_json("tool_a")).unwrap();
    std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
    let tools = load_plugins(dir.path()).unwrap();
    let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["tool_a", "tool_b"]);
    assert_eq!(tools[0].manifest().name, "tool_a");
    assert!(tools[0].manifest().custom);

    std::fs::write(dir.path().join("c.json"), manifest_json("tool_a")).unwrap();
    let err = match load_plugins(dir.path()) {
        Ok(_) => panic!("duplicate plugins must be refused"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("two plugins define the tool `tool_a`"), "{err}");
    std::fs::remove_file(dir.path().join("c.json")).unwrap();

    std::fs::write(dir.path().join("bad.json"), "{}").unwrap();
    let err = match load_plugins(dir.path()) {
        Ok(_) => panic!("an invalid manifest must be refused"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("bad.json") && err.contains("manifest"), "{err}");
}

#[test]
fn a_plugin_cannot_shadow_an_existing_registry_tool() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = PluginManifest {
        name: "already".into(),
        description: "d".into(),
        parameters: default_parameters(),
        command: vec!["/bin/true".into()],
        read_only: true,
        mutates_files: false,
        timeout_secs: 10,
        allow_host: true,
        requires: Vec::new(),
    };
    std::fs::write(dir.path().join("p.json"), serde_json::to_string(&manifest).unwrap()).unwrap();
    // An empty registry accepts the plugin...
    let ok = Registry::standard().with_plugins(dir.path()).unwrap();
    assert!(ok.get("already").is_some());
    // ...but one that already has a tool of that name refuses it.
    let mut r = Registry::standard();
    r.add(Arc::new(CustomTool::new(manifest).unwrap()));
    let err = match r.with_plugins(dir.path()) {
        Ok(_) => panic!("a plugin shadowing an existing tool must be refused"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("shadows a tool"), "{err}");
}

#[tokio::test]
async fn a_sandbox_only_plugin_refuses_to_run_on_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = PluginManifest {
        name: "needs_box".into(),
        description: "d".into(),
        parameters: default_parameters(),
        command: vec!["/bin/true".into()],
        read_only: true,
        mutates_files: false,
        timeout_secs: 10,
        allow_host: false,
        requires: Vec::new(),
    };
    let mut registry = Registry::standard();
    registry.add(Arc::new(CustomTool::new(manifest).unwrap()));
    assert!(registry.manifest().iter().any(|m| m.name == "needs_box" && m.custom));
    let ctx = ctx_in(dir.path(), &[]);
    let msg = match registry.run("needs_box", json!({}), &ctx).await {
        out if out.is_error => out.content,
        out => panic!("expected an error, got {}", out.content),
    };
    assert!(msg.contains("only in an agent sandbox"), "{msg}");
    let msg = match registry.run("needs_box", json!(["x"]), &ctx).await {
        out if out.is_error => out.content,
        out => panic!("expected an error, got {}", out.content),
    };
    assert!(msg.contains("only in an agent sandbox"), "the sandbox check comes first: {msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_plugin_runs_its_command_and_gets_the_json_input() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = PluginManifest::parse(&manifest_json("echo_tool")).unwrap();
    let mut registry = Registry::standard();
    registry.add(Arc::new(CustomTool::new(manifest).unwrap()));
    let ctx = ctx_in(dir.path(), &[]);
    let out = registry.run("echo_tool", json!({"x": "hello"}), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content.trim(), r#"{"x":"hello"}"#);
    assert_eq!(out.metadata["custom"], true);
    assert_eq!(out.metadata["exit_code"], 0);
    // A failing command is an error output carrying its exit status.
    let fail = PluginManifest {
        command: vec!["/bin/sh".into(), "-c".into(), "echo bad >&2; exit 7".into(), "sh".into()],
        ..PluginManifest::parse(&manifest_json("fail_tool")).unwrap()
    };
    registry.add(Arc::new(CustomTool::new(fail).unwrap()));
    let out = registry.run("fail_tool", json!({}), &ctx).await;
    assert!(out.is_error && out.content.contains("bad") && out.content.contains("[exit code: 7]"), "{}", out.content);
    assert_eq!(out.metadata["exit_code"], 7);
}
