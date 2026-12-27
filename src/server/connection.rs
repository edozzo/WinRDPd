//! Ends connections of clients that do not read or stay too long.
//!
//! IronRDP waits for a slow client in many places, and a client that stops reading would keep the
//! only connection. The limits therefore apply to the socket, below everything that could wait.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use ironrdp_server::{ConnectionSource, IncomingConnection, TransportTls};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep, sleep};

use crate::log::log;

/// How long a client may take nothing at all while data waits for it.
const STALL_LIMIT: Duration = Duration::from_secs(30);
/// For the reason of the end to arrive.
const GRACE: Duration = Duration::from_secs(5);
/// How late a limit may be noticed.
const TICK: Duration = Duration::from_millis(500);
/// Accepting may fail again at once, for example without free handles.
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// When a connection must be over, whatever the client does.
#[derive(Default)]
pub struct Connection(Mutex<Ends>);

#[derive(Default)]
struct Ends {
    /// Until the login.
    login: Option<Instant>,
    /// Once the session is over.
    session: Option<Instant>,
}

impl Connection {
    fn ends(&self) -> MutexGuard<'_, Ends> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn must_log_in_within(&self, limit: Duration) {
        self.ends().login = Some(Instant::now() + limit);
    }

    pub fn logged_in(&self) {
        self.ends().login = None;
    }

    /// The session is over, and the client has a moment to learn why.
    pub fn end(&self) {
        self.ends().session.get_or_insert(Instant::now() + GRACE);
    }

    fn is_over(&self) -> bool {
        let ends = self.ends();
        let now = Instant::now();
        [ends.login, ends.session]
            .into_iter()
            .flatten()
            .any(|end| end <= now)
    }

    #[cfg(test)]
    pub fn waits_for_login(&self) -> bool {
        self.ends().login.is_some()
    }
}

/// Finds the state of the current connection. Clones share it.
#[derive(Clone, Default)]
pub struct Connections(Arc<Mutex<Known>>);

#[derive(Default)]
struct Known {
    /// The one that arrived last. It may be about to be refused, while another one is served.
    latest: Arc<Connection>,
    served: Arc<Connection>,
}

impl Connections {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arrived(&self) -> Arc<Connection> {
        let connection = Arc::new(Connection::default());
        self.known().latest = Arc::clone(&connection);
        connection
    }

    /// The server decided to serve the connection that arrived last. No other one can arrive
    /// between its arrival and this decision.
    pub fn serve_latest(&self) -> Arc<Connection> {
        let mut known = self.known();
        known.served = Arc::clone(&known.latest);
        Arc::clone(&known.served)
    }

    pub fn served(&self) -> Arc<Connection> {
        Arc::clone(&self.known().served)
    }
}

/// Accepts connections with limits.
pub struct Listener {
    listener: TcpListener,
    connections: Connections,
}

impl Listener {
    /// Must run inside a Tokio runtime.
    pub fn new(listener: std::net::TcpListener, connections: Connections) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener: TcpListener::from_std(listener)?,
            connections,
        })
    }
}

#[async_trait::async_trait]
impl ConnectionSource for Listener {
    type Stream = Limited<TcpStream>;

    async fn accept(&mut self) -> io::Result<Option<IncomingConnection<Self::Stream>>> {
        let (stream, peer): (TcpStream, SocketAddr) = match self.listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                sleep(ACCEPT_PAUSE).await;
                return Err(error);
            }
        };
        // Without it, small answers wait for the client. That is only slow, so a failure is no reason
        // to refuse the client.
        let _ = stream.set_nodelay(true);
        let stream = Limited::new(stream, self.connections.arrived());
        Ok(Some(IncomingConnection::new(
            stream,
            TransportTls::Managed,
            Some(peer),
        )))
    }
}

/// A stream that fails once the client has taken nothing for too long or its time is over.
pub struct Limited<S> {
    stream: S,
    connection: Arc<Connection>,
    /// Since when data waits without any progress.
    stalled: Option<Instant>,
    /// One for each direction, because different tasks may wait for them.
    read_tick: Pin<Box<Sleep>>,
    write_tick: Pin<Box<Sleep>>,
}

impl<S> Limited<S> {
    fn new(stream: S, connection: Arc<Connection>) -> Self {
        Self {
            stream,
            connection,
            stalled: None,
            read_tick: Box::pin(sleep(TICK)),
            write_tick: Box::pin(sleep(TICK)),
        }
    }

