//! Device discovery, a cold headset open, format changes and teardown can all block.
//! Process control messages on one worker per open audio input or enumerator channel.
//! Replies return through the same ordered queue as captured sample packets.

use std::sync::{Arc, mpsc};

use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor};
use ironrdp_pdu::{encode_err, pdu_other_err};
use ironrdp_rdpeai::client::{BatchUplink, PduResult, RdpeaiCaptureHandler, RdpeaiClient, UplinkKind};
use ironrdp_rdpsnd_native::CaptureStopSignal;
use ironrdp_svc::ChannelFlags;

use super::AudioInputQueue;

pub(crate) struct AudioControlChannel {
    name: &'static str,
    // Only the DVC owns this strong reference. Closing it invalidates every
    // pending sample and reply, even if the driver is still opening a device.
    lifetime: Option<Arc<()>>,
    requests: Option<mpsc::SyncSender<Vec<u8>>>,
    stop: Option<CaptureStopSignal>,
}

impl AudioControlChannel {
    pub(super) fn spawn(
        channel_id: u32,
        queue: Arc<AudioInputQueue>,
        handler: Box<dyn RdpeaiCaptureHandler>,
        stop: CaptureStopSignal,
    ) -> std::io::Result<Self> {
        Self::with_processor(ironrdp_rdpeai::CHANNEL_NAME, channel_id, queue, Some(stop), |uplink| {
            RdpeaiClient::with_batch_uplink(handler, uplink).with_ordered_replies()
        })
    }

    #[cfg(feature = "audio-endpoints")]
    pub(crate) fn endpoint(
        channel_id: u32,
        queue: Arc<AudioInputQueue>,
        handler: Box<dyn ironrdp_rdpaudio::input::CaptureEndpoint>,
        stop: CaptureStopSignal,
        redirection: &ironrdp_rdpaudio::AudioEndpointRedirection,
    ) -> std::io::Result<Self> {
        Self::with_processor(
            ironrdp_rdpaudio::input::CHANNEL_NAME,
            channel_id,
            queue,
            Some(stop),
            |uplink| {
                redirection
                    .input_data_channel_with_batch_uplink(handler, uplink)
                    .with_ordered_replies()
            },
        )
    }

    pub(crate) fn with_processor<C: DvcClientProcessor + 'static>(
        name: &'static str,
        channel_id: u32,
        queue: Arc<AudioInputQueue>,
        stop: Option<CaptureStopSignal>,
        create: impl FnOnce(BatchUplink) -> C,
    ) -> std::io::Result<Self> {
        let lifetime = Arc::new(());
        let token = Arc::downgrade(&lifetime);
        let uplink = Arc::clone(&queue);
        let active = Arc::downgrade(&lifetime);
        let mut client = create(Box::new(move |kind, batch| uplink.push(&active, kind, batch)));
        let (requests, receiver) = mpsc::sync_channel::<Vec<u8>>(8);
        std::thread::Builder::new()
            .name("rdp-audio-control".to_owned())
            .spawn(move || {
                let forward = |messages: Vec<DvcMessage>| {
                    if messages.is_empty() {
                        return Ok(());
                    }
                    let batch = DvcMessageBatch::encode(channel_id, messages, ChannelFlags::empty())
                        .map_err(|error| encode_err!(error))?;
                    queue.push(&token, UplinkKind::Control, batch)
                };
                if let Err(error) = client.start(channel_id).and_then(forward) {
                    tracing::warn!(%error, name, "Could not start audio channel");
                    return;
                }
                while let Ok(payload) = receiver.recv() {
                    if token.strong_count() == 0 {
                        break;
                    }
                    if let Err(error) = client.process(channel_id, &payload).and_then(forward) {
                        tracing::warn!(%error, name, "Could not process audio request");
                        break;
                    }
                }
                client.close(channel_id);
            })?;
        Ok(Self {
            name,
            lifetime: Some(lifetime),
            requests: Some(requests),
            stop,
        })
    }

    fn stop(&mut self) {
        self.lifetime = None;
        if let Some(stop) = self.stop.take() {
            stop.request_stop();
        }
        self.requests = None;
    }
}

impl Drop for AudioControlChannel {
    fn drop(&mut self) {
        self.stop();
    }
}

ironrdp_core::impl_as_any!(AudioControlChannel);

impl DvcProcessor for AudioControlChannel {
    fn channel_name(&self) -> &str {
        self.name
    }

