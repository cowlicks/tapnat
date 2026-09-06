/*!
Simulated NAT devices for deterministic testing of UDP holepunching.

Holepunching is difficult to test because the behaviour under test lives in someone else's
router. `tapnat` moves that router into the test process: describe a topology of hosts,
[`Nat`]s, and public nodes with [`Network`], bind real `udx::UdxSocket`s onto it, and drive
it deterministically instead of hoping a real network reproduces the case you care about.

```rust
# use tapnat::{NatConfig, Network};
# use udx::UdxSocket;
# fn main() -> std::io::Result<()> {
# tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async {
let private = "192.168.1.5:1234".parse().unwrap();
let public = "198.51.100.10:49737".parse().unwrap();

// A public node, and a host behind a NAT eight hops away across the WAN.
let net = Network::new().with_wan_hops(8);
let nat = net.add_nat("203.0.113.1".parse().unwrap(), NatConfig::port_restricted_cone(), 1);

let server = UdxSocket::with_transport(net.bind(public)?);
let alice = UdxSocket::with_transport(net.bind_behind(nat, private)?);

// The server sees the NAT's external address, not the private one Alice bound.
alice.send(public, b"hello");
let (seen_as, msg) = server.recv().await?;
assert_eq!(msg, b"hello");
assert_ne!(seen_as, private);

// A punch sent with a low TTL opens the mapping but expires before it lands.
alice.send_with_ttl(public, b"punch", 5);
# Ok(())
# })
# }
```

# Layer

The unit that moves through the network is a [`Datagram`], which carries fields from two
layers of the real stack: source and destination address plus TTL from the IP header, and
source and destination port plus the payload from the UDP header. Addresses and ports are
fused into the [`SocketAddr`]s [`Datagram::src`] and [`Datagram::dst`].

Everything else in both headers is left out: version, IHL, length, flags, fragment offset,
and the checksums. None of it changes what a NAT or a punch does. The cost is that a real
TCP stack cannot run over this, since TCP implementations speak IP; that is deliberate,
because the intended consumer (hyperdht via `udx`) is UDP end to end.

# Status

Working. The primitives, the NAT state machine and the simulated network are all in place,
and real `UdxSocket`s run over it. Not published, because it depends on an unreleased
`udx`.

# Design notes

## TTL is load-bearing

Holepunchers send their first punch rounds with a deliberately low TTL (hyperdht uses 5)
so the packet dies in transit after opening the local NAT binding but before the remote's
firewall records an unsolicited inbound packet. A simulator that ignores TTL cannot
reproduce that, so [`Datagram`] carries one and [`Datagram::decrement_ttl`] drops the
datagram when it runs out.

## Flows are protocol-tagged

NAT mapping, filtering, and port allocation behave identically for UDP and TCP; only the
mapping *lifetime* differs (idle timers versus connection state). Keying on a
protocol-tagged [`FlowKey`] from the start means TCP support would be an added lifetime
rule rather than a rewrite, even though nothing here needs TCP today.
*/
#![warn(
    unreachable_pub,
    missing_debug_implementations,
    missing_docs,
    redundant_lifetimes,
    unsafe_code,
    non_local_definitions,
    clippy::needless_pass_by_value,
    clippy::needless_pass_by_ref_mut,
    clippy::enum_glob_use
)]

mod nat;
mod net;

use std::net::SocketAddr;

use tracing::trace;

pub use nat::{
    FilteringBehavior, MappingBehavior, Nat, NatConfig, NatDrop, PortAllocation, Verdict,
};
pub use net::{DropReason, Dropped, HostTransport, NatId, Network, Segment};

/// Default TTL for a datagram that is not deliberately short-lived.
///
/// Matches the conventional host default, and `udx`'s `UDX_DEFAULT_TTL`.
pub const DEFAULT_TTL: u8 = 64;

/// The transport protocol a datagram belongs to.
///
/// NAT mapping and filtering behaviour is protocol-independent, but mapping lifetime is
/// not, which is why flows are tagged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Proto {
    /// User Datagram Protocol.
    Udp,
    /// Transmission Control Protocol.
    ///
    /// Reserved for future use. Nothing in the crate handles TCP flow lifetime yet.
    Tcp,
}

/// Identifies the flow a datagram belongs to, from the perspective of one side of a NAT.
///
/// This is the key a NAT's mapping and filtering tables are indexed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlowKey {
    /// Transport protocol of the flow.
    pub proto: Proto,
    /// Address the datagram came from.
    pub src: SocketAddr,
    /// Address the datagram is going to.
    pub dst: SocketAddr,
}

/// A single datagram in transit.
///
/// This is the unit that crosses every simulated link and NAT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    /// Transport protocol carrying this datagram.
    pub proto: Proto,
    /// Address the datagram was sent from.
    pub src: SocketAddr,
    /// Address the datagram is addressed to.
    pub dst: SocketAddr,
    /// Remaining hop budget. See the crate docs on why this matters for holepunching.
    pub ttl: u8,
    /// Application payload.
    pub payload: Vec<u8>,
}

impl Datagram {
    /// Create a datagram with [`DEFAULT_TTL`].
    pub fn new(proto: Proto, src: SocketAddr, dst: SocketAddr, payload: Vec<u8>) -> Self {
        Self {
            proto,
            src,
            dst,
            ttl: DEFAULT_TTL,
            payload,
        }
    }

    /// Set the TTL, for the low-TTL punch packets described in the crate docs.
    #[must_use]
    pub fn with_ttl(mut self, ttl: u8) -> Self {
        self.ttl = ttl;
        self
    }

    /// The flow this datagram belongs to.
    pub fn flow_key(&self) -> FlowKey {
        FlowKey {
            proto: self.proto,
            src: self.src,
            dst: self.dst,
        }
    }

    /// Spend one hop of the TTL budget.
    ///
    /// Returns `false` when the datagram has expired and must be dropped rather than
    /// forwarded. A datagram that arrives with a TTL of 0 never had a hop to spend.
    pub fn decrement_ttl(&mut self) -> bool {
        match self.ttl.checked_sub(1) {
            Some(0) | None => {
                trace!(src = %self.src, dst = %self.dst, "datagram expired, dropping");
                self.ttl = 0;
                false
            }
            Some(remaining) => {
                self.ttl = remaining;
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dgram() -> Datagram {
        Datagram::new(
            Proto::Udp,
            "192.168.1.5:1234".parse().unwrap(),
            "203.0.113.7:9000".parse().unwrap(),
            vec![0],
        )
    }

    #[test]
    fn flow_key_matches_the_datagram() {
        let d = dgram();
        let key = d.flow_key();
        assert_eq!(key.proto, d.proto);
        assert_eq!(key.src, d.src);
        assert_eq!(key.dst, d.dst);
    }

    #[test]
    fn ttl_is_spent_one_hop_at_a_time() {
        let mut d = dgram().with_ttl(2);
        assert!(d.decrement_ttl());
        assert_eq!(d.ttl, 1);
        // last hop consumes the budget, so it must not be forwarded again
        assert!(!d.decrement_ttl());
        assert_eq!(d.ttl, 0);
    }

    #[test]
    fn a_dead_datagram_stays_dead() {
        let mut d = dgram().with_ttl(0);
        assert!(!d.decrement_ttl());
        assert_eq!(d.ttl, 0);
    }
}
