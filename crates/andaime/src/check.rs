//! `andaime check-config`: whether the controller would start on a configuration, asked before
//! the running one is stopped for it. Opens no store and no connection.

use crate::cli::{Cli, DEFAULT_CONFIG};
use crate::{load_config, output, read_env_files, report};
use andaime_controller::config::{Config, Env};
use andaime_provider::{OpenAiClient, OpenAiConfig};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

/// Prints `ok`, and on stderr the variables the configuration names that are not set and the files
/// with keys that cannot be read: the controller starts without them, and what needs them waits.
///
/// # Errors
/// What the controller would refuse to start on, without the values in the file.
pub(crate) fn run(cli: &Cli) -> Result<ExitCode> {
    let missing = check(cli)?;
    for (name, settings) in missing.variables {
        report(&format!("warning: the variable {name} is not set ({})", settings.join(", ")));
    }
    for problem in missing.files {
        report(&format!("warning: {problem}"));
    }
    output("ok")?;
    Ok(ExitCode::SUCCESS)
}

/// What a configuration names and the controller would not find.
#[derive(Debug)]
struct Missing {
    /// The variables that are not set, by name, each with the settings that name it.
    variables: BTreeMap<String, Vec<String>>,
    /// The files that cannot be read, each with the setting that names it and why.
    files: Vec<String>,
}

fn check(cli: &Cli) -> Result<Missing> {
    if cli.config.is_none() && !Path::new(DEFAULT_CONFIG).exists() {
        bail!("there is no {DEFAULT_CONFIG}: name the file with --config");
    }
    let env = Env::new(read_env_files(&cli.env_file)?);
    let cfg = load_config(cli).map_err(|e| anyhow!(without_values(&format!("{e:#}"))))?;
    check_run(&cfg, &env)?;
    Ok(Missing { variables: unset_variables(&cfg, &env), files: unreadable_files(&cfg) })
}

/// The checks a run makes as it starts, past those of the file itself: its playbooks can be
/// read and its providers' addresses are usable. A run that cannot start leaves its project
/// standing, with the reason on the panel.
fn check_run(cfg: &Config, env: &Env) -> Result<()> {
    if !cfg.wants_run() {
        return Ok(());
    }
    cfg.run_settings(&cfg.base_dir)?;
    for (id, p) in &cfg.providers {
        // A pool skips a key whose address is bad; a provider without keys is refused.
        if p.keys.is_empty()
            && let Some(base_url) = p.base_url(env)
        {
            OpenAiClient::new(OpenAiConfig {
                send_reasoning: p.sends_reasoning(&base_url),
                ..OpenAiConfig::new(id.clone(), base_url)
            })
            .with_context(|| format!("providers.{id}"))?;
        }
    }
    Ok(())
}

fn unset_variables(cfg: &Config, env: &Env) -> BTreeMap<String, Vec<String>> {
    let mut named: Vec<(String, String)> = Vec::new();
    for (id, p) in &cfg.providers {
        for key in p.resolved_keys(id).into_iter().filter(|k| k.enabled) {
            let setting =
                if key.legacy { format!("providers.{id}") } else { format!("providers.{id}.keys.{}", key.id) };
            named.extend(key.api_key_env.map(|name| (name, format!("{setting}.api_key_env"))));
            named.extend(key.base_url_env.map(|name| (name, format!("{setting}.base_url_env"))));
        }
    }
    named.extend(cfg.web.proxy_url_env.clone().map(|name| (name, "web.proxy_url_env".to_owned())));
    named.extend(cfg.search.searxng_key_var().map(|name| (name.to_owned(), "search.searxng_api_key_env".to_owned())));
    for (id, service) in &cfg.services {
        named.extend(service.key_env.clone().map(|name| (name, format!("services.{id}.key_env"))));
    }
    let mut unset: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, setting) in named {
        if env.get(&name).is_none() {
            unset.entry(name).or_default().push(setting);
        }
    }
    unset
}

/// Asked by the user who runs this: the unit does it as the controller's.
fn unreadable_files(cfg: &Config) -> Vec<String> {
    let files = cfg.services.iter().filter_map(|(id, s)| Some((id, s.header_file.as_ref()?)));
    let tried = files.map(|(id, file)| (id, file, std::fs::File::open(file)));
    tried
        .filter_map(|(id, file, opened)| {
            let problem = opened.err()?;
            Some(format!("{} cannot be read (services.{id}.header_file): {problem}", file.display()))
        })
        .collect()
}

