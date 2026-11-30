//! Connection manager for a QUIC-based client/server performance tester.
//
//! This module provides a thin, async-friendly wrapper around **quiche** that
//! drives a single QUIC connection over a `smol::net::UdpSocket`. It handles the
//! UDP I/O loop, buffers, and timeout scheduling while exposing a high-level
//! `transfer` API that can be called to move a fixed-size payload while
//! recording standard QUIC connection metrics.
//!
//! The implementation is deliberately minimal - it only supports a single
//! client-initiated stream (via `StreamManager`) and does not implement
//! connection retries or server-initiated streams.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Instant;

use futures::future::FutureExt;
use quiche::{Config, Connection, ConnectionId, RecvInfo, SendInfo};
use rand::RngExt;
use smol::Timer;
use smol::net::UdpSocket;

use crate::config;
use crate::stream::StreamManager;

/// Default capacity for our send and receive buffers.
const BUF_CAPACITY: usize = 65_535; // 64 KiB

/// Manages a single QUIC connection over UDP.
///
/// # Typical workflow
/// 1. Call [`Self::connect`] (client) or [`Self::listen`] (server) to
///    obtain an instance.
/// 2. Both client and server invoke [`Self::into_transfer`] with the desired
///    payload length; the method drives the event loop until the stream and
///    connection have both closed.
pub struct ConnectionManager {
    /// The underlying [`smol::net::UdpSocket`] used for all network I/O.
    sock: UdpSocket,
    /// The [`quiche::Connection`] instance representing the QUIC state.
    conn: Connection,
    /// Static, fixed-size buffer to hold inbound UDP packets until we transfer
    /// the data to QUIC.
    recv_buf: Box<[u8; BUF_CAPACITY]>,
    /// Static, fixed-size buffer to hold outbound UDP packets from QUIC until
    /// we transfer them to the kernel/network.
    send_buf: Box<[u8; BUF_CAPACITY]>,
    /// If we have a UDP packet that needs to be sent out, this holds the info
    /// needed to send the data on the socket.
    pending_send: Option<SendBufInfo>,
}

/// Internal event that drives the async I/O loop.
///
/// The enum is used by [`ConnectionManager::next`] to report which of multiple
/// concurrent asynchronous events completed first.
enum Event {
    /// A UDP packet was successfully transmitted. The contained value is the
    /// number of bytes written via [`smol::net::UdpSocket::send_to`].
    Sent(usize),
    /// A UDP packet arrived from the network. The contained tuple holds the
    /// length of data read via [`smol::net::UdpSocket::recv_from`] and the
    /// address of the peer from which we received the packet.
    Received((usize, SocketAddr)),
    /// QUIC reported that a timeout elapsed and
    /// [`quiche::Connection::on_timeout`] should be invoked.
    TimedOut,
}

/// The information needed to execute `socket.send_to()`. This information
/// applies to the data currently in the connection manager's send buffer.
#[derive(Copy, Clone, Debug)]
struct SendBufInfo {
    /// The peer address to which we send the data.
    to: SocketAddr,
    /// We should wait until this time to send the bytes to follow the pacing
    /// request from QUIC's congestion control algorithm.
    at: Instant,
    /// The number of bytes we should send from the front of the send buffer.
    len: usize,
}

impl From<(usize, SendInfo)> for SendBufInfo {
    fn from(value: (usize, SendInfo)) -> Self {
        let (len, info) = value;
        SendBufInfo {
            to: info.to,
            at: info.at,
            len,
        }
    }
}

