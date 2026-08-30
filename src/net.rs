//! An in-process network that udx sockets can run on.
//!
//! [`Network`] is a switch: hosts bind an address to it and get back a [`HostTransport`],
//! which is a [`udx::Transport`]. Handing that to `UdxSocket::with_transport` puts a real
//! udx socket, streams and all, on top of simulated wires.
//!
//! A host sits either on the public side ([`Network::bind`]) or behind a NAT
//! ([`Network::bind_behind`]). Addresses are only unique within a side, which is the point:
//! two LANs both using `192.168.1.5` is exactly the situation NAT exists for.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, IoSliceMut},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};

use udx::{
    Transport,
    udp::{RecvMeta, Transmit, UdpState},
};

use crate::{Datagram, Nat, NatConfig, NatDrop, Proto, Verdict};

/// Identifies a NAT on a [`Network`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NatId(usize);

/// Which side of the network a host is on.
///
/// Addresses are unique per segment, not globally, so a host behind one NAT and a host
/// behind another can share an address without colliding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Segment {
    /// The public internet.
    Wan,
    /// The private network behind a given NAT.
    Lan(NatId),
}

/// Why the network discarded a datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Nothing is bound at the destination address on that segment.
    NoSuchHost,
    /// The hop budget ran out crossing the public internet.
    TtlExpired,
    /// A NAT rejected it. This is where a filtered or expired punch lands.
    Nat(NatDrop),
}

/// A datagram the network discarded, and why.
///
/// The datagram is recorded as it was *before* the hop that discarded it, so a filtered
/// punch shows the address and TTL it was sent with rather than a translated corpse.
#[derive(Debug, Clone)]
pub struct Dropped {
    /// The datagram that did not arrive.
    pub datagram: Datagram,
    /// What became of it.
    pub reason: DropReason,
}

/// One host's pending inbound datagrams.
#[derive(Debug, Default)]
struct Inbox {
    queue: VecDeque<Datagram>,
    waker: Option<Waker>,
}

#[derive(Debug, Default)]
struct NetworkInner {
    hosts: HashMap<(Segment, SocketAddr), Inbox>,
    nats: Vec<Nat>,
    by_external_ip: HashMap<IpAddr, NatId>,
    wan_hops: u8,
    now: Duration,
    log: Vec<Datagram>,
    dropped: Vec<Dropped>,
}

/// A simulated network hosts can be attached to.
///
/// Cheap to clone; every clone refers to the same network.
#[derive(Debug, Clone, Default)]
pub struct Network(Arc<Mutex<NetworkInner>>);

impl Network {
    /// A network with no hosts and no NATs, where the public side is a single hop.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set how many hops a datagram spends crossing the public side.
    ///
    /// Zero by default, which makes the public side one lossless link. Give it a realistic
    /// value (the real internet is typically 8 to 20) when a test depends on a low-TTL
    /// punch dying in transit rather than reaching the far peer.
    pub fn with_wan_hops(self, hops: u8) -> Self {
        self.lock().wan_hops = hops;
        self
    }

    /// Add a NAT presenting `external_ip` to the public side.
    ///
    /// `seed` fixes its port allocation, so a failed punch reproduces exactly.
    pub fn add_nat(&self, external_ip: IpAddr, config: NatConfig, seed: u64) -> NatId {
        let mut inner = self.lock();
        let id = NatId(inner.nats.len());
        inner.nats.push(Nat::new(external_ip, config, seed));
        inner.by_external_ip.insert(external_ip, id);
        id
    }

    /// Attach a host to the public side.
    pub fn bind(&self, addr: SocketAddr) -> io::Result<HostTransport> {
        self.bind_on(Segment::Wan, addr)
    }

    /// Attach a host to the private network behind `nat`.
    ///
    /// `addr` is the host's own private address, which is what its socket will report. A
    /// peer learning this host's address from the DHT sees the NAT's external address
    /// instead, which is the whole reason holepunching is necessary.
    pub fn bind_behind(&self, nat: NatId, addr: SocketAddr) -> io::Result<HostTransport> {
        self.bind_on(Segment::Lan(nat), addr)
    }

