use core::task::Poll;

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use tokio::sync::{mpsc, watch};

#[test]
fn input_sender_reservation_prevents_state_changes_without_queue_capacity() {
    let (sender, mut receiver) = RdpInputSender::channel(1);
    let permit = sender.try_reserve().expect("the empty queue has capacity");
    assert!(sender.try_reserve().is_err());

    permit.send(RdpInputEvent::Resize {
        width: 1024,
        height: 768,
        scale_factor: 100,
        physical_size: None,
    });

    assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
}

// oracle: mutant gating both reads while a sender holds the last permit.
#[tokio::test(start_paused = true)]
async fn an_input_reservation_cannot_block_idle_transports() {
    use core::pin::Pin;
    use core::task::{Context, Waker};

    use ironrdp_rdpeudp_tokio::UdpTransport;
    use tokio::io::{AsyncWrite as _, AsyncWriteExt as _};

    let (sender, input) = RdpInputSender::channel(1);
    let _permit = sender.try_reserve().unwrap();
    let (tcp, mut peer) = tokio::io::duplex(5);
    let (datagram, rx) = mpsc::channel(1);
    let (tx, _out) = mpsc::channel(1);
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let mut session = Box::pin(ironrdp_client::rdp::__test_active_session(
        connection(),
        tcp,
        UdpTransport::from_channels(rx, tx),
        sender.clone(),
        input,
        channel,
        close,
    ));
    peer.write_all(&POINTER).await.unwrap();
    datagram.try_send(Vec::new().into()).unwrap();

    let mut cx = Context::from_waker(Waker::noop());
    assert!(session.as_mut().poll(&mut cx).is_pending());
    assert_eq!(datagram.capacity(), 1, "the session must take the UDP packet");
    assert!(matches!(
        Pin::new(&mut peer).poll_write(&mut cx, &POINTER),
        Poll::Ready(Ok(5))
    ));
}

// oracle: spec MS-RDPBCGR section 2.2.2.3 (the server says that it ends the session, and only then hangs up)
#[tokio::test(start_paused = true)]
async fn a_failed_write_still_reports_that_the_server_ended_the_session() {
    use ironrdp_pdu::input::fast_path::KeyboardFlags;
    use ironrdp_rdpeudp_tokio::UdpTransport;
    use tokio::io::AsyncWriteExt as _;

    let (tcp, mut peer) = tokio::io::duplex(64);
    let (_datagram, rx) = mpsc::channel(1);
    let (tx, _out) = mpsc::channel(1);
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let (sender, input) = RdpInputSender::channel(1);

    // MCS Disconnect Provider Ultimatum with the reason rn-user-requested, which the server has sent when it hangs up.
    peer.write_all(&[0x03, 0x00, 0x00, 0x09, 0x02, 0xf0, 0x80, 0x21, 0x80])
        .await
        .unwrap();
    drop(peer);
    // Queued input goes first, and fails.
    let key = FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 30);
    sender
        .try_send(RdpInputEvent::FastPath([key].into_iter().collect()))
        .unwrap();

    let ended_by_user = ironrdp_client::rdp::__test_active_session(
        connection(),
        tcp,
        UdpTransport::from_channels(rx, tx),
        sender,
        input,
        channel,
        close,
    )
    .await
    .unwrap();
    assert!(ended_by_user);
}

// TS_FP_UPDATE_PTR_DEFAULT
const POINTER: [u8; 5] = [0, 5, 6, 0, 0];

#[derive(Clone, Copy)]
enum Reader {
    Tcp,
    Udp,
}

// oracle: mutants carrying a partial count across idle, opening either reader
// early, or resetting the priority counter on every session-loop iteration.
#[tokio::test(start_paused = true)]
async fn a_fresh_input_burst_defers_each_reader_for_eight_turns() {
    for reader in [Reader::Tcp, Reader::Udp] {
        // A ready read competes with the ninth input. Either can win.
        // Repeat with just one ready reader so neither hides the other.
        let mut progressed = false;
        for _ in 0..32 {
            tokio::task::yield_now().await;
            progressed |= read_during_burst(reader).await;
        }
        assert!(progressed, "a ready transport never ran with input still queued");
    }
}

