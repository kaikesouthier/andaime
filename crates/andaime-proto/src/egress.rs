//! Egress profiles: what a sandbox on the `proxy` network may reach.
//!
//! A profile is a name and an allowlist. Each rule is a host and an optional port:
//!
//! - `example.com`: that name exactly;
//! - `*.example.com`: any name below `example.com`, not `example.com` itself;
//! - `192.0.2.7`, `[2001:db8::7]`: that address exactly. A name that resolves to a private
//!   address is refused (see the worker's proxy); an address the profile names is not.
//! - `:443` after any of them: that port only. Without a port a rule allows 80 and 443.
//!
//! Names are compared without regard to case and without a trailing dot. The controller sends
//! the profile with every exec of the agent ([`crate::Sandbox::egress`]); the worker checks it
//! ([`EgressProfile::validate`]) and enforces it in its proxy. This module only parses and
//! matches: no I/O.

use crate::SandboxError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::IpAddr;

/// The most rules a profile may have.
pub const MAX_RULES: usize = 4096;
/// The longest profile name.
const MAX_PROFILE_NAME: usize = 64;
/// The longest rule, as written.
const MAX_RULE: usize = 270;
/// The longest host name, and its longest label.
const MAX_NAME: usize = 253;
const MAX_LABEL: usize = 63;
/// The ports a rule without one allows.
pub const DEFAULT_PORTS: [u16; 2] = [80, 443];

/// A named allowlist, sent with the sandbox of an agent on the `proxy` network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressProfile {
    /// The profile's name, such as `builders`: it is reported with the counts.
    pub name: String,
    /// The rules, such as `pypi.org`, `*.pythonhosted.org:443` or `192.0.2.7:8080`.
    pub allow: Vec<String>,
}

fn invalid(field: &'static str, problem: impl Into<String>) -> SandboxError {
    SandboxError { field, problem: problem.into() }
}

impl EgressProfile {
    /// Checks the name and every rule.
    ///
    /// # Errors
    /// The first field that is wrong: `egress.name` or `egress.allow`.
    pub fn validate(&self) -> Result<(), SandboxError> {
        self.allowlist().map(drop)
    }

    /// The parsed rules, to match destinations against.
    ///
    /// # Errors
    /// As [`EgressProfile::validate`].
    pub fn allowlist(&self) -> Result<Allowlist, SandboxError> {
        let name_ok = (1..=MAX_PROFILE_NAME).contains(&self.name.len())
            && self.name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !name_ok {
            return Err(invalid(
                "egress.name",
                format!(
                    "must be 1 to {MAX_PROFILE_NAME} letters, digits, '-', '_' or '.', starting with a letter or digit"
                ),
            ));
        }
        if self.allow.is_empty() || self.allow.len() > MAX_RULES {
            return Err(invalid(
                "egress.allow",
                format!("must hold 1 to {MAX_RULES} rules (for no network at all, use the network `none`)"),
            ));
        }
        let rules = self
            .allow
            .iter()
            .map(|r| HostRule::parse(r).map_err(|problem| invalid("egress.allow", format!("`{r}`: {problem}"))))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Allowlist { rules })
    }
}

/// The hosts a rule names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostPattern {
    /// This name exactly.
    Name(String),
    /// Every name below this domain (`*.example.com` holds `example.com`); not the domain itself.
    Below(String),
    /// This address exactly.
    Ip(IpAddr),
}

/// One rule of an allowlist: hosts and a port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRule {
    pub host: HostPattern,
    /// `None`: [`DEFAULT_PORTS`].
    pub port: Option<u16>,
}

