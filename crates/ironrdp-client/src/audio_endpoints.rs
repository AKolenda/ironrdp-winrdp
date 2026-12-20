//! Audio endpoint redirection: the `RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA` and `RDPAUDIO_INPUT_DATA`
//! dynamic channels, through which the server plays and captures on several local devices at once.
//!
//! Each data channel the server opens gets its own playback or capture backend, which switches to the device the
//! server selects for it.

use std::sync::Arc;

use ironrdp_dvc::{DrdynvcClient, DvcChannelListener, DvcClientProcessor, DynamicChannelId};
use ironrdp_rdpaudio::{AudioEndpointConfig, AudioEndpointRedirection};
use ironrdp_rdpsnd::pdu::QualityMode;
use ironrdp_rdpsnd_native::RdpeaiCaptureBackend;
use ironrdp_rdpsnd_native::capture::CaptureConfig;
use ironrdp_rdpsnd_native::cpal::RdpsndBackend;
use ironrdp_rdpsnd_native::endpoints::NativeEndpointProvider;

use crate::audio::control::AudioControlChannel;
use crate::audio::{AudioConfig, AudioInputQueue};

/// `.rdp` property enabling audio endpoint redirection (IronRDP extension).
///
/// Windows App reads the same switch from its `RedirectMultipleAudioDevices` setting.
pub const REDIRECT_MULTIPLE_DEVICES_PROPERTY: &str = "ironrdp_redirectmultipleaudiodevices";

/// `.rdp` property making the default device the server chooses the default of later sessions (IronRDP extension).
///
/// Windows App reads the same switch from its `SyncServerDefaultAudioDevice` setting.
pub const SYNC_SERVER_DEFAULT_PROPERTY: &str = "ironrdp_syncserverdefaultaudiodevice";

/// Audio endpoint redirection settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioEndpointsConfig {
    /// Register the audio endpoint redirection channels.
    ///
    /// Playback endpoints are offered when audio plays on this computer, and capture endpoints when microphone
    /// redirection is on.
    pub enabled: bool,
    /// Remember the default device the server chooses and offer it as the default next time.
    pub sync_server_default_device: bool,
}

/// Registers the audio endpoint redirection channels.
pub(crate) fn attach(
    drdynvc: DrdynvcClient,
    config: AudioEndpointsConfig,
    audio: &AudioConfig,
    directions: (bool, bool),
    quality_mode: QualityMode,
    queue: &Arc<AudioInputQueue>,
) -> (DrdynvcClient, bool) {
    let (playback, capture) = directions;
    if !config.enabled || !(playback || capture) {
        return (drdynvc, false);
    }
    let redirection = AudioEndpointRedirection::new(
        AudioEndpointConfig {
            playback,
            capture,
            sync_server_default_device: config.sync_server_default_device,
        },
        Box::new(NativeEndpointProvider::new(config.sync_server_default_device)),
    );

    let mut drdynvc = drdynvc.with_listener(EnumeratorListener {
        queue: Arc::clone(queue),
        redirection: redirection.clone(),
    });
    if playback {
        let output = redirection.clone();
        let playback_config = audio.playback();
        drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::output::CHANNEL_NAME, move || {
            output
                .output_data_channel(Box::new(RdpsndBackend::with_config(playback_config.clone())))
                .with_quality_mode(quality_mode)
                .with_clock(crate::audio::clock())
        });
    }
    if capture {
        drdynvc = drdynvc.with_listener(EndpointInputListener {
            queue: Arc::clone(queue),
            config: audio.capture(),
            redirection,
        });
    }
    (drdynvc, true)
}

struct EnumeratorListener {
    queue: Arc<AudioInputQueue>,
    redirection: AudioEndpointRedirection,
}

impl DvcChannelListener for EnumeratorListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpaudio::enumerator::CHANNEL_NAME
    }

    fn is_available(&self) -> bool {
        true
    }

    fn create(&mut self, channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        let channel = AudioControlChannel::with_processor(
            ironrdp_rdpaudio::enumerator::CHANNEL_NAME,
            channel_id,
            Arc::clone(&self.queue),
            None,
            |_| self.redirection.device_enumerator_channel(),
        )
        .inspect_err(|error| tracing::warn!(%error, "Could not start audio discovery worker"))
        .ok()?;
        Some(Box::new(channel))
    }
}

