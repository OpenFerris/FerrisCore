//! The outbound egress policy, as a port.
//!
//! The predicate itself lives in [`crate::net`]; this trait is how a consumer
//! receives an *operator-configured* policy without knowing whether it was
//! built by the server or by the wasm host.

use std::net::IpAddr;

/// Whether an outbound connection may leave the process.
pub trait EgressPolicy: Send + Sync {
    /// Whether `host` is named by the operator allow-list (or the holder is
    /// unrestricted).
    fn allows_host(&self, host: &str) -> bool;

    /// Whether `ip` may be connected to when there is no host name to check.
    fn allows_address(&self, ip: IpAddr) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OnlyLocal;
    impl EgressPolicy for OnlyLocal {
        fn allows_host(&self, host: &str) -> bool {
            host == "localhost"
        }
        fn allows_address(&self, ip: IpAddr) -> bool {
            !crate::net::is_private(ip)
        }
    }

    #[test]
    fn the_trait_is_object_safe() {
        let policy: Box<dyn EgressPolicy> = Box::new(OnlyLocal);
        assert!(policy.allows_host("localhost"));
        assert!(!policy.allows_host("example.com"));
    }
}
