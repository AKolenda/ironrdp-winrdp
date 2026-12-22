//! H.264 decoders shared by the graphics pipeline ([MS-RDPEGFX]) and video optimized remoting
//! ([MS-RDPEVOR]).
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/
//! [MS-RDPEVOR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpevor/

use core::fmt;
use core::time::Duration;
use std::sync::{Arc, mpsc};

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::picture::SharedPicture;
#[cfg(all(target_os = "linux", feature = "vaapi"))]
pub use ironrdp_egfx_native::{DmabufPicture, VaapiPicture};
#[cfg(all(target_os = "linux", feature = "vaapi"))]
use tracing::debug;
use tracing::warn;

/// Longest time [`H264Decoder::wait_until_ready`] waits for a decoder started in the background.
///
/// Longer than the Media Foundation decoder's own start limit, so it only bounds factories
/// that never return.
const BACKGROUND_START_TIMEOUT: Duration = Duration::from_secs(15);

/// Creates an H.264 decoder for each graphics surface and for each video presentation.
///
/// The graphics pipeline takes YUV planes from decoders that return them
/// ([`H264Decoder::supports_yuv420`]) and converts them with its own color transform, which
/// AVC444 requires, so a decoder converting RGBA with the MS-RDPEVOR matrix serves both.
#[derive(Clone)]
pub struct H264DecoderFactory(Arc<dyn Fn() -> Option<Box<dyn H264Decoder>> + Send + Sync>);

impl H264DecoderFactory {
    pub fn new(factory: impl Fn() -> Option<Box<dyn H264Decoder>> + Send + Sync + 'static) -> Self {
        Self(Arc::new(factory))
    }

    /// The default decoder: on Linux, the GPU's with the `vaapi` feature, backed by OpenH264 with the
    /// `openh264` feature; elsewhere OpenH264 with that feature, otherwise Media Foundation's on
    /// Windows, and none on other platforms.
    pub fn platform_default() -> Option<Self> {
        #[cfg(all(target_os = "linux", feature = "vaapi", feature = "openh264"))]
        return Some(Self::vaapi_or(Self::openh264()));
        #[cfg(all(target_os = "linux", feature = "vaapi", not(feature = "openh264")))]
        return Some(Self::vaapi());
        #[cfg(all(feature = "openh264", not(all(target_os = "linux", feature = "vaapi"))))]
        return Some(Self::openh264());
        #[cfg(all(windows, not(feature = "openh264")))]
        return Some(Self::media_foundation());
        #[cfg(not(any(feature = "openh264", windows, all(target_os = "linux", feature = "vaapi"))))]
        return None;
    }

    /// Decoder on the GPU, through VA-API.
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    pub fn vaapi() -> Self {
        use ironrdp_egfx_native::{VaapiH264Decoder, YuvMatrix};

        // MS-RDPEVOR video is converted from RGB with BT.601 (2.2.1.6).
        Self::new(|| match VaapiH264Decoder::new(YuvMatrix::Bt601Limited) {
            Ok(decoder) => Some(Box::new(decoder)),
            Err(error) => {
                // Many machines have no such GPU or driver, and another decoder usually takes over.
                debug!(%error, "No GPU decodes H.264");
                None
            }
        })
    }

    /// Decoder on the GPU, with `software` for machines without one and for streams the GPU cannot decode.
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    pub fn vaapi_or(software: Self) -> Self {
        let gpu = Self::vaapi();
        Self::new(move || match gpu.create() {
            Some(decoder) => Some(Box::new(FallbackDecoder {
                decoder,
                software: Some(software.clone()),
            })),
            None => software.create(),
        })
    }

    /// Software decoder built from the bundled OpenH264 sources.
    #[cfg(feature = "openh264")]
    pub fn openh264() -> Self {
        use ironrdp_egfx::decode::{OpenH264Decoder, YuvMatrix};

        // MS-RDPEVOR video is converted from RGB with BT.601 (2.2.1.6).
        Self::new(|| {
            create_or_warn("OpenH264", || {
                OpenH264Decoder::new().map(|decoder| decoder.with_yuv_matrix(YuvMatrix::Bt601Limited))
            })
        })
    }

