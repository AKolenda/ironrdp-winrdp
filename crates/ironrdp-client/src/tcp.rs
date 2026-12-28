//! Direct TCP transport for keyboard, pointer, display and control traffic.
use core::net::SocketAddr;
use core::time::Duration;
use std::io;

use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tracing::warn;

// Even when graphics are flowing over UDP the main connection can be
// completely idle. Probe at the transport layer without generating input.
fn interactive_tcp(stream: TcpStream) -> TcpStream {
    if let Err(error) = stream.set_nodelay(true) {
        warn!(%error, "Could not enable TCP_NODELAY for interactive input");
    }
    let socket = SockRef::from(&stream);
    let probes = TcpKeepalive::new().with_time(Duration::from_secs(30));
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ))]
    let probes = probes.with_interval(Duration::from_secs(10)).with_retries(3);
    if let Err(error) = socket.set_tcp_keepalive(&probes) {
        warn!(%error, "Could not configure TCP keepalive");
    }
    // Keepalive probes alone do not help when keyboard data is already
    // unacknowledged. Give a temporary outage time to recover, then let the
    // session's existing transport-failure policy take over.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(error) = socket.set_tcp_user_timeout(Some(Duration::from_secs(60))) {
        warn!(%error, "Could not set TCP_USER_TIMEOUT");
    }
    // Bulk data waits in this process, where a key press can overtake it, instead of in the kernel's send buffer,
    // where nothing can. This does not limit the data in flight.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err(error) = socket.set_tcp_notsent_lowat(32 * 1024) {
        warn!(%error, "Could not set TCP_NOTSENT_LOWAT");
    }
    stream
}

pub(crate) async fn connect_tcp(dest: &str, attempt_timeout: Option<Duration>) -> io::Result<TcpStream> {
    let mut addresses = tokio::net::lookup_host(dest).await?;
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