impl ConnectionManager {
    /// Creates a new client-side QUIC connection.
    ///
    /// The function binds local and initiates the QUIC client connection via
    /// [`quiche::connect`].
    ///
    /// # Parameters
    /// * `local` - The local address to bind the [`smol::net::UdpSocket`]
    ///   socket to. `0.0.0.0:0` can be used to let the OS choose a port.
    /// * `peer` - The remote socket address of the QUIC server.
    /// * `config` - A mutable [`quiche::Config`] to apply when connecting.
    /// * `sqlog_path` - The path where to write the sqlog performance metrics.
    ///
    /// # Returns
    /// A fully initialized [`ConnectionManager`] ready to drive the I/O loop. Any
    /// underlying socket or QUIC error is propagated.
    pub async fn connect(
        local: SocketAddr,
        peer: SocketAddr,
        mut config: Config,
        sqlog_path: PathBuf,
    ) -> anyhow::Result<Self> {
        // Get our underlying udp socket.
        let sock = UdpSocket::bind(local).await?;

        // Use the OS-assigned address:port for our QUIC connection.
        let local = sock.local_addr()?;

        // Quic requires a connection id.
        let cid = generate_connection_id();

        // Establish a connection context for the peer. The first param is None
        // so that we don't validate the peer's cert.
        let mut conn = quiche::connect(None, &cid, local, peer, &mut config)?;

        // Record performance metrics the connection.
        config::enable_quic_qlog(&mut conn, sqlog_path, "client")?;

        let (recv_buf, mut send_buf) =
            (Box::new([0u8; BUF_CAPACITY]), Box::new([0u8; BUF_CAPACITY]));

        // Queue the initial QUIC connection handshake message.
        let (len, info) = conn.send(&mut *send_buf)?;

        Ok(Self {
            sock,
            conn,
            recv_buf,
            send_buf,
            pending_send: Some((len, info).into()),
        })
    }

    /// Creates a new server-side QUIC connection.
    ///
    /// The function blocks until it receives the first packet from a client,
    /// then builds the server connection state around it.
    ///
    /// # Parameters
    /// * `local` - The address to bind the listening [`smol::net::UdpSocket`].
    /// * `config` - A mutable [`quiche::Config`] to apply to the accepted connection.
    /// * `sqlog_path` - The path where to write the sqlog performance metrics.
    ///
    /// # Returns
    /// A [`ConnectionManager`] ready to drive the I/O loop. Any underlying socket
    /// or QUIC error is propagated.
    pub async fn listen(
        local: SocketAddr,
        mut config: Config,
        sqlog_path: PathBuf,
    ) -> anyhow::Result<Self> {
        // Get our underlying udp socket.
        let sock = UdpSocket::bind(local).await?;

        // Use the OS-assigned address:port for our QUIC connection.
        let local = sock.local_addr()?;

        let (mut recv_buf, send_buf) =
            (Box::new([0u8; BUF_CAPACITY]), Box::new([0u8; BUF_CAPACITY]));

        // Wait for the initial handshake message.
        let (len, from) = sock.recv_from(&mut *recv_buf).await?;

        // Quic requires a connection id.
        let cid = generate_connection_id();

        // Establish a connection context for the server. The None param is for
        // retrying a connection, which we do not support.
        let mut conn = quiche::accept(&cid, None, local, from, &mut config)?;

        // Record performance metrics the connection.
        config::enable_quic_qlog(&mut conn, sqlog_path, "server")?;

        let mut mgr = Self {
            sock,
            conn,
            recv_buf,
            send_buf,
            pending_send: None,
        };

        // Push the data from the sock.recv_from() into the QUIC conn.
        mgr.drain_recv_buf(len, from)?;

        Ok(mgr)
    }

