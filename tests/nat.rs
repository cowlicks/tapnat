//! Behaviour of the NAT state machine, one RFC 4787 axis at a time.
//!
//! These drive [`Nat`] directly rather than through a network, because the interesting
//! cases are combinations of configuration and are far easier to pin down without sockets
//! and scheduling in the way.

use std::net::SocketAddr;
use std::time::Duration;

use tapnat::{
    Datagram, FilteringBehavior, MappingBehavior, Nat, NatConfig, NatDrop, PortAllocation, Proto,
    Verdict,
};

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("test address should parse")
}

/// A datagram from `src` to `dst` with plenty of hop budget.
fn dgram(src: &str, dst: &str) -> Datagram {
    Datagram::new(Proto::Udp, addr(src), addr(dst), b"x".to_vec())
}

fn nat(config: NatConfig) -> Nat {
    Nat::new(addr("203.0.113.1:0").ip(), config, 0xDEADBEEF)
}

const T0: Duration = Duration::ZERO;

/// Unwrap a forwarded datagram, or fail loudly with the drop reason.
fn forwarded(verdict: Verdict) -> Datagram {
    match verdict {
        Verdict::Forward(d) => d,
        other => panic!("expected the datagram to be forwarded, got {other:?}"),
    }
}

fn dropped(verdict: Verdict) -> NatDrop {
    match verdict {
        Verdict::Drop(reason) => reason,
        other => panic!("expected the datagram to be dropped, got {other:?}"),
    }
}

// ---------------------------------------------------------------- mapping behaviour

/// The precondition for straightforward holepunching: the address one peer reports seeing
/// is the address every other peer can reach.
#[test]
fn endpoint_independent_mapping_reuses_one_port_for_every_destination() {
    let mut n = nat(NatConfig {
        mapping: MappingBehavior::EndpointIndependent,
        ..NatConfig::default()
    });

    let a = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));
    let b = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.8:9001"), T0));

    assert_eq!(
        a.src, b.src,
        "same internal socket should keep one external port"
    );
    assert_eq!(n.mapping_count(), 1);
}

/// The hard case. What a third party reports seeing is not what your peer will see, so a
/// puncher has to guess the port.
#[test]
fn address_and_port_dependent_mapping_allocates_per_destination() {
    let mut n = nat(NatConfig::symmetric());

    let a = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));
    let b = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9001"), T0));

    assert_ne!(
        a.src.port(),
        b.src.port(),
        "a different destination port should get a different mapping"
    );
    assert_eq!(n.mapping_count(), 2);
}

/// The middle case: keyed on the destination host but not its port.
#[test]
fn address_dependent_mapping_keys_on_host_only() {
    let mut n = nat(NatConfig {
        mapping: MappingBehavior::AddressDependent,
        ..NatConfig::default()
    });

    let a = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));
    let same_host = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9001"), T0));
    let other_host = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.8:9000"), T0));

    assert_eq!(a.src.port(), same_host.src.port());
    assert_ne!(a.src.port(), other_host.src.port());
}

// ---------------------------------------------------------------- filtering behaviour

#[test]
fn endpoint_independent_filtering_admits_a_stranger() {
    let mut n = nat(NatConfig::full_cone());
    let out = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));

    // Someone the LAN host has never contacted.
    let reply = Datagram::new(Proto::Udp, addr("203.0.113.99:1"), out.src, b"x".to_vec());
    let delivered = forwarded(n.inbound(reply, T0));
    assert_eq!(delivered.dst, addr("192.168.1.5:1234"));
}

#[test]
fn address_dependent_filtering_admits_a_new_port_from_a_known_host() {
    let mut n = nat(NatConfig {
        filtering: FilteringBehavior::AddressDependent,
        ..NatConfig::default()
    });
    let out = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));

    let same_host_new_port = Datagram::new(
        Proto::Udp,
        addr("198.51.100.7:9999"),
        out.src,
        b"x".to_vec(),
    );
    forwarded(n.inbound(same_host_new_port, T0));

    let other_host = Datagram::new(
        Proto::Udp,
        addr("198.51.100.8:9000"),
        out.src,
        b"x".to_vec(),
    );
    assert_eq!(dropped(n.inbound(other_host, T0)), NatDrop::Filtered);
}