    fn check(&self) -> io::Result<()> {
        let is_stalled = self
            .stalled
            .is_some_and(|since| since.elapsed() >= STALL_LIMIT);
        if is_stalled || self.connection.is_over() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// Fails if a limit is over, and otherwise wakes the task again to look.
    fn wait<T>(&mut self, writing: bool, context: &mut Context<'_>) -> Poll<io::Result<T>> {
        let tick = if writing {
            &mut self.write_tick
        } else {
            &mut self.read_tick
        };
        while tick.as_mut().poll(context).is_ready() {
            tick.as_mut().reset(Instant::now() + TICK);
        }
        Poll::Pending
    }

    fn written(
        &mut self,
        result: Poll<io::Result<usize>>,
        context: &mut Context<'_>,
    ) -> Poll<io::Result<usize>> {
        if result.is_ready() {
            self.stalled = None;
            return result;
        }
        if self.stalled.is_none() {
            self.stalled = Some(Instant::now());
        }
        if let Err(error) = self.check() {
            log("the client was disconnected because it stopped reading");
            return Poll::Ready(Err(error));
        }
        self.wait(true, context)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Limited<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check()?;
        match Pin::new(&mut this.stream).poll_read(context, buffer) {
            Poll::Pending => this.wait(false, context),
            ready => ready,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Limited<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check()?;
        let result = Pin::new(&mut this.stream).poll_write(context, bytes);
        this.written(result, context)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check()?;
        let result = Pin::new(&mut this.stream).poll_write_vectored(context, parts);
        this.written(result, context)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check()?;
        match Pin::new(&mut this.stream).poll_flush(context) {
            Poll::Pending => this.wait(true, context),
            ready => ready,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check()?;
        ready!(Pin::new(&mut this.stream).poll_shutdown(context))?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;

    fn limited() -> (Limited<DuplexStream>, DuplexStream, Arc<Connection>) {
        let connection = Arc::new(Connection::default());
        let (server, client) = duplex(8);
        (
            Limited::new(server, Arc::clone(&connection)),
            client,
            connection,
        )
    }

    fn assert_near(elapsed: Duration, limit: Duration) {
        assert!(elapsed >= limit && elapsed <= limit + TICK, "{elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn client_that_stops_reading_is_disconnected() {
        let (mut server, _client, _) = limited();
        let start = Instant::now();
        let error = server.write_all(&[0; 9]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_near(start.elapsed(), STALL_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_client_stays_until_its_session_ends() {
        let (mut server, mut client, connection) = limited();
        let start = Instant::now();
        tokio::spawn(async move {
            loop {
                sleep(STALL_LIMIT / 2).await;
                client.read_u8().await.unwrap();
            }
        });
        // Takes six times the limit, but never stands still for so long.
        server.write_all(&[0; 20]).await.unwrap();
        assert!(start.elapsed() > STALL_LIMIT * 5);
        connection.end();
        let end = Instant::now();
        assert!(server.write_all(&[0; 20]).await.is_err());
        assert!(end.elapsed() <= GRACE + TICK);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_is_disconnected_at_the_limit_of_the_login() {
        let limit = Duration::from_secs(150);
        let (mut server, _client, connection) = limited();
        connection.must_log_in_within(limit);
        let start = Instant::now();
        assert!(server.read_u8().await.is_err());
        assert_near(start.elapsed(), limit);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_stays_after_the_login() {
        let (mut server, mut client, connection) = limited();
        connection.must_log_in_within(Duration::from_secs(150));
        connection.logged_in();
        tokio::spawn(async move {
            sleep(Duration::from_secs(3600)).await;
            client.write_u8(7).await.unwrap();
            client
        });
        assert_eq!(server.read_u8().await.unwrap(), 7);
        // The end of a session is not undone by a late login.
        connection.end();
        connection.logged_in();
        assert!(server.read_u8().await.is_err());
    }

    #[test]
    fn refused_newcomer_does_not_replace_the_served_connection() {
        let connections = Connections::default();
        let first = connections.arrived();
        connections.serve_latest();
        let _refused = connections.arrived();
        assert!(Arc::ptr_eq(&connections.served(), &first));
    }
}
