//! Pictures left unconverted must look exactly like converted ones, whatever happens to them afterwards.

use core::any::Any;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_core::encode_vec;
use ironrdp_dvc::DvcProcessor as _;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::compositor::OutputView;
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesConfirmPdu,
    CapabilitiesV8Flags, CapabilitySet, Codec1Type, Color, CreateSurfacePdu, DeleteSurfacePdu, Encoding, EndFramePdu,
    GfxPdu, MapSurfaceToOutputPdu, MapSurfaceToScaledOutputPdu, PixelFormat, Point, QuantQuality, ResetGraphicsPdu,
    SolidFillPdu, StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu,
    encode_avc420_bitmap_stream,
};
use ironrdp_egfx::picture::{PictureSource, SharedPicture};
use ironrdp_graphics::image_processing::PixelFormat as ImageFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_graphics::zgfx::wrap_uncompressed;
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_session::composite_graphics_pipeline;
use ironrdp_session::image::{DecodedImage, DirectFrame};
use proptest::prelude::*;
use rstest::rstest;

/// Just large enough that an update of most of it is left unconverted.
const WIDTH: u16 = 480;
const HEIGHT: u16 = 368;

struct Handler;

impl GraphicsPipelineHandler for Handler {}

/// Returns a picture made of the byte after the start code, different at every pixel.
struct PatternDecoder;

impl H264Decoder for PatternDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("only decodes to planes"))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let seed = usize::from(*data.last().expect("a picture"));
        let plane = |columns: usize, rows: usize, step: usize| -> Vec<u8> {
            (0..columns * rows)
                .map(|at| {
                    let value = (at % columns) * step + (at / columns) * 7 + seed * 31;
                    value.to_le_bytes()[0]
                })
                .collect()
        };
        let (columns, rows) = (usize::from(WIDTH), usize::from(HEIGHT));
        Yuv420Frame::new(
            WIDTH,
            HEIGHT,
            plane(columns, rows, 3),
            columns,
            plane(columns / 2, rows / 2, 5),
            plane(columns / 2, rows / 2, 11),
            columns / 2,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

fn client(deferred: bool) -> GraphicsPipelineClient {
    GraphicsPipelineClient::new(Box::new(Handler), Some(Box::new(PatternDecoder))).with_deferred_pictures(deferred)
}

fn send(client: &mut GraphicsPipelineClient, pdu: &GfxPdu) {
    let encoded = encode_vec(pdu).expect("encodes");
    client.process(0, &wrap_uncompressed(&encoded)).expect("accepted");
}

fn end_frame(client: &mut GraphicsPipelineClient, frame_id: u32) {
    let timestamp = Timestamp {
        milliseconds: 0,
        seconds: 0,
        minutes: 0,
        hours: 0,
    };
    send(client, &GfxPdu::StartFrame(StartFramePdu { timestamp, frame_id }));
    send(client, &GfxPdu::EndFrame(EndFramePdu { frame_id }));
}

fn picture(surface_id: u16, seed: u8, areas: &[ExclusiveRectangle]) -> GfxPdu {
    let regions: Vec<_> = areas
        .iter()
        .map(|area| Avc420Region::new(area.left, area.top, area.right, area.bottom, 22, 100))
        .collect();
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: area(0, 0, WIDTH, HEIGHT),
        bitmap_data: encode_avc420_bitmap_stream(&regions, &[0, 0, 0, 1, 0x65, seed]),
    })
}

