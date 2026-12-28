//! A framebuffer the session updates in place and the host presents from.
//!
//! [`RdpOutputEvent::Image`] carries a freshly converted copy of the whole desktop for every
//! graphics update: at 2560x1440 that is 15 MB converted, allocated and copied even when only
//! a caret blinked. A [`SharedFramebuffer`] handed to [`RdpClient::with_shared_framebuffer`]
//! is instead converted in place for the region each update names, and the host repaints
//! only the regions returned by [`Framebuffer::take_dirty_regions`].
//!
//! [`RdpOutputEvent::Image`]: crate::rdp::RdpOutputEvent::Image
//! [`RdpClient::with_shared_framebuffer`]: crate::rdp::RdpClient::with_shared_framebuffer

use core::num::NonZeroU16;
use core::time::Duration;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use ironrdp_egfx::avc444::Avc444Layout;
use ironrdp_egfx::compositor::OutputView;
use ironrdp_egfx::picture::PictureLayers;
pub use ironrdp_egfx::picture::{PictureLayer, SharedPicture};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle, Rectangle as _};
use ironrdp_session::image::{DecodedImage, DirectFrame};
use smallvec::SmallVec;

type Damage = SmallVec<[InclusiveRectangle; 8]>;
const MAX_REGIONS: usize = 32;

fn area(rect: &InclusiveRectangle) -> u64 {
    (u64::from(rect.right) + 1 - u64::from(rect.left)) * (u64::from(rect.bottom) + 1 - u64::from(rect.top))
}

/// Join overlapping or neighboring tiles when doing so costs at most one
/// cache line of extra pixels. Keep distant changes separate. Limit both the
/// search and the host's eventual damage list even during a long hidden period.
fn record_damage(damage: &mut Damage, rect: InclusiveRectangle) {
    for pending in damage.iter_mut().rev() {
        let bounds = pending.union(&rect);
        if area(&bounds) <= area(pending) + area(&rect) + 16 {
            *pending = bounds;
            return;
        }
    }
    if damage.len() == MAX_REGIONS {
        let bounds = damage.drain(..).fold(rect, |bounds, next| bounds.union(&next));
        damage.push(bounds);
    } else {
        damage.push(rect);
    }
}

fn exclusive(area: &InclusiveRectangle) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: area.left,
        top: area.top,
        right: area.right.saturating_add(1),
        bottom: area.bottom.saturating_add(1),
    }
}

fn convert_pixels(source: &[u8], target: &mut [u32]) {
    for (dst, pixel) in target.iter_mut().zip(source.chunks_exact(4)) {
        // Read the whole RGBA word. Its low byte is the unwanted alpha.
        *dst = u32::from_be_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]) >> 8;
    }
}

/// The reverse of [`convert_pixels`], with an opaque alpha.
fn convert_to_rgba(source: &[u32], target: &mut Vec<u8>) {
    target.extend(source.iter().flat_map(|pixel| ((pixel << 8) | 0xFF).to_be_bytes()));
}

/// Writes tightly packed RGBA rows into `area` of a frame `stride` pixels wide.
fn write_pixels(pixels: &mut [u32], stride: usize, area: &ExclusiveRectangle, rgba: &[u8]) {
    let columns = usize::from(area.right - area.left);
    for (row, source) in (usize::from(area.top)..).zip(rgba.chunks_exact(columns * 4)) {
        let start = row * stride + usize::from(area.left);
        convert_pixels(source, &mut pixels[start..start + columns]);
    }
}

/// What a host has to draw for one changed area of a [`Framebuffer`].
#[derive(Debug, Clone)]
pub enum FrameUpdate {
    /// Copy this area from [`Framebuffer::pixels`].
    Pixels(ExclusiveRectangle),
    /// Convert and draw the picture within its rectangles.
    Picture(PictureLayer),
}

