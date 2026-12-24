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

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};

use async_io::Async;
use rs_matter::error::Error;
use rs_matter::transport::MAX_RX_BUF_SIZE;
use rs_matter::transport::network::{Address, NetworkReceive};

/// Receives the datagrams of one of the node's sockets.
pub(crate) struct SocketReceive<'a> {
    socket: &'a Async<UdpSocket>,
    /// The size of rs-matter's receive buffer: what does not fit there does not fit here.
    buffer: Vec<u8>,
    /// The length and the sender of the datagram in `buffer` that rs-matter has not taken.
    pending: Option<(usize, SocketAddr)>,
    /// The interface whose datagrams are taken; `None` takes them all.
    interface: Option<u32>,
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
            interface: None,
        }
    }

    /// Takes only the datagrams that arrived on `interface`, if one is given.
    pub(crate) fn on_interface(mut self, interface: Option<u32>) -> Self {
        self.interface = interface;
        self
    }

    /// Waits until a datagram is in the buffer. Dropping the future loses nothing: a
    /// datagram is noted in the same poll that takes it from the socket.
    async fn fill(&mut self) -> Result<(usize, SocketAddr), Error> {
        loop {
            if let Some(pending) = self.pending {
                return Ok(pending);
            }
            match self.socket.recv_from(&mut self.buffer).await {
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
    use std::future::Future;
    use std::net::{Ipv4Addr, UdpSocket};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    use async_io::Async;
    use matter_rs_engine::testing::block_on;
    use rs_matter::transport::network::{Address, NetworkReceive};

    use super::{SocketReceive, arrived_on};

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
}
