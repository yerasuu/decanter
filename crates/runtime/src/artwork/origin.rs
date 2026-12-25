//! Where artwork may be downloaded from: any host over HTTPS, as long as it is on the public
//! internet. Art links come from stores and mod listings, some of them written by whoever published
//! the mod, so one must not reach the user's own machine or network.
//!
//! Not a list of hosts: Epic, Amazon, mod.io, Nexus Mods, Thunderstore and SteamGridDB don't document
//! the CDNs their links name, and a missing one would blank a whole source.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

/// Names a proxy, which resolves them by itself, could still take to the local network.
const LOCAL_SUFFIXES: [&str; 5] = [".localhost", ".local", ".internal", ".lan", ".home.arpa"];

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("artwork is only downloaded over HTTPS")]
    NotHttps,
    #[error("{0} is not a host on the internet")]
    LocalHost(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Internet,
    /// And a test's own server, on 127.0.0.1 and without TLS.
    #[cfg(test)]
    TestServer,
}

impl Reach {
    pub fn is_https_only(self) -> bool {
        self == Self::Internet
    }

    #[cfg(test)]
    fn is_test_server(self, url: &Url) -> bool {
        self == Self::TestServer && url.host() == Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
    }

    #[cfg(not(test))]
    fn is_test_server(self, _: &Url) -> bool {
        false
    }
}

/// Checks each address requested or redirected to, and each one its name resolves to.
pub struct Guard {
    reach: Reach,
    /// Every host name [`check`](Self::check) let through. The resolver is also asked for the user's
    /// proxy, which may well be local, and only this tells it from a target.
    targets: RwLock<HashSet<String>>,
}

impl Guard {
    pub fn new(reach: Reach) -> Self {
        Self {
            reach,
            targets: RwLock::default(),
        }
    }

    /// Must pass before `url` is requested, redirects included: the resolver trusts a name that never
    /// came through here.
    pub fn check(&self, url: &Url) -> Result<(), Refused> {
        if self.reach.is_test_server(url) {
            return Ok(());
        }
        if self.reach.is_https_only() && url.scheme() != "https" {
            return Err(Refused::NotHttps);
        }
        let is_allowed = match url.host() {
            Some(Host::Domain(name)) => {
                let name = normalized(name);
                let is_public = !is_local_name(&name);
                if is_public && !self.is_target(&name) {
                    self.add_target(name);
                }
                is_public
            }
            Some(Host::Ipv4(ip)) => is_public(ip.into()),
            Some(Host::Ipv6(ip)) => is_public(ip.into()),
            None => false,
        };
        if is_allowed {
            Ok(())
        } else {
            Err(Refused::LocalHost(url.host_str().unwrap_or_default().to_owned()))
        }
    }

    pub(super) fn add_target(&self, name: String) {
        self.targets
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name);
    }

    fn is_target(&self, name: &str) -> bool {
        self.targets
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(name)
    }
}

/// Resolves names for the client, leaving out a target's local addresses. Done here and not before the
/// request because a hostile name server could answer differently the second time it's asked.
pub struct Resolver(pub Arc<Guard>);

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let is_target = self.0.is_target(&normalized(name.as_str()));
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let allowed: Vec<SocketAddr> = found.filter(|address| !is_target || is_public(address.ip())).collect();
            if allowed.is_empty() {
                return Err(Refused::LocalHost(name.as_str().to_owned()).into());
            }
            let addresses: Addrs = Box::new(allowed.into_iter());
            Ok(addresses)
        })
    }
}