    fn max_message_size(&self) -> Option<usize> {
        // Only control PDUs travel in this direction. Leave room for a
        // large list of capture formats while bounding the worker queue.
        Some(1024 * 1024)
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        // The channel listener supplies a fresh worker on every open.
        Ok(Vec::new())
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.requests
            .as_ref()
            .ok_or_else(|| pdu_other_err!("audio channel closed"))?
            .try_send(payload.to_vec())
            .map_err(|_| pdu_other_err!("audio control queue unavailable"))?;
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.stop();
    }
}

impl DvcClientProcessor for AudioControlChannel {}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::time::Instant;

    use ironrdp_core::encode_vec;
    use ironrdp_rdpeai::AudioFormat;
    use ironrdp_rdpeai::client::AudioPacketSink;
    use ironrdp_rdpeai::pdu::{FormatsPdu, OpenPdu, OpenReplyPdu, RdpeaiPdu, Version, VersionPdu, pcm_format};
    use ironrdp_rdpsnd_native::RdpeaiCaptureBackend;

    use super::*;

    struct SlowInput {
        formats: [AudioFormat; 1],
        opening: mpsc::SyncSender<()>,
        ready: mpsc::Receiver<()>,
        closed: mpsc::SyncSender<()>,
    }

    impl RdpeaiCaptureHandler for SlowInput {
        fn supported_formats(&self) -> &[AudioFormat] {
            &self.formats
        }

        fn open(&mut self, _: &AudioFormat, _: &AudioFormat, _: usize, mut sink: AudioPacketSink) -> i32 {
            self.opening.send(()).unwrap();
            if self.ready.recv_timeout(Duration::from_secs(5)).is_err() {
                return OpenReplyPdu::E_FAIL;
            }
            sink(vec![1; 320]);
            OpenReplyPdu::S_OK
        }

        fn set_format(&mut self, _: &AudioFormat, _: usize) -> bool {
            false
        }

        fn close(&mut self) {
            let _ = self.closed.try_send(());
        }
    }

    // oracle: mutant publish capture data and replies under a reused channel ID after Close.
    #[test]
    fn closing_during_device_startup_invalidates_queued_and_late_packets() {
        close_during_open(|queue, input, stop| AudioControlChannel::spawn(5, queue, Box::new(input), stop).unwrap());
    }

    #[cfg(feature = "audio-endpoints")]
    impl ironrdp_rdpaudio::input::CaptureEndpoint for SlowInput {
        fn select_endpoint(&mut self, _: &ironrdp_rdpaudio::AudioEndpoint) {}
    }

    // oracle: mutant send input endpoint replies inline or retain delayed samples after channel closure.
    #[cfg(feature = "audio-endpoints")]
    #[test]
    fn closing_one_endpoint_during_startup_cancels_its_input() {
        use ironrdp_rdpaudio::{AudioEndpointConfig, AudioEndpointRedirection};
        use ironrdp_rdpsnd_native::endpoints::NativeEndpointProvider;
        let redirection = AudioEndpointRedirection::new(
            AudioEndpointConfig {
                playback: false,
                capture: true,
                sync_server_default_device: false,
            },
            Box::new(NativeEndpointProvider::new(false)),
        );
        close_during_open(|queue, input, stop| {
            AudioControlChannel::endpoint(5, queue, Box::new(input), stop, &redirection).unwrap()
        });
    }

    fn close_during_open(
        create: impl FnOnce(Arc<AudioInputQueue>, SlowInput, CaptureStopSignal) -> AudioControlChannel,
    ) {
        let (opening, opened) = mpsc::sync_channel(1);
        let (ready, wait) = mpsc::sync_channel(1);
        let (closed, done) = mpsc::sync_channel(1);
        let format = pcm_format(1, 16_000, 16);
        let input = SlowInput {
            formats: [format.clone()],
            opening,
            ready: wait,
            closed,
        };
        let queue = Arc::new(AudioInputQueue::default());
        let stop = RdpeaiCaptureBackend::new().stop_signal();
        let mut channel = create(Arc::clone(&queue), input, stop.clone());
        channel.start(5).unwrap();
        for pdu in [
            RdpeaiPdu::Version(VersionPdu::new(Version::V2)),
            RdpeaiPdu::Formats(FormatsPdu::client(vec![format.clone()])),
            RdpeaiPdu::Open(OpenPdu {
                frames_per_packet: 160,
                initial_format: 0,
                capture_format: format,
            }),
        ] {
            let replies = channel.process(5, &encode_vec(&pdu).unwrap()).unwrap();
            assert!(replies.is_empty());
        }
        opened.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(queue.pop(Instant::now()).unwrap().channel_id(), 5);
        channel.close(5);
        assert!(stop.is_requested());
        assert!(queue.pop(Instant::now()).is_none());
        ready.send(()).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(queue.pop(Instant::now()).is_none());
    }
}
