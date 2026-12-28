use super::super::declare::Place;
use super::*;
use std::collections::BTreeSet;

fn request(tool: &str, version: &str) -> ToolRequest {
    ToolRequest {
        tool: tool.into(),
        version: version.into(),
        components: BTreeSet::new(),
        targets: BTreeSet::new(),
        place: Place { file: "mise.toml", line: 2 },
    }
}

fn answer(tool: &str, version: &str, printed: &str) -> Result<Vec<String>, Unready> {
    answers(printed, &[&request(tool, version)])
}

#[test]
fn each_answer_goes_to_its_request() {
    let (node, java) = (request("node", "22"), request("java", "21"));
    let printed = "ok\tnode\t22.12.0\nok\tjava\t21.0.13.1+2.0.LTS\n";
    assert_eq!(answers(printed, &[&node, &java]).unwrap(), ["22.12.0", "21.0.13.1+2.0.LTS"]);
    // An answer cut short, out of order or strange is no answer, and nobody's mistake.
    for printed in ["ok\tnode\t22.12.0\n", "ok\tjava\t21\nok\tnode\t22\n", "", "ok\tnode\t../../x\nok\tjava\t21\n"] {
        assert!(matches!(answers(printed, &[&node, &java]), Err(Unready::Unavailable(_))), "{printed:?}");
    }
}

#[test]
fn a_wrong_version_says_where_it_is_and_what_there_is() {
    let Err(Unready::Invalid(said)) =
        answer("node", "22.99.0", "missing\tnode\t18.1.0 20.1.0 22.1.0 22.2.0 23.0.0 24.0.0-rc.1 \n")
    else {
        panic!("not the author's mistake?")
    };
    assert_eq!(
        said,
        "mise.toml, line 2: there is no version `22.99.0` of `node`; there are, among others, 22.2.0, 22.1.0"
    );
    let Err(Unready::Invalid(said)) = answer("node", "99", "missing\tnode\t1.0.0 20.1.0 22.1.0\n") else { panic!() };
    assert!(said.ends_with("there are, among others, 22.1.0, 20.1.0, 1.0.0"), "{said}");
}

#[test]
fn a_wrong_tool_says_what_it_could_have_been() {
    let registry = "unknown\tnod\tnode go python nodemon terraform nx \n";
    let Err(Unready::Invalid(said)) = answer("nod", "1", registry) else { panic!() };
    assert!(said.contains("no tool `nod` in mise's registry; did you mean `node` or `nodemon`?"), "{said}");
    let Err(Unready::Invalid(said)) = answer("teraform", "1", registry) else { panic!() };
    assert!(said.contains("did you mean `terraform`?"), "{said}");
    let Err(Unready::Invalid(said)) = answer("imagemagick", "1", registry) else { panic!() };
    assert!(said.contains("name its package in an `Aptfile`"), "{said}");
    let Err(Unready::Invalid(said)) = answer("kotlin", "2", "unsupported\tkotlin\t\n") else { panic!() };
    assert!(said.contains("mise.toml, line 2: `kotlin` cannot be installed as a tool here"), "{said}");
}

#[test]
fn a_network_that_fails_is_nobodys_mistake() {
    let Err(Unready::Unavailable(said)) = answer("node", "22", "failed\tnode\tmise ERROR dns error\n") else {
        panic!()
    };
    assert_eq!(said, "the versions of `node` could not be found out: mise ERROR dns error");
}

#[test]
fn what_no_list_has_is_settled_without_asking() {
    let version = |tool: &str, version: &str| settled_already(&request(tool, version)).map(|w| w.map(|w| w.version));
    assert_eq!(version("yarn", "1.22.19").unwrap().as_deref(), Some("1.22.19"));
    assert_eq!(version("yarn", "1").unwrap().as_deref(), Some("1.22.22"));
    let said = version("yarn", "1.22.2").unwrap_err().to_string();
    assert!(said.contains("no version `1.22.2` of `yarn`; there are, among others, 1.22.22, 1.22.21"), "{said}");
    assert_eq!(version("yarn", "4.5.0").unwrap(), None);
    assert_eq!(version("rust", "nightly-2024-11-01").unwrap().as_deref(), Some("nightly-2024-11-01"));
    assert_eq!(version("rust", "beta").unwrap().as_deref(), Some("beta"));
    for asked in ["nightly-x", "nightly-2024-11-0x", "1.83", "stable"] {
        assert_eq!(version("rust", asked).unwrap(), None, "{asked}");
    }
    assert_eq!(asked_version(&request("rust", "stable")), "latest");
    assert_eq!(asked_version(&request("node", "stable")), "stable");
}

#[test]
fn a_tools_paths_and_variables_stay_its_own() {
    let home = "/opt/andaime/tools/java@21";
    let printed = format!(
        "bin\t{home}/installs/java/21/bin\nbin\t/usr/local/evil\nbin\t{home}/../node@22/bin\nbin\t{home}2/bin\nbin\t{home}\n\
         noise\nenv\t{{\"JAVA_HOME\": \"{home}/installs/java/21\", \"PATH\": \"/evil\", \"LD_PRELOAD\": \"/evil.so\", \
         \"BASH_ENV\": \"/evil\", \"lower\": \"x\", \"N\": 1, \"BAD\": \"a\\nb\"}}\n"
    );
    let (path, env) = found(&printed, home);
    assert_eq!(path, [format!("{home}/installs/java/21/bin"), home.to_owned()]);
    assert_eq!(env, BTreeMap::from([("JAVA_HOME".to_owned(), format!("{home}/installs/java/21"))]));
}

#[test]
fn a_download_that_does_not_exist_is_told_from_a_network_that_fails() {
    assert!(never_works("mise ERROR HTTP status client error (404 Not Found) for url (https://…)"));
    assert!(never_works("no precompiled ruby found for 1.9.3"));
    assert!(!never_works("error sending request: dns error"));
    assert!(!never_works("HTTP status server error (503 Service Unavailable)"));
    assert!(!never_works("No space left on device"));
}

#[test]
fn letters_apart() {
    for (a, b, apart) in
        [("node", "node", 0), ("nod", "node", 1), ("", "abc", 3), ("teraform", "terraform", 1), ("go", "java", 4)]
    {
        assert_eq!(distance(a, b), apart, "{a} {b}");
    }
}