fn split_updates(layers: &PictureLayers, area: &ExclusiveRectangle, updates: &mut Vec<FrameUpdate>) {
    updates.extend(layers.uncovered(area).into_iter().map(FrameUpdate::Pixels));
    let pictures = layers.iter().filter_map(|layer| layer.within(area));
    updates.extend(pictures.map(FrameUpdate::Picture));
}

/// The remote desktop as `0x00RRGGBB` pixels, row-major with a stride of [`Self::width`]:
/// the layout of [`RdpOutputEvent::Image`](crate::rdp::RdpOutputEvent::Image).
#[derive(Debug, Default)]
pub struct Framebuffer {
    pixels: Vec<u32>,
    /// Graphics pipeline pictures not converted into `pixels` yet.
    layers: PictureLayers,
    width: u16,
    height: u16,
    /// Pending damage since the last presentation, bounded by MAX_REGIONS.
    dirty: Damage,
    /// The next update converts the whole image rather than only its region.
    stale: bool,
    /// Directly painted damage the host has no notification for yet.
    unannounced: bool,
    /// Time the host reported spending on presenting since the session last read it.
    present_time: Duration,
}

impl Framebuffer {
    /// Width in pixels; zero until the first frame.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Height in pixels; zero until the first frame.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// `width * height` pixels in `0x00RRGGBB` form, out of date within [`Self::pictures`].
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// The areas showing pictures that are not converted into [`Self::pixels`].
    ///
    /// Always empty unless [`RdpClient::with_deferred_pictures`](crate::rdp::RdpClient::with_deferred_pictures) asks for
    /// them. A host that can't draw them calls [`Self::resolve_pictures`] first.
    pub fn pictures(&self) -> &PictureLayers {
        &self.layers
    }

