//! The token of a call: its id and a code only this controller can make. Nothing about it is
//! stored, so a call that ended needs no clearing up: its token names a call that is not open.

use andaime_pki::PkiError;
use aws_lc_rs::hmac;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::path::Path;

/// The file in the data dir with the key the codes are made with.
pub const SERVICES_KEY_FILE: &str = "services.key";
/// What the code is about, so a code of this key means nothing else.
const PURPOSE: &str = "andaime service call\0";

pub(super) struct Tokens {
    key: hmac::Key,
}

impl Tokens {
    /// The key from `data_dir`, made on first use.
    pub(super) fn open(data_dir: &Path) -> Result<Self, PkiError> {
        let path = data_dir.join(SERVICES_KEY_FILE);
        let stored = andaime_pki::read_text(&path).ok().and_then(|text| hex::decode(text.trim()).ok());
        let bytes = if let Some(bytes) = stored.filter(|b| b.len() == 32) {
            bytes
        } else {
            let bytes = andaime_pki::random_bytes::<32>()?;
            andaime_pki::write_private(&path, format!("{}\n", hex::encode(bytes)).as_bytes())?;
            bytes.to_vec()
        };
        Ok(Self { key: hmac::Key::new(hmac::HMAC_SHA256, &bytes) })
    }

    /// The token of a call: its id, a dot and its code.
    pub(super) fn of(&self, exec_id: &str) -> String {
        let code = hmac::sign(&self.key, message(exec_id).as_bytes());
        format!("{exec_id}.{}", URL_SAFE_NO_PAD.encode(code))
    }

    /// The call a token is of, if this controller made it. The codes are compared in constant
    /// time.
    pub(super) fn call<'t>(&self, token: &'t str) -> Option<&'t str> {
        let (exec_id, code) = token.rsplit_once('.')?;
        let code = URL_SAFE_NO_PAD.decode(code).ok()?;
        hmac::verify(&self.key, message(exec_id).as_bytes(), &code).ok()?;
        Some(exec_id)
    }
}

fn message(exec_id: &str) -> String {
    format!("{PURPOSE}{exec_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_names_its_call_and_only_its_maker_can_make_it() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let tokens = Tokens::open(dir.path()).unwrap();
        let id = "builder-01.1.12.0";
        let token = tokens.of(id);
        assert!(andaime_proto::is_service_token(&token), "{token}");
        assert_eq!(tokens.call(&token), Some(id));
        assert_eq!(Tokens::open(dir.path()).unwrap().call(&token), Some(id), "the key is kept");
        assert_eq!(Tokens::open(other.path()).unwrap().call(&token), None, "another controller's");

        let code = token.rsplit_once('.').unwrap().1;
        let mut cut = token.clone();
        cut.pop();
        for bad in [&format!("builder-02.1.12.0.{code}"), &format!("{id}.{}", "A".repeat(43)), id, "", ".", &cut] {
            assert_eq!(tokens.call(bad), None, "{bad}");
        }
        let longest = "x".repeat(128);
        assert!(andaime_proto::is_service_token(&tokens.of(&longest)), "the longest id fits");
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        Tokens::open(dir.path()).unwrap();
        let mode = std::fs::metadata(dir.path().join(SERVICES_KEY_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
