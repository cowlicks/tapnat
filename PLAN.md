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
  handing back a `HostTransport` implementing `udx::Transport`. Hosts sit either on the
  public side (`bind`) or behind a NAT (`bind_behind`), and addresses are unique per
  segment rather than globally, so two LANs may legitimately both use `192.168.1.5`.
  `with_wan_hops` sets how wide the public side is, which is what kills a low-TTL punch in
  transit. `Network::log()` records every datagram that entered; `Network::dropped()`
  records discarded ones with a `DropReason` naming the NAT's verdict. Observable drops
  matter: asserting a low-TTL punch *did not* arrive is the core holepunching assertion.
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

- [x] **Wired together**. `Network` routes LAN-side traffic through `Nat::outbound` and
  public-side traffic addressed to an external IP through `Nat::inbound`, sends
  `Verdict::Hairpin` back into the LAN, and records `Verdict::Drop` in `dropped()`. Traffic
  between two hosts on one LAN never touches the NAT, which is the direct path hyperdht's
  `matchAddress` exists to find.

33 tests in tapnat, clippy clean. The ones carrying the most weight:

- `mutual_punching_opens_a_path_that_was_previously_blocked` runs the whole sequence with
  real `UdxSocket`s behind real NATs. Both peers learn their external addresses from a
  public node, both punches expire in transit, and a message that was blocked moments
  earlier then gets through.
- `mutual_punching_fails_against_a_symmetric_nat` is its control: identical except for the
  `NatConfig`, and it asserts the failure came from the NAT rejecting the datagram rather
  than from some unrelated hop.
- `udx_streams_work_over_the_network` moves 256 KiB through a real `UdxStream`, exercising
  sequencing, congestion control and reassembly, which datagram-level tests would not catch.

- [x] **Wired to the DHT.** A `dht-rpc` node now runs on a simulated network:
  `MessageDataStream::new(UdxSocket::with_transport(net.bind_behind(nat, addr)?))` into the
  existing `DhtConfig.socket` field, which flows on through `Dht::with_config` and `Swarm`.
  `rpc/tests/node_id.rs` gained `a_node_behind_a_nat_settles_on_its_external_address`: a
  bootstrap node on the public side, a joining node behind a port-restricted cone NAT, and
  the assertion that the joining node's id is the hash of its **external** address and not
  of the private address it bound. That distinction is the reason `Rpc` learns its address
  from the `to` field peers echo back rather than reading its own socket, and loopback
  cannot express it: there the two addresses are the same value, so the pre-existing test
  passes either way.

  One change was needed after all, contrary to the earlier "no new plumbing" claim:
  `MessageDataStream` lived in a private module, so `DhtConfig.socket` was a public field
  whose type could not be named from outside the crate. It is now re-exported. Verified that
  the re-export alone still builds against published `udx`, so it costs nothing.
  `hyperswarm/Cargo.toml` carries a `[patch.crates-io]` for `udx` until `Transport` is
  released; without it the workspace and tapnat would each resolve their own `UdxSocket` and
  the two would not be the same type.

## Remaining

### 1. Virtual time (blocked)

`rpc/src/stream.rs:83` busy-loops: on `Poll::Pending` it calls `cx.waker().wake_by_ref()`
rather than parking, with its own `TODO RMME this is a sad busy loop`. `tokio::time`
auto-advance only fires when the runtime goes idle, so while that loop runs, virtual time
never advances and a test of hyperdht's ~20s `randomPunchInterval` takes a real 20 seconds.
Tracked in `../TODO.md`. More tractable now than before: owning the transport means a test
controls exactly when wakeups happen.

### 2. The holepuncher itself

The actual goal, and it has its own plan now:
**`hyperswarm/hdht/HOLEPUNCHING.md`**, which carries the slice breakdown, the four-case
strategy table, and the test strategy. It lives there rather than here because the code does.

What it needs from this crate, and does not have yet:

- A **mixed topology** helper. `tests/topology.rs`'s `topology()` gives both peers the same
  `NatConfig`, but two of the four strategy cases pair one consistent NAT against one random
  one, which is the pairing the 256-socket birthday attack exists for.
- A way to assert **which** socket received a datagram, for the birthday case. `Network::log()`
  records every datagram, so this is probably a query over it rather than new machinery.

## Before releasing 0.0.1

The crate works and its tests pass; what is left is packaging. `cargo package` currently
fails at the first item, so nothing below it has ever been exercised.

### Blockers

- [ ] **Release `udx` and pin it by version.** `cargo package` refuses outright: *"all
  dependencies must have a version requirement specified when packaging. dependency `udx`
  does not specify a version"*. Needs the `per-datagram-ttl` work (`Transport`,
  `send_with_ttl`) released from `async-udx`, then `udx = { version = "x.y" }` here instead
  of `path`. Drop the `[patch.crates-io]` in `hyperswarm/Cargo.toml` at the same time,
  otherwise the workspace and tapnat resolve two incompatible `UdxSocket` types.
- [ ] **Set the version.** `Cargo.toml` says `0.1.0`, so a 0.0.1 release needs it changed.
  `CHANGELOG.md`'s `[Unreleased]` link also hardcodes `compare/v0.1.0...HEAD`; with no
  prior tag that comparison does not exist, so the first entry's link wants writing by
  hand. `release.toml` handles every subsequent one.

### Metadata

- [ ] **Bring the changelog up to date.** The only `Added` entry is "Initial scaffolding:
  `Datagram`, `FlowKey`, `Proto`, and `DEFAULT_TTL`". Everything since is missing: `Nat`
  and `NatConfig` with the five RFC 4787 axes and three presets, `Network`,
  `HostTransport`, `NatId`, `Segment`, `Verdict`, `NatDrop`, `DropReason`, `Dropped`.
- [ ] **Declare `rust-version`.** Edition 2024 needs 1.85 or newer. Without an MSRV in the
  manifest a user on an older toolchain gets a confusing failure rather than a clear one.
- [ ] **Decide what ships in the tarball.** There is no `include`/`exclude`, so `PLAN.md`
  goes to crates.io along with the code.

### Public API, while it is still free to change

- [ ] **`Proto::Tcp`.** Public, but constructed nowhere: `src/lib.rs:83` is its only
  occurrence in the crate. Either keep it as the documented extension point (the "flows are
  protocol-tagged" argument in the crate docs) or drop it until TCP lifetime rules exist.
- [ ] **`Network::log()` returning a cloned `Vec<Datagram>`.** Documented as unbounded and
  a testing affordance. Fine, but confirm that is the shape to ship.

### Gates

- [ ] **CI.** Nothing runs `cargo test`, `cargo clippy`, or `cargo +nightly fmt --check` on
  push.
- [ ] **`cargo package --verify`, then `cargo publish --dry-run`.** Both unreachable until
  the `udx` dependency is fixed.

## Known issues

- `async-udx/udx-udp/src/fallback.rs` TTL handling is unverified: `cfg`'d out on unix, no
  test exercises it.
- `UdxSocket::bind` spawns the driver with `tokio::spawn`
  (`async-udx/src/socket.rs:79`), against the structured-concurrency rule in
  `hyperswarm/CLAUDE.md`. Tracked in `../TODO.md`.
- tapnat depends on `udx` by path, since `Transport` is unreleased. Needs a version bump
  and release before tapnat can be published.