    /// Drives the full data transfer for a single stream.
    ///
    /// The method creates a [`StreamManager`] with the requested payload size and
    /// then runs the main transfer I/O loop which repeatedly:
    ///
    /// 1. Calls [`StreamManager::process`] to let the stream feed fake stream
    ///    data into the connection, generating QUIC frames.
    /// 2. Moves any pending outbound data from QUIC into our UDP send buffer.
    /// 3. Awaits the next multiplexed network or timeout event.
    /// 4. Handles the event that occured next.
    ///
    /// The loop exits when both the stream reports [`StreamManager::finished`]
    /// **and** the QUIC connection has entered the closed state
    /// ([`quiche::Connection::is_closed`]). Any I/O or QUIC error is
    /// propagated.
    pub async fn into_transfer(mut self, send_len: usize) -> anyhow::Result<()> {
        // Create a stream to generate the QUIC payload data.
        let mut stream = if self.conn.is_server() {
            StreamManager::new_server(send_len)
        } else {
            StreamManager::new_client(send_len)
        };

        loop {
            // Transfer all possible stream data to the QUIC stack.
            stream.process(&mut self.conn)?;

            // Send everything we can without blocking.
            self.send_until_blocked()?;

            // Check transfer termination condition.
            if stream.finished() && self.conn.is_closed() {
                return Ok(());
            }

            // Handle the next async event that occurs.
            match self.wait_any().await? {
                Event::Sent(len) => {
                    // A pending send completed.
                    let info = self.pending_send.take().unwrap();
                    self.handle_sent(len, info);
                    self.send_until_blocked()?
                }
                Event::Received((len, from)) => {
                    // New data was received.
                    self.handle_received(len, from)?;
                    self.recv_until_blocked()?;
                }
                Event::TimedOut => self.conn.on_timeout(),
            }
        }
    }

    /// Attempts to immediately send as many QUIC packets as possible until a
    /// blocking condition is met, preserving a leftover unsent message in
    /// `self.pending_send` for the next attempt.
    fn send_until_blocked(&mut self) -> anyhow::Result<()> {
        loop {
            let mut maybe_info = self.pending_send.take();
            if maybe_info.is_none() {
                maybe_info = self.fill_send_buf()?;
            }

            if let Some(info) = maybe_info {
                match self.try_send(info)? {
                    Some(len) => self.handle_sent(len, info),
                    None => {
                        self.pending_send = Some(info);
                        return Ok(());
                    }
                }
            } else {
                return Ok(());
            }
        }
    }