#[test]
fn address_and_port_dependent_filtering_admits_only_the_exact_peer() {
    let mut n = nat(NatConfig::port_restricted_cone());
    let out = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));

    let exact = Datagram::new(
        Proto::Udp,
        addr("198.51.100.7:9000"),
        out.src,
        b"x".to_vec(),
    );
    forwarded(n.inbound(exact, T0));

    let same_host_new_port = Datagram::new(
        Proto::Udp,
        addr("198.51.100.7:9001"),
        out.src,
        b"x".to_vec(),
    );
    assert_eq!(
        dropped(n.inbound(same_host_new_port, T0)),
        NatDrop::Filtered
    );
}

/// Unsolicited inbound with nothing open for it. This is the state both peers are in
/// before punching starts.
#[test]
fn inbound_without_a_mapping_is_dropped() {
    let mut n = nat(NatConfig::default());
    let unsolicited = Datagram::new(
        Proto::Udp,
        addr("198.51.100.7:9000"),
        addr("203.0.113.1:40000"),
        b"x".to_vec(),
    );
    assert_eq!(dropped(n.inbound(unsolicited, T0)), NatDrop::NoMapping);
}

// ---------------------------------------------------------------- TTL

/// The holepunch mechanism: a punch sent with just enough TTL to cross the local NAT opens
/// the mapping and then dies, instead of reaching the peer.
#[test]
fn a_low_ttl_punch_opens_the_mapping_then_expires_at_the_next_hop() {
    let mut n = nat(NatConfig::port_restricted_cone());

    let mut punch = dgram("192.168.1.5:1234", "198.51.100.7:9000");
    punch.ttl = 2;
    let out = forwarded(n.outbound(punch, T0));

    // Crossed this NAT, so the mapping now exists...
    assert_eq!(out.ttl, 1, "the NAT is a hop and must decrement");
    assert_eq!(
        n.external_addr_for(addr("192.168.1.5:1234"), addr("198.51.100.7:9000")),
        Some(out.src),
        "the mapping the punch existed to create"
    );

    // ...but one more hop and it is gone, so the peer never sees it.
    let mut next_hop = nat(NatConfig::default());
    assert_eq!(dropped(next_hop.outbound(out, T0)), NatDrop::TtlExpired);
}

#[test]
fn a_dead_datagram_does_not_cross() {
    let mut n = nat(NatConfig::default());
    let mut spent = dgram("192.168.1.5:1234", "198.51.100.7:9000");
    spent.ttl = 1;
    assert_eq!(dropped(n.outbound(spent, T0)), NatDrop::TtlExpired);
    assert_eq!(
        n.mapping_count(),
        0,
        "a dropped datagram must not open a mapping"
    );
}

// ---------------------------------------------------------------- mapping lifetime

#[test]
fn a_mapping_expires_once_it_goes_unused() {
    let lifetime = Duration::from_secs(30);
    let mut n = nat(NatConfig {
        mapping_lifetime: lifetime,
        ..NatConfig::default()
    });
    let out = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));

    let reply = || {
        Datagram::new(
            Proto::Udp,
            addr("198.51.100.7:9000"),
            out.src,
            b"x".to_vec(),
        )
    };
    forwarded(n.inbound(reply(), lifetime));

    let past_it = lifetime + Duration::from_secs(1);
    assert_eq!(dropped(n.inbound(reply(), past_it * 2)), NatDrop::NoMapping);
}

#[test]
fn inbound_traffic_can_hold_a_mapping_open() {
    let lifetime = Duration::from_secs(30);
    let config = NatConfig {
        mapping_lifetime: lifetime,
        refresh_on_inbound: true,
        ..NatConfig::default()
    };
    let mut n = nat(config);
    let out = forwarded(n.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));
    let reply = || {
        Datagram::new(
            Proto::Udp,
            addr("198.51.100.7:9000"),
            out.src,
            b"x".to_vec(),
        )
    };

    // Keep touching it from outside, past what the lifetime would otherwise allow.
    for step in 1..=4 {
        forwarded(n.inbound(reply(), lifetime * step / 2));
    }
    assert_eq!(n.mapping_count(), 1);

    // A NAT that does not count inbound as use would have let it lapse by now.
    let mut strict = nat(NatConfig {
        refresh_on_inbound: false,
        ..config
    });
    let out = forwarded(strict.outbound(dgram("192.168.1.5:1234", "198.51.100.7:9000"), T0));
    let reply = || {
        Datagram::new(
            Proto::Udp,
            addr("198.51.100.7:9000"),
            out.src,
            b"x".to_vec(),
        )
    };
    forwarded(strict.inbound(reply(), lifetime));
    assert_eq!(
        dropped(strict.inbound(reply(), lifetime * 3)),
        NatDrop::NoMapping
    );
}

