//! What one trial leaves behind is not the fault of whoever is tried next.
//!
//! The outcomes are tried one after another in one checkout, each with new, empty data in `$RUN`: a build for
//! each of them would take hours. A product that keeps something elsewhere, beside its program or in `/tmp`,
//! hands it on from one trial to the next. Seen live: an outcome changed a price, which stayed in the folder of
//! the build, and the customer of the next one had too little credit for a server. It failed there as often as it
//! was tried, and worked on main in a new checkout, so three changes that had nothing to do with it went back.
//!
//! So an outcome that fails after others is tried in a checkout of its own before anybody is blamed
//! ([`super::kept`], [`super::round`]). If it works there, whoever repairs what works only sometimes
//! ([`super::shaky`]) hears which files stayed: such a product loses them with its next version, too.

use super::round::Site;
use crate::run::repo;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// How long the search for files may take, in seconds.
const SECS: u32 = 60;
/// More files than this in one place are only counted.
const MANY: usize = 4;
/// So many places are named.
const PLACES: usize = 20;

/// Names what was written into the checkout and the folder for temporary files since the first outcome was
/// tried: its files were kept right before it ([`super::travel`]).
const LOOK: &str = r#"T=$(dirname "$(mktemp -u)") K=$T/.andaime-files
first=$(ls -tr "$K" 2>/dev/null | head -n 1)
[ -n "$first" ] || exit 0
find . "$T" -xdev \( -name .git -o -name node_modules -o -name __pycache__ -o -name .npm -o -name .cache \
  -o -name node-compile-cache \
  -o -path "$K" -o -path "$T/tmp.*" \) -prune -o -type f -newer "$K/$first" -print 2>/dev/null | head -n 3000
"#;

/// What to say of an outcome that failed in the checkout of `site` after others and worked in a new one. `step`:
/// the call's name.
pub(super) async fn behind(site: &Site<'_>, step: &str) -> String {
    let (input, timeout) = repo::shell_input(LOOK, SECS);
    let places = match site.ask(step, "shell", input, timeout).await {
        Ok(out) if !out.is_error => places(&out.content),
        Ok(_) => Vec::new(),
        Err(error) => {
            tracing::info!(%error, "could not look what a trial left behind");
            Vec::new()
        }
    };
    said(&places)
}

/// The files `names`, a line for each, by where they lie.
fn places(names: &str) -> Vec<String> {
    let mut by: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for name in names.lines().map(str::trim) {
        let name = name.strip_prefix("./").unwrap_or(name);
        if !name.contains('/') && (name.is_empty() || name.starts_with('[')) {
            continue; // the end of the answer, no file
        }
        let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
        let parts: Vec<&str> = folder.split('/').take(if name.starts_with('/') { 3 } else { 2 }).collect();
        by.entry(parts.join("/")).or_default().push(name);
    }
    let mut lines: Vec<String> = Vec::new();
    for (folder, files) in &by {
        if files.len() > MANY {
            lines.push(format!("`{folder}`: {} files", files.len()));
        } else {
            lines.extend(files.iter().map(|name| format!("`{name}`")));
        }
    }
    // One file alone is more likely what stayed than what each start writes anew.
    lines.sort_by_key(|line| line.ends_with("files"));
    lines.truncate(PLACES);
    lines
}

fn said(places: &[String]) -> String {
    let mut s = String::from(
        "It failed in a checkout in which other outcomes had been tried before, each time, and worked in a new one. Each \
         outcome begins with new, empty data in `$RUN`. So the product keeps something elsewhere, and the next one finds \
         it there.",
    );
    if places.is_empty() {
        s.push_str(" No such file was found: look for a program that goes on after the product was stopped.");
    } else {
        s.push_str(" This was written since the first of them, and not in `$RUN`:\n");
        for place in places {
            let _ = write!(s, "\n- {place}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_alone_is_named_and_many_in_one_place_are_counted() {
        let pages: String = (1..=9).map(|n| format!("./site/dist/en/{n}.html\n")).collect();
        let names =
            format!("{pages}./panel/.next/standalone/data/prices.json\n./app.db\n/tmp/seen.json\n[exit code: 0]");
        let places = places(&names);
        assert_eq!(
            places,
            ["`app.db`", "`/tmp/seen.json`", "`panel/.next/standalone/data/prices.json`", "`site/dist`: 9 files"]
        );
        assert!(said(&places).ends_with(
            "not in `$RUN`:\n\n- `app.db`\n- `/tmp/seen.json`\n- \
             `panel/.next/standalone/data/prices.json`\n- `site/dist`: 9 files"
        ));
        assert!(said(&[]).contains("a program that goes on"));
    }
}
