//! Which URLs the web tools take: `http` and `https` only, with a host, without credentials,
//! and not a loopback, private, link-local or otherwise special address.
//!
//! The address rules are judged strictly, as IANA's special-purpose address registries say:
//! anything they do not mark global is refused, and so is every form that carries an IPv4
//! address for a translator or relay to reach (NAT64, local-use NAT64, 6to4, Teredo), which
//! could lead into the network of whoever translates it. The same rules are in the worker's
//! egress proxy (`andaime-worker/src/egress/proxy/addresses.rs`).
//!
//! An address named in a URL is checked here. A name is checked when the tools admit the URL
//! (and each redirect hop): the caller resolves it with [`Resolve`] and requires every resolved
//! address to be global and not one of the worker's own ([`check_resolved`], [`own_addresses`]).
//! [`Resolve`] is injectable so tests never need real DNS.

use async_trait::async_trait;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use url::{Host, Url};

/// The longest URL taken.
pub const MAX_URL: usize = 4096;

/// Why a URL is refused. Messages are for the model.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UrlError {
    #[error("`{0}` is not a valid URL")]
    Invalid(String),
    #[error("only http and https URLs can be read, not `{0}:`")]
    Scheme(String),
    #[error("the URL has no host")]
    NoHost,
    #[error("the URL carries a user name or password; the web tools never send credentials")]
    Credentials,
    #[error("the URL is longer than {MAX_URL} characters")]
    TooLong,
    #[error("{0} is a local or private address, which the web tools do not reach")]
    Private(String),
    #[error("`{host}` resolves to {ip}, a local or private address, which the web tools do not reach")]
    ResolvedPrivate { host: String, ip: IpAddr },
    #[error("`{0}` could not be resolved")]
    Unresolved(String),
    #[error("{0} is an address of this worker, which the web tools do not reach")]
    Own(String),
}

/// Resolves host names for the web tools.
#[async_trait]
pub trait Resolve: Send + Sync + std::fmt::Debug {
    /// The addresses of `host` (a name).
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>>;
}

/// The system's resolver.
#[derive(Debug)]
pub struct SystemResolver;

#[async_trait]
impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((host, 0_u16)).await?.map(|a: SocketAddr| a.ip()).collect())
    }
}

/// `raw` as a URL the web tools may ask for. `private` allows local and private addresses
/// (tests only). This checks the URL and a literal address in it; a name is resolved and checked
/// when the URL is admitted.
///
/// # Errors
/// Why it is refused.
pub fn check(raw: &str, private: bool) -> Result<Url, UrlError> {
    let raw = raw.trim();
    if raw.len() > MAX_URL {
        return Err(UrlError::TooLong);
    }
    let url = Url::parse(raw).map_err(|_| UrlError::Invalid(raw.chars().take(200).collect()))?;
    check_url(&url, private)?;
    Ok(url)
}

/// The same rules for a parsed URL (a redirect's target, a link the browser follows).
///
/// # Errors
/// Why it is refused.
pub fn check_url(url: &Url, private: bool) -> Result<(), UrlError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(UrlError::Scheme(url.scheme().to_owned()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlError::Credentials);
    }
    if url.as_str().len() > MAX_URL {
        return Err(UrlError::TooLong);
    }
    let host = url.host().ok_or(UrlError::NoHost)?;
    if private {
        return Ok(());
    }
    let local = match host {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name.is_empty() || name == "localhost" || name.ends_with(".localhost") || name.ends_with(".internal")
        }
        Host::Ipv4(ip) => !is_global(IpAddr::V4(ip)),
        Host::Ipv6(ip) => !is_global(IpAddr::V6(ip)),
    };
    if local {
        return Err(UrlError::Private(url.host_str().unwrap_or_default().to_owned()));
    }
    Ok(())
}

/// Whether the literal address `ip` is one of the worker's own (when named as `host`).
///
/// # Errors
/// `ip` is the worker's own address, unless `private` (tests only).
pub fn check_own(host: &str, ip: IpAddr, own: &HashSet<IpAddr>, private: bool) -> Result<(), UrlError> {
    if private {
        return Ok(());
    }
    if own.contains(&canonical(ip)) { Err(UrlError::Own(host.to_owned())) } else { Ok(()) }
}

/// Checks every address `host` resolved to: none is missing, all are globally reachable and none
/// is one of the worker's own addresses. `private` skips the checks (tests only).
///
/// # Errors
/// The name did not resolve, or one of its addresses is local, private or the worker's own.
pub fn check_resolved(host: &str, addrs: &[IpAddr], own: &HashSet<IpAddr>, private: bool) -> Result<(), UrlError> {
    if private {
        return Ok(());
    }
    if addrs.is_empty() {
        return Err(UrlError::Unresolved(host.to_owned()));
    }
    for ip in addrs {
        let ip = canonical(*ip);
        if !is_global(ip) {
            return Err(UrlError::ResolvedPrivate { host: host.to_owned(), ip });
        }
        if own.contains(&ip) {
            return Err(UrlError::Own(host.to_owned()));
        }
    }
    Ok(())
}