/// An AVC444 update, with the views `encoding` names.
fn avc444(
    surface_id: u16,
    codec_id: Codec1Type,
    encoding: Encoding,
    seed: u8,
    areas: [&[ExclusiveRectangle]; 2],
) -> GfxPdu {
    let data = [[0, 0, 0, 1, 0x65, seed], [0, 0, 0, 1, 0x65, seed.wrapping_add(77)]];
    let view = |index: usize| Avc420BitmapStream {
        rectangles: areas[index].to_vec(),
        quant_qual_vals: areas[index]
            .iter()
            .map(|_| QuantQuality {
                quantization_parameter: 22,
                progressive: false,
                quality: 100,
            })
            .collect(),
        data: &data[index],
    };
    let both = encoding == Encoding::LUMA_AND_CHROMA;
    let stream = Avc444BitmapStream {
        encoding,
        stream1: view(usize::from(encoding == Encoding::CHROMA)),
        stream2: both.then(|| view(1)),
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: area(0, 0, WIDTH, HEIGHT),
        bitmap_data: encode_vec(&stream).expect("encodes"),
    })
}

fn area(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

fn setup(client: &mut GraphicsPipelineClient) {
    let confirm = CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
        flags: CapabilitiesV8Flags::empty(),
    });
    send(client, &GfxPdu::CapabilitiesConfirm(confirm));
    send(
        client,
        &GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: WIDTH.into(),
            height: HEIGHT.into(),
            monitors: vec![],
        }),
    );
    for surface_id in [1, 2] {
        send(client, &create(surface_id));
    }
    send(client, &map(1, 0, 0));
}

fn create(surface_id: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width: WIDTH,
        height: HEIGHT,
        pixel_format: PixelFormat::XRgb,
    })
}

fn map(surface_id: u16, x: u32, y: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: x,
        output_origin_y: y,
    })
}

/// The pixels of an image with its pictures converted, leaving the image itself alone.
fn shown(image: &DecodedImage) -> Vec<u8> {
    let mut pixels = image.data().to_vec();
    let mut rgba = Vec::new();
    for layer in image.pictures().iter() {
        for area in layer.rectangles() {
            layer.to_rgba_into(area, &mut rgba);
            let row_bytes = usize::from(area.right - area.left) * 4;
            for (row, source) in (usize::from(area.top)..).zip(rgba.chunks_exact(row_bytes)) {
                let start = (row * usize::from(image.width()) + usize::from(area.left)) * 4;
                pixels[start..start + row_bytes].copy_from_slice(source);
            }
        }
    }
    pixels
}

#[derive(Debug, Clone)]
enum Step {
    Graphics(GfxPdu),
    EndFrame,
    MovePointer(u16, u16),
    HidePointer,
    Resolve,
}

fn any_area() -> impl Strategy<Value = ExclusiveRectangle> {
    (0..WIDTH, 0..HEIGHT, 1..=WIDTH, 1..=HEIGHT)
        .prop_map(|(left, top, width, height)| area(left, top, (left + width).min(WIDTH), (top + height).min(HEIGHT)))
}

fn any_point() -> impl Strategy<Value = Point> {
    (0..WIDTH, 0..HEIGHT).prop_map(|(x, y)| Point { x, y })
}

