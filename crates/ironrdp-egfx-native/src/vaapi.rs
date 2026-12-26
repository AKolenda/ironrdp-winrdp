//! H.264 decoding on the GPU with VA-API.
//!
//! `libva` is opened at run time, so a machine without it, or without a driver for its GPU, only
//! loses this decoder.
//! The structures and constants below are the stable `libva` 2 ABI (`libva.so.2`).

use core::ffi::{CStr, c_char, c_int, c_uint, c_void};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame, YuvMatrix};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};
use ironrdp_egfx::picture::{PictureSource, SharedPicture};
use libloading::Library;
use tracing::{debug, trace};

use crate::h264::{self, MAX_REFERENCES, ParameterSets, Pps, Reference, References, SliceHeader, Sps, Unit};
use crate::nv12;

/// Render nodes Linux creates, starting with the first GPU's.
const RENDER_NODES: core::ops::RangeInclusive<u32> = 128..=135;

const INVALID_ID: u32 = u32::MAX;
const STATUS_SUCCESS: c_int = 0;
const PROFILE_H264_HIGH: c_int = 7;
const ENTRYPOINT_VLD: c_int = 1;
const CONFIG_ATTRIB_RT_FORMAT: c_int = 0;
const RT_FORMAT_YUV420: c_uint = 1;
const PROGRESSIVE: c_int = 1;
const PICTURE_PARAMETERS: c_int = 0;
const SCALING_MATRICES: c_int = 1;
const SLICE_PARAMETERS: c_int = 4;
const SLICE_DATA: c_int = 5;
const PICTURE_INVALID: u32 = 1;
const PICTURE_SHORT_TERM: u32 = 8;
const PICTURE_LONG_TERM: u32 = 16;
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const LSB_FIRST: u32 = 1;
const DRM_PRIME_2: u32 = 0x4000_0000;
const EXPORT_READ_ONLY: u32 = 1;
const EXPORT_SEPARATE_LAYERS: u32 = 4;

/// Pictures that can stay on the GPU while later ones are decoded: the surface, the session's image and the host's frame
/// can each still show a different one, and the GPU can still be drawing a few more. An AVC444 picture is two of these.
const SHARED_SURFACES: usize = 8;

type Display = *mut c_void;

/// `VAPictureH264`
#[repr(C)]
#[derive(Clone, Copy)]
struct Picture {
    surface: u32,
    frame_index: u32,
    flags: u32,
    top_order_count: i32,
    bottom_order_count: i32,
    reserved: [u32; 4],
}

impl Picture {
    const INVALID: Self = Self {
        surface: INVALID_ID,
        frame_index: 0,
        flags: PICTURE_INVALID,
        top_order_count: 0,
        bottom_order_count: 0,
        reserved: [0; 4],
    };

    fn new(reference: &Reference) -> Self {
        Self {
            surface: reference.surface,
            frame_index: reference.long_term.unwrap_or_else(|| u32::from(reference.frame_num)),
            flags: if reference.long_term.is_some() {
                PICTURE_LONG_TERM
            } else {
                PICTURE_SHORT_TERM
            },
            top_order_count: reference.poc.0,
            bottom_order_count: reference.poc.1,
            reserved: [0; 4],
        }
    }
}

/// `VAPictureParameterBufferH264`
#[repr(C)]
struct PictureParameters {
    current: Picture,
    references: [Picture; MAX_REFERENCES],
    width_in_mbs_minus1: u16,
    height_in_mbs_minus1: u16,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    reference_count: u8,
    sequence_fields: u32,
    slice_group_count_minus1: u8,
    slice_group_map_type: u8,
    slice_group_change_rate_minus1: u16,
    initial_qp: i8,
    initial_sp_qp: i8,
    chroma_qp_offset: i8,
    second_chroma_qp_offset: i8,
    picture_fields: u32,
    frame_num: u16,
    reserved: [u32; 8],
}

/// `VAIQMatrixBufferH264`
#[repr(C)]
struct ScalingMatrices {
    lists_4x4: [[u8; 16]; 6],
    lists_8x8: [[u8; 64]; 2],
    reserved: [u32; 4],
}

/// `VASliceParameterBufferH264`
#[repr(C)]
struct SliceParameters {
    data_size: u32,
    data_offset: u32,
    data_flag: u32,
    data_bit_offset: u16,
    first_mb: u16,
    slice_type: u8,
    direct_spatial_prediction: u8,
    active_references_l0_minus1: u8,
    active_references_l1_minus1: u8,
    cabac_init: u8,
    qp_delta: i8,
    disable_deblocking: u8,
    alpha_offset: i8,
    beta_offset: i8,
    list0: [Picture; 32],
    list1: [Picture; 32],
    luma_log2_denominator: u8,
    chroma_log2_denominator: u8,
    list0_weights: Weights,
    list1_weights: Weights,
    reserved: [u32; 4],
}

/// The weights of one reference list, which `libva` declares as separate fields.
#[repr(C)]
#[derive(Clone, Copy)]
struct Weights {
    luma_present: u8,
    luma_weights: [i16; 32],
    luma_offsets: [i16; 32],
    chroma_present: u8,
    chroma_weights: [[i16; 2]; 32],
    chroma_offsets: [[i16; 2]; 32],
}

impl Weights {
    const NONE: Self = Self {
        luma_present: 0,
        luma_weights: [0; 32],
        luma_offsets: [0; 32],
        chroma_present: 0,
        chroma_weights: [[0; 2]; 32],
        chroma_offsets: [[0; 2]; 32],
    };
}

/// `VAImageFormat`
#[repr(C)]
#[derive(Clone, Copy)]
struct ImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    masks: [u32; 4],
    reserved: [u32; 4],
}

impl ImageFormat {
    const NV12: Self = Self {
        fourcc: FOURCC_NV12,
        byte_order: LSB_FIRST,
        bits_per_pixel: 12,
        depth: 0,
        masks: [0; 4],
        reserved: [0; 4],
    };
}

