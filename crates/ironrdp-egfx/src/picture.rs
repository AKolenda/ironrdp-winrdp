//! H.264 pictures shown without converting them to RGBA first
//!
//! Converting a full-screen picture and copying its pixels from one buffer to the next costs
//! more than decoding it. A GPU can convert the decoded planes itself, so a client that draws
//! with one asks for them with [`GraphicsPipelineClient::with_deferred_pictures`]. The surfaces
//! and framebuffers a picture passes through then record which of their areas it covers
//! ([`PictureLayers`]) and leave their own pixels there out of date. Overwriting such an area
//! costs nothing, and the picture is converted only when something reads the pixels.
//!
//! [`GraphicsPipelineClient::with_deferred_pictures`]: crate::client::GraphicsPipelineClient::with_deferred_pictures

use core::any::Any;
use core::fmt;
use std::sync::{Arc, OnceLock};

use ironrdp_pdu::geometry::ExclusiveRectangle;
use tracing::warn;

use crate::decode::{DecoderResult, Yuv420Frame};

/// A smaller update is cheaper to convert than to keep a whole picture for.
const MIN_DEFERRED_PIXELS: usize = 128 * 1024;
/// Rectangles one layer may split into before its remains are converted.
const MAX_LAYER_RECTANGLES: usize = 64;

/// Rows converted at once.
const BAND: u16 = 16;

/// A decoded picture shared by the canvases that show it.
///
/// Its planes are in memory, or still where the decoder left them, such as on the GPU. A host that can use those as
/// they are gets them from [`Self::source`].
#[derive(Clone)]
pub struct SharedPicture(Shared);

#[derive(Clone)]
enum Shared {
    Planes(Arc<Yuv420Frame>),
    Source(Arc<Sourced>),
}

struct Sourced {
    source: Box<dyn PictureSource>,
    planes: OnceLock<Yuv420Frame>,
}

/// A decoded picture that stays where the decoder left it until something needs its planes.
///
/// The decoder must not reuse that memory before the source is dropped.
pub trait PictureSource: Send + Sync {
    fn width(&self) -> u16;

    fn height(&self) -> u16;

    /// Copies the planes into memory. Called at most once.
    fn read(&self) -> DecoderResult<Yuv420Frame>;

    /// The concrete source, for a host that knows how to use it.
    fn as_any(&self) -> &dyn Any;
}

impl SharedPicture {
    pub fn new(planes: Arc<Yuv420Frame>) -> Self {
        Self(Shared::Planes(planes))
    }

    pub fn from_source(source: Box<dyn PictureSource>) -> Self {
        Self(Shared::Source(Arc::new(Sourced {
            source,
            planes: OnceLock::new(),
        })))
    }

    pub fn width(&self) -> u16 {
        match &self.0 {
            Shared::Planes(planes) => planes.width(),
            Shared::Source(sourced) => sourced.source.width(),
        }
    }

    pub fn height(&self) -> u16 {
        match &self.0 {
            Shared::Planes(planes) => planes.height(),
            Shared::Source(sourced) => sourced.source.height(),
        }
    }

    /// Where the decoder left the picture, unless its planes are in memory only.
    pub fn source(&self) -> Option<&dyn PictureSource> {
        match &self.0 {
            Shared::Planes(_) => None,
            Shared::Source(sourced) => Some(sourced.source.as_ref()),
        }
    }

    /// The decoded planes, to be converted like [`Yuv420Frame::to_rgba`] does.
    ///
    /// The first call copies them from [`Self::source`] if there is one. A picture that cannot be read is black.
    pub fn planes(&self) -> &Yuv420Frame {
        match &self.0 {
            Shared::Planes(planes) => planes,
            Shared::Source(sourced) => sourced.planes.get_or_init(|| {
                sourced.source.read().unwrap_or_else(|error| {
                    warn!(%error, "Unable to read a decoded picture");
                    let mut black = Yuv420Frame::default();
                    black.refill_rows(
                        sourced.source.width(),
                        sourced.source.height(),
                        |_, luma| luma.fill(0),
                        |_, u, v| {
                            u.fill(128);
                            v.fill(128);
                        },
                    );
                    black
                })
            }),
        }
    }