impl HostRule {
    /// Parses a rule as a profile writes it.
    ///
    /// # Errors
    /// What is wrong with it, for the owner to read.
    pub fn parse(rule: &str) -> Result<Self, String> {
        let rule = rule.trim();
        if rule.is_empty() || rule.len() > MAX_RULE {
            return Err(format!("must be 1 to {MAX_RULE} characters"));
        }
        let lower = rule.to_ascii_lowercase();
        let (host, port) = split_host_port(&lower)?;
        let port = port.map(parse_port).transpose()?;
        if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            let ip: std::net::Ipv6Addr = ip.parse().map_err(|_| format!("`{ip}` is not an IPv6 address"))?;
            return Ok(Self { host: HostPattern::Ip(canonical_ip(IpAddr::V6(ip))), port });
        }
        if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
            return Ok(Self { host: HostPattern::Ip(IpAddr::V4(ip)), port });
        }
        if let Some(domain) = host.strip_prefix("*.") {
            let domain = check_name(domain)?;
            if !domain.contains('.') {
                return Err("a wildcard needs a domain of at least two labels, such as `*.example.com`".to_owned());
            }
            return Ok(Self { host: HostPattern::Below(domain), port });
        }
        Ok(Self { host: HostPattern::Name(check_name(host)?), port })
    }

    /// Whether the rule allows `host` on `port`.
    #[must_use]
    pub fn allows(&self, host: &Host, port: u16) -> bool {
        let port_ok = self.port.map_or(DEFAULT_PORTS.contains(&port), |p| p == port);
        port_ok
            && match (&self.host, host) {
                (HostPattern::Name(rule), Host::Name(name)) => rule == name,
                (HostPattern::Below(domain), Host::Name(name)) => name
                    .strip_suffix(domain.as_str())
                    .and_then(|head| head.strip_suffix('.'))
                    .is_some_and(|head| !head.is_empty()),
                (HostPattern::Ip(rule), Host::Ip(ip)) => rule == ip,
                _ => false,
            }
    }
}

impl fmt::Display for HostRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            HostPattern::Name(n) => f.write_str(n)?,
            HostPattern::Below(d) => write!(f, "*.{d}")?,
            HostPattern::Ip(IpAddr::V4(ip)) => write!(f, "{ip}")?,
            HostPattern::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]")?,
        }
        match self.port {
            Some(p) => write!(f, ":{p}"),
            None => Ok(()),
        }
    }
}

/// `host[:port]` and `[v6][:port]` split into the host (brackets kept) and the port's text.
fn split_host_port(s: &str) -> Result<(&str, Option<&str>), String> {
    if s.starts_with('[') {
        let end = s.find(']').ok_or("an IPv6 address needs its closing `]`")?;
        let (host, rest) = s.split_at_checked(end + 1).ok_or("an IPv6 address needs its closing `]`")?;
        return match rest {
            "" => Ok((host, None)),
            _ => rest.strip_prefix(':').map(|p| (host, Some(p))).ok_or_else(|| "a port follows `:`".to_owned()),
        };
    }
    match s.split_once(':') {
        Some((_, port)) if port.contains(':') => Err("an IPv6 address goes in brackets, such as `[::1]:80`".to_owned()),
        Some((host, port)) => Ok((host, Some(port))),
        None => Ok((s, None)),
    }
}

fn parse_port(p: &str) -> Result<u16, String> {
    let ok = !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
    match p.parse::<u16>() {
        Ok(port) if ok && port > 0 => Ok(port),
        _ => Err(format!("`{p}` is not a port (1 to 65535)")),
    }
}

/// A host name as rules and requests write it: lowercase letters, digits, `-` and `_` in
/// labels of 1 to 63, separated by dots, at most 253 in all; one trailing dot is dropped. The
/// last label may not be all digits: resolvers would read such a name as an address.
fn check_name(name: &str) -> Result<String, String> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(format!("a host name must be 1 to {MAX_NAME} characters"));
    }
    for label in name.split('.') {
        let ok = (1..=MAX_LABEL).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
        if !ok {
            return Err(format!(
                "`{name}` is not a host name (labels of 1 to {MAX_LABEL} letters, digits, '-' or '_')"
            ));
        }
    }
    if name.rsplit('.').next().is_some_and(|last| last.bytes().all(|b| b.is_ascii_digit())) {
        return Err(format!("`{name}` is not a host name: its last label is a number"));
    }
    Ok(name.to_owned())
}

/// An IPv4 address mapped into IPv6 (`::ffff:192.0.2.1`) as the IPv4 address it is.
#[must_use]
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// A destination as a client named it, ready to match.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Host {
    /// Lowercase, without a trailing dot.
    Name(String),
    Ip(IpAddr),
}