/// `VAImage`
#[repr(C)]
#[derive(Clone, Copy)]
struct Image {
    id: u32,
    format: ImageFormat,
    buffer: u32,
    width: u16,
    height: u16,
    data_size: u32,
    plane_count: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    palette_entries: i32,
    entry_bytes: i32,
    component_order: [i8; 4],
    reserved: [u32; 4],
}

impl Image {
    /// What libva fills in when it creates an image.
    const EMPTY: Self = Self {
        id: INVALID_ID,
        format: ImageFormat::NV12,
        buffer: INVALID_ID,
        width: 0,
        height: 0,
        data_size: 0,
        plane_count: 0,
        pitches: [0; 3],
        offsets: [0; 3],
        palette_entries: 0,
        entry_bytes: 0,
        component_order: [0; 4],
        reserved: [0; 4],
    };
}

/// `VADRMPRIMESurfaceDescriptor`
#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeDescriptor {
    fourcc: u32,
    width: u32,
    height: u32,
    object_count: u32,
    objects: [PrimeObject; 4],
    layer_count: u32,
    layers: [PrimeLayer; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeObject {
    descriptor: c_int,
    size: u32,
    modifier: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PrimeLayer {
    format: u32,
    plane_count: u32,
    objects: [u32; 4],
    offsets: [u32; 4],
    pitches: [u32; 4],
}

impl PrimeDescriptor {
    const EMPTY: Self = Self {
        fourcc: 0,
        width: 0,
        height: 0,
        object_count: 0,
        objects: [PrimeObject {
            descriptor: -1,
            size: 0,
            modifier: 0,
        }; 4],
        layer_count: 0,
        layers: [PrimeLayer {
            format: 0,
            plane_count: 0,
            objects: [0; 4],
            offsets: [0; 4],
            pitches: [0; 4],
        }; 4],
    };
}

/// `VAConfigAttrib`
#[repr(C)]
struct ConfigAttribute {
    kind: c_int,
    value: c_uint,
}

// The sizes the C declarations have, so a mistake above cannot reach a driver.
const _: () = {
    assert!(size_of::<Picture>() == 36);
    assert!(size_of::<PictureParameters>() == 672);
    assert!(core::mem::offset_of!(PictureParameters, sequence_fields) == 620);
    assert!(core::mem::offset_of!(PictureParameters, picture_fields) == 632);
    assert!(size_of::<ScalingMatrices>() == 240);
    assert!(size_of::<SliceParameters>() == 3128);
    assert!(core::mem::offset_of!(SliceParameters, list0) == 28);
    assert!(core::mem::offset_of!(SliceParameters, luma_log2_denominator) == 2332);
    assert!(core::mem::offset_of!(SliceParameters, list1_weights) == 2722);
    assert!(core::mem::offset_of!(SliceParameters, reserved) == 3112);
    assert!(size_of::<ImageFormat>() == 48);
    assert!(size_of::<Image>() == 120);
    assert!(core::mem::offset_of!(Image, offsets) == 80);
    assert!(size_of::<PrimeDescriptor>() == 312);
    assert!(core::mem::offset_of!(PrimeDescriptor, layers) == 84);
};

macro_rules! functions {
    ($($field:ident: $symbol:literal fn($($argument:ty),*) -> $result:ty;)*) => {
        /// The `libva` entry points this decoder calls.
        struct Functions {
            $($field: unsafe extern "C" fn($($argument),*) -> $result,)*
            // INVARIANT: the libraries stay loaded as long as the pointers into them.
            _libraries: [Library; 2],
        }

        impl Functions {
            fn load() -> Result<Self, libloading::Error> {
                // SAFETY: Loading libva runs no initializer with requirements on the caller.
                let core = unsafe { Library::new("libva.so.2") }?;
                // SAFETY: As above.
                let drm = unsafe { Library::new("libva-drm.so.2") }?;
                Ok(Self {
                    $($field: {
                        let library = if $symbol.to_bytes() == b"vaGetDisplayDRM" { &drm } else { &core };
                        // SAFETY: The signature is the one libva 2 declares for this symbol.
                        *unsafe { library.get($symbol.to_bytes_with_nul()) }?
                    },)*
                    _libraries: [core, drm],
                })
            }
        }
    };
}

functions! {
    display: c"vaGetDisplayDRM" fn(c_int) -> Display;
    set_error_callback: c"vaSetErrorCallback" fn(Display, *const c_void, *mut c_void) -> *const c_void;
    set_info_callback: c"vaSetInfoCallback" fn(Display, *const c_void, *mut c_void) -> *const c_void;
    initialize: c"vaInitialize" fn(Display, *mut c_int, *mut c_int) -> c_int;
    terminate: c"vaTerminate" fn(Display) -> c_int;
    vendor: c"vaQueryVendorString" fn(Display) -> *const c_char;
    describe: c"vaErrorStr" fn(c_int) -> *const c_char;
    create_config: c"vaCreateConfig"
        fn(Display, c_int, c_int, *mut ConfigAttribute, c_int, *mut u32) -> c_int;
    destroy_config: c"vaDestroyConfig" fn(Display, u32) -> c_int;
    create_surfaces: c"vaCreateSurfaces"
        fn(Display, c_uint, c_uint, c_uint, *mut u32, c_uint, *mut c_void, c_uint) -> c_int;
    destroy_surfaces: c"vaDestroySurfaces" fn(Display, *mut u32, c_int) -> c_int;
    create_context: c"vaCreateContext"
        fn(Display, u32, c_int, c_int, c_int, *mut u32, c_int, *mut u32) -> c_int;
    destroy_context: c"vaDestroyContext" fn(Display, u32) -> c_int;
    create_buffer: c"vaCreateBuffer"
        fn(Display, u32, c_int, c_uint, c_uint, *mut c_void, *mut u32) -> c_int;
    destroy_buffer: c"vaDestroyBuffer" fn(Display, u32) -> c_int;
    begin_picture: c"vaBeginPicture" fn(Display, u32, u32) -> c_int;
    render_picture: c"vaRenderPicture" fn(Display, u32, *mut u32, c_int) -> c_int;
    end_picture: c"vaEndPicture" fn(Display, u32) -> c_int;
    sync_surface: c"vaSyncSurface" fn(Display, u32) -> c_int;
    create_image: c"vaCreateImage" fn(Display, *mut ImageFormat, c_int, c_int, *mut Image) -> c_int;
    derive_image: c"vaDeriveImage" fn(Display, u32, *mut Image) -> c_int;
    destroy_image: c"vaDestroyImage" fn(Display, u32) -> c_int;
    get_image: c"vaGetImage" fn(Display, u32, c_int, c_int, c_uint, c_uint, u32) -> c_int;
    map_buffer: c"vaMapBuffer" fn(Display, u32, *mut *mut c_void) -> c_int;
    unmap_buffer: c"vaUnmapBuffer" fn(Display, u32) -> c_int;
    export_surface: c"vaExportSurfaceHandle" fn(Display, u32, u32, u32, *mut c_void) -> c_int;
}

/// A GPU that decodes H.264.
struct Gpu {
    va: Functions,
    display: Display,
    config: u32,
    render_node: u32,
    // INVARIANT: open as long as `display`, which uses its descriptor.
    _node: File,
}

// SAFETY: libva and its drivers lock the display for each call, and it is not tied to the thread that opened it.
unsafe impl Send for Gpu {}
// SAFETY: As above, concurrent calls on one display are allowed.
unsafe impl Sync for Gpu {}

impl Gpu {
    /// The GPU, opened once however many surfaces decode H.264.
    fn shared() -> DecoderResult<Arc<Self>> {
        static SHARED: Mutex<Weak<Gpu>> = Mutex::new(Weak::new());
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(gpu) = shared.upgrade() {
            return Ok(gpu);
        }
        let gpu = Arc::new(Self::open()?);
        *shared = Arc::downgrade(&gpu);
        Ok(gpu)
    }

    fn open() -> DecoderResult<Self> {
        let mut failure = DecoderError::msg("no GPU render node");
        for number in RENDER_NODES {
            let path = format!("/dev/dri/renderD{number}");
            let Ok(node) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            // Each attempt loads its own handles, which only counts references after the first.
            let va = Functions::load().map_err(|error| DecoderError::new("VA-API is not installed", error))?;
            match Self::open_node(va, node, number) {
                Ok(gpu) => {
                    // SAFETY: `display` is initialized, and the string lives as long as it does.
                    let vendor = unsafe { (gpu.va.vendor)(gpu.display) };
                    let vendor = if vendor.is_null() {
                        String::new()
                    } else {
                        // SAFETY: libva returns a NUL-terminated string.
                        unsafe { CStr::from_ptr(vendor) }.to_string_lossy().into_owned()
                    };
                    debug!(%path, vendor, "Opened a GPU for H.264 decoding");
                    return Ok(gpu);
                }
                Err(error) => {
                    debug!(%path, %error, "This GPU does not decode H.264");
                    failure = error;
                }
            }
        }
        Err(failure)
    }

    fn open_node(va: Functions, node: File, render_node: u32) -> DecoderResult<Self> {
        // SAFETY: The descriptor is open, and `node` keeps it so for the life of the display.
        let display = unsafe { (va.display)(node.as_raw_fd()) };
        if display.is_null() {
            return Err(DecoderError::msg("VA-API has no display for the render node"));
        }
        // By default libva writes to standard error, which belongs to the application.
        // SAFETY: The display is valid, and no callback is a documented argument.
        unsafe { (va.set_error_callback)(display, ptr::null(), ptr::null_mut()) };
        // SAFETY: As above.
        unsafe { (va.set_info_callback)(display, ptr::null(), ptr::null_mut()) };

        let mut gpu = Self {
            va,
            display,
            config: INVALID_ID,
            render_node,
            _node: node,
        };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: The display is valid, and both versions are writable.
        let status = unsafe { (gpu.va.initialize)(display, &mut major, &mut minor) };
        // Dropping `gpu` terminates the display, which libva requires after a failure too.
        gpu.check("vaInitialize", status)?;

        let mut format = ConfigAttribute {
            kind: CONFIG_ATTRIB_RT_FORMAT,
            value: RT_FORMAT_YUV420,
        };
        let mut config = INVALID_ID;
        // Every stream the parser accepts is within the High profile.
        // SAFETY: The attribute and the identifier outlive the call.
        let status =
            unsafe { (gpu.va.create_config)(display, PROFILE_H264_HIGH, ENTRYPOINT_VLD, &mut format, 1, &mut config) };
        gpu.check("vaCreateConfig", status)?;
        gpu.config = config;
        Ok(gpu)
    }

    fn check(&self, call: &str, status: c_int) -> DecoderResult<()> {
        if status == STATUS_SUCCESS {
            return Ok(());
        }
        // SAFETY: libva returns a static string for any status.
        let description = unsafe { (self.va.describe)(status) };
        let description = if description.is_null() {
            String::new()
        } else {
            // SAFETY: As above, the string is NUL-terminated.
            unsafe { CStr::from_ptr(description) }.to_string_lossy().into_owned()
        };
        Err(DecoderError::msg(format!("{call} failed: {description}")))
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.config != INVALID_ID {
            // SAFETY: The configuration belongs to this display, and no context uses it any more.
            unsafe { (self.va.destroy_config)(self.display, self.config) };
        }
        // SAFETY: Nothing uses the display after this.
        unsafe { (self.va.terminate)(self.display) };
    }
}

/// A picture the GPU has been given to decode, and the part of it to show.
#[derive(Clone, Copy)]
struct Decoded {
    surface: u32,
    crop_origin: (u16, u16),
    shown: (u16, u16),
}

/// Decoded pictures and the decoding context for one picture size.
struct Session {
    gpu: Arc<Gpu>,
    context: u32,
    /// Every picture that can be a reference, one to decode into, one still to be read, and those shared.
    surfaces: Vec<u32>,
    /// One for each surface, which a submitted or shared picture clones for as long as it uses the surface.
    leases: Vec<Arc<()>>,
    /// The surface after the one decoded into last, where the search for the next one starts.
    ///
    /// The GPU waits with writing to a surface for whatever still reads it, so the one unused the longest is best.
    next: AtomicUsize,
    /// Where decoded pictures are copied for the CPU to read, when the driver cannot map them themselves.
    ///
    /// Locked while it is written and read.
    copy: OnceLock<Mutex<Image>>,
    size_in_mbs: (u16, u16),
    max_references: u8,
}

impl Session {
    fn new(gpu: Arc<Gpu>, sps: &Sps) -> DecoderResult<Self> {
        let (width, height) = (u32::from(sps.width_in_mbs) * 16, u32::from(sps.height_in_mbs) * 16);
        let mut session = Self {
            context: INVALID_ID,
            surfaces: Vec::new(),
            leases: Vec::new(),
            next: AtomicUsize::new(0),
            copy: OnceLock::new(),
            size_in_mbs: (sps.width_in_mbs, sps.height_in_mbs),
            max_references: sps.max_references,
            gpu,
        };
        let gpu = &session.gpu;

        let mut surfaces = vec![INVALID_ID; usize::from(sps.max_references.max(1)) + 2 + SHARED_SURFACES];
        let count = u32::try_from(surfaces.len()).map_err(|_| DecoderError::msg("too many H.264 surfaces"))?;
        // SAFETY: `surfaces` has room for `count` identifiers, and no attributes are passed.
        let status = unsafe {
            (gpu.va.create_surfaces)(
                gpu.display,
                RT_FORMAT_YUV420,
                width,
                height,
                surfaces.as_mut_ptr(),
                count,
                ptr::null_mut(),
                0,
            )
        };
        gpu.check("vaCreateSurfaces", status)?;
        session.leases = surfaces.iter().map(|_| Arc::new(())).collect();
        session.surfaces = surfaces;

        let gpu = &session.gpu;
        // SAFETY: The surfaces were just created on this display, and the count matches.
        let status = unsafe {
            (gpu.va.create_context)(
                gpu.display,
                gpu.config,
                signed(width)?,
                signed(height)?,
                PROGRESSIVE,
                session.surfaces.as_mut_ptr(),
                signed(count)?,
                &mut session.context,
            )
        };
        session.gpu.check("vaCreateContext", status)?;

        debug!(width, height, surfaces = count, "Started decoding H.264 on the GPU");
        Ok(session)
    }

    fn fits(&self, sps: &Sps) -> bool {
        self.size_in_mbs == (sps.width_in_mbs, sps.height_in_mbs) && self.max_references == sps.max_references
    }

    /// The surfaces that no reference and no submitted or shared picture uses, starting with the one unused longest.
    fn free_surfaces(&self, references: &References) -> impl Iterator<Item = u32> {
        let next = self.next.load(Ordering::Relaxed);
        let surfaces = self.surfaces.iter().zip(&self.leases);
        surfaces
            .clone()
            .skip(next)
            .chain(surfaces.take(next))
            .filter(|(_, lease)| Arc::strong_count(lease) == 1)
            .map(|(&surface, _)| surface)
            .filter(|&surface| references.pictures().iter().all(|r| r.surface != surface))
    }

    /// Surfaces that shared pictures use.
    fn shared(&self) -> usize {
        self.leases.iter().filter(|lease| 1 < Arc::strong_count(lease)).count()
    }

    /// Waits until the GPU has decoded the picture in `surface`.
    fn finish(&self, surface: u32) -> DecoderResult<()> {
        let gpu = &self.gpu;
        // SAFETY: The surface belongs to this display.
        let status = unsafe { (gpu.va.sync_surface)(gpu.display, surface) };
        gpu.check("vaSyncSurface", status)
    }

    fn decode(
        &self,
        surface: u32,
        picture: &PictureParameters,
        scaling: &ScalingMatrices,
        slices: &[(SliceParameters, &[u8])],
    ) -> DecoderResult<()> {
        let gpu = &self.gpu;
        // The driver reads the buffers until the picture is submitted, and they are freed right after.
        let mut buffers = Buffers {
            session: self,
            ids: Vec::with_capacity(2 + 2 * slices.len()),
        };
        buffers.push(PICTURE_PARAMETERS, core::slice::from_ref(picture))?;
        buffers.push(SCALING_MATRICES, core::slice::from_ref(scaling))?;
        for (parameters, data) in slices {
            buffers.push(SLICE_PARAMETERS, core::slice::from_ref(parameters))?;
            buffers.push(SLICE_DATA, data)?;
        }
        let count = c_int::try_from(buffers.ids.len()).map_err(|_| DecoderError::msg("too many H.264 slices"))?;

        // SAFETY: The context and the surface belong to this display.
        let status = unsafe { (gpu.va.begin_picture)(gpu.display, self.context, surface) };
        gpu.check("vaBeginPicture", status)?;
        // SAFETY: `ids` holds `count` buffers created for this context.
        let rendered = unsafe { (gpu.va.render_picture)(gpu.display, self.context, buffers.ids.as_mut_ptr(), count) };
        // The picture is ended whatever happened, or the next one could not begin.
        // SAFETY: The picture was begun above.
        let ended = unsafe { (gpu.va.end_picture)(gpu.display, self.context) };
        if rendered != STATUS_SUCCESS && ended == STATUS_SUCCESS {
            // The GPU may still be decoding what it was given.
            // SAFETY: The surface belongs to this display.
            unsafe { (gpu.va.sync_surface)(gpu.display, surface) };
        }
        gpu.check("vaRenderPicture", rendered)?;
        gpu.check("vaEndPicture", ended)
    }

    /// Makes the decoded picture readable, and passes its planes to `read`.
    fn read<T>(&self, picture: Decoded, read: impl FnOnce(&nv12::Picture<'_>) -> DecoderResult<T>) -> DecoderResult<T> {
        let gpu = Arc::clone(&self.gpu);
        if let Some(image) = self.derive(picture.surface) {
            return read_derived(&image, picture, read);
        }
        if self.copy.get().is_none() {
            debug!("The driver cannot map H.264 pictures, copying them instead");
            let image = self.create_copy()?;
            if let Err(second) = self.copy.set(Mutex::new(image)) {
                // Another thread was faster.
                let second = second.into_inner().unwrap_or_else(PoisonError::into_inner);
                // SAFETY: The image belongs to this display and is not mapped.
                unsafe { (gpu.va.destroy_image)(gpu.display, second.id) };
            }
        }
        self.finish(picture.surface)?;
        let image = self
            .copy
            .get()
            .ok_or_else(|| DecoderError::msg("no image to copy the H.264 picture into"))?;
        let image = image.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: The image has the size of the surface, which the rectangle covers.
        let status = unsafe {
            (gpu.va.get_image)(
                gpu.display,
                picture.surface,
                0,
                0,
                u32::from(self.size_in_mbs.0) * 16,
                u32::from(self.size_in_mbs.1) * 16,
                image.id,
            )
        };
        gpu.check("vaGetImage", status)?;
        read_image(&gpu, &image, picture, read)
    }

    /// The surface's own memory as an image, which saves the driver a copy.
    ///
    /// Returns `None` when the driver has no layout to map.
    fn derive(&self, surface: u32) -> Option<DerivedImage<'_>> {
        if self.copy.get().is_some() {
            return None;
        }
        let gpu = &*self.gpu;
        let mut image = Image::EMPTY;
        // SAFETY: The surface belongs to this display, and the image is writable.
        let status = unsafe { (gpu.va.derive_image)(gpu.display, surface, &mut image) };
        if status != STATUS_SUCCESS {
            return None;
        }
        let image = DerivedImage { gpu, surface, image };
        (image.image.format.fourcc == FOURCC_NV12).then_some(image)
    }

    fn create_copy(&self) -> DecoderResult<Image> {
        let gpu = &self.gpu;
        let mut format = ImageFormat::NV12;
        let mut image = Image::EMPTY;
        // SAFETY: The format and the image outlive the call.
        let status = unsafe {
            (gpu.va.create_image)(
                gpu.display,
                &mut format,
                c_int::from(self.size_in_mbs.0) * 16,
                c_int::from(self.size_in_mbs.1) * 16,
                &mut image,
            )
        };
        gpu.check("vaCreateImage", status)?;
        Ok(image)
    }
}

/// A surface's own memory as an image, given back once it has been read.
struct DerivedImage<'a> {
    gpu: &'a Gpu,
    surface: u32,
    image: Image,
}

impl Drop for DerivedImage<'_> {
    fn drop(&mut self) {
        // SAFETY: The image was derived on this display and is not mapped any more.
        unsafe { (self.gpu.va.destroy_image)(self.gpu.display, self.image.id) };
    }
}