fn any_step() -> impl Strategy<Value = Step> {
    let surface = 1u16..=2;
    let nearly_all = (0u16..40, 0u16..40)
        .prop_map(|(x, y)| area(x, y, WIDTH - y, HEIGHT - x))
        .boxed();
    let codec = prop_oneof![Just(Codec1Type::Avc444), Just(Codec1Type::Avc444v2)];
    let views = prop_oneof![
        6 => Just(Encoding::LUMA_AND_CHROMA),
        1 => Just(Encoding::LUMA),
        1 => Just(Encoding::CHROMA),
    ];
    let graphics = prop_oneof![
        4 => (surface.clone(), codec.clone(), any::<u8>(), nearly_all.clone())
            .prop_map(|(id, codec, seed, area)| {
                let areas = [area];
                avc444(id, codec, Encoding::LUMA_AND_CHROMA, seed, [&areas, &areas])
            }),
        2 => (surface.clone(), codec, views, any::<u8>(), any_area(), any_area())
            .prop_map(|(id, codec, encoding, seed, main, auxiliary)| {
                avc444(id, codec, encoding, seed, [&[main], &[auxiliary]])
            }),
        3 => (surface.clone(), any::<u8>(), nearly_all).prop_map(|(id, seed, area)| picture(id, seed, &[area])),
        2 => (surface.clone(), any::<u8>(), prop::collection::vec(any_area(), 1..4))
            .prop_map(|(id, seed, areas)| picture(id, seed, &areas)),
        2 => (surface.clone(), any::<u8>(), any_area()).prop_map(|(surface_id, shade, area)| {
            GfxPdu::SolidFill(SolidFillPdu {
                surface_id,
                fill_pixel: Color { b: shade, g: 9, r: 200, xa: 0 },
                rectangles: vec![area],
            })
        }),
        2 => (surface.clone(), surface.clone(), any_area(), prop::collection::vec(any_point(), 1..3)).prop_map(
            |(source_surface_id, destination_surface_id, source_rectangle, destination_points)| {
                GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                    source_surface_id,
                    destination_surface_id,
                    source_rectangle,
                    destination_points,
                })
            }
        ),
        1 => (surface.clone(), any_area()).prop_map(|(surface_id, source_rectangle)| {
            GfxPdu::SurfaceToCache(SurfaceToCachePdu { surface_id, cache_key: 1, cache_slot: 1, source_rectangle })
        }),
        1 => (surface.clone(), any_point()).prop_map(|(surface_id, point)| {
            GfxPdu::CacheToSurface(CacheToSurfacePdu { cache_slot: 1, surface_id, destination_points: vec![point] })
        }),
        1 => (surface.clone(), 0u32..64, 0u32..64).prop_map(|(id, x, y)| map(id, x, y)),
        1 => surface.clone().prop_map(|surface_id| {
            GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
                surface_id,
                output_origin_x: 0,
                output_origin_y: 0,
                target_width: 240,
                target_height: 184,
            })
        }),
        1 => surface.prop_map(create),
    ];
    prop_oneof![
        8 => graphics.prop_map(Step::Graphics),
        5 => Just(Step::EndFrame),
        1 => (0..WIDTH, 0..HEIGHT).prop_map(|(x, y)| Step::MovePointer(x, y)),
        1 => Just(Step::HidePointer),
        1 => Just(Step::Resolve),
    ]
}

fn pointer() -> Arc<DecodedPointer> {
    Arc::new(DecodedPointer {
        width: 32,
        height: 32,
        hotspot_x: 3,
        hotspot_y: 4,
        bitmap_data: (0..32 * 32u32)
            .flat_map(|at| [40, 40, 40, if at % 3 == 0 { 0 } else { 120 }])
            .collect(),
    })
}

/// The same session twice, with and without deferred pictures.
struct Sessions([(GraphicsPipelineClient, DecodedImage); 2]);

impl Sessions {
    fn new() -> Self {
        Self([true, false].map(|deferred| {
            let mut client = client(deferred);
            setup(&mut client);
            (client, DecodedImage::new(ImageFormat::RgbA32, WIDTH, HEIGHT))
        }))
    }

    fn send(&mut self, pdu: &GfxPdu) {
        for (client, _) in &mut self.0 {
            send(client, pdu);
        }
    }

    /// Completes the frame and returns whether both images and their damage match.
    fn frame(&mut self, frame_id: u32) -> bool {
        for (client, _) in &mut self.0 {
            end_frame(client, frame_id);
        }
        let [deferred, converted] = &mut self.0;
        let deferred_change = composite_graphics_pipeline(&mut deferred.0, &mut deferred.1).expect("composites");
        let converted_change = composite_graphics_pipeline(&mut converted.0, &mut converted.1).expect("composites");
        assert!(converted.1.pictures().is_empty(), "nothing is deferred unasked");
        deferred_change.region == converted_change.region && shown(&deferred.1) == converted.1.data()
    }
}

