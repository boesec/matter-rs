//! The receiving side of the node's sockets.
//!
//! rs-matter asks its network in two steps: it waits until a datagram is available, then
//! takes its one receive buffer and receives into it. Its own adapter for a UDP socket waits
//! for the socket to be readable. On Windows a socket is also readable when an earlier send
//! met a closed port: the next receive then fails with a connection reset, which rs-matter's
//! adapter ignores by receiving again, inside the second step. From there on rs-matter holds
//! its one receive buffer until the next datagram arrives on that socket, and the mDNS
//! responder, which borrows the same buffer, receives nothing either: the answer to a
//! DNS-SD query is never read, so a node that is back on the network under a new port is not
//! found. A controller meets exactly that with every device that restarts: it sends to the
//! old port first, and the answer it then waits for is the one that would end the wait.
//!
//! [`SocketReceive`] therefore receives in the first step, into a buffer of its own, and
//! ignores the reset there: rs-matter is told that a datagram is available only once there
//! is one, and the second step hands it over without waiting.
//!
//! All work of the node shares one thread, and a future gives the thread back only when it has
//! to wait. rs-matter's loops ask for the next datagram as soon as one is handled, so while
//! packets arrive faster than the node handles them neither they nor the socket ever wait, and
//! the node would answer nobody until the flood ends. [`SocketReceive`] therefore waits once
//! after every few datagrams although there are more.

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};

use async_io::Async;
use rs_matter::error::Error;
use rs_matter::transport::MAX_RX_BUF_SIZE;
use rs_matter::transport::network::{Address, NetworkReceive};
use rs_matter::utils::futures::yield_now;

/// How many datagrams are taken from a socket before the other work of the thread has its turn.
///
/// A turn polls every job of the node once. That costs less than one DNS-SD question does
/// (measured on a desktop: 2 of 13 microseconds, in a debug build 50 of 100), and a request
/// needs several turns until it is answered. Eight datagrams keep both small: a flooded node
/// still handles nine tenths of what it could, and answers within milliseconds. With one
/// datagram it handled two thirds in a debug build, with 32 an answer took three times as long.
const BURST: u32 = 8;

/// Receives the datagrams of one of the node's sockets.
pub(crate) struct SocketReceive<'a> {
    socket: &'a Async<UdpSocket>,
    /// The size of rs-matter's receive buffer: what does not fit there does not fit here.
    buffer: Vec<u8>,
    /// The length and the sender of the datagram in `buffer` that rs-matter has not taken.
    pending: Option<(usize, SocketAddr)>,
    /// How many datagrams were taken since the other work of the thread last had its turn.
    taken: u32,
    /// The interface whose datagrams are taken; `None` takes them all.
    interface: Option<u32>,
    #[cfg(test)]
    flood: Option<crate::flood::Flood>,
}

/// Whether a datagram from `sender` arrived on `interface`, as far as the sender tells: an
/// IPv6 sender with a scope arrived on the interface of that scope, every other sender may
/// have arrived anywhere.
fn arrived_on(sender: SocketAddr, interface: u32) -> bool {
    match sender {
        SocketAddr::V6(v6) => v6.scope_id() == 0 || v6.scope_id() == interface,
        SocketAddr::V4(_) => true,
    }
}

impl<'a> SocketReceive<'a> {
    pub(crate) fn new(socket: &'a Async<UdpSocket>) -> Self {
        Self {
            socket,
            buffer: vec![0; MAX_RX_BUF_SIZE],
            pending: None,
            taken: 0,
            interface: None,
            #[cfg(test)]
            flood: None,
        }
    }

    /// Never lets the socket run empty while `flood` lasts.
    #[cfg(test)]
    pub(crate) fn flooded(mut self, flood: Option<&crate::flood::Flood>) -> Self {
        self.flood = flood.cloned();
        self
    }

    /// Takes the next datagram from the socket.
    async fn receive(&mut self) -> std::io::Result<(usize, SocketAddr)> {
        #[cfg(test)]
        if let Some(flood) = &self.flood {
            return flood.receive(self.socket, &mut self.buffer).await;
        }
        self.socket.recv_from(&mut self.buffer).await
    }

    /// Takes only the datagrams that arrived on `interface`, if one is given.
    pub(crate) fn on_interface(mut self, interface: Option<u32>) -> Self {
        self.interface = interface;
        self
    }

