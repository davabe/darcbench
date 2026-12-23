//! Blocking HTTP transport shared by the static origin, its client and the
//! external consent and report channels. Keep the deadline below rustls so
//! that a fragmented handshake cannot renew the budget on each underlying read.

use std::io::{self, IoSlice, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Wakes a thread blocked in `accept`. Every clone shares the socket, so the
/// owner needs no connection to its own address, which a firewall or a full
/// backlog could prevent. False means the thread may still be blocked.
pub(crate) fn stop_listening(listener: &TcpListener) -> bool {
    rustix::net::shutdown(listener, rustix::net::Shutdown::Both).is_ok()
}

pub(crate) struct Socket {
    tcp: TcpStream,
    deadline: Option<Instant>,
    timeout: Duration,
}

impl Socket {
    pub(crate) fn new(
        tcp: TcpStream,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        Ok(Self {
            tcp,
            deadline,
            timeout,
        })
    }

    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    fn remaining(deadline: Instant, timeout: Duration) -> io::Result<Duration> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "session deadline"));
        }
        Ok(left.min(timeout))
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(end) = self.deadline {
            self.tcp
                .set_read_timeout(Some(Self::remaining(end, self.timeout)?))?;
        }
        self.tcp.read(buffer)
    }
}

impl Write for Socket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if let Some(end) = self.deadline {
            self.tcp
                .set_write_timeout(Some(Self::remaining(end, self.timeout)?))?;
        }
        self.tcp.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// The origin's side of a TLS connection.
///
/// rustls keeps reading until a record is complete and keeps writing until its
/// buffer is empty, so a limit checked above it is never reached while the
/// peer moves one byte at a time. [`Socket`] sets a timeout before every
/// operation. That is a system call in the measured path, so this one leaves
/// the timeouts set at accept alone and compares a clock around them. A limit
/// can therefore be overrun by one socket timeout and no more.
pub(crate) struct ServerSocket<'a> {
    tcp: TcpStream,
    stopping: &'a AtomicBool,
    budgets: Budgets,
    limit: Option<Instant>,
}

/// How long one phase of a [`ServerSocket`] may take, however it is split up.
#[derive(Clone, Copy)]
pub(crate) struct Budgets {
    /// The handshake with the first head, then each head from its first byte.
    pub(crate) head: Duration,
    pub(crate) response: Duration,
}

impl<'a> ServerSocket<'a> {
    pub(crate) fn new(tcp: TcpStream, stopping: &'a AtomicBool, budgets: Budgets) -> Self {
        Self {
            tcp,
            stopping,
            budgets,
            limit: Some(Instant::now() + budgets.head),
        }
    }

    /// Waits for a peer that owes nothing. Its next byte starts the budget.
    pub(crate) fn await_head(&mut self) {
        self.limit = None;
    }

    pub(crate) fn begin_response(&mut self) {
        self.limit = Some(Instant::now() + self.budgets.response);
    }

    /// The raw socket, for one last write that no limit should refuse.
    pub(crate) fn tcp(&mut self) -> &mut TcpStream {
        &mut self.tcp
    }

    fn within_limit(&self) -> io::Result<()> {
        // Not a timeout: the caller retries those, and this one is final.
        match self.limit {
            Some(limit) if Instant::now() >= limit => Err(io::ErrorKind::ConnectionAborted.into()),
            _ => Ok(()),
        }
    }

    fn may_write(&self) -> io::Result<()> {
        if self.stopping.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.within_limit()
    }
}

impl Read for ServerSocket<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Reported like a silent poll, so the request loop sees the flag and
        // ends the connection in order.
        if self.stopping.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.within_limit()?;
        let read = self.tcp.read(buffer)?;
        if self.limit.is_none() {
            self.limit = Some(Instant::now() + self.budgets.head);
        }
        Ok(read)
    }
}

impl Write for ServerSocket<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.may_write()?;
        self.tcp.write(buffer)
    }

    // rustls gathers its records into one call. The default would split them.
    fn write_vectored(&mut self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
        self.may_write()?;
        self.tcp.write_vectored(buffers)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

pub(crate) enum Connection {
    Plain(Socket),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Socket>>),
}

impl Connection {
    pub(crate) fn connect(
        address: SocketAddr,
        tls: Option<&Arc<rustls::ClientConfig>>,
        timeout: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        let wait = match deadline {
            Some(end) => Socket::remaining(end, timeout)?,
            None => timeout,
        };
        let stream = TcpStream::connect_timeout(&address, wait)?;
        stream.set_nodelay(true)?;
        let socket = Socket::new(stream, timeout, deadline)?;
        let Some(config) = tls else {
            return Ok(Self::Plain(socket));
        };
        let name = rustls_pki_types::ServerName::IpAddress(address.ip().into());
        let client =
            rustls::ClientConnection::new(Arc::clone(config), name).map_err(io::Error::other)?;
        Ok(Self::Tls(Box::new(rustls::StreamOwned::new(
            client, socket,
        ))))
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn stopping_the_origin_ends_reads_and_writes_the_peer_would_allow() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stopping = AtomicBool::new(false);
        let budget = Duration::from_secs(5);
        let mut socket = ServerSocket::new(
            listener.accept().unwrap().0,
            &stopping,
            Budgets {
                head: budget,
                response: budget,
            },
        );
        peer.write_all(b"xx").unwrap();
        let mut byte = [0];
        assert_eq!(socket.read(&mut byte).unwrap(), 1);
        assert_eq!(socket.write(b"y").unwrap(), 1);

        stopping.store(true, Ordering::SeqCst);
        let kind = |result: io::Result<usize>| result.unwrap_err().kind();
        assert_eq!(kind(socket.read(&mut byte)), io::ErrorKind::WouldBlock);
        assert_eq!(kind(socket.write(b"y")), io::ErrorKind::ConnectionAborted);
        assert_eq!(
            kind(socket.write_vectored(&[IoSlice::new(b"y")])),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn an_expired_deadline_stops_even_a_ready_transfer() {
        let timeout = Duration::from_secs(5);
        assert_eq!(
            Socket::remaining(Instant::now(), timeout).map_err(|e| e.kind()),
            Err(io::ErrorKind::TimedOut)
        );
        assert_eq!(
            Socket::remaining(Instant::now() + timeout * 2, timeout).ok(),
            Some(timeout)
        );
    }
}
