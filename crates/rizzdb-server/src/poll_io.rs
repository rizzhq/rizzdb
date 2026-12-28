//! Event-driven socket readiness and self-pipe wakeup helpers (`ADR-0110`).
//!
//! Uses `rustix::event::poll` and `rustix::net::recv(..., MSG_PEEK | MSG_DONTWAIT)` on Unix so
//! idle connections sleep until exact deadlines or shutdown without 100 ms `SO_RCVTIMEO` ticks
//! and disconnect checks never mutate shared `O_NONBLOCK` flags.

use std::io;
use std::net::TcpStream;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
#[cfg(unix)]
use rustix::net::{RecvFlags, recv};

/// Outcome of polling a client socket alongside optional broadcast wake pipes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PollOutcome {
    /// The socket is ready for the requested I/O operation (or hung up/errored).
    Ready,
    /// One of the broadcast wake pipes became readable (drain or shutdown).
    Woken,
    /// The caller-supplied deadline elapsed before readiness or wakeup.
    TimedOut,
}

/// One-shot level-triggered broadcast latch backed by a non-blocking Unix socketpair.
///
/// Multiple threads may poll [`WakeLatch::reader`] concurrently. Calling [`WakeLatch::signal`]
/// writes a single byte once and never drains it, so every current and future poller observes
/// `POLLIN` immediately without thundering-herd races or per-connection pipes (`ADR-0110`).
pub(crate) struct WakeLatch {
    #[cfg(unix)]
    rx: UnixStream,
    #[cfg(unix)]
    tx: std::sync::Mutex<UnixStream>,
    #[cfg(unix)]
    signaled: AtomicBool,
}

impl WakeLatch {
    /// Creates a new unsignaled broadcast latch.
    #[allow(clippy::disallowed_methods)] // OS self-pipe at network runtime boundary (ADR-0011)
    pub(crate) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let (rx, tx) = UnixStream::pair()?;
            rx.set_nonblocking(true)?;
            tx.set_nonblocking(true)?;
            Ok(Self {
                rx,
                // lock: leaf — non-blocking self-pipe write end
                tx: std::sync::Mutex::new(tx),
                signaled: AtomicBool::new(false),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Signals all current and future pollers. Idempotent and non-blocking.
    pub(crate) fn signal(&self) {
        #[cfg(unix)]
        {
            if self.signaled.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Ok(mut tx) = self.tx.lock() {
                let _ = tx.write_all(&[1u8]);
            }
        }
    }

    /// Returns whether [`Self::signal`] has already been called.
    #[cfg(unix)]
    pub(crate) fn is_signaled(&self) -> bool {
        self.signaled.load(Ordering::Acquire)
    }

    /// Underlying read-end stream for `poll`.
    #[cfg(unix)]
    pub(crate) fn reader(&self) -> &UnixStream {
        &self.rx
    }
}

/// Converts a remaining [`Duration`] into a `rustix::event::Timespec`.
#[cfg(unix)]
pub(crate) fn duration_to_timespec(d: Duration) -> Timespec {
    let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
    let nsecs = i64::from(d.subsec_nanos());
    Timespec {
        tv_sec: secs,
        tv_nsec: nsecs,
    }
}

/// Waits until `sock` is readable (or writable when `want_write`), a wake latch fires, or
/// `deadline` expires.
#[allow(clippy::disallowed_methods)] // Wall-clock deadline at network I/O boundary (ADR-0011)
pub(crate) fn poll_socket(
    sock: &TcpStream,
    wake_a: Option<&WakeLatch>,
    wake_b: Option<&WakeLatch>,
    want_write: bool,
    deadline: Option<Instant>,
) -> io::Result<PollOutcome> {
    #[cfg(unix)]
    {
        if wake_a.is_some_and(WakeLatch::is_signaled) || wake_b.is_some_and(WakeLatch::is_signaled)
        {
            return Ok(PollOutcome::Woken);
        }
        let sock_events = if want_write {
            PollFlags::OUT
        } else {
            PollFlags::IN
        };
        loop {
            let timeout = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Ok(PollOutcome::TimedOut);
                    }
                    Some(duration_to_timespec(dl.saturating_duration_since(now)))
                }
                None => None,
            };
            let mut fds = Vec::with_capacity(3);
            fds.push(PollFd::new(sock, sock_events));
            if let Some(a) = wake_a {
                fds.push(PollFd::new(a.reader(), PollFlags::IN));
            }
            if let Some(b) = wake_b {
                fds.push(PollFd::new(b.reader(), PollFlags::IN));
            }
            match poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Ok(PollOutcome::TimedOut),
                Ok(_) => {
                    let wake_ready = fds[1..].iter().any(|fd| !fd.revents().is_empty());
                    if wake_ready {
                        return Ok(PollOutcome::Woken);
                    }
                    if !fds[0].revents().is_empty() {
                        return Ok(PollOutcome::Ready);
                    }
                }
                Err(e) if e == rustix::io::Errno::INTR => continue,
                Err(e) => return Err(io::Error::from(e)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (sock, wake_a, wake_b, want_write, deadline);
        Ok(PollOutcome::Ready)
    }
}

/// Non-mutating disconnect probe for a cloned `TcpStream` (`ADR-0110`).
///
/// Uses `poll(timeout=0)` followed by `recv(..., MSG_PEEK | MSG_DONTWAIT)` on Unix so it never
/// toggles `O_NONBLOCK` on the shared open file description.
pub(crate) fn is_peer_disconnected(sock: &TcpStream) -> bool {
    #[cfg(unix)]
    {
        let mut fds = [PollFd::new(
            sock,
            PollFlags::IN | PollFlags::HUP | PollFlags::ERR,
        )];
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        match poll(&mut fds, Some(&zero)) {
            Ok(0) => false,
            Ok(_) => {
                let rev = fds[0].revents();
                if rev.contains(PollFlags::HUP) || rev.contains(PollFlags::ERR) {
                    return true;
                }
                if rev.contains(PollFlags::IN) {
                    let mut byte = [0u8; 1];
                    return match recv(
                        sock.as_fd(),
                        &mut byte,
                        RecvFlags::PEEK | RecvFlags::DONTWAIT,
                    ) {
                        Ok((0, _)) => true,
                        Ok(_) => false,
                        Err(e)
                            if e == rustix::io::Errno::AGAIN
                                || e == rustix::io::Errno::WOULDBLOCK
                                || e == rustix::io::Errno::INTR =>
                        {
                            false
                        }
                        Err(_) => true,
                    };
                }
                false
            }
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = sock;
        false
    }
}