    /// The bytes its planes take.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let (width, height) = (usize::from(self.width()), usize::from(self.height()));
        width * height + 2 * width.div_ceil(2) * height.div_ceil(2)
    }

    /// Whether both are the same picture, rather than two that may look alike.
    pub fn is(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Shared::Planes(a), Shared::Planes(b)) => Arc::ptr_eq(a, b),
            (Shared::Source(a), Shared::Source(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl fmt::Debug for SharedPicture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedPicture")
            .field("width", &self.width())
            .field("height", &self.height())
            .finish_non_exhaustive()
    }
}

/// Where a canvas shows a [`SharedPicture`].
#[derive(Debug, Clone)]
pub struct PictureLayer {
    picture: SharedPicture,
    /// INVARIANT: every rectangle starts at or after `origin`, ends within the picture placed there, and overlaps none
    /// of the others.
    rectangles: Vec<ExclusiveRectangle>,
    /// Where the picture's top left corner lies on the canvas.
    origin: (u16, u16),
}

impl PictureLayer {
    /// Shows `picture` at `origin` within `rectangles` of a canvas. Their parts outside the picture are left out.
    pub fn new(
        picture: SharedPicture,
        origin: (u16, u16),
        rectangles: impl IntoIterator<Item = ExclusiveRectangle>,
    ) -> Self {
        let bounds = ExclusiveRectangle {
            left: origin.0,
            top: origin.1,
            right: origin.0.saturating_add(picture.width()),
            bottom: origin.1.saturating_add(picture.height()),
        };
        let mut shown: Vec<ExclusiveRectangle> = Vec::new();
        for rectangle in rectangles {
            let Some(mut rectangle) = intersection(&rectangle, &bounds).map(|r| vec![r]) else {
                continue;
            };
            for earlier in &shown {
                rectangle = rectangle.iter().flat_map(|r| difference(r, earlier)).collect();
            }
            shown.append(&mut rectangle);
        }
        Self {
            picture,
            rectangles: shown,
            origin,
        }
    }

    pub fn picture(&self) -> &SharedPicture {
        &self.picture
    }

    /// Where the picture's top left corner lies on the canvas.
    pub fn origin(&self) -> (u16, u16) {
        self.origin
    }

    /// The parts of the canvas showing the picture. They don't overlap.
    pub fn rectangles(&self) -> &[ExclusiveRectangle] {
        &self.rectangles
    }

    /// The layer's parts within `area`, or `None` when there are none.
    pub fn within(&self, area: &ExclusiveRectangle) -> Option<Self> {
        let rectangles: Vec<_> = self.rectangles.iter().filter_map(|r| intersection(r, area)).collect();
        (!rectangles.is_empty()).then(|| Self {
            picture: self.picture.clone(),
            rectangles,
            origin: self.origin,
        })
    }

