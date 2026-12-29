//! No secret gets into a message.

use super::*;
use crate::config::providers::ProviderSection;

#[test]
fn env_files_are_parsed_without_leaking_lines() {
    let vars = parse_env_file("# comment\n\nA=1\nexport B = \"two words\"\nC='x'\nD=\n").unwrap();
    assert_eq!(vars["A"], "1");
    assert_eq!(vars["B"], "two words");
    assert_eq!(vars["C"], "x");
    assert_eq!(vars["D"], "");
    let e = parse_env_file("OK=1\nsecret-value-here").unwrap_err().to_string();
    assert!(e.contains("line 2") && !e.contains("secret-value-here"), "{e}");
    assert!(parse_env_file("lower=1").is_err());
    assert!(parse_env_file("1A=1").is_err());
}

#[test]
fn env_lookups_prefer_the_file_and_skip_blanks() {
    let env = Env::new(parse_env_file("URL=https://from-file\nBLANK=  ").unwrap());
    assert_eq!(env.get("URL").as_deref(), Some("https://from-file"));
    assert_eq!(env.get("BLANK"), None);
    assert!(!format!("{env:?}").contains("from-file"));
    let p = ProviderSection { base_url_env: Some("URL".into()), ..ProviderSection::default() };
    assert_eq!(p.base_url(&env).as_deref(), Some("https://from-file"));
}