impl Host {
    /// The host of a request: a name, an IPv4 address, or an IPv6 address in brackets.
    /// `None` when it is none of these.
    #[must_use]
    pub fn parse(host: &str) -> Option<Self> {
        if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            return inner.parse::<std::net::Ipv6Addr>().ok().map(|ip| Self::Ip(canonical_ip(IpAddr::V6(ip))));
        }
        if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
            return Some(Self::Ip(IpAddr::V4(ip)));
        }
        check_name(&host.to_ascii_lowercase()).ok().map(Self::Name)
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(n) => f.write_str(n),
            Self::Ip(IpAddr::V4(ip)) => write!(f, "{ip}"),
            Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
        }
    }
}

/// A profile's rules, parsed. The default one allows nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowlist {
    rules: Vec<HostRule>,
}

impl Allowlist {
    /// The first rule that allows `host` on `port`, if any.
    #[must_use]
    pub fn find(&self, host: &Host, port: u16) -> Option<&HostRule> {
        self.rules.iter().find(|r| r.allows(host, port))
    }

    #[must_use]
    pub fn rules(&self) -> &[HostRule] {
        &self.rules
    }
}

/// The key of [`EgressUse`] in a sandboxed `shell` call's `ToolOutput::metadata`.
pub const EGRESS_METADATA: &str = "egress";

/// What one sandboxed `shell` call on the `proxy` network asked of the proxy: in its result's
/// `metadata.egress`. The controller knows the call's agent, so this counts per agent and per
/// profile. A request counts in the call during which the proxy decided on it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressUse {
    /// The profile in force.
    pub profile: String,
    /// Requests the profile allowed (whether or not the host then answered).
    pub allowed: u64,
    /// Requests the profile refused.
    pub blocked: u64,
    /// Up to [`MAX_BLOCKED_HOSTS`] distinct `host:port` the profile refused, first ones first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_hosts: Vec<String>,
}

/// The most refused destinations an [`EgressUse`] names.
pub const MAX_BLOCKED_HOSTS: usize = 16;