/// Waits until the GPU has decoded the picture, and passes its planes to `read`.
fn read_derived<T>(
    derived: &DerivedImage<'_>,
    picture: Decoded,
    read: impl FnOnce(&nv12::Picture<'_>) -> DecoderResult<T>,
) -> DecoderResult<T> {
    let gpu = derived.gpu;
    // SAFETY: The surface belongs to this display.
    let status = unsafe { (gpu.va.sync_surface)(gpu.display, derived.surface) };
    gpu.check("vaSyncSurface", status)?;
    read_image(gpu, &derived.image, picture, read)
}

/// Maps `image` and passes the planes of the shown picture to `read`.
fn read_image<T>(
    gpu: &Gpu,
    image: &Image,
    picture: Decoded,
    read: impl FnOnce(&nv12::Picture<'_>) -> DecoderResult<T>,
) -> DecoderResult<T> {
    let mut data = ptr::null_mut();
    // SAFETY: The buffer belongs to the image, and is not mapped yet.
    let status = unsafe { (gpu.va.map_buffer)(gpu.display, image.buffer, &mut data) };
    gpu.check("vaMapBuffer", status)?;
    let result = if data.is_null() {
        Err(DecoderError::msg("vaMapBuffer returned no memory"))
    } else {
        let length = size(image.data_size);
        // SAFETY: The driver mapped `data_size` bytes, which stay mapped and unwritten until
        // `vaUnmapBuffer` below.
        let bytes = unsafe { core::slice::from_raw_parts(data.cast::<u8>().cast_const(), length) };
        nv12::Picture::new(
            bytes,
            (size(image.offsets[0]), size(image.pitches[0])),
            (size(image.offsets[1]), size(image.pitches[1])),
            picture.crop_origin,
            picture.shown,
        )
        .ok_or_else(|| DecoderError::msg("the GPU's picture is smaller than its format"))
        .and_then(|picture| read(&picture))
    };
    // SAFETY: The buffer was mapped above, and `result` borrows nothing from it.
    let status = unsafe { (gpu.va.unmap_buffer)(gpu.display, image.buffer) };
    let result = result?;
    gpu.check("vaUnmapBuffer", status)?;
    Ok(result)
}

impl Drop for Session {
    fn drop(&mut self) {
        let gpu = &self.gpu;
        if let Some(image) = self.copy.get_mut() {
            let image = image.get_mut().unwrap_or_else(PoisonError::into_inner);
            // SAFETY: The image belongs to this display and is not mapped.
            unsafe { (gpu.va.destroy_image)(gpu.display, image.id) };
        }
        if self.context != INVALID_ID {
            // SAFETY: No picture is being decoded in the context.
            unsafe { (gpu.va.destroy_context)(gpu.display, self.context) };
        }
        if let Ok(count) = c_int::try_from(self.surfaces.len())
            && count != 0
        {
            // SAFETY: The surfaces belong to this display, and the context using them is gone.
            unsafe { (gpu.va.destroy_surfaces)(gpu.display, self.surfaces.as_mut_ptr(), count) };
        }
    }
}

/// The parameter and data buffers of one picture.
struct Buffers<'a> {
    session: &'a Session,
    ids: Vec<u32>,
}

impl Buffers<'_> {
    fn push<T>(&mut self, kind: c_int, contents: &[T]) -> DecoderResult<()> {
        let gpu = &self.session.gpu;
        let length = c_uint::try_from(size_of_val(contents)).map_err(|_| DecoderError::msg("H.264 slice too large"))?;
        let mut id = INVALID_ID;
        // SAFETY: libva copies `length` bytes from `contents` during the call, and does not write to them.
        let status = unsafe {
            (gpu.va.create_buffer)(
                gpu.display,
                self.session.context,
                kind,
                length,
                1,
                contents.as_ptr().cast_mut().cast::<c_void>(),
                &mut id,
            )
        };
        gpu.check("vaCreateBuffer", status)?;
        self.ids.push(id);
        Ok(())
    }
}

