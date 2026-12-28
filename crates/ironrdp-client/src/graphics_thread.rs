//! Decodes the graphics pipeline and paints the host's framebuffer on a thread of its own.
//!
//! Decoding a large picture takes several milliseconds, during which the session loop could not send input.
//! The loop only reassembles the channel's messages and queues them here.
//! It takes back what they led to with [`GraphicsThread::take_updates`]: replies to send, a new desktop size, and that the
//! framebuffer changed.
//!
//! The thread paints straight on the framebuffer, so nothing else may draw on the session's image meanwhile.
//! When something does, [`GraphicsFrame::read`] waits until the thread has nothing left to do, and hands the image the
//! pixels.
//! From then on the pipeline runs on the session loop and paints on the image like every other update, in the order they
//! arrive, until the next graphics output reset.

use core::time::Duration;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor, encode_dvc_messages};
use ironrdp_egfx::CHANNEL_NAME;
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::compositor::{OutputView, WindowUpdate};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::{PduResult, pdu_other_err};
use ironrdp_session::image::{DecodedImage, DirectFrame};
use ironrdp_session::{CompositedGraphics, SessionError, SessionErrorExt as _, SessionResult};
use ironrdp_svc::ChannelFlags;
use tokio::sync::Notify;
use tracing::{debug, error, warn};

use crate::framebuffer::SharedFramebuffer;

/// Bytes waiting to be decoded at which the session loop stops reading, so that the server slows down.
///
/// A single message can go over it.
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;

enum Work {
    Start { channel_id: u32, opening: u32 },
    Data { channel_id: u32, payload: Vec<u8> },
    Close { channel_id: u32 },
}

/// What the graphics thread did since the last [`GraphicsThread::take_updates`].
#[derive(Default)]
pub(crate) struct GraphicsUpdates {
    /// Replies for the channel, such as frame acknowledgements, in order.
    pub(crate) replies: Vec<DvcMessageBatch>,
    /// The size the server last reset the graphics output to.
    pub(crate) reset: Option<(u16, u16)>,
    /// Whether something was painted on the framebuffer.
    pub(crate) painted: bool,
    /// Whether the host needs a notification of what was painted.
    pub(crate) notify: bool,
    /// RemoteApp windows, which are not part of the framebuffer.
    pub(crate) window_updates: Vec<WindowUpdate>,
}

impl GraphicsUpdates {
    fn is_empty(&self) -> bool {
        self.replies.is_empty() && self.reset.is_none() && !self.painted && self.window_updates.is_empty()
    }

    fn append(&mut self, mut later: Self) {
        self.replies.append(&mut later.replies);
        self.reset = later.reset.or(self.reset);
        self.painted |= later.painted;
        self.notify |= later.notify;
        self.window_updates.append(&mut later.window_updates);
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Work>,
    /// Payload bytes in `queue` and in the message the thread is working on.
    queued_bytes: usize,
    /// The thread is working on a message it took from `queue`.
    busy: bool,
    /// The channel is going away: only what is left to save matters.
    stopping: bool,
    /// The thread returned or panicked.
    ended: bool,
    /// The pipeline runs on the session loop, because the image is in use.
    ///
    /// INVARIANT: `queue` is empty and `busy` is false while this is set.
    inline: bool,
    /// The pipeline ran on the session loop, which has yet to composite what it decoded.
    composite: bool,
    /// Counts the times the channel was opened, to tell replies meant for an earlier one.
    opening: u32,
    open: bool,
    updates: GraphicsUpdates,
    error: Option<SessionError>,
    /// Whether the pipeline confirmed its capabilities.
    #[cfg(feature = "telemetry")]
    active: bool,
    frames_decoded: u32,
    busy_time: Duration,
}

impl State {
    fn idle(&self) -> bool {
        self.ended || (self.queue.is_empty() && !self.busy)
    }