    fn bind_on(&self, segment: Segment, addr: SocketAddr) -> io::Result<HostTransport> {
        let mut inner = self.lock();
        if inner.hosts.contains_key(&(segment, addr)) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{addr} is already bound on {segment:?}"),
            ));
        }
        inner.hosts.insert((segment, addr), Inbox::default());
        drop(inner);
        Ok(HostTransport {
            net: self.clone(),
            segment,
            addr,
        })
    }

    /// Move the network's clock to `now`, which is what NAT mapping expiry is measured
    /// against.
    pub fn set_time(&self, now: Duration) {
        self.lock().now = now;
    }

    /// Move the network's clock forward.
    pub fn advance(&self, by: Duration) {
        let mut inner = self.lock();
        inner.now += by;
    }

    /// The external address a NATed host currently appears as to `remote`, if it has a
    /// mapping. This is what a peer on the public side would report seeing.
    pub fn external_addr_for(
        &self,
        nat: NatId,
        internal: SocketAddr,
        remote: SocketAddr,
    ) -> Option<SocketAddr> {
        self.lock().nats[nat.0].external_addr_for(internal, remote)
    }

    /// How many mappings a NAT is currently holding open.
    pub fn nat_mapping_count(&self, nat: NatId) -> usize {
        self.lock().nats[nat.0].mapping_count()
    }

    /// Every datagram that has entered the network, in order.
    ///
    /// For assertions and debugging. Unbounded, so this is a testing affordance rather than
    /// something to leave running under load.
    pub fn log(&self) -> Vec<Datagram> {
        self.lock().log.clone()
    }

    /// Every datagram the network discarded, in order.
    pub fn dropped(&self) -> Vec<Dropped> {
        self.lock().dropped.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NetworkInner> {
        self.0.lock().expect("tapnat network mutex poisoned")
    }

    /// Put a datagram onto the network from `origin`, and wake whoever receives it.
    fn send_from(&self, origin: Segment, datagram: Datagram) {
        let mut inner = self.lock();
        inner.log.push(datagram.clone());
        let waker = inner.route(origin, datagram);
        // Wake after releasing the lock: the woken task will want to take it.
        drop(inner);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl NetworkInner {
    fn route(&mut self, origin: Segment, datagram: Datagram) -> Option<Waker> {
        match origin {
            Segment::Lan(nat) => self.route_from_lan(nat, datagram),
            Segment::Wan => self.route_on_wan(datagram),
        }
    }

    fn route_from_lan(&mut self, id: NatId, datagram: Datagram) -> Option<Waker> {
        // Traffic between two hosts on the same private network never reaches the NAT.
        // This is the path hyperdht's `matchAddress` tries to find, precisely so it does
        // not have to depend on hairpinning working.
        if self.hosts.contains_key(&(Segment::Lan(id), datagram.dst)) {
            return self.deliver(Segment::Lan(id), datagram);
        }

        let (now, before) = (self.now, datagram.clone());
        match self.nats[id.0].outbound(datagram, now) {
            Verdict::Forward(d) => self.route_on_wan(d),
            Verdict::Hairpin(d) => self.deliver(Segment::Lan(id), d),
            Verdict::Drop(reason) => self.record_drop(before, DropReason::Nat(reason)),
        }
    }

    fn route_on_wan(&mut self, mut datagram: Datagram) -> Option<Waker> {
        // The public side is many hops wide, which is what kills a low-TTL punch before it
        // reaches the far peer.
        for _ in 0..self.wan_hops {
            if !datagram.decrement_ttl() {
                return self.record_drop(datagram, DropReason::TtlExpired);
            }
        }

        if let Some(&id) = self.by_external_ip.get(&datagram.dst.ip()) {
            let (now, before) = (self.now, datagram.clone());
            return match self.nats[id.0].inbound(datagram, now) {
                Verdict::Forward(d) | Verdict::Hairpin(d) => self.deliver(Segment::Lan(id), d),
                Verdict::Drop(reason) => self.record_drop(before, DropReason::Nat(reason)),
            };
        }

        self.deliver(Segment::Wan, datagram)
    }

    fn deliver(&mut self, segment: Segment, datagram: Datagram) -> Option<Waker> {
        let Some(inbox) = self.hosts.get_mut(&(segment, datagram.dst)) else {
            return self.record_drop(datagram, DropReason::NoSuchHost);
        };
        inbox.queue.push_back(datagram);
        inbox.waker.take()
    }

    fn record_drop(&mut self, datagram: Datagram, reason: DropReason) -> Option<Waker> {
        self.dropped.push(Dropped { datagram, reason });
        None
    }
}

/// One host's attachment to a [`Network`], as a [`udx::Transport`].
#[derive(Debug)]
pub struct HostTransport {
    net: Network,
    segment: Segment,
    addr: SocketAddr,
}

impl HostTransport {
    /// The network this host is attached to.
    pub fn network(&self) -> &Network {
        &self.net
    }

    /// Which side of the network this host is on.
    pub fn segment(&self) -> Segment {
        self.segment
    }
}

impl Transport for HostTransport {
    fn poll_send(
        &mut self,
        _state: &UdpState,
        _cx: &mut Context<'_>,
        transmits: &[Transmit],
    ) -> Poll<io::Result<usize>> {
        for transmit in transmits {
            let datagram = |payload: Vec<u8>| Datagram {
                proto: Proto::Udp,
                src: self.addr,
                dst: transmit.destination,
                ttl: transmit.ttl,
                payload,
            };
            match transmit.segment_size {
                // Handled separately rather than as a single chunk, because an empty
                // payload is a legal zero-length datagram and `chunks` would yield nothing.
                None => self
                    .net
                    .send_from(self.segment, datagram(transmit.contents.clone())),
                // We report a GSO limit of 1 below, so the sender should never build one of
                // these. Split it correctly anyway if that ever stops being true.
                Some(size) => {
                    debug_assert!(false, "segmented transmit despite a GSO limit of 1");
                    for chunk in transmit.contents.chunks(size) {
                        self.net.send_from(self.segment, datagram(chunk.to_vec()));
                    }
                }
            }
        }
        // A simulated wire always accepts everything, so there is never backpressure here.
        Poll::Ready(Ok(transmits.len()))
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.net.lock();
        let inbox = inner
            .hosts
            .get_mut(&(self.segment, self.addr))
            .expect("host transport outlived its binding");

        if inbox.queue.is_empty() {
            inbox.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }

        let capacity = bufs.len().min(meta.len());
        let count = capacity.min(inbox.queue.len());
        for (i, datagram) in inbox.queue.drain(..count).enumerate() {
            // Short buffers truncate, as they would on a real socket.
            let len = datagram.payload.len().min(bufs[i].len());
            bufs[i][..len].copy_from_slice(&datagram.payload[..len]);
            meta[i] = RecvMeta {
                addr: datagram.src,
                len,
                ecn: None,
                dst_ip: None,
            };
        }
        Poll::Ready(Ok(count))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }

    /// Not a kernel socket, so there is no segmentation offload to take advantage of.
    fn udp_state(&self) -> UdpState {
        UdpState::with_max_gso_segments(1)
    }
}

/// Convenience for the common shape: a NAT with one host behind it.
impl Network {
    /// Add a NAT and immediately bind one host behind it.
    pub fn add_nat_with_host(
        &self,
        external_ip: IpAddr,
        config: NatConfig,
        seed: u64,
        internal: SocketAddr,
    ) -> io::Result<(NatId, HostTransport)> {
        let nat = self.add_nat(external_ip, config, seed);
        let host = self.bind_behind(nat, internal)?;
        Ok((nat, host))
    }
}