impl Drop for Buffers<'_> {
    fn drop(&mut self) {
        let gpu = &self.session.gpu;
        for &id in &self.ids {
            // SAFETY: The buffer was created on this display, and its picture has been submitted or given up.
            unsafe { (gpu.va.destroy_buffer)(gpu.display, id) };
        }
    }
}

/// H.264 decoder using the GPU through VA-API.
///
/// It decodes progressive 8-bit 4:2:0 streams of I and P pictures, which is what remote desktop
/// servers send, and returns an error for any other so that another decoder can take over at a key frame.
pub struct VaapiH264Decoder {
    gpu: Arc<Gpu>,
    matrix: YuvMatrix,
    annex_b: Vec<u8>,
    parameter_sets: ParameterSets,
    references: References,
    session: Option<Arc<Session>>,
}

/// Memory of a decoded picture that other GPU interfaces can import.
#[derive(Debug)]
pub struct DmabufPicture {
    /// The memory holding both planes.
    pub memory: OwnedFd,
    /// Its size in bytes.
    pub length: u64,
    /// How the picture is laid out in it, as a Linux DRM format modifier.
    pub modifier: u64,
    /// Width and height the planes are allocated for, which can exceed the picture shown.
    pub size: (u32, u32),
    /// Offset and bytes per row of the luma plane, one byte a pixel.
    pub luma: (u32, u32),
    /// Offset and bytes per row of the chroma plane, a U and a V byte for each four pixels.
    pub chroma: (u32, u32),
}

