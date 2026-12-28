//! Direct TCP transport for keyboard, pointer, display and control traffic.
use core::net::SocketAddr;
use core::time::Duration;
use std::io;

use socket2::{SockRef, Socket, TcpKeepalive};
use tokio::net::TcpStream;
use tracing::warn;

// Even when graphics are flowing over UDP the main connection can be
// completely idle. Probe at the transport layer without generating input.
fn interactive_tcp(stream: TcpStream) -> TcpStream {
    if let Err(error) = stream.set_nodelay(true) {
        warn!(%error, "Could not enable TCP_NODELAY for interactive input");
    }
    PATIENT.apply(&SockRef::from(&stream));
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
        Some(Self { socket, limits })
    }

    /// Applies the limits for a connection that has delivered nothing for `silence`.
    pub(crate) fn update(&mut self, resumable: bool, silence: Duration) {
        let limits = if resumable && SILENCE <= silence {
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

pub(crate) async fn connect_tcp(dest: &str, attempt_timeout: Option<Duration>) -> io::Result<TcpStream> {
    // The operating system reports a resolver that cannot be reached without a portable error kind.
    let mut addresses = tokio::net::lookup_host(dest)
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::HostUnreachable, error))?;
    let first = addresses
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{dest} resolved to no address")))?;
    let (preferred, alternate): (Vec<_>, Vec<_>) = core::iter::once(first)
        .chain(addresses)
        .partition(|address| address.is_ipv4() == first.is_ipv4());

    let primary = connect_family(preferred, attempt_timeout);
    let stream = if alternate.is_empty() {
        primary.await?
    } else {
        first_connected(primary, connect_family(alternate, attempt_timeout)).await?
    };
    Ok(interactive_tcp(stream))
}

// Preserve address order within each family. Give the resolver's first
// choice a head start (RFC 8305 §5), then allow one pending connect per
// family. Only the winning stream carries RDP traffic.
async fn first_connected<T>(
    primary: impl Future<Output = io::Result<T>>,
    alternate: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::pin!(primary);
    tokio::select! {
        biased;
        result = &mut primary => return match result {
            Ok(stream) => Ok(stream),
            Err(_) => alternate.await,
        },
        () = tokio::time::sleep(Duration::from_millis(250)) => {}
    }
    tokio::pin!(alternate);
    tokio::select! {
        biased;
        result = &mut primary => match result {
            Ok(stream) => Ok(stream),
            Err(_) => alternate.await,
        },
        result = &mut alternate => match result {
            Ok(stream) => Ok(stream),
            Err(_) => primary.await,
        },
    }
}

async fn connect_family(addresses: Vec<SocketAddr>, timeout: Option<Duration>) -> io::Result<TcpStream> {
    let mut last_error = io::ErrorKind::NotFound.into();
    for address in addresses {
        let connect = TcpStream::connect(address);
        let result = if let Some(timeout) = timeout {
            tokio::time::timeout(timeout, connect).await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{address} did not accept the connection within {timeout:?}"),
                ))
            })
        } else {
            connect.await
        };
        match result {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use core::future::{pending, ready};

    use tokio::time::{Instant, sleep};

    use super::*;

    // oracle: RFC 8305 §5. An unreachable first family must not use up
    // the entire address timeout. An immediate failure needs no delay.
    #[tokio::test(start_paused = true)]
    async fn another_family_can_win_without_waiting_out_the_connect_timeout() {
        let start = Instant::now();
        assert_eq!(first_connected(pending(), ready(Ok(1))).await.unwrap(), 1);
        assert_eq!(start.elapsed(), Duration::from_millis(250));
        let start = Instant::now();
        let refused = ready(Err(io::ErrorKind::ConnectionRefused.into()));
        assert_eq!(first_connected(refused, ready(Ok(2))).await.unwrap(), 2);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    // oracle: mutant that shortens the limits of a session that cannot be resumed, or of a link that still delivers data
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn only_a_silent_connection_of_a_resumable_session_is_given_up_early() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stream = connect_tcp(&address, None).await.unwrap();
        let limit = || SockRef::from(&stream).tcp_user_timeout().unwrap().unwrap();
        let patient = limit();
        let mut link = DeadLink::watch(&stream, false).unwrap();

        link.update(false, Duration::from_secs(30));
        assert_eq!(limit(), patient, "without a cookie");
        link.update(true, Duration::from_secs(1));
        assert_eq!(limit(), patient, "while data arrives");
        link.update(true, Duration::from_secs(15));
        assert!(limit() < patient, "in silence");
        link.update(true, Duration::ZERO);
        assert_eq!(limit(), patient, "once data arrives again");

        let mut link = DeadLink::watch(&stream, true).unwrap();
        assert!(limit() < patient, "while resuming");
        link.update(true, Duration::ZERO);
        assert_eq!(limit(), patient, "once resumed");
    }

    // oracle: RFC 8305 §5. Keep a connection in progress until another succeeds.
    #[tokio::test(start_paused = true)]
    async fn a_failed_fallback_does_not_abort_the_preferred_address() {
        let preferred = async {
            sleep(Duration::from_millis(500)).await;
            Ok(1)
        };
        let refused = ready(Err(io::ErrorKind::ConnectionRefused.into()));
        assert_eq!(first_connected(preferred, refused).await.unwrap(), 1);
        let unexpected = async { panic!("a responsive primary should be the only connection") };
        assert_eq!(first_connected(ready(Ok(2)), unexpected).await.unwrap(), 2);
    }
}
