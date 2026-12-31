//! Finding the project's own runner by what lies in its folder.

use crate::PathGuard;
use crate::beneath::{Opened, Target};
use crate::env::Environment;
use crate::walk::{self, Walk};
use serde_json::Value;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

/// What the checkout looks like, for choosing a runner.
#[derive(Default)]
struct Project {
    python: bool,
    pytest_config: bool,
    tests_dir: Option<&'static str>,
    cargo: bool,
    package_json: Option<String>,
    go: bool,
    makefile: Option<String>,
    node_tests: bool,
}

pub(super) fn detect_command(guard: &PathGuard, cwd: &Path, env: &Environment) -> Result<String, String> {
    let project = inspect_project(guard, cwd)?;
    let mut problems = Vec::new();
    let py_config = project.pytest_config;
    if project.python {
        if py_config && let Some(py) = env.python_for_module("pytest") {
            return Ok(format!("{py} -m pytest -q"));
        }
        if let Some(py) = env.python() {
            return Ok(match project.tests_dir {
                Some(dir) => format!("{py} -m unittest discover -s {dir} -v"),
                None => format!("{py} -m unittest discover -v"),
            });
        }
        problems.push("Python tests were found but neither python3 nor python is installed".to_owned());
    }
    if project.cargo {
        if env.has_command("cargo") {
            return Ok("cargo test --quiet".to_owned());
        }
        problems.push("Cargo.toml exists but cargo is not installed".to_owned());
    }
    if let Some(package) = &project.package_json {
        let has_test = package_has_test_script(package);
        if has_test && env.has_command("npm") {
            return Ok("npm test --silent".to_owned());
        }
        if has_test {
            problems.push("package.json has a test script but npm is not installed".to_owned());
        } else if project.node_tests && env.has_command("node") {
            return Ok("node --test".to_owned());
        } else if project.node_tests {
            problems.push("Node test files were found but node is not installed".to_owned());
        } else {
            problems.push("package.json has no \"test\" script".to_owned());
        }
    }
    if project.go {
        if env.has_command("go") {
            return Ok("go test ./...".to_owned());
        }
        problems.push("go.mod exists but go is not installed".to_owned());
    }
    if let Some(makefile) = &project.makefile {
        if makefile_has_test_target(makefile) {
            if env.has_command("make") {
                return Ok("make test".to_owned());
            }
            problems.push("the Makefile has a test target but make is not installed".to_owned());
        } else {
            problems.push("the Makefile has no test target".to_owned());
        }
    }
    let installed: Vec<&str> = env.commands.keys().map(String::as_str).collect();
    let available = if installed.is_empty() { "none".to_owned() } else { installed.join(", ") };
    if problems.is_empty() {
        Err(format!(
            "no test command could be detected here (checked Python tests and unittest, Cargo.toml, package.json, \
             go.mod and a Makefile test target). Installed runtimes: {available}. Pass `command` explicitly, for \
             example `python3 -m unittest discover -v`."
        ))
    } else {
        Err(format!(
            "no test command could be determined: {}. Installed runtimes: {available}. Pass `command` explicitly.",
            problems.join("; ")
        ))
    }
}

fn inspect_project(guard: &PathGuard, cwd: &Path) -> Result<Project, String> {
    let mut project = Project::default();
    let marker = |rel: &str| marker_text(guard, cwd, rel);
    let has = |rel: &str| marker_exists(guard, cwd, rel);
    let pyproject = marker("pyproject.toml");
    let setup_cfg = marker("setup.cfg");
    let has_python_marker = has("pyproject.toml")
        || has("setup.py")
        || has("setup.cfg")
        || has("requirements.txt")
        || has("pytest.ini")
        || has("tox.ini");
    project.pytest_config = has("pytest.ini")
        || has("conftest.py")
        || pyproject.as_deref().is_some_and(|t| t.contains("[tool.pytest"))
        || setup_cfg.as_deref().is_some_and(|t| t.contains("[tool:pytest]"));
    project.cargo = has("Cargo.toml");
    project.package_json = marker("package.json");
    project.go = has("go.mod");
    project.makefile = marker("Makefile").or_else(|| marker("makefile")).or_else(|| marker("GNUmakefile"));
    project.tests_dir = if marker_is_dir(guard, cwd, "tests") {
        Some("tests")
    } else if marker_is_dir(guard, cwd, "test") {
        Some("test")
    } else {
        None
    };
    // A bounded walk finds Python and Node test files without following links or leaving the folder.
    let guard_arc = Arc::new(guard.clone());
    let mut builder = walk::builder(cwd, &guard_arc, true);
    builder.max_depth(Some(2));
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut walk = Walk::new(&builder, 3000, &cancel);
    let mut python_tests = 0usize;
    let mut node_tests = 0usize;
    while let Ok(Some(entry)) = walk.next_entry() {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if walk::is_dir(&entry) {
            if entry.depth() == 1 {
                if name == "tests" {
                    project.tests_dir = Some("tests");
                } else if name == "test" && project.tests_dir.is_none() {
                    project.tests_dir = Some("test");
                }
            }
            continue;
        }
        if name.ends_with(".py") {
            if name.starts_with("test_") || name.ends_with("_test.py") || name == "conftest.py" {
                python_tests += 1;
            }
        } else if name.ends_with(".test.js")
            || name.ends_with(".test.mjs")
            || name.ends_with(".test.cjs")
            || name.ends_with(".test.ts")
            || name.ends_with(".spec.js")
            || name.ends_with(".spec.ts")
        {
            node_tests += 1;
        }
    }
    project.python = has_python_marker || python_tests > 0;
    project.node_tests = node_tests > 0;
    Ok(project)
}

fn marker_exists(guard: &PathGuard, cwd: &Path, rel: &str) -> bool {
    let Ok(path) = guard.resolve(cwd, rel) else { return false };
    Target::new(guard, &path, false).and_then(|t| t.metadata()).is_ok_and(|m| m.is_some())
}

fn marker_is_dir(guard: &PathGuard, cwd: &Path, rel: &str) -> bool {
    let Ok(path) = guard.resolve(cwd, rel) else { return false };
    Target::new(guard, &path, false).and_then(|t| t.metadata()).is_ok_and(|m| m.is_some_and(|m| m.is_dir()))
}

fn marker_text(guard: &PathGuard, cwd: &Path, rel: &str) -> Option<String> {
    let path = guard.resolve(cwd, rel).ok()?;
    let target = Target::new(guard, &path, false).ok()?;
    let Opened::File(mut file, meta) = target.open().ok()? else { return None };
    if meta.len() > 256 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    file.by_ref().take(256 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

fn package_has_test_script(package: &str) -> bool {
    match serde_json::from_str::<Value>(package) {
        Ok(value) => {
            value.pointer("/scripts/test").and_then(Value::as_str).is_some_and(|script| !script.trim().is_empty())
        }
        // A malformed or commented package.json still counts when it plainly names a test script.
        Err(_) => package.contains("\"test\""),
    }
}

fn makefile_has_test_target(makefile: &str) -> bool {
    makefile.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("test:") || line.starts_with("test :") || line.starts_with("test::")
    })
}