struct EndpointInputListener {
    queue: Arc<AudioInputQueue>,
    config: CaptureConfig,
    redirection: AudioEndpointRedirection,
}

impl DvcChannelListener for EndpointInputListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpaudio::input::CHANNEL_NAME
    }

    fn is_available(&self) -> bool {
        true
    }

    fn create(&mut self, channel_id: DynamicChannelId) -> Option<Box<dyn DvcClientProcessor>> {
        let endpoint = RdpeaiCaptureBackend::with_config(self.config.clone());
        let stop = endpoint.stop_signal();
        let channel = AudioControlChannel::endpoint(
            channel_id,
            Arc::clone(&self.queue),
            Box::new(endpoint),
            stop,
            &self.redirection,
        )
        .inspect_err(|error| tracing::warn!(%error, "Could not start audio endpoint worker"))
        .ok()?;
        Some(Box::new(channel))
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::sync::mpsc;

    use ironrdp_core::encode_vec;
    use ironrdp_rdpaudio::enumerator::{CAPS_PLAYBACK, Capabilities, ServerDeviceEnumeratorPdu};
    use ironrdp_rdpaudio::{AudioDeviceType, AudioEndpoint, AudioEndpointProvider};

    use super::*;

    struct SlowDiscovery {
        started: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    impl AudioEndpointProvider for SlowDiscovery {
        fn endpoints(&mut self, device_type: AudioDeviceType) -> Vec<AudioEndpoint> {
            assert_eq!(device_type, AudioDeviceType::Playback);
            self.started.send(()).unwrap();
            self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
            Vec::new()
        }

        fn server_default_changed(&mut self, _: AudioDeviceType, _: &AudioEndpoint) {
            panic!("default device persistence disabled");
        }
    }

    // oracle: mutant block the session thread on discovery or lose the deferred device list.
    #[tokio::test]
    async fn discovery_returns_control_while_the_driver_is_busy() {
        let (started, wait) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let queue = Arc::new(AudioInputQueue::default());
        let mut listener = EnumeratorListener {
            queue: Arc::clone(&queue),
            redirection: AudioEndpointRedirection::new(
                AudioEndpointConfig {
                    playback: true,
                    capture: false,
                    sync_server_default_device: false,
                },
                Box::new(SlowDiscovery {
                    started,
                    resume: paused,
                }),
            ),
        };
        let mut channel = listener.create(9).unwrap();
        channel.start(9).unwrap();
        let request = ServerDeviceEnumeratorPdu::Capabilities(Capabilities {
            version: 1,
            flags: CAPS_PLAYBACK,
            reserved: 0,
        });
        assert!(channel.process(9, &encode_vec(&request).unwrap()).unwrap().is_empty());
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        resume.send(()).unwrap();
        let batch = tokio::time::timeout(Duration::from_secs(5), queue.recv())
            .await
            .unwrap();
        assert_eq!(batch.channel_id(), 9);
        assert_eq!(batch.into_messages().len(), 2);
        channel.close(9);
    }

    // oracle: mutant register a microphone or speaker when only the other direction was authorized.
    #[test]
    fn endpoints_require_opt_in_and_permission_for_each_direction() {
        for enabled in [false, true] {
            for directions in [(false, false), (true, false), (false, true), (true, true)] {
                let (client, redirected) = attach(
                    DrdynvcClient::new(),
                    AudioEndpointsConfig {
                        enabled,
                        sync_server_default_device: false,
                    },
                    &AudioConfig::default(),
                    directions,
                    QualityMode::Dynamic,
                    &Arc::default(),
                );
                assert_eq!(redirected, enabled && (directions.0 || directions.1));
                assert_eq!(
                    client.has_channel_name(ironrdp_rdpaudio::input::CHANNEL_NAME),
                    enabled && directions.1
                );
                assert_eq!(
                    client.has_channel_name(ironrdp_rdpaudio::output::CHANNEL_NAME),
                    enabled && directions.0
                );
                assert_eq!(
                    client.has_channel_name(ironrdp_rdpaudio::enumerator::CHANNEL_NAME),
                    enabled && (directions.0 || directions.1)
                );
            }
        }
    }
}
