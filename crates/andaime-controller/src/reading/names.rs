//! Looks names up for the client that fetches the pages.

use andaime_web::urls::{self, Resolve};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// Looks names up for the client, and gives it only addresses the whole world can reach: a site on the list
/// must not lead into the controller's own network.
pub(super) struct Names {
    pub(super) resolver: Arc<dyn Resolve>,
    pub(super) own: Arc<HashSet<IpAddr>>,
    pub(super) private: bool,
}

impl reqwest::dns::Resolve for Names {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (resolver, own, private) = (Arc::clone(&self.resolver), Arc::clone(&self.own), self.private);
        Box::pin(async move {
            let host = name.as_str();
            let ips = resolver.resolve(host).await?;
            urls::check_resolved(host, &ips, &own, private)?;
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}
