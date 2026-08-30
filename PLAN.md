# tapnat plan and progress

Living record of what this crate is for, what is built, and what is left. Update it as
things land.

## Goal

Implement UDP holepunching in the Rust `hyperswarm` stack (`hdht`), which today stubs it
out: `hdht/src/adht.rs:369` is `values::PEER_HOLEPUNCH => todo!()`, and the wire types in
`hdht/src/cenc.rs:240` carry `#[expect(unused, reason = "will be used when we implement
holepunching")]`.

Holepunching is hard to test because the behaviour under test lives in someone else's
router. `tapnat` moves the router into the test process: describe a topology of hosts,
NATs, and public nodes, then drive it deterministically instead of hoping a real network
reproduces the case you care about.

## Decisions already made

These were settled with reasoning; revisit only with a reason.

- **Datagrams, not IP packets.** The unit is `(src, dst, ttl, payload)`, which is all a UDP
  holepunching path observes. Avoids IP headers, checksums, and fragmentation that no test
  would exercise. Cost: a real TCP stack cannot run on it, since TCP implementations speak
  IP. Accepted, because hyperdht is UDP end to end (`udx` exists precisely so reliable
  streams run over UDP). `FlowKey` carries a `Proto` tag anyway, so adding TCP later means
  adding a mapping-lifetime rule rather than rewriting the NAT model.
- **`Box<dyn Transport>`, not a generic parameter.** A type parameter would have bubbled
  through nine public types across four crates (`UdxSocket` to `MessageDataStream` to
  `IoHandler` to `Rpc` to `Dht` to `Server` to `Swarm`), breaking three published crates for
  a test seam. `UdxSocket` is already `Arc<Mutex<UdxSocketInner>>`, so it is a type-erased
  handle behind a pointer and a lock regardless. Dispatch is one virtual call per `sendmmsg`
  batch of up to 32 datagrams, behind a mutex and a syscall.
- **Argument-position `impl Trait` at the constructor.** `with_transport(impl Transport)`
  boxes internally, so callers need no turbofish and no `Box::new`. Note this is sugar for
  an anonymous generic parameter and does not avoid dynamic dispatch: the field's type is
  what decides that.
- **Send-side TTL only.** `Transmit` carries a TTL; nothing reads TTL off received
  datagrams. Matches `udx-native`, which exposes `setTTL`/`send(..., ttl)` and no
  receive-side equivalent, and nothing in hyperdht reads one. The NAT decrements using the
  value that arrives via `Transmit.ttl`; the receiving host observes expiry as absence.

## Done

### async-udx prerequisites

Branch `per-datagram-ttl`, two commits, both verified against the full `hyperswarm` suite
(JS interop included) with **zero downstream source changes**.

- [x] **Per-datagram TTL** (`17f4e26`). `Transmit.ttl`, `UdxSocket::send_with_ttl`, emitted
  as an `IP_TTL` / `IPV6_HOPLIMIT` control message in `prepare_msg` (shared by the Linux
  `sendmmsg` and macOS `sendmsg` paths). `CMSG_LEN` 88 to 112, because 88 was exactly the
  sum of the three existing control messages and the TTL would otherwise be silently
  dropped. Non-unix `fallback.rs` uses `set_ttl` when the value changes; that path is
  cfg'd out on unix and is **untested**.
  Needed because punchers send the first rounds at a low TTL (hyperdht uses 5) so they
  cross the local NAT, creating the mapping that is the point of punching, but expire
  before reaching the peer. Delivering them would be useless and actively harmful: a burst
  of unsolicited inbound looks like a port scan and gets the source blocked.
  Confirmed by probe that Linux honours `IP_TTL` as a send control message, so no
  `setsockopt` fallback or batch splitting was needed.
- [x] **Transport seam** (`727e642`). `trait Transport` (`poll_send` / `poll_recv` /
  `local_addr` / `udp_state`), stored as `Box<dyn Transport>` in `UdxSocketInner`.
  `UdxSocket::with_transport(impl Transport)`. `UdpState::with_max_gso_segments` so a
  non-kernel transport reports 1 and is never handed GSO transmits it would have to take
  apart. `mod udp` made public so an out-of-tree `Transport` names `Transmit` and
  `RecvMeta` through `udx`, avoiding a second incompatible copy of those types.

10 tests in async-udx, clippy clean.

### tapnat

On `master`: `7679d6c` scaffold, `77b51dc` network and NAT model.

