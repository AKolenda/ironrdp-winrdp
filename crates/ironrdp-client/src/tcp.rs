//! Direct TCP transport for keyboard, pointer, display and control traffic.
use core::mem::MaybeUninit;
use core::net::SocketAddr;
use core::time::Duration;
use std::io;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use socket2::{SockRef, Socket, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tracing::warn;

// Even when graphics are flowing over UDP the main connection can be
// completely idle. Probe at the transport layer without generating input.
fn interactive_tcp(stream: TcpStream) -> TcpStream {
    if let Err(error) = stream.set_nodelay(true) {
        warn!(%error, "Could not enable TCP_NODELAY for interactive input");
    }
    PATIENT.apply(&SockRef::from(&stream));
    // Bulk data waits in this process, where a key press can overtake it, instead of in the kernel's send buffer,
    // where nothing can. This does not limit the data in flight.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(error) = SockRef::from(&stream).set_tcp_notsent_lowat(32 * 1024) {
        warn!(%error, "Could not set TCP_NOTSENT_LOWAT");
    }
    stream
}

/// How soon the operating system probes a silent connection and gives it up.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Limits {
    idle: u64,
    interval: u64,
    retries: u32,
    give_up: u64,
}

const PATIENT: Limits = Limits {
    idle: 30,
    interval: 10,
    retries: 3,
    give_up: 60,
};

/// For an established connection that has gone silent and whose session can be resumed.
const IMPATIENT: Limits = Limits {
    idle: 5,
    interval: 2,
    retries: 10,
    give_up: 25,
};

/// For a connection that is to resume a session, until it has.
///
/// Nothing else limits a sign-in, and losing the network then is the one failure that allows another attempt.
const RESUMING: Limits = Limits {
    idle: 5,
    interval: 2,
    retries: 5,
    give_up: 15,
};

impl Limits {
    fn apply(self, socket: &Socket) {
        let probes = TcpKeepalive::new().with_time(Duration::from_secs(self.idle));
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        ))]
        let probes = probes
            .with_interval(Duration::from_secs(self.interval))
            .with_retries(self.retries);
        if let Err(error) = socket.set_tcp_keepalive(&probes) {
            warn!(%error, "Could not configure TCP keepalive");
        }
        // Keepalive probes alone do not help when keyboard data is already
        // unacknowledged. Give a temporary outage time to recover, then let the
        // session's existing transport-failure policy take over.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = socket.set_tcp_user_timeout(Some(Duration::from_secs(self.give_up))) {
            warn!(%error, "Could not set TCP_USER_TIMEOUT");
        }
    }
}

/// How long nothing may arrive from the server before [`DeadLink`] shortens the wait for an answer.
const SILENCE: Duration = Duration::from_secs(10);

/// Gives a silent connection up sooner while its session could be resumed on a new one.
///
/// A connection that still delivers data keeps the limits of [`interactive_tcp`], however many packets it loses: the
/// operating system counts the time since its oldest retransmission, which a lossy link can exceed while it works.
pub(crate) struct DeadLink {
    /// A second handle to the socket, because the stream itself is type-erased by the time the session runs.
    socket: Socket,
    limits: Limits,
    /// Whether the session could be resumed on a new connection.
    resumable: bool,
    last_heard: Instant,
    /// What the socket held at the last look, when the session was not reading.
    unread: usize,
}

impl DeadLink {
    /// Watches `stream`, which is to resume an interrupted session when `resuming`.
    pub(crate) fn watch(stream: &TcpStream, resuming: bool) -> Option<Self> {
        let socket = SockRef::from(stream)
            .try_clone()
            .inspect_err(|error| warn!(%error, "Could not watch the connection for silence"))
            .ok()?;
        let limits = if resuming { RESUMING } else { PATIENT };
        if resuming {
            limits.apply(&socket);
        }
        Some(Self {
            socket,
            limits,
            resumable: false,
            last_heard: Instant::now(),
            unread: 0,
        })
    }

    /// Notes that something arrived from the server, over any transport, or that nothing could be read.
    pub(crate) fn heard(&mut self) {
        self.last_heard = Instant::now();
    }

    /// Applies the limits for how long the server has been silent. Sessions call this every few seconds.
    pub(crate) fn update(&mut self, resumable: bool) {
        self.resumable = resumable;
        self.unread = 0;
        self.apply_limits();
    }

    /// Does what [`Self::update`] does while the session waits to send and reads nothing.
    ///
    /// More data in the socket than before means that the server is still there.
    pub(crate) fn update_without_reading(&mut self) {
        let mut buffer = [MaybeUninit::uninit(); 8 * 1024];
        let unread = self.socket.peek(&mut buffer).unwrap_or(0);
        if unread == buffer.len() || self.unread < unread {
            self.heard();
        }
        self.unread = unread;
        self.apply_limits();
    }

