//! A configurable NAT device.
//!
//! [`Nat`] is a plain state machine: datagrams go in, translated datagrams or a drop reason
//! come out. It owns no sockets and does no I/O, so every behaviour below is testable
//! directly, which matters because the interesting bugs live in the combinations rather
//! than in any single axis.
//!
//! Configuration follows the RFC 4787 vocabulary rather than the folklore
//! full-cone / restricted-cone / symmetric taxonomy. Those names each conflate a mapping
//! behaviour with a filtering behaviour, and real devices mix them freely.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use rand::{RngExt as _, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tracing::trace;

use crate::Datagram;

/// How the external port is chosen when a new mapping is created.
///
/// This is the axis that decides the hardest holepunching paths. A puncher classifies the
/// NAT it is behind from the addresses peers report seeing, and against a random allocator
/// it falls back to opening hundreds of sockets and hoping for a birthday collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortAllocation {
    /// Reuse the internal port when it is free. Falls back to [`Self::Sequential`] when not.
    Preserve,
    /// Hand out ports in ascending order.
    Sequential,
    /// Pick uniformly at random from the ephemeral range.
    Random,
}

/// Which datagrams share one external port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingBehavior {
    /// One external port per internal socket, whoever it is talking to.
    ///
    /// The precondition for straightforward holepunching: the address a peer reports
    /// seeing is the address any other peer can reach.
    EndpointIndependent,
    /// A separate external port per destination address.
    AddressDependent,
    /// A separate external port per destination address and port.
    ///
    /// The "symmetric" case. The external port a third party reports is not the one your
    /// peer will see, so the puncher has to guess.
    AddressAndPortDependent,
}

/// Which inbound datagrams are allowed through an existing mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilteringBehavior {
    /// Anyone may use the mapping once it exists.
    EndpointIndependent,
    /// Only hosts this mapping has sent to.
    AddressDependent,
    /// Only exact address and port pairs this mapping has sent to.
    AddressAndPortDependent,
}

/// Why a datagram did not make it through the NAT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatDrop {
    /// The hop budget ran out here. This is what a low-TTL punch is supposed to hit.
    TtlExpired,
    /// Inbound datagram with no mapping for the port it was addressed to.
    NoMapping,
    /// A mapping exists, but the filtering rule rejects this sender.
    Filtered,
    /// No external port was free to allocate.
    PortExhausted,
    /// Addressed to this NAT's external address from inside, with hairpinning disabled.
    HairpinningUnsupported,
}

/// What the NAT decided to do with a datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Send this on out of the far side.
    Forward(Datagram),
    /// A LAN host reached another LAN host via the external address. Send this back into
    /// the LAN rather than out to the WAN.
    Hairpin(Datagram),
    /// Discarded, for this reason.
    Drop(NatDrop),
}

/// How a [`Nat`] behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatConfig {
    /// Which datagrams share one external port.
    pub mapping: MappingBehavior,
    /// Which inbound datagrams an existing mapping accepts.
    pub filtering: FilteringBehavior,
    /// How external ports are chosen.
    pub allocation: PortAllocation,
    /// How long a mapping survives without use.
    pub mapping_lifetime: Duration,
    /// Whether an inbound datagram counts as use, keeping the mapping alive.
    pub refresh_on_inbound: bool,
    /// Whether a LAN host can reach another LAN host via the external address.
    pub hairpinning: bool,
    /// Ephemeral port range to allocate from, inclusive.
    pub port_range: (u16, u16),
}

impl Default for NatConfig {
    /// The friendliest plausible device: endpoint-independent both ways, port-preserving.
    ///
    /// Holepunching should always succeed against this, so it makes a good baseline to
    /// measure the harder configurations against.
    fn default() -> Self {
        Self {
            mapping: MappingBehavior::EndpointIndependent,
            filtering: FilteringBehavior::EndpointIndependent,
            allocation: PortAllocation::Preserve,
            mapping_lifetime: Duration::from_secs(120),
            refresh_on_inbound: true,
            hairpinning: true,
            port_range: (1024, 65535),
        }
    }
}

impl NatConfig {
    /// The textbook "full cone": one port per internal socket, open to anyone.
    pub fn full_cone() -> Self {
        Self::default()
    }

    /// The textbook "symmetric": a fresh random port per destination, and only the
    /// destination it was created for may reply. The hard case for holepunching.
    pub fn symmetric() -> Self {
        Self {
            mapping: MappingBehavior::AddressAndPortDependent,
            filtering: FilteringBehavior::AddressAndPortDependent,
            allocation: PortAllocation::Random,
            ..Self::default()
        }
    }