- [x] **Primitives** (`src/lib.rs`). `Datagram { proto, src, dst, ttl, payload }`,
  `FlowKey { proto, src, dst }`, `Proto`, `DEFAULT_TTL`, `Datagram::decrement_ttl`
  returning `false` when the datagram must be dropped.
- [x] **Simulated network** (`src/net.rs`). `Network` is a switch hosts bind addresses to,
  handing back a `HostTransport` implementing `udx::Transport`. `Network::log()` records
  every datagram that entered; `Network::dropped()` records undeliverable ones with a
  `DropReason`. Observable drops matter: asserting a low-TTL punch *did not* arrive is the
  core holepunching assertion.
- [x] **NAT state machine** (`src/nat.rs`). `Nat::outbound` / `Nat::inbound` return a
  `Verdict` of `Forward`, `Hairpin`, or `Drop(NatDrop)`. All five RFC 4787 axes are
  configurable, with `NatConfig::full_cone`, `port_restricted_cone` and `symmetric` as
  named presets. Both directions cost a hop, so TTL is decremented and a spent datagram is
  dropped before it can open a mapping. Owns no sockets and does no I/O: time is passed in
  rather than read from a clock, so expiry is as deterministic as the rest.
  Port allocation uses `rand_chacha::ChaCha8Rng` seeded per NAT. ChaCha specifically,
  because its output is fixed by the algorithm and so a seed replays identically across
  versions; `StdRng` explicitly does not promise that, and reproducing a failed punch is
  the whole reason for the seed.

26 tests in tapnat, clippy clean. Two are load-bearing.
`udx_streams_work_over_the_network` moves 256 KiB through a real `UdxStream`, exercising
sequencing, congestion control and reassembly, which datagram-level tests would not catch.
`a_low_ttl_punch_opens_the_mapping_then_expires_at_the_next_hop` pins the actual
holepunching mechanism: the punch creates the mapping on the first NAT and is then dropped
by the second, so it never reaches the peer.

## Remaining

### 1. Wire the NAT into the network

`Nat` and `Network` exist but do not know about each other. `Network` is still a single
flat lossless link, so no datagram is currently translated by anything.

Needs a notion of sides: which hosts are behind which NAT, so `Network::deliver` routes a
datagram through `Nat::outbound` or `Nat::inbound` rather than straight to its destination.
`Verdict::Hairpin` has to come back into the LAN instead of going out to the WAN, and
`Verdict::Drop` should land in `Network::dropped()` alongside the existing `DropReason` so
a test can assert on why a punch did not arrive.

### 2. Topology

Routers and hops, so TTL is actually decremented and a low-TTL punch dies in transit. The
minimum useful shape is two NATed peers plus bootstrap and relay nodes on the open
internet, with many sockets per host (256 during a birthday attack).

### 3. Wire it to the DHT

No new plumbing needed: build `MessageDataStream::new(UdxSocket::with_transport(sim))` and
put it in the existing `DhtConfig.socket` field (`rpc/src/lib.rs:696`, consumed at `:1008`),
which flows through `Dht::with_config` and `Swarm`. Port an existing `hdht` test onto it
first, as a checkpoint, before writing holepunch-specific tests.

### 4. Virtual time (blocked)

`rpc/src/stream.rs:83` busy-loops: on `Poll::Pending` it calls `cx.waker().wake_by_ref()`
rather than parking, with its own `TODO RMME this is a sad busy loop`. `tokio::time`
auto-advance only fires when the runtime goes idle, so while that loop runs, virtual time
never advances and a test of hyperdht's ~20s `randomPunchInterval` takes a real 20 seconds.
Tracked in `../TODO.md`. More tractable now than before: owning the transport means a test
controls exactly when wakeups happen.

### 5. The holepuncher itself

The actual goal. Port `js/hyperdht/lib/holepuncher.js` and the relevant parts of
`connect.js` and `server.js`, replacing the `todo!()` at `hdht/src/adht.rs:369`.

## Known issues

- `async-udx/udx-udp/src/fallback.rs` TTL handling is unverified: `cfg`'d out on unix, no
  test exercises it.
- `UdxSocket::bind` spawns the driver with `tokio::spawn`
  (`async-udx/src/socket.rs:79`), against the structured-concurrency rule in
  `hyperswarm/CLAUDE.md`. Tracked in `../TODO.md`.
- tapnat depends on `udx` by path, since `Transport` is unreleased. Needs a version bump
  and release before tapnat can be published.