    fn apply_limits(&mut self) {
        let limits = if self.resumable && SILENCE <= self.last_heard.elapsed() {
            IMPATIENT
        } else {
            PATIENT
        };
        if self.limits != limits {
            self.limits = limits;
            limits.apply(&self.socket);
        }
    }
}

/// How long an attempt runs alone before the next address is tried as well ([RFC 8305], "Connection Attempts").
///
/// [RFC 8305]: https://datatracker.ietf.org/doc/html/rfc8305#section-5
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// How many addresses are tried at once, so that a name with many of them does not flood the network.
///
/// A computer with virtual network adapters can register several addresses that are unreachable from elsewhere.
const MAX_ATTEMPTS: usize = 8;

pub(crate) async fn connect_tcp(dest: &str, attempt_timeout: Option<Duration>) -> io::Result<TcpStream> {
    // The operating system reports a resolver that cannot be reached without a portable error kind.
    let resolved = tokio::net::lookup_host(dest)
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::HostUnreachable, error))?;
    let addresses = alternate_families(resolved);
    if addresses.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{dest} resolved to no address"),
        ));
    }
    let attempts = addresses
        .into_iter()
        .map(|address| connect_address(address, attempt_timeout));
    first_connected(attempts).await.map(interactive_tcp)
}

/// Orders `addresses` so that the two families take turns, starting with the resolver's first choice.
///
/// Within a family the resolver's order is kept ([RFC 8305], "Sorting Addresses").
///
/// [RFC 8305]: https://datatracker.ietf.org/doc/html/rfc8305#section-4
fn alternate_families(addresses: impl Iterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut addresses = addresses.peekable();
    let Some(ipv4_first) = addresses.peek().map(SocketAddr::is_ipv4) else {
        return Vec::new();
    };
    let (preferred, alternate): (Vec<_>, Vec<_>) = addresses.partition(|address| address.is_ipv4() == ipv4_first);
    let (mut preferred, mut alternate) = (preferred.into_iter(), alternate.into_iter());
    core::iter::from_fn(|| {
        core::mem::swap(&mut preferred, &mut alternate);
        alternate.next().or_else(|| preferred.next())
    })
    .collect()
}

/// Returns the first connection of `attempts` to succeed, and drops the others.
///
/// The next attempt starts once the newest one has run for [`ATTEMPT_DELAY`], or as soon as one fails.
/// The error is that of the last attempt to fail.
async fn first_connected<T>(
    mut attempts: impl ExactSizeIterator<Item = impl Future<Output = io::Result<T>>>,
) -> io::Result<T> {
    let mut running = FuturesUnordered::new();
    let mut last_error = io::ErrorKind::NotFound.into();
    loop {
        running.extend(attempts.next());
        let may_start_another = attempts.len() != 0 && running.len() < MAX_ATTEMPTS;
        tokio::select! {
            biased;
            finished = running.next() => match finished {
                Some(Ok(stream)) => return Ok(stream),
                Some(Err(error)) => last_error = error,
                None => return Err(last_error),
            },
            () = tokio::time::sleep(ATTEMPT_DELAY), if may_start_another => {}
        }
    }
}