// ---------------------------------------------------------------- port allocation

#[test]
fn port_preserving_keeps_the_internal_port() {
    let mut n = nat(NatConfig {
        allocation: PortAllocation::Preserve,
        ..NatConfig::default()
    });
    let out = forwarded(n.outbound(dgram("192.168.1.5:5555", "198.51.100.7:9000"), T0));
    assert_eq!(out.src.port(), 5555);
}

#[test]
fn port_preserving_falls_back_when_the_port_is_taken() {
    let mut n = nat(NatConfig {
        allocation: PortAllocation::Preserve,
        ..NatConfig::default()
    });
    let first = forwarded(n.outbound(dgram("192.168.1.5:5555", "198.51.100.7:9000"), T0));
    // A second host wanting the same internal port cannot have it.
    let second = forwarded(n.outbound(dgram("192.168.1.6:5555", "198.51.100.7:9000"), T0));

    assert_eq!(first.src.port(), 5555);
    assert_ne!(second.src.port(), 5555);
}

#[test]
fn sequential_allocation_ascends() {
    let mut n = nat(NatConfig {
        allocation: PortAllocation::Sequential,
        port_range: (40000, 40010),
        ..NatConfig::default()
    });

    let ports: Vec<u16> = (0..3)
        .map(|i| {
            let d = dgram(&format!("192.168.1.{}:1234", 5 + i), "198.51.100.7:9000");
            forwarded(n.outbound(d, T0)).src.port()
        })
        .collect();

    assert_eq!(ports, vec![40000, 40001, 40002]);
}

/// Reproducibility is the point of seeding: a punch that fails against a random-allocating
/// NAT has to fail the same way when you run it again.
#[test]
fn random_allocation_is_reproducible_from_its_seed() {
    let config = NatConfig {
        allocation: PortAllocation::Random,
        ..NatConfig::symmetric()
    };
    let ports = |seed: u64| -> Vec<u16> {
        let mut n = Nat::new(addr("203.0.113.1:0").ip(), config, seed);
        (0..16)
            .map(|i| {
                let d = dgram("192.168.1.5:1234", &format!("198.51.100.7:{}", 9000 + i));
                forwarded(n.outbound(d, T0)).src.port()
            })
            .collect()
    };

    assert_eq!(ports(42), ports(42), "same seed must replay exactly");
    assert_ne!(ports(42), ports(43), "different seeds should diverge");
}

// ---------------------------------------------------------------- hairpinning

#[test]
fn hairpinning_loops_a_lan_host_back_to_another() {
    let mut n = nat(NatConfig {
        hairpinning: true,
        ..NatConfig::default()
    });
    // Open a mapping for the target so there is something to hairpin to.
    let target = forwarded(n.outbound(dgram("192.168.1.9:7777", "198.51.100.7:9000"), T0));

    let via_external = Datagram::new(
        Proto::Udp,
        addr("192.168.1.5:1234"),
        target.src,
        b"x".to_vec(),
    );
    match n.outbound(via_external, T0) {
        Verdict::Hairpin(d) => {
            assert_eq!(d.dst, addr("192.168.1.9:7777"), "should reach the LAN host");
            assert_eq!(
                d.src.ip(),
                n.external_ip(),
                "and appear to come from outside"
            );
        }
        other => panic!("expected a hairpin, got {other:?}"),
    }
}

#[test]
fn hairpinning_can_be_switched_off() {
    let mut n = nat(NatConfig {
        hairpinning: false,
        ..NatConfig::default()
    });
    let target = forwarded(n.outbound(dgram("192.168.1.9:7777", "198.51.100.7:9000"), T0));

    let via_external = Datagram::new(
        Proto::Udp,
        addr("192.168.1.5:1234"),
        target.src,
        b"x".to_vec(),
    );
    assert_eq!(
        dropped(n.outbound(via_external, T0)),
        NatDrop::HairpinningUnsupported
    );
}
