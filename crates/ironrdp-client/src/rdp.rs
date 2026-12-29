use core::net::SocketAddr;
use core::num::{NonZeroU16, NonZeroUsize};
#[cfg(feature = "gateway")]
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "location")]
use core::sync::atomic::{AtomicU8, Ordering as LocationOrdering};
#[cfg(feature = "gateway")]
use core::task::{Context, Poll};
use core::time::Duration;
use std::io;
use std::sync::Arc;
#[cfg(feature = "location")]
use std::sync::mpsc as std_mpsc;
use std::time::Instant;

use ironrdp_cfg::PropertySetExt as _;

#[cfg(feature = "clipboard")]
use ironrdp_cliprdr::backend::ClipboardMessage;
#[cfg(feature = "clipboard")]
pub use ironrdp_cliprdr::backend::CliprdrBackendFactory;
use ironrdp_connector::connection_activation::ConnectionActivationState;
use ironrdp_connector::{AudioPlaybackMode, ConnectionOutcome, ConnectionResult, ConnectorResult};
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlMonitorLayout, MonitorLayoutEntry};
#[cfg(all(windows, feature = "dvc-com-plugin"))]
use ironrdp_dvc::DvcChannelListener as _;
use ironrdp_dvc::DvcMessageBatch;
use ironrdp_dvc::pdu::SoftSyncTunnelType;
use ironrdp_echo::client::EchoClient;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::gcc::{ChannelName, ClientMonitorData, MONITOR_COUNT_MAX, Monitor, MonitorFlags};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_rel::{MouseRelPdu, PointerRelFlags};
use ironrdp_pdu::rdp::autodetect::AutoDetectRequest;
use ironrdp_pdu::rdp::capability_sets::InputFlags;
use ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu;
use ironrdp_pdu::rdp::server_notifications::{KeyboardIndicators, PlaySoundPdu, SetKeyboardImeStatusPdu, StatusCode};
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_pdu::rdp::session_info::{LogonErrorsInfo, ServerAutoReconnect};
#[cfg(feature = "rdpdr")]
pub use ironrdp_rdpdr::backend::{
    RdpdrBackendFactory, RdpdrBackendFactoryResult, RdpdrBackendProduct, RdpdrDrive, RdpdrPort, RdpdrPortKind,
    RdpdrPrinter,
};
#[cfg(feature = "core-input")]
use ironrdp_rdpeci::client::CoreInputClient;
use ironrdp_rdpei::pdu::{CsReadyFlags, RdpInputProtocolVersion, TouchEventPdu};
use ironrdp_rdpei::{RdpeiClient, RdpeiInputState};
#[cfg(feature = "location")]
use ironrdp_rdpel::client::LocationClient;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason, SessionError, SessionErrorExt as _,
    SessionResult,
};
use ironrdp_svc::SvcMessage;
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite, single_sequence_step_read, split_tokio_framed};
#[cfg(feature = "w365")]
use ironrdp_w365::battery::{BatteryStatusClient, BatteryStatusHandler};
#[cfg(feature = "w365")]
use ironrdp_w365::power_request::{PowerRequestClient, PowerRequestHandler};
#[cfg(feature = "w365")]
use ironrdp_w365::screen_capture::{ScreenCaptureClient, ScreenCaptureHandler};
#[cfg(feature = "w365")]
use ironrdp_w365::vdcswitch::client::{VdcSwitchClient, VdcSwitchHandler};
use smallvec::SmallVec;
#[cfg(feature = "gateway")]
use tokio::io::ReadBuf;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
#[cfg(any(feature = "clipboard", all(windows, feature = "dvc-com-plugin")))]
use tracing::error;
use tracing::{debug, info, trace, warn};

#[cfg(feature = "clipboard")]
use crate::config::ClipboardType;
#[cfg(all(windows, feature = "webauthn"))]
use ironrdp_dvc_com_plugin::load_dvc_plugin_listeners;
#[cfg(feature = "dvc-pipe-proxy")]
use ironrdp_dvc_pipe_proxy::DvcNamedPipeProxy;
#[cfg(all(windows, feature = "webauthn"))]
use ironrdp_rdpewa::{RdpewaClient, RdpewaClientListener};
#[cfg(all(windows, feature = "webauthn"))]
use ironrdp_rdpewa_native::{WindowsRdpewaBackend, WindowsRdpewaSessionState};

use crate::config::{Config, RDCleanPathConfig, Transport};
use crate::framebuffer::SharedFramebuffer;
use crate::graphics_thread::{GraphicsThread, GraphicsUpdates};
use crate::rail::{RailClient, RailControlEvent, RailEvent, RailInputEvent, RailSvcMessages};
use crate::session_writer::SessionWriter;
use crate::tcp::{DeadLink, connect_tcp};
use ironrdp_rail::pdu::{ExecutePdu, ExecuteResultPdu};

// ── Public event types ────────────────────────────────────────────────────────

/// Explains why a dynamic display update must reconnect instead of completing in-session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayResizeFallbackReason {
    /// Display Control is not configured or its dynamic channel became unavailable.
    DisplayControlUnavailable,
    /// The server did not send the required Display Control capabilities PDU in time.
    CapabilitiesTimedOut,
    /// The server did not apply the requested desktop size through reactivation or graphics reset in time.
    ReactivationTimedOut,
}

/// Explains why a locally accepted RemoteApp launch could not be processed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RailExecuteFailureReason {
    /// The active session has no RAIL static-channel processor.
    RailUnavailable,
    /// The RAIL client rejected the Execute request before it could be sent.
    QueueRejected,
    /// The active stage could not encode the queued RAIL messages.
    MessageProcessingFailed,
}

/// `maxTouchContacts` advertised in the RDPEI `CS_READY` PDU ([MS-RDPEI] 2.2.3.2 "RDPINPUT_CS_READY_PDU").
///
/// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
pub const RDPEI_MAX_TOUCH_CONTACTS: u16 = 10;

/// The selection or caret of the focused remote edit control, or the control itself until the
/// server reports its selection, in the server's screen coordinates, which place RemoteApp windows
/// in window orders.
///
/// [MS-RDPETXT] gives the bounds as unsigned integers; they are read as signed here because a
/// monitor left of or above the primary one has negative screen coordinates.
///
/// [MS-RDPETXT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/
#[cfg(feature = "text-input")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextInputArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(feature = "text-input")]
impl TextInputArea {
    /// The area of an MS-RDPETXT `TextInputRect`, measured as a Windows `RECT`: the width is the
    /// right edge minus the left one.
    ///
    /// An inverted rectangle has no width or height.
    pub fn from_bounds(left: u32, top: u32, right: u32, bottom: u32) -> Self {
        let (left, top) = (left.cast_signed(), top.cast_signed());
        let (right, bottom) = (right.cast_signed(), bottom.cast_signed());
        let extent = |from: i32, to: i32| to.checked_sub(from).and_then(|extent| u32::try_from(extent).ok());
        Self {
            x: left,
            y: top,
            width: extent(left, right).unwrap_or(0),
            height: extent(top, bottom).unwrap_or(0),
        }
    }
}

#[derive(Debug)]
pub enum RdpOutputEvent {
    /// Authentication used by this connection, sent before `Connected` or `AutoReconnected`.
    ///
    /// `certificate` indicates negotiated TLS-based security, not client-certificate authentication.
    /// `kerberos` indicates a successfully completed Kerberos CredSSP exchange.
    Authentication {
        certificate: bool,
        kerberos: bool,
    },
    /// Connection negotiation and activation have completed.
    Connected,
    /// The Input Capability Set flags the server advertised for the current activation.
    ///
    /// Sent after every connection and every Deactivation-Reactivation Sequence, so input that
    /// depends on a server capability (such as relative mouse events) can follow the server.
    ServerInputFlags(InputFlags),
    /// The desktop size the server set for the current activation.
    ///
    /// Sent after every connection and every Deactivation-Reactivation Sequence, so a front-end
    /// that composes its own desktop, as it does from RemoteApp window surfaces, knows the extent
    /// even when no [`RdpOutputEvent::Image`] arrives.
    DesktopSize(ironrdp_connector::DesktopSize),
    /// The server-reported remote monitor layout.
    ///
    /// The server may send this during activation or after activation.
    MonitorLayout(Vec<Monitor>),
    /// A requested [`RdpInputEvent::MonitorLayout`] was dropped because it does not fit the
    /// server's Display Control capabilities. The session keeps its current layout.
    MonitorLayoutRejected,
    /// Server Save Session Info notification.
    ///
    /// The PDU can contain sensitive session data, so this event does not expose its contents.
    LoginComplete,
    /// The ID of the remote session, reported by the server with a completed logon.
    ///
    /// It is sent before the [`RdpOutputEvent::LoginComplete`] of the same notification.
    RemoteSessionId(u32),
    Image {
        buffer: Vec<u32>,
        width: NonZeroU16,
        height: NonZeroU16,
    },
    /// The shared framebuffer has areas to repaint; replaces `Image` when the host supplied
    /// one with [`RdpClient::with_shared_framebuffer`].
    ///
    /// Sent when the framebuffer goes from nothing to repaint to something, so one event can
    /// stand for many graphics updates: take the area with
    /// [`Framebuffer::take_dirty`](crate::framebuffer::Framebuffer::take_dirty).
    FramebufferUpdated,
    /// A tightly packed changed region, delivered instead of a full [`RdpOutputEvent::Image`]
    /// snapshot when the embedder opted into [`DesktopUpdate`] delivery.
    ///
    /// Routed through this same output channel (rather than a side-channel callback) so it is
    /// strictly ordered with respect to [`RdpOutputEvent::Connected`] and every other event.
    DesktopUpdate(DesktopUpdate),
    ConnectionFailure(ironrdp_connector::ConnectorError),
    PointerDefault,
    PointerHidden,
    PointerPosition {
        x: u16,
        y: u16,
    },
    PointerBitmap(Arc<DecodedPointer>),
    /// RAIL Windowing Alternate Secondary Drawing Orders.
    ///
    /// The orders are delivered only after the Window List support level negotiated for the
    /// current activation is validated.
    WindowingOrders(Vec<ironrdp_pdu::window::WindowingOrder>),
    /// RemoteApp window pixels from graphics pipeline surfaces mapped to RAIL windows.
    ///
    /// The regions are in window coordinates and are not part of [`RdpOutputEvent::Image`].
    WindowSurfaceUpdates(Vec<ironrdp_egfx::compositor::WindowUpdate>),
    /// The server completed the RAIL static-channel handshake.
    RailHandshake {
        handshake_ex_flags: Option<u32>,
        initialization_message_count: usize,
        queued_execute_count: usize,
    },
    /// Queued RAIL input was released after server desktop synchronization.
    RailDesktopSynchronized {
        released_execute_count: usize,
    },
    /// Queued RAIL input was released after the post-handshake fallback delay.
    RailPostHandshakeQueueReleased {
        released_execute_count: usize,
    },
    /// The server completed a RemoteApp launch request.
    RailExecuteResult(ExecuteResultPdu),
    /// A locally accepted RemoteApp launch could not be processed.
    ///
    /// The event carries only the launch correlation fields, never its working directory or
    /// arguments.
    RailExecuteFailed {
        executable: String,
        flags: u16,
        reason: RailExecuteFailureReason,
    },
    /// The server supplied an application identity for a remote window.
    RailApplicationId {
        window_id: u32,
        application_id: String,
        process_id: Option<u32>,
        process_image_name: Option<String>,
    },
    /// A portable server-originated RAIL control for the embedding host.
    RailControl(RailControlEvent),
    /// A full-desktop redraw was requested after the initial logon notification.
    PostLogonDisplayRedraw,
    /// A malformed bitmap update was discarded and a capability-gated full redraw was sent.
    MalformedBitmapDisplayRedraw,
    /// Dynamic Display Control could not update the session in place.
    ///
    /// The next connection attempt uses the requested desktop size.
    DisplayResizeFallback(DisplayResizeFallbackReason),
    /// An active session was interrupted and a cookie-based reconnect is about to start.
    ///
    /// `attempt` is one-based and never exceeds `maximum_attempts`.
    AutoReconnecting {
        /// The server did not provide a protocol-level disconnect code for the transport loss.
        disconnect_reason: u32,
        attempt: u32,
        maximum_attempts: u32,
        response: oneshot::Sender<AutoReconnectDecision>,
    },
    /// A cookie-based reconnect has completed successfully.
    AutoReconnected,
    /// The server reported a logon error or warning in a Save Session Info PDU.
    ///
    /// See [MS-RDPBCGR] 2.2.10.1.1.4.1.1 "Logon Errors Information (TS_LOGON_ERRORS_INFO)".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/845eb789-6edf-453a-8b0e-c976823d1f72
    LogonError(LogonErrorsInfo),
    /// The toggle keys that are on in the session ([MS-RDPBCGR] 2.2.8.2.1.1), so a front-end
    /// can keep its local lock keys in step with the remote ones.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/0d335d85-0bb7-4694-a58d-8ddefb447dab
    KeyboardIndicators(KeyboardIndicators),
    /// The state of the session's Input Method Editor ([MS-RDPBCGR] 2.2.8.2.2.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/969d80fd-7ae0-4123-89a5-b5e53204d0df
    KeyboardImeStatus(SetKeyboardImeStatusPdu),
    /// The server asked for a beep ([MS-RDPBCGR] 2.2.9.1.1.5.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/4c1683b2-3a92-4319-8f7e-2318b3546c02
    PlaySound(PlaySoundPdu),
    /// Progress of a broker preparing the session ([MS-RDPBCGR] 2.2.5.2);
    /// [`StatusCode::description`] gives a short text for the known codes.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/21cda270-0923-4302-898a-1b89f4c4904d
    ServerStatus(StatusCode),
    /// The server reported the network characteristics it measured for the active session.
    ///
    /// See [MS-RDPBCGR] 2.2.14.1.5 "Network Characteristics Result (RDP_NETCHAR_RESULT)".
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/228ffc5c-b60c-4d3e-9781-ac613f822fdf
    NetworkCharacteristics {
        /// Lowest detected round-trip time in milliseconds, when the server reported it.
        base_rtt_ms: Option<u32>,
        /// Current bandwidth in kilobits per second, when the server reported it.
        bandwidth_kbps: Option<u32>,
        /// Current average round-trip time in milliseconds.
        average_rtt_ms: u32,
    },
    /// The server redirected the connection ([MS-RDPBCGR] 3.2.5.13.1), and the client is connecting to `target`.
    ///
    /// This is not a disconnection: a [`RdpOutputEvent::Connected`] follows once the target accepts the connection.
    /// It can arrive before or after a first [`RdpOutputEvent::Connected`], because a server may redirect during the
    /// connection sequence or later in the session.
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    ServerRedirected {
        /// Host and port of the redirection target.
        target: String,
    },
    /// The MS-RDPEI input channel started or stopped accepting touch or pen frames, or the server
    /// suspended or resumed input.
    ///
    /// Sent when the state changes and once at the start of every active session.
    /// Front-ends emulate the mouse for input the channel does not accept, and hold RDPEI frames while
    /// input is suspended ([MS-RDPEI] 3.3.5.4 "Processing an RDPINPUT_SUSPEND_INPUT_PDU message").
    ///
    /// [MS-RDPEI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpei/deb1ca39-344a-467a-b9d4-dfe196b46c9d
    RdpeiInputState(RdpeiInputState),
    /// Video of a Teams call running on the endpoint through WebRTC redirection.
    ///
    /// The Teams client in the session places its video elements over its own window; the front end draws each
    /// element's pictures there, or in a window of its own.
    #[cfg(feature = "teams-webrtc")]
    TeamsVideo(crate::teams::TeamsVideoEvent),
    /// The Cloud PC asked the client to switch the user to the local desktop.
    ///
    /// The client sends the Cloud PC no response; performing the switch is up to the embedder.
    #[cfg(feature = "w365")]
    SwitchToLocalRequested,
    /// The Cloud PC asked the client to perform a local action on the physical device, such as opening the Bluetooth settings.
    #[cfg(feature = "w365")]
    LocalActionRequested(ironrdp_w365::vdcswitch::pdu::LocalAction),
    /// The Cloud PC answered an [`RdpInputEvent::SwitchToCloud`] request with an HRESULT.
    #[cfg(feature = "w365")]
    SwitchToCloudCompleted {
        hresult: u32,
    },
    /// The Cloud PC selected an unsupported virtual desktop control version, so switch and local-action requests stop
    /// working until it opens the channel again.
    #[cfg(feature = "w365")]
    VirtualDesktopSwitchUnavailable {
        version: u32,
    },
    /// The battery status channel is ready: answer with an [`RdpInputEvent::BatteryStatus`] carrying the current reading.
    ///
    /// Raised on every new channel, including after a reconnect, because readings sent before it are dropped.
    #[cfg(feature = "w365")]
    BatteryStatusRequested,
    /// The Cloud PC started holding power requests (`true`) or released its last one (`false`).
    ///
    /// While active, the embedder keeps the physical device and its display awake.
    /// Closing the channel reports `false`; the embedder also releases its wake requests when the session ends.
    #[cfg(feature = "w365")]
    PowerRequestsChanged {
        active: bool,
    },
    /// The Cloud PC accepts screenshot uploads.
    #[cfg(feature = "w365")]
    ScreenCaptureReady,
    /// An [`RdpInputEvent::UploadScreenCapture`] was queued with this capture ID, or rejected with `None`.
    #[cfg(feature = "w365")]
    ScreenCaptureUploaded {
        capture_id: Option<u16>,
    },
    /// The Cloud PC reported where it saved an uploaded screenshot, or why it could not.
    #[cfg(feature = "w365")]
    ScreenCaptureSaved(ironrdp_w365::screen_capture::SaveResult),
    /// The session host asked for an interactive Microsoft Entra sign-in over the
    /// `Microsoft::Windows::RDS::WebSignInRedirection` channel or its earlier name
    /// `Microsoft::Windows::RDS::InteractiveEntraAuth`.
    ///
    /// Acquire an RDS AAD token for the request's resource and answer with
    /// [`InteractiveEntraAuthRequest::grant`](crate::interactive_entra::InteractiveEntraAuthRequest::grant).
    /// Dropping the request reports the sign-in as cancelled.
    #[cfg(feature = "entra-auth")]
    InteractiveEntraAuthRequested(crate::interactive_entra::InteractiveEntraAuthRequest),
    /// The session host answered an interactive Entra sign-in with an HRESULT, where 0 is success.
    #[cfg(feature = "entra-auth")]
    InteractiveEntraAuthCompleted {
        hresult: u32,
    },
    /// A Windows MultiPoint session changed a volume level or its drive letter mappings, and the
    /// [`ChannelConfig::multipoint`](crate::config::ChannelConfig::multipoint) settings hold the new values.
    ///
    /// Save the settings so that the next connection restores them.
    #[cfg(feature = "multipoint")]
    MultipointSettingsChanged,
    /// Where the focused remote edit control takes text changed, or no remote edit control has
    /// focus any longer (`None`), as the server reports it over the MS-RDPETXT text input channels.
    ///
    /// A local input method places its composition and candidate windows over this area.
    #[cfg(feature = "text-input")]
    TextInputArea(Option<TextInputArea>),
    /// A Windows Remote Assistance session made progress or changed what this expert may do.
    #[cfg(feature = "remote-assistance")]
    RemoteAssistance(crate::assistance::RemoteAssistanceEvent),
    /// The session host asked to open a URI on the client over ShellExecute redirection, and the client handled it
    /// as [`UriLaunchRequest::state`](crate::rdsredir::UriLaunchRequest::state) says.
    ///
    /// With [`UriRedirectionConfig::confirm`](crate::rdsredir::UriRedirectionConfig::confirm) on, an allowed URI
    /// opens only when the front end calls [`UriLaunchRequest::launch`](crate::rdsredir::UriLaunchRequest::launch).
    #[cfg(feature = "rdsredir")]
    UriRedirectionRequested(crate::rdsredir::UriLaunchRequest),
    /// The session host raised (`true`) or restored (`false`) the priority of desktop composition over RemoteApp
    /// auxiliary redirection.
    ///
    /// The client has already changed the Desktop Window Manager's MMCSS scheduling on Windows; while the priority is
    /// raised, the front end registers the thread that presents session frames with
    /// [`MmcssThread`](crate::rdsredir::MmcssThread).
    #[cfg(feature = "rdsredir")]
    PresentationPriorityChanged {
        raised: bool,
    },
    Terminated(SessionResult<GracefulDisconnectReason>),
    /// The transport carrying the dynamic channels changed.
    ///
    /// Sent once the session is active, and again whenever a reliable RDP-UDP tunnel is
    /// established, Soft-Sync moves the dynamic channels onto it, or the session falls back
    /// to TCP.
    Transport {
        /// The dynamic channels, the graphics pipeline among them, travel over the reliable
        /// RDP-UDP tunnel.
        reliable_udp: bool,
        /// The RDP-UDP version (1, 2 or 3) the tunnel's handshake settled on, while a tunnel
        /// is open, whether or not Soft-Sync has moved channels onto it yet.
        udp_version: Option<u16>,
    },
}

/// A tightly packed changed region from the composited desktop framebuffer.
///
/// Pixels use the same `0x00RRGGBB` representation as [`RdpOutputEvent::Image`].
/// `region` uses inclusive coordinates in the full framebuffer described by `width` and `height`.
#[derive(Debug)]
pub struct DesktopUpdate {
    buffer: Vec<u32>,
    width: NonZeroU16,
    height: NonZeroU16,
    region: InclusiveRectangle,
}

impl DesktopUpdate {
    /// Builds a validated desktop update.
    #[must_use]
    pub fn new(buffer: Vec<u32>, width: NonZeroU16, height: NonZeroU16, region: InclusiveRectangle) -> Option<Self> {
        let region_width = region.right.checked_sub(region.left)?.checked_add(1)?;
        let region_height = region.bottom.checked_sub(region.top)?.checked_add(1)?;
        if region.right >= width.get() || region.bottom >= height.get() {
            return None;
        }
        let pixel_count = usize::from(region_width).checked_mul(usize::from(region_height))?;
        (buffer.len() == pixel_count).then_some(Self {
            buffer,
            width,
            height,
            region,
        })
    }

    /// Returns the packed `0x00RRGGBB` pixels.
    pub fn buffer(&self) -> &[u32] {
        &self.buffer
    }

    /// Returns the full framebuffer width.
    pub fn width(&self) -> NonZeroU16 {
        self.width
    }

    /// Returns the full framebuffer height.
    pub fn height(&self) -> NonZeroU16 {
        self.height
    }

    /// Returns the changed inclusive framebuffer region.
    pub fn region(&self) -> InclusiveRectangle {
        self.region.clone()
    }

    /// Decomposes the update into its packed pixels, framebuffer extent, and region.
    pub fn into_parts(self) -> (Vec<u32>, NonZeroU16, NonZeroU16, InclusiveRectangle) {
        (self.buffer, self.width, self.height, self.region)
    }
}

impl RdpOutputEvent {
    /// Classifies how this event should be queued when the output channel is
    /// full: [`crate::output_channel::DropPolicy::MustDeliver`] for events where
    /// loss would be a real bug (a failed connection, a completed RAIL launch),
    /// [`crate::output_channel::DropPolicy::LatestOnly`] for high-frequency
    /// display state where only the newest value matters.
    ///
    /// See <https://github.com/Devolutions/IronRDP/issues/1330> for the design
    /// rationale.
    pub fn drop_policy(&self) -> crate::output_channel::DropPolicy {
        use crate::output_channel::DropPolicy;

        match self {
            // `DesktopUpdate` carries a diff against the prior frame, not a full snapshot like
            // `Image`: dropping a superseded value (as `LatestOnly` does) would silently lose
            // that region's pixels forever instead of merely re-sending a stale-but-complete
            // framebuffer, so it falls through to `MustDeliver` below.
            RdpOutputEvent::Image { .. }
            | RdpOutputEvent::FramebufferUpdated
            | RdpOutputEvent::PointerDefault
            | RdpOutputEvent::PointerHidden
            | RdpOutputEvent::PointerPosition { .. }
            | RdpOutputEvent::PointerBitmap(_) => DropPolicy::LatestOnly,
            _ => DropPolicy::MustDeliver,
        }
    }
}

/// Forwards virtual desktop control and Windows 365 channel events to the embedder as output events.
///
/// The handlers run synchronously inside the session loop, so they defer each event and the loop delivers it with
/// backpressure: a dropped switch or settings request is a user action that silently does nothing, a dropped power
/// request leaves the device asleep or awake against the Cloud PC's state, and a dropped save result leaves an upload
/// unanswered.
#[cfg(feature = "w365")]
struct ChannelEvents {
    output_event_sender: crate::output_channel::OutputEventSender,
}

#[cfg(feature = "w365")]
impl VdcSwitchHandler for ChannelEvents {
    fn switch_to_local_requested(&mut self) -> Option<u32> {
        // Like Windows App handing the switch to its container, the embedder performs it and the Cloud PC gets no response.
        self.output_event_sender.defer(RdpOutputEvent::SwitchToLocalRequested);
        None
    }

    fn perform_local_action(&mut self, action: ironrdp_w365::vdcswitch::pdu::LocalAction) {
        self.output_event_sender
            .defer(RdpOutputEvent::LocalActionRequested(action));
    }

    fn switch_to_cloud_completed(&mut self, hresult: u32) {
        self.output_event_sender
            .defer(RdpOutputEvent::SwitchToCloudCompleted { hresult });
    }

    fn version_negotiation_failed(&mut self, version: ironrdp_w365::vdcswitch::pdu::ProtocolVersion) {
        self.output_event_sender
            .defer(RdpOutputEvent::VirtualDesktopSwitchUnavailable { version: version.0 });
    }
}

#[cfg(feature = "w365")]
impl BatteryStatusHandler for ChannelEvents {
    fn battery_status_requested(&mut self) {
        self.output_event_sender.defer(RdpOutputEvent::BatteryStatusRequested);
    }
}

#[cfg(feature = "w365")]
impl PowerRequestHandler for ChannelEvents {
    fn power_requests_changed(&mut self, active: bool) {
        self.output_event_sender
            .defer(RdpOutputEvent::PowerRequestsChanged { active });
    }
}

#[cfg(feature = "w365")]
impl ScreenCaptureHandler for ChannelEvents {
    fn uploads_ready(&mut self) {
        self.output_event_sender.defer(RdpOutputEvent::ScreenCaptureReady);
    }

    fn save_completed(&mut self, result: ironrdp_w365::screen_capture::SaveResult) {
        self.output_event_sender
            .defer(RdpOutputEvent::ScreenCaptureSaved(result));
    }
}

/// Controls whether a pending automatic reconnect may proceed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutoReconnectDecision {
    Continue,
    Stop,
}

/// Failure reported after a queued location update reaches the active session loop.
#[cfg(feature = "location")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocationInputError {
    ChannelUnavailable,
    ChannelNotReady,
    EncodingFailed,
}

/// Failure to enqueue a location update in the bounded session input queue.
#[cfg(feature = "location")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocationQueueError {
    Full,
    Closed,
}

/// Failure while waiting for a queued location request to finish.
#[cfg(feature = "location")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocationDeliveryError {
    Timeout,
    Closed,
}

#[cfg(feature = "location")]
const LOCATION_REQUEST_PENDING: u8 = 0;
#[cfg(feature = "location")]
const LOCATION_REQUEST_COMMITTED: u8 = 1;
#[cfg(feature = "location")]
const LOCATION_REQUEST_CANCELLED: u8 = 2;

/// Completion handle for one bounded location request.
#[cfg(feature = "location")]
#[derive(Debug)]
pub struct LocationDelivery {
    deadline: Instant,
    state: Arc<AtomicU8>,
    response: std_mpsc::Receiver<Result<(), LocationInputError>>,
}

#[cfg(feature = "location")]
impl LocationDelivery {
    /// Waits until the session loop commits or rejects this request.
    pub fn wait(self) -> Result<Result<(), LocationInputError>, LocationDeliveryError> {
        match self
            .response
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
        {
            Ok(result) => Ok(result),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => Err(LocationDeliveryError::Closed),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                match self.state.compare_exchange(
                    LOCATION_REQUEST_PENDING,
                    LOCATION_REQUEST_CANCELLED,
                    LocationOrdering::AcqRel,
                    LocationOrdering::Acquire,
                ) {
                    Ok(_) => Err(LocationDeliveryError::Timeout),
                    Err(LOCATION_REQUEST_COMMITTED) => self.response.recv().map_err(|_| LocationDeliveryError::Closed),
                    Err(_) => Err(LocationDeliveryError::Timeout),
                }
            }
        }
    }
}

/// One caller-supplied location request queued for the active session loop.
#[cfg(feature = "location")]
pub struct LocationRequest {
    latitude: f64,
    longitude: f64,
    altitude: i32,
    deadline: Instant,
    state: Arc<AtomicU8>,
    response: std_mpsc::SyncSender<Result<(), LocationInputError>>,
}

#[cfg(feature = "location")]
impl core::fmt::Debug for LocationRequest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LocationRequest").finish_non_exhaustive()
    }
}

#[cfg(feature = "location")]
impl LocationRequest {
    /// Returns the explicitly supplied coordinates without logging or persistence.
    pub fn coordinates(&self) -> (f64, f64, i32) {
        (self.latitude, self.longitude, self.altitude)
    }

    /// Completes a request in tests or alternate session-loop integrations.
    pub fn complete(self, result: Result<(), LocationInputError>) {
        if self.try_commit() {
            let _ = self.response.send(result);
        }
    }

    fn is_cancelled_or_expired(&self) -> bool {
        if Instant::now() >= self.deadline {
            let _ = self.state.compare_exchange(
                LOCATION_REQUEST_PENDING,
                LOCATION_REQUEST_CANCELLED,
                LocationOrdering::AcqRel,
                LocationOrdering::Acquire,
            );
        }
        self.state.load(LocationOrdering::Acquire) == LOCATION_REQUEST_CANCELLED
    }

    fn try_commit(&self) -> bool {
        !self.is_cancelled_or_expired()
            && self
                .state
                .compare_exchange(
                    LOCATION_REQUEST_PENDING,
                    LOCATION_REQUEST_COMMITTED,
                    LocationOrdering::AcqRel,
                    LocationOrdering::Acquire,
                )
                .is_ok()
    }

    fn send_response(self, result: Result<(), LocationInputError>) {
        let _ = self.response.send(result);
    }
}

/// Messages for one instance of a dynamic channel, produced off the session loop.
///
/// The session drops them once that instance has closed, so a server that reuses the channel ID for a new instance
/// does not receive them.
#[cfg(any(
    feature = "twain",
    feature = "teams-webrtc",
    feature = "teams-slimcore",
    all(windows, feature = "teams-webview")
))]
#[derive(Debug)]
pub struct DvcInstanceMessages {
    channel_id: u32,
    messages: Vec<SvcMessage>,
    /// Cleared when the instance closes, on the session loop.
    open: Arc<AtomicBool>,
}

#[cfg(any(
    feature = "twain",
    feature = "teams-webrtc",
    feature = "teams-slimcore",
    all(windows, feature = "teams-webview")
))]
impl DvcInstanceMessages {
    pub(crate) fn new(channel_id: u32, messages: Vec<SvcMessage>, open: Arc<AtomicBool>) -> Self {
        Self {
            channel_id,
            messages,
            open,
        }
    }

    /// Returns the channel ID and the messages, or `None` once the instance has closed.
    pub(crate) fn into_open(self) -> Option<(u32, Vec<SvcMessage>)> {
        self.open
            .load(Ordering::Acquire)
            .then_some((self.channel_id, self.messages))
    }

    /// Returns what the session sends for these messages: the channel ID and the messages, or `None` once the
    /// instance has closed.
    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub fn __test_into_open(self) -> Option<(u32, Vec<SvcMessage>)> {
        self.into_open()
    }
}

#[derive(Debug)]
pub enum RdpInputEvent {
    Resize {
        width: u16,
        height: u16,
        scale_factor: u32,
        /// Physical display size in millimetres (width, height).
        physical_size: Option<(u32, u32)>,
    },
    /// Requests a complete client monitor layout over the Display Control channel (MS-RDPEDISP),
    /// with every monitor's position, orientation, physical size and scale factors.
    ///
    /// Like [`Self::Resize`], it is deferred until Display Control is ready, and falls back to a
    /// reconnection with the layout advertised in the GCC Client Monitor Data block when the
    /// channel is unavailable.
    MonitorLayout(DisplayControlMonitorLayout),
    FastPath(SmallVec<[FastPathInputEvent; 2]>),
    /// Multitouch frames for MS-RDPEI (`Microsoft::Windows::RDS::Input`).
    Touch(TouchEventPdu),
    /// Pen frames for MS-RDPEI (`RDPINPUT_PEN_EVENT_PDU`).
    Pen(ironrdp_rdpei::pdu::PenEventPdu),
    /// Dismiss a hovering touch contact over MS-RDPEI.
    DismissHoveringTouchContact {
        contact_id: u8,
    },
    Close,
    #[cfg(feature = "clipboard")]
    Clipboard(ClipboardMessage),
    SendDvcMessages {
        channel_id: u32,
        messages: Vec<SvcMessage>,
    },
    /// Sends messages produced off the session loop on the dynamic channel instance they belong to, unless that
    /// instance has closed, even if the server has since reused its channel ID.
    #[cfg(any(
        feature = "twain",
        feature = "teams-webrtc",
        feature = "teams-slimcore",
        all(windows, feature = "teams-webview")
    ))]
    SendDvcInstanceMessages(DvcInstanceMessages),
    /// Sends PnP I/O replies completed off the session loop, or closes a PnP I/O channel that violated the protocol.
    #[cfg(feature = "pnp")]
    Pnp(ironrdp_rdpepnp::client::UplinkRequest),
    /// Asks the Remote Assistance novice for control of the shared desktop (`interact`), or gives control back.
    #[cfg(feature = "remote-assistance")]
    RemoteAssistanceControl {
        interact: bool,
    },
    SendStaticChannelData {
        channel_name: ChannelName,
        data: Vec<u8>,
    },
    /// Activates and announces a preconfigured RDPDR filesystem device.
    #[cfg(feature = "rdpdr")]
    AddRdpdrDrive {
        device_id: u32,
        name: String,
    },
    /// Removes an active RDPDR filesystem device.
    #[cfg(feature = "rdpdr")]
    RemoveRdpdrDrive {
        device_id: u32,
    },
    #[cfg(feature = "location")]
    Location(LocationRequest),
    /// Inserts text committed by a local input method into the remote edit control that has
    /// focus, over the MS-RDPETXT text input channels.
    ///
    /// Dropped when the channels are closed or no remote edit control has focus.
    #[cfg(feature = "text-input")]
    CommitText(String),
    /// Tells the session over the UI Automation notify channel that the user moved to the client's own controls.
    ///
    /// Windows App sends it when the user presses Ctrl+Alt+Home, which activates its connection bar.
    /// Dropped when the channel is closed.
    #[cfg(feature = "rdsext")]
    UiAutomationNotify,
    /// Applies named pipe redirection work done off the session loop.
    #[cfg(feature = "rdsext")]
    NamedPipe(crate::rdsext::PipeEvent),
    /// Tells the Cloud PC that the user switched from the local desktop back to it.
    #[cfg(feature = "w365")]
    SwitchToCloud,
    /// Reports the physical device's battery state over the battery status channel.
    ///
    /// Send one on [`RdpOutputEvent::BatteryStatusRequested`] and then whenever the reading changes; the server paces how
    /// often it is forwarded.
    #[cfg(feature = "w365")]
    BatteryStatus(ironrdp_w365::battery::BatteryInfo),
    /// Uploads a screenshot for the Cloud PC to save.
    #[cfg(feature = "w365")]
    UploadScreenCapture {
        image_type: ironrdp_w365::screen_capture::ImageType,
        image: Vec<u8>,
    },
    /// A redirected camera was attached or removed.
    #[cfg(all(windows, feature = "camera"))]
    Camera(Box<crate::camera::CameraHotplug>),
    /// An Easy Print channel's processor, which runs on its own thread, has messages to send on its channel.
    #[cfg(all(windows, feature = "easy-print"))]
    EasyPrintMessages {
        channel_id: u32,
        /// Tells the processor that produced the messages from a later one on a channel with the same ID.
        token: u64,
        batch: DvcMessageBatch,
    },
    /// An Easy Print channel failed, so it is to be closed.
    #[cfg(all(windows, feature = "easy-print"))]
    EasyPrintChannelFailed {
        channel_id: u32,
        token: u64,
    },
    /// Requests a RemoteApp launch over the RAIL static channel.
    RailExecute(ExecutePdu),
    /// Queues a client-originated RAIL input event.
    Rail(RailInputEvent),
    /// Reports changed local system parameters over the RAIL static channel.
    RailSystemParameters(Vec<ironrdp_rail::pdu::ClientSystemParameter>),

    /// Applies the result of USB redirection work done off the session loop.
    #[cfg(feature = "usb")]
    Urbdrc(ironrdp_rdpeusb_native::UrbdrcEvent),
}

impl RdpInputEvent {
    /// Returns whether the event carries input from the local user, as opposed to session control.
    fn is_user_input(&self) -> bool {
        #[cfg(feature = "text-input")]
        if matches!(self, Self::CommitText(_)) {
            return true;
        }
        matches!(
            self,
            Self::FastPath(_)
                | Self::Touch(_)
                | Self::Pen(_)
                | Self::DismissHoveringTouchContact { .. }
                | Self::Rail(_)
        )
    }
}

/// Maximum number of ordinary input events retained while the session is unable to process them.
pub const RDP_INPUT_EVENT_QUEUE_CAPACITY: usize = 128;

/// Session state the client publishes for the host while it runs.
#[derive(Debug, Default)]
struct SessionStatus {
    auto_reconnect_cookie_available: AtomicBool,
    last_user_input_sent: std::sync::Mutex<Option<Instant>>,
}

impl SessionStatus {
    fn set_auto_reconnect_cookie_available(&self, available: bool) {
        self.auto_reconnect_cookie_available.store(available, Ordering::Release);
    }

    fn record_user_input_sent(&self) {
        let mut last_user_input_sent = self
            .last_user_input_sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *last_user_input_sent = Some(Instant::now());
    }
}

/// Sends input to an [`RdpClient`] without allowing an unbounded queue to accumulate.
///
/// [`Self::request_close`] is independent of this bounded queue, so a host can always cancel a
/// connection attempt or active session even when ordinary input is backpressured.
#[derive(Clone, Debug)]
pub struct RdpInputSender {
    input_sender: mpsc::Sender<RdpInputEvent>,
    #[cfg(feature = "sound")]
    audio_input: Arc<crate::audio::AudioInputQueue>,
    /// Unbounded queue for ordered protocol events that must not be dropped (clipboard, USB, PnP, Remote Assistance).
    #[cfg_attr(
        not(any(
            feature = "clipboard",
            feature = "usb",
            feature = "pnp",
            feature = "remote-assistance",
            feature = "teams-webrtc",
            feature = "teams-slimcore",
            all(windows, feature = "teams-webview")
        )),
        expect(
            dead_code,
            reason = "ordered events are unavailable without the clipboard, usb, pnp, remote-assistance or a Teams feature"
        )
    )]
    clipboard_sender: mpsc::UnboundedSender<RdpInputEvent>,
    close_sender: watch::Sender<bool>,
    graceful_close_sender: watch::Sender<bool>,
    output_suppression: watch::Sender<bool>,
    #[cfg(feature = "rdpdr")]
    rdpdr_drive_hotplug_available: Arc<AtomicBool>,
    session_status: Arc<SessionStatus>,
}

impl RdpInputSender {
    /// Creates a bounded input queue for integration tests.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero.
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<RdpInputEvent>) {
        let (sender, receiver, _, _, _) = Self::channel_with_close_signal(capacity);
        (sender, receiver)
    }

    pub(crate) fn channel_with_close_signal(
        capacity: usize,
    ) -> (
        Self,
        mpsc::Receiver<RdpInputEvent>,
        mpsc::UnboundedReceiver<RdpInputEvent>,
        watch::Receiver<bool>,
        watch::Receiver<bool>,
    ) {
        let (input_sender, input_receiver) = mpsc::channel(capacity);
        let (clipboard_sender, clipboard_receiver) = mpsc::unbounded_channel();
        let (close_sender, close_receiver) = watch::channel(false);
        let (graceful_close_sender, graceful_close_receiver) = watch::channel(false);
        (
            Self {
                input_sender,
                #[cfg(feature = "sound")]
                audio_input: Arc::default(),
                clipboard_sender,
                close_sender,
                graceful_close_sender,
                output_suppression: watch::Sender::new(false),
                #[cfg(feature = "rdpdr")]
                rdpdr_drive_hotplug_available: Arc::new(AtomicBool::new(false)),
                session_status: Arc::default(),
            },
            input_receiver,
            clipboard_receiver,
            close_receiver,
            graceful_close_receiver,
        )
    }

    /// Ask the server to pause screen updates while the desktop is hidden.
    ///
    /// The latest visibility survives activation and reconnect independently of
    /// ordinary input backpressure. Audio, other channels and input stay active.
    /// Restoring output also requests a repaint of the whole current desktop.
    /// Servers without Suppress Output support keep sending updates.
    pub fn set_output_suppressed(&self, suppressed: bool) {
        self.output_suppression.send_if_modified(|current| {
            if *current == suppressed {
                return false;
            }
            *current = suppressed;
            true
        });
    }

    /// Attempts to enqueue ordinary input without blocking the calling thread.
    pub fn try_send(&self, event: RdpInputEvent) -> Result<(), mpsc::error::TrySendError<RdpInputEvent>> {
        self.input_sender.try_send(event)
    }

    /// Reserves capacity for ordinary input without blocking.
    ///
    /// Callers that maintain local input state can reserve first, then update that state only after
    /// the input event is guaranteed to fit in the bounded queue.
    pub fn try_reserve(&self) -> Result<mpsc::Permit<'_, RdpInputEvent>, mpsc::error::TrySendError<()>> {
        self.input_sender.try_reserve()
    }

    /// Queues `event`, waiting for room in the bounded input queue.
    ///
    /// Returns `false` once the session has stopped reading input.
    #[cfg(any(feature = "entra-auth", feature = "rdsext"))]
    pub(crate) async fn send(&self, event: RdpInputEvent) -> bool {
        self.input_sender.send(event).await.is_ok()
    }

    /// Queues `event` from a thread outside the async runtime, waiting for room in the bounded input queue.
    ///
    /// Returns `false` once the session has stopped reading input.
    ///
    /// # Panics
    ///
    /// Panics when called from an asynchronous execution context.
    #[cfg(any(feature = "twain", all(windows, feature = "easy-print")))]
    pub(crate) fn blocking_send(&self, event: RdpInputEvent) -> bool {
        self.input_sender.blocking_send(event).is_ok()
    }

    /// Queues a RemoteApp launch without allowing the ordinary input queue to grow unbounded.
    pub fn try_send_rail_execute(&self, execute: ExecutePdu) -> Result<(), mpsc::error::TrySendError<RdpInputEvent>> {
        self.input_sender.try_send(RdpInputEvent::RailExecute(execute))
    }

    /// Queues a client-originated RAIL input event.
    pub fn try_send_rail_input(&self, event: RailInputEvent) -> Result<(), mpsc::error::TrySendError<RdpInputEvent>> {
        self.input_sender.try_send(RdpInputEvent::Rail(event))
    }

    /// Queues one explicit location update and returns its bounded completion receiver.
    #[cfg(feature = "location")]
    pub fn try_send_location(
        &self,
        latitude: f64,
        longitude: f64,
        altitude: i32,
        timeout: Duration,
    ) -> Result<LocationDelivery, LocationQueueError> {
        let now = Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        let state = Arc::new(AtomicU8::new(LOCATION_REQUEST_PENDING));
        let (response, receiver) = std_mpsc::sync_channel(1);
        self.input_sender
            .try_send(RdpInputEvent::Location(LocationRequest {
                latitude,
                longitude,
                altitude,
                deadline,
                state: Arc::clone(&state),
                response,
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => LocationQueueError::Full,
                mpsc::error::TrySendError::Closed(_) => LocationQueueError::Closed,
            })?;
        Ok(LocationDelivery {
            deadline,
            state,
            response: receiver,
        })
    }

    /// Enqueues a clipboard protocol message independently of ordinary bounded input.
    ///
    /// Clipboard messages form an ordered CLIPRDR transaction, so dropping one while applying
    /// backpressure to keyboard and pointer input can desynchronize the clipboard channel.
    #[cfg(feature = "clipboard")]
    pub fn send_clipboard(&self, message: ClipboardMessage) -> Result<(), mpsc::error::SendError<RdpInputEvent>> {
        self.clipboard_sender.send(RdpInputEvent::Clipboard(message))
    }

    /// Enqueues a USB redirection event independently of ordinary bounded input.
    ///
    /// Dropping a USB completion would leave the server-side driver waiting for its request forever.
    ///
    /// The queue stays bounded without a capacity: each completion answers a request this session
    /// loop already read from the server, so a stalled loop reads no new requests and the queue holds
    /// at most the requests in flight, which the backend caps per device (65536, zero-length requests
    /// included). The other events follow device plugs and channel closes.
    #[cfg(feature = "usb")]
    pub fn send_urbdrc(
        &self,
        event: ironrdp_rdpeusb_native::UrbdrcEvent,
    ) -> Result<(), mpsc::error::SendError<RdpInputEvent>> {
        self.clipboard_sender.send(RdpInputEvent::Urbdrc(event))
    }

    /// Enqueues the messages a Teams redirection backend sends outside of its channel's `process` call, independently
    /// of ordinary bounded input.
    ///
    /// Dropping one would break the call's signaling. The backends send them in answer to channel messages this
    /// session loop already read, and as the media events of the calls the session set up.
    #[cfg(any(
        feature = "teams-webrtc",
        feature = "teams-slimcore",
        all(windows, feature = "teams-webview")
    ))]
    pub(crate) fn send_dvc_instance_messages(
        &self,
        messages: DvcInstanceMessages,
    ) -> Result<(), mpsc::error::SendError<RdpInputEvent>> {
        self.clipboard_sender
            .send(RdpInputEvent::SendDvcInstanceMessages(messages))
    }

    /// Enqueues a PnP I/O reply or channel close independently of ordinary bounded input.
    ///
    /// Dropping a reply would leave the server application's request pending forever, and dropping
    /// a close would leave a channel that violated the protocol open at the server.
    ///
    /// Replies answer requests this session loop already read from the server, so a stalled loop
    /// reads no new requests; custom events are the only messages a backend sends unprompted.
    #[cfg(feature = "pnp")]
    pub(crate) fn send_pnp(
        &self,
        request: ironrdp_rdpepnp::client::UplinkRequest,
    ) -> Result<(), mpsc::error::SendError<RdpInputEvent>> {
        self.clipboard_sender.send(RdpInputEvent::Pnp(request))
    }

    /// Asks the Remote Assistance novice for control of the shared desktop (`interact`), or gives control back and
    /// keeps viewing it.
    ///
    /// The novice answers with [`RemoteAssistanceEvent::ControlRequestAnswered`], and reports what this expert may
    /// now do with [`RemoteAssistanceEvent::Permissions`].
    /// The request is queued with the session's ordered protocol events, so it is never dropped.
    ///
    /// [`RemoteAssistanceEvent::ControlRequestAnswered`]: crate::assistance::RemoteAssistanceEvent::ControlRequestAnswered
    /// [`RemoteAssistanceEvent::Permissions`]: crate::assistance::RemoteAssistanceEvent::Permissions
    #[cfg(feature = "remote-assistance")]
    pub fn remote_assistance_control(&self, interact: bool) -> Result<(), mpsc::error::SendError<RdpInputEvent>> {
        self.clipboard_sender
            .send(RdpInputEvent::RemoteAssistanceControl { interact })
    }

    /// Requests immediate session cancellation, bypassing the bounded input queue.
    pub fn request_close(&self) {
        self.close_sender.send_replace(true);
    }

    /// Requests a graceful RDP shutdown after the connection becomes active.
    ///
    /// This bypasses the bounded input queue so a full queue cannot prevent the client from
    /// sending the RDP Shutdown Request PDU. Use [`request_close`](Self::request_close) to
    /// immediately cancel a connection attempt or active session instead.
    pub fn request_graceful_close(&self) {
        self.graceful_close_sender.send_replace(true);
    }

    /// Returns whether the active session negotiated support for RDPDR drive hotplug.
    #[cfg(feature = "rdpdr")]
    pub fn rdpdr_drive_hotplug_available(&self) -> bool {
        self.rdpdr_drive_hotplug_available.load(Ordering::Acquire)
    }

    #[cfg(feature = "rdpdr")]
    fn set_rdpdr_drive_hotplug_available(&self, available: bool) {
        self.rdpdr_drive_hotplug_available.store(available, Ordering::Release);
    }

    /// Returns whether the client holds a Server Auto-Reconnect Cookie for the current session.
    ///
    /// The server supplies the cookie in a Save Session Info PDU. A successful automatic
    /// reconnection consumes it, as does a server rejection or a reconnection for a new desktop size.
    pub fn auto_reconnect_cookie_available(&self) -> bool {
        self.session_status
            .auto_reconnect_cookie_available
            .load(Ordering::Acquire)
    }

    /// Returns when keyboard, mouse, touch, pen, or RemoteApp input was last sent to the session.
    ///
    /// Synthetic keepalive input is not counted. Returns `None` until the first such input.
    pub fn last_user_input_sent(&self) -> Option<Instant> {
        *self
            .session_status
            .last_user_input_sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResizeRequest {
    width: u16,
    height: u16,
    scale_factor: u32,
    physical_size: Option<(u32, u32)>,
    /// The complete monitor layout, for requests that carry more than a single monitor size.
    layout: Option<DisplayControlMonitorLayout>,
}

impl ResizeRequest {
    fn matches_size(&self, desktop_size: (u16, u16)) -> bool {
        (self.width, self.height) == desktop_size
    }

    fn from_layout(layout: DisplayControlMonitorLayout) -> Self {
        let (width, height) = layout.desktop_size();
        Self {
            width: u16::try_from(width).unwrap_or(u16::MAX),
            height: u16::try_from(height).unwrap_or(u16::MAX),
            scale_factor: 100,
            physical_size: None,
            layout: Some(layout),
        }
    }

    /// Track the actual wire dimensions for RAIL and completion matching.
    /// Keep plain requests distinct from explicit monitor layouts, even when fitted.
    fn fit(&mut self, capabilities: &DisplayControlCapabilities) -> SessionResult<DisplayControlMonitorLayout> {
        let layout = match &self.layout {
            Some(layout) => layout.clone(),
            None => DisplayControlMonitorLayout::new_single_primary_monitor(
                u32::from(self.width),
                u32::from(self.height),
                Some(self.scale_factor),
                self.physical_size,
            )
            .map_err(SessionError::encode)?,
        };
        let fitted = layout.fit_to_capabilities(capabilities).map_err(SessionError::encode)?;
        if self.layout.is_some() {
            *self = Self::from_layout(fitted.clone());
        } else {
            let (width, height) = fitted.desktop_size();
            self.width = u16::try_from(width).expect("single monitor width is at most 8192");
            self.height = u16::try_from(height).expect("single monitor height is at most 8192");
        }
        Ok(fitted)
    }

    fn prepare(&mut self, active_stage: &mut ActiveStage) -> Option<SessionResult<DvcMessageBatch>> {
        match self.fit(&active_stage.display_control_capabilities()?) {
            Ok(layout) => active_stage.prepare_monitor_layout(&layout),
            Err(error) => Some(Err(error)),
        }
    }

    /// The reconnection replacing this request when Display Control cannot apply it.
    ///
    /// A layout request advertises its monitors in the GCC Client Monitor Data block, which holds
    /// at most [`MONITOR_COUNT_MAX`] monitors: a larger layout is reduced with
    /// [`DisplayControlMonitorLayout::fit_to_capabilities`]. When no valid reduced layout exists,
    /// or the layout spans more than 32,766 pixels, the reconnection advertises no monitor data,
    /// like a plain resize: the server then creates a single monitor of the desktop size. Advertising no monitor data on a plain
    /// resize also means the next connection never pairs the new desktop size with a stale topology.
    fn reconnect_with_new_size(&self, reason: DisplayResizeFallbackReason) -> RdpControlFlow {
        let layout = self.layout.as_ref().and_then(|layout| {
            if layout.monitors().len() <= MONITOR_COUNT_MAX {
                return Some(layout.clone());
            }
            let gcc_limits = DisplayControlCapabilities::new(
                u32::try_from(MONITOR_COUNT_MAX).expect("MONITOR_COUNT_MAX fits in u32"),
                8192,
                8192,
            )
            .expect("GCC monitor limits are valid Display Control capabilities");
            layout
                .fit_to_capabilities(&gcc_limits)
                .inspect_err(|error| {
                    warn!(%error, "Reconnecting without monitor data: the layout does not fit GCC monitor data");
                })
                .ok()
        });
        // MS-RDPBCGR 2.2.1.3.6: the advertised monitors span at most 32,766 pixels each way.
        let layout = layout.filter(|layout| {
            let (width, height) = layout.desktop_size();
            let fits = width <= MAX_VIRTUAL_DESKTOP_DIMENSION && height <= MAX_VIRTUAL_DESKTOP_DIMENSION;
            if !fits {
                warn!(
                    width,
                    height, "Reconnecting without monitor data: the layout exceeds the virtual desktop limit"
                );
            }
            fits
        });

        let (width, height) = match &layout {
            Some(layout) => layout.desktop_size(),
            // Without monitor data the server creates a single monitor of the desktop size.
            None => MonitorLayoutEntry::adjust_display_size(u32::from(self.width), u32::from(self.height)),
        };
        let (width, height) = (
            u16::try_from(width).unwrap_or(u16::MAX),
            u16::try_from(height).unwrap_or(u16::MAX),
        );
        let monitor_layout = layout.map(|layout| ClientMonitorData {
            monitors: layout
                .monitors()
                .iter()
                .map(|monitor| {
                    let (left, top) = monitor.position().unwrap_or_default();
                    let (width, height) = monitor.dimensions();
                    let width = i32::try_from(width).unwrap_or(i32::MAX);
                    let height = i32::try_from(height).unwrap_or(i32::MAX);
                    Monitor {
                        left,
                        top,
                        right: left.saturating_add(width).saturating_sub(1),
                        bottom: top.saturating_add(height).saturating_sub(1),
                        flags: if monitor.is_primary() {
                            MonitorFlags::PRIMARY
                        } else {
                            MonitorFlags::empty()
                        },
                    }
                })
                .collect(),
        });

        RdpControlFlow::ReconnectWithNewSize {
            width,
            height,
            monitor_layout,
            reason,
        }
    }
}

struct TimedResizeRequest {
    request: ResizeRequest,
    deadline: tokio::time::Instant,
}

struct InFlightResize {
    request: ResizeRequest,
    deadline: tokio::time::Instant,
    /// Desktop size when the request was sent.
    from_size: (u16, u16),
}

// The 8s timeout reflects a 30-connection comparison where 3s was too short during slow post-login DVC negotiation.
const DISPLAY_CONTROL_READY_TIMEOUT: Duration = Duration::from_secs(8);

// Give the server time to reset graphics or start reactivation. An active,
// locally scaled desktop need not wait eight seconds behind an ignored size.
const RESIZE_SUPERSEDE_GRACE: Duration = Duration::from_millis(600);

// Cooldown observed before firing a brand new NLA/CredSSP handshake after a resize
// fallback. Without it, a fallback reconnect can immediately follow the initial
// CapabilitiesTimedOut reconnect (itself already a full CredSSP handshake), and some
// RDP hosts reject the third rapid-fire logon attempt with STATUS_LOGON_FAILURE even
// though credentials are correct. Uses a similar bounded cooldown to `confirm_auto_reconnect`.
const RESIZE_FALLBACK_RECONNECT_COOLDOWN: Duration = Duration::from_secs(2);

/// The largest virtual desktop width or height the GCC Client Monitor Data block may describe.
const MAX_VIRTUAL_DESKTOP_DIMENSION: u32 = 32_766;

#[derive(Clone, Copy, Default)]
enum ResizeFallback {
    #[default]
    Reconnect,
    ScaleLocally,
}

#[derive(Default)]
struct ResizeQueue {
    fallback: ResizeFallback,
    in_flight: Option<InFlightResize>,
    pending: Option<TimedResizeRequest>,
    /// The last request followed by a matching output reset or reactivation. Connection
    /// parameters alone do not establish which layout the server accepted.
    confirmed_layout: Option<ResizeRequest>,
    // Display Control has no request IDs. Remember only the sizes we replaced
    // early, each until its original deadline (at most one per grace period).
    superseded: Vec<((u16, u16), tokio::time::Instant)>,
    latest_window: Option<ResizeRequest>,
}

impl ResizeQueue {
    fn keeps_connection(&self, request: &ResizeRequest) -> bool {
        request.layout.is_none() && matches!(self.fallback, ResizeFallback::ScaleLocally)
    }

    // Only the active loop uses this shorter deadline. Once Deactivate All
    // arrives, the activation sequence still has its full timeout.
    fn active_deadline(&self, sent: &InFlightResize) -> tokio::time::Instant {
        if self.keeps_connection(&sent.request)
            && let Some(next) = &self.pending
            && self.keeps_connection(&next.request)
            && !sent.request.matches_size((next.request.width, next.request.height))
        {
            sent.deadline - (DISPLAY_CONTROL_READY_TIMEOUT - RESIZE_SUPERSEDE_GRACE)
        } else {
            sent.deadline
        }
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        // A local scaler can keep the latest request until late capabilities arrive.
        // In-flight requests still expire so a silent server cannot block later resizes.
        let pending = self.pending.as_ref().filter(|p| !self.keeps_connection(&p.request));
        match (self.in_flight.as_ref(), pending) {
            (Some(in_flight), Some(pending)) => Some(core::cmp::min(self.active_deadline(in_flight), pending.deadline)),
            (Some(in_flight), None) => Some(self.active_deadline(in_flight)),
            (None, Some(pending)) => Some(pending.deadline),
            (None, None) => None,
        }
    }

    fn defer(&mut self, request: ResizeRequest) {
        self.pending = Some(TimedResizeRequest {
            request,
            deadline: tokio::time::Instant::now() + DISPLAY_CONTROL_READY_TIMEOUT,
        });
    }

    fn mark_in_flight(&mut self, request: ResizeRequest, desktop_size: (u16, u16)) {
        self.pending = None;
        if !self.superseded.is_empty() {
            if self.keeps_connection(&request) {
                // The user may have returned to a previous size during a drag.
                self.superseded.retain(|&(size, _)| !request.matches_size(size));
                self.latest_window = Some(request.clone());
            } else {
                self.superseded.clear();
                self.latest_window = None;
            }
        }
        // A single-monitor scale or physical-size update may not cause any
        // pixel change. Waiting for a reset here would block the next actual
        // resize until the fallback timeout. Keep multi-monitor changes in
        // flight even when their outer dimensions happen to be unchanged.
        if self.is_metadata_only(&request, desktop_size) {
            self.confirmed_layout = None;
            return;
        }
        self.in_flight = Some(InFlightResize {
            request,
            deadline: tokio::time::Instant::now() + DISPLAY_CONTROL_READY_TIMEOUT,
            from_size: desktop_size,
        });
    }

    fn completed(&mut self, desktop_size: (u16, u16)) -> bool {
        if !self.superseded.is_empty() {
            let now = tokio::time::Instant::now();
            self.superseded.retain(|&(_, deadline)| now < deadline);
            if let Some(index) = self.superseded.iter().position(|&(size, _)| size == desktop_size) {
                self.superseded.swap_remove(index);
                // A late reset does not acknowledge the newer request. If the
                // newer size was applied first, restore it once for this reset.
                self.confirmed_layout = None;
                if self.pending.is_none()
                    && self.in_flight.is_none()
                    && let Some(latest) = self.latest_window.clone()
                {
                    self.defer(latest);
                }
                return false;
            }
        }

        if let Some(in_flight) = self.in_flight.take() {
            if in_flight.request.matches_size(desktop_size) {
                self.confirmed_layout = Some(in_flight.request);
                return true;
            }

            if in_flight.from_size != desktop_size {
                // The server applied an adjusted layout, so the attempt is over.
                // Reconnecting to the requested size would not converge with it.
                self.confirmed_layout = None;
                return false;
            }

            // The size did not change, so the reset or reactivation may be unrelated to
            // the request. Keep it in flight so its timeout fallback still applies.
            self.in_flight = Some(in_flight);
        }

        // A reset that keeps the confirmed size leaves that layout in place.
        if self
            .confirmed_layout
            .as_ref()
            .is_some_and(|confirmed| !confirmed.matches_size(desktop_size))
        {
            self.confirmed_layout = None;
        }
        false
    }

    /// Whether a request repeats the last completed layout, with nothing in flight
    /// that could change it. Servers can ignore such requests without sending a reset.
    fn asks_for_current_layout(&self, request: &ResizeRequest, desktop_size: (u16, u16)) -> bool {
        self.in_flight.is_none()
            && request.matches_size(desktop_size)
            && self.confirmed_layout.as_ref() == Some(request)
    }

    /// Whether a request changes only scale or physical-size metadata, with nothing in
    /// flight that could still change the pixel size. Reconnecting to the same pixel
    /// size cannot apply such a request. A monitor layout can change its monitors within
    /// the same desktop bounds, and a reconnection carries them, so it is never metadata.
    fn is_metadata_only(&self, request: &ResizeRequest, desktop_size: (u16, u16)) -> bool {
        request.layout.is_none()
            && request.matches_size(desktop_size)
            && self
                .in_flight
                .as_ref()
                .is_none_or(|in_flight| in_flight.request.matches_size(desktop_size))
    }

    /// Drops a metadata-only request that cannot be sent because Display Control is
    /// unavailable, along with any deferred request it supersedes.
    fn drop_metadata_only(&mut self, request: &ResizeRequest, desktop_size: (u16, u16)) -> bool {
        if !self.is_metadata_only(request, desktop_size) {
            return false;
        }
        debug!("Display Control is unavailable for a metadata-only update");
        self.pending = None;
        true
    }

    fn pending_request(&mut self, desktop_size: (u16, u16)) -> Option<ResizeRequest> {
        let request = self.pending.as_ref()?.request.clone();
        if self.asks_for_current_layout(&request, desktop_size) {
            self.pending = None;
            None
        } else {
            Some(request)
        }
    }

    fn timed_out_request(
        &mut self,
        now: tokio::time::Instant,
        desktop_size: (u16, u16),
    ) -> Option<(ResizeRequest, DisplayResizeFallbackReason)> {
        let expired = if let Some(in_flight) = self.in_flight.as_ref()
            && now >= self.active_deadline(in_flight)
        {
            if self.keeps_connection(&in_flight.request) {
                if now < in_flight.deadline {
                    let obsolete = (in_flight.request.width, in_flight.request.height);
                    self.superseded
                        .retain(|&(size, deadline)| now < deadline && size != obsolete);
                    self.superseded.push((obsolete, in_flight.deadline));
                    self.latest_window = None;
                }
                debug!("Display resize was not acknowledged, keeping the current connection");
                self.in_flight = None;
                self.confirmed_layout = None;
                return None;
            }
            Some((
                self.pending
                    .as_ref()
                    .map_or_else(|| in_flight.request.clone(), |pending| pending.request.clone()),
                DisplayResizeFallbackReason::ReactivationTimedOut,
            ))
        } else {
            self.pending
                .as_ref()
                .filter(|pending| now >= pending.deadline && !self.keeps_connection(&pending.request))
                .map(|pending| {
                    (
                        pending.request.clone(),
                        DisplayResizeFallbackReason::CapabilitiesTimedOut,
                    )
                })
        };

        let (request, reason) = expired?;
        if self.is_metadata_only(&request, desktop_size) {
            // Display Control has no explicit acknowledgement. A server can ignore
            // scale/physical-size changes or a layout it already has (MS-RDPEDISP 1.3).
            // Reconnecting to the same pixel size cannot recover those changes. Leave
            // metadata unconfirmed so a later request can retry it.
            debug!("Display layout metadata was not confirmed; keeping the current connection");
            if self.in_flight.take().is_none() {
                // Capabilities never arrived, so the metadata update cannot be sent.
                self.pending = None;
            }
            // A newer deferred request still needs to be promoted and sent.
            self.confirmed_layout = None;
            None
        } else {
            Some((request, reason))
        }
    }
}

// ── RdpClient ─────────────────────────────────────────────────────────────────

pub struct RdpClient {
    config: Config,
    output_event_sender: crate::output_channel::OutputEventSender,
    input_event_sender: RdpInputSender,
    input_event_receiver: mpsc::Receiver<RdpInputEvent>,
    clipboard_event_receiver: mpsc::UnboundedReceiver<RdpInputEvent>,
    close_receiver: watch::Receiver<bool>,
    graceful_close_receiver: watch::Receiver<bool>,
    auto_reconnect_maximum_attempts: Option<u32>,
    resize_fallback: ResizeFallback,
    desktop_update_enabled: bool,
    server_error_info_handler: Option<Box<dyn FnMut(ironrdp_pdu::rdp::server_error_info::ErrorInfo) + Send>>,
    #[cfg(feature = "clipboard")]
    cliprdr_backend_factory: Option<Box<dyn CliprdrBackendFactory + Send>>,
    #[cfg(feature = "rdpdr")]
    rdpdr_backend_factory: Option<Box<dyn RdpdrBackendFactory + Send>>,
    framebuffer: Option<SharedFramebuffer>,
}

impl RdpClient {
    pub fn new(mut config: Config, output_event_sender: crate::output_channel::OutputEventSender) -> Self {
        // Clones of a configuration share this state, which belongs to one client.
        config.sign_in = SignIn::default();
        let (
            input_event_sender,
            input_event_receiver,
            clipboard_event_receiver,
            close_receiver,
            graceful_close_receiver,
        ) = RdpInputSender::channel_with_close_signal(RDP_INPUT_EVENT_QUEUE_CAPACITY);
        Self {
            config,
            output_event_sender,
            input_event_sender,
            input_event_receiver,
            clipboard_event_receiver,
            close_receiver,
            graceful_close_receiver,
            auto_reconnect_maximum_attempts: None,
            resize_fallback: ResizeFallback::default(),
            desktop_update_enabled: false,
            server_error_info_handler: None,
            #[cfg(feature = "clipboard")]
            cliprdr_backend_factory: None,
            #[cfg(feature = "rdpdr")]
            rdpdr_backend_factory: None,
            framebuffer: None,
        }
    }

    /// Supplies a CLIPRDR backend whose owner remains on the embedding application's event-loop
    /// thread for the lifetime of this client.
    #[cfg(feature = "clipboard")]
    #[must_use]
    pub fn with_cliprdr_backend_factory(mut self, factory: Box<dyn CliprdrBackendFactory + Send>) -> Self {
        self.cliprdr_backend_factory = Some(factory);
        self
    }

    /// Supplies a factory that creates a new RDPDR backend and drive set for every connection attempt.
    ///
    /// RDPDR is attached only when it is enabled and the product contains at least one filesystem device.
    #[cfg(feature = "rdpdr")]
    #[must_use]
    pub fn with_rdpdr_backend_factory(mut self, factory: Box<dyn RdpdrBackendFactory + Send>) -> Self {
        self.rdpdr_backend_factory = Some(factory);
        self
    }

    /// Keeps the desktop in `framebuffer`, updated in place for each graphics update, and
    /// announces changes with [`RdpOutputEvent::FramebufferUpdated`] instead of sending
    /// every frame as an [`RdpOutputEvent::Image`].
    #[must_use]
    pub fn with_shared_framebuffer(mut self, framebuffer: SharedFramebuffer) -> Self {
        self.framebuffer = Some(framebuffer);
        self
    }

    /// Leaves large H.264 pictures unconverted in the shared framebuffer, for a host whose GPU converts them.
    ///
    /// They are then in [`Framebuffer::pictures`](crate::framebuffer::Framebuffer::pictures) instead of its pixels, and
    /// converting them costs nothing until the host asks for pixels. Needs [`Self::with_shared_framebuffer`].
    #[must_use]
    pub fn with_deferred_pictures(mut self) -> Self {
        self.config.deferred_pictures = true;
        self
    }

    /// Use the single-monitor geometry available once the native window opens
    /// for the first connection and subsequent reconnects. A configured monitor
    /// topology takes precedence. The scale is a percentage in the range 100–500.
    #[must_use]
    pub fn with_initial_display(mut self, width: u16, height: u16, scale_factor: u32) -> Self {
        if self.config.connector.monitor_layout.is_none() {
            if width != 0 && height != 0 {
                self.config.connector.desktop_size = ironrdp_connector::DesktopSize { width, height };
                self.config.properties.set_desktop_width(width);
                self.config.properties.set_desktop_height(height);
            }
            if (100..=500).contains(&scale_factor) {
                self.config.connector.desktop_scale_factor = scale_factor;
                self.config.properties.set_desktop_scale_factor(scale_factor);
            }
        }
        self
    }

    /// Keep an active connection when a single-monitor resize is unavailable, rejected or ignored.
    /// The viewer must fit the current framebuffer to its window until a new layout arrives.
    /// An interrupted activation still requires a reconnect because the desktop is no longer active.
    #[must_use]
    pub fn with_local_resize_fallback(mut self) -> Self {
        self.resize_fallback = ResizeFallback::ScaleLocally;
        self
    }

    /// Return a clone of the input-event sender for injecting keyboard, mouse, and clipboard
    /// events from the GUI thread.
    pub fn input_sender(&self) -> RdpInputSender {
        self.input_event_sender.clone()
    }

    /// Enables automatic reconnection after an active-session interruption.
    ///
    /// A reconnect is attempted only when the server has supplied an auto-reconnect cookie.
    /// The first attempt starts at once. While attempts fail on the network, further ones follow within
    /// a few seconds of each other for at most five minutes. `maximum_attempts` limits those that reach the server.
    /// A refused sign-in or any other answer from the server ends the session.
    /// A value of zero disables retries. Pause new input before confirming a retry:
    /// queued events for the interrupted session are discarded on confirmation.
    #[must_use]
    pub fn with_auto_reconnect(mut self, maximum_attempts: u32) -> Self {
        self.auto_reconnect_maximum_attempts = Some(maximum_attempts);
        self
    }

    /// Delivers tightly packed dirty regions ([`RdpOutputEvent::DesktopUpdate`]) instead of full
    /// [`RdpOutputEvent::Image`] snapshots.
    ///
    /// The first update for each framebuffer extent covers the full framebuffer.
    /// Every event, including [`RdpOutputEvent::DesktopUpdate`], is delivered through the same
    /// output channel used for [`RdpOutputEvent::Connected`] and all other events, so relative
    /// ordering between them is preserved.
    #[must_use]
    pub fn with_desktop_updates(mut self) -> Self {
        self.desktop_update_enabled = true;
        self
    }

    /// Reports typed server error information before attempting to queue its legacy [`RdpOutputEvent::Terminated`].
    ///
    /// The handler runs synchronously on the client task and must not block.
    /// Local closes, connection failures and disconnects without error information do not invoke it.
    /// Existing termination events and their descriptions are unchanged.
    #[must_use]
    pub fn with_server_error_info_handler(
        mut self,
        handler: Box<dyn FnMut(ironrdp_pdu::rdp::server_error_info::ErrorInfo) + Send>,
    ) -> Self {
        self.server_error_info_handler = Some(handler);
        self
    }

    pub async fn run(mut self) {
        if *self.close_receiver.borrow_and_update() {
            self.emit_user_initiated_termination();
            return;
        }

        if self.config.remote_guard_mode.is_enabled() && self.auto_reconnect_maximum_attempts.is_some() {
            let _ = self
                .output_event_sender
                .send(RdpOutputEvent::ConnectionFailure(ironrdp_connector::general_err!(
                    "remote credential guard does not support automatic reconnection"
                )))
                .await;
            return;
        }

        // ── Clipboard initialisation (compile-time gated) ─────────────────────
        //
        // On Windows the WinClipboard object must outlive the entire connection loop, so we
        // keep it alive via `_win_clipboard`; the same goes for LinuxClipboard and
        // `_linux_clipboard`. Elsewhere a StubClipboard backend is used and its ownership can be
        // released immediately after the factory is extracted.
        #[cfg(all(windows, feature = "clipboard"))]
        #[expect(
            clippy::collection_is_never_read,
            reason = "binding owns the Windows clipboard so it stays alive for the connection's lifetime"
        )]
        let _win_clipboard;
        #[cfg(all(target_os = "linux", feature = "clipboard"))]
        #[expect(
            clippy::collection_is_never_read,
            reason = "binding owns the Linux clipboard so it stays alive for the connection's lifetime"
        )]
        let mut _linux_clipboard = None;

        #[cfg(feature = "clipboard")]
        let cliprdr_factory: Option<Box<dyn CliprdrBackendFactory + Send>>;

        #[cfg(feature = "clipboard")]
        {
            let host_factory = self.cliprdr_backend_factory.take();
            match (self.config.channels.clipboard, host_factory) {
                (ClipboardType::Enable, Some(factory)) => {
                    cliprdr_factory = Some(factory);
                    #[cfg(windows)]
                    {
                        _win_clipboard = None;
                    }
                }
                (ClipboardType::Disable, _) => {
                    cliprdr_factory = None;
                    #[cfg(windows)]
                    {
                        _win_clipboard = None;
                    }
                }
                (ClipboardType::Stub, _) => {
                    use ironrdp_cliprdr_native::StubClipboard;
                    let stub = StubClipboard::new();
                    cliprdr_factory = Some(stub.backend_factory());
                    #[cfg(windows)]
                    {
                        _win_clipboard = None;
                    }
                }
                (ClipboardType::Enable, None) => {
                    #[cfg(windows)]
                    {
                        use crate::clipboard::ClientClipboardMessageProxy;
                        use ironrdp_cliprdr_native::WinClipboard;
                        match WinClipboard::with_file_transfer(
                            ClientClipboardMessageProxy::new(self.input_event_sender.clone()),
                            true,
                        ) {
                            Ok(win_cb) => {
                                cliprdr_factory = Some(win_cb.backend_factory());
                                _win_clipboard = Some(win_cb);
                            }
                            Err(e) => {
                                let _ = self
                                    .output_event_sender
                                    .send(RdpOutputEvent::ConnectionFailure(ironrdp_connector::custom_err!(
                                        "Windows clipboard initialization",
                                        e
                                    )))
                                    .await;
                                return;
                            }
                        }
                    }

                    #[cfg(target_os = "linux")]
                    {
                        use crate::clipboard::ClientClipboardMessageProxy;
                        use ironrdp_cliprdr_native::{LinuxClipboard, StubClipboard};
                        match LinuxClipboard::new(ClientClipboardMessageProxy::new(self.input_event_sender.clone())) {
                            Ok(clipboard) => {
                                cliprdr_factory = Some(clipboard.backend_factory());
                                _linux_clipboard = Some(clipboard);
                            }
                            Err(error) => {
                                // Without a desktop clipboard there is nothing to bridge, and the
                                // session is still useful, so this is not a connection failure.
                                warn!(%error, "OS clipboard unavailable; clipboard redirection is off for this session");
                                cliprdr_factory = Some(StubClipboard::new().backend_factory());
                            }
                        }
                    }

                    #[cfg(not(any(windows, target_os = "linux")))]
                    {
                        use ironrdp_cliprdr_native::StubClipboard;
                        let stub = StubClipboard::new();
                        cliprdr_factory = Some(stub.backend_factory());
                    }
                }
            }
        }

        // Resolve the per-connection cliprdr factory reference once.  `Option<&dyn …>` is `Copy`,
        // so it can be threaded into every connect attempt across reconnects.
        #[cfg(feature = "clipboard")]
        let cliprdr_factory = cliprdr_factory.map(crate::svc_transport::SharedCliprdrFactory::new);
        #[cfg(feature = "clipboard")]
        let cliprdr_factory: CliprdrFactoryRef<'_> = cliprdr_factory.as_ref();
        #[cfg(not(feature = "clipboard"))]
        let cliprdr_factory: CliprdrFactoryRef<'_> = core::marker::PhantomData;
        #[cfg(feature = "rdpdr")]
        let rdpdr_factory = self
            .rdpdr_backend_factory
            .take()
            .map(crate::svc_transport::SharedRdpdrFactory::new);
        #[cfg(feature = "rdpdr")]
        let rdpdr_factory: RdpdrFactoryRef<'_> = rdpdr_factory.as_ref();
        #[cfg(not(feature = "rdpdr"))]
        let rdpdr_factory: RdpdrFactoryRef<'_> = core::marker::PhantomData;

        // ── Connection + session loop ─────────────────────────────────────────
        let auto_reconnect_policy = self.auto_reconnect_maximum_attempts.map(AutoReconnectPolicy::new);
        let mut auto_reconnect_cookie = None;
        let mut reconnect_attempt = 0;
        let mut interruption = Interruption::starting(tokio::time::Instant::now());
        let tcp_connect_attempt_timeout = self.config.tcp_connect_attempt_timeout;
        let mut server_redirections = 0;
        // Whether a Server Redirection PDU set up the next attempt, which then goes to its target.
        let mut just_redirected = false;

        loop {
            if *self.close_receiver.borrow_and_update() {
                self.emit_user_initiated_termination();
                break;
            }

            // UNTESTED: a transport-loss retry after an RDSTLS hop starts from the first server without the target's
            // auto-reconnect cookie.
            // The target accepts an RDSTLS password once, so a retry straight to it would fail.
            // Without the cookie, a failed broker connection is not retried automatically.
            // When changing this loop, check that a retry clears the target's cookie before reconnecting.
            if !core::mem::take(&mut just_redirected) && crate::redirection::reconnect_through_broker(&mut self.config)
            {
                server_redirections = 0;
                // The cookie belongs to the target session; the first server redirects there again.
                auto_reconnect_cookie = None;
                self.input_event_sender
                    .session_status
                    .set_auto_reconnect_cookie_available(false);
            }
            // The software pointer is drawn on the session's image, so graphics are too.
            self.config.graphics_thread = self
                .framebuffer
                .clone()
                .filter(|_| !self.config.connector.pointer_software_rendering)
                .map(GraphicsThread::new);
            // Only a transport-loss retry may attach the session-bound ARC cookie. Display
            // fallback reconnects establish a new desktop session and must not reuse it.
            let reconnect_cookie = (reconnect_attempt != 0)
                .then_some(auto_reconnect_cookie.as_ref())
                .flatten();
            self.config.sign_in.reset();
            // A short attempt notices sooner that the network is back than one whose SYN waits to be sent again.
            self.config.tcp_connect_attempt_timeout = if reconnect_attempt == 0 {
                tcp_connect_attempt_timeout
            } else {
                Some(tcp_connect_attempt_timeout.map_or(RECONNECT_TCP_LIMIT, |limit| limit.min(RECONNECT_TCP_LIMIT)))
            };
            #[cfg(feature = "telemetry")]
            let connection_started = Instant::now();
            let mut link = None;
            let sign_in = self.config.sign_in.clone();
            // UNTESTED: every transport connects under the same limit and failure policy.
            // The test suite only reconnects directly, so check the others when changing how attempts end.
            let connect = async {
                match &self.config.transport {
                    Transport::Direct => {
                        Box::pin(cancelable_operation(
                            connect_direct(
                                &self.config,
                                &self.input_event_sender,
                                &self.output_event_sender,
                                cliprdr_factory,
                                rdpdr_factory,
                                reconnect_cookie,
                                &mut link,
                            ),
                            &mut self.close_receiver,
                        ))
                        .await
                    }

                    #[cfg(feature = "gateway")]
                    Transport::Gateway(gw) | Transport::GatewayRpch(gw) => {
                        let gw = gw.clone();
                        let use_rpch = matches!(&self.config.transport, Transport::GatewayRpch(_));
                        let direct_config = gw.prefer_direct.then(|| self.config.clone());
                        let gateway_connect = async {
                            if use_rpch {
                                connect_gateway_rpch(
                                    &self.config,
                                    &gw,
                                    &self.input_event_sender,
                                    &self.output_event_sender,
                                    cliprdr_factory,
                                    rdpdr_factory,
                                    reconnect_cookie,
                                )
                                .await
                            } else {
                                connect_gateway(
                                    &mut self.config,
                                    &gw,
                                    &self.input_event_sender,
                                    &self.output_event_sender,
                                    cliprdr_factory,
                                    rdpdr_factory,
                                    reconnect_cookie,
                                )
                                .await
                            }
                        };
                        if let Some(direct_config) = &direct_config {
                            Box::pin(connect_preferring_direct(
                                &mut self.close_receiver,
                                connect_direct(
                                    direct_config,
                                    &self.input_event_sender,
                                    &self.output_event_sender,
                                    cliprdr_factory,
                                    rdpdr_factory,
                                    reconnect_cookie,
                                    // The gateway may still replace this connection.
                                    &mut None,
                                ),
                                // The gateway would submit the refused credentials again, and its own failure would
                                // hide the refusal from the policy below.
                                |error| {
                                    reconnect_attempt == 0
                                        || !sign_in.started()
                                        || AttemptFailure::of(error, true) != AttemptFailure::Final
                                },
                                || gateway_connect,
                            ))
                            .await
                        } else {
                            Box::pin(cancelable_operation(gateway_connect, &mut self.close_receiver)).await
                        }
                    }

                    Transport::RDCleanPath(rdcp) => {
                        Box::pin(cancelable_operation(
                            connect_rdcleanpath_transport(
                                &self.config,
                                rdcp,
                                &self.input_event_sender,
                                &self.output_event_sender,
                                cliprdr_factory,
                                rdpdr_factory,
                                reconnect_cookie,
                            ),
                            &mut self.close_receiver,
                        ))
                        .await
                    }

                    #[cfg(windows)]
                    Transport::NamedPipe { path } => {
                        Box::pin(cancelable_operation(
                            connect_named_pipe(
                                &self.config,
                                path,
                                &self.input_event_sender,
                                &self.output_event_sender,
                                cliprdr_factory,
                                rdpdr_factory,
                                reconnect_cookie,
                            ),
                            &mut self.close_receiver,
                        ))
                        .await
                    }

                    #[cfg(windows)]
                    Transport::HvSocket { service_id } => {
                        Box::pin(cancelable_operation(
                            connect_hvsocket(
                                &self.config,
                                service_id,
                                &self.input_event_sender,
                                &self.output_event_sender,
                                cliprdr_factory,
                                rdpdr_factory,
                                reconnect_cookie,
                            ),
                            &mut self.close_receiver,
                        ))
                        .await
                    }
                }
            };
            let connect_result = if reconnect_attempt == 0 {
                connect.await
            } else {
                within_attempt_limit(&sign_in, connect).await
            };
            let (connection_outcome, framed, udp_tunnel) = match connect_result {
                Some(Ok(result)) => result,
                Some(Err(error)) => {
                    let failure = AttemptFailure::of(&error, sign_in.started());
                    if failure != AttemptFailure::Final
                        && self
                            .try_auto_reconnect(
                                auto_reconnect_policy,
                                &mut reconnect_attempt,
                                &mut interruption,
                                failure,
                                auto_reconnect_cookie.as_ref(),
                            )
                            .await
                    {
                        debug!(%error, "Reconnecting again after a network failure");
                        continue;
                    }
                    if !self.send_output_event(RdpOutputEvent::ConnectionFailure(error)).await {
                        self.emit_user_initiated_termination();
                    }
                    break;
                }
                None => {
                    self.emit_user_initiated_termination();
                    break;
                }
            };

            // The cookie stays until the server replaces or rejects it: the connection can be interrupted again before
            // the Save Session Info PDU that carries the next one.
            let connection_result = match connection_outcome {
                ConnectionOutcome::Connected(connection_result) => connection_result,
                ConnectionOutcome::Redirected(redirection) => {
                    // The redirecting server is done with this connection.
                    drop((framed, udp_tunnel, link));
                    match self
                        .follow_server_redirection(&redirection, &mut server_redirections)
                        .await
                    {
                        Ok(true) => {
                            // The target is a new connection, not a resumption of the redirecting one.
                            just_redirected = true;
                            auto_reconnect_cookie = None;
                            self.input_event_sender
                                .session_status
                                .set_auto_reconnect_cookie_available(false);
                            reconnect_attempt = 0;
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            if !self.send_output_event(RdpOutputEvent::ConnectionFailure(error)).await {
                                self.emit_user_initiated_termination();
                            }
                        }
                    }
                    break;
                }
            };
            let connection_established_at = tokio::time::Instant::now();
            let reconnected = reconnect_attempt != 0;

            if !self
                .send_output_event(RdpOutputEvent::Authentication {
                    certificate: !connection_result.selected_protocol.is_standard_rdp_security(),
                    kerberos: connection_result.kerberos_authenticated,
                })
                .await
            {
                self.emit_user_initiated_termination();
                break;
            }

            if !send_connect_time_network_characteristics(
                &self.output_event_sender,
                connection_result.network_characteristics,
                &mut self.close_receiver,
            )
            .await
            {
                self.emit_user_initiated_termination();
                break;
            }

            if !self
                .send_output_event(RdpOutputEvent::ServerInputFlags(connection_result.input_flags))
                .await
            {
                self.emit_user_initiated_termination();
                break;
            }
            if !self
                .send_output_event(RdpOutputEvent::DesktopSize(connection_result.desktop_size))
                .await
            {
                self.emit_user_initiated_termination();
                break;
            }
            if reconnect_attempt == 0 {
                if let Some(monitor_layout) = connection_result.monitor_layout.as_ref()
                    && !self
                        .send_output_event(RdpOutputEvent::MonitorLayout(monitor_layout.monitors.clone()))
                        .await
                {
                    self.emit_user_initiated_termination();
                    break;
                }
                if !self.send_output_event(RdpOutputEvent::Connected).await {
                    self.emit_user_initiated_termination();
                    break;
                }
            }

            let input_keepalive_interval =
                match (self.config.input_keepalive_interval, self.config.fake_events_interval) {
                    (Some(input_keepalive), Some(fake_events)) => Some(input_keepalive.min(fake_events)),
                    (input_keepalive, fake_events) => input_keepalive.or(fake_events),
                };
            let outcome = Box::pin(active_session(
                framed,
                connection_result,
                udp_tunnel,
                link.filter(|_| auto_reconnect_policy.is_some_and(|policy| 0 < policy.maximum_attempts)),
                self.config.rail_initial_execute.clone(),
                &self.output_event_sender,
                self.framebuffer.as_ref(),
                self.config.graphics_thread.as_ref(),
                self.desktop_update_enabled,
                self.resize_fallback,
                &mut self.input_event_receiver,
                &mut self.clipboard_event_receiver,
                &mut self.close_receiver,
                &mut self.graceful_close_receiver,
                self.config.input_send_interval,
                input_keepalive_interval,
                &mut auto_reconnect_cookie,
                &mut reconnect_attempt,
                &self.input_event_sender,
                #[cfg(feature = "telemetry")]
                connection_started,
            ))
            .await;
            // An iteration that ends the session, by terminating or failing, exits before the session loop delivers
            // the events dynamic channel handlers raised during it. A closed output channel leaves nobody to tell.
            let _ = self.output_event_sender.send_deferred(&mut self.close_receiver).await;
            match outcome {
                Ok(RdpControlFlow::ReconnectWithNewSize {
                    width,
                    height,
                    monitor_layout,
                    reason,
                }) => {
                    if !self
                        .send_output_event(RdpOutputEvent::DisplayResizeFallback(reason))
                        .await
                    {
                        self.emit_user_initiated_termination();
                        break;
                    }
                    // A resize fallback intentionally establishes a new session, not an
                    // automatic reconnection to the old one.
                    auto_reconnect_cookie = None;
                    self.input_event_sender
                        .session_status
                        .set_auto_reconnect_cookie_available(false);
                    reconnect_attempt = 0;
                    self.config.connector.desktop_size.width = width;
                    self.config.connector.desktop_size.height = height;
                    // A plain resize keeps advertising a single configured monitor, resized; several
                    // configured monitors no longer describe the new desktop and are dropped.
                    self.config.connector.monitor_layout = monitor_layout.or_else(|| {
                        self.config
                            .connector
                            .monitor_layout
                            .as_ref()
                            .filter(|monitor_layout| monitor_layout.monitors.len() == 1)
                            .map(|_| ClientMonitorData {
                                monitors: vec![Monitor {
                                    left: 0,
                                    top: 0,
                                    right: i32::from(width).saturating_sub(1),
                                    bottom: i32::from(height).saturating_sub(1),
                                    flags: MonitorFlags::PRIMARY,
                                }],
                            })
                    });
                    // The extended monitor data described the previous monitors.
                    self.config.connector.monitor_extended_layout = None;

                    let cooldown_remaining =
                        RESIZE_FALLBACK_RECONNECT_COOLDOWN.saturating_sub(connection_established_at.elapsed());
                    if !cooldown_remaining.is_zero()
                        && cancelable_operation(tokio::time::sleep(cooldown_remaining), &mut self.close_receiver)
                            .await
                            .is_none()
                    {
                        self.emit_user_initiated_termination();
                        break;
                    }
                }
                Ok(RdpControlFlow::TerminatedGracefully(reason)) => {
                    if !self.send_output_event(RdpOutputEvent::Terminated(Ok(reason))).await {
                        self.emit_user_initiated_termination();
                    }
                    break;
                }
                Ok(RdpControlFlow::ServerErrorInfo { reason, error_info }) => {
                    if let Some(handler) = self.server_error_info_handler.as_mut() {
                        handler(error_info);
                    }
                    if !self.send_output_event(RdpOutputEvent::Terminated(Ok(reason))).await {
                        self.emit_user_initiated_termination();
                    }
                    break;
                }
                Ok(RdpControlFlow::ServerRedirection(redirection)) => {
                    match self
                        .follow_server_redirection(&redirection, &mut server_redirections)
                        .await
                    {
                        Ok(true) => {
                            just_redirected = true;
                            auto_reconnect_cookie = None;
                            self.input_event_sender
                                .session_status
                                .set_auto_reconnect_cookie_available(false);
                            reconnect_attempt = 0;
                        }
                        Ok(false) => break,
                        Err(error) => {
                            let error = ironrdp_session::custom_err!("server redirection", error);
                            if !self.send_output_event(RdpOutputEvent::Terminated(Err(error))).await {
                                self.emit_user_initiated_termination();
                            }
                            break;
                        }
                    }
                }
                Ok(RdpControlFlow::TransportFailure(error)) => {
                    // The UDP tunnel can close before the TCP disconnect reply.
                    // A local close owns this teardown, including races with retries.
                    if *self.graceful_close_receiver.borrow() || *self.close_receiver.borrow() {
                        self.emit_user_initiated_termination();
                        break;
                    }
                    // A client that took the session over may do so without the server saying why this one was dropped.
                    // Taking it straight back would have the two clients drop each other forever.
                    let short_lived = reconnected && connection_established_at.elapsed() < TAKEOVER_WINDOW;
                    let taken_back = short_lived && closed_by_server(&error);
                    // Whatever else ends such a connection belongs to the same interruption, which keeps its time limit.
                    if reconnect_attempt == 0 && !short_lived {
                        interruption = Interruption::starting(tokio::time::Instant::now());
                    }
                    let error = match transport_failure_end(error) {
                        Ok(error) => {
                            if !taken_back
                                && self
                                    .try_auto_reconnect(
                                        auto_reconnect_policy,
                                        &mut reconnect_attempt,
                                        &mut interruption,
                                        AttemptFailure::Answered,
                                        auto_reconnect_cookie.as_ref(),
                                    )
                                    .await
                            {
                                continue;
                            }
                            error
                        }
                        Err(error) => error,
                    };
                    if !self.send_output_event(RdpOutputEvent::Terminated(Err(error))).await {
                        self.emit_user_initiated_termination();
                    }
                    break;
                }
                Err(e) => {
                    if !self.send_output_event(RdpOutputEvent::Terminated(Err(e))).await {
                        self.emit_user_initiated_termination();
                    }

                    break;
                }
            }
        }
    }

    /// Prepares the next connection attempt for the target of a Server Redirection PDU.
    ///
    /// Returns `Ok(false)` when the output channel closed, which ends the client.
    async fn follow_server_redirection(
        &mut self,
        redirection: &ServerRedirectionPdu,
        server_redirections: &mut u32,
    ) -> ConnectorResult<bool> {
        if crate::redirection::MAX_SERVER_REDIRECTIONS <= *server_redirections {
            return Err(ironrdp_connector::reason_err!(
                "Redirect",
                "the server redirected the connection more than {} times",
                crate::redirection::MAX_SERVER_REDIRECTIONS
            ));
        }
        *server_redirections += 1;

        let target = crate::redirection::apply_server_redirection(&mut self.config, redirection)?;

        if !self
            .send_output_event(RdpOutputEvent::ServerRedirected { target })
            .await
        {
            self.emit_user_initiated_termination();
            return Ok(false);
        }
        Ok(true)
    }

    async fn send_output_event(&mut self, event: RdpOutputEvent) -> bool {
        send_cancellable_output_event(&self.output_event_sender, event, &mut self.close_receiver)
            .await
            .unwrap_or(false)
    }

    async fn try_auto_reconnect(
        &mut self,
        policy: Option<AutoReconnectPolicy>,
        reconnect_attempt: &mut u32,
        interruption: &mut Interruption,
        failure: AttemptFailure,
        cookie: Option<&ServerAutoReconnect>,
    ) -> bool {
        if *self.graceful_close_receiver.borrow() || *self.close_receiver.borrow() {
            return false;
        }
        let Some(policy) = policy else {
            return false;
        };
        // An attempt that never reached the server leaves the caller's limit alone.
        let counted = reconnect_attempt.saturating_sub(u32::from(failure == AttemptFailure::Unreachable));
        let Some(attempt) = policy.next_attempt(counted, cookie.is_some()) else {
            return false;
        };
        let Some(start) = interruption.next_start(tokio::time::Instant::now()) else {
            return false;
        };

        *reconnect_attempt = attempt;
        let confirmed = self
            .confirm_auto_reconnect(attempt, policy.maximum_attempts, start)
            .await;
        interruption.last_attempt = tokio::time::Instant::now();
        confirmed
    }

    async fn confirm_auto_reconnect(
        &mut self,
        attempt: u32,
        maximum_attempts: u32,
        start: tokio::time::Instant,
    ) -> bool {
        let (response, receiver) = oneshot::channel();
        if !self
            .send_output_event(RdpOutputEvent::AutoReconnecting {
                disconnect_reason: 0,
                attempt,
                maximum_attempts,
                response,
            })
            .await
        {
            return false;
        }

        let decision = cancelable_operation(
            tokio::time::timeout(Duration::from_secs(30), receiver),
            &mut self.close_receiver,
        )
        .await;
        if !matches!(decision, Some(Ok(Ok(AutoReconnectDecision::Continue)))) {
            return false;
        }

        // The previous connection's input and virtual-channel transactions
        // belong to its own desktop and channel IDs. In particular, never
        // replay a queued click or keystroke over a fresh login screen.
        if !discard_interrupted_input(&mut self.input_event_receiver) {
            return false;
        }
        for _ in 0..self.clipboard_event_receiver.len() {
            if self.clipboard_event_receiver.try_recv().is_err() {
                break;
            }
        }

        // A close during the wait is handled by the connection loop before
        // another connection attempt starts.
        cancelable_operation(tokio::time::sleep_until(start), &mut self.close_receiver)
            .await
            .is_some()
            && !*self.graceful_close_receiver.borrow()
    }

    fn emit_user_initiated_termination(&self) {
        let _ = self
            .output_event_sender
            .try_send(RdpOutputEvent::Terminated(Ok(GracefulDisconnectReason::UserInitiated)));
    }
}

// Take a snapshot so a concurrent producer cannot keep this loop alive.
fn discard_interrupted_input(receiver: &mut mpsc::Receiver<RdpInputEvent>) -> bool {
    for _ in 0..receiver.len() {
        match receiver.try_recv() {
            Ok(RdpInputEvent::Close) => return false,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AutoReconnectPolicy {
    maximum_attempts: u32,
}

impl AutoReconnectPolicy {
    const fn new(maximum_attempts: u32) -> Self {
        Self { maximum_attempts }
    }

    const fn next_attempt(self, previous_attempt: u32, has_cookie: bool) -> Option<u32> {
        if has_cookie && previous_attempt < self.maximum_attempts {
            Some(previous_attempt + 1)
        } else {
            None
        }
    }
}

/// How long an interrupted session keeps trying to come back.
const AUTO_RECONNECT_WINDOW: Duration = Duration::from_secs(300);

/// How long one reconnection attempt may take, from resolving the host name to the finished connection.
const RECONNECT_ATTEMPT_LIMIT: Duration = Duration::from_secs(20);

/// How long a reconnection attempt waits for each address to accept the TCP connection.
const RECONNECT_TCP_LIMIT: Duration = Duration::from_secs(4);

/// A server that closes a connection this soon after it reconnected has probably given the session to another client.
const TAKEOVER_WINDOW: Duration = Duration::from_secs(10);

/// Paces the attempts to reconnect one interrupted session.
#[derive(Clone, Copy, Debug)]
struct Interruption {
    since: tokio::time::Instant,
    last_attempt: tokio::time::Instant,
    attempts: u32,
}

impl Interruption {
    const fn starting(now: tokio::time::Instant) -> Self {
        Self {
            since: now,
            last_attempt: now,
            attempts: 0,
        }
    }

    /// When the next attempt may start, or `None` once the session has been away for too long.
    ///
    /// The first attempt starts at once, because many interruptions end only the connection.
    /// Later ones keep their distance from the start of the one before, so an attempt that took long to fail is
    /// followed directly by the next.
    fn next_start(&mut self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        let interval = match self.attempts {
            0 => Duration::ZERO,
            1 => Duration::from_millis(500),
            2 => Duration::from_secs(1),
            _ => Duration::from_secs(2),
        };
        self.attempts = self.attempts.saturating_add(1);
        (now.duration_since(self.since) < AUTO_RECONNECT_WINDOW).then_some(self.last_attempt + interval)
    }
}

/// Whether the current connection attempt has presented credentials, to the server or to a gateway.
#[derive(Clone, Debug, Default)]
pub(crate) struct SignIn(Arc<AtomicBool>);

impl SignIn {
    fn reset(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    fn start(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn started(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Ends a reconnection attempt that takes longer than [`RECONNECT_ATTEMPT_LIMIT`] to get to the sign-in.
///
/// The sign-in itself is not limited: it may wait for a domain controller or for the user to approve it on a phone.
async fn within_attempt_limit<T>(
    sign_in: &SignIn,
    attempt: impl Future<Output = Option<ConnectorResult<T>>>,
) -> Option<ConnectorResult<T>> {
    let limit = async {
        tokio::time::sleep(RECONNECT_ATTEMPT_LIMIT).await;
        if sign_in.started() {
            core::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        result = attempt => result,
        () = limit => Some(Err(ironrdp_connector::custom_err!(
            "reconnect",
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the attempt did not get to the sign-in within {RECONNECT_ATTEMPT_LIMIT:?}")
            )
        ))),
    }
}

/// What the failure of a reconnection attempt says about the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttemptFailure {
    /// The network failed before the server could answer.
    Unreachable,
    /// The server was there, but the connection failed before the sign-in.
    Answered,
    /// Another attempt could do harm or cannot help.
    Final,
}

impl AttemptFailure {
    /// Classifies `error`, raised by an attempt whose sign-in had `signing_in` started.
    ///
    /// Only the network failing allows another attempt.
    /// Repeating a refused sign-in can lock the account, and servers can refuse one by closing the connection, or take
    /// longer to refuse it than anyone waits.
    /// So once credentials were presented, only an error that the operating system itself reports for a lost network
    /// qualifies.
    fn of(error: &(dyn core::error::Error + 'static), signing_in: bool) -> Self {
        let chain = || core::iter::successors(Some(error), |error| error.source());
        let Some(error) = chain().find_map(|error| error.downcast_ref::<io::Error>()) else {
            let timed_out = chain().any(|error| error.is::<ConnectionTimeout>());
            return if timed_out && !signing_in {
                Self::Answered
            } else {
                Self::Final
            };
        };
        match error.kind() {
            io::ErrorKind::TimedOut if signing_in && error.raw_os_error().is_none() => Self::Final,
            io::ErrorKind::TimedOut
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable => Self::Unreachable,
            io::ErrorKind::ConnectionRefused => Self::Answered,
            kind if is_closed_by_peer(kind)
                && !signing_in
                && matches!(ReadFailure::of(error), ReadFailure::Transport) =>
            {
                Self::Answered
            }
            _ => Self::Final,
        }
    }
}

/// Whether the first I/O error in the chain of `error` is the operating system giving up on the network.
fn network_lost(error: &(dyn core::error::Error + 'static)) -> bool {
    core::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref::<io::Error>())
        .is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkDown
            )
        })
}

/// Whether the first I/O error in the chain of `error` is the server closing the connection.
fn closed_by_server(error: &(dyn core::error::Error + 'static)) -> bool {
    core::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref::<io::Error>())
        .is_some_and(|error| is_closed_by_peer(error.kind()))
}

fn is_closed_by_peer(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

/// Why reading from the server failed, which decides how the session ends.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReadFailure {
    /// The transport failed, so the session reconnects when it can.
    Transport,
    /// The calling service ended the DirectStream session.
    ///
    /// Windows App does not reconnect it, and ends the connection with the mapped disconnect reason; see
    /// [When the connection fails].
    ///
    /// [When the connection fails]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-directstream/PROTOCOL.md#when-the-connection-fails
    #[cfg(feature = "avd-directstream")]
    Terminated(ironrdp_directstream_tokio::SessionTerminated),
    /// The server sent something the client cannot decode.
    Protocol,
}

impl ReadFailure {
    pub(crate) fn of(error: &io::Error) -> Self {
        let Some(source) = error.get_ref() else {
            return Self::Transport;
        };
        #[cfg(feature = "avd-directstream")]
        if let Some(terminated) = ironrdp_directstream_tokio::SessionTerminated::from_io_error(error) {
            return Self::Terminated(terminated);
        }
        if source.is::<ironrdp_core::DecodeError>() {
            Self::Protocol
        } else {
            Self::Transport
        }
    }

    /// The failure of the first I/O error in the chain of `error`; without one, the failure is the protocol's.
    pub(crate) fn in_chain(error: &(dyn core::error::Error + 'static)) -> Self {
        let mut source = Some(error);
        while let Some(error) = source {
            if let Some(error) = error.downcast_ref::<io::Error>() {
                return Self::of(error);
            }
            source = error.source();
        }
        Self::Protocol
    }

    /// The error the session ends with after `error`, raised while it did `context`.
    ///
    /// It is `Ok` when the session reconnects, if it can.
    pub(crate) fn end<E>(self, context: &'static str, error: E) -> Result<SessionError, SessionError>
    where
        E: core::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::Transport => Ok(ironrdp_session::custom_err!(context, error)),
            #[cfg(feature = "avd-directstream")]
            Self::Terminated(terminated) => Err(ironrdp_session::custom_err!("DirectStream session", terminated)),
            Self::Protocol => Err(ironrdp_session::custom_err!(context, error)),
        }
    }
}

/// The error the session ends with after a transport failure `error`, such as a failed write: `Ok` when it reconnects,
/// if it can.
///
/// A write fails like a read once the calling service ended the DirectStream session, and then ends the session with
/// the termination as its source, without reconnecting.
pub(crate) fn transport_failure_end(error: SessionError) -> Result<SessionError, SessionError> {
    #[cfg(feature = "avd-directstream")]
    if let ReadFailure::Terminated(terminated) = ReadFailure::in_chain(&error) {
        return Err(ironrdp_session::custom_err!("DirectStream session", terminated));
    }
    Ok(error)
}

async fn cancelable_operation<T>(
    operation: impl Future<Output = T>,
    close_receiver: &mut watch::Receiver<bool>,
) -> Option<T> {
    if *close_receiver.borrow_and_update() {
        return None;
    }

    tokio::select! {
        biased;
        _ = close_receiver.changed() => None,
        result = operation => Some(result),
    }
}

/// Disconnect reason Windows App reports when its overall connection timer fires.
pub const CONNECTION_TIMEOUT_DISCONNECT_REASON: u32 = 264;

/// A connection did not complete within the connection timeout of its transport connecting.
///
/// Windows App disconnects with [`CONNECTION_TIMEOUT_DISCONNECT_REASON`]; the client fails the connection with a
/// `connection timeout` error whose source is this error.
/// See [Overall connection timeout] in `PROTOCOL.md`.
///
/// [Overall connection timeout]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-client/PROTOCOL.md#overall-connection-timeout
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionTimeout {
    timeout: Duration,
    step: ConnectStep,
}

impl ConnectionTimeout {
    /// The disconnect reason Windows App reports, [`CONNECTION_TIMEOUT_DISCONNECT_REASON`].
    pub fn disconnect_reason(&self) -> u32 {
        CONNECTION_TIMEOUT_DISCONNECT_REASON
    }

    /// The timeout that elapsed.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl core::fmt::Display for ConnectionTimeout {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "connection timeout of {:?} elapsed during {} (disconnect reason {})",
            self.timeout, self.step, CONNECTION_TIMEOUT_DISCONNECT_REASON
        )
    }
}

impl core::error::Error for ConnectionTimeout {}

/// A step of the connection sequence that runs after the transport is connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectStep {
    #[cfg(feature = "dsgfx")]
    DirectStreamGraphics,
    Negotiation,
    #[cfg(feature = "vmconnect")]
    Preconnection,
    TlsUpgrade,
    #[cfg(feature = "entra-auth")]
    EntraAuthentication,
    RdCleanPathHandshake,
    Finalization,
}

impl ConnectStep {
    fn presents_credentials(self) -> bool {
        match self {
            #[cfg(feature = "entra-auth")]
            Self::EntraAuthentication => true,
            Self::RdCleanPathHandshake | Self::Finalization => true,
            _ => false,
        }
    }
}

impl core::fmt::Display for ConnectStep {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            #[cfg(feature = "dsgfx")]
            Self::DirectStreamGraphics => "the DirectStream graphics setup",
            Self::Negotiation => "the X.224 negotiation",
            #[cfg(feature = "vmconnect")]
            Self::Preconnection => "the preconnection blob",
            Self::TlsUpgrade => "the TLS upgrade",
            #[cfg(feature = "entra-auth")]
            Self::EntraAuthentication => "the Microsoft Entra authentication",
            Self::RdCleanPathHandshake => "the RDCleanPath handshake",
            Self::Finalization => "CredSSP or the connection finalization",
        })
    }
}

/// The overall connection timeout of one connection, started once its transport connected.
///
/// Windows App likewise arms its overall connection timer when a transport connects, and cancels it when the
/// connection completes or its transport disconnects.
/// Each connection sequence takes the timer its caller started and bounds its own steps with it, so a connection that
/// times out fails like any other, and a fallback to another transport starts a timer of its own.
// UNTESTED: that a fallback after a timeout from a direct attempt to the gateway gets a timer of its own; the suite has
// no gateway server.
// UNTESTED: that a vmconnect handshake over a DirectStream data channel runs under the timer that bounded the graphics
// setup; the suite connects no client over DirectStream.
// When adding a transport, start its timer once it connects and pass it on.
pub(crate) struct ConnectionTimer {
    timeout: Duration,
    /// `None` when the timeout is too large to add to the clock, so it never elapses.
    deadline: Option<tokio::time::Instant>,
    step: core::cell::Cell<ConnectStep>,
    sign_in: SignIn,
}

impl ConnectionTimer {
    /// Starts the timeout of `config` now, for a connection whose transport has just connected and that begins with
    /// `first_step`.
    pub(crate) fn start(config: &Config, first_step: ConnectStep) -> Self {
        let timeout = config.connection_timeout;
        let timer = Self {
            timeout,
            deadline: tokio::time::Instant::now().checked_add(timeout),
            step: core::cell::Cell::new(first_step),
            sign_in: config.sign_in.clone(),
        };
        timer.enter(first_step);
        timer
    }

    /// Records that the connection has moved on to `step`, which a timeout names.
    pub(crate) fn enter(&self, step: ConnectStep) {
        self.step.set(step);
        if step.presents_credentials() {
            self.sign_in.start();
        }
    }

    /// Runs `steps`, failing them once the timeout has elapsed since the timer started.
    ///
    /// See [Overall connection timeout] in `PROTOCOL.md` for the span this covers.
    ///
    /// [Overall connection timeout]: https://github.com/Devolutions/IronRDP/blob/master/crates/ironrdp-client/PROTOCOL.md#overall-connection-timeout
    pub(crate) async fn bound<T>(&self, steps: impl Future<Output = ConnectorResult<T>>) -> ConnectorResult<T> {
        let Some(deadline) = self.deadline else {
            return steps.await;
        };
        tokio::time::timeout_at(deadline, steps).await.unwrap_or_else(|_| {
            let (timeout, step) = (self.timeout, self.step.get());
            Err(ironrdp_connector::reason_err!(
                "connection timeout",
                "the connection did not complete within {timeout:?} of its transport connecting; {step} was still running"
            )
            .with_source(ConnectionTimeout { timeout, step }))
        })
    }
}

/// Detect-mode connection: try a direct RDP connection, then the gateway.
///
/// Returns `None` if the session is cancelled before a connection result is
/// produced. A cancelled direct attempt does not start the gateway, and neither
/// does one whose error `may_fall_back` declines.
#[doc(hidden)]
pub async fn connect_preferring_direct<T, E, GFut>(
    close_receiver: &mut watch::Receiver<bool>,
    connect_direct: impl Future<Output = Result<T, E>>,
    may_fall_back: impl FnOnce(&E) -> bool,
    connect_gateway: impl FnOnce() -> GFut,
) -> Option<Result<T, E>>
where
    E: core::fmt::Display,
    GFut: Future<Output = Result<T, E>>,
{
    match Box::pin(cancelable_operation(connect_direct, close_receiver)).await {
        Some(Ok(result)) => Some(Ok(result)),
        Some(Err(direct_error)) if !may_fall_back(&direct_error) => Some(Err(direct_error)),
        Some(Err(direct_error)) => {
            info!(
                error = %direct_error,
                "Direct connection failed; falling back to RD Gateway"
            );
            Box::pin(cancelable_operation(connect_gateway(), close_receiver)).await
        }
        None => None,
    }
}

async fn send_cancellable_output_event(
    output_event_sender: &crate::output_channel::OutputEventSender,
    event: RdpOutputEvent,
    close_receiver: &mut watch::Receiver<bool>,
) -> Result<bool, mpsc::error::SendError<RdpOutputEvent>> {
    output_event_sender.send_cancellable(event, close_receiver).await
}

/// Reports a monitor layout dropped because it does not fit the server's Display Control capabilities.
///
/// Returns `false` when the output channel is closed and the session must end.
async fn report_rejected_monitor_layout(
    output_event_sender: &crate::output_channel::OutputEventSender,
    close_receiver: &mut watch::Receiver<bool>,
    error: &SessionError,
) -> SessionResult<bool> {
    warn!(%error, "Dropping a monitor layout the server cannot accept");
    send_active_output_event(
        output_event_sender,
        RdpOutputEvent::MonitorLayoutRejected,
        close_receiver,
    )
    .await
}

async fn send_active_output_event(
    output_event_sender: &crate::output_channel::OutputEventSender,
    event: RdpOutputEvent,
    close_receiver: &mut watch::Receiver<bool>,
) -> SessionResult<bool> {
    send_cancellable_output_event(output_event_sender, event, close_receiver)
        .await
        .map_err(|error| ironrdp_session::custom_err!("output_event_sender", error))
}

async fn send_connect_time_network_characteristics(
    output_event_sender: &crate::output_channel::OutputEventSender,
    network: Option<ironrdp_connector::NetworkCharacteristics>,
    close_receiver: &mut watch::Receiver<bool>,
) -> bool {
    let Some(network) = network else {
        return true;
    };

    send_cancellable_output_event(
        output_event_sender,
        RdpOutputEvent::NetworkCharacteristics {
            base_rtt_ms: network.base_rtt_ms,
            bandwidth_kbps: network.bandwidth_kbps,
            average_rtt_ms: network.average_rtt_ms,
        },
        close_receiver,
    )
    .await
    .unwrap_or(false)
}

#[cfg(feature = "__test")]
pub(crate) async fn __test_send_connect_time_network_characteristics(
    output_event_sender: &crate::output_channel::OutputEventSender,
    network: ironrdp_connector::NetworkCharacteristics,
    close_receiver: &mut watch::Receiver<bool>,
) -> bool {
    send_connect_time_network_characteristics(output_event_sender, Some(network), close_receiver).await
}

// ── Connector builder ─────────────────────────────────────────────────────────

/// Reference to the cliprdr backend factory threaded into the connect helpers.
///
/// Collapses to a zero-sized placeholder when the `clipboard` feature is disabled, so the
/// connect-helper signatures don't need `#[cfg]` on this parameter.
#[cfg(feature = "clipboard")]
pub(crate) type CliprdrFactoryRef<'a> = Option<&'a crate::svc_transport::SharedCliprdrFactory>;
#[cfg(not(feature = "clipboard"))]
pub(crate) type CliprdrFactoryRef<'a> = core::marker::PhantomData<&'a ()>;
#[cfg(feature = "rdpdr")]
pub(crate) type RdpdrFactoryRef<'a> = Option<&'a crate::svc_transport::SharedRdpdrFactory>;
#[cfg(not(feature = "rdpdr"))]
pub(crate) type RdpdrFactoryRef<'a> = core::marker::PhantomData<&'a ()>;

/// RDPDR device classes permitted on one connection after any gateway policy.
#[cfg(feature = "rdpdr")]
#[derive(Clone, Copy, Debug)]
struct RdpdrDevicePolicy {
    drives: bool,
    printers: bool,
    ports: bool,
}
#[cfg(not(feature = "rdpdr"))]
#[derive(Clone, Copy, Debug)]
struct RdpdrDevicePolicy;

impl RdpdrDevicePolicy {
    #[cfg(feature = "rdpdr")]
    const ALLOW_ALL: Self = Self {
        drives: true,
        printers: true,
        ports: true,
    };
    #[cfg(not(feature = "rdpdr"))]
    const ALLOW_ALL: Self = Self;

    /// Narrows the policy by the drive denial of a Windows 365 Switch launch, which the RDPDR configuration cannot
    /// express for the drives the backend factory supplies or connects later.
    #[cfg(all(feature = "rdpdr", feature = "w365"))]
    fn restricted_by(self, config: &Config) -> Self {
        Self {
            drives: self.drives && crate::cloud_pc_policy::allows_drives(config.applied_cloud_pc_policy),
            ..self
        }
    }
}

#[cfg(all(
    feature = "gateway",
    any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp")
))]
const HTTP_TUNNEL_REDIR_DISABLE_ALL: u32 = 0x4000_0000;
#[cfg(all(feature = "gateway", feature = "rdpdr"))]
const HTTP_TUNNEL_REDIR_DISABLE_DRIVE: u32 = 0x0000_0001;
#[cfg(all(feature = "gateway", feature = "rdpdr"))]
const HTTP_TUNNEL_REDIR_DISABLE_PRINTER: u32 = 0x0000_0002;
#[cfg(all(feature = "gateway", feature = "rdpdr"))]
const HTTP_TUNNEL_REDIR_DISABLE_PORT: u32 = 0x0000_0004;
#[cfg(all(feature = "gateway", feature = "clipboard"))]
const HTTP_TUNNEL_REDIR_DISABLE_CLIPBOARD: u32 = 0x0000_0008;
/// MS-TSGU `HTTP_TUNNEL_REDIR_DISABLE_PNP`, which governs MS-RDPEPNP and RemoteFX USB redirection.
#[cfg(all(feature = "gateway", any(feature = "usb", feature = "pnp")))]
const HTTP_TUNNEL_REDIR_DISABLE_PNP: u32 = 0x0000_0010;

#[cfg(all(
    feature = "gateway",
    any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp")
))]
#[derive(Clone, Copy)]
struct GatewayRedirectionPolicy {
    flags: Option<u32>,
}

#[cfg(all(
    feature = "gateway",
    any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp")
))]
impl GatewayRedirectionPolicy {
    fn from_flags(flags: Option<u32>) -> Self {
        Self { flags }
    }

    fn from_rpch_flags(flags: ironrdp_mstsgu::GwRpchRedirectionFlags) -> Self {
        if flags.enable_all {
            return Self::from_flags(None);
        }
        let mut mapped_flags = 0;
        if flags.disable_all {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_ALL;
        }
        #[cfg(feature = "rdpdr")]
        if flags.drive_disabled {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_DRIVE;
        }
        #[cfg(feature = "rdpdr")]
        if flags.printer_disabled {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_PRINTER;
        }
        #[cfg(feature = "rdpdr")]
        if flags.port_disabled {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_PORT;
        }
        #[cfg(feature = "clipboard")]
        if flags.clipboard_disabled {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_CLIPBOARD;
        }
        #[cfg(any(feature = "usb", feature = "pnp"))]
        if flags.pnp_disabled {
            mapped_flags |= HTTP_TUNNEL_REDIR_DISABLE_PNP;
        }
        Self::from_flags(Some(mapped_flags))
    }

    #[cfg(feature = "clipboard")]
    fn disables_clipboard(self) -> bool {
        self.disables(HTTP_TUNNEL_REDIR_DISABLE_CLIPBOARD)
    }

    #[cfg(feature = "rdpdr")]
    fn disables_drive(self) -> bool {
        self.disables(HTTP_TUNNEL_REDIR_DISABLE_DRIVE)
    }

    #[cfg(feature = "rdpdr")]
    fn disables_printer(self) -> bool {
        self.disables(HTTP_TUNNEL_REDIR_DISABLE_PRINTER)
    }

    #[cfg(feature = "rdpdr")]
    fn disables_port(self) -> bool {
        self.disables(HTTP_TUNNEL_REDIR_DISABLE_PORT)
    }

    #[cfg(any(feature = "usb", feature = "pnp"))]
    fn disables_pnp(self) -> bool {
        self.disables(HTTP_TUNNEL_REDIR_DISABLE_PNP)
    }

    #[cfg(any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp"))]
    fn flags(self) -> Option<u32> {
        self.flags
    }

    #[cfg(any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp"))]
    fn disables_all(self) -> bool {
        self.flags
            .is_some_and(|flags| flags & HTTP_TUNNEL_REDIR_DISABLE_ALL != 0)
    }

    fn disables(self, disabled_flag: u32) -> bool {
        self.flags.is_some_and(|flags| flags & disabled_flag != 0) || self.disables_all()
    }
}

#[cfg(feature = "rdpdr")]
#[derive(Debug)]
struct RdpdrBackendBuildError(Box<dyn core::error::Error + Send + Sync>);

#[cfg(feature = "rdpdr")]
impl core::fmt::Display for RdpdrBackendBuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(feature = "rdpdr")]
impl core::error::Error for RdpdrBackendBuildError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Builds the RDPDR channel, letting `prepare_printers` adjust the printers it announces for the backend that serves them.
#[cfg(feature = "rdpdr")]
fn build_rdpdr_channel_with_printers<F: RdpdrBackendFactory + Send + ?Sized>(
    factory: Option<&F>,
    config: &crate::config::RdpdrConfig,
    policy: RdpdrDevicePolicy,
    prepare_printers: &dyn Fn(&dyn ironrdp_rdpdr::RdpdrBackend, &mut [RdpdrPrinter]),
) -> ConnectorResult<Option<ironrdp_rdpdr::Rdpdr>> {
    if !config.enabled {
        return Ok(None);
    }
    let Some(factory) = factory else {
        return Ok(None);
    };

    let product = factory
        .build_rdpdr_backend()
        .map_err(|error| ironrdp_connector::custom_err!("build RDPDR backend", RdpdrBackendBuildError(error)))?;
    let drive_hotplug = policy.drives && product.drive_hotplug();
    let mut printers = if policy.printers && config.printers {
        product.printers().to_vec()
    } else {
        Vec::new()
    };
    // Keep a lone printer the session default, as before multi-printer products. With several
    // printers, the factory decides; MS-RDPEPC 2.2.2.1 allows at most one default.
    if let [only] = printers.as_mut_slice()
        && !only.is_default()
    {
        *only = only.clone().with_default(true);
    }
    let printer_cache_store = product.printer_cache_store().cloned();
    let ports = if policy.ports && config.ports {
        product.ports().to_vec()
    } else {
        Vec::new()
    };
    let (backend, initial_drives) = product.into_parts();
    prepare_printers(backend.as_ref(), &mut printers);
    // Gateway drive and printer restrictions do not apply to smartcard redirection, which shares RDPDR.
    let initial_drives = if policy.drives { initial_drives } else { Vec::new() };

    #[cfg(feature = "smartcard")]
    let smartcard = config.smartcard;
    #[cfg(not(feature = "smartcard"))]
    let smartcard = false;

    for (index, printer) in printers.iter().enumerate() {
        let collides_with_drive = initial_drives
            .iter()
            .any(|drive| drive.device_id() == printer.device_id());
        let collides_with_smartcard = smartcard && printer.device_id() == 0;
        let collides_with_printer = printers[..index]
            .iter()
            .any(|previous| previous.device_id() == printer.device_id());
        if collides_with_drive || collides_with_smartcard || collides_with_printer {
            return Err(ironrdp_connector::custom_err!(
                "build RDPDR channel",
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "RDPDR printer device ID is already configured"
                )
            ));
        }
    }

    for (index, port) in ports.iter().enumerate() {
        let device_id = port.device_id();
        let collides = initial_drives.iter().any(|drive| drive.device_id() == device_id)
            || (smartcard && device_id == 0)
            || printers.iter().any(|printer| printer.device_id() == device_id)
            || ports[..index].iter().any(|previous| previous.device_id() == device_id);
        if collides {
            return Err(ironrdp_connector::custom_err!(
                "build RDPDR channel",
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "RDPDR port device ID is already configured"
                )
            ));
        }
    }

    if initial_drives.is_empty() && !smartcard && !drive_hotplug && printers.is_empty() && ports.is_empty() {
        return Ok(None);
    }

    let initial_drives = initial_drives
        .into_iter()
        .map(RdpdrDrive::into_parts)
        .collect::<Vec<_>>();

    // Do not advertise drive capability for smartcard-only products.
    // Skipping `with_drives` omits CAP_DRIVE_REDIRECT, so later
    // `Rdpdr::add_dynamic_drive` hot-plug is unavailable on that session.
    // Prefer attaching an empty drive list only when drive hot-plug is required.
    let mut rdpdr_channel = ironrdp_rdpdr::Rdpdr::new(backend, "IronRDP".to_owned());
    if !initial_drives.is_empty() || drive_hotplug {
        rdpdr_channel = rdpdr_channel.with_drives(Some(initial_drives));
    }
    if let Some(store) = printer_cache_store.filter(|_| !printers.is_empty()) {
        rdpdr_channel = rdpdr_channel.with_printer_cache_store(store);
    }
    for printer in printers {
        rdpdr_channel = rdpdr_channel.with_redirected_printer(printer);
    }
    for port in ports {
        rdpdr_channel = rdpdr_channel.with_port(port);
    }

    #[cfg(feature = "smartcard")]
    let rdpdr_channel = if smartcard {
        rdpdr_channel.with_smartcard(0)
    } else {
        rdpdr_channel
    };

    Ok(Some(rdpdr_channel))
}

/// Builds the RDPDR processor for a later opening of the `RDPDR` dynamic channel, which starts a new session.
///
/// The connector built the first one and failed on any error, so an error here, such as a device
/// that disappeared, leaves a processor without devices.
#[cfg(feature = "rdpdr")]
fn rebuild_rdpdr_channel(
    factory: Option<&crate::svc_transport::SharedRdpdrFactory>,
    config: &crate::config::RdpdrConfig,
    policy: RdpdrDevicePolicy,
    prepare_printers: &dyn Fn(&dyn ironrdp_rdpdr::RdpdrBackend, &mut [RdpdrPrinter]),
) -> ironrdp_rdpdr::Rdpdr {
    build_rdpdr_channel_with_printers(factory, config, policy, prepare_printers)
        .unwrap_or_else(|error| {
            warn!(%error, "Unable to rebuild the RDPDR channel; redirecting no devices");
            None
        })
        .unwrap_or_else(|| ironrdp_rdpdr::Rdpdr::new(Box::new(ironrdp_rdpdr::NoopRdpdrBackend), "IronRDP".to_owned()))
}

#[cfg(any(feature = "sound", feature = "rdpdr"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RdpsndBackendKind {
    #[cfg(feature = "sound")]
    Playback,
    #[cfg(feature = "rdpdr")]
    Noop,
}

#[cfg(any(feature = "sound", feature = "rdpdr"))]
fn rdpsnd_backend_kind(audio_playback: bool, rdpdr_attached: bool) -> Option<RdpsndBackendKind> {
    match (audio_playback, rdpdr_attached) {
        #[cfg(feature = "sound")]
        (true, _) => Some(RdpsndBackendKind::Playback),
        #[cfg(feature = "rdpdr")]
        (_, true) => Some(RdpsndBackendKind::Noop),
        _ => None,
    }
}

/// GCC Client Cluster Data advertising server redirection support, as mstsc always sends it
/// ([MS-RDPBCGR] 2.2.1.3.5).
///
/// The session ID requests the administrative session (0) or the session a redirection named.
/// A redirection naming no session (0) requests none, as FreeRDP does, rather than the administrative session.
/// Redirection version 6 implies multitransport support, so version 5 is advertised without UDP, as FreeRDP does.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn client_cluster_data(config: &Config, enable_udp: bool) -> ironrdp_pdu::gcc::ClientClusterData {
    use ironrdp_pdu::gcc::{ClientClusterData, RedirectionFlags, RedirectionVersion};

    let redirected_session_id = config
        .redirection
        .as_ref()
        .map(|hop| hop.session_id)
        .filter(|&id| id != 0);
    let mut flags = RedirectionFlags::REDIRECTION_SUPPORTED;
    if config.administrative_session || redirected_session_id.is_some() {
        flags |= RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID;
    }
    if matches!(
        config.connector.credentials,
        ironrdp_connector::Credentials::SmartCard { .. }
    ) {
        flags |= RedirectionFlags::REDIRECTED_SMARTCARD;
    }

    ClientClusterData {
        flags,
        redirection_version: if enable_udp {
            RedirectionVersion::V6
        } else {
            RedirectionVersion::V5
        },
        redirected_session_id: redirected_session_id.unwrap_or(0),
    }
}

#[cfg(feature = "udp")]
fn reliable_udp_multitransport_flags(enabled: bool) -> Option<ironrdp_pdu::gcc::MultiTransportFlags> {
    enabled.then_some(
        ironrdp_pdu::gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
            | ironrdp_pdu::gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP,
    )
}

#[cfg(feature = "dvc-pipe-proxy")]
struct ReservedDvcPipeProxy {
    proxy: DvcNamedPipeProxy,
    active: Arc<AtomicBool>,
}

#[cfg(feature = "dvc-pipe-proxy")]
impl Drop for ReservedDvcPipeProxy {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

#[cfg(feature = "dvc-pipe-proxy")]
ironrdp_core::impl_as_any!(ReservedDvcPipeProxy);

#[cfg(feature = "dvc-pipe-proxy")]
impl ironrdp_dvc::DvcProcessor for ReservedDvcPipeProxy {
    fn channel_name(&self) -> &str {
        self.proxy.channel_name()
    }

    fn max_message_size(&self) -> Option<usize> {
        self.proxy.max_message_size()
    }

    fn start(&mut self, channel_id: u32) -> ironrdp_pdu::PduResult<Vec<ironrdp_dvc::DvcMessage>> {
        self.proxy.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> ironrdp_pdu::PduResult<Vec<ironrdp_dvc::DvcMessage>> {
        self.proxy.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.proxy.close(channel_id);
    }
}

#[cfg(feature = "dvc-pipe-proxy")]
impl ironrdp_dvc::DvcClientProcessor for ReservedDvcPipeProxy {}

#[cfg(feature = "dvc-pipe-proxy")]
struct DvcPipeProxyListener {
    channel_name: String,
    pipe_name: String,
    sender: RdpInputSender,
    active: Arc<AtomicBool>,
}

#[cfg(feature = "dvc-pipe-proxy")]
impl ironrdp_dvc::DvcChannelListener for DvcPipeProxyListener {
    fn channel_name(&self) -> &str {
        &self.channel_name
    }

    fn create(
        &mut self,
        _channel_id: ironrdp_dvc::DynamicChannelId,
    ) -> Option<Box<dyn ironrdp_dvc::DvcClientProcessor>> {
        if self.active.swap(true, Ordering::AcqRel) {
            debug!(
                channel_name = %self.channel_name,
                pipe_name = %self.pipe_name,
                "Rejecting overlapping DVC pipe proxy open while the pipe endpoint is already active"
            );
            return None;
        }
        let sender = self.sender.input_sender.clone();
        let proxy = DvcNamedPipeProxy::new_async(&self.channel_name, &self.pipe_name, move |channel_id, messages| {
            let sender = sender.clone();
            async move {
                sender
                    .send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                    .await
                    .map_err(|_| ironrdp_pdu::pdu_other_err!("send DVC messages to the event loop"))?;
                Ok(())
            }
        });
        Some(Box::new(ReservedDvcPipeProxy {
            proxy,
            active: Arc::clone(&self.active),
        }))
    }
}

/// The graphics capabilities of a native session, whose software compositor needs no small cache:
/// it grows its bitmap cache on demand up to the negotiated limit.
struct NativeGraphics {
    /// Without an H.264 decoder, the newer versions are still offered by explicitly declining AVC.
    /// Version 10.1 has no such flag, and 8.1 and 8.0 stay available to older servers.
    avc: bool,
}

impl GraphicsPipelineHandler for NativeGraphics {
    fn needs_bitmap_updates(&self) -> bool {
        false
    }

    fn capabilities(&self) -> Vec<ironrdp_egfx::pdu::CapabilitySet> {
        use ironrdp_egfx::pdu::{
            CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags,
            CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet,
        };

        let mut v10 = CapabilitiesV10Flags::empty();
        let mut v103 = CapabilitiesV103Flags::empty();
        let mut v104 = CapabilitiesV104Flags::empty();
        let mut v107 = CapabilitiesV107Flags::empty();
        v10.set(CapabilitiesV10Flags::AVC_DISABLED, !self.avc);
        v103.set(CapabilitiesV103Flags::AVC_DISABLED, !self.avc);
        v104.set(CapabilitiesV104Flags::AVC_DISABLED, !self.avc);
        v107.set(CapabilitiesV107Flags::AVC_DISABLED, !self.avc);
        let mut v81 = CapabilitiesV81Flags::empty();
        v81.set(CapabilitiesV81Flags::AVC420_ENABLED, self.avc);
        // The client drops the sets its decoder cannot honor, such as 10.1 without one.
        vec![
            CapabilitySet::V10_7 { flags: v107 },
            CapabilitySet::V10_6 { flags: v104 },
            CapabilitySet::V10_5 { flags: v104 },
            CapabilitySet::V10_4 { flags: v104 },
            CapabilitySet::V10_3 { flags: v103 },
            CapabilitySet::V10_2 { flags: v10 },
            CapabilitySet::V10_1,
            CapabilitySet::V10 { flags: v10 },
            CapabilitySet::V8_1 { flags: v81 },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::empty(),
            },
        ]
    }
}

/// Build a fully wired [`ironrdp_connector::ClientConnector`] with all feature-gated channels attached.
///
/// This helper is used by all transport paths.
/// The CLIPRDR and RDPDR backends are built here for each connection attempt.
#[expect(
    clippy::too_many_arguments,
    reason = "the connector combines independent channel factories, carrier capabilities, and reconnect state"
)]
fn build_connector(
    config: &Config,
    client_addr: SocketAddr,
    event_senders: (&RdpInputSender, &crate::output_channel::OutputEventSender),
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    rdpdr_policy: RdpdrDevicePolicy,
    pnp_allowed: bool,
    enable_udp: bool,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ironrdp_connector::ClientConnector> {
    let (input_sender, output_event_sender) = event_senders;

    // `input_sender` is only consumed by the optional DVC wirings below, and `cliprdr_factory`
    // only by the optional CLIPRDR attachment; discard them explicitly when those are compiled out.
    #[cfg(not(any(
        feature = "dvc-pipe-proxy",
        all(windows, feature = "dvc-com-plugin"),
        feature = "sound",
        all(windows, feature = "webauthn"),
        all(windows, feature = "camera"),
        feature = "usb",
        feature = "entra-auth",
        all(windows, feature = "easy-print"),
        feature = "remote-assistance",
        feature = "twain",
        feature = "rdsext",
        feature = "teams-webrtc",
        feature = "teams-webview",
        feature = "teams-slimcore"
    )))]
    let _ = input_sender;
    #[cfg(not(feature = "clipboard"))]
    let _ = cliprdr_factory;
    #[cfg(not(feature = "rdpdr"))]
    let _ = (rdpdr_factory, rdpdr_policy);
    #[cfg(not(any(
        all(windows, feature = "vmconnect"),
        feature = "entra-auth",
        feature = "multipoint",
        feature = "remote-assistance",
        feature = "rdsredir",
        feature = "teams-webrtc"
    )))]
    let _ = output_event_sender;
    #[cfg(not(any(feature = "usb", feature = "pnp")))]
    let _ = pnp_allowed;

    // The client-side compositor (ironrdp-egfx) holds the surface pixel state and
    // the session drains it into the framebuffer, so the graphics pipeline's
    // per-command notification callbacks are unused here. The graphics pipeline
    // advertises the AVC capability sets only when the H.264 decoder starts, and AVC444
    // only when it returns YUV planes. The decoder starts during the connection sequence
    // and is awaited when the graphics channel opens, so a slow start does not delay
    // connecting.
    let h264_decoders = config
        .channels
        .h264_decoder
        .as_ref()
        .filter(|_| config.connector.support_dyn_vc_gfx_protocol);
    let h264_decoder = h264_decoders.map(crate::h264::H264DecoderFactory::create_in_background);

    let mut drdynvc = ironrdp_dvc::DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())))
        .with_dynamic_channel(EchoClient::new())
        .with_dynamic_channel(RdpeiClient::new(
            config.channels.max_touch_contacts,
            CsReadyFlags::ENABLE_MULTIPEN_INJECTION,
            RdpInputProtocolVersion::V300,
        ));
    let egfx = {
        let handler = NativeGraphics {
            avc: h264_decoder.is_some(),
        };
        let mut egfx = GraphicsPipelineClient::new(Box::new(handler), h264_decoder);
        egfx = egfx.with_deferred_pictures(config.deferred_pictures);
        #[cfg(feature = "parallel-graphics")]
        if config.parallel_graphics_enabled() {
            egfx = egfx.with_progressive_tile_executor(Box::new(crate::progressive::TileWorkers));
        }
        #[cfg(feature = "dsgfx")]
        {
            egfx = egfx.with_extended_capabilities(config.extensions.egfx_extended_capabilities.clone());
        }
        if let Some(decoders) = h264_decoders.cloned() {
            egfx = egfx.with_h264_decoder_factory(Box::new(move || decoders.create()));
        }
        match &config.channels.egfx_persistent_cache {
            Some(path) => {
                debug!(path = %path.display(), "Using a persistent graphics cache");
                egfx.with_persistent_cache(Box::new(crate::egfx_cache::FilePersistentCache::new(path)))
            }
            None => egfx,
        }
    };
    drdynvc = match &config.graphics_thread {
        Some(thread) => drdynvc.with_dynamic_channel(thread.channel(egfx)),
        None => drdynvc.with_dynamic_channel(egfx),
    };

    if config.channels.mouse_cursor {
        drdynvc = drdynvc.with_dynamic_channel(ironrdp_rdpemsc::MouseCursorClient::new());
    }

    #[cfg(feature = "core-input")]
    if config.channels.core_input {
        drdynvc = drdynvc.with_dynamic_channel(CoreInputClient::new());
    }

    #[cfg(feature = "location")]
    if config.channels.location {
        drdynvc = drdynvc.with_dynamic_channel(LocationClient::new());
    }

    #[cfg(feature = "telemetry")]
    if config.channels.telemetry {
        drdynvc = drdynvc.with_dynamic_channel(ironrdp_rdpet::client::TelemetryClient::new());
    }

    #[cfg(feature = "text-input")]
    if config.channels.text_input {
        drdynvc = crate::text_input::attach(drdynvc);
    }

    #[cfg(any(feature = "teams-webview", feature = "teams-slimcore"))]
    {
        drdynvc = crate::teams::attach(input_sender, drdynvc, config);
    }
    // MS-RDPEGT geometry tracking places Teams video and video optimized remoting; it is registered once, after both.
    #[cfg(any(feature = "video", feature = "teams-webrtc"))]
    let geometry = crate::geometry::GeometryHub::default();
    #[cfg(feature = "teams-webrtc")]
    {
        drdynvc = crate::teams::attach_webrtc(input_sender, output_event_sender, &geometry, drdynvc, config);
    }

    #[cfg(feature = "multipoint")]
    if let Some(settings) = &config.channels.multipoint {
        let (audio_level, drive_letter) = settings.processors(output_event_sender);
        drdynvc = drdynvc
            .with_dynamic_channel(audio_level)
            .with_dynamic_channel(drive_letter);
    }

    #[cfg(feature = "w365")]
    let channel_events = || {
        Box::new(ChannelEvents {
            output_event_sender: output_event_sender.clone(),
        })
    };

    #[cfg(feature = "w365")]
    if let Some(launch_uri) = &config.channels.virtual_desktop_switch {
        match ironrdp_w365::vdcswitch::pdu::LaunchUri::new(launch_uri.clone()) {
            Ok(launch_uri) => {
                drdynvc = drdynvc.with_dynamic_channel(VdcSwitchClient::new(launch_uri, channel_events()));
            }
            Err(error) => warn!(%error, "Not registering the virtual desktop control channel"),
        }
    }

    #[cfg(feature = "w365")]
    {
        // Windows App refuses the battery channel in RemoteApp sessions.
        if config.channels.battery_status && !config.connector.remote_application_mode {
            drdynvc = drdynvc.with_dynamic_channel(BatteryStatusClient::new(channel_events()));
        }
        if config.channels.power_request {
            drdynvc = drdynvc.with_dynamic_channel(PowerRequestClient::new(channel_events()));
        }
        if config.channels.screen_capture {
            drdynvc = drdynvc.with_dynamic_channel(ScreenCaptureClient::new(channel_events()));
        }
    }

    #[cfg(feature = "rdsredir")]
    {
        drdynvc = crate::rdsredir::attach(
            output_event_sender,
            drdynvc,
            &config.channels.uri_redirection,
            config.channels.remoteapp_aux_redirection,
            config.connector.remote_application_mode,
        );
    }

    #[cfg(feature = "rdsext")]
    {
        drdynvc = crate::rdsext::attach(input_sender, drdynvc, &config.channels, &config.connector)?;
    }

    #[cfg(feature = "entra-auth")]
    if config.channels.interactive_entra_auth {
        drdynvc =
            crate::interactive_entra::register(input_sender, output_event_sender, drdynvc, config.destination.name());
    }

    #[cfg(all(windows, feature = "vmconnect"))]
    if config.vmconnect_framebuffer_redirection() {
        let output_event_sender = output_event_sender.clone();
        drdynvc = drdynvc.with_dynamic_channel(ironrdp_vmconnect::FrameBufferClient::new(
            move |buffer, width, height| {
                let event = RdpOutputEvent::Image {
                    buffer,
                    width: NonZeroU16::new(width).expect("fbr validates nonzero width"),
                    height: NonZeroU16::new(height).expect("fbr validates nonzero height"),
                };
                // `Image` is `DropPolicy::LatestOnly` (see `RdpOutputEvent::drop_policy`), so
                // `try_send` always succeeds: a full queue is impossible for this variant, it
                // always just replaces whatever frame was pending. The `Full` arm below is
                // unreachable for this call site but kept for the (unlikely) case this
                // closure is ever reused for a `MustDeliver` event.
                match output_event_sender.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        trace!("Dropping a Hyper-V FBR frame because the output queue is full");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        debug!("Dropping a Hyper-V FBR frame because the output queue is closed");
                    }
                }
            },
        ));
    }

    // WSLg presents RemoteApp windows from shared memory when the client knows where its sections are.
    #[cfg(all(windows, feature = "wslg"))]
    if config.connector.remote_application_mode
        && let Some(directory) = ironrdp_cfg::PropertySetExt::wslg_shared_memory_path(&config.properties)
    {
        drdynvc = drdynvc.with_dynamic_channel(ironrdp_gfxredir::GfxRedirClient::new(Box::new(
            crate::wslg::SharedMemoryPresenter::new(directory.to_owned(), output_event_sender.clone()),
        )));
    }

    // Attach DVC pipe proxies.
    #[cfg(feature = "dvc-pipe-proxy")]
    for proxy in &config.dvc_pipe_proxies {
        let channel_name = proxy.channel_name.clone();
        let pipe_name = proxy.pipe_name.clone();
        trace!(%channel_name, %pipe_name, "Creating DVC pipe proxy");
        drdynvc = drdynvc.with_listener(DvcPipeProxyListener {
            channel_name,
            pipe_name,
            sender: input_sender.clone(),
            active: Arc::new(AtomicBool::new(false)),
        });
    }

    // WebAuthn redirection (Windows + webauthn feature).
    // Prefer System32\webauthn.dll via the DVC COM plugin host — that is the MSTSC path and the only
    // way to handle hash-only MS-RDPEWA hosts that omit clientDataJSON. Fall back to the pure-Rust
    // WebAuthN* backend when the plugin cannot be loaded.
    // IRONRDP_WEBAUTHN_FORCE_NATIVE=1 skips COM and always uses WindowsRdpewaBackend (smoke/debug).
    #[cfg(all(windows, feature = "webauthn"))]
    let mut webauthn_com_loaded = false;
    #[cfg(all(windows, feature = "webauthn"))]
    if config.channels.webauthn {
        let force_native = std::env::var_os("IRONRDP_WEBAUTHN_FORCE_NATIVE").is_some_and(|v| {
            let v = v.to_string_lossy();
            !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false"))
        });
        if force_native {
            info!("IRONRDP_WEBAUTHN_FORCE_NATIVE set; skipping webauthn.dll COM path");
        } else {
            match ironrdp_dvc_com_plugin::webauthn_dll_path() {
                Ok(webauthn_dll) => {
                    let sender_clone = input_sender.clone();
                    match load_dvc_plugin_listeners(&webauthn_dll, move || {
                        let sender = sender_clone.clone();
                        Box::new(move |channel_id, messages| {
                            sender
                                .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                                .map_err(|_| {
                                    ironrdp_pdu::pdu_other_err!("send webauthn.dll DVC messages to the event loop")
                                })?;
                            Ok(())
                        })
                    }) {
                        Ok(listeners) => {
                            for listener in listeners {
                                info!(
                                    channel_name = %listener.channel_name(),
                                    "Registering webauthn.dll COM DVC channel listener"
                                );
                                if listener.channel_name() == ironrdp_rdpewa::CHANNEL_NAME {
                                    webauthn_com_loaded = true;
                                }
                                drdynvc = drdynvc.with_listener(listener);
                            }
                            if !webauthn_com_loaded {
                                warn!("webauthn.dll loaded but did not register WebAuthN_Channel");
                            }
                        }
                        Err(e) => {
                            warn!(
                                error = %e,
                                "Failed to load webauthn.dll COM plugin; falling back to native RDPEWA backend"
                            );
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "Failed to resolve webauthn.dll; falling back to native RDPEWA backend"
                    );
                }
            }
        }

        if !webauthn_com_loaded {
            let sender = input_sender.clone();
            let parent_hwnd = config.webauthn_parent_hwnd.unwrap_or(0);
            info!(parent_hwnd, "Registering native RDPEWA WebAuthn channel listener");
            let write_callback = Arc::new(move |channel_id, messages| {
                sender
                    .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                    .map_err(|_| ironrdp_pdu::pdu_other_err!("send RDPEWA DVC messages to the event loop"))?;
                Ok(())
            });
            let session_state = Arc::new(WindowsRdpewaSessionState::default());
            drdynvc = drdynvc.with_listener(RdpewaClientListener::new(move || {
                let write_callback = Arc::clone(&write_callback);
                let session_state = Arc::clone(&session_state);
                RdpewaClient::new(Box::new(WindowsRdpewaBackend::new_with_session_state(
                    parent_hwnd,
                    session_state,
                )))
                .with_write_callback(move |channel_id, messages| write_callback(channel_id, messages))
            }));
        }
    }

    // Load additional DVC COM plugins (Windows + dvc-com-plugin feature).
    #[cfg(all(windows, feature = "dvc-com-plugin"))]
    {
        let plugins = config.dvc_plugins.iter().map(|path| (path, None)).chain(
            config
                .dvc_plugin_classes
                .iter()
                .map(|(path, class_id)| (path, Some(*class_id))),
        );
        for (plugin_path, class_id) in plugins {
            #[cfg(all(windows, feature = "webauthn"))]
            if config.channels.webauthn
                && plugin_path
                    .file_name()
                    .is_some_and(|file_name| file_name.to_string_lossy().eq_ignore_ascii_case("webauthn.dll"))
            {
                debug!(
                    dll = %plugin_path.display(),
                    "Skipping explicit webauthn.dll plugin; already handled by webauthn feature"
                );
                continue;
            }

            info!(dll = %plugin_path.display(), "Loading DVC COM plugin");
            let sender_clone = input_sender.clone();
            match ironrdp_dvc_com_plugin::load_dvc_plugin_listeners_with_class(plugin_path, class_id, move || {
                let sender = sender_clone.clone();
                Box::new(move |channel_id, messages| {
                    sender
                        .try_send(RdpInputEvent::SendDvcMessages { channel_id, messages })
                        .map_err(|_| ironrdp_pdu::pdu_other_err!("send COM DVC messages to the event loop"))?;
                    Ok(())
                })
            }) {
                Ok(listeners) => {
                    for listener in listeners {
                        info!(channel_name = %listener.channel_name(), "Registered COM DVC channel listener");
                        drdynvc = drdynvc.with_listener(listener);
                    }
                }
                Err(e) => {
                    error!(dll = %plugin_path.display(), error = %e, "Failed to load DVC COM plugin");
                    return Err(ironrdp_connector::general_err!("load DVC COM plugin").with_source(e));
                }
            }
        }
    }

    // Attach user-defined DVC channels from the extension registry.
    for attach_dvc in &config.extensions.dvc_channels {
        attach_dvc(&mut drdynvc, &config.properties);
    }

    // MS-RDPEVOR video optimized remoting.
    #[cfg(feature = "video")]
    {
        drdynvc = crate::video::attach(
            &geometry,
            drdynvc,
            &config.channels.video,
            config.channels.h264_decoder.as_ref(),
        );
    }
    #[cfg(any(feature = "video", feature = "teams-webrtc"))]
    {
        drdynvc = geometry.attach(drdynvc);
    }

    // MS-RDPEV TSMF video redirection and Azure Virtual Desktop multimedia redirection.
    #[cfg(any(feature = "tsmf", feature = "mmr"))]
    {
        // Without the sound channel built in, the remote computer's sound never plays here.
        #[cfg(feature = "sound")]
        let sound = config.channels.sound;
        #[cfg(not(feature = "sound"))]
        let sound = false;
        #[cfg(feature = "tsmf")]
        {
            drdynvc = crate::media_redirection::attach_tsmf(drdynvc, config.channels.tsmf, sound);
        }
        #[cfg(feature = "mmr")]
        {
            drdynvc = crate::media_redirection::attach_mmr(drdynvc, config.channels.multimedia_redirection, sound);
        }
    }

    // MS-RDPECAM camera redirection.
    #[cfg(all(windows, feature = "camera"))]
    {
        drdynvc = crate::camera::attach(drdynvc, &config.channels.cameras, input_sender);
    }
    #[cfg(all(not(windows), feature = "camera"))]
    if config.channels.cameras.is_enabled() {
        warn!("Camera redirection is not supported on this platform");
    }

    // AUDIO_INPUT (MS-RDPEAI) microphone capture DVC.
    #[cfg(feature = "sound")]
    if config.channels.audio_capture {
        drdynvc = drdynvc.with_listener(crate::audio::AudioInputListener {
            queue: Arc::clone(&input_sender.audio_input),
            config: config.channels.audio.clone(),
        });
    }

    // URBDRC (MS-RDPEUSB) USB device redirection.
    #[cfg(feature = "usb")]
    if let Some(usb) = config
        .channels
        .usb
        .as_ref()
        .filter(|usb| pnp_allowed && usb.is_enabled())
    {
        drdynvc = drdynvc.with_listener(crate::urbdrc::urbdrc_listener(usb, input_sender.clone()));
    }

    // MS-RDPEPNP Plug and Play device redirection.
    #[cfg(feature = "pnp")]
    if let Some(pnp) = config.channels.pnp.as_ref().filter(|_| pnp_allowed) {
        drdynvc = crate::pnp::attach(drdynvc, pnp, input_sender);
    }

    // TWAIN scanner redirection.
    #[cfg(feature = "twain")]
    if let Some(twain) = &config.channels.twain {
        drdynvc = crate::twain::attach(drdynvc, twain, input_sender);
    }

    // MS-RDPEXPS Easy Print, whose channels open once per printer redirected in XPS mode.
    #[cfg(all(windows, feature = "easy-print"))]
    let easy_print = if config.channels.easy_print {
        let (attached, easy_print) = crate::easy_print::EasyPrint::attach(drdynvc, input_sender);
        drdynvc = attached;
        Some(easy_print)
    } else {
        None
    };
    #[cfg(all(not(windows), feature = "easy-print"))]
    if config.channels.easy_print {
        warn!("Easy Print is not supported on this platform");
    }

    // Sound turned off at runtime, or compiled out, leaves no local playback backend.
    // Redirection to the client is then disabled, while playing on the server needs no local channel and is kept.
    #[cfg(feature = "sound")]
    let sound = config.channels.sound;
    #[cfg(not(feature = "sound"))]
    let sound = false;
    let audio_playback_mode = match config.connector.audio_playback_mode() {
        AudioPlaybackMode::Client if !sound => AudioPlaybackMode::Disabled,
        mode => mode,
    };
    #[cfg(any(feature = "sound", feature = "rdpdr"))]
    let audio_playback = audio_playback_mode == AudioPlaybackMode::Client;

    // Audio output: one backend for the static RDPSND channel and the AUDIO_PLAYBACK_DVC channels.
    // INVARIANT: `playback` is `Some` exactly when `audio_playback` holds.
    #[cfg(feature = "sound")]
    let playback = audio_playback.then(|| crate::audio::SharedPlayback::new(&config.channels.audio));
    #[cfg(feature = "sound")]
    if let Some(playback) = &playback {
        drdynvc = crate::audio::attach_playback(drdynvc, playback, config.audio_quality_mode.into_rdpsnd());
    }

    // Audio endpoint redirection: the RDPAUDIO channels, which play and capture on several local devices.
    #[cfg(feature = "audio-endpoints")]
    let audio_endpoints;
    #[cfg(feature = "audio-endpoints")]
    {
        (drdynvc, audio_endpoints) = crate::audio_endpoints::attach(
            drdynvc,
            config.channels.audio_endpoints,
            &config.channels.audio,
            (audio_playback, config.channels.audio_capture),
            config.audio_quality_mode.into_rdpsnd(),
            &input_sender.audio_input,
        );
    }
    #[cfg(not(feature = "audio-endpoints"))]
    let audio_endpoints = false;

    // Clone the connector config so we can apply runtime overrides before handing it to the connector.
    let mut connector_config = config.connector.clone();
    connector_config.audio_playback_mode = Some(audio_playback_mode);
    // The Client Info flag of audio endpoint redirection is set exactly when the device enumerator channel is
    // registered.
    // The data channels are registered only for the directions that are on, so with one direction off the flag is set
    // while that direction's data channel is not served: a server that opens it gets NO_LISTENER, as for any channel the
    // client does not register.
    connector_config.redirect_multiple_audio_devices = audio_endpoints;
    #[cfg(feature = "nano-side")]
    let enable_udp = enable_udp || crate::avd_nano_side::enabled(&config.properties);
    #[cfg(feature = "udp")]
    {
        connector_config.multitransport_flags = reliable_udp_multitransport_flags(enable_udp);
    }
    #[cfg(not(feature = "udp"))]
    let _ = enable_udp;

    // Without the sound feature, no capture backend exists, so the connector must not advertise one.
    #[cfg(not(feature = "sound"))]
    {
        connector_config.enable_audio_capture = false;
    }
    #[cfg(feature = "sound")]
    {
        connector_config.enable_audio_capture = config.channels.audio_capture;
    }

    // Honor the runtime QOI/QOIZ codec toggles. Both codecs are compiled in and advertised by
    // default, but can be disabled at runtime; when disabled we drop them from the advertised
    // bitmap codec list so the server won't negotiate them.
    #[cfg(any(feature = "qoi", feature = "qoiz-zrip", feature = "qoiz-zstd"))]
    if let Some(bitmap) = connector_config.bitmap.as_mut() {
        use ironrdp_pdu::rdp::capability_sets::CodecProperty;

        bitmap.codecs.0.retain(|codec| match codec.property {
            #[cfg(feature = "qoi")]
            CodecProperty::Qoi => config.channels.qoi,
            #[cfg(any(feature = "qoiz-zrip", feature = "qoiz-zstd"))]
            CodecProperty::QoiZ => config.channels.qoiz,
            _ => true,
        });
    }

    let rail_client = if connector_config.remote_application_mode {
        let rail_client = RailClient::new(
            connector_config.client_build,
            connector_config.desktop_size.width,
            connector_config.desktop_size.height,
        );
        let mut rail_client = if let Some(flags) = config.rail_client_status_flags {
            rail_client.with_client_status_flags(flags)
        } else {
            rail_client
        };
        if let Some(parameters) = config.rail_system_parameters.clone() {
            rail_client = rail_client
                .with_system_parameters(parameters)
                .map_err(|error| ironrdp_connector::custom_err!("RAIL system parameters", error))?;
        }
        #[cfg(feature = "rail-dvc")]
        let rail_client = crate::rail_dvc::attach(&mut drdynvc, rail_client, &config.channels);
        Some(rail_client)
    } else {
        None
    };

    let connector = ironrdp_connector::ClientConnector::new(connector_config, client_addr);
    let mut connector = match config.remote_guard_mode {
        crate::config::RemoteGuardMode::Disabled => connector.with_static_channel(drdynvc),
        #[cfg(feature = "remote-guard")]
        crate::config::RemoteGuardMode::Negotiate => connector.with_remote_guard_ntlm(drdynvc, None)?,
        #[cfg(feature = "remote-guard")]
        crate::config::RemoteGuardMode::Ntlm => connector.with_remote_guard_ntlm_only(drdynvc, None)?,
        #[cfg(feature = "remote-guard")]
        crate::config::RemoteGuardMode::Kerberos => connector.with_remote_guard(drdynvc)?,
        #[cfg(not(feature = "remote-guard"))]
        _ => {
            return Err(ironrdp_connector::general_err!(
                "remote credential guard requires the experimental remote-guard build feature"
            ));
        }
    };

    #[cfg(feature = "nano-side")]
    if crate::avd_nano_side::enabled(&config.properties) {
        connector = connector.with_static_channel(crate::avd_nano_side::ConnectionControlChannel);
    }

    if config.restricted_admin {
        connector = connector.with_restricted_admin()?;
    }

    // UNTESTED: the test suites build the client without `native-sspi`, so nothing checks that selecting the Windows
    // SSPI reaches CredSSP.
    // Every connection attempt, including reconnection and redirection, must build its connector here.
    #[cfg(all(windows, feature = "native-sspi"))]
    if config.sspi_backend == crate::config::SspiBackend::Windows {
        connector = connector.with_credssp_security_provider(Arc::new(ironrdp_sspi_native::WindowsSspi));
    }

    #[cfg(feature = "entra-auth")]
    if config.entra_auth.is_some() {
        connector = connector.with_entra_auth();
    }

    if let Some(load_balance_info) = &config.load_balance_info {
        connector = connector.with_load_balance_info(load_balance_info.clone());
    }

    connector = connector.with_cluster_data(client_cluster_data(config, enable_udp));

    if (config.remote_guard_mode.is_enabled() || config.restricted_admin)
        && config
            .redirection
            .as_ref()
            .is_some_and(|hop| hop.rdstls_redirection_guid.is_some())
    {
        return Err(ironrdp_connector::general_err!(
            "RDSTLS redirection excludes remote credential guard and Restricted Admin Mode"
        ));
    }

    if !config.remote_guard_mode.is_enabled()
        && !config.restricted_admin
        && let Some(hop) = &config.redirection
        && let Some(password_cookie) = hop.password_cookie.clone()
    {
        connector = match hop.rdstls_redirection_guid.clone() {
            Some(redirection_guid) => {
                // The redirection password logs the user on, so the logon needs no prompt, as in FreeRDP.
                connector.config.autologon = true;
                connector.with_rdstls_redirection(redirection_guid, password_cookie)
            }
            None => connector.with_redirection_password_cookie(password_cookie),
        };
    }

    if let Some(rail_client) = rail_client {
        connector = connector.with_static_channel(rail_client);
    }

    // Remote Assistance as the expert: the remdesk channel answers the novice, and the encomsp channel carries
    // control requests.
    #[cfg(feature = "remote-assistance")]
    if let Some(assistance) = &config.remote_assistance {
        let (remdesk, encomsp) = assistance.processors(output_event_sender, input_sender);
        connector = connector.with_static_channel(remdesk).with_static_channel(encomsp);
    }

    #[cfg(all(feature = "rdpdr", feature = "w365"))]
    let rdpdr_policy = rdpdr_policy.restricted_by(config);
    // Every RDPDR processor announces the printers as Easy Print expects, including one rebuilt for a reopened
    // `RDPDR` dynamic channel.
    #[cfg(feature = "rdpdr")]
    let prepare_printers = move |backend: &dyn ironrdp_rdpdr::RdpdrBackend, printers: &mut [RdpdrPrinter]| {
        #[cfg(all(windows, feature = "easy-print"))]
        if let Some(easy_print) = &easy_print {
            easy_print.prepare_printers(backend, printers);
        }
        #[cfg(not(all(windows, feature = "easy-print")))]
        let _ = (backend, printers);
    };
    #[cfg(feature = "rdpdr")]
    let rdpdr_channel =
        build_rdpdr_channel_with_printers(rdpdr_factory, &config.channels.rdpdr, rdpdr_policy, &prepare_printers)?
            .or_else(|| {
                config
                    .channels
                    .rdpdr
                    .enabled
                    .then(|| ironrdp_rdpdr::Rdpdr::new(Box::new(ironrdp_rdpdr::NoopRdpdrBackend), "IronRDP".to_owned()))
            });
    #[cfg(feature = "rdpdr")]
    input_sender.set_rdpdr_drive_hotplug_available(
        rdpdr_channel
            .as_ref()
            .is_some_and(ironrdp_rdpdr::Rdpdr::drive_hotplug_available),
    );

    #[cfg(any(feature = "sound", feature = "rdpdr"))]
    let rdpsnd_kind = {
        #[cfg(feature = "rdpdr")]
        let rdpdr_attached = rdpdr_channel.is_some();
        #[cfg(not(feature = "rdpdr"))]
        let rdpdr_attached = false;

        rdpsnd_backend_kind(audio_playback, rdpdr_attached)
    };

    #[cfg(feature = "sound")]
    if matches!(rdpsnd_kind, Some(RdpsndBackendKind::Playback)) {
        // `playback` is `Some` exactly when `audio_playback` holds, so the static channel and the dynamic channels drive the same backend.
        let playback = playback.expect("the shared playback backend exists when audio playback is enabled");
        connector = connector.with_static_channel(
            ironrdp_rdpsnd::client::Rdpsnd::new(Box::new(playback))
                .with_quality_mode(config.audio_quality_mode.into_rdpsnd())
                .with_clock(crate::audio::clock()),
        );
    }

    #[cfg(feature = "rdpdr")]
    if let Some(rdpdr_channel) = rdpdr_channel {
        let rdpdr_channel = if config.channels.rdpdr_dvc {
            let factory = rdpdr_factory.cloned();
            let rdpdr_config = config.channels.rdpdr.clone();
            crate::svc_transport::attach_over_dvc(
                &mut connector,
                ironrdp_rdpdr::Rdpdr::DVC_CHANNEL_NAME,
                rdpdr_channel,
                move || rebuild_rdpdr_channel(factory.as_ref(), &rdpdr_config, rdpdr_policy, &prepare_printers),
            )
            .err()
        } else {
            Some(rdpdr_channel)
        };
        if let Some(rdpdr_channel) = rdpdr_channel {
            connector = connector.with_static_channel(rdpdr_channel);
        }
    }

    // Attach CLIPRDR (clipboard redirection). The backend is built fresh per connection.
    #[cfg(feature = "clipboard")]
    if let Some(factory) = cliprdr_factory {
        let cliprdr = ironrdp_cliprdr::Cliprdr::new(factory.build_cliprdr_backend());
        let cliprdr = if config.channels.clipboard_dvc {
            let factory = factory.clone();
            crate::svc_transport::attach_over_dvc(
                &mut connector,
                ironrdp_cliprdr::DVC_CHANNEL_NAME,
                cliprdr,
                move || ironrdp_cliprdr::Cliprdr::new(factory.build_cliprdr_backend()),
            )
            .err()
        } else {
            Some(cliprdr)
        };
        if let Some(cliprdr) = cliprdr {
            connector.attach_static_channel(cliprdr);
        }
    }

    // Attach user-defined static channels from the extension registry.
    let rdpsnd_before_extensions = connector
        .static_channels
        .get_by_channel_name_key(&ChannelName::from_static(b"rdpsnd\0\0"))
        .is_some();
    for attach_sc in &config.extensions.static_channels {
        attach_sc(&mut connector, &config.properties);
    }
    let rdpsnd_after_extensions = connector
        .static_channels
        .get_by_channel_name_key(&ChannelName::from_static(b"rdpsnd\0\0"))
        .is_some();
    if !rdpsnd_before_extensions
        && config.connector.audio_playback_mode() == AudioPlaybackMode::Client
        && rdpsnd_after_extensions
    {
        connector.config.audio_playback_mode = Some(AudioPlaybackMode::Client);
    }

    // Windows servers only issue RDPDR traffic when RDPSND is also advertised.
    #[cfg(feature = "rdpdr")]
    if !rdpsnd_after_extensions && matches!(rdpsnd_kind, Some(RdpsndBackendKind::Noop)) {
        connector = connector.with_static_channel(
            ironrdp_rdpsnd::client::Rdpsnd::new(Box::new(ironrdp_rdpsnd::client::NoopRdpsndBackend))
                .with_quality_mode(config.audio_quality_mode.into_rdpsnd()),
        );
    }

    if let Some(cookie) = auto_reconnect_cookie {
        if config.remote_guard_mode.is_enabled() {
            return Err(ironrdp_connector::general_err!(
                "remote credential guard does not support auto-reconnect cookies"
            ));
        }
        connector = connector.with_auto_reconnect_cookie(cookie.clone());
    }

    Ok(connector)
}

// ── Transport-specific connect helpers ────────────────────────────────────────

pub(crate) trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite {}
pub(crate) type UpgradedFramed = ironrdp_tokio::TokioFramed<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>;
type ActiveWriter = SessionWriter<tokio::io::WriteHalf<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>>;

// mstsc's input handler reads this threshold from the `EventsAtOnce` property, whose default is 10.
const INPUT_BATCH_EVENT_LIMIT: usize = 10;

/// Decoding another ready graphics PDU can take longer than a display
/// refresh. Give queued input a few chances to catch up after a slow decode.
/// Periodically re-enable both readers even under continuous input.
#[derive(Default)]
struct InputPriority {
    deferred_turns: u8,
}

impl InputPriority {
    // INVARIANT: one turn must admit both transports after at most eight
    // deferred turns. Never wait for more input or an outstanding permit.
    const LIMIT: u8 = 8;

    fn defer_read(&mut self, input: &mpsc::Receiver<RdpInputEvent>) -> bool {
        if self.deferred_turns == Self::LIMIT || input.is_empty() {
            self.deferred_turns = 0;
            return false;
        }
        self.deferred_turns += 1;
        true
    }
}

struct FastPathInputBatcher {
    interval: Duration,
    last_send: tokio::time::Instant,
    pending: SmallVec<[FastPathInputEvent; INPUT_BATCH_EVENT_LIMIT]>,
}

impl FastPathInputBatcher {
    fn new(interval: Option<Duration>, now: tokio::time::Instant) -> Self {
        Self {
            interval: interval.unwrap_or(Duration::ZERO),
            last_send: now,
            pending: SmallVec::new(),
        }
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        (!self.pending.is_empty()).then_some(self.last_send + self.interval)
    }

    fn queue(
        &mut self,
        events: impl IntoIterator<Item = FastPathInputEvent>,
        now: tokio::time::Instant,
    ) -> Option<SmallVec<[FastPathInputEvent; INPUT_BATCH_EVENT_LIMIT]>> {
        let mut force = false;
        for event in events {
            // Pure pointer movement may wait for the interval; relative moves are batched, never merged,
            // so their deltas still add up on the server.
            force |= !matches!(
                event,
                FastPathInputEvent::MouseEvent(MousePdu {
                    flags: PointerFlags::MOVE,
                    number_of_wheel_rotation_units: 0,
                    ..
                }) | FastPathInputEvent::MouseEventRel(MouseRelPdu {
                    flags: PointerRelFlags::MOVE,
                    ..
                })
            );
            self.pending.push(event);
        }
        if force
            || self.interval.is_zero()
            || self.pending.len() >= INPUT_BATCH_EVENT_LIMIT
            || now.duration_since(self.last_send) >= self.interval
        {
            self.flush(now)
        } else {
            None
        }
    }

    fn queue_forced(
        &mut self,
        events: impl IntoIterator<Item = FastPathInputEvent>,
        now: tokio::time::Instant,
    ) -> SmallVec<[FastPathInputEvent; INPUT_BATCH_EVENT_LIMIT]> {
        self.pending.extend(events);
        self.flush(now).unwrap_or_default()
    }

    fn flush(&mut self, now: tokio::time::Instant) -> Option<SmallVec<[FastPathInputEvent; INPUT_BATCH_EVENT_LIMIT]>> {
        if self.pending.is_empty() {
            return None;
        }
        self.last_send = now;
        Some(core::mem::take(&mut self.pending))
    }
}

#[derive(Default)]
pub(crate) struct UdpTunnel {
    #[cfg(feature = "udp")]
    transport: Option<ironrdp_rdpeudp_tokio::UdpTransport>,
    #[cfg(feature = "udp")]
    setup: UdpSetup,
    #[cfg(feature = "udp")]
    bootstrap: Option<UdpBootstrapConfig>,
    #[cfg(feature = "udp")]
    attempted_protocols: Vec<ironrdp_pdu::rdp::multitransport::RequestedProtocol>,
    #[cfg(feature = "nano-side")]
    side_tunnel_settings: Option<crate::avd_nano_side::SideTunnelSettings>,
    #[cfg(feature = "nano-side")]
    side_tunnel: Option<(
        crate::avd_nano_side::SideTunnelRequest,
        crate::avd_nano_side::SideTunnelSettings,
    )>,
}

#[cfg(feature = "udp")]
#[derive(Clone)]
struct UdpBootstrapConfig {
    peer: SocketAddr,
    server_name: String,
    offer_version: ironrdp_rdpeudp::pdu::UdpVersion,
    tls: ironrdp_rdpeudp_tokio::UdpTlsConfig,
}

/// The setup of a UDP transport while it runs, started during the connection sequence or the session.
///
/// Dropping it closes the socket and stops the handshake.
#[cfg(feature = "udp")]
#[derive(Default)]
struct UdpSetup(
    Option<futures_util::future::BoxFuture<'static, (u32, ConnectorResult<ironrdp_rdpeudp_tokio::UdpTransport>)>>,
);

#[cfg(feature = "udp")]
impl UdpSetup {
    /// Waits for the setup, and returns its request ID with the transport.
    ///
    /// Cancel safe, and pending while no setup is running.
    async fn finished(&mut self) -> (u32, ConnectorResult<ironrdp_rdpeudp_tokio::UdpTransport>) {
        let Some(setup) = &mut self.0 else {
            return core::future::pending().await;
        };
        let finished = setup.await;
        self.0 = None;
        finished
    }
}

#[cfg(feature = "udp")]
impl UdpTunnel {
    /// Keeps the transport of a finished setup, and returns the result to report to the server.
    fn settle(
        &mut self,
        request_id: u32,
        result: ConnectorResult<ironrdp_rdpeudp_tokio::UdpTransport>,
    ) -> ironrdp_connector::MultitransportResult {
        match result {
            Ok(transport) => {
                self.transport = Some(transport);
                ironrdp_connector::MultitransportResult::Success
            }
            Err(error) => {
                warn!(request_id, %error, "Reliable UDP bootstrap failed; continuing with TCP");
                ironrdp_connector::MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT)
            }
        }
    }
}

#[cfg(feature = "udp")]
impl ironrdp_tokio::MultitransportSetup for UdpTunnel {
    fn start(
        &mut self,
        request: ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        request_data: &[u8],
        soft_sync: bool,
    ) -> Option<ironrdp_connector::MultitransportResult> {
        // Only the side tunnel reads the request's raw body.
        #[cfg(not(feature = "nano-side"))]
        let _ = request_data;
        let request_id = request.request_id;
        let requested_protocol = request.requested_protocol;
        let declined = Some(ironrdp_connector::MultitransportResult::Failure(
            MultitransportResponsePdu::E_ABORT,
        ));

        if self.attempted_protocols.contains(&requested_protocol) {
            warn!(
                request_id,
                ?requested_protocol,
                "Rejecting duplicate multitransport request"
            );
            return declined;
        }
        self.attempted_protocols.push(requested_protocol);

        #[cfg(feature = "nano-side")]
        if let Some(settings) = &self.side_tunnel_settings
            && soft_sync
            && let Some(side_request) = crate::avd_nano_side::SideTunnelRequest::from_request_data(request_data)
        {
            // The tunnel is set up during the session, once the client's ICE description can go over CONCTRL,
            // so the response goes out before the tunnel exists. MS-RDPBCGR 2.2.15.2 reads S_OK as a completed
            // request, but E_ABORT forbids creating the tunnel afterwards (3.2.5.15.2). The host reads S_OK only
            // as ready for Soft-Sync, and moves no channel before the tunnel is bound: see "Moving channels" in
            // `crates/ironrdp-rdpnano/PROTOCOL.md`. A Soft-Sync request for a tunnel that then fails is left
            // unanswered, which keeps the channels on the main connection.
            info!(request_id, "Multitransport request carries an ICE description");
            self.side_tunnel = Some((side_request, settings.clone()));
            return Some(ironrdp_connector::MultitransportResult::Success);
        }

        let Some(config) = self.bootstrap.clone() else {
            return declined;
        };
        if !soft_sync {
            warn!(
                request_id,
                ?requested_protocol,
                "Rejecting multitransport request without Soft-Sync"
            );
            return declined;
        }
        // INVARIANT: one setup runs at most, because only reliable UDP is set up and each protocol once.
        if requested_protocol != ironrdp_pdu::rdp::multitransport::RequestedProtocol::UdpFecR {
            warn!(
                request_id,
                ?requested_protocol,
                "Rejecting multitransport request for lossy UDP"
            );
            return declined;
        }

        self.setup = UdpSetup(Some(Box::pin(async move {
            (request_id, bootstrap_udp_transport(request, config).await)
        })));
        None
    }

    async fn finished(&mut self) -> (u32, ironrdp_connector::MultitransportResult) {
        let (request_id, result) = self.setup.finished().await;
        (request_id, self.settle(request_id, result))
    }
}

#[cfg(feature = "udp")]
async fn bootstrap_udp_transport(
    request: ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
    config: UdpBootstrapConfig,
) -> ConnectorResult<ironrdp_rdpeudp_tokio::UdpTransport> {
    // Leave time for the initial SYN and two backed-off retransmissions.
    let mut bootstrap =
        ironrdp_rdpeudp_tokio::MultitransportBootstrap::new(request).with_handshake_timeout(Duration::from_secs(4));
    let mut connection = ironrdp_rdpeudp::ConnectionConfig {
        offer_version: config.offer_version,
        ..ironrdp_rdpeudp::ConnectionConfig::default()
    };
    if config.offer_version != ironrdp_rdpeudp::pdu::UdpVersion::V3 {
        // At 180 ms RTT, a 64-packet window with a 1232-byte MTU limits
        // graphics to about 3.5 Mbit/s. Start with 512 packets in flight
        // toward us, which the connection raises further on a long path.
        // Outbound traffic still follows the peer's window.
        connection.log_window_size = 9;
    }
    bootstrap
        .connect(config.peer, config.server_name, connection, config.tls)
        .await
        .map_err(|error| {
            let failure = match error.kind() {
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::Socket(_) => "socket",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::Handshake(_) => "handshake",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::HandshakeTimeout => "handshake-timeout",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::Tls(_) => "tls",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::TlsTimeout => "tls-timeout",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::Rdpemt(_) => "rdpemt",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::TunnelTimeout => "tunnel-timeout",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::TunnelRejected { .. } => "tunnel-rejected",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::DriverPanic => "driver-panic",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::Driver(_) => "driver",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::UnsupportedProtocol { .. } => "unsupported-protocol",
                ironrdp_rdpeudp_tokio::UdpTransportErrorKind::PayloadTooLarge { .. } => "payload-too-large",
                _ => "unknown",
            };
            warn!(failure, "UDP multitransport bootstrap failed");
            ironrdp_connector::custom_err!("UDP multitransport bootstrap", error)
        })?;
    bootstrap
        .take_transport()
        .ok_or_else(|| ironrdp_connector::general_err!("successful UDP bootstrap did not produce a transport"))
}

pub(crate) type ConnectOutput = (ConnectionOutcome, UpgradedFramed, UdpTunnel);

/// Direct TCP → TLS connection (no gateway).
async fn connect_direct(
    config: &Config,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
    link: &mut Option<DeadLink>,
) -> ConnectorResult<ConnectOutput> {
    #[cfg(feature = "nano")]
    if let Some((stream, client_addr)) = crate::nano_bridge::open(config).await {
        let connector = build_connector(
            config,
            client_addr,
            (input_sender, output_event_sender),
            cliprdr_factory,
            rdpdr_factory,
            RdpdrDevicePolicy::ALLOW_ALL,
            true,
            false,
            auto_reconnect_cookie,
        )?;
        let framed = ironrdp_tokio::TokioFramed::new(stream);
        let timer = ConnectionTimer::start(config, ConnectStep::Negotiation);
        match Box::pin(security_upgrade_and_finalize(framed, connector, config, timer, None)).await {
            Ok(output) => return Ok(output),
            Err(error) => warn!(%error, "RDP connection over the Nano bridge failed; continuing over TCP"),
        }
    }

    let stream = tcp_connect_destination(config).await?;
    *link = DeadLink::watch(&stream, auto_reconnect_cookie.is_some());
    #[cfg(feature = "vmconnect")]
    let pcb_deadline = tokio::time::Instant::now() + ironrdp_vmconnect::PCB_TRANSMIT_DEADLINE;
    let client_addr = stream
        .local_addr()
        .map_err(|e| ironrdp_connector::custom_err!("get socket local address", e))?;
    let framed = ironrdp_tokio::TokioFramed::new(stream);
    #[cfg(feature = "udp")]
    let enable_udp = config.udp_transport_enabled && !config.connector.enable_standard_rdp_security && {
        #[cfg(feature = "vmconnect")]
        {
            config.vm_id().is_none()
        }
        #[cfg(not(feature = "vmconnect"))]
        {
            true
        }
    };
    #[cfg(not(feature = "udp"))]
    let enable_udp = false;
    #[cfg(feature = "udp")]
    let udp_peer = if enable_udp {
        Some(
            framed
                .get_inner()
                .0
                .peer_addr()
                .map_err(|e| ironrdp_connector::custom_err!("get socket peer address", e))?,
        )
    } else {
        None
    };

    let connector = build_connector(
        config,
        client_addr,
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        RdpdrDevicePolicy::ALLOW_ALL,
        true,
        enable_udp,
        auto_reconnect_cookie,
    )?;
    #[cfg(feature = "vmconnect")]
    if config.vm_id().is_some() {
        let timer = ConnectionTimer::start(config, ConnectStep::Preconnection);
        return Box::pin(vmconnect_handshake_and_finalize(
            framed,
            connector,
            config,
            timer,
            pcb_deadline,
        ))
        .await;
    }
    #[cfg(not(feature = "udp"))]
    let udp_peer = None;
    let timer = ConnectionTimer::start(config, ConnectStep::Negotiation);
    Box::pin(security_upgrade_and_finalize(
        framed, connector, config, timer, udp_peer,
    ))
    .await
}

/// Opens the TCP connection of a direct transport.
///
/// After a server redirection, the target's hosts are tried in order of preference.
async fn tcp_connect_destination(config: &Config) -> ConnectorResult<TcpStream> {
    #[cfg(feature = "remote-assistance")]
    if let (None, Some(assistance)) = (&config.redirection, &config.remote_assistance) {
        return connect_remote_assistance(assistance.addresses(), config.tcp_connect_attempt_timeout).await;
    }

    let port = config.destination.port();
    let hosts = config
        .redirection
        .as_ref()
        .map(|hop| hop.connect_hosts.as_slice())
        .filter(|hosts| !hosts.is_empty());
    let Some(hosts) = hosts else {
        let destination = config.initial_tcp_destination.as_ref().unwrap_or(&config.destination);
        return connect_tcp(&destination.to_string(), config.tcp_connect_attempt_timeout)
            .await
            .map_err(|e| ironrdp_connector::custom_err!("TCP connect", e));
    };

    let mut last_error = None;
    for host in hosts {
        let address = socket_address(host, port);
        match connect_tcp(&address, config.tcp_connect_attempt_timeout).await {
            Ok(stream) => {
                debug!(%host, port, "Connected to the redirection target");
                return Ok(stream);
            }
            Err(error) => {
                debug!(%host, port, %error, "Redirection target host is unreachable");
                last_error = Some(error);
            }
        }
    }
    let error = last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no redirection target host"));
    Err(ironrdp_connector::custom_err!("TCP connect", error))
}

/// Joins `host` and `port`, bracketing an IPv6 literal so the host and port stay separable.
fn socket_address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Opens the TCP connection to a Remote Assistance novice.
///
/// An invitation lists every address of the novice's machine, many of which the expert cannot reach, such as
/// link-local or private addresses of another network.
/// Like FreeRDP, the client tries them all at once and keeps the first connection that succeeds.
#[cfg(feature = "remote-assistance")]
async fn connect_remote_assistance(
    addresses: &[crate::assistance::MachineAddress],
    attempt_timeout: Option<Duration>,
) -> ConnectorResult<TcpStream> {
    let mut attempts = tokio::task::JoinSet::new();
    for address in addresses {
        let target = socket_address(&address.host, address.port);
        attempts.spawn(async move {
            let result = connect_tcp(&target, attempt_timeout).await;
            (target, result)
        });
    }

    let mut last_error = None;
    while let Some(attempt) = attempts.join_next().await {
        match attempt {
            Ok((target, Ok(stream))) => {
                debug!(%target, "Connected to the Remote Assistance novice");
                // Dropping `attempts` aborts the connections still in progress.
                return Ok(stream);
            }
            Ok((target, Err(error))) => {
                debug!(%target, %error, "Remote Assistance novice address is unreachable");
                last_error = Some(error);
            }
            Err(error) => last_error = Some(io::Error::other(error)),
        }
    }
    let error = last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no Remote Assistance address"));
    Err(ironrdp_connector::custom_err!("TCP connect", error))
}

/// Windows named-pipe RDP stream (e.g. Windows Sandbox `\\.\pipe\{VMId}`).
///
/// Opens a duplex byte-mode client pipe and runs the connector. When TLS/CredSSP are disabled
/// (Sandbox NamedPipe default), negotiation stays on PROTOCOL_RDP with ENCRYPTION_LEVEL_NONE.
#[cfg(windows)]
async fn connect_named_pipe(
    config: &Config,
    pipe_path: &str,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let path = if pipe_path.starts_with(r"\\.\pipe\") || pipe_path.starts_with(r"\\?\pipe\") {
        pipe_path.to_owned()
    } else {
        format!(r"\\.\pipe\{pipe_path}")
    };

    info!(%path, "Connecting over Windows named pipe");

    let stream = ClientOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| ironrdp_connector::custom_err!("named pipe connect", e))?;

    // Named pipes have no socket address; use a dummy loopback address for Client Info.
    let client_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let framed = ironrdp_tokio::TokioFramed::new(stream);
    let connector = build_connector(
        config,
        client_addr,
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        RdpdrDevicePolicy::ALLOW_ALL,
        true,
        false,
        auto_reconnect_cookie,
    )?;

    let timer = ConnectionTimer::start(config, ConnectStep::Negotiation);
    Box::pin(security_upgrade_and_finalize(framed, connector, config, timer, None)).await
}

/// Hyper-V socket RDP stream to a service inside a local VM (e.g. the WSLg RDP server).
///
/// The destination is the VM ID. Negotiation stays on PROTOCOL_RDP with ENCRYPTION_LEVEL_NONE,
/// which is what a server listening on `AF_VSOCK` inside the VM accepts as a local connection.
#[cfg(windows)]
async fn connect_hvsocket(
    config: &Config,
    service_id: &str,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput> {
    let vm_id = crate::hvsocket::parse_guid(config.destination.name())
        .map_err(|e| ironrdp_connector::custom_err!("Hyper-V socket VM ID", e))?;
    let service_id = crate::hvsocket::parse_guid(service_id)
        .map_err(|e| ironrdp_connector::custom_err!("Hyper-V socket service ID", e))?;

    info!(%vm_id, %service_id, "Connecting over Hyper-V socket");

    let stream = crate::hvsocket::connect(vm_id, service_id)
        .await
        .map_err(|e| ironrdp_connector::custom_err!("Hyper-V socket connect", e))?;

    // A Hyper-V socket has no IP address; use a dummy loopback address for Client Info.
    let client_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let framed = ironrdp_tokio::TokioFramed::new(stream);
    let connector = build_connector(
        config,
        client_addr,
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        RdpdrDevicePolicy::ALLOW_ALL,
        true,
        false,
        auto_reconnect_cookie,
    )?;

    let timer = ConnectionTimer::start(config, ConnectStep::Negotiation);
    Box::pin(security_upgrade_and_finalize(framed, connector, config, timer, None)).await
}

/// RDS gateway TCP → gateway auth → TLS connection.
#[cfg(feature = "gateway")]
async fn connect_gateway(
    config: &mut Config,
    gw: &crate::config::GatewayConfig,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput> {
    #[cfg(feature = "entra-auth")]
    if config.properties.get::<i64>("gatewaybrokeringtype") == Some(1) {
        // The service signs in with tokens before there is a connection to a gateway.
        config.sign_in.start();
        return crate::avd::connect_avd_gateway(
            config,
            gw,
            input_sender,
            output_event_sender,
            cliprdr_factory,
            rdpdr_factory,
            auto_reconnect_cookie,
        )
        .await;
    }

    let gw_target = gateway_connect_target(config, gw);

    let (gw_stream, client_addr) = ironrdp_mstsgu::GwClient::connect_with_port_and_certificate_validation(
        &gw_target,
        &config.connector.client_name,
        config.destination.port(),
        config.certificate_validation(),
        config.certificate_validation_callback().cloned(),
    )
    .await
    .map_err(|e| ironrdp_connector::custom_err!("GW connect", e))?;

    let tunnel_policy = gw_stream.tunnel_policy().clone();
    finish_gateway_connection(
        config,
        gw_stream,
        GatewayConnectionInfo {
            client_addr,
            tunnel_policy: GatewayTunnelPolicy::Http(tunnel_policy),
            udp_peer: None,
            timer: ConnectionTimer::start(config, ConnectStep::Negotiation),
        },
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        auto_reconnect_cookie,
    )
    .await
}

#[cfg(feature = "gateway")]
async fn connect_gateway_rpch(
    config: &Config,
    gw: &crate::config::GatewayConfig,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput> {
    let gw_target = gateway_connect_target(config, gw);
    let (gw_stream, client_addr) = ironrdp_mstsgu::RpchStream::connect_with_port_and_certificate_validation(
        &gw_target,
        &config.connector.client_name,
        config.destination.port(),
        config.certificate_validation(),
        config.certificate_validation_callback().cloned(),
    )
    .await
    .map_err(|e| ironrdp_connector::custom_err!("RPCH gateway connect", e))?;
    let redirection_flags = gw_stream.redirection_flags();
    let gw_stream = SyncGatewayStream(std::sync::Mutex::new(gw_stream));
    finish_gateway_connection(
        config,
        gw_stream,
        GatewayConnectionInfo {
            client_addr,
            tunnel_policy: GatewayTunnelPolicy::Rpch(redirection_flags),
            udp_peer: None,
            timer: ConnectionTimer::start(config, ConnectStep::Negotiation),
        },
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        auto_reconnect_cookie,
    )
    .await
}

#[cfg(feature = "gateway")]
fn gateway_connect_target(config: &Config, gw: &crate::config::GatewayConfig) -> ironrdp_mstsgu::GwConnectTarget {
    ironrdp_mstsgu::GwConnectTarget {
        gw_endpoint: gw.endpoint.clone(),
        gw_user: gw.username.clone(),
        gw_pass: gw.password.clone(),
        smart_card: gw.smart_card.clone(),
        sspi_backend: match config.sspi_backend {
            crate::config::SspiBackend::Sspi => ironrdp_mstsgu::GwSspiBackend::Sspi,
            crate::config::SspiBackend::Windows => ironrdp_mstsgu::GwSspiBackend::Windows,
        },
        server: config.destination.name().to_owned(),
        sign_in_started: Arc::clone(&config.sign_in.0),
    }
}

#[cfg(feature = "gateway")]
pub(crate) enum GatewayTunnelPolicy {
    Http(ironrdp_mstsgu::GwTunnelPolicy),
    Rpch(ironrdp_mstsgu::GwRpchRedirectionFlags),
}

#[cfg(feature = "gateway")]
pub(crate) struct GatewayConnectionInfo {
    pub(crate) client_addr: SocketAddr,
    pub(crate) tunnel_policy: GatewayTunnelPolicy,
    pub(crate) udp_peer: Option<SocketAddr>,
    /// The connection timeout, started once the tunnel or channel to the server connected.
    pub(crate) timer: ConnectionTimer,
}

#[cfg(feature = "gateway")]
pub(crate) struct SyncGatewayStream<S>(pub(crate) std::sync::Mutex<S>);

#[cfg(feature = "gateway")]
impl<S> SyncGatewayStream<S> {
    fn get_mut(&mut self) -> io::Result<&mut S> {
        self.0
            .get_mut()
            .map_err(|_| io::Error::other("gateway stream mutex poisoned"))
    }
}

#[cfg(feature = "gateway")]
impl<S: AsyncRead + Unpin> AsyncRead for SyncGatewayStream<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().get_mut() {
            Ok(stream) => Pin::new(stream).poll_read(cx, buf),
            Err(error) => Poll::Ready(Err(error)),
        }
    }
}

#[cfg(feature = "gateway")]
impl<S: AsyncWrite + Unpin> AsyncWrite for SyncGatewayStream<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut().get_mut() {
            Ok(stream) => Pin::new(stream).poll_write(cx, buf),
            Err(error) => Poll::Ready(Err(error)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().get_mut() {
            Ok(stream) => Pin::new(stream).poll_flush(cx),
            Err(error) => Poll::Ready(Err(error)),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().get_mut() {
            Ok(stream) => Pin::new(stream).poll_shutdown(cx),
            Err(error) => Poll::Ready(Err(error)),
        }
    }
}

#[cfg(feature = "gateway")]
pub(crate) async fn finish_gateway_connection<S>(
    config: &Config,
    gw_stream: S,
    connection_info: GatewayConnectionInfo,
    event_senders: (&RdpInputSender, &crate::output_channel::OutputEventSender),
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    let GatewayConnectionInfo {
        client_addr,
        tunnel_policy,
        udp_peer,
        timer,
    } = connection_info;
    let (input_sender, output_event_sender) = event_senders;
    #[cfg(any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp"))]
    let gateway_redirection_policy = match tunnel_policy {
        GatewayTunnelPolicy::Http(policy) => GatewayRedirectionPolicy::from_flags(policy.redirection_flags),
        GatewayTunnelPolicy::Rpch(flags) => GatewayRedirectionPolicy::from_rpch_flags(flags),
    };
    #[cfg(feature = "clipboard")]
    let cliprdr_factory = {
        if gateway_redirection_policy.disables_clipboard() && cliprdr_factory.is_some() {
            debug!(
                redirection_flags = ?gateway_redirection_policy.flags(),
                "Suppressing CLIPRDR due to gateway device-redirection policy"
            );
        }
        (!gateway_redirection_policy.disables_clipboard())
            .then_some(cliprdr_factory)
            .flatten()
    };
    #[cfg(feature = "rdpdr")]
    let rdpdr_policy = RdpdrDevicePolicy {
        drives: !gateway_redirection_policy.disables_drive(),
        printers: !gateway_redirection_policy.disables_printer(),
        ports: !gateway_redirection_policy.disables_port(),
    };
    #[cfg(feature = "rdpdr")]
    let rdpdr_factory = {
        if rdpdr_factory.is_some() {
            let redirection_flags = gateway_redirection_policy.flags();
            if gateway_redirection_policy.disables_all() {
                debug!(
                    ?redirection_flags,
                    "Suppressing RDPDR due to gateway device-redirection policy"
                );
            } else {
                if !rdpdr_policy.drives {
                    debug!(
                        ?redirection_flags,
                        "Suppressing RDPDR drive redirection due to gateway device-redirection policy"
                    );
                }
                if !rdpdr_policy.printers {
                    debug!(
                        ?redirection_flags,
                        "Suppressing RDPDR printer redirection due to gateway device-redirection policy"
                    );
                }
                if !rdpdr_policy.ports {
                    debug!(
                        ?redirection_flags,
                        "Suppressing RDPDR port redirection due to gateway device-redirection policy"
                    );
                }
            }
        }
        (!gateway_redirection_policy.disables_all())
            .then_some(rdpdr_factory)
            .flatten()
    };
    #[cfg(not(feature = "rdpdr"))]
    let rdpdr_policy = RdpdrDevicePolicy::ALLOW_ALL;
    #[cfg(any(feature = "usb", feature = "pnp"))]
    let pnp_allowed = {
        let allowed = !gateway_redirection_policy.disables_pnp();
        #[cfg(feature = "usb")]
        if !allowed && config.channels.usb.is_some() {
            debug!(
                redirection_flags = ?gateway_redirection_policy.flags(),
                "Suppressing URBDRC USB redirection due to gateway device-redirection policy"
            );
        }
        #[cfg(feature = "pnp")]
        if !allowed && config.channels.pnp.is_some() {
            debug!(
                redirection_flags = ?gateway_redirection_policy.flags(),
                "Suppressing PnP device redirection due to gateway device-redirection policy"
            );
        }
        allowed
    };
    #[cfg(not(any(feature = "usb", feature = "pnp")))]
    let pnp_allowed = true;
    #[cfg(not(any(feature = "clipboard", feature = "rdpdr", feature = "usb", feature = "pnp")))]
    match tunnel_policy {
        GatewayTunnelPolicy::Http(_policy) => {}
        GatewayTunnelPolicy::Rpch(_flags) => {}
    }

    let framed = ironrdp_tokio::TokioFramed::new(gw_stream);

    let connector = build_connector(
        config,
        client_addr,
        (input_sender, output_event_sender),
        cliprdr_factory,
        rdpdr_factory,
        rdpdr_policy,
        pnp_allowed,
        udp_peer.is_some(),
        auto_reconnect_cookie,
    )?;
    #[cfg(feature = "vmconnect")]
    if config.vm_id().is_some() {
        // The Hyper-V TCP connection is created by the gateway during channel-create, so
        // the MS-RDPEPS PCB deadline starts once that channel is established.
        let pcb_deadline = tokio::time::Instant::now() + ironrdp_vmconnect::PCB_TRANSMIT_DEADLINE;
        return Box::pin(vmconnect_handshake_and_finalize(
            framed,
            connector,
            config,
            timer,
            pcb_deadline,
        ))
        .await;
    }
    Box::pin(security_upgrade_and_finalize(
        framed, connector, config, timer, udp_peer,
    ))
    .await
}

/// RDCleanPath WebSocket → RDCleanPath handshake connection.
async fn connect_rdcleanpath_transport(
    config: &Config,
    rdcp: &RDCleanPathConfig,
    input_sender: &RdpInputSender,
    output_event_sender: &crate::output_channel::OutputEventSender,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ConnectOutput> {
    if config.remote_guard_mode.is_enabled() {
        return Err(ironrdp_connector::general_err!(
            "remote credential guard requires a validated TLS connection to the RDP server and is not supported with RDCleanPath"
        ));
    }
    let hostname = rdcp
        .url
        .host_str()
        .ok_or_else(|| ironrdp_connector::general_err!("host missing from the URL"))?;
    let port = rdcp.url.port_or_known_default().unwrap_or(443);

    let socket = TcpStream::connect((hostname, port))
        .await
        .map_err(|e| ironrdp_connector::custom_err!("TCP connect", e))?;
    socket
        .set_nodelay(true)
        .map_err(|e| ironrdp_connector::custom_err!("set TCP_NODELAY", e))?;
    let client_addr = socket
        .local_addr()
        .map_err(|e| ironrdp_connector::custom_err!("get socket local address", e))?;

    let (ws, _) = tokio_tungstenite::client_async_tls(rdcp.url.as_str(), socket)
        .await
        .map_err(|e| ironrdp_connector::custom_err!("WS connect", e))?;
    let ws = crate::ws::websocket_compat(ws);
    let mut framed = ironrdp_tokio::TokioFramed::new(ws);
    let timer = ConnectionTimer::start(config, ConnectStep::RdCleanPathHandshake);
    Box::pin(timer.bound(async {
        let mut connector = build_connector(
            config,
            client_addr,
            (input_sender, output_event_sender),
            cliprdr_factory,
            rdpdr_factory,
            RdpdrDevicePolicy::ALLOW_ALL,
            true,
            false,
            auto_reconnect_cookie,
        )?;

        let destination = config.destination.to_string();
        let mut network_client = ReqwestNetworkClient::new();
        let server_name = ironrdp_connector::ServerName::from(&config.destination);
        let (upgraded, server_public_key, server_certificate) = rdcleanpath_handshake(
            &mut framed,
            &mut connector,
            &mut network_client,
            RDCleanPathHandshakeParams {
                server_name: server_name.clone(),
                destination,
                proxy_auth_token: rdcp.auth_token.clone(),
                #[cfg(feature = "vmconnect")]
                vmconnect: config
                    .vm_id()
                    .zip(config.vmconnect_mode())
                    .map(|(id, mode)| (id.to_owned(), mode)),
                kerberos_config: config.kerberos_config.clone(),
            },
        )
        .await?;
        // UNTESTED: the target certificate is checked before `connect_finalize`, which presents the RDSTLS password.
        // Checking it later would hand the password to a server other than the reported target.
        // When changing this function, keep the check between the RDCleanPath handshake and `connect_finalize`.
        check_target_certificate(config, || Ok(server_certificate))?;

        timer.enter(ConnectStep::Finalization);
        let connection_result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut network_client,
            server_name,
            server_public_key,
            config.kerberos_config.clone(),
        )
        .await?;

        let (ws, leftover_bytes) = framed.into_inner();
        let erased_stream: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(ws);
        let upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(erased_stream, leftover_bytes);

        Ok((connection_result, upgraded_framed, UdpTunnel::default()))
    }))
    .await
}

// ── Shared security upgrade + finalize ────────────────────────────────────────

/// After X.224 negotiation, either perform TLS (enhanced security) or mark a no-op upgrade
/// for standard RDP security / plain local transports (Windows Sandbox named pipe).
async fn security_upgrade_and_finalize<S>(
    mut framed: ironrdp_tokio::TokioFramed<S>,
    mut connector: ironrdp_connector::ClientConnector,
    config: &Config,
    timer: ConnectionTimer,
    #[cfg_attr(
        not(feature = "udp"),
        expect(
            unused_variables,
            reason = "the UDP endpoint is used only when UDP support is compiled in"
        )
    )]
    udp_peer: Option<SocketAddr>,
) -> ConnectorResult<ConnectOutput>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    timer.enter(ConnectStep::Negotiation);
    Box::pin(timer.bound(async {
        let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;

        // Only the explicit standard-RDP opt-in (NamedPipe / local plain transports) skips TLS.
        // A bare `enable_tls = false` + `enable_credssp = false` still fails earlier in the connector.
        if config.connector.enable_standard_rdp_security
            && !config.connector.enable_tls
            && !config.connector.enable_credssp
        {
            // Such a configuration requests standard RDP security only, except for an RDSTLS redirection, which requests
            // RDSTLS and TLS; skipping TLS for either would send the redirection password in the clear.
            // UNTESTED: a selection other than standard RDP security ends the connection here. Only a named pipe
            // transport, built on Windows, reaches this branch, so no test does; when changing it, check that no
            // selection that implies TLS continues without it.
            if let ironrdp_connector::ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } =
                connector.state
                && !selected_protocol.is_standard_rdp_security()
            {
                return Err(ironrdp_connector::reason_err!(
                    "Initiation",
                    "the server selected {selected_protocol}, which needs TLS, on a transport configured without it"
                ));
            }
            debug!("Skipping TLS upgrade (standard RDP security / plain transport)");
            let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
            let (stream, leftover_bytes) = framed.into_inner();
            let erased_stream: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(stream);
            let mut upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(erased_stream, leftover_bytes);

            timer.enter(ConnectStep::Finalization);
            let connection_result = ironrdp_tokio::connect_finalize(
                upgraded,
                connector,
                &mut upgraded_framed,
                &mut ReqwestNetworkClient::new(),
                (&config.destination).into(),
                Vec::new(),
                config.kerberos_config.clone(),
            )
            .await?;

            return Ok((connection_result, upgraded_framed, UdpTunnel::default()));
        }

        debug!("TLS upgrade");
        timer.enter(ConnectStep::TlsUpgrade);

        let (initial_stream, leftover_bytes) = framed.into_inner();

        // The UDP transport presents the same server certificate, so it is validated the same way.
        let callback =
            redirection_certificate_callback(config).or_else(|| config.certificate_validation_callback().cloned());
        let tls_upgrade = if let Some(callback) = callback.clone() {
            ironrdp_tls::upgrade_with_certificate_validation_callback_for_endpoint(
                initial_stream,
                config.destination.name(),
                &config.destination.to_string(),
                callback,
            )
            .await
        } else {
            ironrdp_tls::upgrade_with_certificate_validation(
                initial_stream,
                config.destination.name(),
                config.certificate_validation(),
            )
            .await
        };
        let (tls_stream, tls_cert) = tls_upgrade.map_err(|e| ironrdp_connector::custom_err!("TLS upgrade", e))?;
        check_target_certificate(config, || {
            use x509_cert::der::Encode as _;

            tls_cert
                .to_der()
                .map_err(|e| ironrdp_connector::custom_err!("server certificate encoding", e))
        })?;

        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);

        let erased_stream: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(tls_stream);
        let mut upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(erased_stream, leftover_bytes);

        #[cfg(feature = "entra-auth")]
        if let Some(auth) = &config.entra_auth {
            timer.enter(ConnectStep::EntraAuthentication);
            perform_entra_auth(&mut upgraded_framed, &mut connector, auth).await?;
        }

        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .ok_or_else(|| ironrdp_connector::general_err!("unable to extract tls server public key"))?
            .to_owned();
        timer.enter(ConnectStep::Finalization);

        #[cfg(feature = "udp")]
        let udp_tls = ironrdp_rdpeudp_tokio::UdpTlsConfig {
            certificate_validation: config.certificate_validation,
            certificate_validation_callback: callback,
            certificate_validation_endpoint: config.destination.to_string(),
        };
        #[cfg(feature = "nano-side")]
        let side_tunnel_settings = if crate::avd_nano_side::enabled(&config.properties) {
            use x509_cert::der::Encode as _;

            Some(crate::avd_nano_side::SideTunnelSettings {
                server_name: config.destination.name().to_owned(),
                tls: udp_tls.clone(),
                main_server_certificate: tls_cert
                    .to_der()
                    .map_err(|e| ironrdp_connector::custom_err!("server certificate encoding", e))?,
            })
        } else {
            None
        };
        #[cfg(feature = "nano-side")]
        let multitransport = udp_peer.is_some() || side_tunnel_settings.is_some();
        #[cfg(all(feature = "udp", not(feature = "nano-side")))]
        let multitransport = udp_peer.is_some();
        #[cfg(feature = "udp")]
        if multitransport {
            let mut udp_tunnel = UdpTunnel {
                bootstrap: udp_peer.map(|udp_peer| UdpBootstrapConfig {
                    peer: udp_peer,
                    server_name: config.destination.name().to_owned(),
                    offer_version: config.udp_offer_version,
                    tls: udp_tls,
                }),
                #[cfg(feature = "nano-side")]
                side_tunnel_settings,
                ..Default::default()
            };
            let connection_result = ironrdp_tokio::connect_finalize_with_background_multitransport(
                upgraded,
                connector,
                &mut upgraded_framed,
                &mut ReqwestNetworkClient::new(),
                (&config.destination).into(),
                server_public_key,
                config.kerberos_config.clone(),
                &mut udp_tunnel,
            )
            .await?;
            return Ok((connection_result, upgraded_framed, udp_tunnel));
        }

        let connection_result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut upgraded_framed,
            &mut ReqwestNetworkClient::new(),
            (&config.destination).into(),
            server_public_key,
            config.kerberos_config.clone(),
        )
        .await?;

        Ok((connection_result, upgraded_framed, UdpTunnel::default()))
    }))
    .await
}

/// Validation callback that accepts the target certificate reported by a server redirection
/// ([MS-RDPBCGR] 2.2.13.1.2), on top of the configured validation.
///
/// Returns `None` when no target certificate is known or validation is disabled anyway.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn redirection_certificate_callback(config: &Config) -> Option<ironrdp_tls::CertificateValidationCallback> {
    #[cfg(feature = "entra-auth")]
    if config.entra_auth.is_some() && config.properties.get::<i64>("gatewaybrokeringtype") != Some(1) {
        return None;
    }
    let target_certificate = config.redirection.as_ref()?.target_certificate.clone()?;
    // The native-tls backend rejects validation callbacks, so it keeps ordinary strict validation.
    if cfg!(feature = "native-tls") || config.certificate_validation() != ironrdp_tls::CertificateValidation::Strict {
        return None;
    }
    let fallback = config.certificate_validation_callback().cloned();
    Some(Arc::new(move |certificate: &[u8], endpoint: &str, error: &str| {
        if certificate == target_certificate.as_slice() {
            info!(%endpoint, %error, "Accepting the target certificate reported by the redirecting server");
            return true;
        }
        fallback
            .as_ref()
            .is_some_and(|callback| callback(certificate, endpoint, error))
    }))
}

/// Compares the certificate a redirection target presents with the one the redirecting server reported.
///
/// [MS-RDPBCGR] 5.4.5.3.1 requires them to be identical.
/// A mismatch ends an RDSTLS hop before its password is presented: unlike CredSSP, RDSTLS does not bind the password
/// to the server key, so any server that completes the TLS handshake could replay it to the target.
/// Other hops only report a mismatch.
///
/// `certificate` yields the DER encoding of the presented certificate; it is called only when there is a reported
/// certificate to compare with, so connections without one never encode theirs.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
fn check_target_certificate(
    config: &Config,
    certificate: impl FnOnce() -> ConnectorResult<Vec<u8>>,
) -> ConnectorResult<()> {
    let Some(hop) = config.redirection.as_ref() else {
        return Ok(());
    };
    let Some(expected) = hop.target_certificate.as_deref() else {
        return Ok(());
    };
    if certificate()? == expected {
        return Ok(());
    }
    if hop.rdstls_redirection_guid.is_some() {
        return Err(ironrdp_connector::reason_err!(
            "Redirect",
            "the RDSTLS redirection target presented a certificate other than the one the redirecting server reported"
        ));
    }
    warn!(
        server = %config.destination,
        "The redirection target presented a certificate other than the one the redirecting server reported"
    );
    Ok(())
}

#[cfg(feature = "entra-auth")]
async fn perform_entra_auth<S>(
    framed: &mut ironrdp_tokio::TokioFramed<S>,
    connector: &mut ironrdp_connector::ClientConnector,
    auth: &crate::entra::EntraAuthSession,
) -> ConnectorResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    use ironrdp_tokio::{FramedWrite as _, single_sequence_step};
    use zeroize::Zeroize as _;

    let aad_nonce = acquire_entra_aad_nonce(auth).await?;
    let mut output = WriteBuf::new();
    while connector.should_perform_entra_auth() {
        if let Some(server_nonce) = connector.entra_server_nonce().map(str::to_owned) {
            let assertion = auth.assertion(&server_nonce, &aad_nonce).await.map_err(|error| {
                <ironrdp_connector::ConnectorError as ironrdp_connector::ConnectorErrorExt>::reason(
                    "create Entra RDP assertion",
                    error.to_string(),
                )
            })?;
            let written = connector.submit_entra_assertion(assertion.as_str(), &mut output)?;
            if let Some(size) = written.size() {
                debug_assert_eq!(size, output.filled_len());
                let write_result = framed.write_all(output.filled()).await;
                output.filled_mut().zeroize();
                output.clear();
                write_result.map_err(|error| {
                    ironrdp_connector::custom_err!("write Entra RDS AAD authentication request", error)
                })?;
            }
        } else {
            single_sequence_step(framed, connector, &mut output).await?;
            output.filled_mut().zeroize();
            output.clear();
        }
    }

    Ok(())
}

#[cfg(feature = "entra-auth")]
async fn acquire_entra_aad_nonce(auth: &crate::entra::EntraAuthSession) -> ConnectorResult<String> {
    auth.acquire_aad_nonce().await.map_err(|error| {
        <ironrdp_connector::ConnectorError as ironrdp_connector::ConnectorErrorExt>::reason(
            "acquire Entra AAD nonce",
            error.to_string(),
        )
    })
}

/// Hyper-V console connect via ironrdp-vmconnect, then shared RDP tail.
///
/// Like `security_upgrade_and_finalize`, it runs under the timer its transport started, entering its own first step.
/// Over a DirectStream data channel, that timer has already bounded the graphics setup, as it does for the RDP security
/// upgrade.
#[cfg(feature = "vmconnect")]
async fn vmconnect_handshake_and_finalize<S>(
    mut framed: ironrdp_tokio::TokioFramed<S>,
    mut connector: ironrdp_connector::ClientConnector,
    config: &Config,
    timer: ConnectionTimer,
    pcb_deadline: tokio::time::Instant,
) -> ConnectorResult<ConnectOutput>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    let vm_id = config
        .vm_id()
        .ok_or_else(|| ironrdp_connector::general_err!("vmconnect path requires a VM ID"))?;
    let mode = config
        .vmconnect_mode()
        .ok_or_else(|| ironrdp_connector::general_err!("vmconnect path requires a console mode"))?;

    timer.enter(ConnectStep::Preconnection);
    Box::pin(timer.bound(async {
        // MS-RDPEPS: complete PCB within ten seconds of TCP connection creation.
        let pcb_sent = tokio::time::timeout_at(
            pcb_deadline,
            ironrdp_vmconnect::send_preconnection_blob(&mut framed, vm_id, mode),
        )
        .await
        .map_err(|_| ironrdp_connector::general_err!("timed out writing preconnection blob"))??;

        debug!("TLS upgrade");
        timer.enter(ConnectStep::TlsUpgrade);

        let (initial_stream, leftover_bytes) = framed.into_inner();
        let (tls_stream, tls_cert) = ironrdp_tls::upgrade(initial_stream, config.destination.name())
            .await
            .map_err(|e| ironrdp_connector::custom_err!("TLS upgrade", e))?;

        let erased_stream: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(tls_stream);
        let mut upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(erased_stream, leftover_bytes);

        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .ok_or_else(|| ironrdp_connector::general_err!("unable to extract tls server public key"))?
            .to_owned();

        let mut network_client = ReqwestNetworkClient::new();
        let server_name = ironrdp_connector::ServerName::from(&config.destination);
        timer.enter(ConnectStep::Finalization);
        #[cfg(windows)]
        let upgraded = if config.vmconnect_current_user() {
            ironrdp_vmconnect::connect_front_with_current_user(
                pcb_sent,
                &mut upgraded_framed,
                &mut connector,
                server_name.clone(),
                &server_public_key,
            )
            .await?
        } else {
            ironrdp_vmconnect::connect_front(
                pcb_sent,
                &mut upgraded_framed,
                &mut connector,
                &mut network_client,
                server_name.clone(),
                &server_public_key,
                config.kerberos_config.clone(),
            )
            .await?
        };
        #[cfg(not(windows))]
        let upgraded = ironrdp_vmconnect::connect_front(
            pcb_sent,
            &mut upgraded_framed,
            &mut connector,
            &mut network_client,
            server_name.clone(),
            &server_public_key,
            config.kerberos_config.clone(),
        )
        .await?;

        let connection_result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut upgraded_framed,
            &mut network_client,
            server_name,
            server_public_key,
            config.kerberos_config.clone(),
        )
        .await?;

        Ok((connection_result, upgraded_framed, UdpTunnel::default()))
    }))
    .await
}

// ── RDCleanPath handshake ─────────────────────────────────────────────────────

struct RDCleanPathHandshakeParams {
    server_name: ironrdp_connector::ServerName,
    destination: String,
    proxy_auth_token: String,
    #[cfg(feature = "vmconnect")]
    vmconnect: Option<(String, ironrdp_vmconnect::Mode)>,
    kerberos_config: Option<ironrdp_connector::credssp::KerberosConfig>,
}

async fn rdcleanpath_handshake<S, N>(
    framed: &mut ironrdp_tokio::Framed<S>,
    connector: &mut ironrdp_connector::ClientConnector,
    network_client: &mut N,
    params: RDCleanPathHandshakeParams,
) -> ConnectorResult<(ironrdp_tokio::Upgraded, Vec<u8>, Vec<u8>)>
where
    S: ironrdp_tokio::FramedRead + FramedWrite,
    N: ironrdp_tokio::NetworkClient,
{
    use ironrdp_connector::Sequence as _;
    use x509_cert::der::Decode as _;

    #[derive(Clone, Copy, Debug)]
    struct RDCleanPathHint;
    const RDCLEANPATH_HINT: RDCleanPathHint = RDCleanPathHint;

    impl ironrdp_pdu::PduHint for RDCleanPathHint {
        fn find_size(&self, bytes: &[u8]) -> ironrdp_core::DecodeResult<Option<(bool, usize)>> {
            match ironrdp_rdcleanpath::RDCleanPathPdu::detect(bytes) {
                ironrdp_rdcleanpath::DetectionResult::Detected { total_length, .. } => Ok(Some((true, total_length))),
                ironrdp_rdcleanpath::DetectionResult::NotEnoughBytes => Ok(None),
                ironrdp_rdcleanpath::DetectionResult::Failed => {
                    Err(ironrdp_core::other_err!("RDCleanPathHint", "detection failed"))
                }
            }
        }
    }

    let RDCleanPathHandshakeParams {
        server_name,
        destination,
        proxy_auth_token,
        #[cfg(feature = "vmconnect")]
        vmconnect,
        kerberos_config,
    } = params;

    #[cfg(feature = "vmconnect")]
    let request_vmconnect = vmconnect.is_some();
    #[cfg(not(feature = "vmconnect"))]
    let request_vmconnect = false;

    let mut buf = WriteBuf::new();
    info!("Begin RDCleanPath connection procedure");

    {
        let rdcleanpath_req = {
            #[cfg(feature = "vmconnect")]
            if let Some((vm_id, mode)) = vmconnect {
                let pcb_payload = ironrdp_vmconnect::preconnection_blob_payload(&vm_id, mode)?;
                ironrdp_rdcleanpath::RDCleanPathPdu::new_vmconnect_request(destination, proxy_auth_token, pcb_payload)
                    .map_err(|e| ironrdp_connector::custom_err!("build VMConnect RDCleanPath request", e))?
            } else {
                build_ordinary_rdcleanpath_request(connector, &mut buf, destination, proxy_auth_token)?
            }
            #[cfg(not(feature = "vmconnect"))]
            {
                build_ordinary_rdcleanpath_request(connector, &mut buf, destination, proxy_auth_token)?
            }
        };
        debug!(
            destination = ?rdcleanpath_req.destination,
            has_preconnection_blob = rdcleanpath_req.preconnection_blob.is_some(),
            has_x224_connection_pdu = rdcleanpath_req.x224_connection_pdu.is_some(),
            "Send RDCleanPath request"
        );
        let rdcleanpath_req = rdcleanpath_req
            .to_der()
            .map_err(|e| ironrdp_connector::custom_err!("encode RDCleanPath request", e))?;
        framed
            .write_all(&rdcleanpath_req)
            .await
            .map_err(|e| ironrdp_connector::custom_err!("couldn't write RDCleanPath request", e))?;
    }

    {
        let rdcleanpath_res = framed
            .read_by_hint(&RDCLEANPATH_HINT)
            .await
            .map_err(|e| ironrdp_connector::custom_err!("read RDCleanPath response", e))?;
        let rdcleanpath_res = ironrdp_rdcleanpath::RDCleanPathPdu::from_der(&rdcleanpath_res)
            .map_err(|e| ironrdp_connector::custom_err!("decode RDCleanPath response", e))?;
        debug!(message = ?rdcleanpath_res, "Received RDCleanPath PDU");

        let (x224_connection_response, server_cert_chain) = match (
            request_vmconnect,
            rdcleanpath_res
                .into_message()
                .map_err(|e| ironrdp_connector::custom_err!("invalid RDCleanPath PDU", e))?,
        ) {
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::Request { .. })
            | (_, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectRequest { .. }) => {
                return Err(ironrdp_connector::general_err!(
                    "received unexpected RDCleanPath type (request)"
                ));
            }
            (
                false,
                ironrdp_rdcleanpath::RDCleanPathMessage::Response {
                    x224_connection_response,
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (Some(x224_connection_response), server_cert_chain),
            (
                true,
                ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse {
                    server_cert_chain,
                    server_addr: _,
                },
            ) => (None, server_cert_chain),
            (true, ironrdp_rdcleanpath::RDCleanPathMessage::Response { .. }) => {
                return Err(ironrdp_connector::general_err!(
                    "response from RDCleanPath includes X.224 for a VMConnect request"
                ));
            }
            (false, ironrdp_rdcleanpath::RDCleanPathMessage::VmConnectResponse { .. }) => {
                return Err(ironrdp_connector::general_err!(
                    "response from RDCleanPath is missing X.224 for an ordinary request"
                ));
            }
            (_, ironrdp_rdcleanpath::RDCleanPathMessage::GeneralErr(error)) => {
                return Err(ironrdp_connector::custom_err!("received RDCleanPath error", error));
            }
            (
                _,
                ironrdp_rdcleanpath::RDCleanPathMessage::NegotiationErr {
                    x224_connection_response,
                },
            ) => {
                if let Ok(x224_confirm) = ironrdp_core::decode::<
                    ironrdp_pdu::x224::X224<ironrdp_pdu::nego::ConnectionConfirm>,
                >(&x224_connection_response)
                {
                    if let ironrdp_pdu::nego::ConnectionConfirm::Failure { code } = x224_confirm.0 {
                        let negotiation_failure = ironrdp_connector::NegotiationFailure::from(code);
                        return Err(ironrdp_connector::ConnectorError::new(
                            "RDP negotiation failed",
                            ironrdp_connector::ConnectorErrorKind::Negotiation(negotiation_failure),
                        ));
                    }
                }
                return Err(ironrdp_connector::general_err!(
                    "received RDCleanPath negotiation error"
                ));
            }
        };

        let server_cert = server_cert_chain
            .into_iter()
            .next()
            .ok_or_else(|| ironrdp_connector::general_err!("server cert chain missing from rdcleanpath response"))?;

        let cert = x509_cert::Certificate::from_der(server_cert.as_bytes())
            .map_err(|e| ironrdp_connector::custom_err!("server cert decode", e))?;

        let server_public_key = cert
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .as_bytes()
            .ok_or_else(|| ironrdp_connector::general_err!("subject public key BIT STRING is not aligned"))?
            .to_owned();

        let upgraded = match x224_connection_response {
            Some(x224_connection_response) => {
                let ironrdp_connector::ClientConnectorState::ConnectionInitiationWaitConfirm { .. } = connector.state
                else {
                    return Err(ironrdp_connector::general_err!(
                        "invalid connector state (wait confirm)"
                    ));
                };
                debug_assert!(connector.next_pdu_hint().is_some());

                buf.clear();
                let written = connector.step(x224_connection_response.as_bytes(), None, &mut buf)?;
                debug_assert!(written.is_nothing());

                let should_upgrade = ironrdp_tokio::skip_connect_begin(connector);
                ironrdp_tokio::mark_as_upgraded(should_upgrade, connector)
            }
            None => {
                #[cfg(feature = "vmconnect")]
                {
                    ironrdp_vmconnect::connect_front(
                        ironrdp_vmconnect::pcb_sent_via_proxy(),
                        framed,
                        connector,
                        network_client,
                        server_name,
                        &server_public_key,
                        kerberos_config,
                    )
                    .await?
                }
                #[cfg(not(feature = "vmconnect"))]
                {
                    let _ = (framed, network_client, server_name, kerberos_config);
                    return Err(ironrdp_connector::general_err!(
                        "vmconnect response from RDCleanPath requires the vmconnect feature"
                    ));
                }
            }
        };

        Ok((upgraded, server_public_key, server_cert.as_bytes().to_vec()))
    }
}

fn build_ordinary_rdcleanpath_request(
    connector: &mut ironrdp_connector::ClientConnector,
    buf: &mut WriteBuf,
    destination: String,
    proxy_auth_token: String,
) -> ConnectorResult<ironrdp_rdcleanpath::RDCleanPathPdu> {
    use ironrdp_connector::Sequence as _;

    let ironrdp_connector::ClientConnectorState::ConnectionInitiationSendRequest = connector.state else {
        return Err(ironrdp_connector::general_err!(
            "invalid connector state (send request)"
        ));
    };
    debug_assert!(connector.next_pdu_hint().is_none());
    let written = connector.step_no_input(buf)?;
    let x224_pdu_len = written.size().expect("written size");
    debug_assert_eq!(x224_pdu_len, buf.filled_len());
    let x224_pdu = buf.filled().to_vec();
    ironrdp_rdcleanpath::RDCleanPathPdu::new_request(x224_pdu, destination, proxy_auth_token, None)
        .map_err(|e| ironrdp_connector::custom_err!("new RDCleanPath request", e))
}

// ── Active session ────────────────────────────────────────────────────────────

enum RdpControlFlow {
    ReconnectWithNewSize {
        width: u16,
        height: u16,
        /// The monitor layout to advertise on reconnection, when the request carried one.
        monitor_layout: Option<ClientMonitorData>,
        reason: DisplayResizeFallbackReason,
    },
    TransportFailure(SessionError),
    TerminatedGracefully(GracefulDisconnectReason),
    ServerErrorInfo {
        reason: GracefulDisconnectReason,
        error_info: ironrdp_pdu::rdp::server_error_info::ErrorInfo,
    },
    /// The server sent a Server Redirection PDU during the session.
    ServerRedirection(Box<ServerRedirectionPdu>),
}

/// Per-second session performance counters, enabled with `IRONRDP_LOG=ironrdp_perf=debug` so
/// transports (TCP vs reliable UDP) can be compared from the log alone.
///
/// `busy_pct` is PDU decoding, which includes painting graphics pipeline updates on the host's
/// framebuffer, `convert_pct` converting everything else drawn for the host, and `present_pct`
/// the host's own presenting as it reports it through
/// [`Framebuffer::record_present`](crate::framebuffer::Framebuffer::record_present).
struct PerfCounters {
    started: Instant,
    last_report: Instant,
    tcp_bytes: u64,
    udp_bytes: u64,
    tcp_bytes_total: u64,
    udp_bytes_total: u64,
    /// Time spent decoding/processing inbound PDUs since the last report.
    busy: Duration,
    busy_total: Duration,
    /// Time spent converting decoded graphics for the host since the last report.
    convert: Duration,
    last_frames: u32,
    frames_total: u64,
}

impl PerfCounters {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_report: now,
            tcp_bytes: 0,
            udp_bytes: 0,
            tcp_bytes_total: 0,
            udp_bytes_total: 0,
            busy: Duration::ZERO,
            busy_total: Duration::ZERO,
            convert: Duration::ZERO,
            last_frames: 0,
            frames_total: 0,
        }
    }

    fn count_frames(&mut self, decoded: u32) -> u32 {
        // A new graphics channel restarts the server-relative counter. Preserve
        // the session total without reporting a four-billion-frame interval.
        let delta = decoded.checked_sub(self.last_frames).unwrap_or(decoded);
        self.last_frames = decoded;
        self.frames_total = self.frames_total.saturating_add(u64::from(delta));
        delta
    }

    #[expect(
        clippy::as_conversions,
        reason = "u64-to-f64 loses precision only above 2^53 bytes, acceptable for a log line"
    )]
    fn report_if_due(
        &mut self,
        active_stage: &ActiveStage,
        framebuffer: Option<&SharedFramebuffer>,
        graphics: Option<&GraphicsThread>,
    ) {
        let elapsed = self.last_report.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let present = framebuffer.map_or(Duration::ZERO, SharedFramebuffer::take_present_time);
        let frames_decoded = match graphics {
            Some(graphics) => {
                self.account_graphics(graphics.take_busy_time());
                graphics.frames_decoded()
            }
            None => active_stage
                .get_dvc::<GraphicsPipelineClient>()
                .map_or(0, |gfx| gfx.processor().total_frames_decoded()),
        };
        let frames = self.count_frames(frames_decoded);
        let secs = elapsed.as_secs_f64();
        let bytes = self.tcp_bytes + self.udp_bytes;
        let transport = if active_stage.reliable_udp_dvc_tunnel_in_use() {
            "udp"
        } else {
            "tcp"
        };
        let uptime = self.started.elapsed().as_secs_f64();
        debug!(
            target: "ironrdp_perf",
            transport,
            fps = format_args!("{:.1}", f64::from(frames) / secs),
            kbps = format_args!("{:.0}", bytes as f64 * 8.0 / 1000.0 / secs),
            busy_pct = format_args!("{:.1}", self.busy.as_secs_f64() * 100.0 / secs),
            convert_pct = format_args!("{:.1}", self.convert.as_secs_f64() * 100.0 / secs),
            present_pct = format_args!("{:.1}", present.as_secs_f64() * 100.0 / secs),
            tcp_bytes = self.tcp_bytes,
            udp_bytes = self.udp_bytes,
            frames_total = self.frames_total,
            avg_fps = format_args!("{:.1}", self.frames_total as f64 / uptime.max(1e-3)),
            mb_total = format_args!("{:.2}", (self.tcp_bytes_total + self.udp_bytes_total) as f64 / 1e6),
            busy_total_ms = self.busy_total.as_millis(),
            uptime_s = format_args!("{uptime:.0}"),
            "session perf"
        );
        self.tcp_bytes = 0;
        self.udp_bytes = 0;
        self.busy = Duration::ZERO;
        self.convert = Duration::ZERO;
        self.last_report = Instant::now();
    }

    fn account_graphics(&mut self, busy: Duration) {
        self.busy += busy;
        self.busy_total += busy;
    }

    fn account_conversion(&mut self, elapsed: Duration) {
        self.convert += elapsed;
    }

    fn account_tcp(&mut self, len: usize, busy: Duration) {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        self.tcp_bytes += len;
        self.tcp_bytes_total += len;
        self.busy += busy;
        self.busy_total += busy;
    }

    fn account_udp(&mut self, len: usize, busy: Duration) {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        self.udp_bytes += len;
        self.udp_bytes_total += len;
        self.busy += busy;
        self.busy_total += busy;
    }
}

struct ActiveSessionIteration {
    outputs: Vec<ActiveStageOutput>,
    dvc_batch: Option<DvcMessageBatch>,
    /// Batches of tunneled dynamic channels sent after `dvc_batch`, each on its own channel's tunnel.
    more_dvc_batches: Vec<DvcMessageBatch>,
    /// The tunnel the DVC batch answers a request from. MS-RDPEDYC responses go back on the
    /// transport their request arrived on, which the Soft-Sync routing table cannot tell for a
    /// Create Request received on the tunnel and declined: that channel is never bound.
    reply_tunnel: Option<SoftSyncTunnelType>,
}

impl ActiveSessionIteration {
    fn outputs(outputs: Vec<ActiveStageOutput>) -> Self {
        Self {
            outputs,
            dvc_batch: None,
            more_dvc_batches: Vec::new(),
            reply_tunnel: None,
        }
    }

    fn dvc(dvc_batch: DvcMessageBatch) -> Self {
        Self {
            outputs: Vec::new(),
            dvc_batch: Some(dvc_batch),
            more_dvc_batches: Vec::new(),
            reply_tunnel: None,
        }
    }

    fn with_outputs(dvc_batch: DvcMessageBatch, outputs: Vec<ActiveStageOutput>) -> Self {
        Self {
            outputs,
            dvc_batch: Some(dvc_batch),
            more_dvc_batches: Vec::new(),
            reply_tunnel: None,
        }
    }

    fn tunnel(
        tunnel_type: SoftSyncTunnelType,
        (dvc_batch, outputs): (DvcMessageBatch, Vec<ActiveStageOutput>),
    ) -> Self {
        Self {
            outputs,
            dvc_batch: Some(dvc_batch),
            more_dvc_batches: Vec::new(),
            reply_tunnel: Some(tunnel_type),
        }
    }

    /// An iteration sending a static channel protocol's messages on the transport carrying it.
    fn channel(outgoing: Option<crate::svc_transport::Outgoing>) -> Self {
        Self::outputs(Vec::new()).with_channel(outgoing)
    }

    /// Adds what the graphics thread did, ahead of the outputs so far, and returns the part without outputs.
    ///
    /// A reset replaces `image`, which `graphics` then paints for.
    fn add_graphics(&mut self, graphics: &GraphicsThread, image: &mut DecodedImage) -> SessionResult<GraphicsUpdates> {
        let mut updates = graphics.take_updates()?;
        if let Some((width, height)) = updates.reset {
            *image = graphics.new_image(width, height);
        }
        self.more_dvc_batches.append(&mut updates.replies);
        if !updates.window_updates.is_empty() {
            let windows = core::mem::take(&mut updates.window_updates);
            self.outputs.insert(0, ActiveStageOutput::WindowSurfaceUpdates(windows));
        }
        Ok(updates)
    }

    fn with_channel(mut self, outgoing: Option<crate::svc_transport::Outgoing>) -> Self {
        crate::svc_transport::push(
            outgoing,
            &mut self.outputs,
            &mut self.dvc_batch,
            &mut self.more_dvc_batches,
        );
        self
    }
}

/// Sends input events on the MS-RDPECI core input channel once it is ready, and as fast-path input otherwise.
fn process_input(
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    events: &[FastPathInputEvent],
) -> SessionResult<ActiveSessionIteration> {
    #[cfg(feature = "core-input")]
    if let Some(dvc) = active_stage
        .get_dvc::<CoreInputClient>()
        .filter(|dvc| dvc.processor().ready())
    {
        let messages = dvc
            .processor()
            .encode_input(dvc.channel_id(), events)
            .map_err(SessionError::pdu)?;
        let batch = DvcMessageBatch::try_new(dvc.channel_id(), messages).map_err(SessionError::pdu)?;
        let outputs = active_stage.process_input_pointer(image, events)?.into_iter().collect();
        return Ok(ActiveSessionIteration::with_outputs(batch, outputs));
    }
    Ok(ActiveSessionIteration::outputs(
        active_stage.process_fastpath_input(image, events)?,
    ))
}

/// Completes at `deadline`, or never without one.
async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => core::future::pending().await,
    }
}

/// Runs a request against the RAIL channel processor and sends its messages on the channel carrying RAIL.
///
/// Failures and a session without RAIL are logged with `request` and produce no output.
fn rail_request(
    active_stage: &mut ActiveStage,
    request: &'static str,
    send: impl FnOnce(&mut RailClient) -> ironrdp_pdu::PduResult<RailSvcMessages>,
) -> ActiveSessionIteration {
    let Some((messages, route)) = crate::svc_transport::with_rail(active_stage, send) else {
        warn!(request, "Unable to send RAIL request because RAIL is disabled");
        return ActiveSessionIteration::outputs(Vec::new());
    };
    let messages = match messages {
        Ok(messages) => messages,
        Err(error) => {
            warn!(%error, request, "Unable to queue RAIL request");
            return ActiveSessionIteration::outputs(Vec::new());
        }
    };
    match route.encode(active_stage, messages.into()) {
        Ok(outgoing) => ActiveSessionIteration::channel(outgoing),
        Err(error) => {
            warn!(%error, request, "Unable to process RAIL request");
            ActiveSessionIteration::outputs(Vec::new())
        }
    }
}

fn synchronize_rail_desktop(
    active_stage: &mut ActiveStage,
    outputs: &[ActiveStageOutput],
    release_deadline: &mut Option<tokio::time::Instant>,
) -> SessionResult<Option<crate::svc_transport::Outgoing>> {
    use ironrdp_pdu::window::{DesktopOrder, WindowingOrder};

    // MS-RDPERP 3.3.5.1.8 brackets the snapshot, which may span several updates.
    let Some(rail) = active_stage.get_svc_processor_mut::<RailClient>() else {
        return Ok(None);
    };
    let mut completed = false;
    for output in outputs {
        let ActiveStageOutput::WindowingOrders(orders) = output else {
            continue;
        };
        for order in orders {
            let WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(desktop)) = order else {
                continue;
            };
            if desktop.arc_began {
                *release_deadline = None;
                rail.begin_desktop_synchronization();
                completed = false;
            } else if desktop.arc_completed {
                *release_deadline = None;
                completed = true;
            }
        }
    }
    if !completed {
        return Ok(None);
    }
    let Some((messages, route)) =
        crate::svc_transport::with_rail(active_stage, RailClient::complete_desktop_synchronization)
    else {
        return Ok(None);
    };
    let messages = messages.map_err(|error| ironrdp_session::custom_err!("RAIL", error))?;
    route.encode(active_stage, messages.into())
}

#[cfg(feature = "rdpdr")]
fn poll_deferred_rdpdr_output(active_stage: &mut ActiveStage) -> SessionResult<Option<crate::svc_transport::Outgoing>> {
    let Some((messages, route)) =
        crate::svc_transport::with_processor(active_stage, ironrdp_rdpdr::Rdpdr::poll_deferred_messages)
    else {
        return Ok(None);
    };
    let messages = messages.map_err(|error| ironrdp_session::custom_err!("poll deferred RDPDR messages", error))?;
    route.encode(active_stage, messages)
}

#[cfg(feature = "usb")]
fn urbdrc_iteration(
    active_stage: &mut ActiveStage,
    event: ironrdp_rdpeusb_native::UrbdrcEvent,
) -> SessionResult<ActiveSessionIteration> {
    Ok(match crate::urbdrc::process_urbdrc_event(active_stage, event)? {
        Some((batch, None)) => ActiveSessionIteration::dvc(batch),
        Some((batch, Some(tunnel))) => ActiveSessionIteration::tunnel(tunnel, (batch, Vec::new())),
        None => ActiveSessionIteration::outputs(Vec::new()),
    })
}

/// Sends the messages of a dynamic channel instance, or drops them when the instance closed while they waited.
#[cfg(any(
    feature = "twain",
    feature = "teams-webrtc",
    feature = "teams-slimcore",
    all(windows, feature = "teams-webview")
))]
fn dvc_instance_iteration(messages: DvcInstanceMessages) -> SessionResult<ActiveSessionIteration> {
    Ok(match messages.into_open() {
        Some((channel_id, messages)) => {
            trace!(channel_id, ?messages, "Send DVC messages");
            ActiveSessionIteration::dvc(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu)?)
        }
        None => {
            trace!("Dropping messages of a closed dynamic channel instance");
            ActiveSessionIteration::outputs(Vec::new())
        }
    })
}

#[cfg(feature = "pnp")]
fn pnp_iteration(
    active_stage: &mut ActiveStage,
    request: ironrdp_rdpepnp::client::UplinkRequest,
) -> SessionResult<ActiveSessionIteration> {
    let drdynvc = active_stage.get_svc_processor_mut::<ironrdp_dvc::DrdynvcClient>();
    Ok(match crate::pnp::process_uplink_request(drdynvc, request)? {
        Some((batch, None)) => ActiveSessionIteration::dvc(batch),
        Some((batch, Some(tunnel))) => ActiveSessionIteration::tunnel(tunnel, (batch, Vec::new())),
        None => ActiveSessionIteration::outputs(Vec::new()),
    })
}

/// Sends the Remote Assistance novice a control level request over the `encomsp` channel.
///
/// A session without the channel, such as one that is not a Remote Assistance session, ignores the request.
#[cfg(feature = "remote-assistance")]
fn remote_assistance_control_iteration(
    active_stage: &mut ActiveStage,
    interact: bool,
) -> SessionResult<ActiveSessionIteration> {
    let Some(encomsp) = active_stage.get_svc_processor::<ironrdp_assistance::encomsp::client::EncomspClient>() else {
        warn!("Ignoring a Remote Assistance control request: the session has no encomsp channel");
        return Ok(ActiveSessionIteration::outputs(Vec::new()));
    };
    let messages = if interact {
        encomsp.request_control()
    } else {
        encomsp.release_control()
    };
    let frame = active_stage.process_svc_processor_messages(messages)?;
    Ok(ActiveSessionIteration::outputs(vec![ActiveStageOutput::ResponseFrame(
        frame,
    )]))
}

/// Applies a drive change to the session's RDPDR processor, or keeps it in `pending` while there is none,
/// such as before the server opens the `RDPDR` dynamic channel.
#[cfg(feature = "rdpdr")]
fn process_rdpdr_drive_change(
    active_stage: &mut ActiveStage,
    pending: &mut std::collections::BTreeMap<u32, Option<String>>,
    device_id: u32,
    name: Option<String>,
) -> SessionResult<Option<crate::svc_transport::Outgoing>> {
    let mut name = Some(name);
    let change = crate::svc_transport::with_processor(active_stage, |rdpdr: &mut ironrdp_rdpdr::Rdpdr| {
        let name = name.take().flatten();
        // A channel built without drive capability (smartcard-only, or drives forbidden by gateway
        // policy) must not gain it from a drive event queued before server negotiation.
        if name.is_some() && !rdpdr.drive_hotplug_available() {
            warn!(
                device_id,
                "Ignoring dynamic drive because drive redirection is unavailable"
            );
            return Ok(Vec::new());
        }
        match name {
            Some(name) => rdpdr.add_dynamic_drive(device_id, name),
            None => rdpdr.remove_drive(device_id),
        }
    });
    let Some((messages, route)) = change else {
        debug!(
            device_id,
            "Keeping the dynamic drive change until an RDPDR channel is available"
        );
        pending.insert(device_id, name.flatten());
        return Ok(None);
    };
    let messages = match messages {
        Ok(messages) => messages,
        Err(error) => {
            warn!(device_id, %error, "Unable to apply dynamic RDPDR drive change");
            return Ok(None);
        }
    };
    route.encode(active_stage, messages)
}

fn pack_desktop_update(
    image: &DecodedImage,
    width: NonZeroU16,
    height: NonZeroU16,
    region: InclusiveRectangle,
) -> SessionResult<DesktopUpdate> {
    let region_width = region
        .right
        .checked_sub(region.left)
        .and_then(|width| width.checked_add(1))
        .ok_or_else(|| ironrdp_session::general_err!("invalid desktop update horizontal bounds"))?;
    let region_height = region
        .bottom
        .checked_sub(region.top)
        .and_then(|height| height.checked_add(1))
        .ok_or_else(|| ironrdp_session::general_err!("invalid desktop update vertical bounds"))?;
    if region.right >= width.get() || region.bottom >= height.get() {
        return Err(ironrdp_session::general_err!(
            "desktop update exceeds framebuffer bounds"
        ));
    }

    let pixel_count = usize::from(region_width)
        .checked_mul(usize::from(region_height))
        .ok_or_else(|| ironrdp_session::general_err!("desktop update pixel count overflow"))?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(pixel_count)
        .map_err(|_| ironrdp_session::general_err!("allocate desktop update buffer"))?;

    let source_width = NonZeroUsize::from(width).get();
    let left = usize::from(region.left);
    let row_pixel_count = usize::from(region_width);
    for y in region.top..=region.bottom {
        let pixel_offset = usize::from(y)
            .checked_mul(source_width)
            .and_then(|offset| offset.checked_add(left))
            .ok_or_else(|| ironrdp_session::general_err!("desktop update source offset overflow"))?;
        let byte_offset = pixel_offset
            .checked_mul(4)
            .ok_or_else(|| ironrdp_session::general_err!("desktop update byte offset overflow"))?;
        let byte_len = row_pixel_count
            .checked_mul(4)
            .ok_or_else(|| ironrdp_session::general_err!("desktop update row length overflow"))?;
        let byte_end = byte_offset
            .checked_add(byte_len)
            .ok_or_else(|| ironrdp_session::general_err!("desktop update row end overflow"))?;
        let row = image
            .data()
            .get(byte_offset..byte_end)
            .ok_or_else(|| ironrdp_session::general_err!("desktop update source row is out of bounds"))?;
        buffer.extend(row.chunks_exact(4).map(|pixel| {
            let r = pixel[0];
            let g = pixel[1];
            let b = pixel[2];
            u32::from_be_bytes([0, r, g, b])
        }));
    }

    DesktopUpdate::new(buffer, width, height, region)
        .ok_or_else(|| ironrdp_session::general_err!("packed desktop update is inconsistent"))
}

/// The drawing orders the session renders, from the color depth the connector negotiated for them.
fn drawing_orders_config(color_depth: Option<u32>) -> Option<ironrdp_session::DrawingOrdersConfig> {
    color_depth.map(|color_depth| ironrdp_session::DrawingOrdersConfig { color_depth })
}

/// Sends Shutdown Request before reconnecting so the server can release session state.
///
/// The normal close path waits for the server without a deadline; this path caps that wait at 500 ms.
async fn notify_shutdown_before_reconnect(
    reader: &mut ironrdp_tokio::TokioFramed<tokio::io::ReadHalf<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>>,
    writer: &mut ActiveWriter,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    close_receiver: &mut watch::Receiver<bool>,
) -> Option<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let outputs = match active_stage.graceful_shutdown() {
        Ok(outputs) => outputs,
        Err(error) => {
            warn!(%error, "Unable to encode shutdown request before resize fallback");
            return Some(());
        }
    };
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            match send_shutdown_frame(writer, frame, deadline, close_receiver, "shutdown request").await {
                None => return None,
                Some(false) => return Some(()),
                Some(true) => {}
            }
        }
    }

    loop {
        let read_result =
            cancelable_operation(tokio::time::timeout_at(deadline, reader.read_pdu()), close_receiver).await?;
        let (action, payload) = match read_result {
            Ok(Ok(frame)) => frame,
            Ok(Err(error)) => {
                debug!(%error, "Unable to read shutdown response before resize fallback");
                return Some(());
            }
            Err(_) => {
                debug!("Timed out waiting for shutdown response before resize fallback");
                return Some(());
            }
        };
        let outputs = match active_stage.process(image, action, &payload, reader.last_read_at()) {
            Ok(outputs) => outputs,
            Err(error) => {
                warn!(%error, "Unable to process shutdown response before resize fallback");
                return Some(());
            }
        };
        // UNTESTED: Suppress non-terminating response frames after Shutdown Request to avoid session traffic during teardown.
        // Check this policy against the active-loop shutdown filter if shutdown processing changes.
        let mut response_frames = Vec::new();
        let mut terminating = false;
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => response_frames.push(frame),
                ActiveStageOutput::Terminate(_) => terminating = true,
                _ => {}
            }
        }
        if terminating {
            for frame in response_frames {
                match send_shutdown_frame(writer, frame, deadline, close_receiver, "shutdown response").await {
                    None => return None,
                    Some(false) => return Some(()),
                    Some(true) => {}
                }
            }
            return Some(());
        }
    }
}

async fn send_shutdown_frame(
    writer: &mut ActiveWriter,
    frame: Vec<u8>,
    deadline: tokio::time::Instant,
    close_receiver: &mut watch::Receiver<bool>,
    description: &'static str,
) -> Option<bool> {
    let write_result =
        cancelable_operation(tokio::time::timeout_at(deadline, writer.send(frame)), close_receiver).await?;

    match write_result {
        Ok(Ok(())) => Some(true),
        Ok(Err(error)) => {
            warn!(%error, description, "Unable to send RDP shutdown frame");
            Some(false)
        }
        Err(_) => {
            warn!(description, "Timed out sending RDP shutdown frame");
            Some(false)
        }
    }
}

async fn reconnect_after_resize_fallback(
    reader: &mut ironrdp_tokio::TokioFramed<tokio::io::ReadHalf<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>>,
    writer: &mut ActiveWriter,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    close_receiver: &mut watch::Receiver<bool>,
    request: ResizeRequest,
    reason: DisplayResizeFallbackReason,
) -> RdpControlFlow {
    if notify_shutdown_before_reconnect(reader, writer, active_stage, image, close_receiver)
        .await
        .is_none()
    {
        return RdpControlFlow::TerminatedGracefully(GracefulDisconnectReason::UserInitiated);
    }

    debug!("Reconnecting with new size");
    request.reconnect_with_new_size(reason)
}

/// The session's image for a new activation. Graphics pipeline updates bypass it for a host with a framebuffer.
fn new_image(
    size: ironrdp_connector::DesktopSize,
    framebuffer: Option<&SharedFramebuffer>,
    graphics: Option<&GraphicsThread>,
) -> DecodedImage {
    if let Some(framebuffer) = framebuffer {
        framebuffer.lock().invalidate();
    }
    match (graphics, framebuffer) {
        (Some(graphics), _) => graphics.new_image(size.width, size.height),
        (None, Some(framebuffer)) => DecodedImage::new(PixelFormat::RgbA32, size.width, size.height)
            .with_direct_frame(Box::new(framebuffer.clone())),
        (None, None) => DecodedImage::new(PixelFormat::RgbA32, size.width, size.height),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the active loop owns independent transport, input, clipboard, and cancellation sources"
)]
async fn active_session(
    framed: UpgradedFramed,
    connection_result: ConnectionResult,
    #[cfg(feature = "udp")] mut udp_tunnel: UdpTunnel,
    #[cfg(not(feature = "udp"))] _udp_tunnel: UdpTunnel,
    mut link: Option<DeadLink>,
    initial_rail_execute: Option<ExecutePdu>,
    output_event_sender: &crate::output_channel::OutputEventSender,
    framebuffer: Option<&SharedFramebuffer>,
    graphics: Option<&GraphicsThread>,
    desktop_update_enabled: bool,
    resize_fallback: ResizeFallback,
    input_event_receiver: &mut mpsc::Receiver<RdpInputEvent>,
    clipboard_event_receiver: &mut mpsc::UnboundedReceiver<RdpInputEvent>,
    close_receiver: &mut watch::Receiver<bool>,
    graceful_close_receiver: &mut watch::Receiver<bool>,
    input_send_interval: Option<Duration>,
    fake_events_interval: Option<Duration>,
    auto_reconnect_cookie: &mut Option<ServerAutoReconnect>,
    reconnect_attempt: &mut u32,
    input_sender: &RdpInputSender,
    #[cfg(feature = "telemetry")] connection_started: Instant,
) -> SessionResult<RdpControlFlow> {
    let session_status = input_sender.session_status.as_ref();
    let (mut reader, writer) = split_tokio_framed(framed);
    // Standard RDP security can encrypt frames with a stream cipher.
    let mut writer = SessionWriter::new(writer, !connection_result.selected_protocol.is_standard_rdp_security());
    let desktop_size = connection_result.desktop_size;
    let multitransport_soft_sync = connection_result.multitransport_soft_sync();
    let mut refresh_rect_support = connection_result.refresh_rect_support;
    let mut suppress_output_support = connection_result.suppress_output_support;
    let window_support_level = connection_result.window_support_level;
    let rail_support_level = connection_result.rail_support_level;
    let drawing_orders_color_depth = connection_result.drawing_orders_color_depth;
    let mut image = new_image(desktop_size, framebuffer, graphics);
    let mut desktop_update_extent = None;
    // The text input area last reported to the front end, or `None` until the first report of this
    // connection, which then also clears an area the previous connection left.
    #[cfg(feature = "text-input")]
    let mut text_input_area: Option<Option<TextInputArea>> = None;
    // Batches of tunneled dynamic channels produced after an iteration's batches were sent, sent with the next.
    let mut pending_dvc_batches: Vec<DvcMessageBatch> = Vec::new();
    // Drive changes made while no RDPDR channel was available, the last one per device, applied once one is.
    #[cfg(feature = "rdpdr")]
    let mut pending_drive_changes: std::collections::BTreeMap<u32, Option<String>> = std::collections::BTreeMap::new();
    // The monitor layout last asked for while the monitor configuration channel was closed.
    #[cfg(feature = "rdsext")]
    let mut pending_layout = crate::rdsext::PendingLayout::default();

    #[cfg(feature = "udp")]
    let mut channel_before_tunnel = connection_result
        .static_channels
        .get_channel_id_by_type::<ironrdp_dvc::DrdynvcClient>();

    // We retain the factory to drive the Deactivation-Reactivation Sequence locally.
    let activation_factory = connection_result.activation_factory;

    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    #[cfg(feature = "udp")]
    if udp_tunnel.transport.is_some() {
        active_stage.enable_reliable_udp_dvc_tunnel()?;
        trace!("Reliable UDP tunnel established; awaiting DVC Soft-Sync");
    } else if udp_tunnel.setup.0.is_some() {
        active_stage.expect_reliable_udp_dvc_tunnel()?;
        debug!("Session started before the reliable UDP tunnel is set up");
    }
    #[cfg(feature = "nano-side")]
    let mut side_tunnel = {
        let plan = udp_tunnel.side_tunnel.take();
        if plan.is_some() {
            // The host may send its Soft-Sync request as soon as the tunnel is up on its side.
            // UNTESTED: no test runs a session with a side tunnel; holding the request is tested on `DrdynvcClient`.
            active_stage.expect_reliable_udp_dvc_tunnel()?;
        }
        crate::avd_nano_side::SideTunnelTask::start(plan)
    };
    active_stage.set_window_support_level(window_support_level);
    active_stage.set_drawing_orders(drawing_orders_config(drawing_orders_color_depth));
    set_rail_support_level(&mut active_stage, rail_support_level);
    if let Some(execute) = initial_rail_execute {
        let rail_client = active_stage
            .get_svc_processor_mut::<RailClient>()
            .ok_or_else(|| ironrdp_session::general_err!("RemoteApp launch requested without a RAIL static channel"))?;
        rail_client
            .queue_execute(execute)
            .map_err(|error| ironrdp_session::custom_err!("queue initial RemoteApp launch", error))?;
    }

    // These timers check current state. A burst of overdue ticks after suspend
    // cannot do useful work and would compete with the first new input.
    let periodic = |period| {
        let mut timer = tokio::time::interval(period);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        timer
    };
    let mut cleanup_interval = periodic(Duration::from_secs(5));
    #[cfg(feature = "rdpdr")]
    let mut rdpdr_deferred_interval = periodic(Duration::from_millis(50));

    // Anti-idle: track the time of the last real input and the last known mouse position so we can
    // synthesize a no-op mouse move when the session has been idle for too long. Default to the
    // middle of the screen so a synthetic move before any real input doesn't snap the pointer to a
    // corner.
    let now = tokio::time::Instant::now();
    let mut last_input = now;
    let mut last_mouse_pos = (desktop_size.width / 2, desktop_size.height / 2);
    let mut input_batcher = FastPathInputBatcher::new(input_send_interval, now);
    let mut input_priority = InputPriority::default();
    let mut fake_events_interval =
        fake_events_interval.map(|interval| periodic(core::cmp::max(interval, Duration::from_secs(1))));
    let mut resize_queue = ResizeQueue {
        fallback: resize_fallback,
        ..ResizeQueue::default()
    };
    let mut rail_queue_release_deadline = None;
    let mut graceful_shutdown_sent = false;
    let mut visibility = input_sender.output_suppression.subscribe();
    // A request can predate activation, or survive an auto-reconnect.
    visibility.mark_changed();
    let mut output_suppressed = false;
    let mut reassert_visibility = false;
    let mut post_logon_redraw_requested = false;
    let mut pending_udp_payload: Option<Vec<u8>> = None;
    let mut announced_transport = None;
    let mut perf = PerfCounters::new();
    let mut initial_outputs = if *graceful_close_receiver.borrow_and_update() {
        graceful_shutdown_sent = true;
        Some(active_stage.graceful_shutdown()?)
    } else {
        None
    };

    if *close_receiver.borrow_and_update() {
        return Ok(RdpControlFlow::TerminatedGracefully(
            GracefulDisconnectReason::UserInitiated,
        ));
    }
    #[cfg(not(any(
        feature = "clipboard",
        feature = "usb",
        feature = "pnp",
        feature = "remote-assistance",
        feature = "teams-webrtc",
        feature = "teams-slimcore",
        all(windows, feature = "teams-webview")
    )))]
    let _ = clipboard_event_receiver;

    let mut rdpei_input_state = None;
    #[cfg(feature = "telemetry")]
    let mut connection_telemetry = crate::telemetry::ConnectionTelemetry::new(connection_started);

    #[cfg(any(feature = "tsmf", feature = "mmr"))]
    let mut media_redirection = crate::media_redirection::MediaRedirection::default();

    let disconnect_reason = 'outer: loop {
        // The cleanup timer runs this at least every five seconds.
        if let Some(link) = &mut link {
            link.update(auto_reconnect_cookie.is_some());
        }
        let shutting_down = graceful_shutdown_sent && initial_outputs.is_none();
        let framebuffer_size = (image.width(), image.height());
        let resize_deadline = resize_queue.deadline();
        let input_batch_deadline = input_batcher.deadline();
        #[cfg(feature = "video")]
        let video_deadline = crate::video::deadline(&active_stage);
        #[cfg(not(feature = "video"))]
        let video_deadline: Option<tokio::time::Instant> = None;
        #[cfg(any(feature = "tsmf", feature = "mmr"))]
        let media_deadline = crate::media_redirection::deadline(&mut media_redirection, &active_stage);
        #[cfg(not(any(feature = "tsmf", feature = "mmr")))]
        let media_deadline: Option<tokio::time::Instant> = None;
        #[cfg(feature = "dsgfx")]
        let direct_stream_frame = crate::dsgfx::frame_ready(&active_stage);
        #[cfg(not(feature = "dsgfx"))]
        let direct_stream_frame = core::future::pending::<()>();
        let mut malformed_bitmap_redraw_queued = false;
        let audio_input = async {
            #[cfg(feature = "sound")]
            {
                input_sender.audio_input.recv().await
            }
            #[cfg(not(feature = "sound"))]
            {
                core::future::pending::<DvcMessageBatch>().await
            }
        };
        let clipboard_event = async {
            #[cfg(any(
                feature = "clipboard",
                feature = "usb",
                feature = "pnp",
                feature = "remote-assistance",
                feature = "teams-webrtc",
                feature = "teams-slimcore",
                all(windows, feature = "teams-webview")
            ))]
            {
                clipboard_event_receiver.recv().await
            }
            #[cfg(not(any(
                feature = "clipboard",
                feature = "usb",
                feature = "pnp",
                feature = "remote-assistance",
                feature = "teams-webrtc",
                feature = "teams-slimcore",
                all(windows, feature = "teams-webview")
            )))]
            {
                core::future::pending::<Option<RdpInputEvent>>().await
            }
        };
        #[cfg(feature = "rdpdr")]
        let rdpdr_defers =
            crate::svc_transport::with_processor(&mut active_stage, |rdpdr: &mut ironrdp_rdpdr::Rdpdr| {
                rdpdr.defers_messages()
            })
            .is_some_and(|(defers, _)| defers);
        #[cfg(not(feature = "rdpdr"))]
        let rdpdr_defers = false;
        let rdpdr_deferred = async {
            #[cfg(feature = "rdpdr")]
            rdpdr_deferred_interval.tick().await;
        };
        let side_tunnel_event = async {
            #[cfg(feature = "nano-side")]
            {
                side_tunnel.next_event().await
            }
            #[cfg(not(feature = "nano-side"))]
            {
                core::future::pending::<core::convert::Infallible>().await
            }
        };
        // Whether the iteration has outputs of the server, rather than of the user's input.
        let mut from_server = false;
        let mut graphics_updates = GraphicsUpdates::default();
        // The graphics thread painted before the image came into use, and the next graphics go to the image.
        let overdue_graphics = graphics.filter(|graphics| graphics.overdue());
        let has_room = graphics.is_none_or(GraphicsThread::has_room);
        if !has_room {
            // The client stopped reading, so the server has not fallen silent.
            if let Some(link) = &mut link {
                link.heard();
            }
        }
        let buffered_udp_iteration =
            if overdue_graphics.is_none() && initial_outputs.is_none() && active_stage.reliable_udp_dvc_tunnel_in_use()
            {
                match pending_udp_payload.take() {
                    Some(payload) => {
                        let processing_started = Instant::now();
                        let processed =
                            active_stage.process_dvc_tunnel(&mut image, SoftSyncTunnelType::RELIABLE_UDP, &payload)?;
                        perf.account_udp(payload.len(), processing_started.elapsed());
                        from_server = true;
                        Some(ActiveSessionIteration::tunnel(
                            SoftSyncTunnelType::RELIABLE_UDP,
                            processed,
                        ))
                    }
                    None => None,
                }
            } else {
                None
            };
        let mut iteration = if let Some(outputs) = initial_outputs.take() {
            ActiveSessionIteration::outputs(outputs)
        } else if let Some(iteration) = buffered_udp_iteration {
            iteration
        } else if let Some(graphics) = overdue_graphics {
            let mut iteration = ActiveSessionIteration::outputs(Vec::new());
            graphics_updates = iteration.add_graphics(graphics, &mut image)?;
            from_server = true;
            iteration
        } else {
            #[cfg(feature = "udp")]
            if active_stage.reliable_udp_dvc_tunnel_in_use() && udp_tunnel.transport.is_none() {
                return Ok(RdpControlFlow::TransportFailure(ironrdp_session::general_err!(
                    "reliable UDP tunnel closed"
                )));
            }
            // UNTESTED: graceful shutdown, timers and audio stay eligible on a deferred turn.
            // Blocking them delays protocol work. Check that each can win against queued input,
            // as the tests do for immediate close and clipboard channel loss.
            let defer_read = !graceful_shutdown_sent && input_priority.defer_read(input_event_receiver);
            tokio::select! {
                _ = close_receiver.changed() => {
                    break 'outer GracefulDisconnectReason::UserInitiated;
                }
                _ = graceful_close_receiver.changed() => {
                    let outputs = if *graceful_close_receiver.borrow_and_update() && !graceful_shutdown_sent {
                        graceful_shutdown_sent = true;
                        resize_queue = ResizeQueue::default();
                        active_stage.graceful_shutdown()?
                    } else {
                        Vec::new()
                    };
                    ActiveSessionIteration::outputs(outputs)
                }
                _ = visibility.changed(), if !graceful_shutdown_sent => {
                    let requested = *visibility.borrow_and_update();
                    let refresh = core::mem::take(&mut reassert_visibility) && requested;
                    if suppress_output_support && (requested != output_suppressed || refresh) {
                        let resume = (!requested).then_some(framebuffer_size);
                        let frame = active_stage.encode_suppress_output(resume)?;
                        output_suppressed = requested;
                        debug!(suppressed = requested, "Updating server display visibility");
                        ActiveSessionIteration::outputs(vec![ActiveStageOutput::ResponseFrame(frame)])
                    } else {
                        ActiveSessionIteration::outputs(Vec::new())
                    }
                }
                frame = reader.read_pdu(), if !defer_read && has_room => {
                    let (action, payload) = match frame {
                        Ok(frame) => frame,
                        // A server may acknowledge the shutdown request by closing the transport
                        // instead of sending a Disconnect Provider Ultimatum, and some reset it.
                        // A frame cut short is still a failure, and so is an unsolicited close.
                        Err(error)
                            if graceful_shutdown_sent
                                && reader.peek().is_empty()
                                && (error.kind() == io::ErrorKind::UnexpectedEof
                                    || (matches!(
                                        error.kind(),
                                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                                    ) && matches!(ReadFailure::of(&error), ReadFailure::Transport))) =>
                        {
                            break 'outer GracefulDisconnectReason::UserInitiated;
                        }
                        Err(error) if graceful_shutdown_sent => {
                            return Err(ironrdp_session::custom_err!("read frame during shutdown", error));
                        }
                        Err(error) => {
                            return ReadFailure::of(&error)
                                .end("read frame", error)
                                .map(RdpControlFlow::TransportFailure);
                        }
                    };
                    trace!(?action, frame_length = payload.len(), "Frame received");
                    if let Some(link) = &mut link {
                        link.heard();
                    }
                    let processing_started = Instant::now();
                    let mut outputs =
                        active_stage.process(&mut image, action, &payload, reader.last_read_at())?;
                    perf.account_tcp(payload.len(), processing_started.elapsed());
                    from_server = true;
                    #[cfg(feature = "rdpdr")]
                    let rdpdr_deferred = poll_deferred_rdpdr_output(&mut active_stage)?;
                    #[cfg(not(feature = "rdpdr"))]
                    let rdpdr_deferred = None;
                    if outputs.iter().any(|output| matches!(output, ActiveStageOutput::AutoReconnectFailed)) {
                        *auto_reconnect_cookie = None;
                        session_status.set_auto_reconnect_cookie_available(false);
                        // The server rejected the cookie but may complete this
                        // connection with the configured credentials instead.
                        if *reconnect_attempt != 0 {
                            if !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::Connected,
                                close_receiver,
                            )
                            .await?
                            {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            *reconnect_attempt = 0;
                        }
                    }
                    if active_stage.take_bitmap_recovery_request() && !output_suppressed {
                        let redraw_frames = active_stage.request_full_redraw(
                            image.width(),
                            image.height(),
                            refresh_rect_support,
                            suppress_output_support,
                        )?;
                        malformed_bitmap_redraw_queued = !redraw_frames.is_empty();
                        outputs.extend(redraw_frames.into_iter().map(ActiveStageOutput::ResponseFrame));
                    }
                    ActiveSessionIteration::outputs(outputs).with_channel(rdpdr_deferred)
                }
                udp_payload = async {
                    #[cfg(feature = "udp")]
                    {
                        match (udp_tunnel.transport.as_mut(), pending_udp_payload.is_none()) {
                            (Some(transport), true) => transport.recv().await,
                            (Some(_), false) | (None, _) => {
                                core::future::pending::<Option<Vec<u8>>>().await
                            }
                        }
                    }
                    #[cfg(not(feature = "udp"))]
                    {
                        core::future::pending::<Option<Vec<u8>>>().await
                    }
                }, if !defer_read && has_room => {
                    if let Some(link) = &mut link {
                        link.heard();
                    }
                    match udp_payload {
                    None => {
                        if active_stage.reliable_udp_dvc_tunnel_in_use() {
                            return transport_lost(
                                ironrdp_session::general_err!("reliable UDP tunnel closed"),
                                &mut reader,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                            )
                            .await;
                        }
                        #[cfg(feature = "udp")]
                        {
                            udp_tunnel.transport = None;
                        }
                        active_stage.disable_reliable_udp_dvc_tunnel()?;
                        warn!("Reliable UDP tunnel closed before Soft-Sync; continuing with TCP");
                        ActiveSessionIteration::outputs(Vec::new())
                    }
                    Some(payload) if payload.is_empty() => {
                        trace!("Ignoring reliable UDP tunnel PDU without higher-layer data");
                        ActiveSessionIteration::outputs(Vec::new())
                    }
                    Some(payload) => {
                        if active_stage.reliable_udp_dvc_tunnel_in_use() {
                            let processing_started = Instant::now();
                            let processed = active_stage.process_dvc_tunnel(
                                &mut image,
                                SoftSyncTunnelType::RELIABLE_UDP,
                                &payload,
                            )?;
                            perf.account_udp(payload.len(), processing_started.elapsed());
                            from_server = true;
                            ActiveSessionIteration::tunnel(SoftSyncTunnelType::RELIABLE_UDP, processed)
                        } else {
                            // The server can send on UDP immediately after its Soft-Sync request,
                            // before the independently ordered request arrives over TCP. Stop
                            // polling here so the transport retains subsequent ordered payloads.
                            pending_udp_payload = Some(payload);
                            ActiveSessionIteration::outputs(Vec::new())
                        }
                    }
                    }
                }
                udp_setup = async {
                    #[cfg(feature = "udp")]
                    {
                        udp_tunnel.setup.finished().await
                    }
                    #[cfg(not(feature = "udp"))]
                    {
                        core::future::pending::<core::convert::Infallible>().await
                    }
                }, if !graceful_shutdown_sent => {
                    #[cfg(feature = "udp")]
                    {
                        let (request_id, result) = udp_setup;
                        let result = udp_tunnel.settle(request_id, result);
                        let mut outputs = Vec::new();
                        if let Some(response) = result.response_pdu(request_id, multitransport_soft_sync) {
                            let frame = active_stage.encode_multitransport_response(&response)?;
                            outputs.push(ActiveStageOutput::ResponseFrame(frame));
                        }
                        // The response goes first: Soft-Sync must follow it (MS-RDPEDYC 3.2.5.3.2).
                        let soft_sync = active_stage.settle_reliable_udp_dvc_tunnel(udp_tunnel.transport.is_some())?;
                        outputs.extend(soft_sync.map(ActiveStageOutput::ResponseFrame));
                        ActiveSessionIteration::outputs(outputs)
                    }
                    #[cfg(not(feature = "udp"))]
                    match udp_setup {}
                }
                () = async {
                    match graphics {
                        Some(graphics) => graphics.changed(has_room).await,
                        None => core::future::pending().await,
                    }
                } => {
                    let mut iteration = ActiveSessionIteration::outputs(Vec::new());
                    if let Some(graphics) = graphics {
                        graphics_updates = iteration.add_graphics(graphics, &mut image)?;
                        from_server = true;
                    }
                    iteration
                }
                sent = writer.send_bulk(), if writer.has_bulk() && !defer_read && !graceful_shutdown_sent => {
                    if let Err(error) = sent {
                        return transport_lost(ironrdp_session::custom_err!("write virtual channel data", error), &mut reader, &mut active_stage, &mut image, close_receiver).await;
                    }
                    ActiveSessionIteration::outputs(Vec::new())
                }
                batch = audio_input, if !graceful_shutdown_sent => {
                    ActiveSessionIteration::dvc(batch)
                }
                clipboard_event = clipboard_event => {
                    #[cfg(any(feature = "clipboard", feature = "usb", feature = "pnp", feature = "remote-assistance", feature = "teams-webrtc", feature = "teams-slimcore", all(windows, feature = "teams-webview")))]
                    {
                        match clipboard_event {
                            #[cfg(feature = "clipboard")]
                            Some(RdpInputEvent::Clipboard(event)) => {
                                ActiveSessionIteration::channel(process_clipboard_message(&mut active_stage, event)?)
                            }
                            #[cfg(feature = "usb")]
                            Some(RdpInputEvent::Urbdrc(event)) => urbdrc_iteration(&mut active_stage, event)?,
                            #[cfg(feature = "pnp")]
                            Some(RdpInputEvent::Pnp(request)) => pnp_iteration(&mut active_stage, request)?,
                            #[cfg(feature = "remote-assistance")]
                            Some(RdpInputEvent::RemoteAssistanceControl { interact }) => {
                                remote_assistance_control_iteration(&mut active_stage, interact)?
                            }
                            #[cfg(any(
                                feature = "teams-webrtc",
                                feature = "teams-slimcore",
                                all(windows, feature = "teams-webview")
                            ))]
                            Some(RdpInputEvent::SendDvcInstanceMessages(messages)) => dvc_instance_iteration(messages)?,
                            // Only clipboard, USB, PnP, Remote Assistance and Teams events are queued on this channel.
                            Some(_) => ActiveSessionIteration::outputs(Vec::new()),
                            None => return Err(ironrdp_session::general_err!("clipboard event channel closed")),
                        }
                    }
                    #[cfg(not(any(feature = "clipboard", feature = "usb", feature = "pnp", feature = "remote-assistance", feature = "teams-webrtc", feature = "teams-slimcore", all(windows, feature = "teams-webview"))))]
                    {
                        let _ = clipboard_event;
                        unreachable!("clipboard receive is pending without the clipboard feature")
                    }
                }
                input_event = input_event_receiver.recv() => {
                    let input_event = input_event.ok_or_else(|| ironrdp_session::general_err!("GUI is stopped"))?;

                    last_input = tokio::time::Instant::now();
                    if input_event.is_user_input() {
                        session_status.record_user_input_sent();
                    }

                    #[cfg(feature = "rdsext")]
                    crate::rdsext::observe_input(&mut active_stage, &input_event, &mut pending_layout);

                    match input_event {
                    RdpInputEvent::Resize { .. } | RdpInputEvent::MonitorLayout(_) if graceful_shutdown_sent => {
                        ActiveSessionIteration::outputs(Vec::new())
                    }
                    resize_event @ (RdpInputEvent::Resize { .. } | RdpInputEvent::MonitorLayout(_)) => {
                        let request = match resize_event {
                            RdpInputEvent::Resize { width, height, scale_factor, physical_size } => {
                                trace!(width, height, "Resize event");
                                let width = u32::from(width);
                                let height = u32::from(height);
                                // TODO: Make adjust_display_size take and return width and height as u16.
                                // From the function's doc comment, the width and height values must be less than or equal to 8192 pixels.
                                // Therefore, we can remove unnecessary casts from u16 to u32 and back.
                                let (width, height) = MonitorLayoutEntry::adjust_display_size(width, height);
                                debug!(width, height, "Adjusted display size");
                                ResizeRequest {
                                    width: u16::try_from(width).expect("always in the range"),
                                    height: u16::try_from(height).expect("always in the range"),
                                    scale_factor,
                                    physical_size,
                                    layout: None,
                                }
                            }
                            RdpInputEvent::MonitorLayout(layout) => {
                                trace!(monitor_count = layout.monitors().len(), "Monitor layout event");
                                ResizeRequest::from_layout(layout)
                            }
                            _ => unreachable!("only resize events reach this arm"),
                        };
                        let mut request = request;
                        if resize_queue.asks_for_current_layout(&request, framebuffer_size) {
                            // This request also supersedes a deferred one.
                            debug!(
                                width = request.width,
                                height = request.height,
                                "Display already has the requested layout"
                            );
                            resize_queue.pending = None;
                            ActiveSessionIteration::outputs(Vec::new())
                        } else if resize_queue.in_flight.is_some() || active_stage.display_control_ready() == Some(false) {
                            resize_queue.defer(request);
                            ActiveSessionIteration::outputs(Vec::new())
                        } else if let Some(dvc_batch) = request.prepare(&mut active_stage) {
                            match dvc_batch {
                                Err(error) if resize_queue.keeps_connection(&request) => {
                                    resize_queue.pending = None;
                                    debug!(%error, "Cannot encode display resize, using local scaling");
                                    ActiveSessionIteration::outputs(Vec::new())
                                }
                                Err(error) if request.layout.is_some() => {
                                    if !report_rejected_monitor_layout(output_event_sender, close_receiver, &error).await? {
                                        return Ok(RdpControlFlow::TerminatedGracefully(
                                            GracefulDisconnectReason::UserInitiated,
                                        ));
                                    }
                                    ActiveSessionIteration::outputs(Vec::new())
                                }
                                dvc_batch => {
                                    let (width, height) = (request.width, request.height);
                                    resize_queue.mark_in_flight(request, framebuffer_size);
                                    let iteration = ActiveSessionIteration::with_outputs(dvc_batch?, Vec::new());
                                    match crate::svc_transport::with_rail(&mut active_stage, |rail_client| {
                                        rail_client.update_desktop_size(width, height)
                                    }) {
                                        Some((messages, route)) => {
                                            iteration.with_channel(route.encode(&mut active_stage, messages.into())?)
                                        }
                                        None => iteration,
                                    }
                                }
                            }
                        } else if resize_queue.drop_metadata_only(&request, framebuffer_size) {
                            ActiveSessionIteration::outputs(Vec::new())
                        } else if resize_queue.keeps_connection(&request) {
                            resize_queue.pending = None;
                            debug!("Display Control is unavailable, using local scaling");
                            ActiveSessionIteration::outputs(Vec::new())
                        } else {
                            // TODO(#271): use the "auto-reconnect cookie": https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/15b0d1c9-2891-4adb-a45e-deb4aeeeab7c
                            return Ok(reconnect_after_resize_fallback(
                                &mut reader,
                                &mut writer,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                                request,
                                DisplayResizeFallbackReason::DisplayControlUnavailable,
                            )
                            .await);
                        }
                    }
                    RdpInputEvent::FastPath(events) => {
                        trace!(?events);
                        for event in &events {
                            if let FastPathInputEvent::MouseEvent(mouse) = event {
                                last_mouse_pos = (mouse.x_position, mouse.y_position);
                            }
                        }
                        match input_batcher.queue(events, tokio::time::Instant::now()) {
                            Some(events) => process_input(&mut active_stage, &mut image, &events)?,
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    RdpInputEvent::Touch(event) => {
                        trace!(frames = event.frames.len(), "RDPEI touch event");
                        match active_stage.prepare_rdpei_touch(event) {
                            Some(Ok(batch)) => ActiveSessionIteration::dvc(batch),
                            Some(Err(error)) => {
                                // Surface encode failures so producers can resync contact state.
                                warn!(%error, "Failed to encode RDPEI touch event");
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                            None => {
                                // Channel missing / not ready / suspended: warn rather than
                                // silently dropping, which desynchronizes the contact FSM.
                                warn!("Dropping RDPEI touch event: channel unavailable, not ready, or suspended");
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                        }
                    }
                    RdpInputEvent::Pen(event) => {
                        trace!(frames = event.frames.len(), "RDPEI pen event");
                        match active_stage.prepare_rdpei_pen(event) {
                            Some(Ok(batch)) => ActiveSessionIteration::dvc(batch),
                            Some(Err(error)) => {
                                warn!(%error, "Failed to encode RDPEI pen event");
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                            None => {
                                debug!(
                                    "Dropping RDPEI pen event: channel not ready, suspended, or pen disallowed"
                                );
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                        }
                    }
                    RdpInputEvent::DismissHoveringTouchContact { contact_id } => {
                        trace!(contact_id, "RDPEI dismiss hovering touch contact");
                        match active_stage.prepare_rdpei_dismiss_hovering(contact_id) {
                            Some(Ok(batch)) => ActiveSessionIteration::dvc(batch),
                            Some(Err(error)) => {
                                warn!(%error, "Failed to encode RDPEI dismiss hovering");
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    RdpInputEvent::Close => {
                        let outputs = if !graceful_shutdown_sent {
                            graceful_shutdown_sent = true;
                            resize_queue = ResizeQueue::default();
                            active_stage.graceful_shutdown()?
                        } else {
                            Vec::new()
                        };
                        ActiveSessionIteration::outputs(outputs)
                    }
                    #[cfg(feature = "clipboard")]
                    RdpInputEvent::Clipboard(event) => {
                        ActiveSessionIteration::channel(process_clipboard_message(&mut active_stage, event)?)
                    }
                    RdpInputEvent::SendDvcMessages { channel_id, messages } => {
                        trace!(channel_id, ?messages, "Send DVC messages");
                        ActiveSessionIteration::dvc(
                            DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu)?,
                        )
                    }
                    #[cfg(any(
                        feature = "twain",
                        feature = "teams-webrtc",
                        feature = "teams-slimcore",
                        all(windows, feature = "teams-webview")
                    ))]
                    RdpInputEvent::SendDvcInstanceMessages(messages) => dvc_instance_iteration(messages)?,
                    #[cfg(feature = "pnp")]
                    RdpInputEvent::Pnp(request) => pnp_iteration(&mut active_stage, request)?,
                    #[cfg(feature = "remote-assistance")]
                    RdpInputEvent::RemoteAssistanceControl { interact } => {
                        remote_assistance_control_iteration(&mut active_stage, interact)?
                    }
                    RdpInputEvent::SendStaticChannelData { channel_name, data } => {
                        let outputs = match active_stage.process_svc_messages_by_name(&channel_name, vec![SvcMessage::from(data)]) {
                            Ok(frame) => vec![ActiveStageOutput::ResponseFrame(frame)],
                            Err(error) => {
                                warn!(?channel_name, %error, "Unable to send static channel data");
                                Vec::new()
                            }
                        };
                        ActiveSessionIteration::outputs(outputs)
                    }
                    #[cfg(feature = "rdpdr")]
                    RdpInputEvent::AddRdpdrDrive { device_id, name } => {
                        ActiveSessionIteration::channel(process_rdpdr_drive_change(
                            &mut active_stage,
                            &mut pending_drive_changes,
                            device_id,
                            Some(name),
                        )?)
                    }
                    #[cfg(feature = "rdpdr")]
                    RdpInputEvent::RemoveRdpdrDrive { device_id } => {
                        ActiveSessionIteration::channel(process_rdpdr_drive_change(
                            &mut active_stage,
                            &mut pending_drive_changes,
                            device_id,
                            None,
                        )?)
                    }
                    #[cfg(feature = "location")]
                    RdpInputEvent::Location(request) => {
                        if request.is_cancelled_or_expired() {
                            ActiveSessionIteration::outputs(Vec::new())
                        } else {
                            let (latitude, longitude, altitude) = request.coordinates();
                            let prepared = match active_stage.get_dvc::<LocationClient>() {
                                None => Err(LocationInputError::ChannelUnavailable),
                                Some(dvc) if !dvc.processor().ready() => Err(LocationInputError::ChannelNotReady),
                                Some(dvc) => {
                                    let channel_id = dvc.channel_id();
                                    dvc.processor()
                                        .prepare_location(latitude, longitude, altitude)
                                        .map_err(|error| {
                                            warn!(%error, "Unable to encode location update");
                                            LocationInputError::EncodingFailed
                                        })
                                        .and_then(|(prepared, messages)| {
                                            DvcMessageBatch::try_new(channel_id, messages)
                                                .map(|batch| (prepared, batch))
                                                .map_err(|error| {
                                                    warn!(%error, "Unable to prepare location update");
                                                    LocationInputError::EncodingFailed
                                                })
                                        })
                                }
                            };

                            match prepared {
                                Err(error) => {
                                    request.complete(Err(error));
                                    ActiveSessionIteration::outputs(Vec::new())
                                }
                                Ok((prepared, batch)) => {
                                    if request.try_commit() {
                                        if let Some(mut dvc) = active_stage.get_dvc_mut::<LocationClient>() {
                                            dvc.processor_mut().commit_location(prepared);
                                            request.send_response(Ok(()));
                                            ActiveSessionIteration::dvc(batch)
                                        } else {
                                            request.send_response(Err(LocationInputError::ChannelUnavailable));
                                            ActiveSessionIteration::outputs(Vec::new())
                                        }
                                    } else {
                                        ActiveSessionIteration::outputs(Vec::new())
                                    }
                                }
                            }
                        }
                    }
                    #[cfg(feature = "text-input")]
                    RdpInputEvent::CommitText(text) => match crate::text_input::commit_text(&mut active_stage, &text) {
                        Some(batch) => ActiveSessionIteration::dvc(batch),
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    },
                    #[cfg(feature = "rdsext")]
                    RdpInputEvent::UiAutomationNotify => match crate::rdsext::notify(&mut active_stage) {
                        Some(batch) => ActiveSessionIteration::dvc(batch),
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    },
                    #[cfg(feature = "rdsext")]
                    RdpInputEvent::NamedPipe(event) => match crate::rdsext::named_pipe_event(&mut active_stage, event) {
                        Some(batch) => ActiveSessionIteration::dvc(batch),
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    },
                    #[cfg(feature = "w365")]
                    RdpInputEvent::SwitchToCloud => {
                        let batch = match active_stage.get_dvc::<VdcSwitchClient>() {
                            None => {
                                warn!("Virtual desktop control channel is not registered");
                                None
                            }
                            Some(dvc) => dvc
                                .processor()
                                .request_switch_to_cloud()
                                .and_then(|messages| DvcMessageBatch::try_new(dvc.channel_id(), messages))
                                .inspect_err(|error| warn!(%error, "Unable to request a switch to the cloud desktop"))
                                .ok(),
                        };
                        match batch {
                            Some(batch) => ActiveSessionIteration::dvc(batch),
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    #[cfg(feature = "w365")]
                    RdpInputEvent::BatteryStatus(info) => {
                        let batch = match active_stage.get_dvc_mut::<BatteryStatusClient>() {
                            None => {
                                // `RdpOutputEvent::BatteryStatusRequested` asks for a reading again once the channel opens.
                                trace!("Dropping a battery reading because the battery status channel is not open");
                                None
                            }
                            Some(mut dvc) => {
                                let channel_id = dvc.channel_id();
                                dvc.processor_mut()
                                    .update_battery(info)
                                    .and_then(|messages| DvcMessageBatch::try_new(channel_id, messages))
                                    .inspect_err(|error| warn!(%error, "Unable to send a battery update"))
                                    .ok()
                            }
                        };
                        match batch {
                            Some(batch) => ActiveSessionIteration::dvc(batch),
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    #[cfg(feature = "w365")]
                    RdpInputEvent::UploadScreenCapture { image_type, image } => {
                        let upload = match active_stage.get_dvc_mut::<ScreenCaptureClient>() {
                            None => {
                                warn!("Screen capture channel is not open");
                                None
                            }
                            Some(mut dvc) => {
                                let channel_id = dvc.channel_id();
                                dvc.processor_mut()
                                    .upload(image_type, image)
                                    .and_then(|(capture_id, messages)| {
                                        DvcMessageBatch::try_new(channel_id, messages).map(|batch| (capture_id, batch))
                                    })
                                    .inspect_err(|error| warn!(%error, "Unable to upload a screen capture"))
                                    .ok()
                            }
                        };
                        let event = RdpOutputEvent::ScreenCaptureUploaded {
                            capture_id: upload.as_ref().map(|(capture_id, _)| *capture_id),
                        };
                        if !send_active_output_event(output_event_sender, event, close_receiver).await? {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        }
                        match upload {
                            Some((_, batch)) => ActiveSessionIteration::dvc(batch),
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    #[cfg(all(windows, feature = "camera"))]
                    RdpInputEvent::Camera(event) => match crate::camera::process_hotplug(&mut active_stage, *event) {
                        Some(batch) => ActiveSessionIteration::dvc(batch),
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    },
                    #[cfg(all(windows, feature = "easy-print"))]
                    RdpInputEvent::EasyPrintMessages {
                        channel_id,
                        token,
                        batch,
                    } => match active_stage
                        .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
                        .and_then(|drdynvc| crate::easy_print::accept_messages(drdynvc, channel_id, token, batch))
                    {
                        Some(batch) => ActiveSessionIteration::dvc(batch),
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    },
                    #[cfg(all(windows, feature = "easy-print"))]
                    RdpInputEvent::EasyPrintChannelFailed { channel_id, token } => {
                        match active_stage
                            .get_svc_processor_mut::<ironrdp_dvc::DrdynvcClient>()
                            .and_then(|drdynvc| crate::easy_print::close_failed_channel(drdynvc, channel_id, token))
                        {
                            Some((batch, None)) => ActiveSessionIteration::dvc(batch),
                            Some((batch, Some(tunnel))) => ActiveSessionIteration::tunnel(tunnel, (batch, Vec::new())),
                            None => ActiveSessionIteration::outputs(Vec::new()),
                        }
                    }
                    RdpInputEvent::RailExecute(execute) => {
                        let executable = execute.executable.clone();
                        let flags = execute.flags;
                        let (messages, failure_reason) =
                            match crate::svc_transport::with_rail(&mut active_stage, |rail_client| {
                                rail_client.queue_execute(execute)
                            }) {
                                Some((Ok(messages), route)) => (Some((messages, route)), None),
                                Some((Err(error), _)) => {
                                    warn!(%error, "Unable to queue RAIL Execute request");
                                    (None, Some(RailExecuteFailureReason::QueueRejected))
                                }
                                None => {
                                    warn!("Unable to queue RAIL Execute request because RAIL is disabled");
                                    (None, Some(RailExecuteFailureReason::RailUnavailable))
                                }
                            };
                        match messages {
                            Some((messages, route)) => match route.encode(&mut active_stage, messages.into()) {
                                Ok(outgoing) => ActiveSessionIteration::channel(outgoing),
                                Err(error) => {
                                    warn!(%error, "Unable to process RAIL Execute request");
                                    if !send_active_output_event(
                                        output_event_sender,
                                        RdpOutputEvent::RailExecuteFailed {
                                            executable,
                                            flags,
                                            reason: RailExecuteFailureReason::MessageProcessingFailed,
                                        },
                                        close_receiver,
                                    )
                                    .await?
                                    {
                                        return Ok(RdpControlFlow::TerminatedGracefully(
                                            GracefulDisconnectReason::UserInitiated,
                                        ));
                                    }
                                    ActiveSessionIteration::outputs(Vec::new())
                                }
                            },
                            None => {
                                let reason = failure_reason.expect("RAIL Execute failure reason must be recorded");
                                if !send_active_output_event(
                                    output_event_sender,
                                    RdpOutputEvent::RailExecuteFailed {
                                        executable,
                                        flags,
                                        reason,
                                    },
                                    close_receiver,
                                )
                                .await?
                                {
                                    return Ok(RdpControlFlow::TerminatedGracefully(
                                        GracefulDisconnectReason::UserInitiated,
                                    ));
                                }
                                ActiveSessionIteration::outputs(Vec::new())
                            }
                        }
                    }
                    RdpInputEvent::RailSystemParameters(parameters) => rail_request(
                        &mut active_stage,
                        "RAIL system parameters",
                        |rail_client| rail_client.update_system_parameters(parameters),
                    ),
                    RdpInputEvent::Rail(event) => rail_request(
                        &mut active_stage,
                        "RAIL input",
                        |rail_client| rail_client.queue_input(event),
                    ),
                    #[cfg(feature = "usb")]
                    RdpInputEvent::Urbdrc(event) => urbdrc_iteration(&mut active_stage, event)?,
                    }
                }
                _ = cleanup_interval.tick() => {
                // Drive clipboard lock timeout cleanup.
                #[cfg(feature = "clipboard")]
                let outgoing = match crate::svc_transport::with_processor(
                    &mut active_stage,
                    ironrdp_cliprdr::CliprdrClient::drive_timeouts,
                ) {
                    Some((Ok(svc_messages), route)) => route.encode(&mut active_stage, svc_messages.into())?,
                    Some((Err(e), _)) => {
                        warn!(error = %e, "Clipboard timeout cleanup failed");
                        None
                    }
                    None => None,
                };
                #[cfg(not(feature = "clipboard"))]
                let outgoing = None;
                ActiveSessionIteration::channel(outgoing)
                }
                event = side_tunnel_event => {
                    #[cfg(feature = "nano-side")]
                    {
                        ActiveSessionIteration::outputs(crate::avd_nano_side::apply_event(
                            event,
                            &mut active_stage,
                            &mut udp_tunnel.transport,
                        )?)
                    }
                    #[cfg(not(feature = "nano-side"))]
                    match event {}
                }
                _ = rdpdr_deferred, if rdpdr_defers => {
                    #[cfg(feature = "rdpdr")]
                    let outgoing = poll_deferred_rdpdr_output(&mut active_stage)?;
                    #[cfg(not(feature = "rdpdr"))]
                    let outgoing = None;
                    ActiveSessionIteration::channel(outgoing)
                }
                _ = sleep_until_deadline(resize_deadline) => {
                    if let Some((request, reason)) =
                        resize_queue.timed_out_request(tokio::time::Instant::now(), framebuffer_size)
                    {
                        return Ok(reconnect_after_resize_fallback(
                            &mut reader,
                            &mut writer,
                            &mut active_stage,
                            &mut image,
                            close_receiver,
                            request,
                            reason,
                        )
                        .await);
                    }
                    ActiveSessionIteration::outputs(Vec::new())
                }
                _ = async {
                    match rail_queue_release_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => core::future::pending().await,
                    }
                } => {
                    rail_queue_release_deadline = None;
                    match crate::svc_transport::with_rail(&mut active_stage, RailClient::release_queued_after_handshake) {
                        Some((messages, route)) => {
                            let messages = messages.map_err(|error| ironrdp_session::custom_err!("RAIL", error))?;
                            ActiveSessionIteration::channel(route.encode(&mut active_stage, messages.into())?)
                        }
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    }
                }
                _ = sleep_until_deadline(video_deadline) => {
                    // Due video pictures are composited below.
                    ActiveSessionIteration::outputs(Vec::new())
                }
                _ = sleep_until_deadline(media_deadline) => {
                    // Due media pictures and notifications are handled below.
                    ActiveSessionIteration::outputs(Vec::new())
                }
                _ = direct_stream_frame => {
                    // Decoded DirectStream pictures are painted below.
                    ActiveSessionIteration::outputs(Vec::new())
                }
                _ = sleep_until_deadline(input_batch_deadline) => {
                    match input_batcher.flush(tokio::time::Instant::now()) {
                        Some(events) => process_input(&mut active_stage, &mut image, &events)?,
                        None => ActiveSessionIteration::outputs(Vec::new()),
                    }
                }
                _ = async { match fake_events_interval.as_mut() {
                Some(interval) => interval.tick().await,
                None => core::future::pending().await,
                }} => {
                // Anti-idle: synthesize a no-op mouse move if the session has been idle for at least
                // the configured interval, keeping the connection alive without user interaction.
                if fake_events_interval.as_ref().map_or(Duration::MAX, |i| i.period()) <= last_input.elapsed() {
                    last_input = tokio::time::Instant::now();
                    let mut events = SmallVec::<[FastPathInputEvent; 2]>::new();
                    events.push(FastPathInputEvent::MouseEvent(MousePdu {
                        flags: PointerFlags::MOVE,
                        number_of_wheel_rotation_units: 0,
                        x_position: last_mouse_pos.0,
                        y_position: last_mouse_pos.1,
                    }));
                    let events = input_batcher.queue_forced(events, tokio::time::Instant::now());
                    process_input(&mut active_stage, &mut image, &events)?
                } else {
                    ActiveSessionIteration::outputs(Vec::new())
                }
                }
            }
        };

        if let Some(graphics) = graphics {
            let compositing = Instant::now();
            if let Some(composited) = graphics.composite_inline(&mut image)? {
                active_stage.push_composited_graphics(&image, composited, &mut iteration.outputs);
                perf.account_graphics(compositing.elapsed());
            }
            // What the server sent before it deactivated the session belongs to the image about to be replaced.
            if iteration
                .outputs
                .iter()
                .any(|output| matches!(output, ActiveStageOutput::DeactivateAll))
            {
                graphics.settle();
                graphics_updates = iteration.add_graphics(graphics, &mut image)?;
            }
        }

        if from_server
            && *reconnect_attempt != 0
            && (graphics_updates.painted
                || iteration.outputs.iter().any(|output| {
                    matches!(
                        output,
                        ActiveStageOutput::SaveSessionInfo { .. }
                            | ActiveStageOutput::GraphicsUpdate(_)
                            | ActiveStageOutput::PointerDefault
                            | ActiveStageOutput::PointerHidden
                            | ActiveStageOutput::PointerPosition { .. }
                            | ActiveStageOutput::PointerBitmap(_)
                    )
                }))
        {
            if !send_active_output_event(output_event_sender, RdpOutputEvent::AutoReconnected, close_receiver).await? {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
            *reconnect_attempt = 0;
        }
        perf.report_if_due(&active_stage, framebuffer, graphics);
        #[cfg(feature = "telemetry")]
        {
            // The report waits for an iteration without another dynamic channel batch.
            // UNTESTED: no test drives the session loop; `ConnectionTelemetry::step` tests cover `can_send`.
            let can_send = iteration
                .dvc_batch
                .as_ref()
                .is_none_or(|batch| batch.messages().is_empty());
            if let Some(batch) = connection_telemetry.report(&active_stage, can_send) {
                iteration.dvc_batch = Some(batch);
                // A tunneled request's reply route does not apply to the telemetry report.
                iteration.reply_tunnel = None;
            }
        }

        #[cfg(feature = "video")]
        if crate::video::present(
            &mut active_stage,
            &mut image,
            &mut iteration.outputs,
            &mut iteration.dvc_batch,
        )? {
            // A tunneled request's reply route does not apply to the video notifications.
            iteration.reply_tunnel = None;
        }

        #[cfg(any(feature = "tsmf", feature = "mmr"))]
        if crate::media_redirection::present(
            &mut media_redirection,
            &mut active_stage,
            &mut image,
            &mut iteration.outputs,
            &mut iteration.dvc_batch,
        )? {
            // A tunneled request's reply route does not apply to the media notifications.
            iteration.reply_tunnel = None;
        }

        #[cfg(feature = "dsgfx")]
        crate::dsgfx::present(&mut active_stage, &mut image, &mut iteration.outputs)?;

        crate::mouse_cursor::present(&mut active_stage, &mut image, &mut iteration.outputs)?;

        #[cfg(feature = "rail-dvc")]
        if crate::svc_transport::push(
            crate::rail_dvc::pump(&mut active_stage)?,
            &mut iteration.outputs,
            &mut iteration.dvc_batch,
            &mut iteration.more_dvc_batches,
        ) {
            // RAIL answers travel on their own channel, whatever produced the iteration.
            iteration.reply_tunnel = None;
        }

        // UNTESTED: no client test drives an ActiveStage through this path; the monitor configuration of a changed
        // layout must leave with the iteration that recorded it, or with the next one when a tunnel holds it back.
        #[cfg(feature = "rdsext")]
        if crate::rdsext::flush(
            &mut active_stage,
            &mut iteration.outputs,
            &mut iteration.dvc_batch,
            &mut pending_layout,
        )? {
            // The monitor configuration travels on its own channel, whatever produced the iteration.
            iteration.reply_tunnel = None;
        }

        if !shutting_down
            && crate::svc_transport::push(
                synchronize_rail_desktop(&mut active_stage, &iteration.outputs, &mut rail_queue_release_deadline)?,
                &mut iteration.outputs,
                &mut iteration.dvc_batch,
                &mut iteration.more_dvc_batches,
            )
        {
            // Released RAIL requests travel on their own channel, whatever produced the iteration.
            iteration.reply_tunnel = None;
        }

        // UNTESTED: drive changes made before the server opens the RDPDR dynamic channel reach the server once it does.
        #[cfg(feature = "rdpdr")]
        if !pending_drive_changes.is_empty()
            && crate::svc_transport::with_processor(&mut active_stage, |_: &mut ironrdp_rdpdr::Rdpdr| ()).is_some()
        {
            for (device_id, name) in core::mem::take(&mut pending_drive_changes) {
                match process_rdpdr_drive_change(&mut active_stage, &mut pending_drive_changes, device_id, name)? {
                    Some(crate::svc_transport::Outgoing::Frame(frame)) => {
                        iteration.outputs.push(ActiveStageOutput::ResponseFrame(frame));
                    }
                    Some(crate::svc_transport::Outgoing::Tunneled(batch)) => iteration.more_dvc_batches.push(batch),
                    None => {}
                }
            }
        }

        #[cfg(feature = "text-input")]
        if crate::text_input::flush(&mut active_stage, &mut iteration.outputs, &mut iteration.dvc_batch)? {
            // Text input replies travel on their own channel, whatever produced the iteration.
            iteration.reply_tunnel = None;
        }

        // UNTESTED: that a change of the area, and the first area of each connection, reach the
        // front end once, after the PDUs that made it; only the area itself is tested.
        #[cfg(feature = "text-input")]
        {
            let area = crate::text_input::area(&active_stage);
            if text_input_area != Some(area) {
                text_input_area = Some(area);
                if !send_active_output_event(output_event_sender, RdpOutputEvent::TextInputArea(area), close_receiver)
                    .await?
                {
                    return Ok(RdpControlFlow::TerminatedGracefully(
                        GracefulDisconnectReason::UserInitiated,
                    ));
                }
            }
        }

        if shutting_down {
            // Only terminating responses may be written once ShutdownRequest has been sent.
            iteration.dvc_batch = None;
            iteration.more_dvc_batches.clear();
            pending_dvc_batches.clear();
            let terminating = iteration
                .outputs
                .iter()
                .any(|output| matches!(output, ActiveStageOutput::Terminate(_)));
            iteration.outputs.retain(|output| {
                !matches!(output, ActiveStageOutput::DeactivateAll)
                    && (terminating || !matches!(output, ActiveStageOutput::ResponseFrame(_)))
            });
        }

        let batches: Vec<_> = iteration
            .dvc_batch
            .take()
            .map(|batch| (batch, iteration.reply_tunnel))
            .into_iter()
            .chain(
                iteration
                    .more_dvc_batches
                    .drain(..)
                    .chain(pending_dvc_batches.drain(..))
                    .map(|batch| (batch, None)),
            )
            .collect();
        let mut dvc_frames = 0;
        for (batch, reply_tunnel) in batches {
            let channel_id = batch.channel_id();
            let messages = batch.into_messages();
            #[cfg(feature = "udp")]
            let route_over_udp = reply_tunnel == Some(SoftSyncTunnelType::RELIABLE_UDP)
                || active_stage.dvc_tunnel_for_channel(channel_id) == Some(SoftSyncTunnelType::RELIABLE_UDP);
            #[cfg(not(feature = "udp"))]
            let route_over_udp = {
                let _ = (channel_id, reply_tunnel);
                false
            };
            if route_over_udp {
                #[cfg(feature = "udp")]
                {
                    let Some(transport) = udp_tunnel.transport.as_ref() else {
                        return Ok(RdpControlFlow::TransportFailure(ironrdp_session::general_err!(
                            "reliable UDP tunnel is unavailable for a Soft-Sync channel"
                        )));
                    };
                    // What the channel sent before Soft-Sync moved it must arrive first.
                    if let Some(id) = channel_before_tunnel.take() {
                        let Some(result) = complete_send(
                            writer.finish_channel(id),
                            &mut link,
                            close_receiver,
                            graceful_close_receiver,
                        )
                        .await
                        else {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        };
                        if let Err(error) = result {
                            return transport_lost(
                                ironrdp_session::custom_err!("write dynamic channel data", error),
                                &mut reader,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                            )
                            .await;
                        }
                    }
                    for message in messages {
                        let payload = message
                            .encode_unframed_pdu()
                            .map_err(|error| ironrdp_session::custom_err!("encode tunneled DVC message", error))?;
                        let Some(result) = complete_send(
                            transport.send(payload),
                            &mut link,
                            close_receiver,
                            graceful_close_receiver,
                        )
                        .await
                        else {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        };
                        if let Err(error) = result {
                            return transport_lost(
                                ironrdp_session::custom_err!("write reliable UDP tunnel data", error),
                                &mut reader,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                            )
                            .await;
                        }
                    }
                }
            } else {
                let frame = active_stage.encode_dvc_messages(messages)?;
                // Preserve DVC-before-associated-output ordering, notably Display Control
                // resize before the corresponding RAIL desktop-size update.
                iteration
                    .outputs
                    .insert(dvc_frames, ActiveStageOutput::ResponseFrame(frame));
                dvc_frames += 1;
            }
        }

        if let Some((width, height)) = active_stage.take_graphics_output_reset().or(graphics_updates.reset) {
            // MS-RDPEDISP 1.3: graphics-pipeline sessions reset surfaces instead of reactivating.
            if resize_queue.completed((width, height)) {
                debug!(width, height, "Graphics pipeline output reset completed the resize");
            }
            desktop_update_extent = None;
            if !send_active_output_event(
                output_event_sender,
                RdpOutputEvent::DesktopSize(ironrdp_connector::DesktopSize { width, height }),
                close_receiver,
            )
            .await?
            {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
            if let Some(messages) = active_stage
                .get_svc_processor_mut::<RailClient>()
                .map(|rail_client| rail_client.update_desktop_size(width, height))
            {
                let frame = active_stage.process_svc_processor_messages(messages)?;
                iteration.outputs.push(ActiveStageOutput::ResponseFrame(frame));
            }
        }

        if graphics_updates.notify
            && !send_active_output_event(output_event_sender, RdpOutputEvent::FramebufferUpdated, close_receiver)
                .await?
        {
            return Ok(RdpControlFlow::TerminatedGracefully(
                GracefulDisconnectReason::UserInitiated,
            ));
        }

        let mut desktop_damage_regions = active_stage.take_damage_regions();
        let mut desktop_damage_delivered = false;
        for out in iteration.outputs {
            match out {
                ActiveStageOutput::AutoReconnectCookie(cookie) => {
                    *auto_reconnect_cookie = Some(cookie);
                    session_status.set_auto_reconnect_cookie_available(true);
                    debug!("Received a Server Auto-Reconnect Cookie");
                }
                // The status pre-scan above discarded the reconnect state before
                // success can be reported; this output has no host-facing event.
                ActiveStageOutput::AutoReconnectFailed => {}
                ActiveStageOutput::ServerRedirection(redirection) => {
                    return Ok(RdpControlFlow::ServerRedirection(redirection));
                }
                ActiveStageOutput::ResponseFrame(frame) => {
                    let Some(result) =
                        complete_send(writer.send(frame), &mut link, close_receiver, graceful_close_receiver).await
                    else {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    };
                    if let Err(error) = result {
                        return transport_lost(
                            ironrdp_session::custom_err!("write response", error),
                            &mut reader,
                            &mut active_stage,
                            &mut image,
                            close_receiver,
                        )
                        .await;
                    }
                }
                ActiveStageOutput::GraphicsUpdate(region) => {
                    let width =
                        NonZeroU16::new(image.width()).ok_or_else(|| ironrdp_session::general_err!("width is zero"))?;
                    let height = NonZeroU16::new(image.height())
                        .ok_or_else(|| ironrdp_session::general_err!("height is zero"))?;
                    if let Some(framebuffer) = framebuffer {
                        // Every region refers to this iteration's final image. Apply
                        // the exact list once, even when there are multiple outputs.
                        let regions = if desktop_damage_regions.is_empty() {
                            core::slice::from_ref(&region)
                        } else if desktop_damage_delivered {
                            continue;
                        } else {
                            desktop_damage_delivered = true;
                            &desktop_damage_regions
                        };
                        let converting = Instant::now();
                        let changed = framebuffer.lock().update_from(&image, regions);
                        perf.account_conversion(converting.elapsed());
                        if changed
                            && !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::FramebufferUpdated,
                                close_receiver,
                            )
                            .await?
                        {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        }
                        continue;
                    }
                    if desktop_update_enabled {
                        if desktop_damage_delivered {
                            continue;
                        }
                        desktop_damage_delivered = true;
                        let extent = (width, height);
                        if desktop_update_extent != Some(extent) {
                            desktop_update_extent = Some(extent);
                            let update = pack_desktop_update(
                                &image,
                                width,
                                height,
                                InclusiveRectangle {
                                    left: 0,
                                    top: 0,
                                    right: width.get() - 1,
                                    bottom: height.get() - 1,
                                },
                            )?;
                            if !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::DesktopUpdate(update),
                                close_receiver,
                            )
                            .await?
                            {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            desktop_damage_regions.clear();
                        } else {
                            if desktop_damage_regions.is_empty() {
                                desktop_damage_regions.push(region);
                            }
                            for region in desktop_damage_regions.drain(..) {
                                let update = pack_desktop_update(&image, width, height, region)?;
                                if !send_active_output_event(
                                    output_event_sender,
                                    RdpOutputEvent::DesktopUpdate(update),
                                    close_receiver,
                                )
                                .await?
                                {
                                    return Ok(RdpControlFlow::TerminatedGracefully(
                                        GracefulDisconnectReason::UserInitiated,
                                    ));
                                }
                            }
                        }
                        continue;
                    }

                    let converting = Instant::now();
                    let buffer = pack_desktop_update(
                        &image,
                        width,
                        height,
                        InclusiveRectangle {
                            left: 0,
                            top: 0,
                            right: width.get() - 1,
                            bottom: height.get() - 1,
                        },
                    )?
                    .buffer;
                    perf.account_conversion(converting.elapsed());
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::Image { buffer, width, height },
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::PointerDefault => {
                    if !send_active_output_event(output_event_sender, RdpOutputEvent::PointerDefault, close_receiver)
                        .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::PointerHidden => {
                    if !send_active_output_event(output_event_sender, RdpOutputEvent::PointerHidden, close_receiver)
                        .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::PointerPosition { x, y } => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::PointerPosition { x, y },
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::PointerBitmap(pointer) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::PointerBitmap(pointer),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::MonitorLayout(monitors) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::MonitorLayout(monitors),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::WindowingOrders(orders) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::WindowingOrders(orders),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::WindowSurfaceUpdates(updates) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::WindowSurfaceUpdates(updates),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::SaveSessionInfo { logon_complete: true } => {
                    if !post_logon_redraw_requested && !graceful_shutdown_sent && !output_suppressed {
                        post_logon_redraw_requested = true;
                        let redraw_frames = active_stage.request_full_redraw(
                            image.width(),
                            image.height(),
                            refresh_rect_support,
                            suppress_output_support,
                        )?;
                        let redraw_requested = !redraw_frames.is_empty();

                        for frame in redraw_frames {
                            let Some(result) =
                                complete_send(writer.send(frame), &mut link, close_receiver, graceful_close_receiver)
                                    .await
                            else {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            };
                            if let Err(error) = result {
                                return transport_lost(
                                    ironrdp_session::custom_err!("write post-logon redraw request", error),
                                    &mut reader,
                                    &mut active_stage,
                                    &mut image,
                                    close_receiver,
                                )
                                .await;
                            }
                        }

                        if redraw_requested
                            && !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::PostLogonDisplayRedraw,
                                close_receiver,
                            )
                            .await?
                        {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        }
                    }
                    if !send_active_output_event(output_event_sender, RdpOutputEvent::LoginComplete, close_receiver)
                        .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::SaveSessionInfo { logon_complete: false } => {}
                ActiveStageOutput::SessionId(session_id) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::RemoteSessionId(session_id),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::DeactivateAll => {
                    // Deactivation-Reactivation Sequence:
                    // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
                    debug!("Executing Deactivation-Reactivation Sequence");
                    let mut connection_activation = activation_factory.create();
                    let mut buf = WriteBuf::new();
                    'activation_seq: loop {
                        let step = single_sequence_step_read(&mut reader, &mut connection_activation, &mut buf);
                        let written = if let Some(in_flight) = resize_queue.in_flight.as_ref() {
                            match cancelable_operation(
                                tokio::time::timeout_at(in_flight.deadline, step),
                                close_receiver,
                            )
                            .await
                            {
                                Some(Ok(result)) => result,
                                Some(Err(_)) => {
                                    let request = resize_queue
                                        .pending
                                        .as_ref()
                                        .map_or(&in_flight.request, |pending| &pending.request);
                                    if *close_receiver.borrow_and_update() {
                                        return Ok(RdpControlFlow::TerminatedGracefully(
                                            GracefulDisconnectReason::UserInitiated,
                                        ));
                                    }
                                    // UNTESTED: Skip this request after Deactivate All to avoid sending Share Data while deactivated.
                                    // Add a protocol-level test if this fallback sequence changes.
                                    debug!("Reconnecting after display reactivation timed out");
                                    return Ok(request
                                        .reconnect_with_new_size(DisplayResizeFallbackReason::ReactivationTimedOut));
                                }
                                None => {
                                    return Ok(RdpControlFlow::TerminatedGracefully(
                                        GracefulDisconnectReason::UserInitiated,
                                    ));
                                }
                            }
                        } else {
                            let Some(result) = cancelable_operation(step, close_receiver).await else {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            };
                            result
                        };
                        let written = match written {
                            Ok(written) => written,
                            Err(error) => {
                                return ReadFailure::in_chain(&error)
                                    .end("read deactivation-reactivation sequence step", error)
                                    .map(RdpControlFlow::TransportFailure);
                            }
                        };
                        if written.size().is_some() {
                            let Some(result) = complete_send(
                                writer.send(buf.filled().to_vec()),
                                &mut link,
                                close_receiver,
                                graceful_close_receiver,
                            )
                            .await
                            else {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            };
                            if let Err(error) = result {
                                return transport_lost(
                                    ironrdp_session::custom_err!(
                                        "write deactivation-reactivation sequence step",
                                        error
                                    ),
                                    &mut reader,
                                    &mut active_stage,
                                    &mut image,
                                    close_receiver,
                                )
                                .await;
                            }
                        }
                        if let ConnectionActivationState::Redirected { redirection } =
                            connection_activation.connection_activation_state()
                        {
                            return Ok(RdpControlFlow::ServerRedirection(redirection));
                        }
                        if let ConnectionActivationState::Finalized {
                            desktop_size,
                            share_id,
                            input_flags,
                            enable_server_pointer,
                            pointer_software_rendering,
                            static_channel_chunk_size,
                            refresh_rect_support: reactivated_refresh_rect_support,
                            suppress_output_support: reactivated_suppress_output_support,
                            window_support_level,
                            rail_support_level,
                            drawing_orders_color_depth,
                            ..
                        } = connection_activation.connection_activation_state()
                        {
                            debug!(?desktop_size, "Deactivation-Reactivation Sequence completed");
                            image = new_image(desktop_size, framebuffer, graphics);
                            desktop_update_extent = None;
                            resize_queue.completed((desktop_size.width, desktop_size.height));
                            if !active_stage.reactivate(
                                connection_activation.io_channel_id(),
                                connection_activation.user_channel_id(),
                                share_id,
                                enable_server_pointer,
                                pointer_software_rendering,
                                static_channel_chunk_size,
                            ) {
                                return Err(ironrdp_session::general_err!("invalid static channel chunk size"));
                            }
                            active_stage.set_window_support_level(window_support_level);
                            active_stage.set_drawing_orders(drawing_orders_config(drawing_orders_color_depth));
                            set_rail_support_level(&mut active_stage, rail_support_level);
                            if !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::ServerInputFlags(input_flags),
                                close_receiver,
                            )
                            .await?
                            {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            if !send_active_output_event(
                                output_event_sender,
                                RdpOutputEvent::DesktopSize(desktop_size),
                                close_receiver,
                            )
                            .await?
                            {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            if let Some(monitor_layout) = connection_activation.monitor_layout()
                                && !send_active_output_event(
                                    output_event_sender,
                                    RdpOutputEvent::MonitorLayout(monitor_layout.monitors),
                                    close_receiver,
                                )
                                .await?
                            {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            if let Some((messages, route)) =
                                crate::svc_transport::with_rail(&mut active_stage, |rail_client| {
                                    rail_client.update_desktop_size(desktop_size.width, desktop_size.height)
                                })
                            {
                                let frame = match route.encode(&mut active_stage, messages.into())? {
                                    Some(crate::svc_transport::Outgoing::Frame(frame)) => frame,
                                    // UNTESTED: the update reaches a tunneled RAIL dynamic channel with the next
                                    // iteration's batches, which a server sends graphics to start after reactivation.
                                    Some(crate::svc_transport::Outgoing::Tunneled(batch)) => {
                                        pending_dvc_batches.push(batch);
                                        Vec::new()
                                    }
                                    None => Vec::new(),
                                };
                                if !frame.is_empty() {
                                    let Some(result) = complete_send(
                                        writer.send(frame),
                                        &mut link,
                                        close_receiver,
                                        graceful_close_receiver,
                                    )
                                    .await
                                    else {
                                        return Ok(RdpControlFlow::TerminatedGracefully(
                                            GracefulDisconnectReason::UserInitiated,
                                        ));
                                    };
                                    if let Err(error) = result {
                                        return transport_lost(
                                            ironrdp_session::custom_err!("write RAIL desktop size update", error),
                                            &mut reader,
                                            &mut active_stage,
                                            &mut image,
                                            close_receiver,
                                        )
                                        .await;
                                    }
                                }
                            }
                            refresh_rect_support = reactivated_refresh_rect_support;
                            suppress_output_support = reactivated_suppress_output_support;
                            // A resized desktop starts a new activation. Reassert a
                            // hidden window even if its visibility never changed.
                            output_suppressed &= suppress_output_support;
                            reassert_visibility = true;
                            visibility.mark_changed();
                            break 'activation_seq;
                        }
                    }
                }
                ActiveStageOutput::MultitransportRequest(request) => {
                    let request_id = request.request_id;
                    #[cfg(feature = "udp")]
                    let outcome = {
                        use ironrdp_tokio::MultitransportSetup as _;

                        let outcome = udp_tunnel.start(request, &[], multitransport_soft_sync);
                        if outcome.is_none() {
                            active_stage.expect_reliable_udp_dvc_tunnel()?;
                        }
                        outcome
                    };
                    #[cfg(not(feature = "udp"))]
                    let outcome = {
                        debug!(
                            request_id,
                            requested_protocol = ?request.requested_protocol,
                            "Rejecting multitransport request because UDP support is disabled"
                        );
                        Some(ironrdp_connector::MultitransportResult::Failure(
                            MultitransportResponsePdu::E_ABORT,
                        ))
                    };

                    if !graceful_shutdown_sent
                        && let Some(outcome) = outcome
                        && let Some(response) = outcome.response_pdu(request_id, multitransport_soft_sync)
                    {
                        let frame = active_stage.encode_multitransport_response(&response)?;
                        let Some(result) =
                            complete_send(writer.send(frame), &mut link, close_receiver, graceful_close_receiver).await
                        else {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        };
                        if let Err(error) = result {
                            return transport_lost(
                                ironrdp_session::custom_err!("write multitransport response", error),
                                &mut reader,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                            )
                            .await;
                        }
                    }
                }
                ActiveStageOutput::AutoDetect(request) => {
                    debug!(?request, "Auto-detect");
                    if let AutoDetectRequest::NetworkCharacteristicsResult {
                        base_rtt_ms,
                        bandwidth_kbps,
                        average_rtt_ms,
                        ..
                    } = request
                        && !send_active_output_event(
                            output_event_sender,
                            RdpOutputEvent::NetworkCharacteristics {
                                base_rtt_ms,
                                bandwidth_kbps,
                                average_rtt_ms,
                            },
                            close_receiver,
                        )
                        .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                // UNTESTED: no test drives the session loop. Each server notification below must reach
                // the embedder unchanged as its own `RdpOutputEvent`, in the order the session reported
                // it; check that a new `ActiveStageOutput` notification is forwarded here too.
                ActiveStageOutput::KeyboardIndicators(indicators) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::KeyboardIndicators(indicators),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::KeyboardImeStatus(status) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::KeyboardImeStatus(status),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::PlaySound(sound) => {
                    if !send_active_output_event(output_event_sender, RdpOutputEvent::PlaySound(sound), close_receiver)
                        .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::ServerStatus(status) => {
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::ServerStatus(status),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::LogonErrors(errors) => {
                    debug!(?errors, "Server logon error notification");
                    if !send_active_output_event(
                        output_event_sender,
                        RdpOutputEvent::LogonError(errors),
                        close_receiver,
                    )
                    .await?
                    {
                        return Ok(RdpControlFlow::TerminatedGracefully(
                            GracefulDisconnectReason::UserInitiated,
                        ));
                    }
                }
                ActiveStageOutput::Terminate(reason) => break 'outer reason,
            }
        }

        let current_rdpei_input_state = active_stage.rdpei_input_state();
        if rdpei_input_state != Some(current_rdpei_input_state) {
            rdpei_input_state = Some(current_rdpei_input_state);
            debug!(state = ?current_rdpei_input_state, "RDPEI input state changed");
            if !send_active_output_event(
                output_event_sender,
                RdpOutputEvent::RdpeiInputState(current_rdpei_input_state),
                close_receiver,
            )
            .await?
            {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
        }

        if malformed_bitmap_redraw_queued
            && !send_active_output_event(
                output_event_sender,
                RdpOutputEvent::MalformedBitmapDisplayRedraw,
                close_receiver,
            )
            .await?
        {
            return Ok(RdpControlFlow::TerminatedGracefully(
                GracefulDisconnectReason::UserInitiated,
            ));
        }

        for event in active_stage
            .get_svc_processor_mut::<RailClient>()
            .map(RailClient::take_events)
            .unwrap_or_default()
        {
            let output_event = match event {
                RailEvent::Handshake {
                    handshake_ex_flags,
                    initialization_message_count,
                    queued_execute_count,
                } => {
                    rail_queue_release_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                    RdpOutputEvent::RailHandshake {
                        handshake_ex_flags,
                        initialization_message_count,
                        queued_execute_count,
                    }
                }
                RailEvent::DesktopSynchronized { released_execute_count } => {
                    RdpOutputEvent::RailDesktopSynchronized { released_execute_count }
                }
                RailEvent::PostHandshakeQueueReleased { released_execute_count } => {
                    RdpOutputEvent::RailPostHandshakeQueueReleased { released_execute_count }
                }
                RailEvent::ExecuteResult(result) => RdpOutputEvent::RailExecuteResult(result),
                RailEvent::ApplicationId {
                    window_id,
                    application_id,
                    process_id,
                    process_image_name,
                } => RdpOutputEvent::RailApplicationId {
                    window_id,
                    application_id,
                    process_id,
                    process_image_name,
                },
                RailEvent::Control(control) => RdpOutputEvent::RailControl(control),
            };
            if !send_active_output_event(output_event_sender, output_event, close_receiver).await? {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
        }

        #[cfg(feature = "udp")]
        let udp_version = udp_tunnel
            .transport
            .as_ref()
            .and_then(ironrdp_rdpeudp_tokio::UdpTransport::negotiated_version)
            // MS-RDPEUDP2 is version 3 here, though its SYN carries 0x0101.
            .map(|version| {
                if version == ironrdp_rdpeudp::pdu::UdpVersion::V3 {
                    3
                } else {
                    version.0
                }
            });
        #[cfg(not(feature = "udp"))]
        let udp_version = None;
        let transport = (active_stage.reliable_udp_dvc_tunnel_in_use(), udp_version);
        if announced_transport != Some(transport) {
            announced_transport = Some(transport);
            let (reliable_udp, udp_version) = transport;
            info!(reliable_udp, udp_version, "Session transport");
            let event = RdpOutputEvent::Transport {
                reliable_udp,
                udp_version,
            };
            if !send_active_output_event(output_event_sender, event, close_receiver).await? {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
        }

        // Events dynamic channel handlers raised during this iteration.
        if !output_event_sender
            .send_deferred(close_receiver)
            .await
            .map_err(|error| ironrdp_session::custom_err!("output_event_sender", error))?
        {
            return Ok(RdpControlFlow::TerminatedGracefully(
                GracefulDisconnectReason::UserInitiated,
            ));
        }

        if !graceful_shutdown_sent
            && resize_queue.in_flight.is_none()
            && let Some(mut request) = resize_queue.pending_request((image.width(), image.height()))
        {
            match active_stage.display_control_ready() {
                Some(true) => 'pending_resize: {
                    let batch = match request
                        .prepare(&mut active_stage)
                        .ok_or_else(|| ironrdp_session::general_err!("Display Control became unavailable"))?
                    {
                        Err(error) if resize_queue.keeps_connection(&request) => {
                            resize_queue.pending = None;
                            debug!(%error, "Cannot encode deferred display resize, using local scaling");
                            break 'pending_resize;
                        }
                        Err(error) if request.layout.is_some() => {
                            resize_queue.pending = None;
                            if !report_rejected_monitor_layout(output_event_sender, close_receiver, &error).await? {
                                return Ok(RdpControlFlow::TerminatedGracefully(
                                    GracefulDisconnectReason::UserInitiated,
                                ));
                            }
                            break 'pending_resize;
                        }
                        batch => batch?,
                    };
                    resize_queue.pending = None;
                    resize_queue.mark_in_flight(request, (image.width(), image.height()));
                    let channel_id = batch.channel_id();
                    let messages = batch.into_messages();
                    #[cfg(feature = "udp")]
                    let route_over_udp =
                        active_stage.dvc_tunnel_for_channel(channel_id) == Some(SoftSyncTunnelType::RELIABLE_UDP);
                    #[cfg(not(feature = "udp"))]
                    let route_over_udp = {
                        let _ = channel_id;
                        false
                    };
                    if route_over_udp {
                        #[cfg(feature = "udp")]
                        {
                            let Some(transport) = udp_tunnel.transport.as_ref() else {
                                return Ok(RdpControlFlow::TransportFailure(ironrdp_session::general_err!(
                                    "reliable UDP tunnel is unavailable for a Soft-Sync channel"
                                )));
                            };
                            // What the channel sent before Soft-Sync moved it must arrive first.
                            if let Some(id) = channel_before_tunnel.take() {
                                let Some(result) = complete_send(
                                    writer.finish_channel(id),
                                    &mut link,
                                    close_receiver,
                                    graceful_close_receiver,
                                )
                                .await
                                else {
                                    return Ok(RdpControlFlow::TerminatedGracefully(
                                        GracefulDisconnectReason::UserInitiated,
                                    ));
                                };
                                if let Err(error) = result {
                                    return transport_lost(
                                        ironrdp_session::custom_err!("write dynamic channel data", error),
                                        &mut reader,
                                        &mut active_stage,
                                        &mut image,
                                        close_receiver,
                                    )
                                    .await;
                                }
                            }
                            for message in messages {
                                let payload = message
                                    .encode_unframed_pdu()
                                    .map_err(|error| ironrdp_session::custom_err!("encode tunneled resize", error))?;
                                let Some(result) = complete_send(
                                    transport.send(payload),
                                    &mut link,
                                    close_receiver,
                                    graceful_close_receiver,
                                )
                                .await
                                else {
                                    return Ok(RdpControlFlow::TerminatedGracefully(
                                        GracefulDisconnectReason::UserInitiated,
                                    ));
                                };
                                if let Err(error) = result {
                                    return transport_lost(
                                        ironrdp_session::custom_err!("write pending resize over reliable UDP", error),
                                        &mut reader,
                                        &mut active_stage,
                                        &mut image,
                                        close_receiver,
                                    )
                                    .await;
                                }
                            }
                        }
                    } else {
                        let response_frame = active_stage.encode_dvc_messages(messages)?;
                        let Some(result) = complete_send(
                            writer.send(response_frame),
                            &mut link,
                            close_receiver,
                            graceful_close_receiver,
                        )
                        .await
                        else {
                            return Ok(RdpControlFlow::TerminatedGracefully(
                                GracefulDisconnectReason::UserInitiated,
                            ));
                        };
                        if let Err(error) = result {
                            return transport_lost(
                                ironrdp_session::custom_err!("write pending resize", error),
                                &mut reader,
                                &mut active_stage,
                                &mut image,
                                close_receiver,
                            )
                            .await;
                        }
                    }
                }
                None if resize_queue.drop_metadata_only(&request, (image.width(), image.height())) => {}
                None if resize_queue.keeps_connection(&request) => {
                    resize_queue.pending = None;
                    debug!("Display Control is unavailable, using local scaling");
                }
                None => {
                    return Ok(reconnect_after_resize_fallback(
                        &mut reader,
                        &mut writer,
                        &mut active_stage,
                        &mut image,
                        close_receiver,
                        request,
                        DisplayResizeFallbackReason::DisplayControlUnavailable,
                    )
                    .await);
                }
                Some(false) => {}
            }
        }
    };

    Ok(terminated(&mut active_stage, disconnect_reason))
}

fn terminated(active_stage: &mut ActiveStage, reason: GracefulDisconnectReason) -> RdpControlFlow {
    match active_stage.take_server_error_info() {
        Some(error_info) => RdpControlFlow::ServerErrorInfo { reason, error_info },
        None => RdpControlFlow::TerminatedGracefully(reason),
    }
}

/// How long a send may go on waiting once the user asked to close the session.
const CLOSING_SEND_LIMIT: Duration = Duration::from_secs(2);

/// Waits for `send` while still noticing that the connection died and that the user closes the session.
///
/// A connection accepts data only as fast as the server acknowledges it, so on a dead one a send waits until the
/// operating system gives the connection up.
///
/// Returns `None` when the user closed the session first.
/// That can leave a PDU half sent, so the connection cannot be used any further.
async fn complete_send<E>(
    send: impl Future<Output = Result<(), E>>,
    link: &mut Option<DeadLink>,
    close_receiver: &mut watch::Receiver<bool>,
    graceful_close_receiver: &watch::Receiver<bool>,
) -> Option<Result<(), E>> {
    // The session loop has yet to see the request that this copy waits for.
    let mut graceful_close_receiver = graceful_close_receiver.clone();
    let abandoned = async {
        if graceful_close_receiver.wait_for(|closing| *closing).await.is_err() {
            core::future::pending::<()>().await;
        }
        tokio::time::sleep(CLOSING_SEND_LIMIT).await;
    };
    let watched = async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Some(link) = link {
                link.update_without_reading();
            }
        }
    };
    let send = async {
        tokio::select! {
            biased;
            result = send => Some(result),
            () = abandoned => None,
            never = watched => never,
        }
    };
    cancelable_operation(send, close_receiver).await.flatten()
}

/// How a session ends once its reliable UDP tunnel or a write to the main connection failed with `error`.
///
/// A server that ends the session says why on the main connection, but the client can notice that it closed the tunnel,
/// or that it no longer accepts data, before reading the reason.
/// Reconnecting then would take the session back from the client it was given to, so give the main connection a moment
/// to deliver the reason, or to end without one.
/// A lost network delivers neither.
async fn transport_lost(
    error: SessionError,
    reader: &mut ironrdp_tokio::TokioFramed<tokio::io::ReadHalf<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>>,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    close_receiver: &mut watch::Receiver<bool>,
) -> SessionResult<RdpControlFlow> {
    if network_lost(&error) {
        return Ok(RdpControlFlow::TransportFailure(error));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        let read = cancelable_operation(tokio::time::timeout_at(deadline, reader.read_pdu()), close_receiver).await;
        let (action, payload) = match read {
            None => {
                return Ok(RdpControlFlow::TerminatedGracefully(
                    GracefulDisconnectReason::UserInitiated,
                ));
            }
            Some(Ok(Ok(frame))) => frame,
            Some(Ok(Err(error))) => {
                return ReadFailure::of(&error)
                    .end("read frame", error)
                    .map(RdpControlFlow::TransportFailure);
            }
            Some(Err(_)) => return Ok(RdpControlFlow::TransportFailure(error)),
        };
        for output in active_stage.process(image, action, &payload, reader.last_read_at())? {
            if let ActiveStageOutput::Terminate(reason) = output {
                return Ok(terminated(active_stage, reason));
            }
        }
    }
}

#[cfg(feature = "clipboard")]
fn process_clipboard_message(
    active_stage: &mut ActiveStage,
    event: ClipboardMessage,
) -> SessionResult<Option<crate::svc_transport::Outgoing>> {
    let processed = crate::svc_transport::with_processor(
        active_stage,
        |cliprdr_client: &mut ironrdp_cliprdr::CliprdrClient| -> SessionResult<Option<Vec<SvcMessage>>> {
            // Messages the backend queued for the previous channel can reach a new one before it is ready
            // (the input queue outlives reconnections): they are dropped rather than ending the session.
            let needs_ready = matches!(
                event,
                ClipboardMessage::SendInitiateFileCopy(_)
                    | ClipboardMessage::SendFormatData(_)
                    | ClipboardMessage::SendInitiatePaste(_)
                    | ClipboardMessage::SendFileContentsResponse(_)
            );
            if needs_ready && !cliprdr_client.is_ready() {
                warn!("Dropping a clipboard message sent before the channel is ready");
                return Ok(None);
            }

            let svc_messages = match event {
                ClipboardMessage::SendInitiateCopy(formats) => cliprdr_client.initiate_copy(&formats),
                ClipboardMessage::SendInitiateFileCopy(files) => cliprdr_client.initiate_file_copy(files),
                ClipboardMessage::SendFormatData(response) => cliprdr_client.submit_format_data(response),
                ClipboardMessage::SendInitiatePaste(format) => cliprdr_client.initiate_paste(format),
                ClipboardMessage::SendFileContentsRequest(request) => cliprdr_client.request_file_contents(request),
                ClipboardMessage::SendFileContentsResponse(response) => cliprdr_client.submit_file_contents(response),
                ClipboardMessage::Error(error) => {
                    error!(%error, "Clipboard backend error");
                    return Ok(None);
                }
            };
            svc_messages
                .map(|messages| Some(messages.into()))
                .map_err(|e| ironrdp_session::custom_err!("CLIPRDR", e))
        },
    );
    let Some((svc_messages, route)) = processed else {
        warn!("Clipboard event received, but Cliprdr is not available");
        return Ok(None);
    };

    match svc_messages? {
        Some(svc_messages) => route.encode(active_stage, svc_messages),
        None => Ok(None),
    }
}

#[cfg(feature = "__test")]
pub(crate) fn __test_check_target_certificate(config: &Config, certificate: &[u8]) -> ConnectorResult<()> {
    check_target_certificate(config, || Ok(certificate.to_vec()))
}

#[cfg(feature = "__test")]
pub(crate) fn __test_build_connector(
    config: &Config,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
) -> ConnectorResult<ironrdp_connector::ClientConnector> {
    test_build_connector(config, auto_reconnect_cookie, no_cliprdr_factory(), no_rdpdr_factory())
}

#[cfg(feature = "__test")]
fn no_cliprdr_factory() -> CliprdrFactoryRef<'static> {
    #[cfg(feature = "clipboard")]
    let factory = None;
    #[cfg(not(feature = "clipboard"))]
    let factory = core::marker::PhantomData;
    factory
}

#[cfg(feature = "__test")]
fn no_rdpdr_factory() -> RdpdrFactoryRef<'static> {
    #[cfg(feature = "rdpdr")]
    let factory = None;
    #[cfg(not(feature = "rdpdr"))]
    let factory = core::marker::PhantomData;
    factory
}

/// Builds the connector as [`__test_build_connector`] does, with `rdpdr_factory` building the RDPDR backends.
#[cfg(all(feature = "__test", feature = "rdpdr"))]
pub(crate) fn __test_build_connector_with_rdpdr(
    config: &Config,
    rdpdr_factory: Box<dyn RdpdrBackendFactory + Send>,
) -> ConnectorResult<ironrdp_connector::ClientConnector> {
    let rdpdr_factory = crate::svc_transport::SharedRdpdrFactory::new(rdpdr_factory);
    test_build_connector(config, None, no_cliprdr_factory(), Some(&rdpdr_factory))
}

/// Builds the connector as [`__test_build_connector`] does, with `cliprdr_factory` building the clipboard backends.
#[cfg(all(feature = "__test", feature = "clipboard"))]
pub(crate) fn __test_build_connector_with_clipboard(
    config: &Config,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
    cliprdr_factory: Box<dyn CliprdrBackendFactory + Send>,
) -> ConnectorResult<ironrdp_connector::ClientConnector> {
    let cliprdr_factory = crate::svc_transport::SharedCliprdrFactory::new(cliprdr_factory);
    test_build_connector(
        config,
        auto_reconnect_cookie,
        Some(&cliprdr_factory),
        no_rdpdr_factory(),
    )
}

#[cfg(feature = "__test")]
fn test_build_connector(
    config: &Config,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
    cliprdr_factory: CliprdrFactoryRef<'_>,
    rdpdr_factory: RdpdrFactoryRef<'_>,
) -> ConnectorResult<ironrdp_connector::ClientConnector> {
    let (input_sender, _input_receiver) = RdpInputSender::channel(1);
    let (output_sender, _output_receiver) = crate::output_channel::output_channel(1);
    build_connector(
        config,
        SocketAddr::from(([192, 0, 2, 1], 3389)),
        (&input_sender, &output_sender),
        cliprdr_factory,
        rdpdr_factory,
        RdpdrDevicePolicy::ALLOW_ALL,
        true,
        false,
        auto_reconnect_cookie,
    )
}

#[cfg(feature = "__test")]
pub(crate) fn __test_ordered_input_channel() -> (RdpInputSender, mpsc::UnboundedReceiver<RdpInputEvent>) {
    let (sender, _, ordered, _, _) = RdpInputSender::channel_with_close_signal(1);
    (sender, ordered)
}

#[cfg(all(feature = "__test", feature = "twain"))]
pub(crate) fn __test_twain_channel(
    make_handler: impl FnOnce(ironrdp_rdptwain_native::TwainResponder) -> Box<dyn ironrdp_rdptwain::TwainHandler>,
) -> (Box<dyn ironrdp_dvc::DvcProcessor>, mpsc::Receiver<RdpInputEvent>) {
    let (sender, input, _, _, _) = RdpInputSender::channel_with_close_signal(8);
    (
        Box::new(crate::twain::TwainChannel::with_handler(sender, make_handler)),
        input,
    )
}

#[cfg(all(feature = "__test", feature = "remote-assistance"))]
pub(crate) async fn __test_connect_remote_assistance(
    addresses: &[crate::assistance::MachineAddress],
    attempt_timeout: Option<Duration>,
) -> ConnectorResult<TcpStream> {
    connect_remote_assistance(addresses, attempt_timeout).await
}

#[cfg(all(feature = "__test", feature = "remote-assistance"))]
pub(crate) fn __test_remote_assistance_control(
    active_stage: &mut ActiveStage,
    interact: bool,
) -> SessionResult<Vec<ActiveStageOutput>> {
    Ok(remote_assistance_control_iteration(active_stage, interact)?.outputs)
}

/// Run the active loop on already-connected in-memory transports.
#[cfg(all(feature = "__test", feature = "udp"))]
#[doc(hidden)]
pub async fn __test_active_session(
    connection: ConnectionResult,
    tcp: tokio::io::DuplexStream,
    udp: ironrdp_rdpeudp_tokio::UdpTransport,
    sender: RdpInputSender,
    mut input: mpsc::Receiver<RdpInputEvent>,
    mut channel: mpsc::UnboundedReceiver<RdpInputEvent>,
    mut close: watch::Receiver<bool>,
) -> SessionResult<bool> {
    let (output, _events) = crate::output_channel::output_channel(8);
    let (_graceful, mut graceful) = watch::channel(false);
    let tunnel = UdpTunnel {
        transport: Some(udp),
        ..Default::default()
    };
    Box::pin(active_session(
        UpgradedFramed::new(Box::new(tcp)),
        connection,
        tunnel,
        None,
        None,
        &output,
        None,
        None,
        false,
        ResizeFallback::default(),
        &mut input,
        &mut channel,
        &mut close,
        &mut graceful,
        Some(Duration::from_millis(5)),
        None,
        &mut None,
        &mut 0,
        &sender,
        #[cfg(feature = "telemetry")]
        Instant::now(),
    ))
    .await
    .map(|exit| {
        matches!(
            exit,
            RdpControlFlow::TerminatedGracefully(GracefulDisconnectReason::UserInitiated)
        )
    })
}

#[cfg(feature = "__test")]
pub(crate) fn __test_process_input(
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    events: &[FastPathInputEvent],
) -> SessionResult<(Option<DvcMessageBatch>, Vec<ActiveStageOutput>)> {
    let iteration = process_input(active_stage, image, events)?;
    Ok((iteration.dvc_batch, iteration.outputs))
}

#[cfg(all(feature = "__test", feature = "clipboard"))]
pub(crate) fn __test_process_clipboard_message(
    active_stage: &mut ActiveStage,
    event: ClipboardMessage,
) -> SessionResult<(Option<DvcMessageBatch>, Vec<ActiveStageOutput>)> {
    let iteration = ActiveSessionIteration::channel(process_clipboard_message(active_stage, event)?);
    Ok((iteration.dvc_batch, iteration.outputs))
}

#[cfg(all(feature = "__test", feature = "rail-dvc"))]
pub(crate) fn __test_rail_desktop_orders(
    active_stage: &mut ActiveStage,
    orders: Vec<ironrdp_pdu::window::WindowingOrder>,
) -> SessionResult<(Option<DvcMessageBatch>, Vec<ActiveStageOutput>)> {
    let input = [ActiveStageOutput::WindowingOrders(orders)];
    let iteration = ActiveSessionIteration::channel(synchronize_rail_desktop(active_stage, &input, &mut None)?);
    Ok((iteration.dvc_batch, iteration.outputs))
}

#[cfg(feature = "__test")]
pub(crate) fn __test_process_rail_input(
    active_stage: &mut ActiveStage,
    event: RailInputEvent,
) -> (Option<DvcMessageBatch>, Vec<ActiveStageOutput>) {
    let iteration = rail_request(active_stage, "RAIL input", |rail_client| rail_client.queue_input(event));
    (iteration.dvc_batch, iteration.outputs)
}

/// Hands the RemoteApp support levels both endpoints advertised to the RAIL channel, which sends
/// optional PDUs only when both support them.
fn set_rail_support_level(
    active_stage: &mut ActiveStage,
    level: Option<ironrdp_pdu::rdp::capability_sets::RailSupportLevel>,
) {
    if let (Some(level), Some(rail_client)) = (level, active_stage.get_svc_processor_mut::<RailClient>()) {
        rail_client.set_negotiated_support_level(level);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rdpdr")]
    use core::any::TypeId;
    #[cfg(feature = "rdpdr")]
    use core::sync::atomic::AtomicUsize;
    #[cfg(feature = "rdpdr")]
    use std::collections::BTreeMap;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::input::fast_path::KeyboardFlags;
    #[cfg(feature = "rdpdr")]
    use ironrdp_rdpdr::RdpdrBackend;
    #[cfg(feature = "rdpdr")]
    use ironrdp_rdpdr::pdu::RdpdrPdu;
    #[cfg(feature = "rdpdr")]
    use ironrdp_rdpdr::pdu::efs::{
        CapabilityMessage, CoreCapability, CoreCapabilityKind, DeviceControlRequest, DeviceType,
        ServerDeviceAnnounceResponse, ServerDriveIoRequest, VERSION_MINOR_12, VersionAndIdPdu, VersionAndIdPduKind,
    };
    #[cfg(feature = "rdpdr")]
    use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
    use ironrdp_svc::StaticChannelSet;
    #[cfg(feature = "rdpdr")]
    use ironrdp_svc::SvcProcessor as _;

    use super::*;

    /// Builds the RDPDR channel with the printers the factory lists, as announced without Easy Print.
    #[cfg(feature = "rdpdr")]
    fn build_rdpdr_channel<F: RdpdrBackendFactory + Send + ?Sized>(
        factory: Option<&F>,
        config: &crate::config::RdpdrConfig,
        policy: RdpdrDevicePolicy,
    ) -> ConnectorResult<Option<ironrdp_rdpdr::Rdpdr>> {
        build_rdpdr_channel_with_printers(factory, config, policy, &|_, _| {})
    }

    fn mouse_move(x: u16, y: u16) -> FastPathInputEvent {
        FastPathInputEvent::MouseEvent(MousePdu {
            flags: PointerFlags::MOVE,
            number_of_wheel_rotation_units: 0,
            x_position: x,
            y_position: y,
        })
    }

    // oracle: mutant blocking both readers when a producer has only reserved a slot.
    #[test]
    fn input_reservations_alone_cannot_block_transport_reads() {
        let (sender, receiver) = RdpInputSender::channel(1);
        let mut priority = InputPriority::default();
        assert!(!priority.defer_read(&receiver));
        let _permit = sender.try_reserve().unwrap();
        assert!(!priority.defer_read(&receiver));
    }

    // oracle: mutant deferring reads indefinitely under continuous pointer input,
    // or letting a slow frame run between every two queued events.
    #[test]
    fn continuous_input_makes_progress_without_starving_transport_reads() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        let mut priority = InputPriority::default();
        for _ in 0..2 {
            for _ in 0..8 {
                sender
                    .try_send(RdpInputEvent::FastPath([mouse_move(1, 1)].into_iter().collect()))
                    .unwrap();
                assert!(priority.defer_read(&receiver));
                receiver.try_recv().unwrap();
            }
            sender.try_send(RdpInputEvent::Close).unwrap();
            assert!(!priority.defer_read(&receiver));
            receiver.try_recv().unwrap();
        }
    }

    // oracle: mutant charging a later burst for earlier events across idle periods.
    #[test]
    fn an_empty_queue_returns_the_next_burst_its_full_allowance() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        let mut priority = InputPriority::default();
        for _ in 0..12 {
            sender
                .try_send(RdpInputEvent::FastPath([mouse_move(1, 1)].into_iter().collect()))
                .unwrap();
            assert!(priority.defer_read(&receiver));
            receiver.try_recv().unwrap();
            assert!(!priority.defer_read(&receiver));
        }
    }

    #[test]
    fn input_batcher_delays_mouse_moves_until_the_minimum_interval() {
        let start = tokio::time::Instant::now();
        let mut batcher = FastPathInputBatcher::new(Some(Duration::from_millis(100)), start);

        assert!(batcher.queue([mouse_move(1, 1)], start).is_none());
        assert_eq!(batcher.deadline(), Some(start + Duration::from_millis(100)));
        assert!(
            batcher
                .queue([mouse_move(2, 2)], start + Duration::from_millis(99))
                .is_none()
        );

        let events = batcher
            .flush(start + Duration::from_millis(100))
            .expect("pending mouse movement");
        assert_eq!(events.as_slice(), [mouse_move(1, 1), mouse_move(2, 2)]);
        assert_eq!(batcher.deadline(), None);
    }

    #[test]
    fn input_batcher_keeps_every_relative_move_and_sends_relative_buttons_immediately() {
        let start = tokio::time::Instant::now();
        let mut batcher = FastPathInputBatcher::new(Some(Duration::from_millis(100)), start);
        let relative_move = |x_delta, y_delta| {
            FastPathInputEvent::MouseEventRel(MouseRelPdu {
                flags: PointerRelFlags::MOVE,
                x_delta,
                y_delta,
            })
        };
        let relative_press = FastPathInputEvent::MouseEventRel(MouseRelPdu {
            flags: PointerRelFlags::DOWN | PointerRelFlags::BUTTON1,
            x_delta: 0,
            y_delta: 0,
        });

        assert!(batcher.queue([relative_move(3, -2)], start).is_none());
        assert!(
            batcher
                .queue([relative_move(-1, 4)], start + Duration::from_millis(1))
                .is_none()
        );
        let events = batcher
            .queue([relative_press], start + Duration::from_millis(2))
            .expect("a relative button event forces the pending batch");
        assert_eq!(
            events.as_slice(),
            [relative_move(3, -2), relative_move(-1, 4), relative_press]
        );
    }

    #[test]
    fn input_batcher_sends_forced_and_full_batches_immediately() {
        let start = tokio::time::Instant::now();
        let mut batcher = FastPathInputBatcher::new(Some(Duration::from_millis(100)), start);
        assert!(batcher.queue([mouse_move(1, 1)], start).is_none());

        let events = batcher
            .queue(
                [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e)],
                start + Duration::from_millis(1),
            )
            .expect("keyboard input forces the pending batch");
        assert_eq!(events.len(), 2);

        let events = batcher
            .queue(
                (0..INPUT_BATCH_EVENT_LIMIT).map(|position| {
                    let position = u16::try_from(position).expect("test event count fits in u16");
                    mouse_move(position, position)
                }),
                start + Duration::from_millis(2),
            )
            .expect("the native event-count threshold forces the batch");
        assert_eq!(events.len(), INPUT_BATCH_EVENT_LIMIT);

        assert!(
            batcher
                .queue([mouse_move(20, 20)], start + Duration::from_millis(3))
                .is_none()
        );
        let events = batcher.queue_forced([mouse_move(20, 20)], start + Duration::from_millis(4));
        assert_eq!(events.as_slice(), [mouse_move(20, 20), mouse_move(20, 20)]);
        assert_eq!(batcher.deadline(), None);
    }

    #[cfg(feature = "location")]
    #[test]
    fn location_delivery_timeout_cancels_queued_request() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        let delivery = sender
            .try_send_location(45.5, -73.5, 100, Duration::ZERO)
            .expect("queue location request");

        assert_eq!(delivery.wait(), Err(LocationDeliveryError::Timeout));
        let RdpInputEvent::Location(request) = receiver.try_recv().expect("queued location request") else {
            panic!("expected location request");
        };
        assert!(request.is_cancelled_or_expired());
    }

    #[cfg(feature = "location")]
    #[test]
    fn committed_location_delivery_wins_timeout_race() {
        let (sender, mut receiver) = RdpInputSender::channel(1);
        let delivery = sender
            .try_send_location(45.5, -73.5, 100, Duration::from_secs(1))
            .expect("queue location request");
        let RdpInputEvent::Location(request) = receiver.try_recv().expect("queued location request") else {
            panic!("expected location request");
        };
        request.complete(Ok(()));

        assert_eq!(delivery.wait(), Ok(Ok(())));
    }

    #[cfg(feature = "rdpdr")]
    #[derive(Debug)]
    struct TestRdpdrBackend {
        instance: usize,
        deferred_messages: Vec<SvcMessage>,
        dynamic_drive_count: Arc<AtomicUsize>,
    }

    #[cfg(feature = "rdpdr")]
    impl TestRdpdrBackend {
        fn new(instance: usize) -> Self {
            Self {
                instance,
                deferred_messages: Vec::new(),
                dynamic_drive_count: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn with_deferred_message() -> Self {
            Self {
                instance: 0,
                deferred_messages: vec![SvcMessage::from(RdpdrPdu::EmptyResponse)],
                dynamic_drive_count: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[cfg(feature = "rdpdr")]
    ironrdp_core::impl_as_any!(TestRdpdrBackend);

    #[cfg(feature = "rdpdr")]
    impl RdpdrBackend for TestRdpdrBackend {
        fn handle_server_device_announce_response(
            &mut self,
            _pdu: ServerDeviceAnnounceResponse,
        ) -> ironrdp_pdu::PduResult<()> {
            Ok(())
        }

        fn handle_scard_call(
            &mut self,
            _req: DeviceControlRequest<ScardIoCtlCode>,
            _call: ScardCall,
        ) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn handle_drive_io_request(&mut self, _req: ServerDriveIoRequest) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
            Ok(Vec::new())
        }

        fn poll_deferred_messages(&mut self) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
            Ok(core::mem::take(&mut self.deferred_messages))
        }

        fn add_drive(&mut self, _device_id: u32) -> ironrdp_pdu::PduResult<()> {
            self.dynamic_drive_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn remove_drive(&mut self, _device_id: u32) -> ironrdp_pdu::PduResult<Vec<SvcMessage>> {
            self.dynamic_drive_count.fetch_sub(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[cfg(feature = "rdpdr")]
    #[derive(Debug)]
    struct CountingRdpdrFactory {
        builds: AtomicUsize,
        initial_drives: Vec<RdpdrDrive>,
        drive_hotplug: bool,
        printers: Vec<RdpdrPrinter>,
        ports: Vec<RdpdrPort>,
    }

    #[cfg(feature = "rdpdr")]
    impl CountingRdpdrFactory {
        fn new(initial_drives: Vec<RdpdrDrive>) -> Self {
            Self {
                builds: AtomicUsize::new(0),
                initial_drives,
                drive_hotplug: false,
                printers: Vec::new(),
                ports: Vec::new(),
            }
        }

        fn with_port(mut self, port: RdpdrPort) -> Self {
            self.ports.push(port);
            self
        }

        fn with_drive_hotplug(mut self) -> Self {
            self.drive_hotplug = true;
            self
        }

        fn with_printer(mut self, printer: RdpdrPrinter) -> Self {
            self.printers.push(printer);
            self
        }
    }

    #[cfg(feature = "rdpdr")]
    impl RdpdrBackendFactory for CountingRdpdrFactory {
        fn build_rdpdr_backend(&self) -> RdpdrBackendFactoryResult<RdpdrBackendProduct> {
            let instance = self.builds.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(
                RdpdrBackendProduct::new(Box::new(TestRdpdrBackend::new(instance)), self.initial_drives.clone())
                    .with_drive_hotplug(self.drive_hotplug)
                    .with_printers(self.printers.clone())
                    .with_ports(self.ports.clone()),
            )
        }
    }

    #[cfg(all(feature = "clipboard", feature = "rdpdr"))]
    fn no_cliprdr_factory() -> CliprdrFactoryRef<'static> {
        None
    }

    #[cfg(all(not(feature = "clipboard"), feature = "rdpdr"))]
    fn no_cliprdr_factory() -> CliprdrFactoryRef<'static> {
        core::marker::PhantomData
    }

    fn test_config_builder() -> crate::config::ConfigBuilder {
        let builder = crate::config::ConfigBuilder::new()
            .with_destination(crate::config::Destination::from_parts("127.0.0.1", 3389))
            .with_username("user")
            .with_password("password")
            .with_client_build(1)
            .with_client_dir(r"C:\")
            .with_platform(ironrdp_pdu::rdp::capability_sets::MajorPlatformType::WINDOWS)
            .with_client_name("client");
        #[cfg(feature = "rdpdr")]
        let builder = builder.with_rdpdr(false);
        builder
    }

    #[cfg(feature = "rdpdr")]
    fn test_config() -> Config {
        test_config_builder()
            .with_rdpdr(true)
            .build()
            .expect("test configuration should build")
    }

    // oracle: MS-RDPEGFX 2.2.3 capability flags and the client's own
    // no-decoder filter. Check the actual bytes that survived the filter.
    #[test]
    fn no_avc_client_offers_modern_graphics_and_legacy_fallbacks() {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{CapabilitiesV107Flags, CapabilitySet, CapabilityVersion, GfxPdu};

        let mut graphics = GraphicsPipelineClient::new(Box::new(NativeGraphics { avc: false }), None);
        let messages = graphics.start(1).unwrap();
        let bytes = encode_vec(messages[0].as_ref()).unwrap();
        let GfxPdu::CapabilitiesAdvertise(offer) = ironrdp_core::decode::<GfxPdu>(&bytes).unwrap() else {
            panic!("expected an EGFX capabilities advertisement");
        };
        let versions = offer.0.iter().map(|cap| cap.version).collect::<Vec<_>>();
        assert_eq!(versions.len(), 9);
        assert_eq!(versions.last(), Some(&CapabilityVersion::V8));
        assert!(versions.contains(&CapabilityVersion::V8_1));
        assert!(!versions.contains(&CapabilityVersion::V10_1));
        assert!(
            matches!(offer.0[0].parsed().unwrap(), Some(CapabilitySet::V10_7 {flags}) if flags == CapabilitiesV107Flags::AVC_DISABLED)
        );
    }

    // oracle: MS-RDPEGFX 2.2.3, where these sets offer H.264 unless AVC_DISABLED is set.
    #[test]
    fn a_decoder_offers_avc_with_the_full_cache() {
        use ironrdp_egfx::pdu::{CapabilitiesV81Flags, CapabilitiesV107Flags, CapabilitySet};

        let offer = NativeGraphics { avc: true }.capabilities();
        assert!(matches!(offer[0], CapabilitySet::V10_7 { flags } if flags == CapabilitiesV107Flags::empty()));
        assert!(
            offer.iter().any(
                |set| matches!(set, CapabilitySet::V8_1 { flags } if *flags == CapabilitiesV81Flags::AVC420_ENABLED)
            )
        );
    }

    // oracle: 30 frames before the reset and four afterwards, even if
    // there was no sample at zero between activations.
    #[test]
    fn performance_totals_survive_graphics_channel_reset() {
        let mut perf = PerfCounters::new();
        assert_eq!(perf.count_frames(20), 20);
        assert_eq!(perf.count_frames(30), 10);
        assert_eq!(perf.count_frames(3), 3);
        assert_eq!(perf.count_frames(4), 1);
        assert_eq!(perf.frames_total, 34);
    }

    // oracle: the effective property set and the connector must always describe the same desktop.
    #[test]
    fn initial_display_updates_the_connector_and_its_properties() {
        let config = test_config_builder().build().unwrap();
        let (sender, _) = crate::output_channel::output_channel(1);
        let client = RdpClient::new(config, sender).with_initial_display(2560, 1440, 150);
        let connector = client.config.connector();
        let properties = client.config.properties();
        assert_eq!(connector.desktop_size.width, 2560);
        assert_eq!(connector.desktop_size.height, 1440);
        assert_eq!(connector.desktop_scale_factor, 150);
        assert_eq!(properties.desktop_width().unwrap(), Some(2560));
        assert_eq!(properties.desktop_height().unwrap(), Some(1440));
        assert_eq!(properties.desktop_scale_factor().unwrap(), Some(150));
    }

    // oracle: visibility must survive a missing subscriber and a full event queue.
    #[test]
    fn display_visibility_coalesces_across_activation_and_backpressure() {
        let (sender, _input) = RdpInputSender::channel(1);
        let _permit = sender.try_reserve().unwrap();
        sender.set_output_suppressed(true);
        let mut state = sender.output_suppression.subscribe();
        assert!(*state.borrow_and_update());
        sender.set_output_suppressed(true);
        assert!(!state.has_changed().unwrap());
        sender.set_output_suppressed(false);
        sender.set_output_suppressed(true);
        sender.set_output_suppressed(false);
        assert!(state.has_changed().unwrap());
        assert!(!*state.borrow_and_update());
        assert!(!*sender.output_suppression.subscribe().borrow());
    }

    fn resize_request(width: u16, height: u16) -> ResizeRequest {
        ResizeRequest {
            width,
            height,
            scale_factor: 100,
            physical_size: None,
            layout: None,
        }
    }

    #[cfg(feature = "udp")]
    #[test]
    fn reliable_udp_advertises_only_the_supported_soft_sync_transport() {
        assert!(reliable_udp_multitransport_flags(false).is_none());
        assert_eq!(
            reliable_udp_multitransport_flags(true),
            Some(
                ironrdp_pdu::gcc::MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR
                    | ironrdp_pdu::gcc::MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP
            )
        );
    }

    fn cluster_data_with_redirection(session_id: u32) -> ironrdp_pdu::gcc::ClientClusterData {
        let mut config = test_config_builder().build().expect("test configuration should build");
        config.redirection = Some(crate::redirection::RedirectionHop {
            session_id,
            ..Default::default()
        });
        client_cluster_data(&config, false)
    }

    // oracle: reference FreeRDP/FreeRDP@23aa571c67f5:libfreerdp/core/gcc.c (gcc_write_client_cluster_data sets REDIRECTED_SESSIONID_FIELD_VALID only for a console session or a non-zero RedirectedSessionId)
    #[test]
    fn redirection_hop_without_a_session_does_not_request_the_administrative_session() {
        let cluster_data = cluster_data_with_redirection(0);

        assert!(
            !cluster_data
                .flags
                .contains(ironrdp_pdu::gcc::RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID)
        );
    }

    // oracle: spec MS-RDPBCGR §2.2.1.3.5 (with REDIRECTED_SESSIONID_FIELD_VALID set, RedirectedSessionID is the session the client requests)
    #[test]
    fn redirection_hop_requests_the_session_it_names() {
        let cluster_data = cluster_data_with_redirection(7);

        assert!(
            cluster_data
                .flags
                .contains(ironrdp_pdu::gcc::RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID)
        );
        assert_eq!(cluster_data.redirected_session_id, 7);
    }

    // oracle: reference FreeRDP/FreeRDP@23aa571c67f5:libfreerdp/core/gcc.c (a console session sets REDIRECTED_SESSIONID_FIELD_VALID with RedirectedSessionId 0)
    #[test]
    fn administrative_session_requests_session_0() {
        let config = test_config_builder()
            .with_administrative_session(true)
            .build()
            .expect("test configuration should build");

        let cluster_data = client_cluster_data(&config, false);

        assert!(
            cluster_data
                .flags
                .contains(ironrdp_pdu::gcc::RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID)
        );
        assert_eq!(cluster_data.redirected_session_id, 0);
    }

    // oracle: regression #2202 (RPCH printer restrictions must not disable other device classes).
    #[cfg(all(feature = "gateway", feature = "rdpdr"))]
    #[test]
    fn rpch_gateway_printer_restriction_preserves_other_device_classes() {
        let policy = GatewayRedirectionPolicy::from_rpch_flags(ironrdp_mstsgu::GwRpchRedirectionFlags {
            printer_disabled: true,
            ..Default::default()
        });

        assert!(policy.disables_printer());
        assert!(!policy.disables_drive());
        assert!(!policy.disables_port());
        assert!(!policy.disables_all());
        #[cfg(feature = "clipboard")]
        assert!(!policy.disables_clipboard());
    }

    // oracle: regression #2202 (RPCH port restrictions must not disable other device classes).
    #[cfg(all(feature = "gateway", feature = "rdpdr"))]
    #[test]
    fn rpch_gateway_port_restriction_preserves_other_device_classes() {
        let policy = GatewayRedirectionPolicy::from_rpch_flags(ironrdp_mstsgu::GwRpchRedirectionFlags {
            port_disabled: true,
            ..Default::default()
        });

        assert!(policy.disables_port());
        assert!(!policy.disables_drive());
        assert!(!policy.disables_printer());
        assert!(!policy.disables_all());
        #[cfg(feature = "clipboard")]
        assert!(!policy.disables_clipboard());
    }

    #[cfg(all(feature = "gateway", feature = "clipboard", feature = "rdpdr"))]
    #[test]
    fn gateway_redirection_policy_interprets_flags() {
        let no_policy = GatewayRedirectionPolicy::from_flags(None);
        assert!(!no_policy.disables_clipboard());
        assert!(!no_policy.disables_drive());

        let enable_all = GatewayRedirectionPolicy::from_flags(Some(0x8000_0000));
        assert!(!enable_all.disables_clipboard());
        assert!(!enable_all.disables_drive());

        let disable_clipboard = GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_CLIPBOARD));
        assert!(disable_clipboard.disables_clipboard());
        assert!(!disable_clipboard.disables_drive());

        let disable_drive = GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_DRIVE));
        assert!(!disable_drive.disables_clipboard());
        assert!(disable_drive.disables_drive());
        assert!(!disable_drive.disables_printer());

        let disable_printer = GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_PRINTER));
        assert!(!disable_printer.disables_clipboard());
        assert!(!disable_printer.disables_drive());
        assert!(disable_printer.disables_printer());
        assert!(!disable_printer.disables_port());

        let disable_port = GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_PORT));
        assert!(disable_port.disables_port());
        assert!(!disable_port.disables_drive());
        assert!(!disable_port.disables_printer());

        let disable_all = GatewayRedirectionPolicy::from_flags(Some(
            HTTP_TUNNEL_REDIR_DISABLE_ALL | HTTP_TUNNEL_REDIR_DISABLE_CLIPBOARD,
        ));
        assert!(disable_all.disables_clipboard());
        assert!(disable_all.disables_drive());
        assert!(disable_all.disables_printer());
        assert!(disable_all.disables_port());
        assert!(disable_all.disables_all());
    }

    // oracle: spec MS-TSGU §2.2.5.3.7 (HTTP_TUNNEL_REDIR_DISABLE_PNP, HTTP_TUNNEL_REDIR_DISABLE_ALL)
    #[cfg(all(feature = "gateway", any(feature = "usb", feature = "pnp")))]
    #[test]
    fn gateway_redirection_policy_governs_pnp_and_usb() {
        assert!(!GatewayRedirectionPolicy::from_flags(None).disables_pnp());
        assert!(!GatewayRedirectionPolicy::from_flags(Some(0x8000_0000)).disables_pnp());
        assert!(GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_PNP)).disables_pnp());
        assert!(GatewayRedirectionPolicy::from_flags(Some(HTTP_TUNNEL_REDIR_DISABLE_ALL)).disables_pnp());
    }

    // oracle: spec MS-TSGU §2.2.9.2.1.5 (pnpRedirectionDisabled, disableAllRedirection)
    #[cfg(all(feature = "gateway", any(feature = "usb", feature = "pnp")))]
    #[test]
    fn rpch_gateway_policy_governs_pnp_and_usb() {
        let rpch = |flags| GatewayRedirectionPolicy::from_rpch_flags(flags);
        assert!(!rpch(ironrdp_mstsgu::GwRpchRedirectionFlags::default()).disables_pnp());
        assert!(
            rpch(ironrdp_mstsgu::GwRpchRedirectionFlags {
                pnp_disabled: true,
                ..Default::default()
            })
            .disables_pnp()
        );
        assert!(
            rpch(ironrdp_mstsgu::GwRpchRedirectionFlags {
                disable_all: true,
                ..Default::default()
            })
            .disables_pnp()
        );
        assert!(
            !rpch(ironrdp_mstsgu::GwRpchRedirectionFlags {
                printer_disabled: true,
                ..Default::default()
            })
            .disables_pnp()
        );
    }

    fn local_resize_queue() -> ResizeQueue {
        ResizeQueue {
            fallback: ResizeFallback::ScaleLocally,
            ..ResizeQueue::default()
        }
    }

    // oracle: mutant another ignored layout or an intermediate drag event restarts the eight-second wait.
    #[test]
    fn a_newer_window_size_waits_only_for_the_first_grace_period() {
        let mut queue = local_resize_queue();
        let size = (800, 600);
        let first = resize_request(1024, 768);
        queue.mark_in_flight(first.clone(), size);
        let hard = queue.deadline().unwrap();
        queue.defer(first);
        assert_eq!(queue.deadline(), Some(hard));

        queue.defer(resize_request(1280, 720));
        let early = queue.deadline().unwrap();
        assert_eq!(hard - early, DISPLAY_CONTROL_READY_TIMEOUT - Duration::from_millis(600));
        queue.defer(resize_request(1440, 900));
        assert_eq!(queue.deadline(), Some(early));
        assert_eq!(queue.timed_out_request(early - Duration::from_nanos(1), size), None);
        assert!(queue.in_flight.is_some());
        assert_eq!(queue.timed_out_request(early, size), None);
        assert!(queue.in_flight.is_none());
        assert_eq!(queue.pending_request(size), Some(resize_request(1440, 900)));
        assert!(queue.deadline().is_none());
    }

    // oracle: mutant the earlier reset consumes the replacement or forces a redundant layout.
    #[test]
    fn a_slow_first_reset_keeps_the_newer_layout_in_flight() {
        let mut queue = local_resize_queue();
        let size = (800, 600);
        queue.mark_in_flight(resize_request(1024, 768), size);
        queue.defer(resize_request(1280, 720));
        let early = queue.deadline().unwrap();
        assert_eq!(queue.timed_out_request(early, size), None);
        let next = queue.pending_request(size).unwrap();
        queue.mark_in_flight(next.clone(), size);
        assert!(!queue.completed((1024, 768)));
        assert!(queue.in_flight.is_some());
        assert!(queue.pending.is_none());
        assert!(queue.completed((1280, 720)));
        assert!(queue.asks_for_current_layout(&next, (1280, 720)));
    }

    // oracle: mutant an out-of-order reset leaves the desktop at the obsolete size or loops forever.
    #[rstest::rstest]
    #[case((1280, 720))]
    #[case((800, 600))]
    fn a_late_obsolete_layout_reapplies_the_last_size_only_once(#[case] target: (u16, u16)) {
        let mut queue = local_resize_queue();
        let size = (800, 600);
        queue.mark_in_flight(resize_request(1024, 768), size);
        let latest = resize_request(target.0, target.1);
        queue.defer(latest.clone());
        assert_eq!(queue.timed_out_request(queue.deadline().unwrap(), size), None);
        queue.mark_in_flight(latest.clone(), size);
        if target != size {
            assert!(queue.completed(target));
        }
        let old = (1024, 768);
        assert!(!queue.completed(old));
        assert_eq!(queue.pending_request(old), Some(latest.clone()));
        queue.mark_in_flight(latest, old);
        assert!(queue.completed(target));
        assert!(!queue.completed(old));
        assert!(queue.pending_request(old).is_none());
    }

    // oracle: mutant shortening a reconnect deadline or replacing a monitor topology with a window size.
    #[test]
    fn explicit_layouts_and_reconnecting_viewers_keep_the_full_timeout() {
        let size = (800, 600);
        let layout = DisplayControlMonitorLayout::new_single_primary_monitor(1280, 720, None, None).unwrap();
        for (mut queue, first, next) in [
            (
                ResizeQueue::default(),
                resize_request(1024, 768),
                resize_request(1280, 720),
            ),
            (
                local_resize_queue(),
                resize_request(1024, 768),
                ResizeRequest::from_layout(layout.clone()),
            ),
            (
                local_resize_queue(),
                ResizeRequest::from_layout(layout),
                resize_request(1024, 768),
            ),
        ] {
            queue.mark_in_flight(first, size);
            let deadline = queue.deadline().unwrap();
            queue.defer(next);
            assert_eq!(queue.deadline(), Some(deadline));
        }
    }

    // oracle: mutant treating a silent Display Control channel as an interrupted activation.
    #[test]
    fn local_scaling_waits_for_late_capabilities_and_promotes_the_last_size_after_a_timeout() {
        let mut queue = ResizeQueue {
            fallback: ResizeFallback::ScaleLocally,
            ..ResizeQueue::default()
        };
        let size = (800, 600);
        queue.defer(resize_request(1024, 768));
        queue.defer(resize_request(1280, 720));
        assert!(queue.deadline().is_none());
        let late = tokio::time::Instant::now() + DISPLAY_CONTROL_READY_TIMEOUT;
        assert_eq!(queue.timed_out_request(late, size), None);
        let first = queue.pending_request(size).unwrap();
        assert_eq!(first, resize_request(1280, 720));
        queue.mark_in_flight(first, size);
        let deadline = queue.deadline().expect("an interrupted activation must still time out");
        queue.defer(resize_request(1440, 900));
        assert_eq!(queue.timed_out_request(deadline, size), None);
        assert!(queue.in_flight.is_none());
        assert_eq!(queue.pending_request(size), Some(resize_request(1440, 900)));
        assert!(queue.deadline().is_none());
    }

    // oracle: spec MS-RDPEDISP §3.2.5.2 limits a single monitor to the server's maximum area.
    #[test]
    fn fitted_single_monitor_size_controls_completion_and_duplicate_detection() {
        let caps = DisplayControlCapabilities::new(1, 1280, 720).unwrap();
        let mut request = resize_request(2560, 1440);
        let fitted = request.fit(&caps).unwrap();
        assert_eq!(fitted.desktop_size(), (1280, 720));
        assert_eq!(request, resize_request(1280, 720));
        let mut queue = ResizeQueue::default();
        queue.mark_in_flight(request.clone(), (800, 600));
        assert!(queue.completed((1280, 720)));
        assert!(queue.asks_for_current_layout(&request, (1280, 720)));
        queue.mark_in_flight(request, (1280, 720));
        assert!(queue.deadline().is_none());
    }

    // oracle: mutant reconnecting on a rejected single monitor or suppressing a topology change.
    #[test]
    fn local_scaling_is_opt_in_and_only_handles_single_monitor_resizes() {
        let caps = DisplayControlCapabilities::new(1, 100, 100).unwrap();
        let mut request = resize_request(1280, 720);
        assert!(request.fit(&caps).is_err());
        let mut queue = ResizeQueue::default();
        assert!(!queue.keeps_connection(&request));
        queue.fallback = ResizeFallback::ScaleLocally;
        assert!(queue.keeps_connection(&request));
        let layout = DisplayControlMonitorLayout::new_single_primary_monitor(1280, 720, None, None).unwrap();
        assert!(!queue.keeps_connection(&ResizeRequest::from_layout(layout)));
    }

    // oracle: a scale change can complete without a new framebuffer.
    #[test]
    fn scale_only_update_does_not_hold_up_the_next_resize() {
        let mut queue = ResizeQueue::default();
        let size = (1280, 720);
        let previous = resize_request(size.0, size.1);
        queue.mark_in_flight(previous.clone(), (800, 600));
        assert!(queue.completed(size));
        let mut scale = previous.clone();
        scale.scale_factor = 150;
        queue.mark_in_flight(scale, size);
        assert!(queue.deadline().is_none());
        assert!(!queue.asks_for_current_layout(&previous, size));

        queue.mark_in_flight(resize_request(1440, 900), size);
        assert!(queue.deadline().is_some());
        assert!(queue.completed((1440, 900)));
    }

    #[test]
    fn resize_queue_coalesces_later_requests_until_reactivation() {
        let first = resize_request(1024, 768);
        let latest = resize_request(1600, 900);
        let mut queue = ResizeQueue::default();
        queue.mark_in_flight(first, (800, 600));
        let deadline = queue.deadline().expect("in-flight resize must have a deadline");
        queue.defer(latest.clone());

        assert_eq!(
            queue.timed_out_request(deadline, (800, 600)),
            Some((latest.clone(), DisplayResizeFallbackReason::ReactivationTimedOut))
        );
        queue.completed((1024, 768));
        assert!(queue.in_flight.is_none());
        assert_eq!(
            queue.pending.as_ref().map(|pending| pending.request.clone()),
            Some(latest)
        );
    }

    #[test]
    fn monitor_layout_requests_fall_back_to_the_matching_gcc_monitors() {
        let layout = DisplayControlMonitorLayout::new(&[
            MonitorLayoutEntry::new_primary(1920, 1080).unwrap(),
            MonitorLayoutEntry::new_secondary(1080, 1920)
                .unwrap()
                .with_position(1920, -420)
                .unwrap(),
        ])
        .unwrap();
        let request = ResizeRequest::from_layout(layout);
        assert_eq!((request.width, request.height), (3000, 1920));

        let RdpControlFlow::ReconnectWithNewSize {
            width,
            height,
            monitor_layout,
            ..
        } = request.reconnect_with_new_size(DisplayResizeFallbackReason::DisplayControlUnavailable)
        else {
            panic!("expected a reconnection");
        };
        assert_eq!((width, height), (3000, 1920));
        let monitors = monitor_layout.expect("a layout request carries monitors").monitors;
        assert_eq!(monitors.len(), 2);
        assert_eq!(
            (monitors[0].left, monitors[0].top, monitors[0].right, monitors[0].bottom),
            (0, 0, 1919, 1079)
        );
        assert!(monitors[0].flags.contains(MonitorFlags::PRIMARY));
        assert_eq!(
            (monitors[1].left, monitors[1].top, monitors[1].right, monitors[1].bottom),
            (1920, -420, 2999, 1499)
        );
        assert!(monitors[1].flags.is_empty());

        // A plain resize clears any topology a previous layout fallback configured.
        let RdpControlFlow::ReconnectWithNewSize { monitor_layout, .. } =
            resize_request(1024, 768).reconnect_with_new_size(DisplayResizeFallbackReason::DisplayControlUnavailable)
        else {
            panic!("expected a reconnection");
        };
        assert!(monitor_layout.is_none());
    }

    #[test]
    fn monitor_layout_fallback_respects_the_virtual_desktop_limit() {
        let monitors = (0..5)
            .map(|index| {
                let entry = if index == 0 {
                    MonitorLayoutEntry::new_primary(8192, 200).unwrap()
                } else {
                    MonitorLayoutEntry::new_secondary(8192, 200).unwrap()
                };
                entry.with_position(index * 8192, 0).unwrap()
            })
            .collect::<Vec<_>>();
        let request = ResizeRequest::from_layout(DisplayControlMonitorLayout::new(&monitors).unwrap());

        let RdpControlFlow::ReconnectWithNewSize {
            width,
            height,
            monitor_layout,
            ..
        } = request.reconnect_with_new_size(DisplayResizeFallbackReason::DisplayControlUnavailable)
        else {
            panic!("expected a reconnection");
        };
        assert!(monitor_layout.is_none());
        assert_eq!((width, height), (8192, 200));
    }

    #[test]
    fn monitor_layout_fallback_fits_the_gcc_monitor_limit() {
        let monitors = (0..17)
            .map(|index| {
                let entry = if index == 0 {
                    MonitorLayoutEntry::new_primary(200, 200).unwrap()
                } else {
                    MonitorLayoutEntry::new_secondary(200, 200).unwrap()
                };
                entry.with_position(index * 200, 0).unwrap()
            })
            .collect::<Vec<_>>();
        let request = ResizeRequest::from_layout(DisplayControlMonitorLayout::new(&monitors).unwrap());

        let RdpControlFlow::ReconnectWithNewSize {
            width,
            height,
            monitor_layout,
            ..
        } = request.reconnect_with_new_size(DisplayResizeFallbackReason::DisplayControlUnavailable)
        else {
            panic!("expected a reconnection");
        };
        let monitors = monitor_layout.expect("the reduced layout is still valid").monitors;
        assert_eq!(monitors.len(), MONITOR_COUNT_MAX);
        assert!(monitors[0].flags.contains(MonitorFlags::PRIMARY));
        assert_eq!((width, height), (3200, 200));
    }

    #[test]
    fn resize_queue_times_out_while_waiting_for_display_control_capabilities() {
        let request = resize_request(1280, 720);
        let mut queue = ResizeQueue::default();
        queue.defer(request.clone());
        let deadline = queue.deadline().expect("pending resize must have a deadline");

        assert_eq!(
            queue.timed_out_request(deadline - Duration::from_millis(1), (800, 600)),
            None
        );
        assert_eq!(
            queue.timed_out_request(deadline, (800, 600)),
            Some((request, DisplayResizeFallbackReason::CapabilitiesTimedOut))
        );
    }

    #[test]
    fn auto_reconnect_policy_requires_a_cookie_and_respects_its_limit() {
        let policy = AutoReconnectPolicy::new(2);

        assert_eq!(policy.next_attempt(0, false), None);
        assert_eq!(policy.next_attempt(0, true), Some(1));
        assert_eq!(policy.next_attempt(1, true), Some(2));
        assert_eq!(policy.next_attempt(2, true), None);
    }

    #[test]
    fn zero_auto_reconnect_limit_disables_retries() {
        assert_eq!(AutoReconnectPolicy::new(0).next_attempt(0, true), None);
    }

    // oracle: queued events target the old desktop. A pending close cancels
    // the next attempt even if the old connection failed before reading it.
    #[test]
    fn reconnect_discards_old_input_and_honors_a_pending_close() {
        let (sender, mut receiver) = RdpInputSender::channel(2);
        sender.try_send(RdpInputEvent::FastPath(SmallVec::new())).unwrap();
        assert!(discard_interrupted_input(&mut receiver));
        assert!(receiver.is_empty());
        sender.try_send(RdpInputEvent::Close).unwrap();
        assert!(!discard_interrupted_input(&mut receiver));
    }

    // oracle: closing an interrupted viewer must terminate the connection
    // loop, both before the prompt and during the reconnect delay.
    #[tokio::test]
    async fn user_close_wins_over_a_server_authorized_reconnect() {
        let (output, mut events) = crate::output_channel::output_channel(2);
        let mut client = RdpClient::new(test_config_builder().build().unwrap(), output);
        let sender = client.input_sender();
        let cookie = ServerAutoReconnect {
            logon_id: 42,
            random_bits: [0x42; 16],
        };
        let policy = Some(AutoReconnectPolicy::new(1));
        let mut attempts = 0;
        let mut interruption = Interruption::starting(tokio::time::Instant::now());
        let interrupted = client.try_auto_reconnect(
            policy,
            &mut attempts,
            &mut interruption,
            AttemptFailure::Answered,
            Some(&cookie),
        );
        let viewer = async {
            let Some(RdpOutputEvent::AutoReconnecting {
                response,
                attempt,
                maximum_attempts,
                ..
            }) = events.recv().await
            else {
                panic!("expected automatic reconnect notification");
            };
            assert_eq!((attempt, maximum_attempts), (1, 1));
            response.send(AutoReconnectDecision::Continue).unwrap();
            tokio::task::yield_now().await;
            sender.request_close();
        };
        let (retry, ()) = tokio::join!(interrupted, viewer);
        assert!(!retry);
        assert_eq!(attempts, 1);

        let (output, _events) = crate::output_channel::output_channel(2);
        let mut client = RdpClient::new(test_config_builder().build().unwrap(), output);
        client.input_sender().request_graceful_close();
        attempts = 0;
        assert!(
            !client
                .try_auto_reconnect(
                    policy,
                    &mut attempts,
                    &mut interruption,
                    AttemptFailure::Answered,
                    Some(&cookie)
                )
                .await
        );
        assert_eq!(attempts, 0);
    }

    // oracle: spec MS-RDPBCGR §2.2.2.3 (a server that ends the session says so on the main connection)
    #[tokio::test(start_paused = true)]
    async fn a_lost_tunnel_waits_for_the_server_to_end_the_session() {
        use tokio::io::AsyncWriteExt as _;

        async fn ends_after(main_connection: &[u8], then_closes: bool) -> RdpControlFlow {
            let (client, mut server) = tokio::io::duplex(64);
            server.write_all(main_connection).await.unwrap();
            let _server = (!then_closes).then_some(server);
            let stream: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(client);
            let (mut reader, _writer) = split_tokio_framed(UpgradedFramed::new(stream));
            let mut active_stage = ActiveStageBuilder {
                static_channels: StaticChannelSet::new(),
                user_channel_id: 1001,
                io_channel_id: 1003,
                message_channel_id: None,
                share_id: 0,
                compression_type: None,
                enable_server_pointer: false,
                pointer_software_rendering: false,
            }
            .build();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, 16, 16);
            let (_close, mut close_receiver) = watch::channel(false);
            let error = ironrdp_session::general_err!("reliable UDP tunnel closed");
            transport_lost(error, &mut reader, &mut active_stage, &mut image, &mut close_receiver)
                .await
                .unwrap()
        }

        // MCS Disconnect Provider Ultimatum with the reason rn-provider-initiated.
        let ultimatum = [0x03, 0x00, 0x00, 0x09, 0x02, 0xf0, 0x80, 0x20, 0x80];
        assert!(matches!(
            ends_after(&ultimatum, false).await,
            RdpControlFlow::TerminatedGracefully(GracefulDisconnectReason::ServerInitiated)
        ));
        // Without a reason, the server closing the main connection must still be recognized as such.
        assert!(matches!(
            ends_after(&[], true).await,
            RdpControlFlow::TransportFailure(error) if closed_by_server(&error)
        ));
        assert!(matches!(
            ends_after(&[], false).await,
            RdpControlFlow::TransportFailure(error) if !closed_by_server(&error)
        ));
    }

    // oracle: a user who closes the window of a dead connection must not wait for the operating system to give it up,
    // and a send that is only slow must still complete.
    #[tokio::test(start_paused = true)]
    async fn a_send_that_waits_ends_with_the_session() {
        let start = tokio::time::Instant::now();
        let mut link = None;
        let (close, mut close_receiver) = watch::channel(false);
        let (graceful_close, graceful_close_receiver) = watch::channel(false);
        let stuck = || core::future::pending::<io::Result<()>>();
        let slow = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            io::Result::Ok(())
        };

        let closing = async {
            graceful_close.send(true).unwrap();
        };
        let (sent, ()) = tokio::join!(
            complete_send(slow, &mut link, &mut close_receiver, &graceful_close_receiver),
            closing
        );
        assert!(matches!(sent, Some(Ok(()))));

        let sent = complete_send(stuck(), &mut link, &mut close_receiver, &graceful_close_receiver).await;
        assert!(sent.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));

        close.send(true).unwrap();
        let before = tokio::time::Instant::now();
        let sent = complete_send(stuck(), &mut link, &mut close_receiver, &graceful_close_receiver).await;
        assert!(sent.is_none());
        assert_eq!(before.elapsed(), Duration::ZERO);
    }

    // oracle: closing the window while waiting for the next attempt must not wait for it.
    #[tokio::test(start_paused = true)]
    async fn user_close_ends_the_wait_for_a_later_attempt() {
        let (output, mut events) = crate::output_channel::output_channel(2);
        let mut client = RdpClient::new(test_config_builder().build().unwrap(), output);
        let sender = client.input_sender();
        let cookie = ServerAutoReconnect {
            logon_id: 42,
            random_bits: [0x42; 16],
        };
        let start = tokio::time::Instant::now();
        let mut attempts = 5;
        let mut interruption = Interruption {
            attempts,
            ..Interruption::starting(start)
        };
        let policy = Some(AutoReconnectPolicy::new(200));
        let retried = client.try_auto_reconnect(
            policy,
            &mut attempts,
            &mut interruption,
            AttemptFailure::Answered,
            Some(&cookie),
        );
        let viewer = async {
            let Some(RdpOutputEvent::AutoReconnecting { response, .. }) = events.recv().await else {
                panic!("expected automatic reconnect notification");
            };
            response.send(AutoReconnectDecision::Continue).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            sender.request_close();
        };
        let (retry, ()) = tokio::join!(retried, viewer);
        assert!(!retry);
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    // oracle: with_auto_reconnect promises a prompt first attempt and an end after five minutes.
    #[tokio::test(start_paused = true)]
    async fn reconnection_attempts_start_at_once_and_stop_after_five_minutes() {
        let start = tokio::time::Instant::now();
        let mut interruption = Interruption::starting(start);
        assert_eq!(interruption.next_start(start), Some(start));
        assert!(interruption.next_start(start).is_some_and(|next| start < next));
        let late = start + Duration::from_secs(299);
        assert!(interruption.next_start(late).is_some_and(|next| next <= late));
        assert_eq!(interruption.next_start(start + Duration::from_secs(300)), None);
    }

    // oracle: with_auto_reconnect limits the attempts that reach the server.
    #[tokio::test(start_paused = true)]
    async fn attempts_without_a_network_do_not_use_up_the_limit() {
        let (output, mut events) = crate::output_channel::output_channel(2);
        let mut client = RdpClient::new(test_config_builder().build().unwrap(), output);
        let cookie = ServerAutoReconnect {
            logon_id: 42,
            random_bits: [0x42; 16],
        };
        let policy = Some(AutoReconnectPolicy::new(2));
        let mut attempts = 0;
        let mut interruption = Interruption::starting(tokio::time::Instant::now());
        let retries = async {
            for (failure, retried) in [
                (AttemptFailure::Answered, true),
                (AttemptFailure::Unreachable, true),
                (AttemptFailure::Unreachable, true),
                (AttemptFailure::Answered, true),
                (AttemptFailure::Answered, false),
            ] {
                assert_eq!(
                    client
                        .try_auto_reconnect(policy, &mut attempts, &mut interruption, failure, Some(&cookie))
                        .await,
                    retried
                );
            }
        };
        let viewer = async {
            while let Some(event) = events.recv().await {
                if let RdpOutputEvent::AutoReconnecting { response, .. } = event {
                    response.send(AutoReconnectDecision::Continue).unwrap();
                }
            }
        };
        tokio::select! {
            () = retries => {}
            () = viewer => {}
        }
        assert_eq!(attempts, 2);
    }

    // oracle: spec MS-CSSP §2.2.1 (a server without `errorCode` refuses a sign-in by closing the connection), and a
    // refusal that comes later than the client waits is still a refusal.
    #[tokio::test]
    async fn a_failed_sign_in_is_repeated_only_when_the_network_was_lost() {
        async fn failing_during(step: ConnectStep, error: io::Error) -> AttemptFailure {
            let config = test_config_builder().build().unwrap();
            let timer = ConnectionTimer::start(&config, ConnectStep::Negotiation);
            let steps = async {
                timer.enter(step);
                Err::<(), _>(ironrdp_connector::custom_err!("read frame", error))
            };
            let error = timer.bound(steps).await.unwrap_err();
            AttemptFailure::of(&error, config.sign_in.started())
        }

        let kind = |kind: io::ErrorKind| io::Error::from(kind);
        for (step, error, expected) in [
            (
                ConnectStep::Negotiation,
                kind(io::ErrorKind::ConnectionReset),
                AttemptFailure::Answered,
            ),
            (
                ConnectStep::TlsUpgrade,
                kind(io::ErrorKind::UnexpectedEof),
                AttemptFailure::Answered,
            ),
            (
                ConnectStep::TlsUpgrade,
                kind(io::ErrorKind::TimedOut),
                AttemptFailure::Unreachable,
            ),
            // rustls reports an untrusted certificate as invalid data.
            (
                ConnectStep::TlsUpgrade,
                kind(io::ErrorKind::InvalidData),
                AttemptFailure::Final,
            ),
            (
                ConnectStep::Finalization,
                kind(io::ErrorKind::ConnectionReset),
                AttemptFailure::Final,
            ),
            (
                ConnectStep::Finalization,
                kind(io::ErrorKind::UnexpectedEof),
                AttemptFailure::Final,
            ),
            (
                ConnectStep::Finalization,
                kind(io::ErrorKind::TimedOut),
                AttemptFailure::Final,
            ),
            (
                ConnectStep::Finalization,
                kind(io::ErrorKind::NetworkUnreachable),
                AttemptFailure::Unreachable,
            ),
        ] {
            assert_eq!(failing_during(step, error).await, expected, "{step:?}");
        }
        assert_eq!(
            AttemptFailure::of(&ironrdp_connector::general_err!("access denied"), false),
            AttemptFailure::Final
        );
    }

    // oracle: only the operating system knows that the peer stopped acknowledging data.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_the_operating_system_gave_up_is_a_lost_network() {
        const ETIMEDOUT: i32 = 110;
        let error = ironrdp_connector::custom_err!("read frame", io::Error::from_raw_os_error(ETIMEDOUT));
        assert_eq!(AttemptFailure::of(&error, true), AttemptFailure::Unreachable);
    }

    // oracle: mutant that abandons a sign-in and submits the credentials again
    #[tokio::test(start_paused = true)]
    async fn an_attempt_is_limited_until_it_signs_in() {
        async fn slow_attempt(presents_credentials: bool) -> bool {
            let sign_in = SignIn::default();
            let attempt = async {
                if presents_credentials {
                    sign_in.start();
                }
                tokio::time::sleep(RECONNECT_ATTEMPT_LIMIT * 10).await;
                Some(Ok(()))
            };
            within_attempt_limit(&sign_in, attempt).await.unwrap().is_ok()
        }

        assert!(slow_attempt(true).await);
        assert!(!slow_attempt(false).await);
    }

    // oracle: mutant decode error classified as a transport failure; error chain not followed past its first error
    #[test]
    fn protocol_decode_errors_do_not_trigger_auto_reconnect() {
        let decode_error = ironrdp_pdu::find_size(&[0x01]).expect_err("invalid fast-path action must fail");
        let protocol_error = io::Error::other(decode_error);

        assert!(matches!(ReadFailure::of(&protocol_error), ReadFailure::Protocol));
        assert!(matches!(
            ReadFailure::of(&io::Error::from(io::ErrorKind::ConnectionReset)),
            ReadFailure::Transport
        ));

        let transport_error = ironrdp_session::custom_err!(
            "read activation",
            ironrdp_connector::custom_err!("read frame", io::Error::from(io::ErrorKind::ConnectionReset))
        );
        assert!(matches!(
            ReadFailure::in_chain(&transport_error),
            ReadFailure::Transport
        ));

        let protocol_error = ironrdp_session::custom_err!(
            "read activation",
            ironrdp_connector::custom_err!("read frame", protocol_error)
        );
        assert!(matches!(ReadFailure::in_chain(&protocol_error), ReadFailure::Protocol));
    }

    #[test]
    fn input_sender_bounds_events_but_close_bypasses_the_queue() {
        let (sender, mut receiver, _, mut close_receiver, _) = RdpInputSender::channel_with_close_signal(1);
        sender
            .try_send(RdpInputEvent::Resize {
                width: 1024,
                height: 768,
                scale_factor: 100,
                physical_size: None,
            })
            .expect("the first event fits");
        assert!(
            sender
                .try_send(RdpInputEvent::Resize {
                    width: 1280,
                    height: 720,
                    scale_factor: 100,
                    physical_size: None,
                })
                .is_err()
        );

        sender.request_close();
        assert!(close_receiver.has_changed().expect("close sender is alive"));
        assert!(*close_receiver.borrow_and_update());
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
    }

    #[test]
    fn graceful_close_bypasses_the_input_queue_without_cancelling_the_session() {
        let (sender, mut receiver, _, close_receiver, mut graceful_close_receiver) =
            RdpInputSender::channel_with_close_signal(1);
        sender
            .try_send(RdpInputEvent::Resize {
                width: 1024,
                height: 768,
                scale_factor: 100,
                physical_size: None,
            })
            .expect("the first event fits");

        sender.request_graceful_close();

        assert!(!close_receiver.has_changed().expect("close sender is alive"));
        assert!(
            graceful_close_receiver
                .has_changed()
                .expect("graceful close sender is alive")
        );
        assert!(*graceful_close_receiver.borrow_and_update());
        assert!(matches!(receiver.try_recv(), Ok(RdpInputEvent::Resize { .. })));
    }

    #[test]
    fn session_status_counts_only_user_input() {
        let keyboard = RdpInputEvent::FastPath(
            [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1e)]
                .into_iter()
                .collect(),
        );
        assert!(keyboard.is_user_input());
        assert!(RdpInputEvent::DismissHoveringTouchContact { contact_id: 1 }.is_user_input());
        // oracle: mutant CommitText left out of is_user_input
        #[cfg(feature = "text-input")]
        assert!(RdpInputEvent::CommitText("a".to_owned()).is_user_input());
        assert!(!RdpInputEvent::Close.is_user_input());
        assert!(
            !RdpInputEvent::Resize {
                width: 1024,
                height: 768,
                scale_factor: 100,
                physical_size: None,
            }
            .is_user_input()
        );

        let (sender, _receiver) = RdpInputSender::channel(1);
        assert_eq!(sender.last_user_input_sent(), None);
        assert!(!sender.auto_reconnect_cookie_available());

        let before = Instant::now();
        sender.session_status.record_user_input_sent();
        sender.session_status.set_auto_reconnect_cookie_available(true);
        let clone = sender.clone();
        assert!(clone.last_user_input_sent().is_some_and(|sent| sent >= before));
        assert!(clone.auto_reconnect_cookie_available());
        sender.session_status.set_auto_reconnect_cookie_available(false);
        assert!(!clone.auto_reconnect_cookie_available());
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2872#issuecomment-7844040574
    #[test]
    fn token_only_redirect_preserves_the_tcp_route_and_server_identity() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer = listener.local_addr().unwrap();
            let target_host = "127.0.0.1";
            let replacement = tokio::net::TcpListener::bind((target_host, 0)).await.unwrap();
            let target_peer = replacement.local_addr().unwrap();
            let mut config = test_config_builder()
                .with_destination(crate::config::Destination::from_parts("127.0.0.2", target_peer.port()))
                .with_initial_tcp_destination(crate::config::Destination::new(peer.to_string()).unwrap())
                .build()
                .unwrap();
            assert_eq!(
                tcp_connect_destination(&config).await.unwrap().peer_addr().unwrap(),
                peer
            );
            let redirect = ServerRedirectionPdu {
                load_balance_info: Some(b"routing-token\r\n".to_vec()),
                ..Default::default()
            };
            crate::redirection::apply_server_redirection(&mut config, &redirect).unwrap();
            assert_eq!(
                tcp_connect_destination(&config).await.unwrap().peer_addr().unwrap(),
                peer
            );
            assert_eq!(config.destination().name(), "127.0.0.2");
            let target = ServerRedirectionPdu {
                target_net_address: Some(target_host.into()),
                target_fqdn: Some("127.0.0.3".into()),
                ..Default::default()
            };
            crate::redirection::apply_server_redirection(&mut config, &target).unwrap();
            crate::redirection::apply_server_redirection(&mut config, &redirect).unwrap();
            assert_eq!(
                tcp_connect_destination(&config).await.unwrap().peer_addr().unwrap(),
                target_peer
            );
            assert_eq!(config.destination().name(), "127.0.0.3");
        });
    }

    #[test]
    fn tcp_connect_attempt_timeout_connects_to_a_listening_address() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind a loopback listener");
            let address = listener.local_addr().expect("listener address").to_string();

            for timeout in [Some(Duration::from_secs(5)), None] {
                let stream = connect_tcp(&address, timeout).await.expect("connect to loopback");
                assert!(stream.nodelay().expect("read TCP_NODELAY"));
                let socket = socket2::SockRef::from(&stream);
                assert!(socket.keepalive().expect("read SO_KEEPALIVE"));
                #[cfg(target_os = "linux")]
                {
                    assert_eq!(socket.tcp_keepalive_time().unwrap(), Duration::from_secs(30));
                    assert_eq!(socket.tcp_keepalive_interval().unwrap(), Duration::from_secs(10));
                    assert_eq!(socket.tcp_keepalive_retries().unwrap(), 3);
                    assert_eq!(socket.tcp_user_timeout().unwrap(), Some(Duration::from_secs(60)));
                    assert_eq!(socket.tcp_notsent_lowat().unwrap(), 32 * 1024);
                }
            }

            drop(listener);
            assert!(connect_tcp(&address, Some(Duration::from_secs(5))).await.is_err());
        });
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn disabled_rdpdr_does_not_build_a_backend() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = crate::config::RdpdrConfig {
            enabled: false,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        assert!(
            build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
                .expect("disabled RDPDR should not fail")
                .is_none()
        );
        assert_eq!(factory.builds.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn empty_rdpdr_product_omits_the_channel() {
        let factory = CountingRdpdrFactory::new(Vec::new());
        // Default RdpdrConfig enables smartcard when the feature is on; disable it so
        // this case still covers an empty drive product with no smartcard device.
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        assert!(
            build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
                .expect("empty RDPDR product should not fail")
                .is_none()
        );
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    }

    // oracle: MS-RDPEFS 3.1.3 requires an initial Device List Announce even
    // when a printer or drive must wait until the User Logged On PDU.
    #[cfg(feature = "rdpdr")]
    fn assert_empty_initial_device_list(messages: &[SvcMessage]) {
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].encode_unframed_pdu().expect("initial device list"),
            [0x72, 0x44, 0x41, 0x44, 0, 0, 0, 0]
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn printer_only_rdpdr_product_attaches_the_channel() {
        let factory = CountingRdpdrFactory::new(Vec::new()).with_printer(
            RdpdrPrinter::new(42, "Office Printer".to_owned(), "Office Driver".to_owned()).with_network(false),
        );
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("printer-only RDPDR product should build")
            .expect("printer metadata keeps the RDPDR channel attached");
        let client_id = 0x1234_5678;
        rdpdr
            .process(
                &encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                    version_major: 1,
                    version_minor: VERSION_MINOR_12,
                    client_id,
                    kind: VersionAndIdPduKind::ServerAnnounceRequest,
                }))
                .expect("encode server announce"),
            )
            .expect("process server announce");
        rdpdr
            .process(
                &encode_vec(&RdpdrPdu::CoreCapability(CoreCapability {
                    capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_printer()],
                    kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
                }))
                .expect("encode server capability"),
            )
            .expect("process server capability");
        assert_empty_initial_device_list(
            &rdpdr
                .process(
                    &encode_vec(&RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                        version_major: 1,
                        version_minor: VERSION_MINOR_12,
                        client_id,
                        kind: VersionAndIdPduKind::ServerClientIdConfirm,
                    }))
                    .expect("encode client ID confirm"),
                )
                .expect("process client ID confirm"),
        );

        let announcements = rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");
        assert_eq!(announcements.len(), 1);
        let wire = announcements[0]
            .encode_unframed_pdu()
            .expect("encode printer announcement");
        assert_eq!(
            u32::from_le_bytes(wire[8..12].try_into().unwrap()),
            u32::from(DeviceType::Print)
        );
        assert_eq!(u32::from_le_bytes(wire[12..16].try_into().unwrap()), 42);
        assert_eq!(
            u32::from_le_bytes(wire[28..32].try_into().unwrap()),
            ironrdp_rdpdr::pdu::efs::RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER
        );
    }

    #[cfg(feature = "rdpdr")]
    fn announce_rdpdr_printers(rdpdr: &mut ironrdp_rdpdr::Rdpdr) -> Vec<u8> {
        let client_id = 0x1234_5678;
        for pdu in [
            RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: VERSION_MINOR_12,
                client_id,
                kind: VersionAndIdPduKind::ServerAnnounceRequest,
            }),
            RdpdrPdu::CoreCapability(CoreCapability {
                capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_printer()],
                kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
            }),
            RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
                version_major: 1,
                version_minor: VERSION_MINOR_12,
                client_id,
                kind: VersionAndIdPduKind::ServerClientIdConfirm,
            }),
        ] {
            rdpdr
                .process(&encode_vec(&pdu).expect("encode server PDU"))
                .expect("process server PDU");
        }
        let announcements = rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");
        assert_eq!(announcements.len(), 1);
        announcements[0]
            .encode_unframed_pdu()
            .expect("encode printer announcement")
    }

    /// Returns `(device ID, flags)` for each printer in a device-list announcement.
    #[cfg(feature = "rdpdr")]
    fn announced_printer_flags(wire: &[u8]) -> Vec<(u32, u32)> {
        let read_u32 = |offset: usize| u32::from_le_bytes(wire[offset..offset + 4].try_into().unwrap());
        let count = read_u32(4);
        let mut offset = 8;
        let mut printers = Vec::new();
        for _ in 0..count {
            let device_data_length = usize::try_from(read_u32(offset + 16)).unwrap();
            printers.push((read_u32(offset + 4), read_u32(offset + 20)));
            offset += 20 + device_data_length;
        }
        printers
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_announces_several_printers_with_a_single_default() {
        let factory = CountingRdpdrFactory::new(Vec::new())
            .with_printer(RdpdrPrinter::new(41, "First".to_owned(), "Driver".to_owned()).with_network(false))
            .with_printer(
                RdpdrPrinter::new(42, "Second".to_owned(), "Driver".to_owned())
                    .with_network(false)
                    .with_default(true),
            )
            .with_printer(
                RdpdrPrinter::new(43, "Third".to_owned(), "Driver".to_owned())
                    .with_network(false)
                    .with_default(true),
            );
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            ports: true,
            printers: true,
            drives: Default::default(),
        };

        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("printer product should build")
            .expect("printers keep the RDPDR channel attached");
        let wire = announce_rdpdr_printers(&mut rdpdr);

        assert_eq!(
            announced_printer_flags(&wire),
            vec![
                (41, 0),
                (42, ironrdp_rdpdr::pdu::efs::RDPDR_PRINTER_ANNOUNCE_FLAG_DEFAULTPRINTER),
                (43, 0),
            ]
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_does_not_promote_a_default_among_several_printers() {
        let factory = CountingRdpdrFactory::new(Vec::new())
            .with_printer(RdpdrPrinter::new(41, "First".to_owned(), "Driver".to_owned()).with_network(false))
            .with_printer(RdpdrPrinter::new(42, "Second".to_owned(), "Driver".to_owned()).with_network(false));
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            ports: true,
            printers: true,
            drives: Default::default(),
        };

        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("printer product should build")
            .expect("printers keep the RDPDR channel attached");

        assert_eq!(
            announced_printer_flags(&announce_rdpdr_printers(&mut rdpdr)),
            vec![(41, 0), (42, 0)]
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_config_without_printers_omits_printer_only_channel() {
        let factory = CountingRdpdrFactory::new(Vec::new()).with_printer(RdpdrPrinter::new(
            42,
            "Office Printer".to_owned(),
            "Office Driver".to_owned(),
        ));
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            ports: true,
            printers: false,
            drives: Default::default(),
        };

        assert!(
            build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
                .expect("printer-disabled RDPDR should not fail")
                .is_none()
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_rejects_duplicate_printer_and_drive_device_ids() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "drive".to_owned())]).with_printer(
            RdpdrPrinter::new(42, "Office Printer".to_owned(), "Office Driver".to_owned()),
        );
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        assert!(build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL).is_err());
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn hotplug_only_rdpdr_product_negotiates_drive_capability() {
        let factory = CountingRdpdrFactory::new(Vec::new()).with_drive_hotplug();
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("hotplug-only RDPDR product should not fail")
            .expect("hotplug-only product should build a channel");
        let server_capability = RdpdrPdu::CoreCapability(CoreCapability {
            capabilities: vec![CapabilityMessage::new_general(0), CapabilityMessage::new_drive()],
            kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
        });
        rdpdr
            .process(&encode_vec(&server_capability).expect("encode server capability"))
            .expect("process server capability");
        assert!(
            rdpdr
                .add_dynamic_drive(42, "E:".to_owned())
                .expect("hotplug capability was configured before negotiation")
                .is_empty()
        );
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "rdpdr")]
    const DRIVES_RESTRICTED: RdpdrDevicePolicy = RdpdrDevicePolicy {
        drives: false,
        printers: true,
        ports: true,
    };

    #[cfg(feature = "rdpdr")]
    #[test]
    fn port_products_are_gated_by_config_gateway_policy_and_device_ids() {
        let com3 = || RdpdrPort::new(7, RdpdrPortKind::Serial, "COM3".to_owned()).expect("valid port name");
        let config = |ports| crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports,
            printers: true,
        };

        let factory = CountingRdpdrFactory::new(Vec::new()).with_port(com3());
        assert!(
            build_rdpdr_channel(Some(&factory), &config(true), RdpdrDevicePolicy::ALLOW_ALL)
                .expect("port-only RDPDR should build")
                .is_some()
        );
        assert!(
            build_rdpdr_channel(Some(&factory), &config(false), RdpdrDevicePolicy::ALLOW_ALL)
                .expect("disabled ports should not fail")
                .is_none()
        );
        let ports_restricted = RdpdrDevicePolicy {
            drives: true,
            printers: true,
            ports: false,
        };
        assert!(
            build_rdpdr_channel(Some(&factory), &config(true), ports_restricted)
                .expect("port-restricted RDPDR should not fail")
                .is_none()
        );

        let colliding = CountingRdpdrFactory::new(vec![RdpdrDrive::new(7, "fixtures".to_owned())]).with_port(com3());
        assert!(build_rdpdr_channel(Some(&colliding), &config(true), RdpdrDevicePolicy::ALLOW_ALL).is_err());
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn printer_restricted_rdpdr_without_other_devices_omits_the_channel() {
        let factory = CountingRdpdrFactory::new(Vec::new()).with_printer(RdpdrPrinter::new(
            42,
            "Office Printer".to_owned(),
            "Office Driver".to_owned(),
        ));
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };
        let policy = RdpdrDevicePolicy {
            drives: true,
            printers: false,
            ports: true,
        };

        assert!(
            build_rdpdr_channel(Some(&factory), &config, policy)
                .expect("printer-restricted RDPDR should not fail")
                .is_none()
        );
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn drive_restricted_rdpdr_without_smartcard_omits_the_channel() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        assert!(
            build_rdpdr_channel(Some(&factory), &config, DRIVES_RESTRICTED)
                .expect("drive-restricted RDPDR should not fail")
                .is_none()
        );
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
    }

    #[cfg(all(feature = "rdpdr", feature = "smartcard"))]
    #[test]
    fn drive_restricted_rdpdr_preserves_smartcard_redirection() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = crate::config::RdpdrConfig {
            enabled: true,
            smartcard: true,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, DRIVES_RESTRICTED)
            .expect("drive-restricted RDPDR should not fail")
            .expect("smartcard-only product should build a channel");

        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);
        assert!(
            rdpdr
                .downcast_backend::<TestRdpdrBackend>()
                .expect("test backend should be retained")
                .instance
                >= 1
        );

        let client_id = 0x1234_5678;
        let server_announce = RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        });
        assert_eq!(
            rdpdr
                .process(&encode_vec(&server_announce).expect("encode server announce"))
                .expect("process server announce")
                .len(),
            2
        );

        let client_confirm = RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerClientIdConfirm,
        });
        let announcements = rdpdr
            .process(&encode_vec(&client_confirm).expect("encode client ID confirm"))
            .expect("process client ID confirm");
        assert_eq!(announcements.len(), 1);
        let wire = announcements[0]
            .encode_unframed_pdu()
            .expect("encode device announcement");
        assert_eq!(
            u16::from_le_bytes(wire[2..4].try_into().expect("device announcement packet ID")),
            u16::from(ironrdp_rdpdr::pdu::PacketId::CoreDevicelistAnnounce)
        );
        assert_eq!(u32::from_le_bytes(wire[4..8].try_into().expect("device count")), 1);
        assert_eq!(
            u32::from_le_bytes(wire[8..12].try_into().expect("device type")),
            u32::from(DeviceType::Smartcard)
        );
        assert_eq!(u32::from_le_bytes(wire[12..16].try_into().expect("device ID")), 0);

        let server_capability = RdpdrPdu::CoreCapability(CoreCapability {
            capabilities: vec![
                CapabilityMessage::new_general(0),
                CapabilityMessage::new_drive(),
                CapabilityMessage::new_smartcard(),
            ],
            kind: CoreCapabilityKind::ServerCoreCapabilityRequest,
        });
        let capability_response = rdpdr
            .process(&encode_vec(&server_capability).expect("encode server capability"))
            .expect("process server capability");
        assert_eq!(capability_response.len(), 1);
        assert_eq!(
            capability_response[0]
                .encode_unframed_pdu()
                .expect("encode client capability"),
            encode_vec(&RdpdrPdu::CoreCapability(CoreCapability::new_response(vec![
                CapabilityMessage::new_general(1),
                CapabilityMessage::new_smartcard(),
            ])))
            .expect("encode expected client capability")
        );

        assert!(
            rdpdr
                .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
                .expect("process user logged on")
                .is_empty()
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_factory_builds_a_fresh_backend_for_each_attempt() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };

        let first = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("first connection attempt should build")
            .expect("first product contains a filesystem device");
        let second = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("second connection attempt should build")
            .expect("second product contains a filesystem device");

        assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
        assert_eq!(
            first
                .downcast_backend::<TestRdpdrBackend>()
                .expect("first test backend should be retained")
                .instance,
            1
        );
        assert_eq!(
            second
                .downcast_backend::<TestRdpdrBackend>()
                .expect("second test backend should be retained")
                .instance,
            2
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_announces_the_factory_device_metadata() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = crate::config::RdpdrConfig {
            enabled: true,
            #[cfg(feature = "smartcard")]
            smartcard: false,
            drives: Default::default(),
            ports: true,
            printers: true,
        };
        let mut rdpdr = build_rdpdr_channel(Some(&factory), &config, RdpdrDevicePolicy::ALLOW_ALL)
            .expect("RDPDR channel should build")
            .expect("product contains a filesystem device");
        let client_id = 0x1234_5678;

        let server_announce = RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerAnnounceRequest,
        });
        assert_eq!(
            rdpdr
                .process(&encode_vec(&server_announce).expect("encode server announce"))
                .expect("process server announce")
                .len(),
            2
        );

        let client_confirm = RdpdrPdu::VersionAndIdPdu(VersionAndIdPdu {
            version_major: 1,
            version_minor: VERSION_MINOR_12,
            client_id,
            kind: VersionAndIdPduKind::ServerClientIdConfirm,
        });
        assert_empty_initial_device_list(
            &rdpdr
                .process(&encode_vec(&client_confirm).expect("encode client ID confirm"))
                .expect("process client ID confirm"),
        );
        let announcements = rdpdr
            .process(&encode_vec(&RdpdrPdu::UserLoggedon).expect("encode user logged on"))
            .expect("process user logged on");
        assert_eq!(announcements.len(), 1);

        let wire = announcements[0]
            .encode_unframed_pdu()
            .expect("encode device announcement");
        assert_eq!(
            u16::from_le_bytes(wire[2..4].try_into().expect("device announcement packet ID")),
            u16::from(ironrdp_rdpdr::pdu::PacketId::CoreDevicelistAnnounce)
        );
        assert_eq!(u32::from_le_bytes(wire[4..8].try_into().expect("device count")), 1);
        assert_eq!(u32::from_le_bytes(wire[12..16].try_into().expect("device ID")), 42);

        // The drive encoder follows Windows and FreeRDP's NUL-terminated
        // 8-bit device-data representation (see DeviceAnnounce::new_drive).
        let expected_name = b"fixtures\0";
        assert_eq!(
            usize::try_from(u32::from_le_bytes(wire[24..28].try_into().expect("device data length")))
                .expect("device data length fits usize"),
            expected_name.len()
        );
        assert_eq!(&wire[28..], expected_name);
    }

    #[cfg(all(windows, feature = "dvc-pipe-proxy"))]
    fn pipe_proxy_test_connector(
        channel_name: &str,
        pipe_name: &str,
        input: &RdpInputSender,
    ) -> (ironrdp_connector::ClientConnector, ironrdp_dvc::DrdynvcServer) {
        use ironrdp_dvc::{DrdynvcClient, DrdynvcServer};
        use ironrdp_svc::SvcProcessor as _;

        #[cfg(feature = "clipboard")]
        let cliprdr_factory: CliprdrFactoryRef<'static> = None;
        #[cfg(not(feature = "clipboard"))]
        let cliprdr_factory: CliprdrFactoryRef<'static> = core::marker::PhantomData;

        #[cfg(feature = "rdpdr")]
        let rdpdr_factory: RdpdrFactoryRef<'static> = None;
        #[cfg(not(feature = "rdpdr"))]
        let rdpdr_factory: RdpdrFactoryRef<'static> = core::marker::PhantomData;

        let mut config = crate::config::ConfigBuilder::new()
            .with_destination(crate::config::Destination::from_parts("127.0.0.1", 3389))
            .with_username("user")
            .with_password("password")
            .with_client_build(1)
            .with_client_dir(r"C:\")
            .with_platform(ironrdp_pdu::rdp::capability_sets::MajorPlatformType::WINDOWS)
            .with_client_name("client")
            .build()
            .expect("test configuration should build");
        config.dvc_pipe_proxies.push(crate::config::DvcProxyInfo {
            channel_name: channel_name.to_owned(),
            pipe_name: pipe_name.to_owned(),
        });
        let (output, _output_rx) = crate::output_channel::output_channel(4);
        let mut connector = build_connector(
            &config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            (input, &output),
            cliprdr_factory,
            rdpdr_factory,
            RdpdrDevicePolicy::ALLOW_ALL,
            false,
            false,
            None,
        )
        .unwrap();
        let client = connector.get_static_channel_processor_mut::<DrdynvcClient>().unwrap();
        let mut server = DrdynvcServer::new();
        for request in server.start().unwrap() {
            for response in client.process(&request.encode_unframed_pdu().unwrap()).unwrap() {
                server.process(&response.encode_unframed_pdu().unwrap()).unwrap();
            }
        }
        (connector, server)
    }

    // oracle: mutant consuming a pipe proxy listener on its first opening, rejecting every subsequent DVC.
    #[cfg(all(windows, feature = "dvc-pipe-proxy"))]
    #[test]
    fn configured_pipe_proxy_can_be_reopened_on_the_same_connection() {
        use ironrdp_core::impl_as_any;
        use ironrdp_dvc::pdu::{CreationStatus, DrdynvcClientPdu, DrdynvcServerPdu};
        use ironrdp_dvc::{DrdynvcClient, DvcMessage, DvcProcessor, DvcServerProcessor};
        use ironrdp_pdu::PduResult;
        use ironrdp_svc::SvcProcessor as _;

        let pipe_name = format!("ironrdp-proxy-reopen-{}", std::process::id());
        let (input, _input_rx) = RdpInputSender::channel(4);
        let (mut connector, mut server) = pipe_proxy_test_connector("factory-proxy", &pipe_name, &input);
        let client = connector.get_static_channel_processor_mut::<DrdynvcClient>().unwrap();
        for _ in 0..2 {
            let request = server.create_channel(Peer).unwrap();
            let wire = request.encode_unframed_pdu().unwrap();
            let DrdynvcServerPdu::Create(request) = ironrdp_core::decode(&wire).unwrap() else {
                panic!("expected create request");
            };
            let id = request.channel_id();
            let responses = client.process(&wire).unwrap();
            assert_eq!(responses.len(), 1);
            let response = responses[0].encode_unframed_pdu().unwrap();
            let DrdynvcClientPdu::Create(response_pdu) = ironrdp_core::decode(&response).unwrap() else {
                panic!("expected create response");
            };
            assert_eq!(response_pdu.creation_status(), CreationStatus::OK);
            server.process(&response).unwrap();
            assert!(server.is_channel_opened(id));

            let overlapping = server.create_channel(Peer).unwrap();
            let overlapping_wire = overlapping.encode_unframed_pdu().unwrap();
            let DrdynvcServerPdu::Create(overlapping_request) = ironrdp_core::decode(&overlapping_wire).unwrap() else {
                panic!("expected overlapping create request");
            };
            let overlapping_id = overlapping_request.channel_id();
            let overlapping_responses = client.process(&overlapping_wire).unwrap();
            assert_eq!(overlapping_responses.len(), 1);
            let overlapping_response = overlapping_responses[0].encode_unframed_pdu().unwrap();
            let DrdynvcClientPdu::Create(overlapping_response_pdu) =
                ironrdp_core::decode(&overlapping_response).unwrap()
            else {
                panic!("expected overlapping create response");
            };
            assert_eq!(overlapping_response_pdu.creation_status(), CreationStatus::NO_LISTENER);
            server.process(&overlapping_response).unwrap();
            assert!(!server.is_channel_opened(overlapping_id));
            assert!(server.is_channel_opened(id));

            let close = server.close_channel(id).unwrap();
            client.process(&close.encode_unframed_pdu().unwrap()).unwrap();
        }
        return;

        struct Peer;
        impl_as_any!(Peer);
        impl DvcProcessor for Peer {
            fn channel_name(&self) -> &str {
                "factory-proxy"
            }
            fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
                Ok(Vec::new())
            }
            fn process(&mut self, _channel_id: u32, _payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
                Ok(Vec::new())
            }
        }
        impl DvcServerProcessor for Peer {}
    }

    // oracle: mutant dropping stream bytes when the bounded RDP input queue is full.
    #[cfg(all(windows, feature = "dvc-pipe-proxy"))]
    #[tokio::test]
    async fn configured_pipe_proxy_waits_for_input_capacity_without_losing_bytes() {
        use ironrdp_core::encode_vec;
        use ironrdp_dvc::DrdynvcClient;
        use ironrdp_dvc::pdu::{CreateRequestPdu, DrdynvcClientPdu, DrdynvcDataPdu, DrdynvcServerPdu};
        use ironrdp_svc::SvcProcessor as _;
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::windows::named_pipe::ClientOptions;

        let name = format!("ironrdp-proxy-backpressure-{}", std::process::id());
        let (input, mut input_rx) = RdpInputSender::channel(1);
        input
            .try_send(RdpInputEvent::SendDvcMessages {
                channel_id: 99,
                messages: Vec::new(),
            })
            .unwrap();
        let (mut connector, _server) = pipe_proxy_test_connector("backpressure-proxy", &name, &input);
        let client = connector.get_static_channel_processor_mut::<DrdynvcClient>().unwrap();
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(7, "backpressure-proxy".to_owned()));
        client.process(&encode_vec(&create).unwrap()).unwrap();
        let mut pipe = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ClientOptions::new().open(format!(r"\\.\pipe\{name}")) {
                    Ok(pipe) => break pipe,
                    Err(error) if error.raw_os_error() == Some(2) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("open local proxy pipe: {error}"),
                }
            }
        })
        .await
        .unwrap();
        let expected: Vec<u8> = (0..=250).cycle().take(1024 * 1024).collect();
        let payload = expected.clone();
        let write = tokio::spawn(async move {
            pipe.write_all(&payload).await.unwrap();
            pipe.flush().await.unwrap();
            pipe
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        input_rx.recv().await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            while received.len() < expected.len() {
                let RdpInputEvent::SendDvcMessages { channel_id, messages } = input_rx.recv().await.unwrap() else {
                    panic!("expected forwarded pipe bytes");
                };
                assert_eq!(channel_id, 7);
                for message in messages {
                    let pdu = ironrdp_core::decode(&message.encode_unframed_pdu().unwrap()).unwrap();
                    match pdu {
                        DrdynvcClientPdu::Data(DrdynvcDataPdu::DataFirst(data)) => {
                            received.extend_from_slice(data.data())
                        }
                        DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(data)) => received.extend_from_slice(data.data()),
                        _ => panic!("expected uncompressed DVC data"),
                    }
                }
            }
            received
        })
        .await
        .unwrap();
        assert_eq!(received, expected);
        let _pipe = write.await.unwrap();
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn rdpdr_static_channel_is_attached_with_rdpsnd() {
        let factory = CountingRdpdrFactory::new(vec![RdpdrDrive::new(42, "fixtures".to_owned())]);
        let config = test_config();
        let (input_sender, _) = RdpInputSender::channel(1);
        let (output_event_sender, _) = crate::output_channel::output_channel(1);
        let mut connector = build_connector(
            &config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            (&input_sender, &output_event_sender),
            no_cliprdr_factory(),
            Some(&crate::svc_transport::SharedRdpdrFactory::new(Box::new(factory))),
            RdpdrDevicePolicy::ALLOW_ALL,
            true,
            false,
            None,
        )
        .expect("RDPDR connector should build");

        assert!(input_sender.rdpdr_drive_hotplug_available());
        assert!(
            connector
                .get_static_channel_processor::<ironrdp_rdpdr::Rdpdr>()
                .is_some()
        );
        assert!(
            connector
                .get_static_channel_processor::<ironrdp_rdpsnd::client::Rdpsnd>()
                .is_some()
        );
    }

    #[cfg(feature = "rdpdr")]
    #[test]
    fn noop_rdpdr_fallback_does_not_report_drive_hotplug() {
        let config = test_config();
        let (input_sender, _) = RdpInputSender::channel(1);
        let (output_event_sender, _) = crate::output_channel::output_channel(1);
        let mut connector = build_connector(
            &config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            (&input_sender, &output_event_sender),
            no_cliprdr_factory(),
            None,
            RdpdrDevicePolicy::ALLOW_ALL,
            true,
            false,
            None,
        )
        .expect("Noop RDPDR connector should build");

        assert!(!input_sender.rdpdr_drive_hotplug_available());
        assert!(
            connector
                .get_static_channel_processor::<ironrdp_rdpdr::Rdpdr>()
                .is_some()
        );
    }

    // oracle: mutant deferred RDPDR messages routed off the static channel the processor lives on, or dropped
    #[cfg(feature = "rdpdr")]
    #[test]
    fn deferred_rdpdr_messages_use_the_static_channel() {
        let mut static_channels = StaticChannelSet::new();
        assert!(
            static_channels
                .insert(ironrdp_rdpdr::Rdpdr::new(
                    Box::new(TestRdpdrBackend::with_deferred_message()),
                    "test".to_owned(),
                ))
                .is_none()
        );
        assert!(
            static_channels
                .attach_channel_id(TypeId::of::<ironrdp_rdpdr::Rdpdr>(), 1005)
                .is_none()
        );
        let mut active_stage = ActiveStageBuilder {
            static_channels,
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();

        let output = poll_deferred_rdpdr_output(&mut active_stage)
            .expect("deferred RDPDR messages should encode")
            .expect("deferred RDPDR message should produce a static-channel frame");
        let crate::svc_transport::Outgoing::Frame(frame) = output else {
            panic!("expected a static-channel response frame");
        };
        assert!(!frame.is_empty());
        assert!(
            poll_deferred_rdpdr_output(&mut active_stage)
                .expect("polling an empty backend should succeed")
                .is_none()
        );
    }

    // oracle: mutant a dynamic drive turning on drive capability for a channel built without it
    #[cfg(feature = "rdpdr")]
    #[test]
    fn dynamic_drives_do_not_enable_drive_capability() {
        let backend = TestRdpdrBackend::new(0);
        let dynamic_drive_count = Arc::clone(&backend.dynamic_drive_count);
        let mut static_channels = StaticChannelSet::new();
        assert!(
            static_channels
                .insert(ironrdp_rdpdr::Rdpdr::new(Box::new(backend), "test".to_owned()))
                .is_none()
        );
        let mut active_stage = ActiveStageBuilder {
            static_channels,
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();

        assert!(
            process_rdpdr_drive_change(&mut active_stage, &mut BTreeMap::new(), 7, Some("E:".to_owned()))
                .expect("a rejected dynamic drive is not an error")
                .is_none()
        );
        assert_eq!(dynamic_drive_count.load(Ordering::SeqCst), 0);
        assert!(
            !active_stage
                .get_svc_processor::<ironrdp_rdpdr::Rdpdr>()
                .expect("RDPDR channel")
                .drive_hotplug_available()
        );
    }

    // oracle: mutant drive changes made before the RDPDR dynamic channel opens dropped, or kept other than the last per device
    #[cfg(feature = "rdpdr")]
    #[test]
    fn drive_changes_without_an_rdpdr_channel_are_kept_last_per_device() {
        let mut active_stage = ActiveStageBuilder {
            static_channels: StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let mut pending = BTreeMap::new();

        for (device_id, name) in [(7, Some("E:")), (8, Some("F:")), (7, None)] {
            let outgoing =
                process_rdpdr_drive_change(&mut active_stage, &mut pending, device_id, name.map(str::to_owned))
                    .expect("a kept drive change is not an error");
            assert!(outgoing.is_none());
        }

        assert_eq!(pending, BTreeMap::from([(7, None), (8, Some("F:".to_owned()))]));
    }

    // oracle: mutant a dynamic drive addition or removal not reaching the RDPDR processor
    #[cfg(feature = "rdpdr")]
    #[test]
    fn dynamic_drive_changes_reach_the_rdpdr_processor() {
        let backend = TestRdpdrBackend::new(0);
        let dynamic_drive_count = Arc::clone(&backend.dynamic_drive_count);
        let mut static_channels = StaticChannelSet::new();
        assert!(
            static_channels
                .insert(ironrdp_rdpdr::Rdpdr::new(Box::new(backend), "test".to_owned()).with_drives(None))
                .is_none()
        );
        let mut active_stage = ActiveStageBuilder {
            static_channels,
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();

        assert!(
            process_rdpdr_drive_change(&mut active_stage, &mut BTreeMap::new(), 7, Some("E:".to_owned()))
                .expect("dynamic add is accepted before post-logon announcement")
                .is_none()
        );
        assert_eq!(dynamic_drive_count.load(Ordering::SeqCst), 1);

        assert!(
            process_rdpdr_drive_change(&mut active_stage, &mut BTreeMap::new(), 7, None)
                .expect("dynamic removal is accepted")
                .is_none()
        );
        assert_eq!(dynamic_drive_count.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "clipboard")]
    #[test]
    fn clipboard_messages_bypass_the_bounded_input_queue() {
        let (sender, _input_receiver, mut clipboard_receiver, _, _) = RdpInputSender::channel_with_close_signal(1);
        sender
            .try_send(RdpInputEvent::Resize {
                width: 1024,
                height: 768,
                scale_factor: 100,
                physical_size: None,
            })
            .expect("the first event fits");

        sender
            .send_clipboard(ClipboardMessage::Error(Box::new(io::Error::other(
                "test clipboard message",
            ))))
            .expect("clipboard messages use a dedicated queue");

        assert!(matches!(
            clipboard_receiver.try_recv(),
            Ok(RdpInputEvent::Clipboard(ClipboardMessage::Error(_)))
        ));
    }

    // oracle: mutant (orders dropped or altered between the session loop and the output consumer)
    #[tokio::test]
    async fn windowing_orders_are_delivered_to_the_output_consumer() {
        let deleted_window = ironrdp_pdu::window::WindowingOrder::Window(ironrdp_pdu::window::WindowOrder {
            window_id: 7,
            is_new: false,
            body: ironrdp_pdu::window::WindowOrderBody::Deleted,
        });
        let (output_sender, mut output_receiver) = crate::output_channel::output_channel(1);
        let (_close_sender, mut close_receiver) = watch::channel(false);

        assert!(
            send_active_output_event(
                &output_sender,
                RdpOutputEvent::WindowingOrders(vec![deleted_window.clone()]),
                &mut close_receiver,
            )
            .await
            .expect("deliver windowing orders")
        );
        assert!(matches!(
            output_receiver.recv().await,
            Some(RdpOutputEvent::WindowingOrders(orders)) if orders == [deleted_window]
        ));
    }

    #[tokio::test]
    async fn local_rail_execute_failure_is_delivered_without_terminating_the_session() {
        let (output_sender, mut output_receiver) = crate::output_channel::output_channel(1);
        let (_close_sender, mut close_receiver) = watch::channel(false);

        assert!(
            send_active_output_event(
                &output_sender,
                RdpOutputEvent::RailExecuteFailed {
                    executable: "notepad.exe".to_owned(),
                    flags: 0,
                    reason: RailExecuteFailureReason::QueueRejected,
                },
                &mut close_receiver,
            )
            .await
            .expect("deliver local RAIL Execute failure")
        );
        assert!(matches!(
            output_receiver.recv().await,
            Some(RdpOutputEvent::RailExecuteFailed {
                executable,
                flags: 0,
                reason: RailExecuteFailureReason::QueueRejected,
            }) if executable == "notepad.exe"
        ));
    }

    #[tokio::test]
    async fn output_send_is_cancelled_when_the_consumer_is_backpressured() {
        let (output_sender, _output_receiver) = crate::output_channel::output_channel(1);
        output_sender
            .try_send(RdpOutputEvent::Connected)
            .expect("the first output event fills the queue");
        let (close_sender, mut close_receiver) = watch::channel(false);

        let send = send_cancellable_output_event(&output_sender, RdpOutputEvent::LoginComplete, &mut close_receiver);
        let close = async {
            tokio::task::yield_now().await;
            close_sender.send_replace(true);
        };
        let (delivered, ()) = tokio::join!(send, close);

        assert!(!delivered.expect("cancellation is not an output error"));
    }

    // oracle: mutant channel handler events dropped or reordered when the output queue is full (this client's choice)
    #[cfg(feature = "w365")]
    #[tokio::test]
    async fn deferred_events_wait_out_a_full_queue_in_order() {
        let (output_sender, mut output_receiver) = crate::output_channel::output_channel(1);
        output_sender
            .try_send(RdpOutputEvent::Connected)
            .expect("the first output event fills the queue");
        let (_close_sender, mut close_receiver) = watch::channel(false);
        let mut handler = ChannelEvents {
            output_event_sender: output_sender.clone(),
        };
        handler.power_requests_changed(true);
        handler.power_requests_changed(false);

        let send = output_sender.send_deferred(&mut close_receiver);
        let receive = async {
            let mut received = Vec::new();
            for _ in 0..3 {
                let event = tokio::time::timeout(Duration::from_secs(5), output_receiver.recv())
                    .await
                    .expect("a dropped event never arrives");
                received.push(event.expect("output channel is open"));
            }
            received
        };
        let (delivered, received) = tokio::join!(send, receive);

        assert!(delivered.expect("output channel is open"));
        assert!(matches!(
            received.as_slice(),
            [
                RdpOutputEvent::Connected,
                RdpOutputEvent::PowerRequestsChanged { active: true },
                RdpOutputEvent::PowerRequestsChanged { active: false },
            ]
        ));
    }

    // oracle: mutant a cancelled flush dropping the event it was waiting to send (this client's choice)
    #[cfg(feature = "w365")]
    #[tokio::test]
    async fn cancelled_deferred_flush_keeps_the_waiting_event() {
        let (output_sender, mut output_receiver) = crate::output_channel::output_channel(1);
        output_sender
            .try_send(RdpOutputEvent::Connected)
            .expect("the first output event fills the queue");
        let (close_sender, mut close_receiver) = watch::channel(false);
        let mut handler = ChannelEvents {
            output_event_sender: output_sender.clone(),
        };
        handler.power_requests_changed(true);

        let send = output_sender.send_deferred(&mut close_receiver);
        let close = async {
            tokio::task::yield_now().await;
            close_sender.send_replace(true);
        };
        let (delivered, ()) = tokio::join!(send, close);
        assert!(!delivered.expect("cancellation is not an output error"));

        let (_close_sender, mut close_receiver) = watch::channel(false);
        assert!(matches!(output_receiver.recv().await, Some(RdpOutputEvent::Connected)));
        assert!(
            output_sender
                .send_deferred(&mut close_receiver)
                .await
                .expect("output channel is open")
        );
        assert!(matches!(
            output_receiver.recv().await,
            Some(RdpOutputEvent::PowerRequestsChanged { active: true })
        ));
    }

    #[cfg(all(feature = "sound", feature = "rdpdr"))]
    #[test]
    fn rdpsnd_backend_kind_prefers_playback_over_noop() {
        assert_eq!(rdpsnd_backend_kind(true, true), Some(RdpsndBackendKind::Playback));
        assert_eq!(rdpsnd_backend_kind(true, false), Some(RdpsndBackendKind::Playback));
        assert_eq!(rdpsnd_backend_kind(false, true), Some(RdpsndBackendKind::Noop));
        assert_eq!(rdpsnd_backend_kind(false, false), None);
    }

    #[cfg(all(feature = "sound", not(feature = "rdpdr")))]
    #[test]
    fn rdpsnd_backend_kind_playback_only_without_rdpdr() {
        assert_eq!(rdpsnd_backend_kind(true, false), Some(RdpsndBackendKind::Playback));
        assert_eq!(rdpsnd_backend_kind(false, false), None);
    }

    /// Builds a connector with sound turned off at runtime and the given `.rdp` audio playback mode.
    #[cfg(feature = "rdpdr")]
    fn build_rdpsnd_test_connector(
        builder: crate::config::ConfigBuilder,
        audio_playback_mode: AudioPlaybackMode,
    ) -> (ironrdp_connector::ClientConnector, bool) {
        let mut config = builder.build().expect("test configuration should build");
        #[cfg(feature = "sound")]
        {
            config.channels.sound = false;
        }
        config.connector.audio_playback_mode = Some(audio_playback_mode);

        #[cfg(feature = "clipboard")]
        let cliprdr_factory: CliprdrFactoryRef<'static> = None;
        #[cfg(not(feature = "clipboard"))]
        let cliprdr_factory: CliprdrFactoryRef<'static> = core::marker::PhantomData;

        #[cfg(feature = "rdpdr")]
        let rdpdr_factory: RdpdrFactoryRef<'static> = None;
        #[cfg(not(feature = "rdpdr"))]
        let rdpdr_factory: RdpdrFactoryRef<'static> = core::marker::PhantomData;

        let (input_sender, _input_receiver) = RdpInputSender::channel(1);
        let (output_sender, _output_receiver) = crate::output_channel::output_channel(1);
        let connector = build_connector(
            &config,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            (&input_sender, &output_sender),
            cliprdr_factory,
            rdpdr_factory,
            RdpdrDevicePolicy::ALLOW_ALL,
            false,
            false,
            None,
        )
        .expect("test connector should build");
        let has_rdpsnd = connector
            .static_channels
            .get_by_channel_name_key(&ChannelName::from_static(b"rdpsnd\0\0"))
            .is_some();

        (connector, has_rdpsnd)
    }

    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1 (INFO_NOAUDIOPLAYBACK disables audio redirection when only the no-op RDPDR companion channel is registered)
    #[cfg(feature = "rdpdr")]
    #[test]
    fn noop_rdpsnd_companion_keeps_audio_playback_disabled() {
        let (connector, has_rdpsnd) =
            build_rdpsnd_test_connector(test_config_builder().with_rdpdr(true), AudioPlaybackMode::Client);

        assert_eq!(connector.config.audio_playback_mode(), AudioPlaybackMode::Disabled);
        assert!(has_rdpsnd);
    }

    // oracle: spec MS-RDPBCGR §2.2.1.11.1.1 (INFO_NOAUDIOPLAYBACK is omitted when audio playback is redirected to the client over RDPSND, even when RDPDR is enabled)
    #[cfg(feature = "rdpdr")]
    #[test]
    fn custom_rdpsnd_with_rdpdr_keeps_audio_playback_enabled() {
        let (connector, has_rdpsnd) = build_rdpsnd_test_connector(
            test_config_builder().with_rdpdr(true).with_static_channel(|_| {
                Some(ironrdp_rdpsnd::client::Rdpsnd::new(Box::new(
                    ironrdp_rdpsnd::client::NoopRdpsndBackend,
                )))
            }),
            AudioPlaybackMode::Client,
        );

        assert_eq!(connector.config.audio_playback_mode(), AudioPlaybackMode::Client);
        assert!(has_rdpsnd);
    }
}