    /// Notes how far `pipeline` is, for reports made while the thread uses it.
    fn record_progress(&mut self, pipeline: &GraphicsPipelineClient) {
        self.frames_decoded = pipeline.total_frames_decoded();
        #[cfg(feature = "telemetry")]
        {
            self.active = pipeline.is_active();
        }
    }
}

struct Shared {
    framebuffer: SharedFramebuffer,
    /// `None` until the server opens the channel, and again after the connection.
    /// The thread holds it while it works on a message, and the session loop only while the thread is idle.
    pipeline: Mutex<Option<GraphicsPipelineClient>>,
    state: Mutex<State>,
    /// Signals the thread that there is work, or that it has to stop.
    work: Condvar,
    /// Signals the session loop that the thread became idle.
    idle: Condvar,
    /// Wakes the session loop for updates, and for room in the queue.
    changed: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pipeline(&self) -> MutexGuard<'_, Option<GraphicsPipelineClient>> {
        self.pipeline.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_until_idle(&self) -> MutexGuard<'_, State> {
        self.idle
            .wait_while(self.state(), |state| !state.idle())
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, work: Work) {
        let mut state = self.state();
        if let Work::Data { payload, .. } = &work {
            state.queued_bytes += payload.len();
        }
        state.queue.push_back(work);
        self.work.notify_one();
    }

    /// Runs `work` on the session loop if that is where the pipeline is.
    fn run_inline<R>(&self, work: impl FnOnce(&mut GraphicsPipelineClient) -> R) -> Option<R> {
        if !self.state().inline {
            return None;
        }
        let mut pipeline = self.pipeline();
        let pipeline = pipeline.as_mut()?;
        let result = work(pipeline);
        let mut state = self.state();
        state.composite = true;
        state.record_progress(pipeline);
        Some(result)
    }

    /// Works through the queue until the channel goes away or the server breaks the protocol.
    fn run(&self) {
        /// Wakes whoever waits for the thread, also when it panics.
        struct Ended<'a>(&'a Shared);

        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                self.0.state().ended = true;
                self.0.idle.notify_all();
                self.0.changed.notify_one();
            }
        }

        let _ended = Ended(self);
        let mut opening = 0;
        loop {
            let work = {
                let mut state = self
                    .work
                    .wait_while(self.state(), |state| state.queue.is_empty() && !state.stopping)
                    .unwrap_or_else(PoisonError::into_inner);
                let Some(work) = state.queue.pop_front() else {
                    return;
                };
                if state.stopping && matches!(work, Work::Data { .. }) {
                    continue;
                }
                state.busy = true;
                work
            };
            let len = match &work {
                Work::Data { payload, .. } => payload.len(),
                Work::Start { opening: started, .. } => {
                    opening = *started;
                    0
                }
                Work::Close { .. } => 0,
            };

            let started = Instant::now();
            let mut pipeline = self.pipeline();
            let Some(pipeline) = pipeline.as_mut() else {
                return;
            };
            let result = self.perform(pipeline, work);

            let mut state = self.state();
            state.busy_time += started.elapsed();
            state.record_progress(pipeline);
            state.queued_bytes -= len;
            state.busy = false;
            match result {
                Ok(mut updates) => {
                    if !(state.open && state.opening == opening) {
                        updates.replies.clear();
                    }
                    state.updates.append(updates);
                }
                Err(error) => {
                    state.error = Some(error);
                    return;
                }
            }
            if state.idle() {
                self.idle.notify_all();
            }
            drop(state);
            self.changed.notify_one();
        }
    }

    fn perform(&self, pipeline: &mut GraphicsPipelineClient, work: Work) -> SessionResult<GraphicsUpdates> {
        let (channel_id, messages) = match work {
            Work::Start { channel_id, .. } => (channel_id, pipeline.start(channel_id)),
            Work::Data { channel_id, payload } => (channel_id, pipeline.process(channel_id, &payload)),
            Work::Close { channel_id } => {
                pipeline.close(channel_id);
                (channel_id, Ok(Vec::new()))
            }
        };
        let messages = messages.map_err(SessionError::pdu)?;
        let mut updates = GraphicsUpdates {
            reset: pipeline.take_output_reset(),
            ..GraphicsUpdates::default()
        };
        if !messages.is_empty() {
            let messages =
                encode_dvc_messages(channel_id, messages, ChannelFlags::empty()).map_err(SessionError::encode)?;
            updates
                .replies
                .push(DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu)?);
        }

        if updates.reset.is_some() {
            self.framebuffer.lock().invalidate();
        }
        let size = pipeline.output_size();
        let mut views: Vec<_> = pipeline.drain_output_views().collect();
        views.retain(|view| {
            let within = view.region.right <= size.0 && view.region.bottom <= size.1;
            if !within {
                warn!(region = ?view.region, ?size, "Dropping a graphics update outside the output");
            }
            within
        });
        if !views.is_empty() {
            let mut framebuffer = self.framebuffer.lock();
            framebuffer.paint(size, &views);
            updates.painted = true;
            updates.notify = framebuffer.take_unannounced();
        }
        drop(views);
        updates.window_updates = pipeline.drain_window_updates();
        Ok(updates)
    }
}