    /// Waits until a datagram is in the buffer. Dropping the future loses nothing: a
    /// datagram is noted in the same poll that takes it from the socket.
    ///
    /// Gives way to the other work of the thread after every [`BURST`] datagrams, those that
    /// are passed over included. It does so here, while rs-matter waits, because it holds no
    /// buffer then that the other work may need.
    async fn fill(&mut self) -> Result<(usize, SocketAddr), Error> {
        loop {
            if let Some(pending) = self.pending {
                return Ok(pending);
            }
            if self.taken >= BURST {
                self.taken = 0;
                // Wakes the thread and is pending once: the thread polls all jobs of the node
                // again, and all of them have been polled before this one goes on.
                yield_now().await;
            }
            let received = self.receive().await;
            self.taken += 1;
            match received {
                Ok((_, sender))
                    if self
                        .interface
                        .is_some_and(|interface| !arrived_on(sender, interface)) => {}
                Ok(received) => self.pending = Some(received),
                // What Windows reports for an earlier send to a closed port; the socket
                // itself is fine, and nothing was received.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl NetworkReceive for SocketReceive<'_> {
    async fn wait_available(&mut self) -> Result<(), Error> {
        self.fill().await.map(|_| ())
    }

    async fn recv_from(&mut self, buffer: &mut [u8]) -> Result<(usize, Address), Error> {
        let (len, sender) = self.fill().await?;
        self.pending = None;
        // rs-matter's buffer is as large as this one; a smaller one gets what fits, as a
        // socket would give it.
        let len = len.min(buffer.len());
        buffer[..len].copy_from_slice(&self.buffer[..len]);
        Ok((len, Address::Udp(sender)))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::net::{Ipv4Addr, UdpSocket};
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::{Duration, Instant};

    use async_io::Async;
    use matter_rs_engine::testing::block_on;
    use rs_matter::transport::network::{Address, NetworkReceive};

    use super::{BURST, SocketReceive, arrived_on};
    use crate::flood::Flood;

    #[test]
    fn a_scoped_sender_tells_the_interface_it_arrived_on() {
        let scoped = |scope| {
            "[fe80::1]:5353"
                .parse::<std::net::SocketAddrV6>()
                .map(|mut a| {
                    a.set_scope_id(scope);
                    std::net::SocketAddr::V6(a)
                })
        };
        assert!(arrived_on(scoped(2).unwrap(), 2));
        assert!(!arrived_on(scoped(4).unwrap(), 2), "another interface");
        assert!(arrived_on(scoped(0).unwrap(), 2), "no scope, no verdict");
        assert!(arrived_on("192.0.2.1:5353".parse().unwrap(), 2));
        assert!(arrived_on("[::ffff:192.0.2.1]:5353".parse().unwrap(), 2));
    }

    fn socket() -> Async<UdpSocket> {
        Async::<UdpSocket>::bind((Ipv4Addr::LOCALHOST, 0)).expect("a socket on the loopback")
    }

    /// Runs `future` for at most `limit`; `None` when it has not ended by then.
    fn within<T>(limit: Duration, future: impl Future<Output = T>) -> Option<T> {
        block_on(async {
            let mut future = pin!(future);
            let mut timer = pin!(async_io::Timer::after(limit));
            std::future::poll_fn(|context| {
                if let Poll::Ready(output) = future.as_mut().poll(context) {
                    return Poll::Ready(Some(output));
                }
                timer.as_mut().poll(context).map(|_| None)
            })
            .await
        })
    }

    #[test]
    fn a_datagram_is_announced_once_and_handed_over_whole() {
        let receiver = socket();
        let sender = socket();
        let to = receiver.get_ref().local_addr().unwrap();
        let from = sender.get_ref().local_addr().unwrap();
        let mut receive = SocketReceive::new(&receiver);

        sender.get_ref().send_to(b"first", to).unwrap();
        within(Duration::from_secs(10), receive.wait_available())
            .expect("the datagram arrives")
            .unwrap();
        // Asked again before the datagram is taken: it is still the same one.
        within(Duration::from_secs(10), receive.wait_available())
            .expect("the datagram is still there")
            .unwrap();
        sender.get_ref().send_to(b"second", to).unwrap();

        let mut buffer = [0_u8; 32];
        for expected in [&b"first"[..], b"second"] {
            let (len, address) = within(Duration::from_secs(10), receive.recv_from(&mut buffer))
                .expect("a datagram")
                .unwrap();
            assert_eq!(&buffer[..len], expected);
            assert_eq!(address, Address::Udp(from));
        }
        assert!(
            within(Duration::from_millis(100), receive.wait_available()).is_none(),
            "nothing else was sent"
        );
    }

    #[test]
    fn a_wait_that_is_dropped_loses_no_datagram() {
        let receiver = socket();
        let sender = socket();
        let to = receiver.get_ref().local_addr().unwrap();
        let mut receive = SocketReceive::new(&receiver);

        {
            // Polled once and dropped while it waits.
            let mut waiting = pin!(receive.wait_available());
            let mut context = Context::from_waker(Waker::noop());
            assert!(waiting.as_mut().poll(&mut context).is_pending());
        }
        sender.get_ref().send_to(b"kept", to).unwrap();
        let mut buffer = [0_u8; 32];
        let (len, _) = within(Duration::from_secs(10), receive.recv_from(&mut buffer))
            .expect("the datagram arrives")
            .unwrap();
        assert_eq!(&buffer[..len], b"kept");
    }

    /// A send to a closed port makes Windows report a connection reset on the next
    /// receive. It must not look like a datagram, and the next real datagram must arrive.
    #[test]
    fn a_send_to_a_closed_port_announces_nothing() {
        let receiver = socket();
        let sender = socket();
        let to = receiver.get_ref().local_addr().unwrap();
        let closed = socket().get_ref().local_addr().unwrap();
        let mut receive = SocketReceive::new(&receiver);

        receiver
            .get_ref()
            .send_to(b"nobody listens", closed)
            .unwrap();
        // Long enough for the loopback to answer that the port is closed.
        let started = Instant::now();
        assert!(
            within(Duration::from_millis(500), receive.wait_available()).is_none(),
            "no datagram was sent to the receiver"
        );
        assert!(started.elapsed() >= Duration::from_millis(500));

        sender.get_ref().send_to(b"real", to).unwrap();
        let mut buffer = [0_u8; 32];
        let (len, _) = within(Duration::from_secs(10), receive.recv_from(&mut buffer))
            .expect("the datagram arrives")
            .unwrap();
        assert_eq!(&buffer[..len], b"real");
    }

    /// What a receiver takes in one poll from a socket that never runs empty is bounded: the
    /// other work of the thread gets its turn, and the receiver goes on in the next one.
    /// Nothing it took is lost by that.
    #[test]
    fn a_socket_that_never_runs_empty_lets_the_other_work_run() {
        const DATAGRAMS: u64 = 1000;
        let socket = socket();
        let flood = Flood::new(b"flood", "192.0.2.9:9".parse().unwrap());
        flood.start_with(DATAGRAMS);
        let mut receive = SocketReceive::new(&socket).flooded(Some(&flood));
        let handed_over = Cell::new(0);
        // The loop of the transport and of the DNS-SD responder.
        let mut taking = pin!(async {
            let mut buffer = [0_u8; 32];
            loop {
                receive.wait_available().await.unwrap();
                let (len, _) = receive.recv_from(&mut buffer).await.unwrap();
                assert_eq!(&buffer[..len], b"flood");
                handed_over.set(handed_over.get() + 1);
            }
        });
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(Arc::clone(&woken));
        let mut context = Context::from_waker(&waker);
        while flood.taken() < DATAGRAMS {
            let before = flood.taken();
            assert!(taking.as_mut().poll(&mut context).is_pending());
            assert!(
                flood.taken() - before <= u64::from(BURST),
                "{} datagrams in one poll",
                flood.taken() - before
            );
            assert!(woken.take(), "nobody would ask the receiver again");
        }
        assert!(taking.as_mut().poll(&mut context).is_pending());
        assert_eq!(
            handed_over.get(),
            DATAGRAMS,
            "every datagram is handed over"
        );
    }

    /// Datagrams of another interface are passed over without rs-matter hearing of them, so
    /// they have to be counted here as well.
    #[test]
    fn a_flood_on_another_interface_lets_the_other_work_run() {
        const DATAGRAMS: u64 = 1000;
        let socket = socket();
        let flood = Flood::new(b"flood", "[fe80::1%4]:5353".parse().unwrap());
        flood.start_with(DATAGRAMS);
        let mut receive = SocketReceive::new(&socket)
            .on_interface(Some(2))
            .flooded(Some(&flood));
        let mut waiting = pin!(receive.wait_available());
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(Arc::clone(&woken));
        let mut context = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        assert!(
            flood.taken() <= u64::from(BURST),
            "{} datagrams in one poll",
            flood.taken()
        );
        assert!(woken.take(), "nobody would ask the receiver again");
    }

    /// A wait that is dropped whenever it is not ready, which is also where it gives way to the
    /// other work: every datagram arrives, in order.
    #[test]
    fn a_wait_that_is_dropped_while_it_gives_way_loses_no_datagram() {
        let receiver = socket();
        let sender = socket();
        let to = receiver.get_ref().local_addr().unwrap();
        let mut receive = SocketReceive::new(&receiver);
        let numbers = 0..u8::try_from(3 * BURST).unwrap();
        for number in numbers.clone() {
            sender.get_ref().send_to(&[number], to).unwrap();
        }
        let mut context = Context::from_waker(Waker::noop());
        let mut dropped = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        for number in numbers {
            while pin!(receive.wait_available())
                .poll(&mut context)
                .is_pending()
            {
                dropped += 1;
                assert!(Instant::now() < deadline, "datagram {number} is lost");
            }
            let mut buffer = [0_u8; 32];
            let taken = pin!(receive.recv_from(&mut buffer)).poll(&mut context);
            assert!(matches!(taken, Poll::Ready(Ok((1, _)))));
            assert_eq!(buffer[0], number);
        }
        assert!(dropped > 0, "the receiver never gave way");
    }

    /// A waker that notes that it was used.
    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Woken {
        fn take(&self) -> bool {
            self.0.swap(false, Ordering::SeqCst)
        }
    }

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}