/// A picture the GPU decoded and still holds.
///
/// It is the [`SharedPicture::source`] of the pictures [`VaapiH264Decoder`] shares.
pub struct VaapiPicture {
    session: Arc<Session>,
    decoded: Decoded,
    _lease: Arc<()>,
}

impl VaapiPicture {
    /// The number of the GPU's render node, as in `/dev/dri/renderD128`.
    pub fn render_node(&self) -> u32 {
        self.session.gpu.render_node
    }

    /// Where the picture starts within its planes, in pixels. Both are even.
    pub fn crop_origin(&self) -> (u16, u16) {
        (self.decoded.crop_origin.0 & !1, self.decoded.crop_origin.1 & !1)
    }

    /// Exports the memory the picture is in. The GPU has finished writing it.
    pub fn export(&self) -> DecoderResult<DmabufPicture> {
        let gpu = &self.session.gpu;
        let mut exported = PrimeDescriptor::EMPTY;
        // SAFETY: The surface belongs to this display, and `exported` is the descriptor this memory type fills in.
        let status = unsafe {
            (gpu.va.export_surface)(
                gpu.display,
                self.decoded.surface,
                DRM_PRIME_2,
                EXPORT_READ_ONLY | EXPORT_SEPARATE_LAYERS,
                (&raw mut exported).cast(),
            )
        };
        gpu.check("vaExportSurfaceHandle", status)?;
        let mut objects = exported.objects.iter().take(size(exported.object_count)).map(|object| {
            // SAFETY: libva hands over ownership of each descriptor it fills in.
            (unsafe { OwnedFd::from_raw_fd(object.descriptor) }, *object)
        });
        let first = objects.next();
        // Any others are closed here.
        let single = objects.count() == 0;
        let [luma, chroma, ..] = exported.layers;
        let expected = single
            && exported.fourcc == FOURCC_NV12
            && exported.layer_count == 2
            && (luma.plane_count, chroma.plane_count) == (1, 1);
        match first {
            Some((memory, object)) if expected => Ok(DmabufPicture {
                memory,
                length: object.size.into(),
                modifier: object.modifier,
                size: (exported.width, exported.height),
                luma: (luma.offsets[0], luma.pitches[0]),
                chroma: (chroma.offsets[0], chroma.pitches[0]),
            }),
            _ => Err(DecoderError::msg("the GPU's picture has an unexpected layout")),
        }
    }
}