/// The session loop's side of one connection's graphics thread.
#[derive(Clone)]
pub(crate) struct GraphicsThread(Arc<Shared>);

impl GraphicsThread {
    pub(crate) fn new(framebuffer: SharedFramebuffer) -> Self {
        Self(Arc::new(Shared {
            framebuffer,
            pipeline: Mutex::new(None),
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            idle: Condvar::new(),
            changed: Notify::new(),
        }))
    }

    /// The channel to register instead of `pipeline`. The thread starts when the server opens it.
    pub(crate) fn channel(&self, pipeline: GraphicsPipelineClient) -> GraphicsChannel {
        GraphicsChannel {
            shared: Arc::clone(&self.0),
            pipeline: Some(pipeline),
            thread: None,
        }
    }

    /// An image for the thread to paint for. The framebuffer keeps what it shows.
    pub(crate) fn new_image(&self, width: u16, height: u16) -> DecodedImage {
        self.0.state().inline = false;
        DecodedImage::new(PixelFormat::RgbA32, width, height)
            .with_direct_frame(Box::new(GraphicsFrame(Arc::clone(&self.0))))
    }

    /// Whether the queue can take more, so the session loop may read from the server.
    pub(crate) fn has_room(&self) -> bool {
        self.0.state().queued_bytes < MAX_QUEUED_BYTES
    }

    /// Waits for something to take with [`Self::take_updates`], or for room in the queue when there was none.
    ///
    /// Dropping the future loses nothing.
    pub(crate) async fn changed(&self, had_room: bool) {
        loop {
            {
                let state = self.0.state();
                if !state.updates.is_empty()
                    || state.error.is_some()
                    || state.ended
                    || (!had_room && state.queued_bytes < MAX_QUEUED_BYTES)
                {
                    return;
                }
            }
            self.0.changed.notified().await;
        }
    }

    /// Takes what the thread did since the last call, or the error it ended with.
    pub(crate) fn take_updates(&self) -> SessionResult<GraphicsUpdates> {
        let mut state = self.0.state();
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        if state.ended && !state.stopping {
            return Err(ironrdp_session::general_err!("graphics thread stopped unexpectedly"));
        }
        Ok(core::mem::take(&mut state.updates))
    }

    /// Waits until everything queued was decoded and painted.
    pub(crate) fn settle(&self) {
        drop(self.0.wait_until_idle());
    }

    /// Whether the session's image is in use while the thread left updates that have to come before any others.
    pub(crate) fn overdue(&self) -> bool {
        let state = self.0.state();
        state.inline && !state.updates.is_empty()
    }

