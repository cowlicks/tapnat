//! A real [`UdxSocket`] has to run on a [`Network`] with nothing about its behaviour
//! changing, since every NAT test built later depends on that being true.

use std::io;
use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use udx::UdxSocket;

use tapnat::{DropReason, Network};

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("test address should parse")
}

/// Two sockets on a simulated network, exchanging raw datagrams both ways.
#[tokio::test(flavor = "multi_thread")]
async fn sockets_exchange_datagrams_over_the_network() -> io::Result<()> {
    let net = Network::new();
    let (a_addr, b_addr) = (addr("10.0.0.1:4000"), addr("10.0.0.2:4000"));

    let a = UdxSocket::with_transport(net.bind(a_addr)?);
    let b = UdxSocket::with_transport(net.bind(b_addr)?);

    // The socket reports the simulated address, not a real one.
    assert_eq!(a.local_addr()?, a_addr);

    a.send(b_addr, b"ping");
    let (from, msg) = b.recv().await?;
    assert_eq!(msg, b"ping");
    assert_eq!(from, a_addr);

    b.send(a_addr, b"pong");
    let (from, msg) = a.recv().await?;
    assert_eq!(msg, b"pong");
    assert_eq!(from, b_addr);
    Ok(())
}

/// Not just datagrams: the whole udx stack, streams and congestion control included, has to
/// work over the simulated wire.
#[tokio::test(flavor = "multi_thread")]
async fn udx_streams_work_over_the_network() -> io::Result<()> {
    let net = Network::new();
    let (a_addr, b_addr) = (addr("10.0.0.1:4000"), addr("10.0.0.2:4000"));

    let a = UdxSocket::with_transport(net.bind(a_addr)?);
    let b = UdxSocket::with_transport(net.bind(b_addr)?);
    let mut stream_a = a.connect(b_addr, 1, 2)?;
    let mut stream_b = b.connect(a_addr, 2, 1)?;

    // Enough to span many datagrams, so this exercises sequencing and reassembly rather
    // than a single lucky packet.
    const LEN: usize = 256 * 1024;
    let reader = tokio::spawn(async move {
        let mut sink = vec![0u8; LEN];
        stream_b.read_exact(&mut sink).await.map(|_| sink)
    });
    stream_a.write_all(&vec![0xab; LEN]).await?;

    let received = reader.await.expect("reader panicked")?;
    assert_eq!(received.len(), LEN);
    assert!(received.iter().all(|&b| b == 0xab), "payload corrupted");
    Ok(())
}

/// The hop budget has to survive from the public API into the simulated datagram, or the
/// NAT model has nothing to decrement.
#[tokio::test(flavor = "multi_thread")]
async fn send_with_ttl_reaches_the_simulated_datagram() -> io::Result<()> {
    let net = Network::new();
    let (a_addr, b_addr) = (addr("10.0.0.1:4000"), addr("10.0.0.2:4000"));

    let a = UdxSocket::with_transport(net.bind(a_addr)?);
    let b = UdxSocket::with_transport(net.bind(b_addr)?);

    a.send_with_ttl(b_addr, b"punch", 5);
    let (_, msg) = b.recv().await?;
    assert_eq!(msg, b"punch");

    let punch = net
        .log()
        .into_iter()
        .find(|d| d.payload == b"punch")
        .expect("the punch should be in the network log");
    assert_eq!(punch.ttl, 5, "low TTL did not reach the simulated datagram");
    assert_eq!(punch.src, a_addr);
    assert_eq!(punch.dst, b_addr);

    // And the default path is still the default.
    a.send(b_addr, b"plain");
    b.recv().await?;
    let plain = net
        .log()
        .into_iter()
        .find(|d| d.payload == b"plain")
        .expect("the plain send should be in the network log");
    assert_eq!(plain.ttl, tapnat::DEFAULT_TTL);
    Ok(())
}

/// A datagram addressed to nothing is recorded rather than silently vanishing, so tests can
/// assert on what failed to arrive.
#[tokio::test(flavor = "multi_thread")]
async fn datagrams_to_an_unbound_address_are_recorded() -> io::Result<()> {
    let net = Network::new();
    let (a_addr, b_addr) = (addr("10.0.0.1:4000"), addr("10.0.0.2:4000"));
    let nowhere = addr("203.0.113.9:9999");

    let a = UdxSocket::with_transport(net.bind(a_addr)?);
    let b = UdxSocket::with_transport(net.bind(b_addr)?);

    a.send(nowhere, b"lost");
    // Same socket, so this is queued behind the one above and its arrival means the first
    // has already been processed. Avoids sleeping to wait for a negative.
    a.send(b_addr, b"landed");
    let (_, msg) = b.recv().await?;
    assert_eq!(msg, b"landed");

    let dropped = net.dropped();
    assert_eq!(
        dropped.len(),
        1,
        "expected exactly one undeliverable datagram"
    );
    assert_eq!(dropped[0].datagram.payload, b"lost");
    assert_eq!(dropped[0].datagram.dst, nowhere);
    assert_eq!(dropped[0].reason, DropReason::NoSuchHost);
    Ok(())
}

/// Binding the same address twice fails the way a real bind would.
#[tokio::test(flavor = "multi_thread")]
async fn rebinding_an_address_fails() {
    let net = Network::new();
    let a = addr("10.0.0.1:4000");
    let _first = net.bind(a).expect("first bind should succeed");
    let err = net.bind(a).expect_err("second bind should fail");
    assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
}
