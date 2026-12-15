//! Audio endpoint redirection: the `RDPAUDIO_DEVICE_ENUMERATOR`, `RDPAUDIO_OUTPUT_DATA` and `RDPAUDIO_INPUT_DATA`
//! dynamic channels, through which the server plays and captures on several local devices at once.
//!
//! Each data channel the server opens gets its own playback or capture backend, which switches to the device the
//! server selects for it.

use std::sync::Arc;

use ironrdp_dvc::{DrdynvcClient, DvcChannelListener, DvcClientProcessor, DynamicChannelId};
use ironrdp_rdpaudio::{AudioEndpointConfig, AudioEndpointRedirection};
use ironrdp_rdpsnd::pdu::QualityMode;
use ironrdp_rdpsnd_native::endpoints::{NativeCaptureEndpoint, NativeEndpointProvider, NativePlaybackEndpoint};

use ironrdp_rdpsnd_native::capture::CaptureConfig;

use crate::audio::capture::CaptureChannel;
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
) -> DrdynvcClient {
    let (playback, capture) = directions;
    if !config.enabled || !(playback || capture) {
        return drdynvc;
    }
    let redirection = AudioEndpointRedirection::new(
        AudioEndpointConfig {
            playback,
            capture,
            sync_server_default_device: config.sync_server_default_device,
        },
        Box::new(NativeEndpointProvider::new(config.sync_server_default_device)),
    );

    let enumerator = redirection.clone();
    let mut drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::enumerator::CHANNEL_NAME, move || {
        enumerator.device_enumerator_channel()
    });
    if playback {
        let output = redirection.clone();
        let playback_config = audio.playback();
        drdynvc = drdynvc.with_dynamic_channel_factory(ironrdp_rdpaudio::output::CHANNEL_NAME, move || {
            output
                .output_data_channel(Box::new(NativePlaybackEndpoint::new(playback_config.clone())))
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
    drdynvc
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
        let endpoint = NativeCaptureEndpoint::new(self.config.clone());
        let channel = CaptureChannel::with_processor(
            ironrdp_rdpaudio::input::CHANNEL_NAME,
            channel_id,
            Arc::clone(&self.queue),
            endpoint.stop_signal(),
            |uplink| {
                self.redirection
                    .input_data_channel_with_batch_uplink(Box::new(endpoint), uplink)
                    .with_ordered_replies()
            },
        )
        .inspect_err(|error| tracing::warn!(%error, "Could not start audio endpoint worker"))
        .ok()?;
        Some(Box::new(channel))
    }
}