impl PictureSource for VaapiPicture {
    fn width(&self) -> u16 {
        self.decoded.shown.0
    }

    fn height(&self) -> u16 {
        self.decoded.shown.1
    }

    fn read(&self) -> DecoderResult<Yuv420Frame> {
        let mut planes = Yuv420Frame::default();
        self.session
            .read(self.decoded, |picture| picture.copy_into(&mut planes))?;
        Ok(planes)
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// A picture submitted to the GPU, which may still be decoding it.
///
/// It keeps the session it is decoded in, which the next picture of the stream can replace.
struct Submitted {
    session: Arc<Session>,
    decoded: Decoded,
    lease: Arc<()>,
    /// Whether the GPU is known to have finished, or waiting for it failed.
    awaited: bool,
}

impl Submitted {
    /// Waits for the picture and passes its planes to `read`.
    fn read<T>(mut self, read: impl FnOnce(&nv12::Picture<'_>) -> DecoderResult<T>) -> DecoderResult<T> {
        let result = self.session.read(self.decoded, read);
        // A read can fail before it waits.
        self.awaited = result.is_ok();
        result
    }

    /// Waits for the picture and keeps it where it is.
    fn share(mut self) -> DecoderResult<SharedPicture> {
        self.awaited = true;
        self.session.finish(self.decoded.surface)?;
        Ok(SharedPicture::from_source(Box::new(VaapiPicture {
            session: Arc::clone(&self.session),
            decoded: self.decoded,
            _lease: Arc::clone(&self.lease),
        })))
    }
}

impl Drop for Submitted {
    /// Waits for a picture that was given up, as its surface is free to decode into after this.
    fn drop(&mut self) {
        if !self.awaited
            && let Err(error) = self.session.finish(self.decoded.surface)
        {
            debug!(%error, "Unable to wait for an H.264 picture that was given up");
        }
    }
}

impl VaapiH264Decoder {
    /// Creates a decoder converting pictures with `matrix`.
    ///
    /// Fails when VA-API is not installed or no GPU decodes H.264.
    pub fn new(matrix: YuvMatrix) -> DecoderResult<Self> {
        Ok(Self {
            gpu: Gpu::shared()?,
            matrix,
            annex_b: Vec::new(),
            parameter_sets: ParameterSets::default(),
            references: References::default(),
            session: None,
        })
    }

    fn decode_with<T>(
        &mut self,
        data: &[u8],
        read: impl FnOnce(&nv12::Picture<'_>) -> DecoderResult<T>,
    ) -> DecoderResult<T> {
        self.submit_picture(data)?.read(read)
    }

    /// Whether `count` more pictures can stay on the GPU.
    ///
    /// INVARIANT: at most `SHARED_SURFACES` are shared, so that every reference and the two views of an update always find
    /// a surface, even if none of the shared ones is ever given back: a GPU that is lost while drawing keeps them.
    fn can_share(&self, count: usize) -> bool {
        self.session
            .as_ref()
            .is_none_or(|session| session.shared() + count <= SHARED_SURFACES)
    }

    /// Gives the GPU two pictures that follow each other, so that it can work on the second while the first is awaited.
    fn submit_pair(&mut self, first: &[u8], second: &[u8]) -> DecoderResult<[Submitted; 2]> {
        // Both are part of the stream even if one fails.
        let first = self.submit_picture(first);
        let second = self.submit_picture(second);
        Ok([first?, second?])
    }

    /// Gives the GPU the picture in `data` to decode, without waiting for it.
    fn submit_picture(&mut self, data: &[u8]) -> DecoderResult<Submitted> {
        let mut annex_b = core::mem::take(&mut self.annex_b);
        let stream = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut annex_b);
            &annex_b
        } else {
            data
        };
        let result = self.submit_stream(stream);
        self.annex_b = annex_b;
        result
    }

    fn submit_stream(&mut self, stream: &[u8]) -> DecoderResult<Submitted> {
        let mut slices = Vec::new();
        for unit in h264::nal_units(stream) {
            if let Unit::Slice(header) = self.parameter_sets.read(unit)? {
                slices.push((header, unit));
            }
        }
        let Some((first, _)) = slices.first() else {
            return Err(DecoderError::msg("no H.264 picture in the update"));
        };
        let same_picture = |header: &SliceHeader| {
            (header.frame_num, header.key_frame, header.reference)
                == (first.frame_num, first.key_frame, first.reference)
        };
        if !(slices.iter().all(|(header, _)| same_picture(header))
            && slices.iter().skip(1).all(|(header, _)| header.first_mb != 0))
        {
            return Err(DecoderError::msg("more than one H.264 picture in the update"));
        }
        let (sps, pps) = self.parameter_sets.active(first)?;

        if self.session.as_ref().is_none_or(|session| !session.fits(sps)) {
            if !first.key_frame {
                return Err(DecoderError::msg("H.264 picture size changed without a key frame"));
            }
            self.session = None;
            self.references.clear();
            self.session = Some(Arc::new(Session::new(Arc::clone(&self.gpu), sps)?));
        }
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| DecoderError::msg("no H.264 decoding session"))?;

        let poc = self.references.begin(sps, first)?;
        let surface = session
            .free_surfaces(&self.references)
            .next()
            .ok_or_else(|| DecoderError::msg("every H.264 surface is in use"))?;
        let index = session
            .surfaces
            .iter()
            .position(|&own| own == surface)
            .unwrap_or_default();
        let lease = session
            .leases
            .get(index)
            .cloned()
            .ok_or_else(|| DecoderError::msg("no such H.264 surface"))?;
        session.next.store(index + 1, Ordering::Relaxed);
        let picture = picture_parameters(sps, pps, first, &self.references, surface, poc);
        let (lists_4x4, lists_8x8) = pps.scaling_lists(sps);
        let scaling = ScalingMatrices {
            lists_4x4,
            lists_8x8,
            reserved: [0; 4],
        };
        let parameters: Vec<_> = slices
            .iter()
            .map(|(header, unit)| Ok((slice_parameters(sps, header, &self.references, unit)?, *unit)))
            .collect::<DecoderResult<_>>()?;
        let decoded = session.decode(surface, &picture, &scaling, &parameters);
        // The numbering goes on even when the GPU failed, as later pictures count this one.
        self.references.finish(sps, first, surface, poc);
        decoded?;
        trace!(
            frame_num = first.frame_num,
            key_frame = first.key_frame,
            slices = slices.len(),
            "Submitted an H.264 picture to the GPU"
        );
        Ok(Submitted {
            session: Arc::clone(session),
            decoded: Decoded {
                surface,
                crop_origin: sps.crop_origin,
                shown: sps.shown,
            },
            lease,
            awaited: false,
        })
    }
}

impl H264Decoder for VaapiH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let matrix = self.matrix;
        self.decode_with(data, |picture| Ok(picture.to_rgba(matrix)))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let mut frame = Yuv420Frame::default();
        self.decode_yuv420_into(data, &mut frame)?;
        Ok(frame)
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        self.decode_with(data, |picture| picture.copy_into(out))
    }

    fn decode_yuv420_pair_into(
        &mut self,
        (first, first_out): (&[u8], &mut Yuv420Frame),
        (second, second_out): (&[u8], &mut Yuv420Frame),
    ) -> DecoderResult<()> {
        let [first, second] = self.submit_pair(first, second)?;
        first.read(|picture| picture.copy_into(first_out))?;
        second.read(|picture| picture.copy_into(second_out))
    }

    fn decode_shared(&mut self, data: &[u8]) -> Option<DecoderResult<SharedPicture>> {
        self.can_share(1).then(|| self.submit_picture(data)?.share())
    }

    fn decode_shared_pair(&mut self, first: &[u8], second: &[u8]) -> Option<DecoderResult<[SharedPicture; 2]>> {
        self.can_share(2).then(|| {
            let [first, second] = self.submit_pair(first, second)?;
            Ok([first.share()?, second.share()?])
        })
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        // The surfaces are kept for a new stream of the same size.
        self.parameter_sets = ParameterSets::default();
        self.references.clear();
    }
}

