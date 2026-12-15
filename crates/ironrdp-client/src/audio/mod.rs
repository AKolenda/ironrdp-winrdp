//! Audio output ([MS-RDPEA]) and audio input ([MS-RDPEAI]) wiring.
//!
//! One playback backend serves the static `RDPSND` channel and the `AUDIO_PLAYBACK_DVC` and
//! `AUDIO_PLAYBACK_LOSSY_DVC` dynamic channels. Windows 8 and later servers use the dynamic channel,
//! which rides the UDP transport when one is up, and keep the static channel as the fallback.
//!
//! [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai/2eb8be0c-4f17-418b-9911-edb8d2ffcde5

pub(crate) mod control;

use core::time::Duration;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use ironrdp_dvc::{DrdynvcClient, DvcChannelListener, DvcClientProcessor, DvcMessageBatch};
use ironrdp_pdu::pdu_other_err;
use ironrdp_rdpeai::client::{PduResult, UplinkKind};
use ironrdp_rdpsnd::client::{Clock, DVC_CHANNEL_NAME, LOSSY_DVC_CHANNEL_NAME, RdpsndClientHandler, RdpsndDvcState};
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, QualityMode, VolumePdu};
use ironrdp_rdpsnd_native::capture::CaptureConfig;
use ironrdp_rdpsnd_native::cpal::{PlaybackConfig, RdpsndBackend};
pub use ironrdp_rdpsnd_native::{AudioDeviceInfo, Direction, list_devices};
use ironrdp_rdpsnd_native::{DeviceSelector, RdpeaiCaptureBackend};

/// `.rdp` property naming the audio output device (IronRDP extension).
pub const OUTPUT_DEVICE_PROPERTY: &str = "ironrdp_audiooutputdevice";

/// `.rdp` property naming the audio input device (IronRDP extension).
pub const INPUT_DEVICE_PROPERTY: &str = "ironrdp_audioinputdevice";

/// `.rdp` property holding the playback latency target in milliseconds (IronRDP extension).
pub const LATENCY_PROPERTY: &str = "ironrdp_audiolatency";

/// Audio device and buffering settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioConfig {
    /// Output device: a device ID or (part of) a device name. `None` follows the system default.
    pub output_device: Option<String>,
    /// Input device: a device ID or (part of) a device name. `None` follows the system default.
    pub input_device: Option<String>,
    /// Audio kept buffered ahead of the output device. `None` uses the backend default (100 ms).
    pub latency: Option<Duration>,
}

impl AudioConfig {
    pub(crate) fn playback(&self) -> PlaybackConfig {
        let mut config = PlaybackConfig::default();
        if let Some(device) = &self.output_device {
            config.device = DeviceSelector::parse(device);
        }
        if let Some(latency) = self.latency {
            config.latency = latency;
        }
        config
    }

    pub(crate) fn capture(&self) -> CaptureConfig {
        CaptureConfig {
            device: self
                .input_device
                .as_deref()
                .map_or(DeviceSelector::Default, DeviceSelector::parse),
        }
    }
}

/// Monotonic clock for Wave Confirm timing.
pub(crate) fn clock() -> Clock {
    let origin = Instant::now();
    Box::new(move || origin.elapsed())
}

/// Playback backend shared by the static and dynamic audio output channels.
#[derive(Debug, Clone)]
pub(crate) struct SharedPlayback {
    backend: Arc<Mutex<RdpsndBackend>>,
    /// Snapshot of the backend's fallback format list, which never changes.
    formats: Arc<[AudioFormat]>,
}

impl SharedPlayback {
    pub(crate) fn new(config: &AudioConfig) -> Self {
        let backend = RdpsndBackend::with_config(config.playback());
        let formats = backend.get_formats().into();
        Self {
            backend: Arc::new(Mutex::new(backend)),
            formats,
        }
    }

