# tapnat

Simulated NAT devices for deterministic testing of UDP holepunching.

Holepunching is difficult to test because the behaviour under test lives in someone
else's router. `tapnat` moves that router into the test process: you describe a topology
of hosts, NATs, and public nodes, then drive it deterministically instead of hoping a real
network reproduces the case you care about.

## Status

Working. The primitives, the NAT state machine and the simulated network are all in place,
and real `UdxSocket`s run over it: `tests/topology.rs` punches a hole through two NATs, and
`dht-rpc` runs a DHT node behind one. Not published, because it depends on an unreleased
`udx`. See `PLAN.md` for the detailed record of what is built and what is left.

## Layer

The purpose of this crate is to test holepunching, so we are working with fields from both
the IP layer and the transport layer, specifically UDP. The main packet struct carries:

- **source and destination socket** - combining address from IP and port from UDP: `src`
  and `dst`
- **TTL** (hop limit in IPv6) - `ttl`
- **protocol** - `proto`, fixed to `Udp` for now
- **data** - the UDP `payload`

Everything else in both headers is left out: version, IHL, length, flags, fragment offset,
and the checksums. None of it changes what a NAT or a punch does, and leaving it out means
there is no fragmentation or checksum arithmetic to get wrong.

The cost is that a real TCP stack cannot run over this, since TCP implementations speak
IP. That is deliberate: the intended consumer
([hyperdht](https://github.com/holepunchto/hyperdht) via `udx`) is UDP end to end. Flows
carry a protocol tag anyway, so modelling TCP later means adding a mapping-lifetime rule
rather than rewriting the NAT model.

## NAT model

Configured along the RFC 4787 axes rather than the folklore
full-cone/restricted/symmetric taxonomy, because it is the combinations that matter. Those
three names are available as presets (`NatConfig::full_cone`, `port_restricted_cone`,
`symmetric`), but each of them is just a point in this space:

- **Mapping behaviour**: endpoint-independent / address-dependent / address-and-port-dependent
- **Filtering behaviour**: the same three, configured independently
- **Port allocation**: preserve-port / sequential / random, from a seeded RNG
- **Mapping lifetime**, and whether inbound traffic refreshes it
- **Hairpinning**: on or off

Port allocation gets particular attention. A holepuncher classifies its own NAT from
address samples and falls back to a birthday attack across many sockets against a
random-allocating NAT. Those are the hardest paths to get right and they are decided
entirely by the allocator, so its RNG is seeded and a failed punch is reproducible.

## TTL

Punch packets are sent with a deliberately low TTL (hyperdht uses 5) so they open the
local NAT binding but die before the remote's firewall logs an unsolicited inbound
packet. That is the mechanism, not an optimisation, so datagrams carry a TTL and
forwarding decrements it.

## Usage

Describe a topology, bind real `UdxSocket`s onto it, and drive them as normal:

```rust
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
```

`net.log()` records every datagram that entered the network and `net.dropped()` records the
discarded ones with the NAT verdict that killed them, which is how you assert that a punch
did *not* arrive. Time is passed in with `net.advance()` rather than read from a clock, so
mapping expiry is as deterministic as the rest. See `tests/topology.rs` for the full
punching sequence.

## Formatting

`rustfmt` needs nightly for the settings in `.rustfmt.toml`
([more info](https://github.com/rust-lang/rustfmt?tab=readme-ov-file#on-the-nightly-toolchain)):
`cargo +nightly fmt`.

## Releasing

`cargo release ...`, driven by `release.toml`.