    /// "Port-restricted cone": a stable external port, but only hosts you have sent to may
    /// use it. Punchable, and the most common real-world case.
    pub fn port_restricted_cone() -> Self {
        Self {
            mapping: MappingBehavior::EndpointIndependent,
            filtering: FilteringBehavior::AddressAndPortDependent,
            ..Self::default()
        }
    }
}

/// Identifies which mapping a datagram belongs to, per [`MappingBehavior`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MappingKey {
    internal: SocketAddr,
    /// `None` when mapping is endpoint-independent.
    remote_ip: Option<IpAddr>,
    /// `None` unless mapping is address-and-port-dependent.
    remote_port: Option<u16>,
}

impl MappingBehavior {
    fn key(self, internal: SocketAddr, remote: SocketAddr) -> MappingKey {
        match self {
            Self::EndpointIndependent => MappingKey {
                internal,
                remote_ip: None,
                remote_port: None,
            },
            Self::AddressDependent => MappingKey {
                internal,
                remote_ip: Some(remote.ip()),
                remote_port: None,
            },
            Self::AddressAndPortDependent => MappingKey {
                internal,
                remote_ip: Some(remote.ip()),
                remote_port: Some(remote.port()),
            },
        }
    }
}

impl FilteringBehavior {
    fn permits(self, contacted: &HashSet<SocketAddr>, sender: SocketAddr) -> bool {
        match self {
            Self::EndpointIndependent => true,
            Self::AddressDependent => contacted.iter().any(|c| c.ip() == sender.ip()),
            Self::AddressAndPortDependent => contacted.contains(&sender),
        }
    }
}

#[derive(Debug)]
struct Mapping {
    internal: SocketAddr,
    external_port: u16,
    /// Destinations this mapping has sent to, which is what filtering consults.
    contacted: HashSet<SocketAddr>,
    last_used: Duration,
}

/// A NAT device sitting between a LAN and a WAN.
///
/// Feed LAN-side datagrams to [`outbound`](Self::outbound) and WAN-side ones to
/// [`inbound`](Self::inbound). The NAT is a router, so both directions cost a hop.
///
/// Time is passed in rather than read from a clock, so mapping expiry is exactly as
/// deterministic as the rest of the model.
#[derive(Debug)]
pub struct Nat {
    config: NatConfig,
    external_ip: IpAddr,
    mappings: HashMap<MappingKey, Mapping>,
    /// Reverse index, so an inbound datagram can find its mapping by port.
    by_port: HashMap<u16, MappingKey>,
    /// ChaCha8 specifically: its output is fixed by the algorithm, so a seed replays the
    /// same port sequence across versions. `StdRng` explicitly does not promise that, and
    /// reproducing a failed punch is the whole reason the seed exists.
    rng: ChaCha8Rng,
    next_port: u16,
}

impl Nat {
    /// A NAT presenting `external_ip` to the WAN, with ports drawn from `seed`.
    pub fn new(external_ip: IpAddr, config: NatConfig, seed: u64) -> Self {
        Self {
            external_ip,
            next_port: config.port_range.0,
            config,
            mappings: HashMap::new(),
            by_port: HashMap::new(),
            rng: ChaCha8Rng::seed_from_u64(seed),
        }
    }

    /// The address this NAT presents to the WAN.
    pub fn external_ip(&self) -> IpAddr {
        self.external_ip
    }

    /// How this NAT is configured.
    pub fn config(&self) -> &NatConfig {
        &self.config
    }