    fn with_backend<T>(&self, f: impl FnOnce(&mut RdpsndBackend) -> T) -> T {
        f(&mut self.backend.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl RdpsndClientHandler for SharedPlayback {
    fn get_flags(&self) -> AudioFormatFlags {
        self.with_backend(|backend| backend.get_flags())
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.with_backend(|backend| backend.choose_formats(server_formats))
    }

    fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
        self.with_backend(|backend| backend.wave(format, ts, data));
    }

    fn playback_latency(&self) -> Duration {
        self.with_backend(|backend| backend.playback_latency())
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        self.with_backend(|backend| backend.set_volume(volume));
    }

    fn set_pitch(&mut self, pitch: PitchPdu) {
        self.with_backend(|backend| backend.set_pitch(pitch));
    }

    fn close(&mut self) {
        self.with_backend(RdpsndBackend::close);
    }
}

/// Registers the audio output dynamic channels, backed by `playback`.
///
/// Both channels share one negotiation state; see [`RdpsndDvcState`].
pub(crate) fn attach_playback(
    drdynvc: DrdynvcClient,
    playback: &SharedPlayback,
    quality_mode: QualityMode,
) -> DrdynvcClient {
    let state = RdpsndDvcState::new(Box::new(playback.clone()))
        .with_quality_mode(quality_mode)
        .with_clock(clock());
    let lossy = state.clone();
    drdynvc
        .with_dynamic_channel_factory(DVC_CHANNEL_NAME, move || state.channel())
        .with_dynamic_channel_factory(LOSSY_DVC_CHANNEL_NAME, move || lossy.lossy_channel())
}

/// A single consumer drains each batch atomically. Never mix samples into the
/// keyboard/mouse queue, nor let real-time traffic overtake a format reply.
#[derive(Default)]
pub(crate) struct AudioInputQueue {
    packets: Mutex<VecDeque<AudioInputPacket>>,
    ready: tokio::sync::Notify,
}

struct AudioInputPacket {
    // Dynamic channel IDs can be reused after the server closes capture.
    channel: Weak<()>,
    kind: UplinkKind,
    queued: Instant,
    batch: DvcMessageBatch,
}

impl core::fmt::Debug for AudioInputQueue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AudioInputQueue").finish_non_exhaustive()
    }
}

impl AudioInputQueue {
    const CAPACITY: usize = 8;
    // Simultaneous opens can each enqueue several small control replies before the next transport turn.
    const CONTROL_LIMIT: usize = 32;
    const MAX_AGE: Duration = Duration::from_millis(250);

    fn push(&self, channel: &Weak<()>, kind: UplinkKind, batch: DvcMessageBatch) -> PduResult<()> {
        if channel.strong_count() == 0 {
            return Ok(());
        }
        let mut packets = self.packets.lock().unwrap_or_else(PoisonError::into_inner);
        if packets.len() >= Self::CAPACITY {
            packets.retain(|packet| packet.channel.strong_count() != 0);
        }
        if packets.len() >= Self::CAPACITY {
            // A fast microphone should replace its own samples before evicting another device's only packet.
            // Drop complete sample batches, keeping control replies in order.
            let same_channel = packets
                .iter()
                .position(|packet| packet.kind == UplinkKind::Samples && packet.channel.ptr_eq(channel));
            if let Some(index) =
                same_channel.or_else(|| packets.iter().position(|packet| packet.kind == UplinkKind::Samples))
            {
                packets.remove(index);
            } else if kind == UplinkKind::Samples {
                return Ok(());
            } else if packets.len() >= Self::CONTROL_LIMIT {
                return Err(pdu_other_err!("audio control queue full"));
            }
        }
        packets.push_back(AudioInputPacket {
            channel: Weak::clone(channel),
            kind,
            queued: Instant::now(),
            batch,
        });
        drop(packets);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self, now: Instant) -> Option<DvcMessageBatch> {
        let mut packets = self.packets.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(packet) = packets.pop_front() {
            if packet.channel.strong_count() == 0 {
                continue;
            }
            if packet.kind == UplinkKind::Samples && now.saturating_duration_since(packet.queued) > Self::MAX_AGE {
                continue;
            }
            // Notify holds a single permit. A burst of callbacks can coalesce
            // into one wakeup, so leave a permit for the next complete batch.
            if !packets.is_empty() {
                self.ready.notify_one();
            }
            return Some(packet.batch);
        }
        None
    }

    pub(crate) async fn recv(&self) -> DvcMessageBatch {
        loop {
            // The session polls this future on each network event. Do not
            // take the capture lock or read the clock when no mic is active.
            self.ready.notified().await;
            if let Some(batch) = self.pop(Instant::now()) {
                return batch;
            }
        }
    }
}

/// Listener that hands out a fresh [`ironrdp_rdpeai::client::RdpeaiClient`] on every
/// `DVC Create Request` for the AUDIO_INPUT channel.
///
/// Windows opens and closes the AUDIO_INPUT (MS-RDPEAI) dynamic virtual channel repeatedly
/// over the lifetime of a session, as applications on the remote side grab and release the
/// microphone. Registering this channel via `with_dynamic_channel` would hand the same
/// `RdpeaiClient` back on every open. `with_listener` + this factory recreates the processor
/// (and the underlying capture backend/cpal stream) on every open, matching how the RDPEWA
/// listener is wired.
pub(crate) struct AudioInputListener {
    pub(crate) queue: Arc<AudioInputQueue>,
    pub(crate) config: AudioConfig,
}

