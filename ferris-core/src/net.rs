//! Outbound-network primitives shared by every egress surface.
//!
//! The stream transport (`ferris-server`) and the host HTTP client
//! (`ferris-wasm`) enforce the same outbound rule: a host must be on the
//! operator allow-list and must not resolve to an address outside the public
//! unicast ranges unless the call holds `allow-private`. That rule used to be
//! implemented twice and drifted — this module is the single copy.

use std::net::IpAddr;

/// Whether `addr` is outside the public unicast ranges: loopback, RFC 1918
/// private, link-local, unique-local, unspecified, broadcast, multicast,
/// carrier-grade NAT, the IETF documentation ranges (TEST-NET-1/2/3) and an
/// IPv4-mapped IPv6 address that recurses to any of those.
#[must_use]
pub fn is_private(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // 100.64.0.0/10 carrier-grade NAT.
                || (a == 100 && (64..=127).contains(&b))
                // 192.0.2.0/24, 198.51.100.0/24 and 203.0.113.0/24 (TEST-NET).
                || (a == 192 && b == 0 && c == 2)
                || (a == 198 && b == 51 && c == 100)
                || (a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local (fc00::/7) and link-local (fe80::/10).
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| is_private(v4.into()))
        }
    }
}

/// Whether `host` is a wildcard bind (`0.0.0.0`, `::`, `[::]` or empty):
/// binding it publishes the socket on every interface.
#[must_use]
pub fn is_wildcard_bind(host: &str) -> bool {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    host.is_empty() || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified())
}

/// Split a comma-separated host allow-list, trimming entries and dropping the
/// empty ones. An empty result means "nothing", never "everything".
#[must_use]
pub fn parse_allow_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(raw: &str) -> IpAddr {
        raw.parse().expect("a valid address")
    }

    #[test]
    fn test_net_ranges_are_private() {
        for raw in ["192.0.2.1", "192.0.2.255", "198.51.100.7", "203.0.113.42"] {
            assert!(is_private(ip(raw)), "{raw} is TEST-NET");
        }
        for raw in ["192.0.3.1", "198.51.101.1", "203.0.114.1"] {
            assert!(!is_private(ip(raw)), "{raw} is just outside TEST-NET");
        }
    }

    #[test]
    fn loopback_and_private_ranges_are_private() {
        for raw in [
            "127.0.0.1",
            "127.9.9.9",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(is_private(ip(raw)), "{raw}");
        }
        for raw in ["93.184.216.34", "8.8.8.8", "2001:4860:4860::8888"] {
            assert!(!is_private(ip(raw)), "{raw}");
        }
    }

    #[test]
    fn ipv4_mapped_addresses_recurse() {
        assert!(is_private(ip("::ffff:127.0.0.1")), "mapped loopback");
        assert!(is_private(ip("::ffff:192.0.2.5")), "mapped TEST-NET");
        assert!(!is_private(ip("::ffff:93.184.216.34")), "mapped public");
    }

    #[test]
    fn only_the_unspecified_address_is_a_wildcard_bind() {
        for host in ["0.0.0.0", "::", "[::]", "", "  0.0.0.0  "] {
            assert!(is_wildcard_bind(host), "{host:?}");
        }
        for host in ["127.0.0.1", "::1", "192.0.2.10", "localhost"] {
            assert!(!is_wildcard_bind(host), "{host:?}");
        }
    }

    #[test]
    fn an_allow_list_drops_blanks() {
        assert_eq!(
            parse_allow_list(" api.test , *.internal.test ,, "),
            vec!["api.test".to_string(), "*.internal.test".to_string()]
        );
        assert!(parse_allow_list("  ,  ").is_empty());
        assert!(parse_allow_list("").is_empty());
    }
}
