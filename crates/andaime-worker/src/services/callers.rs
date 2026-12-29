//! Who may ask the relay: this machine, and the containers on Docker's bridge.

use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr};

/// The network of Docker's bridge: its own address, which is this machine's, and its containers'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bridge {
    pub gateway: Ipv4Addr,
    /// The first address of the containers' network, and how many bits name it.
    pub network: Ipv4Addr,
    pub bits: u8,
}

impl Bridge {
    /// Whether `ip` is one of its containers, or this machine asking at the bridge's address.
    fn has(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip.to_canonical() else { return false };
        let mask = u32::MAX.checked_shl(32 - u32::from(self.bits.min(32))).unwrap_or(0);
        ip.to_bits() & mask == self.network.to_bits() & mask
    }

    /// Reads `docker network inspect --format '{{json .IPAM.Config}}'`.
    pub(super) fn parse(json: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Pool {
            subnet: String,
            #[serde(default)]
            gateway: String,
        }
        let pools: Vec<Pool> = serde_json::from_str(json.trim()).map_err(|e| format!("Docker's answer: {e}"))?;
        // An IPv6 pool may stand beside the IPv4 one.
        let found = pools.iter().find_map(|pool| {
            let (network, bits) = pool.subnet.split_once('/')?;
            let network: Ipv4Addr = network.parse().ok()?;
            let bits: u8 = bits.parse().ok().filter(|b| (8..=30).contains(b))?;
            // Docker names no gateway where nobody chose one: it takes the first address.
            let gateway = pool.gateway.split('/').next().and_then(|g| g.parse().ok());
            let gateway = gateway.unwrap_or_else(|| Ipv4Addr::from_bits(network.to_bits().saturating_add(1)));
            Some(Self { gateway, network, bits })
        });
        found.filter(|b| b.has(b.gateway.into())).ok_or_else(|| "it has no IPv4 network".to_owned())
    }
}

/// Who may connect to a listener.
#[derive(Clone, Copy, Debug)]
pub(super) enum Callers {
    Loopback,
    Bridge(Bridge),
}

impl Callers {
    pub(super) fn admit(&self, ip: IpAddr) -> bool {
        match self {
            Self::Loopback => ip.to_canonical().is_loopback(),
            Self::Bridge(bridge) => bridge.has(ip),
        }
    }
}