async fn read_during_burst(reader: Reader) -> bool {
    use core::pin::Pin;
    use core::task::{Context, Waker};

    use ironrdp_pdu::input::fast_path::{FastPathInput, KeyboardFlags};
    use ironrdp_rdpeudp_tokio::UdpTransport;
    use tokio::io::{AsyncReadExt as _, AsyncWrite as _, AsyncWriteExt as _};

    let keys = [
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e),
    ];
    let expected = ironrdp_core::encode_vec(&FastPathInput::new(keys.to_vec()).unwrap()).unwrap();
    assert_eq!(expected.len(), 6);
    // Exactly five key pairs in one direction, six pointer updates in the other.
    let (tcp, mut peer) = tokio::io::duplex(30);
    let (datagram, rx) = mpsc::channel(1);
    let (tx, _out) = mpsc::channel(1);
    let (_channels, channel) = mpsc::unbounded_channel();
    let (_stop, close) = watch::channel(false);
    let (sender, input) = RdpInputSender::channel(9);
    let send = || sender.try_send(RdpInputEvent::FastPath(keys.into())).unwrap();
    let mut session = Box::pin(ironrdp_client::rdp::__test_active_session(
        connection(),
        tcp,
        UdpTransport::from_channels(rx, tx),
        sender.clone(),
        input,
        channel,
        close,
    ));
    let mut cx = Context::from_waker(Waker::noop());
    // Fill the stream, then go idle for a turn. The next write blocks,
    // letting us queue the entire second burst before the next select.
    for _ in 0..5 {
        send();
    }
    assert!(session.as_mut().poll(&mut cx).is_pending());
    send();
    assert!(session.as_mut().poll(&mut cx).is_pending());
    for _ in 0..9 {
        send();
    }
    match reader {
        Reader::Tcp => peer.write_all(&POINTER.repeat(6)).await.unwrap(),
        Reader::Udp => datagram.try_send(Vec::new().into()).unwrap(),
    }

    // Free one key pair at a time. The peer cannot accept another update
    // until the corresponding read actually runs.
    for turn in 1..=9 {
        let mut pair = [0; 6];
        peer.read_exact(&mut pair).await.unwrap();
        assert_eq!(pair.as_slice(), expected);
        assert!(session.as_mut().poll(&mut cx).is_pending());
        let progressed = match reader {
            Reader::Tcp => matches!(Pin::new(&mut peer).poll_write(&mut cx, &POINTER), Poll::Ready(Ok(5))),
            Reader::Udp => datagram.capacity() == 1,
        };
        if progressed {
            assert_eq!(turn, 9, "a transport read interrupted the initial burst");
            return true;
        }
    }
    false
}

fn mouse_move() -> FastPathInputEvent {
    use ironrdp_pdu::input::MousePdu;
    use ironrdp_pdu::input::mouse::PointerFlags;

    FastPathInputEvent::MouseEvent(MousePdu {
        flags: PointerFlags::MOVE,
        number_of_wheel_rotation_units: 0,
        x_position: 15,
        y_position: 32,
    })
}

fn connection() -> ironrdp_connector::ConnectionResult {
    use ironrdp_client::config::{ConfigBuilder, Destination};
    use ironrdp_connector::connection_activation::ConnectionActivationFactory;
    use ironrdp_pdu::rdp::capability_sets::{InputFlags, MajorPlatformType};

    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("input.invalid", 3389))
        .with_username("user")
        .with_password(String::new())
        .with_client_build(1)
        .with_client_dir(r"C:\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .build()
        .unwrap();
    let connector = ironrdp_client::__test_build_connector(&config, None).unwrap();
    ironrdp_connector::ConnectionResult {
        selected_protocol: ironrdp_pdu::nego::SecurityProtocol::SSL,
        kerberos_authenticated: false,
        io_channel_id: 1003,
        user_channel_id: 1002,
        message_channel_id: None,
        share_id: 0x103ea,
        static_channels: connector.static_channels,
        desktop_size: ironrdp_connector::DesktopSize { width: 128, height: 96 },
        input_flags: InputFlags::FASTPATH_INPUT,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        refresh_rect_support: false,
        suppress_output_support: false,
        window_support_level: None,
        rail_support_level: None,
        drawing_orders_color_depth: None,
        monitor_layout: None,
        network_characteristics: None,
        activation_factory: ConnectionActivationFactory::new(connector.config, 1003, 1002),
        compression_type: None,
        server_rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
    }
}

#[derive(Clone, Copy)]
enum SignalAt {
    Queued,
    Drained,
}

// oracle: gating the close or clipboard branch along with the transport readers
// would let the keyboard write block every attempt, even with a ready signal.
#[tokio::test(start_paused = true)]
async fn close_and_channel_loss_can_interrupt_queued_input() {
    // Tokio may choose either ready branch on each turn. Check that each
    // signal can win while input is queued, without prescribing a winner.
    let mut closed = false;
    let mut lost = false;
    for _ in 0..32 {
        tokio::task::yield_now().await;
        if !closed {
            let (_channels, channel) = mpsc::unbounded_channel();
            let (stop, close) = watch::channel(false);
            if let Poll::Ready(result) =
                with_queued_input(channel, close, SignalAt::Queued, || stop.send(true).unwrap()).await
            {
                assert!(matches!(result, Ok(true)));
                closed = true;
            }
        }
        if !lost {
            let (channels, channel) = mpsc::unbounded_channel();
            let (_stop, close) = watch::channel(false);
            if let Poll::Ready(result) = with_queued_input(channel, close, SignalAt::Queued, || drop(channels)).await {
                assert!(result.is_err(), "channel loss was reported as a user close");
                lost = true;
            }
        }
        if closed && lost {
            break;
        }
    }
    assert!(closed, "queued input blocked every close signal");
    assert!(lost, "queued input blocked every clipboard signal");
}

