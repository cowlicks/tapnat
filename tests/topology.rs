//! End to end: real `UdxSocket`s behind real NATs on a simulated internet.
//!
//! This is what the crate exists for. The NAT unit tests pin the state machine down; these
//! check that the pieces compose into the situations holepunching actually has to survive.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use udx::UdxSocket;

use tapnat::{DropReason, NatConfig, NatDrop, Network};

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("test address should parse")
}

fn ip(s: &str) -> std::net::IpAddr {
    s.parse().expect("test ip should parse")
}

/// How far apart two peers are on the public side. Enough that a TTL of 5 dies in transit,
/// which is the property low-TTL punching depends on.
const WAN_HOPS: u8 = 8;

/// Nothing should arrive within this. Delivery is synchronous once the driver task runs, so
/// a datagram that has not landed by now is not coming.
const NOT_ARRIVING: Duration = Duration::from_millis(100);

async fn expect_nothing(sock: &UdxSocket) {
    if tokio::time::timeout(NOT_ARRIVING, sock.recv())
        .await
        .is_ok()
    {
        panic!("a datagram arrived that should have been dropped");
    }
}

/// Two peers, each behind their own NAT, plus a public node they can both reach. The shape
/// every holepunch starts from.
struct Topology {
    net: Network,
    alice: UdxSocket,
    bob: UdxSocket,
    server: UdxSocket,
    nat_a: tapnat::NatId,
    alice_internal: SocketAddr,
    server_addr: SocketAddr,
}

fn topology(config: NatConfig) -> io::Result<Topology> {
    let net = Network::new().with_wan_hops(WAN_HOPS);
    let (alice_internal, bob_internal) = (addr("192.168.1.5:1234"), addr("10.1.1.9:5678"));
    let server_addr = addr("198.51.100.10:49737");

    let nat_a = net.add_nat(ip("203.0.113.1"), config, 1);
    let nat_b = net.add_nat(ip("203.0.113.2"), config, 2);

    Ok(Topology {
        alice: UdxSocket::with_transport(net.bind_behind(nat_a, alice_internal)?),
        bob: UdxSocket::with_transport(net.bind_behind(nat_b, bob_internal)?),
        server: UdxSocket::with_transport(net.bind(server_addr)?),
        net,
        nat_a,
        alice_internal,
        server_addr,
    })
}

/// A NATed host reaches the public side, and is seen there as its external address.
///
/// This is why holepunching is needed at all: what the network sees is not what the host
/// knows about itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_natted_host_appears_as_its_external_address() -> io::Result<()> {
    let t = topology(NatConfig::port_restricted_cone())?;

    t.alice.send(t.server_addr, b"hello");
    let (seen_as, msg) = t.server.recv().await?;
    assert_eq!(msg, b"hello");

    assert_ne!(
        seen_as, t.alice_internal,
        "the server must not see a private address"
    );
    assert_eq!(seen_as.ip(), ip("203.0.113.1"), "it should see the NAT");
    assert_eq!(
        t.alice.local_addr()?,
        t.alice_internal,
        "while the host still only knows its own private address"
    );

    // And the reply gets back, because the outbound datagram opened a mapping.
    t.server.send(seen_as, b"hi back");
    let (from, msg) = t.alice.recv().await?;
    assert_eq!(msg, b"hi back");
    assert_eq!(from, t.server_addr);
    Ok(())
}

/// The state both peers are in before punching: nobody can reach them uninvited.
#[tokio::test(flavor = "multi_thread")]
async fn unsolicited_inbound_never_reaches_a_natted_host() -> io::Result<()> {
    let t = topology(NatConfig::port_restricted_cone())?;

    // Alice talks to the server, so a mapping exists and the port is guessable.
    t.alice.send(t.server_addr, b"hello");
    let (alice_external, _) = t.server.recv().await?;

    // Bob knows that address but Alice has never contacted him.
    t.bob.send(alice_external, b"let me in");
    expect_nothing(&t.alice).await;

    let filtered = t
        .net
        .dropped()
        .into_iter()
        .any(|d| d.reason == DropReason::Nat(NatDrop::Filtered));
    assert!(
        filtered,
        "the datagram should have been filtered by Alice's NAT"
    );
    Ok(())
}

/// The punch mechanism in isolation: a low TTL crosses the local NAT, creating the mapping
/// that is the entire point, then dies before reaching the peer.
#[tokio::test(flavor = "multi_thread")]
async fn a_low_ttl_punch_opens_the_mapping_without_reaching_the_peer() -> io::Result<()> {
    let t = topology(NatConfig::port_restricted_cone())?;

    t.alice.send(t.server_addr, b"hello");
    let (alice_external, _) = t.server.recv().await?;
    t.bob.send(t.server_addr, b"hello");
    let (bob_external, _) = t.server.recv().await?;

    t.alice.send_with_ttl(bob_external, b"punch", 5);
    expect_nothing(&t.bob).await;

    assert!(
        t.net
            .dropped()
            .iter()
            .any(|d| d.reason == DropReason::TtlExpired && d.datagram.payload == b"punch"),
        "the punch should have expired in transit"
    );
    assert_eq!(
        t.net
            .external_addr_for(t.nat_a, t.alice_internal, bob_external),
        Some(alice_external),
        "but it still opened the mapping it was sent to create"
    );
    Ok(())
}