/// An IPv4 address mapped into IPv6 (`::ffff:192.0.2.1`) as the IPv4 address it is.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let special = a == 0 // "this network"
        || a == 10 // private
        || (a == 100 && (64..=127).contains(&b)) // shared address space (carrier NAT)
        || a == 127 // loopback
        || (a == 169 && b == 254) // link-local
        || (a == 172 && (16..=31).contains(&b)) // private
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // documentation
        || (a == 192 && b == 88 && c == 99) // the old 6to4 relays
        || (a == 192 && b == 168) // private
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113) // documentation
        || a >= 224; // multicast, reserved, broadcast
    !special
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    // Only global unicast (2000::/3) can be: this leaves out the unspecified and loopback
    // addresses, IPv4-compatible and -translated forms, NAT64 (64:ff9b::/96 and 64:ff9b:1::/48),
    // discard (100::/64), unique local, link-local, site-local, multicast and SRv6 (5f00::/16).
    let global_unicast = first & 0xe000 == 0x2000;
    let special = (first == 0x2001 && second < 0x0200) // IETF protocol assignments: Teredo, benchmarking, ...
        || (first == 0x2001 && second == 0x0db8) // documentation
        || first == 0x2002 // 6to4
        || (first == 0x3fff && second < 0x1000); // documentation
    global_unicast && !special
}

/// Whether `ip` is an address the web tools reach.
#[must_use]
pub fn is_global(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

/// The worker's own addresses, which a name may never lead to: public or not, they reach the
/// worker's own services. Read once, when the settings are made, from the kernel's tables
/// (Linux: sandboxes run nowhere else); empty elsewhere.
#[must_use]
pub fn own_addresses() -> HashSet<IpAddr> {
    #[cfg(target_os = "linux")]
    {
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let mut own = local_v4(&read("/proc/net/fib_trie"));
        own.extend(local_v6(&read("/proc/net/if_inet6")));
        own
    }
    #[cfg(not(target_os = "linux"))]
    {
        HashSet::new()
    }
}

/// The addresses `/proc/net/fib_trie` lists as this host's own: a `|-- <address>` line followed
/// by a `/32 host LOCAL` one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn local_v4(fib_trie: &str) -> HashSet<IpAddr> {
    let mut own = HashSet::new();
    let mut last = None;
    for line in fib_trie.lines().map(str::trim) {
        if let Some(ip) = line.strip_prefix("|-- ") {
            last = ip.trim().parse::<Ipv4Addr>().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(ip) = last
        {
            own.insert(IpAddr::V4(ip));
        }
    }
    own
}

/// The addresses in `/proc/net/if_inet6`: the first field of each line, 32 hex digits.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn local_v6(if_inet6: &str) -> HashSet<IpAddr> {
    if_inet6
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|hex| hex.len() == 32)
        .filter_map(|hex| u128::from_str_radix(hex, 16).ok())
        .map(|bits| canonical(IpAddr::V6(Ipv6Addr::from(bits))))
        .collect()
}

/// `scheme://host:port`.
#[must_use]
pub fn origin(url: &Url) -> String {
    format!("{}://{}:{}", url.scheme(), url.host_str().unwrap_or_default(), url.port_or_known_default().unwrap_or(0))
}