fn normalized(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn is_local_name(name: &str) -> bool {
    !name.contains('.') || LOCAL_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

/// 198.18.0.0/15 passes although it's reserved: proxies such as Clash answer every name with an address
/// from it, so refusing it would leave their users without art.
fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    let is_carrier_nat = first == 100 && (64..128).contains(&second);
    !(ip.is_loopback() || ip.is_private() || ip.is_link_local() || is_carrier_nat || first == 0 || first >= 224)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, c, d, e, f, g, h] = ip.segments();
    let embedded = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match (a, b) {
        // NAT64 and 6to4 carry the IPv4 address the packet ends up at.
        (0x0064, 0xff9b) => embedded(g, h),
        (0x2002, _) => embedded(b, c),
        // Unspecified, loopback and the old IPv4-compatible form.
        (0, 0) if [c, d, e, f] == [0; 4] => false,
        _ => {
            let is_site_local = a & 0xffc0 == 0xfec0;
            !(ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_multicast() || is_site_local)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn check(url: &str) -> TestResult<Result<(), Refused>> {
        Ok(Guard::new(Reach::Internet).check(&Url::parse(url)?))
    }

    #[test]
    fn every_known_source_is_allowed() -> TestResult<()> {
        for url in [
            "https://images.gog.com/a.jpg",
            "https://images-1.gog-statics.com/a_392.jpg",
            "https://cdn1.epicgames.com/a/b.png?h=1",
            "https://shared-static-prod.epicgames.com/a.png",
            "https://m.media-amazon.com/images/I/a.png",
            "https://images-na.ssl-images-amazon.com/images/I/a.png",
            "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/1/a.jpg",
            "https://cdn.cloudflare.steamstatic.com/steamcommunity/public/images/apps/1/a.jpg",
            "https://thunderstore.io/live/repository/icons/a.png",
        ] {
            assert_eq!(check(url)?, Ok(()), "{url}");
        }
        Ok(())
    }

    #[test]
    fn local_targets_are_refused_however_they_are_written() -> TestResult<()> {
        for url in [
            "https://localhost/a",
            "https://LOCALHOST./a",
            "https://art.localhost/a",
            "https://router/a",
            "https://nas.local/a",
            "https://metadata.google.internal/a",
            "https://127.0.0.1/a",
            "https://127.1/a",
            "https://2130706433/a",
            "https://0x7f.0.0.1/a",
            "https://0/a",
            "https://10.0.0.1/a",
            "https://172.16.0.1/a",
            "https://192.168.1.1:8443/a",
            "https://100.64.0.1/a",
            "https://169.254.169.254/latest/meta-data",
            "https://images.gog.com@192.168.1.1/a",
            "https://[::1]/a",
            "https://[::]/a",
            "https://[::ffff:127.0.0.1]/a",
            "https://[::ffff:c0a8:101]/a",
            "https://[::192.168.1.1]/a",
            "https://[64:ff9b::7f00:1]/a",
            "https://[2002:c0a8:101::1]/a",
            "https://[fe80::1]/a",
            "https://[fd00::1]/a",
            "https://[ff02::1]/a",
        ] {
            assert!(matches!(check(url)?, Err(Refused::LocalHost(_))), "{url}");
        }
        for url in [
            "http://images.gog.com/a",
            "ftp://images.gog.com/a",
            "file:///etc/passwd",
        ] {
            assert_eq!(check(url)?, Err(Refused::NotHttps), "{url}");
        }
        Ok(())
    }

    #[test]
    fn public_addresses_stay_reachable() -> TestResult<()> {
        for ip in [
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "198.18.0.7",
            "2606:4700::1111",
            "64:ff9b::101:101",
        ] {
            assert!(is_public(ip.parse()?), "{ip}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_target_never_resolves_to_a_local_address() -> TestResult<()> {
        let guard = Arc::new(Guard::new(Reach::Internet));
        let resolver = Resolver(Arc::clone(&guard));
        assert!(resolver.resolve("localhost".parse()?).await.is_ok());

        // Stands for a public name whose owner points it at the loopback address.
        guard.add_target("localhost".to_owned());
        assert!(resolver.resolve("localhost".parse()?).await.is_err());
        assert!(resolver.resolve("LocalHost.".parse()?).await.is_err());
        Ok(())
    }
}