/// The whole point. Both peers punch, both punches die in transit, and the connection then
/// works in a direction that would have been blocked a moment earlier.
#[tokio::test(flavor = "multi_thread")]
async fn mutual_punching_opens_a_path_that_was_previously_blocked() -> io::Result<()> {
    let t = topology(NatConfig::port_restricted_cone())?;

    // Both peers learn each other's external address the way the DHT would supply it.
    t.alice.send(t.server_addr, b"hello");
    let (alice_external, _) = t.server.recv().await?;
    t.bob.send(t.server_addr, b"hello");
    let (bob_external, _) = t.server.recv().await?;

    // Before punching, neither can reach the other.
    t.alice.send(bob_external, b"too early");
    expect_nothing(&t.bob).await;

    // Each punch dies in transit, but leaves its own NAT willing to accept the other.
    t.alice.send_with_ttl(bob_external, b"punch", 5);
    t.bob.send_with_ttl(alice_external, b"punch", 5);
    expect_nothing(&t.alice).await;
    expect_nothing(&t.bob).await;

    // Now the hole is open in both directions.
    t.alice.send(bob_external, b"connected");
    let (from, msg) = t.bob.recv().await?;
    assert_eq!(msg, b"connected");
    assert_eq!(from, alice_external);

    t.bob.send(alice_external, b"likewise");
    let (from, msg) = t.alice.recv().await?;
    assert_eq!(msg, b"likewise");
    assert_eq!(from, bob_external);
    Ok(())
}

/// Against a symmetric NAT the same sequence fails, because the port a third party reports
/// is not the port the peer will be talking to.
///
/// Both peers are symmetric here, which is the pairing hyperdht refuses outright: the table
/// in `js/hyperdht/lib/holepuncher.js:188` falls through to `return false` when both sides
/// are `FIREWALL.RANDOM`, and the connection relays instead. Neither side knows where to aim
/// and neither can make itself aimable. The 256-socket birthday attack answers the *mixed*
/// pairing, one symmetric side against one consistent one, which this topology does not
/// build.
#[tokio::test(flavor = "multi_thread")]
async fn mutual_punching_fails_against_a_symmetric_nat() -> io::Result<()> {
    let t = topology(NatConfig::symmetric())?;

    t.alice.send(t.server_addr, b"hello");
    let (alice_external, _) = t.server.recv().await?;
    t.bob.send(t.server_addr, b"hello");
    let (bob_external, _) = t.server.recv().await?;

    t.alice.send_with_ttl(bob_external, b"punch", 5);
    t.bob.send_with_ttl(alice_external, b"punch", 5);

    // The naive punch is not enough here.
    t.alice.send(bob_external, b"connected");
    expect_nothing(&t.bob).await;

    // And specifically because Bob's NAT rejected it, not for some unrelated reason. The
    // port Alice was told about was allocated for the server, so her datagram arrives at a
    // mapping that has never heard of her.
    let rejected = t
        .net
        .dropped()
        .into_iter()
        .filter(|d| d.datagram.payload == b"connected")
        .any(|d| {
            matches!(
                d.reason,
                DropReason::Nat(NatDrop::Filtered) | DropReason::Nat(NatDrop::NoMapping)
            )
        });
    assert!(
        rejected,
        "expected the NAT to reject it, not some other hop"
    );
    Ok(())
}

/// Two hosts on the same private network reach each other directly, without the NAT being
/// involved at all. This is the path hyperdht's `matchAddress` looks for.
#[tokio::test(flavor = "multi_thread")]
async fn lan_neighbours_talk_directly() -> io::Result<()> {
    let net = Network::new().with_wan_hops(WAN_HOPS);
    let nat = net.add_nat(ip("203.0.113.1"), NatConfig::port_restricted_cone(), 1);

    let a_addr = addr("192.168.1.5:1234");
    let b_addr = addr("192.168.1.9:5678");
    let a = UdxSocket::with_transport(net.bind_behind(nat, a_addr)?);
    let b = UdxSocket::with_transport(net.bind_behind(nat, b_addr)?);

    a.send(b_addr, b"neighbour");
    let (from, msg) = b.recv().await?;
    assert_eq!(msg, b"neighbour");
    assert_eq!(from, a_addr, "no translation should have happened");
    assert_eq!(
        net.nat_mapping_count(nat),
        0,
        "the NAT should not be involved"
    );
    Ok(())
}

/// Two LANs may legitimately use the same private addresses. They must not collide.
#[tokio::test(flavor = "multi_thread")]
async fn identical_private_addresses_on_different_lans_do_not_collide() -> io::Result<()> {
    let net = Network::new().with_wan_hops(WAN_HOPS);
    let same = addr("192.168.1.5:1234");
    let nat_a = net.add_nat(ip("203.0.113.1"), NatConfig::port_restricted_cone(), 1);
    let nat_b = net.add_nat(ip("203.0.113.2"), NatConfig::port_restricted_cone(), 2);

    let a = UdxSocket::with_transport(net.bind_behind(nat_a, same)?);
    let _b = UdxSocket::with_transport(net.bind_behind(nat_b, same)?);
    let server = UdxSocket::with_transport(net.bind(addr("198.51.100.10:49737"))?);

    a.send(addr("198.51.100.10:49737"), b"from lan a");
    let (seen_as, msg) = server.recv().await?;
    assert_eq!(msg, b"from lan a");
    assert_eq!(seen_as.ip(), ip("203.0.113.1"));
    Ok(())
}