    /// Decoder transform shipped with Windows, through Media Foundation.
    #[cfg(windows)]
    pub fn media_foundation() -> Self {
        use ironrdp_egfx_native::{MediaFoundationH264Decoder, YuvMatrix};

        // MS-RDPEVOR video is converted from RGB with BT.601 (2.2.1.6).
        Self::new(|| {
            create_or_warn("Media Foundation", || {
                MediaFoundationH264Decoder::new(YuvMatrix::Bt601Limited)
            })
        })
    }

    /// Creates a decoder, or `None` when the backend is unavailable.
    pub fn create(&self) -> Option<Box<dyn H264Decoder>> {
        (self.0)()
    }

    /// Starts creating a decoder on another thread and returns at once.
    ///
    /// The returned decoder finishes starting in [`H264Decoder::wait_until_ready`], which
    /// reports `false` when the backend is unavailable, so the graphics pipeline can create it
    /// before connecting without delaying the connection.
    pub fn create_in_background(&self) -> Box<dyn H264Decoder> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let factory = self.clone();
        let started = std::thread::Builder::new()
            .name("h264-decoder-start".to_owned())
            .spawn(move || {
                let _ = sender.send(factory.create());
            });
        let state = match started {
            Ok(_) => BackgroundState::Starting(receiver),
            Err(error) => {
                warn!(%error, "Unable to start creating the H.264 decoder");
                BackgroundState::Unavailable
            }
        };
        Box::new(BackgroundDecoder { state })
    }
}

/// A decoder another thread is still creating.
struct BackgroundDecoder {
    state: BackgroundState,
}

enum BackgroundState {
    Starting(mpsc::Receiver<Option<Box<dyn H264Decoder>>>),
    Ready(Box<dyn H264Decoder>),
    Unavailable,
}

impl BackgroundDecoder {
    fn ready(&mut self) -> DecoderResult<&mut Box<dyn H264Decoder>> {
        match &mut self.state {
            BackgroundState::Ready(decoder) => Ok(decoder),
            _ => Err(DecoderError::msg("the H.264 decoder is not ready")),
        }
    }
}

impl H264Decoder for BackgroundDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.ready()?.decode(data)
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.ready()?.decode_yuv420(data)
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        self.ready()?.decode_yuv420_into(data, out)
    }

    fn decode_shared(&mut self, data: &[u8]) -> Option<DecoderResult<SharedPicture>> {
        self.ready().ok()?.decode_shared(data)
    }

    fn decode_shared_pair(&mut self, first: &[u8], second: &[u8]) -> Option<DecoderResult<[SharedPicture; 2]>> {
        self.ready().ok()?.decode_shared_pair(first, second)
    }

    fn decode_yuv420_pair_into(
        &mut self,
        first: (&[u8], &mut Yuv420Frame),
        second: (&[u8], &mut Yuv420Frame),
    ) -> DecoderResult<()> {
        self.ready()?.decode_yuv420_pair_into(first, second)
    }

    fn supports_yuv420(&self) -> bool {
        matches!(&self.state, BackgroundState::Ready(decoder) if decoder.supports_yuv420())
    }

    fn wait_until_ready(&mut self) -> bool {
        if let BackgroundState::Starting(receiver) = &self.state {
            self.state = match receiver.recv_timeout(BACKGROUND_START_TIMEOUT) {
                Ok(Some(mut decoder)) => {
                    if decoder.wait_until_ready() {
                        BackgroundState::Ready(decoder)
                    } else {
                        BackgroundState::Unavailable
                    }
                }
                Ok(_) => BackgroundState::Unavailable,
                Err(_) => {
                    warn!("The H.264 decoder did not start in time");
                    BackgroundState::Unavailable
                }
            };
        }
        matches!(self.state, BackgroundState::Ready(_))
    }

    fn reset(&mut self) {
        if let BackgroundState::Ready(decoder) = &mut self.state {
            decoder.reset();
        }
    }
}