fn picture_parameters(
    sps: &Sps,
    pps: &Pps,
    slice: &SliceHeader,
    references: &References,
    surface: u32,
    poc: (i32, i32),
) -> PictureParameters {
    let mut current = Picture::new(&Reference {
        surface,
        frame_num: slice.frame_num,
        long_term: None,
        poc,
    });
    if !slice.reference {
        current.flags = 0;
    }
    let mut pictures = [Picture::INVALID; MAX_REFERENCES];
    for (picture, reference) in pictures.iter_mut().zip(references.pictures()) {
        *picture = Picture::new(reference);
    }
    PictureParameters {
        current,
        references: pictures,
        width_in_mbs_minus1: sps.width_in_mbs - 1,
        height_in_mbs_minus1: sps.height_in_mbs - 1,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        reference_count: sps.max_references,
        sequence_fields: 1 // chroma_format_idc
            | (u32::from(sps.gaps_allowed) << 3)
            | (1 << 4) // frame_mbs_only_flag
            | (u32::from(sps.direct_8x8_inference) << 6)
            | (u32::from(31 <= sps.level) << 7) // MinLumaBiPredSize8x8
            | ((sps.log2_max_frame_num - 4) << 8)
            | (sps.poc_type << 12)
            | ((sps.log2_max_poc_lsb - 4) << 14),
        slice_group_count_minus1: 0,
        slice_group_map_type: 0,
        slice_group_change_rate_minus1: 0,
        initial_qp: pps.initial_qp,
        initial_sp_qp: pps.initial_sp_qp,
        chroma_qp_offset: pps.chroma_qp_offset,
        second_chroma_qp_offset: pps.second_chroma_qp_offset,
        picture_fields: u32::from(pps.entropy_coding)
            | (u32::from(pps.weighted_prediction) << 1)
            | (pps.weighted_biprediction << 2)
            | (u32::from(pps.transform_8x8) << 4)
            | (u32::from(pps.constrained_intra) << 6)
            | (u32::from(pps.bottom_poc_present) << 7)
            | (u32::from(pps.deblocking_control) << 8)
            | (u32::from(pps.redundant_pictures) << 9)
            | (u32::from(slice.reference) << 10),
        frame_num: slice.frame_num,
        reserved: [0; 8],
    }
}