    /// Composites into `image` what the pipeline decoded on the session loop since the last call.
    pub(crate) fn composite_inline(&self, image: &mut DecodedImage) -> SessionResult<Option<CompositedGraphics>> {
        if !core::mem::take(&mut self.0.state().composite) {
            return Ok(None);
        }
        let mut pipeline = self.0.pipeline();
        pipeline
            .as_mut()
            .map(|pipeline| ironrdp_session::composite_graphics_pipeline(pipeline, image))
            .transpose()
    }

    pub(crate) fn frames_decoded(&self) -> u32 {
        self.0.state().frames_decoded
    }

    /// Takes the time the thread spent working since the last call.
    pub(crate) fn take_busy_time(&self) -> Duration {
        core::mem::take(&mut self.0.state().busy_time)
    }
}

/// The host's framebuffer, as an image shared with the graphics thread sees it.
struct GraphicsFrame(Arc<Shared>);

impl DirectFrame for GraphicsFrame {
    /// Called for a reset the pipeline processed on the session loop, after which the thread can take over again.
    fn invalidate(&mut self) {
        self.0.state().inline = false;
        self.0.framebuffer.lock().invalidate();
    }

    fn paint(&mut self, size: (u16, u16), views: &[OutputView<'_>]) {
        self.0.framebuffer.lock().paint(size, views);
    }

    /// Blocks the session loop until the thread is done, as decoding there would have.
    fn read(&mut self, size: (u16, u16), write: &mut dyn FnMut(&ExclusiveRectangle, &[u8])) {
        self.0.wait_until_idle().inline = true;
        debug!("Decoding graphics on the session loop: the image is drawn on by other updates");
        self.0.framebuffer.lock().read(size, write);
    }
}

/// Forwards the graphics pipeline's messages to its thread.
pub(crate) struct GraphicsChannel {
    shared: Arc<Shared>,
    /// Until the channel first opens.
    pipeline: Option<GraphicsPipelineClient>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "telemetry")]
impl GraphicsChannel {
    pub(crate) fn is_active(&self) -> bool {
        self.shared.state().active
    }
}

impl_as_any!(GraphicsChannel);

impl DvcProcessor for GraphicsChannel {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let opening = {
            let mut state = self.shared.state();
            state.opening = state.opening.wrapping_add(1);
            state.open = true;
            state.opening
        };
        if let Some(pipeline) = self.pipeline.take() {
            *self.shared.pipeline() = Some(pipeline);
            let shared = Arc::clone(&self.shared);
            let thread = std::thread::Builder::new()
                .name("rdp-graphics".to_owned())
                .spawn(move || shared.run())
                .map_err(|error| pdu_other_err!("start the graphics thread", source: error))?;
            self.thread = Some(thread);
        }
        if let Some(messages) = self.shared.run_inline(|pipeline| pipeline.start(channel_id)) {
            return messages;
        }
        self.shared.push(Work::Start { channel_id, opening });
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        if let Some(messages) = self.shared.run_inline(|pipeline| pipeline.process(channel_id, payload)) {
            return messages;
        }
        self.shared.push(Work::Data {
            channel_id,
            payload: payload.to_vec(),
        });
        Ok(Vec::new())
    }

    fn close(&mut self, channel_id: u32) {
        {
            let mut state = self.shared.state();
            state.open = false;
            state.updates.replies.clear();
        }
        if self.shared.run_inline(|pipeline| pipeline.close(channel_id)).is_none() {
            self.shared.push(Work::Close { channel_id });
        }
    }
}

impl DvcClientProcessor for GraphicsChannel {}