/// A worker's proxy requests since it started, sent with every heartbeat ([`crate::Load`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressTotals {
    pub allowed: u64,
    pub blocked: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn rule(s: &str) -> HostRule {
        HostRule::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn name(s: &str) -> Host {
        Host::parse(s).unwrap_or_else(|| panic!("{s} is not a host"))
    }

    #[test]
    fn rules_parse_into_hosts_and_ports() {
        assert_eq!(rule("PyPI.org"), HostRule { host: HostPattern::Name("pypi.org".into()), port: None });
        assert_eq!(rule("pypi.org."), HostRule { host: HostPattern::Name("pypi.org".into()), port: None });
        assert_eq!(
            rule("*.pythonhosted.org:443"),
            HostRule { host: HostPattern::Below("pythonhosted.org".into()), port: Some(443) }
        );
        assert_eq!(
            rule("192.0.2.7:8080"),
            HostRule { host: HostPattern::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), port: Some(8080) }
        );
        assert_eq!(rule("[2001:db8::7]").host, HostPattern::Ip("2001:db8::7".parse().unwrap()));
        assert_eq!(rule("[::ffff:192.0.2.1]:80").host, HostPattern::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert_eq!(rule("under_score.example.com").to_string(), "under_score.example.com");
        for s in ["pypi.org", "*.pythonhosted.org:443", "192.0.2.7:8080", "[2001:db8::7]:443"] {
            assert_eq!(rule(s).to_string(), s, "it prints as written");
        }
    }

    #[test]
    fn bad_rules_say_why() {
        for bad in [
            "",
            "*",
            "*.com",
            "**.example.com",
            "a.*.example.com",
            "exa mple.com",
            "-x.example.com",
            "x-.example.com",
            "example..com",
            "example.com:0",
            "example.com:65536",
            "example.com:+80",
            "example.com:",
            "example.com:http",
            "::1",
            "[::1",
            "[not-v6]:80",
            "[::1]80",
            "1.2.3",
            "2130706433",
            "user@example.com",
            "http://example.com",
            "example.com/path",
            "ünïcode.example",
        ] {
            assert!(HostRule::parse(bad).is_err(), "{bad:?} should be refused");
        }
        let long = format!("{}.example.com", "a".repeat(64));
        assert!(HostRule::parse(&long).is_err());
        let too_long = format!("{}.com", ["abcdefghij"; 30].join("."));
        assert!(HostRule::parse(&too_long).is_err());
    }

    #[test]
    fn names_match_exactly_and_wildcards_match_below() {
        let exact = rule("example.com");
        assert!(exact.allows(&name("example.com"), 443));
        assert!(exact.allows(&name("EXAMPLE.com."), 80));
        assert!(!exact.allows(&name("example.com"), 8080), "only 80 and 443 without a port");
        assert!(!exact.allows(&name("www.example.com"), 443));
        assert!(!exact.allows(&name("example.com.evil.net"), 443));
        assert!(!exact.allows(&name("notexample.com"), 443));

        let below = rule("*.example.com:443");
        assert!(below.allows(&name("www.example.com"), 443));
        assert!(below.allows(&name("a.b.example.com"), 443));
        assert!(!below.allows(&name("example.com"), 443), "not the domain itself");
        assert!(!below.allows(&name("wwwexample.com"), 443));
        assert!(!below.allows(&name("www.example.com"), 80), "the rule's port only");
        assert!(!below.allows(&name("www.example.com.evil.net"), 443));
    }

    #[test]
    fn addresses_match_only_addresses() {
        let ip = rule("192.0.2.7:8080");
        assert!(ip.allows(&Host::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), 8080));
        assert!(ip.allows(&name("[::ffff:192.0.2.7]"), 8080), "a mapped address is the IPv4 one");
        assert!(!ip.allows(&Host::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8))), 8080));
        assert!(!ip.allows(&Host::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))), 80));
        // A name never matches an address rule, nor an address a name rule.
        assert!(!rule("localhost").allows(&Host::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)), 80));
        assert!(!ip.allows(&name("example.com"), 8080));
        let v6 = rule("[2001:db8::7]");
        assert!(v6.allows(&name("[2001:DB8:0::7]"), 443));
        assert!(!v6.allows(&Host::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST)), 443));
    }

    #[test]
    fn request_hosts_are_normalized_or_refused() {
        assert_eq!(Host::parse("Example.COM."), Some(Host::Name("example.com".into())));
        assert_eq!(Host::parse("10.0.0.1"), Some(Host::Ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))));
        assert_eq!(Host::parse("[::1]"), Some(Host::Ip(IpAddr::V6(Ipv6Addr::LOCALHOST))));
        for bad in ["", "::1", "a b", "x@y", "2130706433", "0x7f.1", "127.1", "[::1", "exa%mple.com", "a..b"] {
            assert_eq!(Host::parse(bad), None, "{bad:?}");
        }
        assert_eq!(name("[::1]").to_string(), "[::1]");
    }

    #[test]
    fn profiles_are_checked_whole() {
        let ok = EgressProfile { name: "builders".into(), allow: vec!["pypi.org".into(), "*.github.com:443".into()] };
        assert_eq!(ok.validate(), Ok(()));
        let list = ok.allowlist().unwrap();
        assert_eq!(
            list.find(&name("api.github.com"), 443).map(ToString::to_string).as_deref(),
            Some("*.github.com:443")
        );
        assert!(list.find(&name("github.com"), 443).is_none());
        let cases = [
            (EgressProfile { name: String::new(), ..ok.clone() }, "egress.name"),
            (EgressProfile { name: "has space".into(), ..ok.clone() }, "egress.name"),
            (EgressProfile { name: "n".repeat(65), ..ok.clone() }, "egress.name"),
            (EgressProfile { allow: vec![], ..ok.clone() }, "egress.allow"),
            (EgressProfile { allow: vec!["*".into()], ..ok.clone() }, "egress.allow"),
            (EgressProfile { allow: vec!["x.org".into(); MAX_RULES + 1], ..ok.clone() }, "egress.allow"),
        ];
        for (profile, field) in cases {
            let err = profile.validate().unwrap_err();
            assert_eq!(err.field, field, "{profile:?}: {err}");
        }
        let err = EgressProfile { allow: vec!["ok.org".into(), "bad rule".into()], ..ok }.validate().unwrap_err();
        assert!(err.to_string().contains("`bad rule`"), "{err}");
    }

    #[test]
    fn usage_travels_without_empty_lists() {
        let used = EgressUse { profile: "p".into(), allowed: 2, blocked: 0, blocked_hosts: vec![] };
        let v = serde_json::to_value(&used).unwrap();
        assert!(v.get("blocked_hosts").is_none(), "{v}");
        assert_eq!(serde_json::from_value::<EgressUse>(v).unwrap(), used);
    }
}