impl DvcChannelListener for AudioInputListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpeai::CHANNEL_NAME
    }

    fn create(&mut self, channel_id: ironrdp_dvc::DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        let backend = RdpeaiCaptureBackend::with_config(self.config.capture());
        let stop = backend.stop_signal();
        let channel = control::AudioControlChannel::spawn(channel_id, Arc::clone(&self.queue), Box::new(backend), stop)
            .inspect_err(|error| tracing::warn!(%error, "Could not start microphone worker"))
            .ok()?;
        Some(Box::new(channel))
    }

    fn is_available(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(id: u32) -> DvcMessageBatch {
        DvcMessageBatch::try_new(id, Vec::new()).unwrap()
    }

    // oracle: MS-RDPEAI §3.2.5.3.2. Every queued format reply must precede
    // newer samples, even when the consumer is temporarily blocked.
    #[test]
    fn saturated_capture_preserves_control_and_the_latest_complete_packets() {
        let queue = AudioInputQueue::default();
        let channel = Arc::new(());
        queue
            .push(&Arc::downgrade(&channel), UplinkKind::Samples, batch(1))
            .unwrap();
        queue
            .push(&Arc::downgrade(&channel), UplinkKind::Control, batch(2))
            .unwrap();
        for id in 3..=20 {
            queue
                .push(&Arc::downgrade(&channel), UplinkKind::Samples, batch(id))
                .unwrap();
        }
        let received = core::iter::from_fn(|| queue.pop(Instant::now()))
            .map(|batch| batch.channel_id())
            .collect::<Vec<_>>();
        assert_eq!(received, [2, 14, 15, 16, 17, 18, 19, 20]);
    }

    // oracle: mutant evict the slower microphone's only packet when the other device bursts.
    #[test]
    fn one_input_cannot_displace_all_samples_from_another_input() {
        let queue = AudioInputQueue::default();
        let slow = Arc::new(());
        let fast = Arc::new(());
        queue
            .push(&Arc::downgrade(&slow), UplinkKind::Samples, batch(2))
            .unwrap();
        for _ in 0..32 {
            queue
                .push(&Arc::downgrade(&fast), UplinkKind::Samples, batch(3))
                .unwrap();
        }
        let received = core::iter::from_fn(|| queue.pop(Instant::now()))
            .map(|batch| batch.channel_id())
            .collect::<Vec<_>>();
        assert_eq!(received, [2, 3, 3, 3, 3, 3, 3, 3]);
    }

    // oracle: mutant drop an endpoint's format reply at the sample limit or allow unbounded control traffic.
    #[test]
    fn simultaneous_endpoint_opens_can_burst_without_losing_control_replies() {
        let queue = AudioInputQueue::default();
        let channel = Arc::new(());
        for id in 1..=32 {
            queue
                .push(&Arc::downgrade(&channel), UplinkKind::Control, batch(id))
                .unwrap();
        }
        assert!(
            queue
                .push(&Arc::downgrade(&channel), UplinkKind::Control, batch(33))
                .is_err()
        );
        queue
            .push(&Arc::downgrade(&channel), UplinkKind::Samples, batch(34))
            .unwrap();
        for id in 1..=32 {
            assert_eq!(queue.pop(Instant::now()).unwrap().channel_id(), id);
        }
        assert!(queue.pop(Instant::now()).is_none());
    }

    // oracle: a new channel may have the same numeric ID but a different format.
    #[test]
    fn closed_channels_and_stale_samples_are_not_replayed() {
        let queue = AudioInputQueue::default();
        let old = Arc::new(());
        queue
            .push(&Arc::downgrade(&old), UplinkKind::Control, batch(7))
            .unwrap();
        queue
            .push(&Arc::downgrade(&old), UplinkKind::Samples, batch(7))
            .unwrap();
        drop(old);
        let current = Arc::new(());
        queue
            .push(&Arc::downgrade(&current), UplinkKind::Control, batch(7))
            .unwrap();
        queue
            .push(&Arc::downgrade(&current), UplinkKind::Samples, batch(7))
            .unwrap();
        let now = Instant::now() + Duration::from_secs(1);
        assert_eq!(queue.pop(now).unwrap().channel_id(), 7);
        assert!(queue.pop(now).is_none());
    }

    // oracle: the session polls a fresh receive future each time it services
    // another channel. Coalesced wakeups must still drain the entire burst.
    #[tokio::test]
    async fn microphone_bursts_survive_cancelled_receive_futures() {
        let queue = AudioInputQueue::default();
        let channel = Arc::new(());
        tokio::select! {
            biased;
            _ = queue.recv() => panic!("empty queue returned a batch"),
            () = core::future::ready(()) => {}
        }
        for id in 1..=4 {
            queue
                .push(&Arc::downgrade(&channel), UplinkKind::Samples, batch(id))
                .unwrap();
        }
        for expected in 1..=4 {
            tokio::select! {
                biased;
                actual = queue.recv() => assert_eq!(actual.channel_id(), expected),
                () = core::future::ready(()) => panic!("missed wakeup for batch {expected}"),
            }
        }
    }
}