// oracle: mutant suppressing user shutdown after an input burst.
#[tokio::test(start_paused = true)]
async fn user_close_after_queued_input_ends_the_session_cleanly() {
    for _ in 0..16 {
        let (_channels, channel) = mpsc::unbounded_channel();
        let (stop, close) = watch::channel(false);
        let result = with_queued_input(channel, close, SignalAt::Drained, || stop.send(true).unwrap()).await;
        assert!(matches!(result, Poll::Ready(Ok(true))));
    }
}

// oracle: mutant treating loss of the clipboard channel as a user close.
#[tokio::test(start_paused = true)]
async fn clipboard_channel_loss_after_queued_input_reports_an_error() {
    for _ in 0..16 {
        let (channels, channel) = mpsc::unbounded_channel();
        let (_stop, close) = watch::channel(false);
        let result = with_queued_input(channel, close, SignalAt::Drained, || drop(channels)).await;
        assert!(matches!(
            result,
            Poll::Ready(Err(err)) if err.to_string().contains("clipboard event channel closed")
        ));
    }
}

// oracle: mutant omitting either read guard lets that transport take bytes before the input write.
// Each test repeats the race because Tokio varies the polling order of ready branches.
async fn with_queued_input(
    channel: mpsc::UnboundedReceiver<RdpInputEvent>,
    close: watch::Receiver<bool>,
    when: SignalAt,
    finish: impl FnOnce(),
) -> Poll<ironrdp_session::SessionResult<bool>> {
    use core::pin::Pin;
    use core::task::{Context, Waker};

    use ironrdp_pdu::input::fast_path::{FastPathInput, KeyboardFlags};
    use ironrdp_rdpeudp_tokio::UdpTransport;
    use tokio::io::{AsyncReadExt as _, AsyncWrite as _, AsyncWriteExt as _};

    let motion = mouse_move();
    let keys = vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1e),
    ];
    let encode = |events| ironrdp_core::encode_vec(&FastPathInput::new(events).unwrap()).unwrap();
    let expected = [encode(vec![motion]), encode(keys.clone())].concat();
    // A five-byte stream buffer blocks each write before the loop can read again.
    // The timed move takes nine bytes and the key pair takes six.
    assert_eq!(expected.len(), 3 * POINTER.len());
    let (tcp, mut peer) = tokio::io::duplex(POINTER.len());
    let (datagram, rx) = mpsc::channel(1);
    let (tx, _out) = mpsc::channel(1);
    let udp = UdpTransport::from_channels(rx, tx);
    let (sender, input) = RdpInputSender::channel(1);
    let mut session = Box::pin(ironrdp_client::rdp::__test_active_session(
        connection(),
        tcp,
        udp,
        sender.clone(),
        input,
        channel,
        close,
    ));
    let mut cx = Context::from_waker(Waker::noop());
    // An idle select already checked its guards.
    // Start a timed mouse write first.
    assert!(session.as_mut().poll(&mut cx).is_pending());
    sender
        .try_send(RdpInputEvent::FastPath([motion].into_iter().collect()))
        .unwrap();
    assert!(session.as_mut().poll(&mut cx).is_pending());
    let mut received = [0; 15];
    assert!(
        core::pin::pin!(peer.read_exact(&mut received[..1]))
            .poll(&mut cx)
            .is_pending()
    );
    tokio::time::advance(core::time::Duration::from_millis(10)).await;
    assert!(session.as_mut().poll(&mut cx).is_pending());

    // Both transports and the keyboard are ready before the next select begins.
    let read = |peer: &mut tokio::io::DuplexStream, buffer: &mut [u8]| {
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            core::pin::pin!(peer.read_exact(buffer)).poll(&mut cx),
            Poll::Ready(Ok(_))
        ));
    };
    read(&mut peer, &mut received[..5]);
    peer.write_all(&POINTER).await.unwrap();
    datagram.try_send(vec![1].into()).unwrap();
    sender.try_send(RdpInputEvent::FastPath(keys.into())).unwrap();
    if matches!(when, SignalAt::Queued) {
        // If input wins, its write cannot finish until the peer reads again.
        finish();
        return session.as_mut().poll(&mut cx);
    }
    assert!(session.as_mut().poll(&mut cx).is_pending());
    assert_eq!(datagram.capacity(), 0, "UDP ran ahead of input");
    assert!(
        Pin::new(&mut peer).poll_write(&mut cx, &POINTER).is_pending(),
        "TCP ran ahead of input"
    );

    // Let the next input write complete.
    // Both reads must be eligible again.
    read(&mut peer, &mut received[5..10]);
    assert!(session.as_mut().poll(&mut cx).is_pending());
    read(&mut peer, &mut received[10..]);
    assert_eq!(received.as_slice(), expected);
    assert_eq!(datagram.capacity(), 1, "UDP must resume");
    assert!(matches!(
        Pin::new(&mut peer).poll_write(&mut cx, &POINTER),
        Poll::Ready(Ok(5))
    ));
    finish();
    session.as_mut().poll(&mut cx)
}
