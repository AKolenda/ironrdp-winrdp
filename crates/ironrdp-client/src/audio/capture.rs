//! Device discovery, a cold headset open, a format change and teardown can all
//! block. Drive AUDIO_INPUT control messages on one worker per open channel.
//! Its ordered uplink already carries both control replies and sample packets.

use std::sync::{Arc, mpsc};

use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_pdu::pdu_other_err;
use ironrdp_rdpeai::client::{BatchUplink, PduResult, RdpeaiCaptureHandler, RdpeaiClient};
use ironrdp_rdpsnd_native::CaptureStopSignal;

use super::AudioInputQueue;

pub(crate) struct CaptureChannel {
    name: &'static str,
    // Only the DVC owns this strong reference. Closing it invalidates every
    // pending sample and reply, even if the driver is still opening a device.
    lifetime: Option<Arc<()>>,
    requests: Option<mpsc::SyncSender<Vec<u8>>>,
    stop: CaptureStopSignal,
}

impl CaptureChannel {
    pub(super) fn spawn(
        channel_id: u32,
        queue: Arc<AudioInputQueue>,
        handler: Box<dyn RdpeaiCaptureHandler>,
        stop: CaptureStopSignal,
    ) -> std::io::Result<Self> {
        Self::with_processor(ironrdp_rdpeai::CHANNEL_NAME, channel_id, queue, stop, |uplink| {
            RdpeaiClient::with_batch_uplink(handler, uplink).with_ordered_replies()
        })
    }

    // Both microphone protocols deliver their control replies through the ordered uplink.
    // Keep device selection, opening and teardown off the transport thread for every channel.
    pub(crate) fn with_processor<C: DvcClientProcessor + 'static>(
        name: &'static str,
        channel_id: u32,
        queue: Arc<AudioInputQueue>,
        stop: CaptureStopSignal,
        create: impl FnOnce(BatchUplink) -> C,
    ) -> std::io::Result<Self> {
        let lifetime = Arc::new(());
        let token = Arc::downgrade(&lifetime);
        let mut client = create(Box::new(move |kind, batch| queue.push(&token, kind, batch)));
        let (requests, receiver) = mpsc::sync_channel::<Vec<u8>>(8);
        let stopped = stop.clone();
        std::thread::Builder::new()
            .name("rdp-microphone".to_owned())
            .spawn(move || {
                if let Err(error) = client.start(channel_id) {
                    tracing::warn!(%error, "Could not start audio input");
                    return;
                }
                while let Ok(payload) = receiver.recv() {
                    if stopped.is_requested() {
                        break;
                    }
                    if let Err(error) = client.process(channel_id, &payload) {
                        tracing::warn!(%error, "Could not process audio input request");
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
        self.stop.request_stop();
        self.requests = None;
    }
}

impl Drop for CaptureChannel {
    fn drop(&mut self) {
        self.stop();
    }
}

ironrdp_core::impl_as_any!(CaptureChannel);

impl DvcProcessor for CaptureChannel {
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
            .ok_or_else(|| pdu_other_err!("audio input channel closed"))?
            .try_send(payload.to_vec())
            .map_err(|_| pdu_other_err!("audio input request queue unavailable"))?;
        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        self.stop();
    }
}

impl DvcClientProcessor for CaptureChannel {}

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

    // oracle: a DVC close ends this channel's lifetime immediately. A late
    // device open must never publish any reply or sample on a reused ID.
    #[test]
    fn closing_during_device_startup_invalidates_queued_and_late_packets() {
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
        let mut channel = CaptureChannel::spawn(5, Arc::clone(&queue), Box::new(input), stop.clone()).unwrap();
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
