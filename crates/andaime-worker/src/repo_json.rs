//! Merges in which git leaves JSON files in conflict: the worker merges those by key itself (see
//! [`json_merge`]).
//!
//! It does so on the versions git keeps in the index while a merge is not done, and between git's own
//! commands. It is no merge driver, for that is a program that git's configuration names, and nothing
//! there may start one. What it makes goes into the repository, the index and the work tree through git
//! too: the worker itself writes nothing where an agent may have put a link.

use super::git::{Checkout, Git, Out, arg};
use super::git_dir::MAX_CONFIG;
use super::left_out::{OWN, is_own};
use super::stream::Read;
use crate::json_merge;
use std::collections::BTreeMap;
use std::process::Stdio;
use tokio::io::AsyncWriteExt as _;

/// The largest JSON file that is merged by key. The lock file of a large project has about half of it.
const MAX_JSON: usize = 2 << 20;

/// How a merge ended.
pub(super) enum Merged {
    /// It is committed, or there was nothing to merge.
    Done,
    /// These files are in conflict, and the merge is still in progress.
    Conflicts(Vec<String>),
    /// Git did not merge for another reason, which it says here.
    Failed(String),
}

/// A file in conflict: the versions of it that there are, each with its mode and its blob.
#[derive(Debug, Default, PartialEq, Eq)]
struct Versions<'a> {
    base: Option<(&'a str, &'a str)>,
    ours: Option<(&'a str, &'a str)>,
    theirs: Option<(&'a str, &'a str)>,
}

/// The files in conflict that `git ls-files --unmerged -z` lists, each entry
/// `<mode> <blob> <stage>\t<path>`.
fn in_conflict(listed: &str) -> BTreeMap<&str, Versions<'_>> {
    let mut files: BTreeMap<&str, Versions<'_>> = BTreeMap::new();
    // An entry without its end is one that was cut.
    for entry in listed.split_inclusive('\0').filter_map(|entry| entry.strip_suffix('\0')) {
        let Some((about, path)) = entry.split_once('\t') else { continue };
        let mut about = about.split(' ');
        let (Some(mode), Some(blob), Some(stage)) = (about.next(), about.next(), about.next()) else { continue };
        let file = files.entry(path).or_default();
        match stage {
            "1" => file.base = Some((mode, blob)),
            "2" => file.ours = Some((mode, blob)),
            "3" => file.theirs = Some((mode, blob)),
            _ => {}
        }
    }
    files
}