async fn connect_address(address: SocketAddr, timeout: Option<Duration>) -> io::Result<TcpStream> {
    let connect = TcpStream::connect(address);
    let Some(timeout) = timeout else {
        return connect.await;
    };
    tokio::time::timeout(timeout, connect).await.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{address} did not accept the connection within {timeout:?}"),
        ))
    })
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::future::pending;

    use tokio::time::sleep;

    use super::*;

    type Attempt<'a> = futures_util::future::LocalBoxFuture<'a, io::Result<usize>>;

    fn silent<'a>() -> Attempt<'a> {
        Box::pin(pending())
    }

    fn answers<'a>(delay_ms: u64, result: Result<usize, io::ErrorKind>) -> Attempt<'a> {
        Box::pin(async move {
            sleep(Duration::from_millis(delay_ms)).await;
            result.map_err(io::Error::from)
        })
    }

    // oracle: RFC 8305 §5. Each address that does not answer costs one attempt delay, and a failed one costs nothing.
    #[tokio::test(start_paused = true)]
    async fn unreachable_addresses_do_not_use_up_the_connect_timeout() {
        let start = Instant::now();
        let attempts = vec![silent(), silent(), answers(0, Ok(3))];
        assert_eq!(first_connected(attempts.into_iter()).await.unwrap(), 3);
        assert_eq!(start.elapsed(), Duration::from_millis(500));

        let start = Instant::now();
        let attempts = vec![answers(0, Err(io::ErrorKind::ConnectionRefused)), answers(0, Ok(2))];
        assert_eq!(first_connected(attempts.into_iter()).await.unwrap(), 2);
        assert!(start.elapsed() < Duration::from_millis(250));
    }

    // oracle: RFC 8305 §5. A responsive first address is the only connection, and a slow one stays in the race.
    #[tokio::test(start_paused = true)]
    async fn the_preferred_address_keeps_its_head_start() {
        let unexpected = async { panic!("a responsive address should be the only connection") };
        let attempts: Vec<Attempt<'_>> = vec![answers(200, Ok(1)), Box::pin(unexpected)];
        assert_eq!(first_connected(attempts.into_iter()).await.unwrap(), 1);

        let attempts = vec![answers(600, Ok(1)), answers(0, Err(io::ErrorKind::ConnectionRefused))];
        assert_eq!(first_connected(attempts.into_iter()).await.unwrap(), 1);
    }

    // oracle: at most `MAX_ATTEMPTS` connections are open at once, every address is tried, and the last error is kept.
    #[tokio::test(start_paused = true)]
    async fn a_long_address_list_is_tried_a_few_at_a_time() {
        let (open, most) = (Cell::new(0), Cell::new(0));
        let attempts: Vec<Attempt<'_>> = (0..12)
            .map(|index| -> Attempt<'_> {
                let (open, most) = (&open, &most);
                Box::pin(async move {
                    open.set(open.get() + 1);
                    most.set(most.get().max(open.get()));
                    sleep(Duration::from_secs(8)).await;
                    open.set(open.get() - 1);
                    Err(io::Error::other(format!("address {index}")))
                })
            })
            .collect();
        let error = first_connected(attempts.into_iter()).await.unwrap_err();
        assert_eq!(error.to_string(), "address 11");
        assert_eq!(most.get(), MAX_ATTEMPTS);
    }

    // oracle: RFC 8305 §4, with the resolver's first choice deciding which family leads.
    #[test]
    fn families_take_turns_in_the_order_of_the_resolver() {
        let order = |addresses: &[&str]| {
            alternate_families(addresses.iter().map(|address| address.parse().unwrap()))
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(&["[::1]:1", "[::2]:1", "[::3]:1", "10.0.0.1:1"]),
            ["[::1]:1", "10.0.0.1:1", "[::2]:1", "[::3]:1"]
        );
        assert_eq!(
            order(&["10.0.0.1:1", "[::1]:1", "[::2]:1"]),
            ["10.0.0.1:1", "[::1]:1", "[::2]:1"]
        );
        assert_eq!(order(&["10.0.0.2:1", "10.0.0.1:1"]), ["10.0.0.2:1", "10.0.0.1:1"]);
    }

    // oracle: a socket that lost the race is closed, so its peer reads the end of the stream.
    #[tokio::test]
    async fn a_connection_that_lost_the_race_is_closed() {
        use tokio::io::AsyncReadExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let loser = async move {
            let _stream = TcpStream::connect(address).await?;
            pending().await
        };
        let attempts: Vec<Attempt<'_>> = vec![Box::pin(loser), answers(0, Ok(2))];
        assert_eq!(first_connected(attempts.into_iter()).await.unwrap(), 2);
        let (mut peer, _) = listener.accept().await.unwrap();
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }

    // oracle: mutant that shortens the limits of a session that cannot be resumed, or of a link that still delivers data
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn only_a_silent_connection_of_a_resumable_session_is_given_up_early() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stream = connect_tcp(&address, None).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        tokio::time::pause();
        let limit = || SockRef::from(&stream).tcp_user_timeout().unwrap().unwrap();
        let patient = limit();
        let mut link = DeadLink::watch(&stream, false).unwrap();

        tokio::time::advance(SILENCE).await;
        link.update(false);
        assert_eq!(limit(), patient, "without a cookie");
        link.update(true);
        assert!(limit() < patient, "in silence");
        link.heard();
        link.update(true);
        assert_eq!(limit(), patient, "while data arrives");

        // While a send waits, nothing reads what arrives.
        tokio::time::advance(SILENCE).await;
        link.update_without_reading();
        assert!(limit() < patient, "in silence while sending");
        tokio::io::AsyncWriteExt::write_all(&mut server, b"more").await.unwrap();
        stream.readable().await.unwrap();
        link.update_without_reading();
        assert_eq!(limit(), patient, "while data arrives unread");
        tokio::time::advance(SILENCE).await;
        link.update_without_reading();
        assert!(limit() < patient, "in silence after unread data");

        let mut link = DeadLink::watch(&stream, true).unwrap();
        assert!(limit() < patient, "while resuming");
        link.update(true);
        assert_eq!(limit(), patient, "once resumed");
    }
}