// oracle: mutant deferral that converts, keeps or drops the wrong part of a picture
proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn deferred_pictures_look_like_converted_ones(steps in prop::collection::vec(any_step(), 1..40)) {
        let mut sessions = Sessions::new();
        for (_, image) in &mut sessions.0 {
            image.update_pointer(pointer()).expect("pointer");
        }
        let mut frame_id = 0;
        for step in steps.into_iter().chain([Step::EndFrame]) {
            match step {
                Step::Graphics(pdu) => sessions.send(&pdu),
                Step::EndFrame => {
                    frame_id += 1;
                    prop_assert!(sessions.frame(frame_id), "frame {frame_id} differs");
                }
                Step::MovePointer(x, y) => {
                    for (_, image) in &mut sessions.0 {
                        image.show_pointer().expect("pointer");
                        image.move_pointer(x, y).expect("pointer");
                    }
                }
                Step::HidePointer => {
                    for (_, image) in &mut sessions.0 {
                        image.hide_pointer().expect("pointer");
                    }
                }
                Step::Resolve => {
                    sessions.0[0].1.resolve_pictures();
                    prop_assert!(sessions.0[0].1.pictures().is_empty());
                    prop_assert_eq!(sessions.0[0].1.data(), sessions.0[1].1.data());
                }
            }
        }
    }
}

// oracle: mutant deferral never taking effect, which the comparison above cannot tell apart
#[test]
fn a_large_picture_reaches_the_image_unconverted() {
    let mut sessions = Sessions::new();
    let everything = area(0, 0, WIDTH, HEIGHT);
    sessions.send(&picture(1, 1, core::slice::from_ref(&everything)));
    assert!(sessions.frame(1));

    let image = &sessions.0[0].1;
    let rectangles: Vec<_> = image.pictures().iter().flat_map(|layer| layer.rectangles()).collect();
    assert_eq!(rectangles, [&everything]);
    assert!(image.data().iter().all(|&byte| byte == 0), "no pixel was written");

    let views = avc444(
        1,
        Codec1Type::Avc444v2,
        Encoding::LUMA_AND_CHROMA,
        5,
        [core::slice::from_ref(&everything); 2],
    );
    sessions.send(&views);
    assert!(sessions.frame(4));
    let shown: Vec<_> = sessions.0[0].1.pictures().iter().collect();
    assert!(shown.len() == 1 && shown[0].picture().views().is_some());

    // The next picture replaces it, and so does deleting its surface and drawing on another.
    sessions.send(&picture(1, 2, &[everything]));
    assert!(sessions.frame(2));
    assert_eq!(sessions.0[0].1.pictures().iter().count(), 1);
    sessions.send(&GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }));
    assert!(sessions.frame(3));
}

// oracle: mutant a small update keeping a whole picture alive
#[test]
fn a_small_update_is_converted_at_once() {
    let mut sessions = Sessions::new();
    sessions.send(&picture(1, 1, &[area(10, 10, 200, 60)]));
    assert!(sessions.frame(1));
    assert!(sessions.0[0].1.pictures().is_empty());
}

// oracle: mutant an update left uncombined that is forgotten while a later one still builds on part of it
#[rstest]
#[case::avc444(Codec1Type::Avc444)]
#[case::avc444v2(Codec1Type::Avc444v2)]
fn a_chroma_update_builds_on_what_an_uncovered_picture_left(#[case] codec: Codec1Type) {
    let mut sessions = Sessions::new();
    let both = |seed, area: &ExclusiveRectangle| {
        avc444(
            1,
            codec,
            Encoding::LUMA_AND_CHROMA,
            seed,
            [core::slice::from_ref(area); 2],
        )
    };
    sessions.send(&both(1, &area(0, 0, WIDTH, HEIGHT)));
    assert!(sessions.frame(1));
    sessions.send(&both(2, &area(32, 32, WIDTH, HEIGHT)));
    assert!(sessions.frame(2));

    // The top left corner still has the luma of the first picture.
    let corner = area(0, 0, 64, 64);
    sessions.send(&avc444(1, codec, Encoding::CHROMA, 3, [&[], &[corner]]));
    assert!(sessions.frame(3));
}

/// Leaves pictures where the decoder has them, and counts those read back.
struct SourceDecoder(Arc<AtomicUsize>);

