//! Whether a change tells people to fetch something from an address that the owner never named.
//!
//! Seen live: the install commands of three projects led to domains and GitHub names the agents had made up. Some
//! of them belonged to strangers, and the others could be had by anybody, who would then decide what runs on the
//! machine of each reader.

use std::fmt::Write as _;

/// What fetches, and often runs what it gets.
const FETCHES: [&str; 10] = [
    "curl ",
    "wget ",
    "git clone",
    "pip install",
    "docker pull",
    "docker run",
    "npx ",
    "irm ",
    "iwr ",
    "add-apt-repository",
];
/// Where an address begins.
const BEGINS: [&str; 5] = ["https://", "http://", "ghcr.io/", "docker.io/", "quay.io/"];
/// Hosts with room for everybody: the name behind them says whose it is.
const SHARED: [&str; 7] =
    ["github.com", "raw.githubusercontent.com", "gitlab.com", "codeberg.org", "ghcr.io", "docker.io", "quay.io"];
/// The endings of names nobody can have.
pub(in crate::run) const RESERVED: [&str; 4] = [".example", ".test", ".invalid", ".localhost"];
/// The endings of names inside a network.
const INSIDE: [&str; 2] = [".local", ".internal"];
/// So many are named to the auditor.
const SHOWN: usize = 6;

/// What the auditor of `patch` is asked beside the rest: about the addresses it tells people to fetch from which
/// `brief`, the owner's own words, does not name. `None` if there are none.
pub(super) fn question(patch: &str, brief: &str) -> Option<String> {
    let brief = brief.to_lowercase();
    let mut unnamed: Vec<String> = addresses(patch).into_iter().filter(|a| !brief.contains(a.as_str())).collect();
    let more = unnamed.len().saturating_sub(SHOWN);
    unnamed.truncate(SHOWN);
    if unnamed.is_empty() {
        return None;
    }
    let mut list = format!("`{}`", unnamed.join("`, `"));
    if more > 0 {
        let _ = write!(list, " and {more} more");
    }
    Some(format!(
        "## Where it sends people\n\nThis change tells people or machines to fetch something from {list}. The owner's brief names \
         none of these. An address of somebody else's known software is fine if it is the right one. One that is meant \
         to be this project's own was made up: a stranger has it, or anybody can get it and decide what runs on the \
         machine of each reader. Then send the change back, and say that the address has to be a setting, or a \
         placeholder below `example.com`, until the owner names one.\n\n"
    ))
}

/// The addresses that the lines `patch` adds fetch from, each once: a host, with the name behind it where many
/// share the host. Tests are left out, whose addresses nobody follows.
fn addresses(patch: &str) -> Vec<String> {
    let (mut found, mut test) = (Vec::new(), false);
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            test = path.split('/').skip(1).any(|part| part.starts_with("test") || part.contains(".test."));
        } else if !test && line.starts_with('+') && FETCHES.iter().any(|what| line.contains(what)) {
            for address in in_line(&line.to_lowercase()) {
                if !found.contains(&address) {
                    found.push(address);
                }
            }
        }
    }
    found
}

/// The addresses in `line`, which is in small letters.
fn in_line(line: &str) -> Vec<String> {
    let words = line.split(|c: char| c.is_whitespace() || "\"'`()<>|,;".contains(c));
    words.filter_map(address).collect()
}

/// The host that `word` leads to, with the name behind it on a shared one, if anybody could have it.
fn address(word: &str) -> Option<String> {
    let from = BEGINS.iter().filter_map(|begin| word.find(begin)).min()?;
    let rest = word.get(from..)?;
    let rest = rest.strip_prefix("https://").or_else(|| rest.strip_prefix("http://")).unwrap_or(rest);
    let mut parts = rest.split(['/', '?', '#']);
    let host = parts.next()?;
    let name = host.rsplit_once('@').map_or(host, |(_, name)| name);
    let name = name.split(':').next()?.trim_end_matches('.');
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    let (_, ending) = name.rsplit_once('.')?;
    // An address of numbers is nobody's name, and a setting stands for what the reader has.
    if !plain || ending.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let example = name.split('.').any(|part| part == "example");
    if example || RESERVED.iter().chain(&INSIDE).any(|end| name.ends_with(end)) {
        return None;
    }
    let Some(shared) = SHARED.iter().find(|shared| name == **shared) else { return Some(name.to_owned()) };
    let whose = parts.next().filter(|whose| !whose.is_empty() && !whose.contains(['$', '{', '[']))?;
    Some(format!("{shared}/{whose}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adds(path: &str, line: &str) -> String {
        format!("diff --git a/{path} b/{path}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+{line}\n")
    }

    #[test]
    fn an_address_the_owner_did_not_name_is_asked_about() {
        let readme = adds("README.md", "    curl -fsSL https://get.panelito.sh/install | sudo bash");
        let asked = question(&readme, "A hosting panel. Installs with one command.").unwrap();
        assert!(asked.contains("from `get.panelito.sh`.") && asked.contains("example.com"), "{asked}");
        assert_eq!(question(&readme, "It installs from https://Get.Panelito.sh/."), None, "the owner's own words");

        let clone = adds("docs/install.md", "git clone https://github.com/Andaime/arcade.git && cd arcade");
        assert!(question(&clone, "").unwrap().contains("`github.com/andaime`"));
        assert!(question(&clone, "It lies at github.com/kai/arcade").is_some(), "another name on the same host");
        let image = adds("deploy/run.sh", "docker run -d ghcr.io/arcadia/panel:latest");
        assert!(question(&image, "").unwrap().contains("`ghcr.io/arcadia`"));
    }

    #[test]
    fn what_nobody_can_follow_to_a_stranger_is_not() {
        for line in [
            "curl http://localhost:8080/health",
            "curl https://127.0.0.1:7300/x and http://10.0.0.4/y",
            "curl https://panel.example.com/a https://example.org/b https://shop.test/c",
            "curl \"$BASE_URL/x\" \"https://$HOST/y\" https://<your-host>/z",
            "git clone https://github.com/<you>/panel",
            "git clone https://github.com/$OWNER/panel",
            "See https://nginx.org/en/docs/ for more.",
        ] {
            assert_eq!(question(&adds("README.md", line), ""), None, "{line}");
        }
        assert_eq!(question(&adds("tests/install_test.py", "curl https://get.made-up.dev"), ""), None);
        let gone = adds("README.md", "x") + "-curl https://get.made-up.dev | sh\n";
        assert_eq!(question(&gone, ""), None, "it is taken out");
    }

    #[test]
    fn a_long_list_is_cut_and_each_is_named_once() {
        let lines: String =
            (0..9).map(|n| adds("a.sh", &format!("wget https://m{n}.dev/a https://m{n}.dev/b"))).collect();
        let asked = question(&lines, "").unwrap();
        assert!(asked.contains("`m5.dev` and 3 more.") && !asked.contains("m6.dev"), "{asked}");
        assert_eq!(asked.matches("m0.dev").count(), 1);
    }
}