    /// Converts every picture shown into [`Self::pixels`].
    pub fn resolve_pictures(&mut self) {
        let everything = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        };
        let stride = usize::from(self.width);
        let pixels = &mut self.pixels;
        self.layers.resolve(&everything, |area, rgba| {
            write_pixels(pixels, stride, area, rgba);
        });
    }

    /// Takes the bounding box of the areas changed since the last call, if any.
    ///
    /// It always lies within the current [`Self::width`] x [`Self::height`].
    #[must_use = "the returned region must be painted before its damage is discarded"]
    pub fn take_dirty(&mut self) -> Option<InclusiveRectangle> {
        self.take_dirty_regions().reduce(|a, b| a.union(&b))
    }

    /// Drain the bounded set of changed areas instead of copying their bounding box.
    /// Taking either form consumes the same pending notification.
    #[must_use = "the returned regions must be painted before their damage is discarded"]
    pub fn take_dirty_regions(&mut self) -> impl Iterator<Item = InclusiveRectangle> + '_ {
        self.dirty.drain(..)
    }

    /// Drains the changed areas like [`Self::take_dirty_regions`], split into the parts pictures cover and the rest.
    /// Nothing overlaps within one area.
    #[must_use = "the returned updates must be drawn before their damage is discarded"]
    pub fn take_updates(&mut self) -> Vec<FrameUpdate> {
        let mut updates = Vec::new();
        for area in self.dirty.drain(..) {
            split_updates(&self.layers, &exclusive(&area), &mut updates);
        }
        updates
    }

    /// The whole frame as [`Self::take_updates`] would return it, for a host that has drawn none of it yet.
    /// Takes no damage.
    pub fn all_updates(&self) -> Vec<FrameUpdate> {
        let mut updates = Vec::new();
        let everything = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        };
        split_updates(&self.layers, &everything, &mut updates);
        updates
    }

    /// Converts `region` of an RGBA32 image into the frame and adds it to the dirty area.
    ///
    /// The whole image is converted instead when its size differs from the frame's (the first
    /// frame, a resize) or after [`Self::invalidate`]. A region reaching outside the image is
    /// clipped to it.
    ///
    /// Returns `true` when this update adds damage to a frame that had none. The host needs
    /// a notification then; later updates merge into the area it has yet to take.
    ///
    /// # Panics
    ///
    /// Panics if `rgba` does not hold exactly `width * height` four-byte pixels.
    pub fn update(&mut self, rgba: &[u8], width: u16, height: u16, region: &InclusiveRectangle) -> bool {
        self.update_regions(rgba, width, height, core::slice::from_ref(region))
    }

    /// Convert the changed regions of one final image under a single frame
    /// lock. Returns whether the host needs a new presentation notification.
    ///
    /// # Panics
    ///
    /// Panics if the input does not hold exactly four bytes per pixel.
    pub fn update_regions(&mut self, rgba: &[u8], width: u16, height: u16, regions: &[InclusiveRectangle]) -> bool {
        self.update_with_pictures(rgba, &PictureLayers::default(), width, height, regions)
    }

    /// Like [`Self::update_regions`], for an image that shows `pictures` over its pixels.
    /// They are taken over as they are.
    pub(crate) fn update_with_pictures(
        &mut self,
        rgba: &[u8],
        pictures: &PictureLayers,
        width: u16,
        height: u16,
        regions: &[InclusiveRectangle],
    ) -> bool {
        assert_eq!(
            rgba.len(),
            usize::from(width) * usize::from(height) * 4,
            "image data does not match its size"
        );
        let (Some(right), Some(bottom)) = (width.checked_sub(1), height.checked_sub(1)) else {
            return false;
        };
        let whole = InclusiveRectangle {
            left: 0,
            top: 0,
            right,
            bottom,
        };

        let needs_notification = self.dirty.is_empty();
        if regions.is_empty() {
            return false;
        }
        let mut changed = Damage::new();
        if self.stale || (width, height) != (self.width, self.height) {
            self.stale = false;
            self.resize(width, height);
            self.layers.clear();
            // The previous dirty area may lie outside the new size, and all of the frame changes anyway.
            self.dirty.clear();
            changed.push(whole);
        } else {
            for region in regions {
                if let Some(visible) = region.intersect(&whole) {
                    record_damage(&mut changed, visible);
                }
            }
        }
        if changed.is_empty() {
            return false;
        }

        // Showing a picture converts what is left of the previous one, so first take out every region.
        for region in &changed {
            self.layers.overwrite(&exclusive(region));
        }
        for region in changed {
            let stride = usize::from(width);
            let area = exclusive(&region);
            for part in pictures.uncovered(&area) {
                let (left, right) = (usize::from(part.left), usize::from(part.right));
                let (top, end) = (usize::from(part.top), usize::from(part.bottom));
                if left == 0 && right == stride {
                    convert_pixels(
                        &rgba[top * stride * 4..end * stride * 4],
                        &mut self.pixels[top * stride..end * stride],
                    );
                    continue;
                }
                for y in top..end {
                    let row = y * stride;
                    convert_pixels(
                        &rgba[(row + left) * 4..(row + right) * 4],
                        &mut self.pixels[row + left..row + right],
                    );
                }
            }
            for layer in pictures.iter().filter_map(|layer| layer.within(&area)) {
                let pixels = &mut self.pixels;
                self.layers.show(layer, |area, rgba| {
                    write_pixels(pixels, stride, area, rgba);
                });
            }
            record_damage(&mut self.dirty, region);
        }
        needs_notification
    }

    /// Makes room for another size. The pixels are for the caller to fill.
    fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        let len = usize::from(width) * usize::from(height);
        // Keep the allocation while a window is dragged smaller, but not a 4K one for a small window.
        // UNTESTED: that it is freed, which only shows in the memory use of the process.
        if len < self.pixels.capacity() / 2 {
            self.pixels.clear();
            self.pixels.shrink_to(len);
        }
        self.pixels.resize(len, 0);
    }

    /// Takes over the changed `regions` of the session's image, unless they were painted here directly.
    ///
    /// Returns whether the host needs a notification, as [`Self::update_regions`] does.
    pub(crate) fn update_from(&mut self, image: &DecodedImage, regions: &[InclusiveRectangle]) -> bool {
        let unannounced = self.take_unannounced();
        // The graphics thread can be ahead: a frame of another size belongs to the image that replaces this one.
        let superseded =
            image.has_direct_frame() && !self.stale && (image.width(), image.height()) != (self.width, self.height);
        if image.painted_directly() || superseded {
            return unannounced;
        }
        unannounced | self.update_with_pictures(image.data(), image.pictures(), image.width(), image.height(), regions)
    }

    /// Converts completed graphics pipeline updates straight from the surfaces they are on.
    ///
    /// Starts over with a black frame of `size` when what it shows is no longer the session's.
    pub(crate) fn paint(&mut self, size: (u16, u16), views: &[OutputView<'_>]) {
        self.unannounced |= self.dirty.is_empty();
        if self.stale || size != (self.width, self.height) {
            self.pixels.clear();
            self.resize(size.0, size.1);
            self.layers.clear();
            self.stale = false;
            self.dirty.clear();
            self.dirty.push(InclusiveRectangle {
                left: 0,
                top: 0,
                right: size.0.saturating_sub(1),
                bottom: size.1.saturating_sub(1),
            });
        }
        // Showing a picture converts what is left of the previous one, so first take out every region.
        for view in views {
            self.layers.overwrite(&view.region);
        }
        let stride = usize::from(self.width);
        for view in views {
            let region = &view.region;
            if let Some(layer) = &view.picture {
                let pixels = &mut self.pixels;
                self.layers.show(layer.clone(), |area, rgba| {
                    write_pixels(pixels, stride, area, rgba);
                });
            } else {
                // Views come in paint order, and this one can lie over the picture of one before it.
                self.layers.overwrite(region);
                let (left, right) = (usize::from(region.left), usize::from(region.right));
                let rows = usize::from(region.top)..usize::from(region.bottom);
                for (row, source) in rows.zip(view.data.chunks(view.stride)) {
                    convert_pixels(source, &mut self.pixels[row * stride + left..row * stride + right]);
                }
            }
            record_damage(
                &mut self.dirty,
                InclusiveRectangle {
                    left: region.left,
                    top: region.top,
                    right: region.right - 1,
                    bottom: region.bottom - 1,
                },
            );
        }
    }

    /// Hands `write` all of the frame as RGBA rows, a few at a time, or none when it doesn't show an image of `size`.
    pub(crate) fn read(&mut self, size: (u16, u16), write: &mut dyn FnMut(&ExclusiveRectangle, &[u8])) {
        const ROWS: u16 = 16;

        if self.stale || size != (self.width, self.height) {
            return;
        }
        self.resolve_pictures();
        let columns = usize::from(self.width);
        let mut rgba = Vec::with_capacity(columns * usize::from(ROWS) * 4);
        for top in (0..self.height).step_by(usize::from(ROWS)) {
            let band = ExclusiveRectangle {
                left: 0,
                top,
                right: self.width,
                bottom: top.saturating_add(ROWS).min(self.height),
            };
            rgba.clear();
            convert_to_rgba(
                &self.pixels[usize::from(band.top) * columns..usize::from(band.bottom) * columns],
                &mut rgba,
            );
            write(&band, &rgba);
        }
    }

    /// Replaces the whole frame, for hosts that also receive full frames such as
    /// [`RdpOutputEvent::Image`](crate::rdp::RdpOutputEvent::Image).
    ///
    /// A session keeping the desktop here paints on it directly, so what it had painted before is lost.
    ///
    /// Returns `true` when the frame had no pending dirty area before, as [`Self::update`] does.
    /// The next [`Self::update`] converts its whole image, since the frame no longer mirrors it.
    ///
    /// # Panics
    ///
    /// Panics if `pixels` does not hold exactly `width * height` pixels.
    pub fn replace(&mut self, pixels: Vec<u32>, width: NonZeroU16, height: NonZeroU16) -> bool {
        assert_eq!(
            pixels.len(),
            usize::from(width.get()) * usize::from(height.get()),
            "frame data does not match its size"
        );
        let needs_notification = self.dirty.is_empty();
        self.pixels = pixels;
        self.width = width.get();
        self.height = height.get();
        self.stale = true;
        self.layers.clear();
        self.dirty.clear();
        self.dirty.push(InclusiveRectangle {
            left: 0,
            top: 0,
            right: width.get() - 1,
            bottom: height.get() - 1,
        });
        needs_notification
    }

    /// Makes the next [`Self::update`] convert the whole image: the image it mirrors was
    /// replaced (a new connection, a reactivation) and may no longer match the frame outside
    /// the regions still to come.
    pub fn invalidate(&mut self) {
        self.stale = true;
    }

    /// Adds `elapsed` to the presenting time reported in the session's `session perf` log.
    pub fn record_present(&mut self, elapsed: Duration) {
        self.present_time += elapsed;
    }

    /// Whether the host needs a notification of what was painted directly since the last call.
    pub(crate) fn take_unannounced(&mut self) -> bool {
        core::mem::take(&mut self.unannounced)
    }
}