struct Source {
    planes: Yuv420Frame,
    reads: Arc<AtomicUsize>,
}

impl PictureSource for Source {
    fn width(&self) -> u16 {
        self.planes.width()
    }

    fn height(&self) -> u16 {
        self.planes.height()
    }

    fn read(&self) -> DecoderResult<Yuv420Frame> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.planes.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl H264Decoder for SourceDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        PatternDecoder.decode(data)
    }

    fn decode_shared(&mut self, data: &[u8]) -> Option<DecoderResult<SharedPicture>> {
        Some(PatternDecoder.decode_yuv420(data).map(|planes| {
            SharedPicture::from_source(Box::new(Source {
                planes,
                reads: Arc::clone(&self.0),
            }))
        }))
    }

    fn supports_yuv420(&self) -> bool {
        true
    }
}

// oracle: mutant showing the first area of an update converts what the previous picture showed in the others
#[test]
fn an_update_of_many_areas_leaves_the_picture_it_replaces_unread() {
    let reads = Arc::new(AtomicUsize::new(0));
    let decoder = SourceDecoder(Arc::clone(&reads));
    let mut gfx = GraphicsPipelineClient::new(Box::new(Handler), Some(Box::new(decoder))).with_deferred_pictures(true);
    setup(&mut gfx);
    let mut image = DecodedImage::new(ImageFormat::RgbA32, WIDTH, HEIGHT);
    let (column, row) = (WIDTH / 4, HEIGHT / 4);
    let areas: Vec<_> = (0..16)
        .map(|at| (at % 4 * column, at / 4 * row))
        .map(|(left, top)| area(left, top, left + column, top + row))
        .collect();

    for frame_id in 1..=3 {
        let seed = u8::try_from(frame_id).expect("small");
        send(&mut gfx, &picture(1, seed, &areas));
        end_frame(&mut gfx, frame_id);
        let composited = composite_graphics_pipeline(&mut gfx, &mut image).expect("composites");
        assert_eq!(composited.regions.len(), areas.len());
    }

    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(image.pictures().iter().count(), 1);
}

/// The simplest frame that can take updates directly: every one is converted and copied at once.
#[derive(Clone, Default)]
struct PlainFrame(Arc<Mutex<(Vec<u8>, usize)>>);

impl DirectFrame for PlainFrame {
    fn invalidate(&mut self) {
        self.0.lock().expect("frame").0.clear();
    }