/// A GPU decoder that software replaces for the rest of the session once it fails.
#[cfg(all(target_os = "linux", feature = "vaapi"))]
struct FallbackDecoder {
    decoder: Box<dyn H264Decoder>,
    /// Taken when the GPU's decoder is replaced.
    software: Option<H264DecoderFactory>,
}

#[cfg(all(target_os = "linux", feature = "vaapi"))]
impl FallbackDecoder {
    /// Decodes with `decode`, again in software when the GPU fails.
    ///
    /// A stream the GPU cannot decode fails at its first picture, a key frame, so software shows it in full.
    // UNTESTED: a GPU that fails in the middle of a stream, as after a driver reset. Software then fails until the
    // server's next key frame, and the client has no way to ask for one: the video area stays stale until then.
    // Check this when a server is found to recover from it.
    fn decode_with<T>(&mut self, mut decode: impl FnMut(&mut dyn H264Decoder) -> DecoderResult<T>) -> DecoderResult<T> {
        let error = match decode(self.decoder.as_mut()) {
            Ok(decoded) => return Ok(decoded),
            Err(error) => error,
        };
        let Some(mut software) = self.software.take().and_then(|software| software.create()) else {
            return Err(error);
        };
        warn!(%error, "The GPU failed to decode H.264, continuing in software");
        let decoded = decode(software.as_mut());
        self.decoder = software;
        decoded
    }
}

#[cfg(all(target_os = "linux", feature = "vaapi"))]
impl H264Decoder for FallbackDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.decode_with(|decoder| decoder.decode(data))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.decode_with(|decoder| decoder.decode_yuv420(data))
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        self.decode_with(|decoder| decoder.decode_yuv420_into(data, out))
    }

    fn decode_shared(&mut self, data: &[u8]) -> Option<DecoderResult<SharedPicture>> {
        let mut shared = Some(self.decoder.decode_shared(data)?);
        Some(self.decode_with(|decoder| {
            // Software takes over a failed picture.
            shared.take().unwrap_or_else(|| {
                let planes = decoder.decode_yuv420(data)?;
                Ok(SharedPicture::new(planes.into()))
            })
        }))
    }

    fn decode_shared_pair(&mut self, first: &[u8], second: &[u8]) -> Option<DecoderResult<[SharedPicture; 2]>> {
        let mut shared = Some(self.decoder.decode_shared_pair(first, second)?);
        Some(self.decode_with(|decoder| {
            // Software takes over failed pictures.
            shared.take().unwrap_or_else(|| {
                let (mut first_planes, mut second_planes) = Default::default();
                decoder.decode_yuv420_pair_into((first, &mut first_planes), (second, &mut second_planes))?;
                Ok([first_planes, second_planes].map(|planes| SharedPicture::new(planes.into())))
            })
        }))
    }

    fn decode_yuv420_pair_into(
        &mut self,
        (first, first_out): (&[u8], &mut Yuv420Frame),
        (second, second_out): (&[u8], &mut Yuv420Frame),
    ) -> DecoderResult<()> {
        self.decode_with(|decoder| decoder.decode_yuv420_pair_into((first, first_out), (second, second_out)))
    }

    fn supports_yuv420(&self) -> bool {
        self.decoder.supports_yuv420()
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }
}

/// Boxes the decoder `create` returns, or logs why `backend` is unavailable.
#[cfg(any(feature = "openh264", windows))]
fn create_or_warn<D: H264Decoder + 'static>(
    backend: &str,
    create: impl FnOnce() -> DecoderResult<D>,
) -> Option<Box<dyn H264Decoder>> {
    match create() {
        Ok(decoder) => Some(Box::new(decoder)),
        Err(error) => {
            warn!(%error, backend, "Unable to create the H.264 decoder");
            None
        }
    }
}

impl fmt::Debug for H264DecoderFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("H264DecoderFactory")
    }
}
