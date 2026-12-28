//! Sockets that never run empty, and sockets that miss a question, for in-process tests.
//!
//! Whether packets arrive faster than a node handles them depends on the machine. A
//! [`Flood`] does not: as long as it lasts, whoever asks the socket for a datagram gets one,
//! the next real one or, when there is none, one of the flood.
//!
//! The same wrapper around a socket can lose a DNS-SD question on its way in
//! ([`Flood::lose_first_question_for`]), as a network does with a packet.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, ready};
use std::time::{Duration, Instant};

use async_io::Async;

/// A question for a service no node of this engine has: nobody answers it.
const OTHER_SERVICE: &[u8] = b"\0\0\0\0\0\x01\0\0\0\0\0\0\x05_none\x04_tcp\x05local\0\0\x0c\0\x01";

/// A Matter message in a session nobody has: it is dropped without an answer.
const OTHER_SESSION: &[u8] = &[0, 0x77, 0x77, 0, 1, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

/// How long after the first copy of a lost question further copies are lost with it: a
/// question goes out over IPv4 and IPv6 at the same moment, and its repeat a second later.
const SAME_QUESTION: Duration = Duration::from_millis(500);

/// The question a socket is to miss.
struct Lost {
    name: Vec<u8>,
    first: Option<Instant>,
    copies: u64,
}

impl Lost {
    /// Whether `datagram` is a copy of the question to lose.
    fn takes(&mut self, datagram: &[u8]) -> bool {
        let is_query = datagram.get(2).is_some_and(|flags| flags & 0x80 == 0);
        if !is_query
            || !datagram
                .windows(self.name.len())
                .any(|part| part.eq_ignore_ascii_case(&self.name))
            || self.first.get_or_insert_with(Instant::now).elapsed() >= SAME_QUESTION
        {
            return false;
        }
        self.copies += 1;
        true
    }
}

/// The datagrams that keep one socket from running empty. Its clones are the same flood.
#[derive(Clone)]
pub(crate) struct Flood {
    datagram: &'static [u8],
    sender: SocketAddr,
    /// How many datagrams are still to come.
    left: Arc<AtomicU64>,
    taken: Arc<AtomicU64>,
    lost: Arc<Mutex<Option<Lost>>>,
}

impl Flood {
    /// A flood of `datagram` from `sender` that has not started.
    pub(crate) fn new(datagram: &'static [u8], sender: SocketAddr) -> Self {
        Self {
            datagram,
            sender,
            left: Arc::default(),
            taken: Arc::default(),
            lost: Arc::default(),
        }
    }

    /// Makes the socket miss the first DNS query from now on that contains `name`.
    #[cfg_attr(
        not(feature = "controller"),
        expect(
            dead_code,
            reason = "only the controller's reconnect test loses a question"
        )
    )]
    pub(crate) fn lose_first_question_for(&self, name: &str) {
        *self.lost.lock().unwrap_or_else(PoisonError::into_inner) = Some(Lost {
            name: name.as_bytes().to_vec(),
            first: None,
            copies: 0,
        });
    }

    /// How many datagrams of that question were lost.
    #[cfg_attr(
        not(feature = "controller"),
        expect(
            dead_code,
            reason = "only the controller's reconnect test loses a question"
        )
    )]
    pub(crate) fn lost(&self) -> u64 {
        let lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        lost.as_ref().map_or(0, |lost| lost.copies)
    }

    fn loses(&self, datagram: &[u8]) -> bool {
        let mut lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        lost.as_mut().is_some_and(|lost| lost.takes(datagram))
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
                    Ok((length, _)) if self.loses(&buffer[..length]) => continue,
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