/// The host, lowercase, for pacing.
#[must_use]
pub fn host(url: &Url) -> String {
    url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_urls_pass_and_others_do_not() {
        assert!(check("https://example.org/a?b=1#c", false).is_ok());
        assert_eq!(check("ftp://example.org/", false), Err(UrlError::Scheme("ftp".into())));
        assert_eq!(check("file:///etc/passwd", false), Err(UrlError::Scheme("file".into())));
        assert_eq!(check("https://user:pw@example.org/", false), Err(UrlError::Credentials));
        assert!(matches!(check("not a url", false), Err(UrlError::Invalid(_))));
        assert_eq!(check(&format!("https://x.org/{}", "a".repeat(MAX_URL)), false), Err(UrlError::TooLong));
    }

    #[test]
    fn local_and_private_addresses_are_refused_unless_allowed() {
        for url in [
            "http://localhost:7300/",
            "http://127.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://100.64.0.1/",
            "http://metadata.google.internal/",
        ] {
            assert!(matches!(check(url, false), Err(UrlError::Private(_))), "{url}");
            assert!(check(url, true).is_ok(), "{url}");
        }
        assert!(check("http://93.184.215.14/", false).is_ok());
        assert!(check("http://[2606:4700::1111]/", false).is_ok());
    }

    #[test]
    fn special_use_ranges_are_refused_as_literals() {
        for url in [
            "http://224.0.0.1/",
            "http://239.1.2.3/",
            "http://240.0.0.1/",
            "http://255.255.255.255/",
            "http://0.1.2.3/",
            "http://192.0.0.8/",
            "http://192.88.99.1/",
            "http://198.18.0.1/",
            "http://198.51.100.7/",
            "http://203.0.113.9/",
            "http://[ff02::1]/",
            "http://[2001:db8::1]/",
            "http://[64:ff9b::a00:1]/",
            "http://[2002:a00:1::]/",
            "http://[2001:0:4136:e378:8000:63bf:3fff:fdd2]/",
            "http://[100::1]/",
            "http://[5f00::1]/",
            "http://[::ffff:10.0.0.1]/",
        ] {
            assert!(matches!(check(url, false), Err(UrlError::Private(_))), "{url}");
            assert!(check(url, true).is_ok(), "{url}");
        }
        for url in ["http://93.184.216.34/", "http://[::ffff:8.8.8.8]/", "http://[2001:4860:4860::8888]/"] {
            assert!(check(url, false).is_ok(), "{url}");
        }
    }

    #[test]
    fn a_name_resolving_to_a_private_metadata_or_own_address_is_refused() {
        let own: HashSet<IpAddr> = ["8.8.4.4".parse().unwrap(), "2001:4860:4860::8888".parse().unwrap()].into();
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let other_public: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        // A public name with only public addresses passes.
        assert_eq!(check_resolved("example.org", &[public, other_public], &own, false), Ok(()));
        // nip.io/rebinding-style names that answer with loopback, metadata or private addresses.
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "2002:a00:1::",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(
                matches!(check_resolved("foo.nip.io", &[ip], &own, false), Err(UrlError::ResolvedPrivate { .. })),
                "{ip}"
            );
        }
        // Any private address among the answers refuses the name (rebinding defence).
        assert!(matches!(
            check_resolved("rebind.example", &[public, "127.0.0.1".parse().unwrap()], &own, false),
            Err(UrlError::ResolvedPrivate { .. })
        ));
        // A public address that is the worker's own is refused too.
        assert_eq!(
            check_resolved("worker.example", &[public, "8.8.4.4".parse().unwrap()], &own, false),
            Err(UrlError::Own("worker.example".into()))
        );
        assert_eq!(
            check_resolved("worker.example", &["2001:4860:4860::8888".parse().unwrap()], &own, false),
            Err(UrlError::Own("worker.example".into()))
        );
        // No answer at all is not allowed through.
        assert_eq!(
            check_resolved("nothing.example", &[], &own, false),
            Err(UrlError::Unresolved("nothing.example".into()))
        );
        // Tests may allow private answers.
        assert_eq!(check_resolved("foo.nip.io", &["127.0.0.1".parse().unwrap()], &own, true), Ok(()));
    }

    #[test]
    fn a_literal_that_is_the_workers_own_address_is_refused() {
        let own: HashSet<IpAddr> = ["93.184.216.34".parse().unwrap()].into();
        let ip: IpAddr = "93.184.216.34".parse().unwrap();
        assert_eq!(check_own("93.184.216.34", ip, &own, false), Err(UrlError::Own("93.184.216.34".into())));
        assert_eq!(check_own("93.184.216.34", ip, &own, true), Ok(()));
        assert_eq!(check_own("example.org", "1.1.1.1".parse().unwrap(), &own, false), Ok(()));
    }

    #[test]
    fn the_workers_own_addresses_are_read_from_the_kernels_tables() {
        let trie = "|-- 0.0.0.0\n  /0 link UNICAST\n|-- 10.1.2.3\n  /32 host LOCAL\n|-- 8.8.8.8\n  /32 host LOCAL\n";
        let v4 = local_v4(trie);
        assert!(v4.contains(&"10.1.2.3".parse().unwrap()));
        assert!(v4.contains(&"8.8.8.8".parse().unwrap()));
        assert!(!v4.contains(&"1.1.1.1".parse().unwrap()));
        let v6 = local_v6("00000000000000000000ffff08080808 02 40 00 80 eth0\n");
        assert!(v6.contains(&"8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn origins_hosts_and_paths() {
        let u = Url::parse("https://Docs.Example.org/a/b?x=1#f").unwrap();
        assert_eq!(origin(&u), "https://docs.example.org:443");
        assert_eq!(host(&u), "docs.example.org");
    }
}
