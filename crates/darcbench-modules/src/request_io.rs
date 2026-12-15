//! Monotonic time and cooperative cancellation around blocking socket I/O.
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::module::ModuleReporter;

/// A single monotonic deadline for all phases of a connection. Tests supply
/// a simulated clock so even a minute of slow progress needs no real sleep.
#[derive(Clone, Copy)]
pub(crate) struct RequestDeadline<'a> {
    reporter: &'a dyn ModuleReporter,
    now: &'a dyn Fn() -> Instant,
    pub(crate) end: Instant,
    idle: Duration,
    poll: Duration,
}

impl<'a> RequestDeadline<'a> {
    pub(crate) fn new(
        reporter: &'a dyn ModuleReporter,
        now: &'a dyn Fn() -> Instant,
        end: Instant,
        idle: Duration,
        poll: Duration,
    ) -> Self {
        Self {
            reporter,
            now,
            end,
            idle,
            poll,
        }
    }

    pub(crate) fn now(self) -> Instant {
        (self.now)()
    }

    pub(crate) fn remaining(self) -> io::Result<Duration> {
        if self.reporter.is_cancelled() {
            // Interrupted is retryable inside write_all and rustls.
            return Err(io::Error::other("network request cancelled"));
        }
        let left = self.end.saturating_duration_since((self.now)());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "network deadline"));
        }
        Ok(left)
    }

    /// DNS and TCP connect are single blocking calls. The system resolver
    /// has no cancellation handle. Check both sides of each call and never
    /// pass a stale result to the next phase.
    pub(crate) fn blocking_phase<T>(
        self,
        operation: impl FnOnce(Duration) -> io::Result<T>,
    ) -> io::Result<(T, f64)> {
        let left = self.remaining()?;
        let started = (self.now)();
        let result = operation(left);
        let elapsed_ms = (self.now)().duration_since(started).as_secs_f64() * 1000.0;
        self.remaining()?;
        Ok((result?, elapsed_ms))
    }

    pub(crate) fn socket_io(
        self,
        mut operation: impl FnMut(Duration) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let wait = Self {
            end: self.end.min((self.now)() + self.idle),
            ..self
        };
        loop {
            let result = operation(wait.remaining()?.min(self.poll));
            // A socket can wake late with data. Never count a late success.
            wait.remaining()?;
            if !result.as_ref().is_err_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                )
            }) {
                return result;
            }
        }
    }
}

/// Bound every TCP operation below rustls. One plaintext read can consume
/// many TLS records, including records that yield no application data.
pub(crate) struct RequestSocket<'a> {
    tcp: TcpStream,
    deadline: RequestDeadline<'a>,
    read_timeout: Option<Duration>,
}

impl<'a> RequestSocket<'a> {
    pub(crate) fn new(tcp: TcpStream, deadline: RequestDeadline<'a>) -> Self {
        Self {
            tcp,
            deadline,
            read_timeout: None,
        }
    }
}

impl Read for RequestSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.deadline.socket_io(|timeout| {
            // Avoid a setsockopt call per record in the throughput window.
            if self.read_timeout != Some(timeout) {
                self.tcp.set_read_timeout(Some(timeout))?;
                self.read_timeout = Some(timeout);
            }
            self.tcp.read(buf)
        })
    }
}

impl Write for RequestSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[io::IoSlice::new(buf)])
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.deadline.socket_io(|timeout| {
            self.tcp.set_write_timeout(Some(timeout))?;
            self.tcp.write_vectored(bufs)
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.deadline.remaining()?;
        self.tcp.flush()
    }
}
