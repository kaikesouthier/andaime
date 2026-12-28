//! A service's key: read when it is used, and known in every form a service could repeat it in.

use super::settings::{KeySource, parse_header_name};
use crate::config::Env;
use andaime_core::Mask;
use axum::http::{HeaderName, HeaderValue};

/// The shortest key taken: a shorter one would be found in answers by chance.
const MIN_KEY: usize = 8;
/// What stands behind the last `=` of a key is masked by itself from this length on: the secret of
/// `user@realm!name=secret`. A shorter one is a word.
const MIN_PART: usize = 16;

/// The key's header, ready to be sent.
pub(super) struct Key {
    pub(super) name: HeaderName,
    pub(super) value: HeaderValue,
    /// Takes the key out of what the service answers.
    pub(super) mask: Mask,
}

impl KeySource {
    /// Reads the key.
    ///
    /// # Errors
    /// Why there is none, for the owner. It never repeats what was read.
    pub(super) async fn read(&self, env: &Env) -> Result<Key, String> {
        match self {
            Self::File(path) => {
                let text = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|e| format!("header_file {} cannot be read: {e}", path.display()))?;
                let wrong = || format!("header_file {} must hold one line, `Name: value`", path.display());
                let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
                let (Some(line), None) = (lines.next(), lines.next()) else { return Err(wrong()) };
                let (name, value) = line.split_once(':').ok_or_else(wrong)?;
                // A name that is none could be the key itself, so it is not repeated.
                let name = parse_header_name(name).map_err(|_| wrong())?;
                Key::new(name, value.trim(), None).map_err(|e| format!("header_file {}: {e}", path.display()))
            }
            Self::Env { header, var, prefix } => {
                let key = env.get(var).ok_or_else(|| format!("the environment variable {var} is not set"))?;
                let key = key.trim();
                Key::new(header.clone(), &format!("{prefix}{key}"), Some(key)).map_err(|e| format!("{var}: {e}"))
            }
        }
    }
}

impl Key {
    /// The header `name: value`; `bare` is the key alone where it is known.
    fn new(name: HeaderName, value: &str, bare: Option<&str>) -> Result<Self, &'static str> {
        let header = HeaderValue::from_str(value).map_err(|_| "the key has characters no header can hold")?;
        // `Bearer key`: what comes after the scheme is the key.
        let bare = bare.unwrap_or_else(|| value.rsplit_once(' ').map_or(value, |(_, key)| key));
        if bare.len() < MIN_KEY {
            return Err("the key is too short to be one");
        }
        let part = value.rsplit_once('=').map(|(_, part)| part).filter(|p| p.len() >= MIN_PART);
        let forms = [Some(value), Some(bare), part].into_iter().flatten().flat_map(written);
        Ok(Self { name, value: header, mask: Mask::new(forms) })
    }
}

/// `secret` as it stands in a text, in JSON and in a URL.
fn written(secret: &str) -> Vec<String> {
    let json = serde_json::to_string(secret).unwrap_or_default();
    let json = json.trim_matches('"').to_owned();
    let url: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
    vec![secret.to_owned(), json.replace('/', "\\/"), json, url.replace('+', "%20"), url]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    async fn from_file(text: &str) -> Result<Key, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.header");
        std::fs::write(&path, text).unwrap();
        KeySource::File(path).read(&Env::default()).await
    }

    #[tokio::test]
    async fn a_file_holds_one_header() {
        let secret = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
        let line = format!("Authorization: PVEAPIToken=tester@pve!andaime={secret}\n");
        let key = from_file(&line).await.unwrap();
        assert_eq!(key.name, "authorization");
        assert_eq!(key.value.to_str().unwrap(), format!("PVEAPIToken=tester@pve!andaime={secret}"));
        // The secret goes wherever it stands; the token's name is in every task's id and stays.
        let said = format!("UPID:pve:tester@pve!andaime: and {secret}");
        assert_eq!(key.mask.text(&said), format!("UPID:pve:tester@pve!andaime: and {}", "*".repeat(secret.len())));

        for bad in ["", "no header", "A: b\nC: d", "Host: 0123456789", "X-Key: short", "0123456789secret value: x"] {
            let said = from_file(bad).await.err().unwrap_or_else(|| panic!("{bad} is taken"));
            assert!(!said.contains("0123456789"), "{said}");
        }
        let missing = KeySource::File("/no/such/file.header".into()).read(&Env::default()).await;
        assert!(missing.err().unwrap().contains("cannot be read"));
    }

    #[tokio::test]
    async fn a_key_from_the_environment_gets_its_prefix() {
        let source = KeySource::Env {
            header: HeaderName::from_static("authorization"),
            var: "ANDAIME_TEST_SERVICE_KEY".into(),
            prefix: "Bearer ".into(),
        };
        assert!(source.read(&Env::default()).await.err().unwrap().contains("ANDAIME_TEST_SERVICE_KEY is not set"));
        let env = Env::new(HashMap::from([("ANDAIME_TEST_SERVICE_KEY".to_owned(), "ab/cd+ef\"gh".to_owned())]));
        let key = source.read(&env).await.unwrap();
        assert_eq!(key.value, "Bearer ab/cd+ef\"gh");
        // In plain text, in JSON with and without `\/`, and in a URL.
        for form in ["ab/cd+ef\"gh", r#"ab/cd+ef\"gh"#, r#"ab\/cd+ef\"gh"#, "ab%2Fcd%2Bef%22gh"] {
            let said = format!("<{form}>");
            assert_eq!(key.mask.text(&said), format!("<{}>", "*".repeat(form.len())), "{form}");
        }
    }
}