impl Drop for GraphicsChannel {
    /// Waits for the thread, which saves the bitmap cache when the channel closes and may be painting.
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.state().stopping = true;
        self.shared.work.notify_one();
        if thread.join().is_err() {
            error!("The graphics thread panicked");
        }
        *self.shared.pipeline() = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use ironrdp_core::decode;
    use ironrdp_dvc::pdu::{DrdynvcClientPdu, DrdynvcDataPdu};
    use ironrdp_egfx::cache::{CachedBitmap, PersistentCacheEntry, PersistentCacheError, PersistentCacheStore};
    use ironrdp_egfx::decode::{DecodedFrame, DecoderResult, H264Decoder};
    use ironrdp_egfx::pdu::{
        CacheEntryMetadata, Color, GfxPdu, MapSurfaceToWindowPdu, SolidFillPdu, SurfaceToCachePdu,
    };
    use rstest::rstest;

    use super::*;
    use crate::framebuffer::tests::{
        HEIGHT, Handler, Pattern, WIDTH, area, fill, frame, picture, reset, scroll, setup, shown,
    };

    const CHANNEL: u32 = 7;

    fn pipeline(decoder: impl H264Decoder + 'static) -> GraphicsPipelineClient {
        GraphicsPipelineClient::new(Box::new(Handler), Some(Box::new(decoder))).with_deferred_pictures(true)
    }

    /// The session loop's part, with the graphics pipeline on a thread or on the image.
    struct Loop {
        graphics: GraphicsThread,
        channel: GraphicsChannel,
        image: DecodedImage,
        framebuffer: SharedFramebuffer,
        /// The frames acknowledged, in order.
        acknowledged: Vec<u32>,
        resets: Vec<(u16, u16)>,
    }

    impl Loop {
        fn new(pipeline: GraphicsPipelineClient) -> Self {
            let framebuffer = SharedFramebuffer::new();
            let graphics = GraphicsThread::new(framebuffer.clone());
            let mut channel = graphics.channel(pipeline);
            let image = graphics.new_image(WIDTH, HEIGHT);
            assert!(channel.start(CHANNEL).expect("starts").is_empty());
            Self {
                graphics,
                channel,
                image,
                framebuffer,
                acknowledged: Vec::new(),
                resets: Vec::new(),
            }
        }

        fn send(&mut self, frame_id: u32, pdus: &[GfxPdu]) {
            for message in frame(frame_id, pdus) {
                let replies = self.channel.process(CHANNEL, &message).expect("accepted");
                if !replies.is_empty() {
                    let messages = encode_dvc_messages(CHANNEL, replies, ChannelFlags::empty()).expect("encodes");
                    self.acknowledge(DvcMessageBatch::try_new(CHANNEL, messages).expect("a batch"));
                }
                if let Some(composited) = self.graphics.composite_inline(&mut self.image).expect("composites") {
                    self.resets
                        .extend(composited.reset.then_some((self.image.width(), self.image.height())));
                    self.framebuffer.lock().update_from(&self.image, &composited.regions);
                }
            }
        }

        fn acknowledge(&mut self, batch: DvcMessageBatch) {
            for message in batch.into_messages() {
                let pdu = message.encode_unframed_pdu().expect("encodes");
                let DrdynvcClientPdu::Data(DrdynvcDataPdu::Data(data)) = decode(&pdu).expect("a client message") else {
                    panic!("unexpected reply");
                };
                if let GfxPdu::FrameAcknowledge(ack) = decode(data.data()).expect("a graphics message") {
                    self.acknowledged.push(ack.frame_id);
                }
            }
        }

        fn take_updates(&mut self) -> SessionResult<Vec<WindowUpdate>> {
            let updates = self.graphics.take_updates()?;
            for batch in updates.replies {
                self.acknowledge(batch);
            }
            if let Some((width, height)) = updates.reset {
                self.image = self.graphics.new_image(width, height);
                self.resets.push((width, height));
            }
            Ok(updates.window_updates)
        }

        fn draw(&mut self, shade: u8, area: ExclusiveRectangle) {
            draw(&mut self.image, &self.framebuffer, shade, area);
        }
    }

