//! Services with a hidden key: what a call gets to use one, and where the worker hands its
//! requests on. The key itself never travels: the controller adds it to each request.

use serde::{Deserialize, Serialize};

/// Where the worker port takes the requests of calls to a service:
/// `{SERVICE_PATH}/<token>/<service>/<path>`. Only enrolled workers may use it.
pub const SERVICE_PATH: &str = "/v1/service";

/// Below a service's address, the caller's place on it: this is answered by the controller and
/// never reaches the service.
pub const PLACE_PATH: &str = ".place";
/// Below the address of a service: a program that does the usual with it.
pub const HELPER_PATH: &str = ".helper";

/// The longest token of a call: the longest exec id, a dot, and its code.
pub const SERVICE_TOKEN_MAX: usize = 192;

/// What a call may use: its token, and the variables that hold the services' addresses. The
/// worker makes the addresses, because only it knows where its relay listens.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceAccess {
    /// Good for this one call, for as long as it is open.
    pub token: String,
    pub vars: Vec<ServiceVar>,
}

/// One service of the call's project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceVar {
    /// The variable that holds its address, such as `TEST_PROXMOX_URL`.
    pub env: String,
    /// Its name in the controller's configuration.
    pub service: String,
}

impl std::fmt::Debug for ServiceAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceAccess").field("vars", &self.vars).finish_non_exhaustive()
    }
}

impl ServiceAccess {
    /// The address of `service` on a relay at `base`, such as `http://172.17.0.1:7311`.
    #[must_use]
    pub fn address(&self, base: &str, service: &str) -> String {
        format!("{base}/{}/{service}", self.token)
    }

    /// The part of the token that must not be kept anywhere: its code. The rest is the call's id.
    #[must_use]
    pub fn secret(&self) -> &str {
        self.token.rsplit_once('.').map_or(self.token.as_str(), |(_, code)| code)
    }
}

/// Whether `s` may be a call's token: an exec id, a dot and the code of it. It never means anything
/// else in a path, as `..` would.
#[must_use]
pub fn is_service_token(s: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    let parts = s.rsplit_once('.').is_some_and(|(id, code)| !id.is_empty() && !code.is_empty());
    parts && s.len() <= SERVICE_TOKEN_MAX && s.bytes().all(word) && !s.starts_with('.')
}

/// Whether `s` may name a service: 1 to 32 lowercase letters, digits and `-`.
#[must_use]
pub fn is_service_name(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `name` may hold a service's address: a variable name in capitals that means nothing to
/// the shell, to the programs it starts or to Andaime itself. A call's variables are set for the
/// program that runs its command, so `PATH` or `DOCKER_HOST` would change what that program does.
#[must_use]
pub fn is_service_env(name: &str) -> bool {
    const TAKEN: &[&str] = &[
        "ALL_PROXY",
        "BASH_ENV",
        "CDPATH",
        "ENV",
        "GLOBIGNORE",
        "HOME",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "IFS",
        "LANG",
        "LANGUAGE",
        "LOGNAME",
        "NO_PROXY",
        "OLDPWD",
        "PATH",
        "PWD",
        "SHELL",
        "SHELLOPTS",
        "TERM",
        "TMPDIR",
        "USER",
    ];
    const PREFIXES: &[&str] = &["ANDAIME_", "BASH_", "DOCKER_", "DYLD_", "GIT_", "LC_", "LD_"];
    (1..=64).contains(&name.len())
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !TAKEN.contains(&name)
        && !PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_names_the_call_and_the_service_and_debug_hides_the_token() {
        let access = ServiceAccess {
            token: "builder-01.1.2.0.c29tZWNvZGU".into(),
            vars: vec![ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }],
        };
        let address = access.address("http://172.17.0.1:7311", "api");
        assert_eq!(address, "http://172.17.0.1:7311/builder-01.1.2.0.c29tZWNvZGU/api");
        assert_eq!(access.secret(), "c29tZWNvZGU");
        let shown = format!("{access:?}");
        assert!(shown.contains("TEST_API_URL") && !shown.contains("c29tZWNvZGU"), "{shown}");
    }

    #[test]
    fn tokens_and_names_are_plain_words() {
        assert!(is_service_token("builder-01.1.2.0.ab_C-9"));
        for bad in ["", "a/b", "a b", "a%2e", "é", &"x".repeat(SERVICE_TOKEN_MAX + 1)] {
            assert!(!is_service_token(bad), "{bad}");
        }
        assert!(is_service_name("proxmox-2"));
        for bad in ["", "Proxmox", ".place", "a_b", &"x".repeat(33)] {
            assert!(!is_service_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_variable_that_means_something_already_is_refused() {
        assert!(is_service_env("TEST_PROXMOX_URL") && is_service_env("API2"));
        for bad in ["", "2API", "api_url", "PATH", "HTTP_PROXY", "LD_PRELOAD", "DOCKER_HOST", "GIT_DIR", "A-B", "A=B"] {
            assert!(!is_service_env(bad), "{bad}");
        }
    }
}
