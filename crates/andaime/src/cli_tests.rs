//! The command line is what it says it is.

use super::*;

#[test]
fn the_cli_definition_is_consistent() {
    use clap::CommandFactory;
    Cli::command().debug_assert();
}

#[test]
fn workers_rekey_parses_and_plain_workers_still_lists() {
    let cli = Cli::try_parse_from(["andaime", "workers", "rekey", "w-02"]).unwrap();
    assert!(
        matches!(cli.command, Some(Command::Workers { cmd: Some(WorkersCmd::Rekey { ref worker }) }) if worker == "w-02")
    );
    let cli = Cli::try_parse_from(["andaime", "workers"]).unwrap();
    assert!(matches!(cli.command, Some(Command::Workers { cmd: None })));
    assert!(Cli::try_parse_from(["andaime", "workers", "rekey"]).is_err(), "the worker is required");
}

#[test]
fn the_version_holds_the_build_and_stays_the_second_word() {
    use clap::CommandFactory as _;
    let printed = Cli::command().render_version();
    assert!(printed.starts_with(&format!("andaime {} (build ", env!("CARGO_PKG_VERSION"))), "{printed}");
    // `install-worker.sh` names the sandbox image by it.
    assert_eq!(printed.split_whitespace().nth(1), Some(env!("CARGO_PKG_VERSION")));
}
