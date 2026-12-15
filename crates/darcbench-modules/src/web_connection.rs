//! Blocking HTTP transport shared by the static origin client and its external
//! consent and report channels. Keep the deadline below rustls so that a
//! fragmented handshake cannot renew the budget on each underlying read.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
mod tests {
    use super::*;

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
