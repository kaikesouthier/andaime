use super::*;

fn test_with(text: &str) -> Proof {
    Proof { files: [("a.py".to_owned(), text.to_owned())].into(), ..Proof::default() }
}

#[test]
fn only_a_test_that_moves_the_clock_gets_one() {
    for text in ["robot.later(days=15)", "from robot import later\n\nlater(hours=3)", "[later(minutes=1)]"] {
        assert!(is_moved(&test_with(text)), "{text}");
    }
    for text in ["raise robot.Later('no place')", "do_later(days=3)", "a day later (or two)", "sees it later"] {
        assert!(!is_moved(&test_with(text)), "{text}");
    }
}

/// In a real try: the product, a stand-in that goes on running, the test and the files agree on what time it is.
#[cfg(target_os = "linux")]
mod tried {
    use super::*;
    use crate::run::prove::script::{prove, read_proof};
    use crate::run::prove::{Recipe, Service, travel::Carry};
    use andaime_core::ToolOutput;
    use andaime_store::ProofResult;

    fn shop(name: &str, start: &str) -> Service {
        Service {
            name: name.into(),
            start: start.into(),
            ready: format!("python3 -c \"import urllib.request as u; u.urlopen('${}_URL/')\"", name.to_uppercase()),
        }
    }

    async fn tried(start: &str, test: &str) -> (ProofResult, String) {
        let port = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (site, other) = (port(), port());
        let set = |name: &str, value: String| (name.to_owned(), value);
        let recipe = Recipe {
            stand_ins: vec![shop(
                "other",
                &format!("mkdir -p \"$RUN/other\"; RUN=\"$RUN/other\" PORT={other} exec python3 \"$PROOF/shop.py\""),
            )],
            start: vec![shop("site", &start.replace("PORT", &format!("PORT={site}")))],
            env: [
                set("SITE_URL", format!("http://127.0.0.1:{site}")),
                set("OTHER_URL", format!("http://127.0.0.1:{other}")),
            ]
            .into(),
            files: [set("shop.py", include_str!("testdata/shop.py").to_owned())].into(),
            start_secs: 20,
            ..Recipe::default()
        };
        let proof = Proof { run: "python3 \"$PROOF/a.py\"".into(), secs: 60, ..test_with(test) };
        let command = prove(&recipe, &proof, &Carry { shared: true, own: true, ..Carry::default() }, "m", "s");
        let ran = tokio::process::Command::new("bash").arg("-c").arg(command).output().await.unwrap();
        let out = ToolOutput::ok(String::from_utf8_lossy(&[ran.stdout, ran.stderr].concat()));
        let seen = read_proof(&out, "m", 3).unwrap();
        (seen.result, format!("{}\n{}", seen.detail, out.content))
    }

    #[tokio::test]
    async fn fifteen_days_go_by_for_all_of_them() {
        let (result, said) = tried("PORT exec python3 \"$PROOF/shop.py\"", include_str!("testdata/shop_test.py")).await;
        assert_eq!(result, ProofResult::Green, "{said}");
    }

    /// Seen from outside it looks the same as with a Go program: the library is not in it.
    #[tokio::test]
    async fn a_program_that_the_clock_does_not_reach_is_no_fault_of_the_product() {
        let past = "PORT LD_PRELOAD= exec python3 \"$PROOF/shop.py\"";
        let (result, said) = tried(past, include_str!("testdata/shop_test.py")).await;
        assert_eq!(result, ProofResult::CouldNotAct, "{said}");
        assert!(said.contains("The clock cannot be moved for `site`"), "{said}");
    }

    #[tokio::test]
    async fn no_time_at_all_is_a_fault_of_the_test() {
        let test = "import robot\nrobot.run(lambda: robot.later(days=0))\n";
        let (result, said) = tried("PORT exec python3 \"$PROOF/shop.py\"", test).await;
        assert_eq!(result, ProofResult::Broken, "{said}");
    }
}
