//! Optional policy applied to the exact socket addresses raced by the client.

use std::net::{IpAddr, Ipv4Addr};

/// Restricts fresh connections. Without a policy the origin decides the destination.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AddressPolicy {
    #[cfg(test)]
    only: Option<IpAddr>,
}

impl AddressPolicy {
    /// Admit public unicast addresses only, including checks on embedded IPv4.
    #[must_use]
    pub const fn public_only() -> Self {
        Self {
            #[cfg(test)]
            only: None,
        }
    }

    #[cfg(test)]
    pub(in crate::transport) const fn only(address: IpAddr) -> Self {
        Self {
            only: Some(address),
        }
    }

    /// Whether this resolved address may be dialed.
    #[must_use]
    pub fn admits(self, address: IpAddr) -> bool {
        #[cfg(test)]
        if let Some(only) = self.only {
            return address == only;
        }
        let ip = match address.to_canonical() {
            IpAddr::V4(ip) => return public_v4(ip),
            IpAddr::V6(ip) => ip,
        };
        let octets = ip.octets();
        match ip.segments() {
            // Well-known and local NAT64, only in the supported /96 layout.
            [0x64, 0xff9b, 0 | 1, 0, 0, 0, ..] => public_v4(Ipv4Addr::new(
                octets[12], octets[13], octets[14], octets[15],
            )),
            // 6to4 places its IPv4 address immediately after the prefix.
            [0x2002, ..] => public_v4(Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5])),
            // Exclude IETF assignments and documentation from global unicast.
            [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => false,
            [first, ..] => (0x2000..=0x3fff).contains(&first),
        }
    }

    /// Refuse local and metadata names before DNS resolution.
    #[must_use]
    pub fn refuses_host_name(self, host: &str) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        host == "localhost" || host.ends_with(".localhost") || host == "metadata.google.internal"
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(
        clippy::unused_self,
        reason = "only scripted connect tests install a second policy"
    )]
    pub(in crate::transport) const fn identity_label(self) -> &'static [u8] {
        #[cfg(test)]
        if self.only.is_some() {
            return b"address-policy-test-only";
        }
        b"address-policy-public-only"
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            ip.octets(),
            [0 | 224.., ..]
                | [100, 64..=127, ..]
                | [192, 0, 0, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
        )
}

#[test]
fn public_unicast_checks_embedded_addresses() -> Result<(), std::net::AddrParseError> {
    let policy = AddressPolicy::public_only();
    for address in [
        "0.1.2.3",
        "10.1.2.3",
        "100.64.0.1",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.169.254",
        "172.31.0.1",
        "192.0.0.9",
        "192.88.99.1",
        "192.168.0.1",
        "198.19.0.1",
        "203.0.113.1",
        "224.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::8.8.8.8",
        "::ffff:0:8.8.8.8",
        "::ffff:127.0.0.1",
        "64:ff9b::169.254.169.254",
        "64:ff9b:1::10.0.0.1",
        "64:ff9b:1:1::8.8.8.8",
        "2001:1ff::1",
        "2001:db8::1",
        "2002:7f00:1::",
        "3fff:fff::",
        "4000::1",
        "fd00:ec2::254",
        "fe80::1",
        "ff02::1",
    ] {
        assert!(!policy.admits(address.parse()?), "{address}");
    }
    for address in [
        "8.8.8.8",
        "100.63.255.255",
        "100.128.0.0",
        "::ffff:8.8.8.8",
        "64:ff9b::8.8.8.8",
        "64:ff9b:1::8.8.8.8",
        "2002:808:808::",
        "2606:4700:4700::1111",
        "3fff:1000::1",
    ] {
        assert!(policy.admits(address.parse()?), "{address}");
    }
    assert!(policy.refuses_host_name("x.Localhost."));
    assert!(policy.refuses_host_name("Metadata.Google.Internal."));
    assert!(!policy.refuses_host_name("notlocalhost"));
    Ok(())
}
