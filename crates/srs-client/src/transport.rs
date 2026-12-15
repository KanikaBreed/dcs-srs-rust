use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use srs_protocol::control::{ControlDecoder, ControlMessage};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    sync::watch,
    time::timeout,
};

use crate::Error;

pub(crate) struct Transport {
    socket: TcpStream,
    decoder: ControlDecoder,
    buffer: [u8; 8192],
    start: usize,
    end: usize,
    write_timeout: Duration,
    /// Last outbound-write stamp (upstream `_lastSent`, stamped
    /// before every write attempt, including failed ones).
    last_sent: Instant,
    alive: watch::Sender<bool>,
}

impl Transport {
    pub async fn connect(address: SocketAddr, deadline: Duration) -> Result<Self, Error> {
        let tcp_socket = if address.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        tcp_socket.set_nodelay(true)?;
        let stream = timeout(deadline, tcp_socket.connect(address))
            .await
            .map_err(|_| Error::Timeout)??;
        // TCP keepalive via socket2 (Tokio's TcpSocket only exposes the
        // boolean, whose OS-default idle is far too long to detect a
        // half-open peer): first probe after 30 s idle, then every 5 s,
        // declared dead after 3 unanswered probes. Any traffic (including
        // the session's 60 s refresh writes and inbound updates) resets
        // the idle timer, so healthy idle sessions stay silent. Setting
        // parameters is best-effort: platforms without full support keep
        // the boolean enabled and fall back to write/UDP deadlines.
        let std_stream = stream.into_std()?;
        let sock_ref = socket2::SockRef::from(&std_stream);
        let _ = sock_ref.set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(5))
                .with_retries(3),
        );
        let socket = TcpStream::from_std(std_stream)?;
        Ok(Self {
            socket,
            decoder: ControlDecoder::default(),
            buffer: [0; 8192],
            start: 0,
            end: 0,
            write_timeout: deadline,
            last_sent: Instant::now(),
            alive: watch::channel(true).0,
        })
    }

    pub fn liveness(&self) -> watch::Receiver<bool> {
        self.alive.subscribe()
    }

    /// When the last outbound control message was stamped
    /// (upstream `_lastSent`).
    pub fn last_sent(&self) -> Instant {
        self.last_sent
    }

    pub async fn send(&mut self, message: &ControlMessage) -> Result<(), Error> {
        // Stamp before the write attempt, like upstream: a failed
        // write still counts as activity for the idle deadline
        // (the write error itself drives teardown anyway).
        self.last_sent = Instant::now();
        // Zeroizing so an encoded coalition password does not linger in a
        // freed heap buffer after the write completes.
        let bytes = zeroize::Zeroizing::new(message.encode()?);
        timeout(self.write_timeout, self.socket.write_all(&bytes))
            .await
            .map_err(|_| Error::Timeout)??;
        Ok(())
    }

    /// Cancellation-safe for heartbeat selection: decoder and unread coalesced
    /// bytes stay here; Tokio read does not consume bytes on cancellation.
    pub async fn receive(&mut self) -> Result<ControlMessage, Error> {
        loop {
            if self.start < self.end {
                let mut input = &self.buffer[self.start..self.end];
                let message = self.decoder.decode(&mut input)?;
                self.start = self.end - input.len();
                if let Some(message) = message {
                    return Ok(message);
                }
            }
            // Keep the consumed range intact while read is pending. Resetting
            // start before the await would replay the old buffer if a radio
            // edit or refresh cancelled this read before new bytes arrived.
            let count = self.socket.read(&mut self.buffer).await?;
            self.start = 0;
            self.end = count;
            if self.end == 0 {
                std::mem::take(&mut self.decoder).finish()?;
                return Err(Error::Disconnected);
            }
        }
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.alive.send_replace(false);
    }
}