    /// A bitmap update outside the graphics pipeline.
    fn draw(image: &mut DecodedImage, framebuffer: &SharedFramebuffer, shade: u8, area: ExclusiveRectangle) {
        let mut stage = ironrdp_session::ActiveStageBuilder {
            static_channels: ironrdp_svc::StaticChannelSet::new(),
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
        }
        .build();
        let pixels = usize::from(area.right - area.left) * usize::from(area.bottom - area.top);
        let rgba = [shade, 7, 9, 255].repeat(pixels);
        stage.composite_rgba32(image, [(area, rgba)]).expect("composites");
        framebuffer.lock().update_from(image, &stage.take_damage_regions());
    }

    fn halves() -> [ExclusiveRectangle; 2] {
        [area(0, 0, WIDTH, HEIGHT / 2), area(0, HEIGHT / 2, WIDTH, HEIGHT)]
    }

    // oracle: mutant painting, acknowledging or resetting differently than a session loop decoding by itself
    #[rstest]
    #[case::nothing_else_draws(&[], &[])]
    #[case::before_the_first_frame(&[0], &[])]
    #[case::while_the_thread_works(&[2, 3], &[])]
    #[case::after_a_reset(&[], &[5, 6])]
    #[case::always(&[0, 1, 2, 3, 4], &[5, 6])]
    fn the_thread_shows_what_the_session_loop_would(#[case] drawn_at_once: &[usize], #[case] drawn_idle: &[usize]) {
        let frames = [
            [setup(), vec![fill(1, area(3, 5, 100, 200))]].concat(),
            vec![picture(2, &halves())],
            vec![fill(3, area(50, 50, 300, 90)), scroll()],
            vec![picture(4, &halves()), fill(5, area(200, 100, 280, 220))],
            vec![reset(WIDTH - 80, HEIGHT - 40), fill(6, area(0, 0, 20, 20))],
            vec![fill(7, area(20, 20, 90, 50))],
            vec![fill(8, area(9, 9, 60, 60))],
        ];
        let mut threaded = Loop::new(pipeline(Pattern));
        let mut alone = pipeline(Pattern);
        alone.start(CHANNEL).expect("starts");
        let mut image = DecodedImage::new(PixelFormat::RgbA32, WIDTH, HEIGHT);
        let framebuffer = SharedFramebuffer::new();

        for (at, pdus) in frames.iter().enumerate() {
            let shade = u8::try_from(at).expect("small");
            if drawn_idle.contains(&at) {
                threaded.graphics.settle();
                threaded.take_updates().expect("runs");
            }
            if drawn_at_once.contains(&at) || drawn_idle.contains(&at) {
                threaded.draw(shade, area(30, 30, 70, 80));
                draw(&mut image, &framebuffer, shade, area(30, 30, 70, 80));
                if threaded.graphics.overdue() {
                    threaded.take_updates().expect("runs");
                }
            }
            threaded.send(u32::from(shade), pdus);
            for message in frame(u32::from(shade), pdus) {
                alone.process(CHANNEL, &message).expect("accepted");
                let composited =
                    ironrdp_session::composite_graphics_pipeline(&mut alone, &mut image).expect("composites");
                framebuffer.lock().update_from(&image, &composited.regions);
            }
        }
        threaded.graphics.settle();
        threaded.take_updates().expect("runs");

        assert!(shown(&threaded.framebuffer) == shown(&framebuffer));
        assert_eq!(threaded.acknowledged, [0, 1, 2, 3, 4, 5, 6]);
        let size = (WIDTH - 80, HEIGHT - 40);
        assert_eq!(threaded.resets.last(), Some(&size));
        assert_eq!((threaded.image.width(), threaded.image.height()), size);
    }

