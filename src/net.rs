//! An in-process network that udx sockets can run on.
//!
//! [`Network`] is a switch: hosts bind an address to it and get back a [`HostTransport`],
//! which is a [`udx::Transport`]. Handing that to `UdxSocket::with_transport` puts a real
//! udx socket, streams and all, on top of simulated wires.
//!
//! Delivery here is direct and lossless, with no routers in the path and therefore no TTL
//! decrement. That is the correct behaviour for a single link, and it is the substrate the
//! NAT model sits on rather than a replacement for it.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, IoSliceMut},
    net::SocketAddr,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use udx::{
    Transport,
    udp::{RecvMeta, Transmit, UdpState},
};

use crate::{Datagram, Proto};

/// Why the network discarded a datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Nothing is bound at the destination address.
    NoSuchHost,
}

/// A datagram the network discarded, and why.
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
    hosts: HashMap<SocketAddr, Inbox>,
    log: Vec<Datagram>,
    dropped: Vec<Dropped>,
}

/// A simulated network hosts can be attached to.
///
/// Cheap to clone; every clone refers to the same network.
#[derive(Debug, Clone, Default)]
pub struct Network(Arc<Mutex<NetworkInner>>);

impl Network {
    /// A network with no hosts on it.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a host at `addr` and return the transport it should run on.
    ///
    /// Fails with [`io::ErrorKind::AddrInUse`] if something is already bound there, which
    /// is the same thing a real bind would do.
    pub fn bind(&self, addr: SocketAddr) -> io::Result<HostTransport> {
        let mut inner = self.lock();
        if inner.hosts.contains_key(&addr) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{addr} is already bound on this network"),
            ));
        }
        inner.hosts.insert(addr, Inbox::default());
        drop(inner);
        Ok(HostTransport {
            net: self.clone(),
            addr,
        })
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

    /// Move one datagram to its destination, or record why it did not get there.
    fn deliver(&self, datagram: Datagram) {
        let mut inner = self.lock();
        inner.log.push(datagram.clone());
        let Some(inbox) = inner.hosts.get_mut(&datagram.dst) else {
            inner.dropped.push(Dropped {
                datagram,
                reason: DropReason::NoSuchHost,
            });
            return;
        };
        inbox.queue.push_back(datagram);
        let waker = inbox.waker.take();
        // Wake after releasing the lock: the woken task may well try to take it.
        drop(inner);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// One host's attachment to a [`Network`], as a [`udx::Transport`].
#[derive(Debug)]
pub struct HostTransport {
    net: Network,
    addr: SocketAddr,
}

impl HostTransport {
    /// The network this host is attached to.
    pub fn network(&self) -> &Network {
        &self.net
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
                None => self.net.deliver(datagram(transmit.contents.clone())),
                // We report a GSO limit of 1 below, so the sender should never build one of
                // these. Split it correctly anyway if that ever stops being true.
                Some(size) => {
                    debug_assert!(false, "segmented transmit despite a GSO limit of 1");
                    for chunk in transmit.contents.chunks(size) {
                        self.net.deliver(datagram(chunk.to_vec()));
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
            .get_mut(&self.addr)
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