    /// Pulls pending UDP data from the QUIC connection into [`Self::send_buf`].
    ///
    /// If [`Self::next_send`] is [`Some`], we already have UDP data that needs
    /// to be sent to the network and this function does nothing. If
    /// [`Self::next_send`] is [`None`], our [`Self::send_buf`] is clear and we
    /// ask QUIC to add to it, cacheing the corresponding length and
    /// [`quiche::SendInfo`] in [`Self::next_send`] to inform our
    /// [`smol::net::UdpSocket::send_to`] call later.
    fn fill_send_buf(&mut self) -> anyhow::Result<Option<SendBufInfo>> {
        match self.conn.send(&mut *self.send_buf) {
            Ok(info) => Ok(Some(info.into())),
            Err(quiche::Error::Done) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Try to send data from our send buf following the given info. `Ok(None)`
    /// is returned if we were unable to send the message, because either we did
    /// not reached the send pacing time yet, or the send would block.
    fn try_send(&self, info: SendBufInfo) -> anyhow::Result<Option<usize>> {
        if info.at <= Instant::now() {
            self.sock
                .send_to(&self.send_buf[..info.len], info.to)
                .now_or_never()
                .transpose()
                .map_err(|e| e.into())
        } else {
            Ok(None)
        }
    }

    /// Called after a send succeeds; asserts that the size we requested to send
    /// was actually sent, and logs a message at trace level.
    fn handle_sent(&self, len: usize, info: SendBufInfo) {
        assert_eq!(len, info.len);
        log::trace!("Sent {len} bytes to {:?}", info.to);
    }

    /// Attempts to receive as many QUIC packets as possible until a blocking
    /// condition is met.
    fn recv_until_blocked(&mut self) -> anyhow::Result<()> {
        while let Some((len, from)) = self.try_recv()? {
            self.handle_received(len, from)?;
        }
        Ok(())
    }

    /// Try to receive the next packet, `Ok(None)` is returned if we were unable
    /// to send the message because the recv would block.
    fn try_recv(&mut self) -> anyhow::Result<Option<(usize, SocketAddr)>> {
        self.sock
            .recv_from(&mut *self.recv_buf)
            .now_or_never()
            .transpose()
            .map_err(|e| e.into())
    }

    /// Called after a recv succeeds; drains the recv buf by pushing the
    /// received data to the QUIC backend, and logs a message at trace level.
    fn handle_received(&mut self, len: usize, from: SocketAddr) -> anyhow::Result<()> {
        self.drain_recv_buf(len, from)?;
        log::trace!("Received {len} bytes from {:?}", from);
        Ok(())
    }

    /// Repeatedly pushes UDP data in our [`Self::recv_buf`] into the QUIC connection
    /// until all `len` bytes have been consumed or QUIC returns an error. After
    /// this function is called, our [`Self::recv_buf`] is considered "cleared".
    fn drain_recv_buf(&mut self, len: usize, from: SocketAddr) -> anyhow::Result<()> {
        let to = self.sock.local_addr()?;
        let info = RecvInfo { from, to };
        let mut cursor = 0;

        // This needs to be done in a loop, because QUIC may not process all of
        // the data at once.
        while cursor < len {
            let n = self.conn.recv(&mut self.recv_buf[cursor..len], info)?;
            cursor += n
        }

        Ok(())
    }

    /// Waits for the next I/O or timeout event and returns an [`Event`].
    ///
    /// The function constructs three futures, one for sending from the
    /// [`Self::send_buf`] to the network, one for receiving from the network
    /// into the [`Self::recv_buf`], and one for next QUIC timeout. Whichever
    /// event occurs first is returned.
    async fn wait_any(&mut self) -> anyhow::Result<Event> {
        // Get the futures that can produce new events.
        let send_fut = send_pending_or_never(&self.sock, &*self.send_buf, self.pending_send).fuse();
        let recv_fut = recv_next(&self.sock, &mut *self.recv_buf).fuse();
        let timeout_fut = timeout_or_never(&self.conn).fuse();

        // Monitor all branches simultaneously.
        futures::pin_mut!(send_fut, recv_fut, timeout_fut);
        Ok(futures::select! {
            result = send_fut => Event::Sent(result?),
            result = recv_fut => Event::Received(result?),
            _ = timeout_fut => Event::TimedOut,
        })
    }
}

/// Generates a new random QUIC connection identifier.
///
/// The function creates a 16-byte identifier using the global random number
/// generator from the **rand** crate and returns it with a `'static` lifetime
/// (the owned `Vec<u8>` is stored inside the `ConnectionId` instance).
///
/// This identifier is used both on the client side ([`quiche::connect`]) and
/// the server side ([`quiche::accept`]) to satisfy QUIC's requirement for a
/// connection ID.
fn generate_connection_id() -> ConnectionId<'static> {
    let mut raw_id = [0u8; 16];
    rand::rng().fill(&mut raw_id);
    ConnectionId::from_vec(raw_id.to_vec())
}

/// Asynchronously send the next message from buf using the pending send buf
/// info. If we have no pending message, this function does not return.
async fn send_pending_or_never(
    sock: &UdpSocket,
    buf: &[u8],
    pending: Option<SendBufInfo>,
) -> anyhow::Result<usize> {
    if let Some(info) = pending {
        if info.at > Instant::now() {
            Timer::at(info.at).await;
        }
        sock.send_to(&buf[..info.len], info.to)
            .await
            .map_err(|e| e.into())
    } else {
        Timer::never().await;
        unreachable!()
    }
}

/// Asynchronously receive the next message into buf.
async fn recv_next(sock: &UdpSocket, buf: &mut [u8]) -> anyhow::Result<(usize, SocketAddr)> {
    sock.recv_from(buf).await.map_err(|e| e.into())
}

/// Asynchronously wait until the next connection timeout. If there is no
/// connection timeout, this function does not return.
async fn timeout_or_never(conn: &Connection) {
    match conn.timeout() {
        Some(dur) => Timer::after(dur),
        None => Timer::never(),
    }
    .await;
}