    // oracle: mutant drawing out of bounds, or never painting again, after an update meant for the desktop before a reset
    #[test]
    fn an_update_that_misses_a_reset_leaves_the_next_frames_right() {
        for (width, height) in [(WIDTH - 80, HEIGHT - 40), (WIDTH + 80, HEIGHT + 40)] {
            for painted in [false, true] {
                let mut session = Loop::new(pipeline(Pattern));
                session.send(1, &setup());
                session.graphics.settle();
                session.take_updates().expect("runs");
                let first = if painted {
                    vec![fill(1, area(0, 0, 9, 9))]
                } else {
                    Vec::new()
                };
                session.send(2, &[vec![reset(width, height)], first].concat());

                session.draw(2, area(WIDTH - 30, HEIGHT - 30, WIDTH, HEIGHT));
                assert!(session.graphics.overdue());
                session.take_updates().expect("runs");
                session.send(3, &[fill(3, area(0, 0, WIDTH, HEIGHT))]);
                session.graphics.settle();
                session.take_updates().expect("runs");

                let (shown_width, shown_height, pixels) = shown(&session.framebuffer);
                assert_eq!((shown_width, shown_height), (width, height));
                assert_eq!(pixels[0], 0x00C8_0903);
                assert_eq!(session.acknowledged, [1, 2, 3]);
            }
        }
    }

    // oracle: mutant reading from the server without limit, or never again once it had to stop
    #[tokio::test]
    async fn the_queue_fills_up_and_drains() {
        let mut session = Loop::new(pipeline(Pattern));
        session.send(1, &setup());
        session.graphics.settle();
        session.take_updates().expect("runs");

        // The thread cannot paint while the host holds the framebuffer.
        let framebuffer = session.framebuffer.clone();
        let held = framebuffer.lock();
        let dots = GfxPdu::SolidFill(SolidFillPdu {
            surface_id: 1,
            fill_pixel: Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 0,
            },
            rectangles: vec![area(0, 0, 1, 1); 5000],
        });
        session.send(2, core::slice::from_ref(&dots));
        let mut frames = 2;
        while session.graphics.has_room() {
            frames += 1;
            assert!(frames < 10_000, "the queue never fills up");
            session.send(frames, core::slice::from_ref(&dots));
        }
        assert!(MAX_QUEUED_BYTES <= session.graphics.0.state().queued_bytes);
        drop(held);