/// An error about the file without the values it quotes: a TOML error shows the line it is
/// about, and a key pasted there by mistake must not end up in a log.
fn without_values(error: &str) -> String {
    let hide = |line: &str| {
        // A line of the file: `12 | api_key = "…"`.
        if let Some((number, source)) = line.split_once(" | ")
            && number.trim().parse::<u32>().is_ok()
        {
            let name = source.split_once('=').map_or("", |(name, _)| name.trim_end());
            return format!("{number} | {name} = …");
        }
        // `invalid type: string "…", expected u32`.
        if let Some((before, rest)) = line.split_once("string \"")
            && let Some((_, after)) = rest.rsplit_once('"')
        {
            return format!("{before}string \"…\"{after}");
        }
        line.to_owned()
    };
    error.lines().map(hide).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const RUN: &str = r#"
        [controller]
        data_dir = "/var/lib/andaime"
        [project]
        goal = "Build it."
        [providers.p]
        base_url_env = "CHECK_TEST_URL"
        api_key_env = "CHECK_TEST_KEY"
        model = "m"
        [roles.worker]
        provider = "p"
        model = "m"
    "#;

    /// The check of `config` with the variables in `env`: what is unset, or the error.
    fn checked(config: &str, env: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
        missing(config, env).map(|m| m.variables)
    }

    fn missing(config: &str, env: &str) -> Result<Missing, String> {
        let dir = tempfile::tempdir().unwrap();
        let (toml, vars) = (dir.path().join("andaime.toml"), dir.path().join("x.env"));
        std::fs::write(&toml, config).unwrap();
        std::fs::write(&vars, env).unwrap();
        let args =
            ["andaime", "check-config", "--config", toml.to_str().unwrap(), "--env-file", vars.to_str().unwrap()];
        let result = check(&Cli::try_parse_from(args).unwrap()).map_err(|e| format!("{e:#}"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "the check writes nothing");
        result
    }

    #[test]
    fn a_good_configuration_passes_and_unset_variables_are_named() {
        let set = "CHECK_TEST_URL=https://models.example/v1\nCHECK_TEST_KEY=sk-secret\n";
        assert_eq!(checked(RUN, set).unwrap(), BTreeMap::new());
        let unset = checked(RUN, "CHECK_TEST_URL=https://models.example/v1\n").unwrap();
        let named = vec!["providers.p.api_key_env".to_owned()];
        assert_eq!(unset, BTreeMap::from([("CHECK_TEST_KEY".to_owned(), named)]));
    }

    #[test]
    fn a_service_without_its_key_is_named() {
        let service = |name: &str, key: &str| {
            format!(
                "[services.{name}]\nurl = \"https://{name}.example\"\nprojects = [\"p\"]\nenv = \"{}_URL\"\n{key}\n\
                 allow = [\"GET /count\"]\n",
                name.to_uppercase()
            )
        };
        let config = service("one", "header = \"X-Api-Key\"\nkey_env = \"CHECK_TEST_SERVICE_KEY\"")
            + &service("two", "header_file = \"/no/such/two.header\"");
        let missing = missing(&config, "").unwrap();
        let named = vec!["services.one.key_env".to_owned()];
        assert_eq!(missing.variables, BTreeMap::from([("CHECK_TEST_SERVICE_KEY".to_owned(), named)]));
        let [file] = missing.files.as_slice() else { panic!("{missing:?}") };
        assert!(file.contains("two.header") && file.contains("services.two.header_file"), "{file}");
    }

    #[test]
    fn what_the_controller_would_not_start_on_fails() {
        let set = "CHECK_TEST_URL=https://models.example/v1\nCHECK_TEST_KEY=sk-secret\n";
        let heartbeat = RUN.replace("[project]", "heartbeat_secs = 0\n[project]");
        assert!(checked(&heartbeat, set).unwrap_err().starts_with("controller.heartbeat_secs: "));
        let playbook = format!("{RUN}\n[[clusters]]\nid = \"build\"\nplaybook = \"missing.md\"\n");
        assert!(checked(&playbook, set).unwrap_err().contains("missing.md"));
        let url = checked(RUN, "CHECK_TEST_URL=ftp://sk-secret@models.example\n").unwrap_err();
        assert!(url.contains("providers.p") && !url.contains("sk-secret"), "{url}");
        let line = checked(RUN, "sk-secret\n").unwrap_err();
        assert!(line.contains("env file line 1") && !line.contains("sk-secret"), "{line}");
    }

    #[test]
    fn an_error_never_shows_a_value_from_the_file() {
        for wrong in ["api_key = \"sk-secret\"", "sk-secret", "account = \"sk-secret", "weight = \"sk-secret\""] {
            let error =
                checked(&RUN.replace("model = \"m\"\n        [roles", &format!("{wrong}\n[roles")), "").unwrap_err();
            assert!(error.contains("line 9"), "{wrong}: {error}");
            assert!(!error.contains("sk-secret"), "{wrong}: {error}");
        }
        let kind = checked(&RUN.replace("[project]", "heartbeat_secs = \"sk-secret\"\n[project]"), "").unwrap_err();
        assert!(kind.contains("heartbeat_secs = …") && kind.contains("invalid type"), "{kind}");
        assert!(!kind.contains("sk-secret"), "{kind}");
    }
}