/// A [`Framebuffer`] shared between the session, which writes it, and the host, which presents it.
#[derive(Clone, Debug, Default)]
pub struct SharedFramebuffer(Arc<Mutex<Framebuffer>>);

impl SharedFramebuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks the frame. Hold the guard only for as long as it takes to copy pixels in or out:
    /// the session waits on it before it can apply the next update.
    pub fn lock(&self) -> MutexGuard<'_, Framebuffer> {
        // A panic while the lock was held can at worst leave some pixels of a region
        // unconverted, which the next update of that region repairs.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the presenting time reported so far, or none of it while someone else has the frame.
    pub(crate) fn take_present_time(&self) -> Duration {
        self.0
            .try_lock()
            .map_or(Duration::ZERO, |mut frame| core::mem::take(&mut frame.present_time))
    }
}

impl DirectFrame for SharedFramebuffer {
    fn invalidate(&mut self) {
        self.lock().invalidate();
    }

    fn paint(&mut self, size: (u16, u16), views: &[OutputView<'_>]) {
        self.lock().paint(size, views);
    }

    fn read(&mut self, size: (u16, u16), write: &mut dyn FnMut(&ExclusiveRectangle, &[u8])) {
        self.lock().read(size, write);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::any::Any;

    use ironrdp_core::encode_vec;
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
    use ironrdp_egfx::pdu::{
        Avc420Region, CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitySet, Codec1Type, Color, CreateSurfacePdu,
        EndFramePdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat as SurfaceFormat, Point, ResetGraphicsPdu,
        SolidFillPdu, StartFramePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu, encode_avc420_bitmap_stream,
    };
    use ironrdp_egfx::picture::PictureSource;
    use ironrdp_graphics::image_processing::PixelFormat;
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_session::composite_graphics_pipeline;

    use super::*;

    fn point(x: u16, y: u16) -> InclusiveRectangle {
        InclusiveRectangle {
            left: x,
            top: y,
            right: x,
            bottom: y,
        }
    }

    // oracle: two distant changes affect just their two pixels and post a single notification.
    #[test]
    fn sparse_updates_keep_distant_pixels_separate() {
        let mut frame = Framebuffer::default();
        let mut rgba = vec![0; 100 * 80 * 4];
        let first = point(0, 0);
        let last = point(99, 79);
        assert!(frame.update(&rgba, 100, 80, &first));
        assert_eq!(frame.take_dirty(), Some(first.union(&last)));
        rgba[..4].copy_from_slice(&[1, 2, 3, 4]);
        rgba[7999 * 4..].copy_from_slice(&[5, 6, 7, 8]);
        assert!(frame.update_regions(&rgba, 100, 80, &[first.clone(), last.clone()]));
        assert!(!frame.update(&rgba, 100, 80, &last));
        assert_eq!(
            frame.take_dirty_regions().collect::<Vec<_>>(),
            [first.clone(), last.clone()]
        );
        assert_eq!(frame.pixels()[0], 0x0001_0203);
        assert_eq!(frame.pixels()[7999], 0x0005_0607);
        assert_eq!(frame.take_dirty(), None);
        assert!(frame.update(&rgba, 100, 80, &last));
        assert!(!frame.update(&rgba, 100, 80, &first));
        assert_eq!(frame.take_dirty(), Some(first.union(&last)));
    }

    // oracle: the host sees all changed pixels even when it falls behind, then
    // exactly the smaller desktop after a resize with a notification outstanding.
    #[test]
    fn pending_damage_stays_bounded_and_clips_on_resize() {
        let mut frame = Framebuffer::default();
        let rgba = vec![5; 128 * 128 * 4];
        assert!(frame.update(&rgba, 128, 128, &point(0, 0)));
        let _ = frame.take_dirty();
        let points = (0..64).map(|i| point((i % 8) * 16, (i / 8) * 16)).collect::<Vec<_>>();
        assert!(frame.update_regions(&rgba, 128, 128, &points));
        let pending = frame.take_dirty_regions().collect::<Vec<_>>();
        assert!(pending.len() <= MAX_REGIONS);
        for pixel in &points {
            assert!(pending.iter().any(|rect| rect.intersect(pixel).is_some()));
        }
        assert!(frame.update(&rgba, 128, 128, &point(125, 125)));
        assert!(!frame.update(&[1; 16], 2, 2, &point(0, 0)));
        assert_eq!(
            frame.take_dirty_regions().collect::<Vec<_>>(),
            [point(0, 0).union(&point(1, 1))]
        );
        assert!(!frame.update(&[1; 16], 2, 2, &point(3, 3)));
        assert_eq!(frame.take_dirty(), None);
    }

    struct Unread;

    impl PictureSource for Unread {
        fn width(&self) -> u16 {
            128
        }

        fn height(&self) -> u16 {
            128
        }

        fn read(&self) -> DecoderResult<Yuv420Frame> {
            panic!("a replaced picture was converted");
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    // oracle: mutant showing the first area of an update converts what the previous picture showed in the others
    #[test]
    fn an_update_of_many_areas_leaves_the_picture_it_replaces_unread() {
        let mut frame = Framebuffer::default();
        let rgba = vec![0; 128 * 128 * 4];
        let areas: Vec<_> = (0..16)
            .map(|at| (at % 4 * 32, at / 4 * 32))
            .map(|(left, top)| InclusiveRectangle {
                left,
                top,
                right: left + 31,
                bottom: top + 31,
            })
            .collect();

        for _ in 0..3 {
            let picture = SharedPicture::from_source(Box::new(Unread));
            let mut pictures = PictureLayers::default();
            pictures.show(
                PictureLayer::new(picture, (0, 0), areas.iter().map(exclusive)),
                |_, _| {},
            );
            frame.update_with_pictures(&rgba, &pictures, 128, 128, &areas);
        }

        assert_eq!(frame.pictures().iter().count(), 1);
    }

    pub(crate) const WIDTH: u16 = 480;
    pub(crate) const HEIGHT: u16 = 320;

    pub(crate) fn area(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    pub(crate) struct Handler;

    impl GraphicsPipelineHandler for Handler {}

    /// Returns a picture different at every pixel.
    pub(crate) struct Pattern;

    impl H264Decoder for Pattern {
        fn decode(&mut self, _: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("only decodes to planes"))
        }

        fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
            let (columns, rows) = (usize::from(WIDTH), usize::from(HEIGHT));
            let mut value = *data.last().expect("a picture");
            let mut plane = |samples| {
                core::iter::repeat_with(|| {
                    value = value.wrapping_mul(5).wrapping_add(17);
                    value
                })
                .take(samples)
                .collect::<Vec<_>>()
            };
            let quarter = columns * rows / 4;
            let (y, u, v) = (plane(columns * rows), plane(quarter), plane(quarter));
            Yuv420Frame::new(WIDTH, HEIGHT, y, columns, u, v, columns / 2)
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    /// A session keeping its desktop in `frame`.
    struct Session {
        gfx: GraphicsPipelineClient,
        image: DecodedImage,
        frame: SharedFramebuffer,
    }

    impl Session {
        fn new(direct: bool) -> Self {
            let frame = SharedFramebuffer::new();
            let mut image = DecodedImage::new(PixelFormat::RgbA32, WIDTH, HEIGHT);
            if direct {
                image = image.with_direct_frame(Box::new(frame.clone()));
            }
            Self {
                gfx: GraphicsPipelineClient::new(Box::new(Handler), Some(Box::new(Pattern)))
                    .with_deferred_pictures(true),
                image,
                frame,
            }
        }

        /// Processes one frame, and returns whether the host needs a notification.
        fn process(&mut self, pdus: &[GfxPdu]) -> bool {
            for message in frame(1, pdus) {
                self.gfx.process(0, &message).expect("accepted");
            }
            let composited = composite_graphics_pipeline(&mut self.gfx, &mut self.image).expect("composites");
            self.frame.lock().update_from(&self.image, &composited.regions)
        }

        fn pixels(&self) -> (u16, u16, Vec<u32>) {
            shown(&self.frame)
        }
    }

    /// The size and pixels a host shows, leaving the pictures of `frame` as they are.
    pub(crate) fn shown(frame: &SharedFramebuffer) -> (u16, u16, Vec<u32>) {
        let frame = frame.lock();
        let mut copy = Framebuffer {
            pixels: frame.pixels.clone(),
            layers: frame.layers.clone(),
            width: frame.width,
            height: frame.height,
            ..Framebuffer::default()
        };
        drop(frame);
        copy.resolve_pictures();
        (copy.width, copy.height, copy.pixels)
    }

    /// The channel messages of a frame.
    pub(crate) fn frame(frame_id: u32, pdus: &[GfxPdu]) -> Vec<Vec<u8>> {
        let timestamp = Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        };
        let start = GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id });
        let end = GfxPdu::EndFrame(EndFramePdu { frame_id });
        core::iter::once(&start)
            .chain(pdus)
            .chain([&end])
            .map(|pdu| wrap_uncompressed(&encode_vec(pdu).expect("encodes")))
            .collect()
    }

    /// Confirms the capabilities and shows a surface on all of the desktop.
    pub(crate) fn setup() -> Vec<GfxPdu> {
        vec![
            GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::empty(),
            })),
            reset(WIDTH, HEIGHT),
            GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 1,
                width: WIDTH,
                height: HEIGHT,
                pixel_format: SurfaceFormat::XRgb,
            }),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: 1,
                output_origin_x: 0,
                output_origin_y: 0,
            }),
        ]
    }

    pub(crate) fn reset(width: u16, height: u16) -> GfxPdu {
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: width.into(),
            height: height.into(),
            monitors: vec![],
        })
    }

    pub(crate) fn fill(shade: u8, rectangle: ExclusiveRectangle) -> GfxPdu {
        GfxPdu::SolidFill(SolidFillPdu {
            surface_id: 1,
            fill_pixel: Color {
                b: shade,
                g: 9,
                r: 200,
                xa: 0,
            },
            rectangles: vec![rectangle],
        })
    }

    pub(crate) fn picture(seed: u8, areas: &[ExclusiveRectangle]) -> GfxPdu {
        let regions: Vec<_> = areas
            .iter()
            .map(|area| Avc420Region::new(area.left, area.top, area.right, area.bottom, 22, 100))
            .collect();
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::Avc420,
            pixel_format: SurfaceFormat::XRgb,
            destination_rectangle: area(0, 0, WIDTH, HEIGHT),
            bitmap_data: encode_avc420_bitmap_stream(&regions, &[0, 0, 0, 1, 0x65, seed]),
        })
    }

    pub(crate) fn scroll() -> GfxPdu {
        GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
            source_surface_id: 1,
            destination_surface_id: 1,
            source_rectangle: area(8, 40, WIDTH - 8, HEIGHT),
            destination_points: vec![Point { x: 8, y: 13 }],
        })
    }

    // oracle: mutant painting directly with other pixels, damage or notifications than through the image
    #[test]
    fn direct_painting_shows_what_the_image_would() {
        let mut sessions = [Session::new(true), Session::new(false)];
        let everything = area(0, 0, WIDTH, HEIGHT);
        let quarters = [
            area(0, 0, 240, 160),
            area(240, 0, WIDTH, 160),
            area(0, 160, 240, HEIGHT),
            area(240, 160, WIDTH, HEIGHT),
        ];
        let frames = [
            [setup(), vec![fill(1, area(3, 5, 100, 200))]].concat(),
            vec![fill(2, area(90, 10, 97, 11)), fill(3, area(400, 300, WIDTH, HEIGHT))],
            vec![picture(4, core::slice::from_ref(&everything))],
            vec![fill(5, area(50, 50, 300, 90)), scroll()],
            vec![picture(6, &quarters)],
            vec![picture(7, &quarters), fill(8, area(200, 100, 280, 220))],
            vec![reset(WIDTH - 80, HEIGHT - 40), fill(9, area(0, 0, 20, 20))],
            vec![picture(10, &quarters)],
        ];

        for (at, pdus) in frames.iter().enumerate() {
            let before = sessions[0].pixels();
            let notified = sessions.each_mut().map(|session| session.process(pdus));
            assert_eq!(notified, [true; 2], "frame {at} had no damage pending");
            let after = sessions.each_ref().map(Session::pixels);
            assert!(after[0] == after[1], "frame {at} differs");
            assert!(sessions[0].image.painted_directly() && !sessions[1].image.painted_directly());

            let damage: Vec<_> = sessions[0].frame.lock().take_dirty_regions().collect();
            let _ = sessions[1].frame.lock().take_dirty();
            let resized = (before.0, before.1) != (after[0].0, after[0].1);
            for at in (0..after[0].2.len()).filter(|&at| resized || before.2[at] != after[0].2[at]) {
                let (x, y) = (at % usize::from(after[0].0), at / usize::from(after[0].0));
                let covers = |rect: &InclusiveRectangle| {
                    (usize::from(rect.left)..=usize::from(rect.right)).contains(&x)
                        && (usize::from(rect.top)..=usize::from(rect.bottom)).contains(&y)
                };
                assert!(damage.iter().any(covers), "pixel {x}, {y} changed without damage");
            }
        }

        // Nothing is announced twice while the host has yet to take the damage.
        assert!(sessions[0].process(&[fill(1, area(0, 0, 9, 9))]));
        assert!(!sessions[0].process(&[fill(2, area(30, 30, 39, 39))]));
    }

    // oracle: mutant panicking or painting out of bounds after a host replaced the frame with one of another size
    #[test]
    fn direct_painting_starts_over_after_the_host_replaced_the_frame() {
        let mut frame = Framebuffer::default();
        frame.paint((4, 3), &[]);
        let _ = frame.replace(vec![1], NonZeroU16::MIN, NonZeroU16::MIN);
        frame.read((4, 3), &mut |_, _| {
            panic!("the image must not take over what the host put there")
        });

        frame.paint((4, 3), &[]);

        assert_eq!((frame.width(), frame.height()), (4, 3));
        assert_eq!(frame.pixels(), [0; 12]);
    }
}