    /// The same layer on a canvas this one appears on at `offset`, or `None` when it would not fit there.
    pub fn moved(&self, offset: (u16, u16)) -> Option<Self> {
        let rectangles = self
            .rectangles
            .iter()
            .map(|r| {
                Some(ExclusiveRectangle {
                    left: r.left.checked_add(offset.0)?,
                    top: r.top.checked_add(offset.1)?,
                    right: r.right.checked_add(offset.0)?,
                    bottom: r.bottom.checked_add(offset.1)?,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            picture: self.picture.clone(),
            rectangles,
            origin: (
                self.origin.0.checked_add(offset.0)?,
                self.origin.1.checked_add(offset.1)?,
            ),
        })
    }

    /// Converts `area`, which has to lie within one of [`Self::rectangles`], into tightly packed RGBA rows.
    pub fn to_rgba_into(&self, area: &ExclusiveRectangle, rgba: &mut Vec<u8>) {
        let source = ExclusiveRectangle {
            left: area.left.saturating_sub(self.origin.0),
            top: area.top.saturating_sub(self.origin.1),
            right: area.right.saturating_sub(self.origin.0),
            bottom: area.bottom.saturating_sub(self.origin.1),
        };
        self.picture.planes().region_to_rgba_into(&source, rgba);
    }
}

/// The areas of a canvas that show pictures not yet converted into its pixels.
///
/// INVARIANT: the areas of different layers don't overlap.
#[derive(Debug, Clone, Default)]
pub struct PictureLayers(Vec<PictureLayer>);

impl PictureLayers {
    /// Whether an update of `rectangles` is large enough to be worth deferring.
    pub(crate) fn worthwhile(rectangles: &[ExclusiveRectangle]) -> bool {
        MIN_DEFERRED_PIXELS <= rectangles.iter().map(pixels).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &PictureLayer> {
        self.0.iter()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The canvas got new pixels in `area`, so no picture shows there any more.
    pub fn overwrite(&mut self, area: &ExclusiveRectangle) {
        self.0.retain_mut(|layer| {
            if layer.rectangles.iter().any(|r| intersection(r, area).is_some()) {
                layer.rectangles = layer.rectangles.iter().flat_map(|r| difference(r, area)).collect();
            }
            !layer.rectangles.is_empty()
        });
    }

    /// Hands `write` the RGBA pixels of every picture area within `area`, for a canvas about to be read or blended
    /// there.
    pub fn resolve(&mut self, area: &ExclusiveRectangle, mut write: impl FnMut(&ExclusiveRectangle, &[u8])) {
        if self.0.is_empty() {
            return;
        }
        let mut rgba = Vec::new();
        for layer in &self.0 {
            for shown in layer.rectangles.iter().filter_map(|r| intersection(r, area)) {
                // A few rows at a time stay in the processor's cache until they are written.
                for top in (shown.top..shown.bottom).step_by(usize::from(BAND)) {
                    let band = ExclusiveRectangle {
                        top,
                        bottom: top.saturating_add(BAND).min(shown.bottom),
                        ..shown
                    };
                    layer.to_rgba_into(&band, &mut rgba);
                    write(&band, &rgba);
                }
            }
        }
        self.overwrite(area);
    }

    /// Shows `layer` over what is there. `write` gets the pixels an earlier picture still shows beside it, as
    /// [`Self::resolve`] hands them out, so that a canvas doesn't gather pictures.
    pub fn show(&mut self, layer: PictureLayer, mut write: impl FnMut(&ExclusiveRectangle, &[u8])) {
        if layer.rectangles.is_empty() {
            return;
        }
        // The same picture can arrive in several parts.
        if let Some(same) = self.0.iter().position(|shown| {
            shown.picture.is(&layer.picture)
                && shown.origin == layer.origin
                && shown.rectangles.len() + layer.rectangles.len() <= MAX_LAYER_RECTANGLES
        }) {
            for rectangle in &layer.rectangles {
                self.0[same].rectangles = self.0[same]
                    .rectangles
                    .iter()
                    .flat_map(|r| difference(r, rectangle))
                    .collect();
            }
            self.0[same].rectangles.extend(layer.rectangles);
            return;
        }
        for rectangle in &layer.rectangles {
            self.overwrite(rectangle);
        }
        let everything = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: u16::MAX,
            bottom: u16::MAX,
        };
        self.resolve(&everything, &mut write);
        self.0.push(layer);
    }

    /// The parts of `area` no picture covers.
    pub fn uncovered(&self, area: &ExclusiveRectangle) -> Vec<ExclusiveRectangle> {
        let mut rest = vec![area.clone()];
        for covered in self.0.iter().flat_map(|layer| &layer.rectangles) {
            if intersection(covered, area).is_some() {
                rest = rest.iter().flat_map(|r| difference(r, covered)).collect();
            }
        }
        rest
    }
}

fn pixels(area: &ExclusiveRectangle) -> usize {
    usize::from(area.right.saturating_sub(area.left)) * usize::from(area.bottom.saturating_sub(area.top))
}

fn intersection(a: &ExclusiveRectangle, b: &ExclusiveRectangle) -> Option<ExclusiveRectangle> {
    let both = ExclusiveRectangle {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (both.left < both.right && both.top < both.bottom).then_some(both)
}

/// The parts of `area` outside `hole`: above, below, left and right of it.
fn difference(
    area: &ExclusiveRectangle,
    hole: &ExclusiveRectangle,
) -> impl Iterator<Item = ExclusiveRectangle> + use<> {
    let part = |left, top, right, bottom| ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    };
    let empty = part(0, 0, 0, 0);
    let parts = match intersection(area, hole) {
        None => [area.clone(), empty.clone(), empty.clone(), empty],
        Some(hole) => [
            part(area.left, area.top, area.right, hole.top),
            part(area.left, hole.bottom, area.right, area.bottom),
            part(area.left, hole.top, hole.left, hole.bottom),
            part(hole.right, hole.top, area.right, hole.bottom),
        ],
    };
    parts.into_iter().filter(|r| r.left < r.right && r.top < r.bottom)
}
