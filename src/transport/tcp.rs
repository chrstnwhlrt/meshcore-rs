//! TCP transport for companion radios on WiFi or Ethernet.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc;

use crate::error::{Error, Result};
use crate::protocol::frame::encode;
use crate::transport::{
    BoxFuture, FrameWriter, LINK_CAPACITY, Link, StreamWriter, Transport, spawn_stream_reader,
};

/// The most frames that go out without one coming in. Instead of sending the
/// next, the connection is taken for dead (as in meshcore_py's TCP transport).
const MAX_UNANSWERED: u32 = 4;

/// Connects over TCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpTransport {
    host: String,
    port: u16,
    connect_timeout: Duration,
}

impl TcpTransport {
    /// A transport to `host:port`.
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// Sets how long to wait for the TCP connection (default 10 s).
    #[must_use]
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
}

impl Transport for TcpTransport {
    fn open(&self) -> BoxFuture<'_, Result<Link>> {
        Box::pin(async move {
            let target = self.describe();
            log::debug!(target: "meshcore", "connecting to {target}");
            let stream = tokio::time::timeout(
                self.connect_timeout,
                TcpStream::connect((self.host.as_str(), self.port)),
            )
            .await
            .map_err(|_| Error::Timeout)??;
            stream.set_nodelay(true)?;
            let (reader, writer) = stream.into_split();
            let (sender, events) = mpsc::channel(LINK_CAPACITY);
            let unanswered = Arc::new(AtomicU32::new(0));
            let reader_task =
                spawn_stream_reader(reader, sender.clone(), "tcp", Some(Arc::clone(&unanswered)));
            log::info!(target: "meshcore", "TCP Connection started");
            Ok(Link {
                info: target,
                events,
                writer: Box::new(TcpWriter {
                    stream: StreamWriter::new(writer, "tcp", reader_task, sender),
                    unanswered,
                }),
            })
        })
    }

    fn describe(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

struct TcpWriter {
    stream: StreamWriter<OwnedWriteHalf>,
    /// The frames sent since the last one received. Any frame shows that the
    /// link is alive, also one the device sends unasked.
    unanswered: Arc<AtomicU32>,
}

impl FrameWriter for TcpWriter {
    fn write_frame<'a>(&'a mut self, frame: &'a [u8]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // A frame that does not fit is refused and does not count as sent.
            let framed = encode(frame)?;
            let unanswered = 1 + self.unanswered.fetch_add(1, Ordering::Relaxed);
            if unanswered > MAX_UNANSWERED {
                log::debug!(
                    target: "meshcore",
                    "TCP link taken for dead: {MAX_UNANSWERED} frames without an answer"
                );
                self.stream.report_lost("tcp_no_response".into()).await;
                return Err(Error::ConnectionLost);
            }
            self.stream.write(&framed).await
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.stream.close()
    }
}