    /// How many mappings are currently held open.
    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }

    /// The external address an internal socket currently appears as, if it has a mapping
    /// for `remote`.
    ///
    /// This is what a peer on the WAN would report seeing, so it is how a test checks what
    /// the NAT looks like from outside.
    pub fn external_addr_for(
        &self,
        internal: SocketAddr,
        remote: SocketAddr,
    ) -> Option<SocketAddr> {
        let key = self.config.mapping.key(internal, remote);
        self.mappings
            .get(&key)
            .map(|m| SocketAddr::new(self.external_ip, m.external_port))
    }

    /// Translate a datagram on its way out of the LAN.
    pub fn outbound(&mut self, mut datagram: Datagram, now: Duration) -> Verdict {
        self.expire(now);

        if !datagram.decrement_ttl() {
            return Verdict::Drop(NatDrop::TtlExpired);
        }

        // A LAN host addressing our own external address is trying to reach another LAN
        // host the long way round.
        if datagram.dst.ip() == self.external_ip {
            return self.hairpin(datagram, now);
        }

        let key = self.config.mapping.key(datagram.src, datagram.dst);
        let external_port = match self.mapping_for(key, datagram.src, now) {
            Some(port) => port,
            None => return Verdict::Drop(NatDrop::PortExhausted),
        };

        let mapping = self
            .mappings
            .get_mut(&key)
            .expect("mapping was just ensured to exist");
        mapping.contacted.insert(datagram.dst);
        mapping.last_used = now;

        trace!(
            internal = %datagram.src,
            external = %external_port,
            dst = %datagram.dst,
            "outbound translation"
        );
        datagram.src = SocketAddr::new(self.external_ip, external_port);
        Verdict::Forward(datagram)
    }

    /// Translate a datagram arriving from the WAN.
    pub fn inbound(&mut self, mut datagram: Datagram, now: Duration) -> Verdict {
        self.expire(now);

        if !datagram.decrement_ttl() {
            return Verdict::Drop(NatDrop::TtlExpired);
        }

        let Some(key) = self.by_port.get(&datagram.dst.port()).copied() else {
            return Verdict::Drop(NatDrop::NoMapping);
        };
        let Some(mapping) = self.mappings.get_mut(&key) else {
            return Verdict::Drop(NatDrop::NoMapping);
        };

        if !self
            .config
            .filtering
            .permits(&mapping.contacted, datagram.src)
        {
            trace!(from = %datagram.src, "inbound filtered");
            return Verdict::Drop(NatDrop::Filtered);
        }

        if self.config.refresh_on_inbound {
            mapping.last_used = now;
        }

        datagram.dst = mapping.internal;
        Verdict::Forward(datagram)
    }

    /// A LAN host reaching the external address. Loops back if hairpinning is on.
    fn hairpin(&mut self, mut datagram: Datagram, now: Duration) -> Verdict {
        if !self.config.hairpinning {
            return Verdict::Drop(NatDrop::HairpinningUnsupported);
        }
        let Some(key) = self.by_port.get(&datagram.dst.port()).copied() else {
            return Verdict::Drop(NatDrop::NoMapping);
        };
        let Some(target) = self.mappings.get(&key).map(|m| m.internal) else {
            return Verdict::Drop(NatDrop::NoMapping);
        };

        // The sender is still translated: a hairpinned datagram appears to the receiver to
        // come from the external address, which is what makes hairpinning observable.
        let sender_key = self.config.mapping.key(datagram.src, datagram.dst);
        let Some(port) = self.mapping_for(sender_key, datagram.src, now) else {
            return Verdict::Drop(NatDrop::PortExhausted);
        };
        if let Some(m) = self.mappings.get_mut(&sender_key) {
            m.contacted.insert(datagram.dst);
            m.last_used = now;
        }

        datagram.src = SocketAddr::new(self.external_ip, port);
        datagram.dst = target;
        Verdict::Hairpin(datagram)
    }

    /// The external port for `key`, creating a mapping if there is not one already.
    fn mapping_for(&mut self, key: MappingKey, internal: SocketAddr, now: Duration) -> Option<u16> {
        if let Some(mapping) = self.mappings.get(&key) {
            return Some(mapping.external_port);
        }
        let port = self.allocate_port(internal.port())?;
        self.mappings.insert(
            key,
            Mapping {
                internal,
                external_port: port,
                contacted: HashSet::new(),
                last_used: now,
            },
        );
        self.by_port.insert(port, key);
        Some(port)
    }

    fn allocate_port(&mut self, internal_port: u16) -> Option<u16> {
        let (low, high) = self.config.port_range;

        match self.config.allocation {
            PortAllocation::Preserve => {
                if internal_port >= low && !self.by_port.contains_key(&internal_port) {
                    return Some(internal_port);
                }
                self.scan_from(self.next_port)
            }
            PortAllocation::Sequential => self.scan_from(self.next_port),
            PortAllocation::Random => {
                // Bounded tries, then fall back to a scan so a nearly-full table still
                // succeeds rather than failing probabilistically.
                for _ in 0..32 {
                    let port = self.rng.random_range(low..=high);
                    if !self.by_port.contains_key(&port) {
                        return Some(port);
                    }
                }
                self.scan_from(low)
            }
        }
    }

    /// First free port at or after `start`, wrapping once through the range.
    fn scan_from(&mut self, start: u16) -> Option<u16> {
        let (low, high) = self.config.port_range;
        let span = u32::from(high - low) + 1;
        let start = start.max(low);
        for offset in 0..span {
            let port = low + (((u32::from(start - low) + offset) % span) as u16);
            if !self.by_port.contains_key(&port) {
                self.next_port = if port == high { low } else { port + 1 };
                return Some(port);
            }
        }
        None
    }

    /// Forget mappings that have gone unused for longer than the configured lifetime.
    fn expire(&mut self, now: Duration) {
        let lifetime = self.config.mapping_lifetime;
        let by_port = &mut self.by_port;
        self.mappings.retain(|_, mapping| {
            let alive = now.saturating_sub(mapping.last_used) <= lifetime;
            if !alive {
                by_port.remove(&mapping.external_port);
            }
            alive
        });
    }
}
