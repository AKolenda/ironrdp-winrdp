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

use ironrdp_pdu::geometry::{InclusiveRectangle, Rectangle as _};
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

fn convert_pixels(source: &[u8], target: &mut [u32]) {
    for (dst, pixel) in target.iter_mut().zip(source.chunks_exact(4)) {
        // Read the whole RGBA word. Its low byte is the unwanted alpha.
        *dst = u32::from_be_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]) >> 8;
    }
}

/// The remote desktop as `0x00RRGGBB` pixels, row-major with a stride of [`Self::width`]:
/// the layout of [`RdpOutputEvent::Image`](crate::rdp::RdpOutputEvent::Image).
#[derive(Debug, Default)]
pub struct Framebuffer {
    pixels: Vec<u32>,
    width: u16,
    height: u16,
    /// Pending damage since the last presentation, bounded by MAX_REGIONS.
    dirty: Damage,
    /// The next update converts the whole image rather than only its region.
    stale: bool,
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

    /// `width * height` pixels in `0x00RRGGBB` form.
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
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
            self.width = width;
            self.height = height;
            self.pixels.resize(usize::from(width) * usize::from(height), 0);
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

        for region in changed {
            let stride = usize::from(width);
            let (left, right) = (usize::from(region.left), usize::from(region.right) + 1);
            let top = usize::from(region.top);
            let end = usize::from(region.bottom) + 1;
            if left == 0 && right == stride {
                convert_pixels(
                    &rgba[top * stride * 4..end * stride * 4],
                    &mut self.pixels[top * stride..end * stride],
                );
            } else {
                for y in top..end {
                    let row = y * stride;
                    convert_pixels(
                        &rgba[(row + left) * 4..(row + right) * 4],
                        &mut self.pixels[row + left..row + right],
                    );
                }
            }
            record_damage(&mut self.dirty, region);
        }
        needs_notification
    }

    /// Replaces the whole frame, for hosts that also receive full frames such as
    /// [`RdpOutputEvent::Image`](crate::rdp::RdpOutputEvent::Image).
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

    pub(crate) fn take_present_time(&mut self) -> Duration {
        core::mem::take(&mut self.present_time)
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
}

#[cfg(test)]
mod tests {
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
}