        tokio::time::timeout(Duration::from_secs(60), async {
            while !session.graphics.has_room() {
                session.graphics.changed(false).await;
                session.take_updates().expect("runs");
            }
        })
        .await
        .expect("the thread makes room");
        session.graphics.settle();
        session.take_updates().expect("runs");
        assert_eq!(session.graphics.0.state().queued_bytes, 0);
        assert_eq!(session.acknowledged, (1..=frames).collect::<Vec<_>>());
    }

    // oracle: mutant answering a channel that closed, or that the server opened again, for the one before
    #[test]
    fn a_closed_channel_gets_no_replies() {
        let mut session = Loop::new(pipeline(Pattern));
        session.send(1, &setup());
        session.graphics.settle();
        session.channel.close(CHANNEL);
        session.take_updates().expect("runs");
        assert_eq!(session.acknowledged, [0; 0], "nothing is sent on a closed channel");

        assert!(session.channel.start(CHANNEL).expect("starts again").is_empty());
        session.graphics.settle();
        let capabilities = session.graphics.take_updates().expect("runs").replies;
        assert_eq!(capabilities.len(), 1);

        let held = session.framebuffer.clone();
        let held = held.lock();
        session.send(2, &[setup(), vec![fill(1, area(0, 0, 9, 9))]].concat());
        session.channel.close(CHANNEL);
        session.channel.start(CHANNEL).expect("starts again");
        drop(held);
        session.graphics.settle();
        assert_eq!(session.graphics.take_updates().expect("runs").replies.len(), 1);
    }

    struct Broken;

    impl H264Decoder for Broken {
        fn decode(&mut self, _: &[u8]) -> DecoderResult<DecodedFrame> {
            panic!("a decoder bug");
        }
    }

    // oracle: mutant hanging, or going on without graphics, when the thread is gone
    #[tokio::test]
    async fn a_panic_on_the_thread_ends_the_session() {
        let mut session = Loop::new(pipeline(Broken));
        session.send(1, &setup());
        session.graphics.settle();
        session.take_updates().expect("runs");

        session.send(2, &[picture(1, &halves())]);
        let ended = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                session.graphics.changed(true).await;
                if let Err(error) = session.take_updates() {
                    return error;
                }
            }
        })
        .await
        .expect("the session loop is told");

        assert!(ended.to_string().contains("graphics thread stopped"), "{ended}");
        // Something still drawing must not wait for it.
        session.draw(1, area(0, 0, 9, 9));
    }

    // oracle: mutant swallowing what the server did wrong
    #[test]
    fn a_protocol_error_ends_the_session() {
        let mut session = Loop::new(pipeline(Pattern));
        session.channel.process(CHANNEL, &[0xE0, 0xFF, 0xFF]).expect("queued");
        session.graphics.settle();
        assert!(session.take_updates().is_err());
    }

    /// Reports each save.
    struct Store(mpsc::Sender<usize>);

    impl PersistentCacheStore for Store {
        fn entries(&mut self) -> Result<Vec<CacheEntryMetadata>, PersistentCacheError> {
            Ok(Vec::new())
        }

        fn load(&mut self, _: u64) -> Result<Option<PersistentCacheEntry>, PersistentCacheError> {
            Ok(None)
        }

        fn save(&mut self, entries: &[CachedBitmap<'_>]) -> Result<(), PersistentCacheError> {
            self.0.send(entries.len()).expect("the test waits");
            Ok(())
        }
    }

    // oracle: mutant leaving without the bitmap cache saved, or decoding everything queued before leaving
    #[test]
    fn the_cache_is_saved_when_the_session_ends() {
        let (store, saves) = mpsc::channel();
        let mut session = Loop::new(pipeline(Pattern).with_persistent_cache(Box::new(Store(store))));
        let cached = GfxPdu::SurfaceToCache(SurfaceToCachePdu {
            surface_id: 1,
            cache_key: 5,
            cache_slot: 1,
            source_rectangle: area(0, 0, 64, 64),
        });
        session.send(1, &[setup(), vec![fill(1, area(0, 0, 64, 64)), cached]].concat());
        session.graphics.settle();

        let framebuffer = session.framebuffer.clone();
        let held = framebuffer.lock();
        for frame_id in 2..50 {
            session.send(frame_id, &[fill(2, area(0, 0, WIDTH, HEIGHT))]);
        }
        let graphics = session.graphics.clone();
        let ending = std::thread::spawn(move || {
            session.channel.close(CHANNEL);
            drop(session);
        });
        while !graphics.0.state().stopping {
            std::thread::yield_now();
        }
        drop(held);
        ending.join().expect("ends");

        assert_eq!(saves.try_recv(), Ok(1));
        assert!(
            graphics.frames_decoded() < 49,
            "queued frames are not worth waiting for"
        );
        assert!(
            graphics.0.pipeline().is_none(),
            "nothing is kept until the next connection"
        );
    }

    // oracle: mutant losing the windows of a RemoteApp session
    #[test]
    fn window_updates_reach_the_session_loop() {
        let mut session = Loop::new(pipeline(Pattern));
        let map = GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
            surface_id: 1,
            window_id: 9,
            mapped_width: u32::from(WIDTH),
            mapped_height: u32::from(HEIGHT),
        });
        session.send(1, &[setup(), vec![map, fill(1, area(0, 0, 40, 30))]].concat());
        session.graphics.settle();

        let updates = session.take_updates().expect("runs");
        assert_eq!(updates.iter().map(|update| update.window_id).collect::<Vec<_>>(), [9]);
        assert!(session.take_updates().expect("runs").is_empty());
    }
}
