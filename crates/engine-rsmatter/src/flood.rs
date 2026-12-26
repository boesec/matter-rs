//! Sockets that never run empty, for in-process tests.
//!
//! Whether packets arrive faster than a node handles them depends on the machine. A
//! [`Flood`] does not: as long as it lasts, whoever asks the socket for a datagram gets one,
//! the next real one or, when there is none, one of the flood.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Poll, ready};

use async_io::Async;

/// A question for a service no node of this engine has: nobody answers it.
const OTHER_SERVICE: &[u8] = b"\0\0\0\0\0\x01\0\0\0\0\0\0\x05_none\x04_tcp\x05local\0\0\x0c\0\x01";

/// A Matter message in a session nobody has: it is dropped without an answer.
const OTHER_SESSION: &[u8] = &[0, 0x77, 0x77, 0, 1, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

/// The datagrams that keep one socket from running empty. Its clones are the same flood.
#[derive(Clone)]
pub(crate) struct Flood {
    datagram: &'static [u8],
    sender: SocketAddr,
    /// How many datagrams are still to come.
    left: Arc<AtomicU64>,
    taken: Arc<AtomicU64>,
}

impl Flood {
    /// A flood of `datagram` from `sender` that has not started.
    pub(crate) fn new(datagram: &'static [u8], sender: SocketAddr) -> Self {
        Self {
            datagram,
            sender,
            left: Arc::default(),
            taken: Arc::default(),
        }
    }

    /// Starts the flood; it ends after `datagrams`.
    pub(crate) fn start_with(&self, datagrams: u64) {
        self.taken.store(0, Ordering::SeqCst);
        self.left.store(datagrams, Ordering::SeqCst);
    }

    /// How many datagrams of the flood were taken since its last start.
    pub(crate) fn taken(&self) -> u64 {
        self.taken.load(Ordering::SeqCst)
    }

    /// The next datagram of `socket`, or one of the flood when there is none; waits for the
    /// socket when the flood does not run. A flood that starts meanwhile is met with the next
    /// poll.
    pub(crate) async fn receive(
        &self,
        socket: &Async<UdpSocket>,
        buffer: &mut [u8],
    ) -> std::io::Result<(usize, SocketAddr)> {
        poll_fn(|context| {
            loop {
                match socket.get_ref().recv_from(buffer) {
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    received => return Poll::Ready(received),
                }
                if self.take() {
                    buffer[..self.datagram.len()].copy_from_slice(self.datagram);
                    return Poll::Ready(Ok((self.datagram.len(), self.sender)));
                }
                ready!(socket.poll_readable(context))?;
            }
        })
        .await
    }

    /// Whether the flood has one more datagram.
    fn take(&self) -> bool {
        let taken = self
            .left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if taken {
            self.taken.fetch_add(1, Ordering::SeqCst);
        }
        taken
    }
}

/// The floods of the two sockets of a node.
#[derive(Clone)]
pub(crate) struct Floods {
    pub(crate) matter: Flood,
    pub(crate) mdns: Flood,
}

impl Default for Floods {
    fn default() -> Self {
        let sender = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        Self {
            matter: Flood::new(OTHER_SESSION, sender),
            mdns: Flood::new(OTHER_SERVICE, sender),
        }
    }
}
