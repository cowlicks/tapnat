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

The unit is a **datagram** (`src`, `dst`, `ttl`, `payload`), not an IP packet. That is the
whole of what a UDP holepunching path observes, and it avoids IP headers, checksums, and
fragmentation that no test would exercise.

The cost of this choice is that a real TCP stack cannot run over it, since TCP
implementations speak IP. That is deliberate: the intended consumer
([hyperdht](https://github.com/holepunchto/hyperdht) via `udx`) is UDP end to end. Flows
carry a protocol tag anyway, so adding TCP later means adding a mapping-lifetime rule
rather than rewriting the NAT model.

## Planned NAT model

Configured along the RFC 4787 axes rather than the folklore full-cone/restricted/symmetric
taxonomy, because it is the combinations that matter:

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

# Usage

## Formatting

`rustfmt` needs nightly for the settings in `.rustfmt.toml`
([more info](https://github.com/rust-lang/rustfmt?tab=readme-ov-file#on-the-nightly-toolchain)):
`cargo +nightly fmt`.

## Releasing

`cargo release ...`, driven by `release.toml`.
