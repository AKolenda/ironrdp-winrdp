#![allow(unused_crate_dependencies)]

use ironrdp_mstsgu::test_support::connect_gateway_tcp;
use tokio::net::TcpListener;

#[tokio::test]
async fn gateway_tcp_sockets_disable_nagle() {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind gateway listener");
    let address = listener.local_addr().expect("gateway listener address");

    let address_stream = connect_gateway_tcp(&address.to_string())
        .await
        .expect("connect by address");
    let hostname_stream = connect_gateway_tcp(&format!("localhost:{}", address.port()))
        .await
        .expect("connect by hostname");

    // oracle: mutant leaving Nagle's algorithm enabled on gateway TCP sockets.
    assert!(address_stream.nodelay().expect("read TCP_NODELAY"));
    assert!(hostname_stream.nodelay().expect("read TCP_NODELAY"));
}

// oracle: `io::ErrorKind` documents `HostUnreachable` as a host that cannot be reached, which callers may retry;
// a failed lookup has no kind of its own.
#[tokio::test]
async fn a_failed_lookup_is_an_unreachable_gateway() {
    // A label is limited to 63 octets (RFC 1035 section 2.3.4), so this fails without asking a server.
    let error = connect_gateway_tcp(&format!("{}:443", "x".repeat(64)))
        .await
        .expect_err("the name cannot exist");
    let source = core::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .expect("an I/O error");
    assert_eq!(source.kind(), std::io::ErrorKind::HostUnreachable);
}