    fn paint(&mut self, size: (u16, u16), views: &[OutputView<'_>]) {
        let mut frame = self.0.lock().expect("frame");
        let (pixels, width) = &mut *frame;
        if pixels.is_empty() {
            *width = usize::from(size.0);
            *pixels = vec![0; *width * usize::from(size.1) * 4];
        }
        for view in views {
            let mut converted = Vec::new();
            let row_bytes = usize::from(view.region.right - view.region.left) * 4;
            let (data, stride) = match &view.picture {
                Some(layer) => {
                    layer.to_rgba_into(&view.region, &mut converted);
                    (converted.as_slice(), row_bytes)
                }
                None => (view.data.as_ref(), view.stride),
            };
            for (row, source) in (usize::from(view.region.top)..).zip(data.chunks(stride)) {
                let start = (row * *width + usize::from(view.region.left)) * 4;
                pixels[start..start + row_bytes].copy_from_slice(&source[..row_bytes]);
            }
        }
    }

    fn read(&mut self, _: (u16, u16), write: &mut dyn FnMut(&ExclusiveRectangle, &[u8])) {
        let frame = self.0.lock().expect("frame");
        let (pixels, width) = &*frame;
        let right = u16::try_from(*width).expect("width");
        for (top, row) in (0..).zip(pixels.chunks((width * 4).max(1))) {
            write(&area(0, top, right, top + 1), row);
        }
    }
}

#[derive(Debug, Clone)]
enum MixedStep {
    Step(Step),
    /// A bitmap update outside the graphics pipeline.
    Bitmap(ExclusiveRectangle, u8),
    Reset(u16, u16),
}

fn any_mixed_step() -> impl Strategy<Value = MixedStep> {
    prop_oneof![
        20 => any_step().prop_map(MixedStep::Step),
        1 => (any_area(), any::<u8>()).prop_map(|(area, shade)| MixedStep::Bitmap(area, shade)),
        2 => prop_oneof![Just((WIDTH, HEIGHT)), Just((WIDTH / 2, HEIGHT)), Just((WIDTH + 32, HEIGHT + 16))]
            .prop_map(|(width, height)| MixedStep::Reset(width, height)),
    ]
}

// oracle: mutant the image losing what a frame has, or the frame missing what the image has
proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn directly_painted_updates_look_like_copied_ones(steps in prop::collection::vec(any_mixed_step(), 1..60)) {
        let frame = PlainFrame::default();
        let image = || DecodedImage::new(ImageFormat::RgbA32, WIDTH, HEIGHT);
        let mut sessions = Sessions([(true, image().with_direct_frame(Box::new(frame.clone()))), (false, image())].map(
            |(deferred, image)| {
                let mut client = client(deferred);
                setup(&mut client);
                (client, image)
            },
        ));
        let mut frame_id = 0;
        for step in steps.into_iter().chain([MixedStep::Step(Step::EndFrame)]) {
            match step {
                MixedStep::Step(Step::Graphics(pdu)) => sessions.send(&pdu),
                MixedStep::Step(Step::EndFrame) => {
                    frame_id += 1;
                    for (client, _) in &mut sessions.0 {
                        end_frame(client, frame_id);
                    }
                    let [direct, copied] = &mut sessions.0;
                    let direct_change = composite_graphics_pipeline(&mut direct.0, &mut direct.1).expect("composites");
                    let copied_change = composite_graphics_pipeline(&mut copied.0, &mut copied.1).expect("composites");
                    prop_assert_eq!(direct_change.region, copied_change.region);
                }
                MixedStep::Step(Step::MovePointer(x, y)) => {
                    for (_, image) in &mut sessions.0 {
                        image.update_pointer(pointer()).expect("pointer");
                        image.move_pointer(x, y).expect("pointer");
                    }
                }
                MixedStep::Step(Step::HidePointer) => {
                    for (_, image) in &mut sessions.0 {
                        image.hide_pointer().expect("pointer");
                    }
                }
                MixedStep::Step(Step::Resolve) => {
                    sessions.0[0].1.resolve_pictures();
                    prop_assert!(!sessions.0[0].1.painted_directly());
                }
                MixedStep::Bitmap(area, shade) => {
                    let target = InclusiveRectangle {
                        left: area.left,
                        top: area.top,
                        right: area.right - 1,
                        bottom: area.bottom - 1,
                    };
                    let pixels = usize::from(area.right - area.left) * usize::from(area.bottom - area.top);
                    for (_, image) in &mut sessions.0 {
                        image.apply_rgba32(&[shade, 7, 9, 255].repeat(pixels), &target, false).expect("applies");
                    }
                }
                MixedStep::Reset(width, height) => {
                    sessions.send(&GfxPdu::ResetGraphics(ResetGraphicsPdu {
                        width: width.into(),
                        height: height.into(),
                        monitors: vec![],
                    }));
                }
            }
            let [(_, direct), (_, copied)] = &sessions.0;
            if direct.painted_directly() {
                let all_zero = |bytes: &[u8]| {
                    const ZERO: [u8; 4096] = [0; 4096];
                    bytes.chunks(ZERO.len()).all(|chunk| chunk == &ZERO[..chunk.len()])
                };
                prop_assert!(all_zero(direct.data()), "the image was written to");
                let frame = frame.0.lock().expect("frame");
                if frame.0.is_empty() {
                    prop_assert!(all_zero(copied.data()), "nothing was painted");
                } else {
                    prop_assert_eq!(&frame.0, copied.data());
                }
            } else {
                prop_assert_eq!(shown(direct), copied.data());
            }
        }
    }
}
