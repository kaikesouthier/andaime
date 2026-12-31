//! Programs that a pretend product or a stand-in needs and that are hard to get right. Whoever writes a test finds them
//! ready in its folder, if its outcome speaks of what they do, and so does the outsider beside its products.
//!
//! Seen live: the writer of a test for web hosting built an SFTP server for its pretend product. The machine tried the
//! test nine times in an hour and a half, and that server never answered: a thread of it was not started. The product
//! had been right all the while. And the certificate authority of a hosting panel answered `POST /issue`, which no real
//! one has. The panel spoke the real protocol, so it could only pass by making its certificates itself, and eleven
//! builders were told that it pretends.

use super::draft::GIVEN;
use andaime_store::OutcomeRow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// One such program.
struct Ready {
    /// The word that the outcome speaks of it with, in small letters.
    word: &'static str,
    file: &'static str,
    text: &'static str,
    is: &'static str,
    /// What the writer is told to do with it.
    how: &'static str,
}

const ALL: [Ready; 2] = [
    Ready {
        word: "sftp",
        file: "sftp_server.py",
        text: include_str!("ready/sftp_server.py"),
        is: "a working SFTP server for your pretend product",
        how: "Copy it into `pretend/` and use it from there: do not write one yourself.",
    },
    Ready {
        word: "certificate",
        file: "acme_server.py",
        text: include_str!("ready/acme_server.py"),
        is: "a certificate authority that speaks the real protocol, as Let's Encrypt does",
        how: "Where the product gets a certificate from outside, the stand-in for that uses this, with a copy in \
              `stand-ins/`: do not make up an authority of your own, for no honest product could ask it. The product gets \
              its address and `ca.root`, and nothing that says it is only tried.",
    },
];

/// What the pretend product of `row` has a use for.
fn of(row: &OutcomeRow) -> impl Iterator<Item = &'static Ready> {
    let steps = row.data.steps.iter().map(|step| step.says.as_str());
    let words: Vec<String> = steps.chain([row.data.says.as_str(), &row.data.answer]).map(str::to_lowercase).collect();
    ALL.iter().filter(move |ready| words.iter().any(|said| said.contains(ready.word)))
}

/// The files of it, as they are laid into the folder `at`.
pub(super) fn files(row: &OutcomeRow, at: &str) -> BTreeMap<String, String> {
    of(row).map(|ready| (format!("{at}{}", ready.file), ready.text.to_owned())).collect()
}

/// What somebody is told who cannot open the files that lie in `at`, beside its own.
pub(super) fn explained(row: &OutcomeRow, at: &str) -> String {
    of(row).fold(String::new(), |mut s, Ready { file, is, text, .. }| {
        let about = text.split("\"\"\"").nth(1).unwrap_or_default().trim();
        let _ = write!(
            s,
            "\n## `{at}{file}`: {is}\n\nIt lies there in every run, beside your own files. Import it, and do not write one \
             yourself:\n\n```\n{about}\n```\n"
        );
        s
    })
}

/// What the writer is told of it, a line each.
pub(super) fn told(row: &OutcomeRow) -> String {
    of(row).fold(String::new(), |mut s, Ready { file, is, how, .. }| {
        let _ = writeln!(s, "- `{GIVEN}{file}`: {is}. {how}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::prove::brief::for_writer;
    use crate::run::prove::words::Place;
    use andaime_store::{OutcomeData, OutcomeState, OutcomeStep};

    fn row(step: &str) -> OutcomeRow {
        let steps = vec![OutcomeStep { says: step.into(), ..OutcomeStep::default() }];
        OutcomeRow {
            project: "demo".into(),
            id: "A1".into(),
            rank: 1,
            state: OutcomeState::Active,
            why: String::new(),
            data: OutcomeData { says: "They put a site online".into(), steps, ..OutcomeData::default() },
            best: 0,
            approach: 1,
            mark_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn whoever_tests_what_speaks_of_sftp_finds_a_server_for_the_pretend_product() {
        let told = |row: &OutcomeRow| for_writer(row, &Place::default(), &[], "", (None, None));
        let (with, without) = (row("Over SFTP they put a file beside it"), row("They upload a file"));
        assert!(told(&with).contains("- `given/sftp_server.py`: a working SFTP server"), "{}", told(&with));
        assert_eq!(files(&with, GIVEN).keys().collect::<Vec<_>>(), ["given/sftp_server.py"]);
        assert!(files(&without, GIVEN).is_empty() && !told(&without).contains("sftp"));
        let outside = explained(&with, "made/");
        assert!(outside.contains("## `made/sftp_server.py`") && outside.contains("serve(8922, "), "{outside}");
        assert!(!outside.contains("import paramiko") && explained(&without, "made/").is_empty(), "{outside}");
        let site = row("The site shows its certificate, who issued it, and until when it is valid");
        assert!(told(&site).contains("- `given/acme_server.py`: a certificate authority that"), "{}", told(&site));
        assert_eq!(files(&site, "made/").keys().collect::<Vec<_>>(), ["made/acme_server.py"]);
    }

    /// Runs the `test` of a ready program beside it.
    async fn does_what_it_says(ready: &Ready, test: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ready.file), ready.text).unwrap();
        std::fs::write(dir.path().join("a_test.py"), test).unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let ran = tokio::process::Command::new(python).arg("a_test.py").current_dir(dir.path()).output().await.unwrap();
        assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    }

    #[tokio::test]
    #[ignore = "needs python3-paramiko and the program sftp"]
    async fn the_sftp_server_does_what_it_says() {
        does_what_it_says(&ALL[0], include_str!("testdata/sftp_server_test.py")).await;
    }

    #[tokio::test]
    #[ignore = "needs the program openssl"]
    async fn the_certificate_authority_does_what_it_says() {
        does_what_it_says(&ALL[1], include_str!("testdata/acme_server_test.py")).await;
    }
}
