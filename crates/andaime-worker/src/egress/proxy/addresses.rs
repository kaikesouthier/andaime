//! Which addresses a name may lead to: those that are out in the world.

use andaime_proto::canonical_ip;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether `ip` is globally reachable unicast, as IANA's special-purpose address registries
/// say, judged strictly: anything they do not mark global is refused, and so is every form that
/// carries an IPv4 address for a translator or relay to reach (NAT64, local-use NAT64, 6to4,
/// Teredo), which could lead into the network of whoever translates it. An IPv4-mapped IPv6
/// address (`::ffff:a.b.c.d`) is judged as the IPv4 address it is.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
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
