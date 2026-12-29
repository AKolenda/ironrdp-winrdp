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

use crate::avc444::{Avc444Layout, Yuv444Frame, v2_view_width};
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
    Views(Arc<Views>),
}

/// The two pictures an AVC444 one is sent as.
///
/// They are combined as [`Yuv444Frame`] does. A host that combines them itself needs no other picture for that.
pub struct Views {
    main: SharedPicture,
    auxiliary: SharedPicture,
    layout: Avc444Layout,
    size: (u16, u16),
    combined: OnceLock<Yuv444Frame>,
}

impl Views {
    /// The picture with luma and a quarter of the chroma samples.
    pub fn main(&self) -> &SharedPicture {
        &self.main
    }

    /// The picture with the other chroma samples, in the places [`Self::layout`] gives them.
    pub fn auxiliary(&self) -> &SharedPicture {
        &self.auxiliary
    }

    pub fn layout(&self) -> Avc444Layout {
        self.layout
    }

    /// Where the V samples start in the auxiliary picture's luma rows with [`Avc444Layout::V2`], which is after as many
    /// U samples.
    pub fn v2_half_width(&self) -> usize {
        v2_view_width(self.auxiliary.width()) / 2
    }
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

    /// Combines the views of an AVC444 update of `rectangles` on a surface of `size`.
    ///
    /// Returns `None` unless the views hold every sample the rectangles need.
    pub(crate) fn from_views(
        main: Self,
        auxiliary: Self,
        layout: Avc444Layout,
        size: (u16, u16),
        rectangles: &[ExclusiveRectangle],
    ) -> Option<Self> {
        let (width, height) = (usize::from(main.width()), usize::from(main.height()));
        if (main.width(), main.height()) != (auxiliary.width(), auxiliary.height()) {
            return None;
        }
        let holds = |rectangle: &ExclusiveRectangle| {
            // The chroma filter works on whole blocks of two by two pixels.
            let right = usize::from(rectangle.right.min(size.0)).next_multiple_of(2);
            let bottom = usize::from(rectangle.bottom.min(size.1));
            let auxiliary = match layout {
                // Half of each row of macroblocks holds U, and the other half V.
                Avc444Layout::V1 => bottom.next_multiple_of(16) <= height,
                Avc444Layout::V2 => v2_view_width(main.width()) / 2 + right / 2 <= width,
            };
            auxiliary && right <= width && bottom.next_multiple_of(2) <= height
        };
        rectangles.iter().all(holds).then(|| {
            Self(Shared::Views(Arc::new(Views {
                main,
                auxiliary,
                layout,
                size,
                combined: OnceLock::new(),
            })))
        })
    }

    /// The views of an AVC444 picture, which a host has to combine.
    pub fn views(&self) -> Option<&Views> {
        match &self.0 {
            Shared::Views(views) => Some(views),
            Shared::Planes(_) | Shared::Source(_) => None,
        }
    }

    /// Converts a region like [`Yuv420Frame::region_to_rgba_into`].
    fn region_to_rgba_into(&self, region: &ExclusiveRectangle, rgba: &mut Vec<u8>) {
        let Shared::Views(views) = &self.0 else {
            self.planes().region_to_rgba_into(region, rgba);
            return;
        };
        let combined = views.combined.get_or_init(|| {
            let mut combined = Yuv444Frame::new(views.size.0, views.size.1);
            let everything = ExclusiveRectangle {
                left: 0,
                top: 0,
                right: views.size.0,
                bottom: views.size.1,
            };
            let everything = core::slice::from_ref(&everything);
            combined.apply_main_view(views.main.planes(), everything);
            combined.apply_auxiliary_view(views.layout, views.auxiliary.planes(), everything);
            combined
        });
        combined.to_rgba_into(region, rgba);
    }

    pub fn width(&self) -> u16 {
        match &self.0 {
            Shared::Views(views) => views.size.0,
            Shared::Planes(planes) => planes.width(),
            Shared::Source(sourced) => sourced.source.width(),
        }
    }

    pub fn height(&self) -> u16 {
        match &self.0 {
            Shared::Views(views) => views.size.1,
            Shared::Planes(planes) => planes.height(),
            Shared::Source(sourced) => sourced.source.height(),
        }
    }

    /// Where the decoder left the picture, unless its planes are in memory only.
    pub fn source(&self) -> Option<&dyn PictureSource> {
        match &self.0 {
            Shared::Planes(_) | Shared::Views(_) => None,
            Shared::Source(sourced) => Some(sourced.source.as_ref()),
        }
    }

    /// The decoded planes, to be converted like [`Yuv420Frame::to_rgba`] does.
    ///
    /// The first call copies them from [`Self::source`] if there is one. A picture that cannot be read is black.
    /// Those of an AVC444 picture are its main view's, which lack three quarters of its chroma samples.
    pub fn planes(&self) -> &Yuv420Frame {
        match &self.0 {
            Shared::Views(views) => views.main.planes(),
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
        if let Shared::Views(views) = &self.0 {
            return views.main.allocated_bytes() + views.auxiliary.allocated_bytes();
        }
        let (width, height) = (usize::from(self.width()), usize::from(self.height()));
        width * height + 2 * width.div_ceil(2) * height.div_ceil(2)
    }

    /// Whether both are the same picture, rather than two that may look alike.
    pub fn is(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Shared::Planes(a), Shared::Planes(b)) => Arc::ptr_eq(a, b),
            (Shared::Source(a), Shared::Source(b)) => Arc::ptr_eq(a, b),
            (Shared::Views(a), Shared::Views(b)) => Arc::ptr_eq(a, b),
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
            let Some(rectangle) = intersection(&rectangle, &bounds) else {
                continue;
            };
            // UNTESTED: Subtracting disjoint tiles here would allocate for every pair.
            // Check that only the output vector grows here and when merging disjoint tiles in PictureLayers::show.
            let mut overlaps = shown
                .iter()
                .filter(|earlier| intersection(&rectangle, earlier).is_some());
            let Some(first) = overlaps.next() else {
                shown.push(rectangle);
                continue;
            };
            let mut parts: Vec<_> = difference(&rectangle, first).collect();
            for earlier in overlaps {
                parts = parts.iter().flat_map(|r| difference(r, earlier)).collect();
            }
            shown.extend(parts);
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
        self.picture.region_to_rgba_into(&source, rgba);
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
        if let Some(same) = self.0.iter_mut().find(|shown| {
            shown.picture.is(&layer.picture)
                && shown.origin == layer.origin
                && shown.rectangles.len() + layer.rectangles.len() <= MAX_LAYER_RECTANGLES
        }) {
            for rectangle in &layer.rectangles {
                if same.rectangles.iter().any(|r| intersection(r, rectangle).is_some()) {
                    same.rectangles = same.rectangles.iter().flat_map(|r| difference(r, rectangle)).collect();
                }
            }
            same.rectangles.extend(layer.rectangles);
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