impl Git<'_> {
    /// Runs `git merge` with `args`, and merges the JSON files by key that git could not merge. What the machine
    /// laid for an agent leaves the branch instead of being merged. When nothing is left in conflict then, the
    /// merge is committed as git would have done it.
    pub(super) async fn merge_with(&self, co: &Checkout, args: &[&str]) -> Result<Merged, String> {
        // In a merge of before that is not done yet the files may hold what an agent made of them.
        let under_way = co.git.join("MERGE_HEAD").exists();
        let args: Vec<&str> = std::iter::once("merge").chain(args.iter().copied()).collect();
        let out = self.run(co, &args, "andaime").await?;
        if out.ok {
            return Ok(Merged::Done);
        }
        let conflicts = self.conflicts(co).await?;
        if conflicts.is_empty() {
            return Ok(Merged::Failed(out.stderr.trim().to_owned()));
        }
        if under_way {
            return Ok(Merged::Conflicts(conflicts));
        }
        if conflicts.iter().any(|path| is_own(path)) {
            let own = format!(":(top,literal){OWN}");
            self.ok(co, &["rm", "-r", "--force", "--quiet", "--ignore-unmatch", "--", &own]).await?;
        }
        let solved = self.solve_json(co).await?;
        let left = self.conflicts(co).await?;
        if !left.is_empty() {
            return Ok(Merged::Conflicts(left));
        }
        tracing::info!(dir = %co.work.display(), files = %solved.join(", "), "merged by key what git could not merge");
        // Git's own message is there. It names the conflicts too, in lines that `strip` takes out.
        let commit = ["commit", "--quiet", "--no-verify", "--no-edit", "--cleanup=strip"];
        self.run(co, &commit, "andaime").await?.into_result("commit")?;
        Ok(Merged::Done)
    }

    /// Merges by key what can be merged so in a merge that is in progress. Returns these files.
    async fn solve_json(&self, co: &Checkout) -> Result<Vec<String>, String> {
        let listed = self.run_keeping(co, &["ls-files", "--unmerged", "-z"], "", MAX_CONFIG).await?;
        let listed = listed.into_result("ls-files")?;
        let mut solved = Vec::new();
        for (path, versions) in in_conflict(&listed) {
            let Versions { base, ours: Some((mode, ours)), theirs: Some((other, theirs)) } = versions else { continue };
            // A link is a file too, whose text is where it leads.
            if !path.ends_with(".json") || mode != other || !mode.starts_with("100") {
                continue;
            }
            let base = match base {
                Some((_, blob)) => match self.json_text(co, blob).await? {
                    Some(text) => Some(text),
                    None => continue,
                },
                None => None,
            };
            let Some(ours) = self.json_text(co, ours).await? else { continue };
            let Some(theirs) = self.json_text(co, theirs).await? else { continue };
            let Some(text) = json_merge::merge(base.as_deref(), &ours, &theirs) else { continue };
            let blob = self.store_text(co, text).await?;
            // This one entry takes the place of the versions, and the file is written from it.
            self.ok(co, &["update-index", "--cacheinfo", &format!("{mode},{blob},{path}")]).await?;
            self.ok(co, &["checkout-index", "--force", "--index", "--", path]).await?;
            solved.push(path.to_owned());
        }
        Ok(solved)
    }

    /// The text of a blob; `None` when it is too large, or not text through and through.
    async fn json_text(&self, co: &Checkout, blob: &str) -> Result<Option<String>, String> {
        let shown = self.run_reading(co, &["cat-file", "blob", blob], "", MAX_JSON + 1, Read::Head).await?;
        let text = shown.into_result("cat-file")?;
        // Bytes that are no text were read as this character.
        Ok((text.len() <= MAX_JSON && !text.contains(char::REPLACEMENT_CHARACTER)).then_some(text))
    }

    /// Stores `text` as a blob, as it is, and returns its name.
    async fn store_text(&self, co: &Checkout, text: String) -> Result<String, String> {
        let failed = |e: std::io::Error| format!("git hash-object failed to run: {e}");
        let mut cmd = self.command(&co.work, "");
        cmd.arg(format!("--git-dir={}", arg(&co.git)))
            .args(["hash-object", "-w", "--no-filters", "--stdin"])
            .stdin(Stdio::piped());
        let mut child = cmd.spawn().map_err(failed)?;
        let mut stdin = child.stdin.take().ok_or("git's input could not be written")?;
        // It answers with one line once it has read everything, so neither waits for the other.
        let done = async move {
            stdin.write_all(text.as_bytes()).await?;
            drop(stdin);
            child.wait_with_output().await
        };
        let out = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return Err("cancelled".into()),
            out = done => out.map_err(failed)?,
        };
        let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let out = Out { ok: out.status.success(), stdout: said(&out.stdout), stderr: said(&out.stderr) };
        Ok(out.into_result("hash-object")?.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{checkout, commit, local, merge};
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn the_versions_of_a_file_are_read_by_their_stage() {
        let listed = "100644 aa 1\ta b.json\u{0}100644 bb 2\ta b.json\u{0}100755 cc 3\ta b.json\u{0}\
                      100644 dd 2\tn\u{e3}o.json\u{0}100644 ee 3\tcut.js";
        let files = in_conflict(listed);
        assert_eq!(files.keys().copied().collect::<Vec<_>>(), ["a b.json", "n\u{e3}o.json"]);
        let all =
            Versions { base: Some(("100644", "aa")), ours: Some(("100644", "bb")), theirs: Some(("100755", "cc")) };
        assert_eq!(files["a b.json"], all);
        assert_eq!(files["n\u{e3}o.json"], Versions { ours: Some(("100644", "dd")), ..Versions::default() });
    }

    const EN: &str = "messages/n\u{e3}o, en.json";

    fn texts(more: &[&str]) -> String {
        let lines: String = more.iter().map(|key| format!(",\n  \"{key}\": \"caf\\u00e9 {key}\"")).collect();
        format!("{{\n  \"home\": \"In\u{ed}cio\"{lines}\n}}\n")
    }

    /// A world whose main has texts, and branches that each add a key of theirs at the same place.
    async fn world(branches: &[&str]) -> local::World {
        let w = local::world();
        w.call(checkout("m/T-0", "task/T-0")).await;
        std::fs::create_dir_all(w.ctx.cwd.join("m/T-0/messages")).unwrap();
        w.write(&format!("m/T-0/{EN}"), &texts(&[]));
        w.write("m/T-0/tsconfig.json", "{\n  // for people\n  \"strict\": true\n}\n");
        let first = w.call(commit("m/T-0", "task/T-0", "texts")).await;
        w.set_main(first["commit"].as_str().unwrap());
        for name in branches {
            let (dir, branch) = (format!("a/{name}"), format!("task/{name}"));
            w.call(checkout(&dir, &branch)).await;
            w.write(&format!("{dir}/{EN}"), &texts(&[name]));
            w.call(commit(&dir, &branch, name)).await;
        }
        w
    }

    fn onto(branch: &str, into: &str, gate: &str) -> Value {
        let mut input = merge(branch, gate);
        input["into"] = json!(into);
        input
    }

    #[tokio::test]
    async fn the_gate_merges_texts_added_at_the_same_place_one_after_the_other() {
        let w = world(&["T-1", "T-2", "T-3"]).await;
        // As the members of a batch: each onto the step before.
        let mut into = "main".to_owned();
        for n in 1..=3 {
            let (branch, gate) = (format!("task/T-{n}"), format!("gate/b.1.{n}"));
            let before = w.remote_rev(&into);
            let out = w.call(onto(&branch, &into, &gate)).await;
            assert_eq!((&out["merged"], &out["clean"], &out["conflicts"]), (&json!(true), &json!(true), &json!([])));
            let parents = local::git(&w.remote, &["log", "-1", "--format=%P", &gate]);
            assert_eq!(parents, format!("{before} {}", w.remote_rev(&branch)), "a merge like any other");
            let said = local::git(&w.remote, &["log", "-1", "--format=%an: %B", &gate]);
            assert_eq!(said, format!("andaime: Merge {branch}"), "without the list of conflicts");
            into = gate;
        }
        let shown = local::git(&w.remote, &["show", &format!("{into}:{EN}")]);
        assert_eq!(format!("{shown}\n"), texts(&["T-3", "T-2", "T-1"]));
        let written = std::fs::read_to_string(w.ctx.cwd.join("gate/demo").join(EN)).unwrap();
        assert_eq!(written, texts(&["T-3", "T-2", "T-1"]));
    }

    #[tokio::test]
    async fn only_what_is_really_in_conflict_is_named_and_left_to_the_agent() {
        let w = world(&["T-1", "T-2"]).await;
        for name in ["T-1", "T-2"] {
            let dir = format!("a/{name}");
            w.write(&format!("{dir}/app.py"), &format!("print('{name}')\n"));
            w.write(&format!("{dir}/tsconfig.json"), &format!("{{\n  // for {name}\n  \"strict\": true\n}}\n"));
            w.call(commit(&dir, &format!("task/{name}"), name)).await;
        }
        let first = w.call(merge("task/T-1", "gate/T-1.1")).await;
        w.set_main(first["commit"].as_str().unwrap());
        let left = json!(["app.py", "tsconfig.json"]);
        let out = w.call(merge("task/T-2", "gate/T-2.1")).await;
        assert_eq!((&out["merged"], &out["conflicts"]), (&json!(false), &left));

        // In the agent's checkout the texts are done, and the merge waits for the rest.
        let sync = json!({"action": "sync", "dir": "a/T-2", "base": "main"});
        assert_eq!(w.call(sync.clone()).await["conflicts"], left);
        let read = |file: &str| std::fs::read_to_string(w.ctx.cwd.join("a/T-2").join(file)).unwrap();
        assert_eq!(read(EN), texts(&["T-1", "T-2"]));
        assert!(read("app.py").contains("<<<<<<<") && read("tsconfig.json").contains("<<<<<<<"));
        // What the agent made of them stays when it is asked for again.
        w.write("a/T-2/tsconfig.json", "{\n  \"strict\": true\n}\n");
        assert_eq!(w.call(sync).await["conflicts"], left);
        assert_eq!(read("tsconfig.json"), "{\n  \"strict\": true\n}\n");
        w.write("a/T-2/app.py", "print('both')\n");
        w.call(commit("a/T-2", "task/T-2", "Merge main")).await;
        assert_eq!(w.call(merge("task/T-2", "gate/T-2.1")).await["merged"], true);
    }

    #[tokio::test]
    async fn an_agents_branch_takes_main_and_what_was_pushed_elsewhere() {
        let w = world(&["T-1", "T-2"]).await;
        let first = w.call(merge("task/T-1", "gate/T-1.1")).await;
        w.set_main(first["commit"].as_str().unwrap());
        let out = w.call(json!({"action": "sync", "dir": "a/T-2", "base": "main"})).await;
        assert_eq!((&out["merged"], &out["clean"]), (&json!(true), &json!(true)), "{out}");
        let read = |dir: &str| std::fs::read_to_string(w.ctx.cwd.join(dir).join(EN)).unwrap();
        assert_eq!(read("a/T-2"), texts(&["T-1", "T-2"]));

        // Two checkouts of one branch: the second push finds the first one there.
        w.call(checkout("b/T-1", "task/T-1")).await;
        w.write(&format!("a/T-1/{EN}"), &texts(&["T-1", "here"]));
        w.call(commit("a/T-1", "task/T-1", "here")).await;
        w.write(&format!("b/T-1/{EN}"), &texts(&["T-1", "there"]));
        let out = w.call(commit("b/T-1", "task/T-1", "there")).await;
        assert_eq!(out["merged_remote"], true, "{out}");
        assert_eq!(read("b/T-1"), texts(&["T-1", "here", "there"]));
        // And one that has a commit it did not push catches up.
        let a = w.ctx.cwd.join("a/T-1");
        w.write(&format!("a/T-1/{EN}"), &texts(&["T-1", "here", "last"]));
        local::git(&a, &["commit", "--quiet", "-am", "not pushed"]);
        assert_eq!(w.call(checkout("a/T-1", "task/T-1")).await["pushed"], "merged");
        assert_eq!(read("a/T-1"), texts(&["T-1", "here", "there", "last"]));
    }
}