fn slice_parameters(
    sps: &Sps,
    slice: &SliceHeader,
    references: &References,
    unit: &[u8],
) -> DecoderResult<SliceParameters> {
    let mut list0 = [Picture::INVALID; 32];
    if !slice.intra {
        let list = references.list(sps, slice);
        // An entry without a picture is only reachable after a loss, where any picture beats none.
        let substitute = list.iter().flatten().next().copied();
        let substitute = substitute.ok_or_else(|| DecoderError::msg("H.264 picture refers to missing pictures"))?;
        for (picture, reference) in list0.iter_mut().zip(list) {
            *picture = Picture::new(&reference.unwrap_or(substitute));
        }
    }
    let mut weights = Weights::NONE;
    let (mut luma_log2_denominator, mut chroma_log2_denominator) = (0, 0);
    if let Some(table) = &slice.weights {
        (luma_log2_denominator, chroma_log2_denominator) = (table.luma_log2_denominator, table.chroma_log2_denominator);
        weights.luma_present = 1;
        weights.chroma_present = 1;
        for (index, weight) in table.weights.iter().enumerate().take(32) {
            (weights.luma_weights[index], weights.luma_offsets[index]) = weight.luma;
            weights.chroma_weights[index] = weight.chroma.map(|(weight, _)| weight);
            weights.chroma_offsets[index] = weight.chroma.map(|(_, offset)| offset);
        }
    }
    Ok(SliceParameters {
        data_size: u32::try_from(unit.len()).map_err(|_| DecoderError::msg("H.264 slice too large"))?,
        data_offset: 0,
        data_flag: 0,
        data_bit_offset: slice.data_bit_offset,
        first_mb: slice.first_mb,
        slice_type: if slice.intra { 2 } else { 0 },
        direct_spatial_prediction: 0,
        active_references_l0_minus1: slice.active_references.saturating_sub(1),
        active_references_l1_minus1: 0,
        cabac_init: slice.cabac_init,
        qp_delta: slice.qp_delta,
        disable_deblocking: slice.disable_deblocking,
        alpha_offset: slice.alpha_offset,
        beta_offset: slice.beta_offset,
        list0,
        list1: [Picture::INVALID; 32],
        luma_log2_denominator,
        chroma_log2_denominator,
        list0_weights: weights,
        list1_weights: Weights::NONE,
        reserved: [0; 4],
    })
}

fn signed(value: u32) -> DecoderResult<c_int> {
    c_int::try_from(value).map_err(|_| DecoderError::msg("H.264 picture too large"))
}

fn size(value: u32) -> usize {
    // Linux targets have at least 32-bit pointers.
    usize::try_from(value).unwrap_or(usize::MAX)
}
