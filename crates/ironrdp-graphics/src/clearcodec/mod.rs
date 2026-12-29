//! ClearCodec bitmap decoder and encoder (MS-RDPEGFX 2.2.4.1).
//!
//! ClearCodec is a mandatory lossless codec for EGFX that uses three-layer
//! compositing (residual BGR RLE, bands with V-bar caching, subcodecs) to
//! efficiently encode text, UI elements, and icons.

mod glyph_cache;
mod vbar_cache;

pub use self::glyph_cache::{GLYPH_CACHE_SIZE, GlyphCache, GlyphEntry};
pub use self::vbar_cache::{FullVBar, ShortVBar, VBarCache};

/// Glyph cache size as u16 for index arithmetic. GLYPH_CACHE_SIZE=4000 fits in u16.
const GLYPH_CACHE_WRAP: u16 = 4_000;

use ironrdp_core::{DecodeResult, ReadCursor, invalid_field_err};
use ironrdp_pdu::codecs::clearcodec::{
    Band, ClearCodecBitmapStream, CompositePayload, FLAG_GLYPH_INDEX, MAX_BAND_HEIGHT, RgbRunSegment, RlexData,
    SHORT_VBAR_CACHE_SIZE, Subcodec, SubcodecId, VBar, decode_bands_layer, decode_rlex, decode_subcodec_layer,
    encode_residual_layer, visit_residual_layer,
};

const BGR_BYTES: usize = 3;

// Cap allocation to prevent OOM from adversarial dimensions.
// MS-RDPEGFX caps surfaces at 32767x32767; the spec does not
// mandate a separate tile cap. We cap each tile dimension at
// 8192 (supports 8K displays at 7680x4320 plus headroom). The
// per-dimension form rather than a per-pixel-count form is
// important because the original pixel-count cap (8192*8192
// = 67M) accepted degenerate aspect ratios like 63961x771
// (49M pixels, under cap) that allocate ~197MB from a few
// attacker-controlled bytes. Capping each axis directly
// rejects implausible tile shapes regardless of total area.
const MAX_DECODE_DIM: u16 = 8192;

/// ClearCodec decoder maintaining persistent cache state across frames.
pub struct ClearCodecDecoder {
    vbar_cache: VBarCache,
    glyph_cache: GlyphCache,
}

impl ClearCodecDecoder {
    pub fn new() -> Self {
        Self {
            vbar_cache: VBarCache::new(),
            glyph_cache: GlyphCache::new(),
        }
    }

    /// Decode a ClearCodec bitmap stream into BGRA pixel data.
    ///
    /// The output buffer is `width * height * 4` bytes in BGRA format.
    /// The caller is responsible for compositing the result onto the target
    /// surface at the destination rectangle.
    ///
    /// **Alpha contract:** ClearCodec is lossless on the three color channels
    /// (B, G, R) per MS-RDPEGFX 2.2.4.1. The wire format does not transmit
    /// alpha. Every painted pixel is opaque. Pixels untouched by all layers
    /// remain zero-initialized. Callers that need to preserve alpha across
    /// the network must transport it separately.
    pub fn decode(&mut self, data: &[u8], width: u16, height: u16) -> DecodeResult<Vec<u8>> {
        let mut src = ReadCursor::new(data);
        let stream = ClearCodecBitmapStream::decode(&mut src)?;

        // Handle cache reset
        if stream.is_cache_reset() {
            self.vbar_cache.reset();
        }

        // Validate glyph index range per spec: 0..3999 inclusive
        if let Some(idx) = stream.glyph_index {
            if idx >= GLYPH_CACHE_WRAP {
                return Err(invalid_field_err!("glyphIndex", "glyph index out of range 0-3999", in: src));
            }
        }

        let w = usize::from(width);
        let h = usize::from(height);
        // width/height are decode() parameters supplied by the caller, not read from
        // src, so an overflow here has no stream position: the None case decode.rs
        // documents for "an integer conversion".
        let pixel_count = w
            .checked_mul(h)
            .ok_or_else(|| invalid_field_err!("dimensions", "width * height overflow"))?;

        // Handle glyph hit: return cached pixel data
        if stream.is_glyph_hit() {
            let glyph_index = stream
                .glyph_index
                .ok_or_else(|| invalid_field_err!("flags", "GLYPH_HIT without GLYPH_INDEX", in: src))?;
            // A cache-state failure, not a stream-position failure (decode.rs's None
            // case): src has already advanced past the whole bitmap stream by this
            // point, so a position here would just report the end of the header.
            let entry = self
                .glyph_cache
                .get(glyph_index)
                .ok_or_else(|| invalid_field_err!("glyphIndex", "glyph cache miss on hit"))?;
            // MS-RDPEGFX 4.1.1.5 stores a glyph as a dimensionless linear pixel stream, so the
            // destination rectangle supplies the shape and any rectangle of the same area is
            // valid (a glyph cached at 2x8 may be hit as 4x4). Only the pixel count has to
            // agree. Dividing the cached length rather than multiplying `pixel_count` keeps this
            // free of overflow: the per-axis cap below has not been applied yet, so
            // `pixel_count` can still be as large as 65535 * 65535, which times four does not
            // fit a 32-bit usize.
            if entry.pixels.len() / 4 != pixel_count {
                return Err(invalid_field_err!(
                    "glyphIndex",
                    "cached glyph area does not match destination",
                    in: src
                ));
            }
            return Ok(entry.pixels.clone());
        }

        if width > MAX_DECODE_DIM || height > MAX_DECODE_DIM {
            // Same caller-supplied-dimension reasoning as the overflow check above:
            // width/height are decode() parameters, not read from src.
            return Err(invalid_field_err!(
                "dimensions",
                "width or height exceeds 8192-pixel decoder limit"
            ));
        }

        // Decode composite payload
        let mut output = vec![0u8; pixel_count * 4];

        if let Some(ref composite) = stream.composite {
            self.decode_composite(composite, &mut output, width, height)?;
        }

        // Store in glyph cache if applicable (area <= 1024 pixels)
        if stream.flags & FLAG_GLYPH_INDEX != 0 {
            if let Some(glyph_index) = stream.glyph_index {
                if pixel_count <= 1024 {
                    self.glyph_cache.store(
                        glyph_index,
                        GlyphEntry {
                            width,
                            height,
                            pixels: output.clone(),
                        },
                    );
                }
            }
        }

        Ok(output)
    }

    /// Decodes a bitmap stream straight into the RGBA pixels it lands on, without a bitmap of its own.
    ///
    /// `target` gives the pixels from the bitmap's top left corner on, and how many pixels apart its rows start.
    /// It is only called once the whole stream is known to be valid, so an update that fails leaves them alone.
    ///
    /// Returns `false`, having changed nothing, for a stream that [`Self::decode`] has to handle: one that is
    /// invalid or uses the glyph cache, or for which `target` returns `None`.
    pub fn decode_in_place<'t>(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
        target: impl FnOnce() -> Option<(&'t mut [u8], usize)>,
    ) -> DecodeResult<bool> {
        if !(1..=MAX_DECODE_DIM).contains(&width) || !(1..=MAX_DECODE_DIM).contains(&height) {
            return Ok(false);
        }
        let Ok(stream) = ClearCodecBitmapStream::decode(&mut ReadCursor::new(data)) else {
            return Ok(false);
        };
        let Some(composite) = &stream.composite else {
            return Ok(false);
        };
        if stream.glyph_index.is_some() || visit_residual_layer(composite.residual_data, |_| {}).is_err() {
            return Ok(false);
        }
        let Ok(bands) = decode_bands_layer(composite.bands_data) else {
            return Ok(false);
        };
        if !self.columns_fit(&bands, stream.is_cache_reset()) {
            return Ok(false);
        }
        let Some(regions) = Region::decode_all(composite.subcodec_data, width, height) else {
            return Ok(false);
        };
        let Some((pixels, stride)) = target() else {
            return Ok(false);
        };

        if stream.is_cache_reset() {
            self.vbar_cache.reset();
        }
        let pixels = bytemuck::cast_slice_mut(pixels);
        paint_residual::<true>(composite.residual_data, pixels, stride, (width, height))?;
        self.paint_bands::<true>(&bands, pixels, stride, (width, height))?;
        for region in regions {
            region.paint::<true>(pixels, stride);
        }
        Ok(true)
    }

    /// Whether every reference to a cached short column fits its band, as [`Self::resolve_vbar`] requires.
    ///
    /// The lengths of columns that `bands` themselves store are looked up there, as they are not cached yet.
    fn columns_fit(&self, bands: &[Band<'_>], cache_reset: bool) -> bool {
        let cursor = if cache_reset {
            0
        } else {
            usize::from(self.vbar_cache.short_cursor())
        };
        let mut stored = Vec::new();
        for band in bands {
            let band_height = band.y_end - band.y_start + 1;
            for vbar in &band.vbars {
                match vbar {
                    VBar::CacheHit { .. } => {}
                    VBar::ShortCacheMiss(miss) => stored.push(miss.y_off_delta),
                    VBar::ShortCacheHit { index, y_on } => {
                        let slot = (usize::from(*index) + SHORT_VBAR_CACHE_SIZE - cursor) % SHORT_VBAR_CACHE_SIZE;
                        let len = stored.get(slot).copied().or_else(|| {
                            let bar = self.vbar_cache.get_short_vbar(*index)?;
                            Some(bar.pixel_count)
                        });
                        if band_height < u16::from(*y_on) + u16::from(len.unwrap_or(0)) {
                            return false;
                        }
                    }
                }
            }
        }
        // Beyond this the lookup above can find a column that was replaced again.
        stored.len() <= SHORT_VBAR_CACHE_SIZE
    }

    fn decode_composite(
        &mut self,
        composite: &CompositePayload<'_>,
        output: &mut [u8],
        width: u16,
        height: u16,
    ) -> DecodeResult<()> {
        let stride = usize::from(width);
        let pixels = bytemuck::cast_slice_mut(output);
        paint_residual::<false>(composite.residual_data, pixels, stride, (width, height))?;

        // Layer 2: Bands (V-bar cached columns) - composite on top.
        let bands = decode_bands_layer(composite.bands_data)?;
        self.paint_bands::<false>(&bands, pixels, stride, (width, height))?;

        // Layer 3: Subcodecs - composite on top
        if !composite.subcodec_data.is_empty() {
            let subcodecs = decode_subcodec_layer(composite.subcodec_data)?;
            for sub in &subcodecs {
                Region::decode(sub, width, height)?.paint::<false>(pixels, stride);
            }
        }

        Ok(())
    }

    fn paint_bands<const RGBA: bool>(
        &mut self,
        bands: &[Band<'_>],
        pixels: &mut [[u8; 4]],
        stride: usize,
        (width, height): (u16, u16),
    ) -> DecodeResult<()> {
        for band in bands {
            let band_height = band.y_end - band.y_start + 1;
            let background = [band.blue_bkg, band.green_bkg, band.red_bkg];
            let rows = usize::from(band_height.min(height.saturating_sub(band.y_start)));
            for (col_offset, vbar) in band.vbars.iter().enumerate() {
                // Cache cursors track the wire sequence, including clipped columns.
                let column = self.resolve_vbar(vbar, band_height, background)?;
                let x = usize::from(band.x_start) + col_offset;
                if usize::from(width) <= x || rows == 0 {
                    continue;
                }

                let first = usize::from(band.y_start) * stride + x;
                for (dst, bgr) in pixels[first..]
                    .iter_mut()
                    .step_by(stride)
                    .take(rows)
                    .zip(column.chunks_exact(BGR_BYTES))
                {
                    *dst = opaque::<RGBA>(bgr[0], bgr[1], bgr[2]);
                }
            }
        }
        Ok(())
    }

    fn resolve_vbar(&mut self, vbar: &VBar<'_>, band_height: u16, background: [u8; 3]) -> DecodeResult<&[u8]> {
        let (index, y_on) = match vbar {
            VBar::CacheHit { index } => {
                // Match FreeRDP's zero-filled column for an empty full cache slot.
                #[expect(clippy::as_conversions, reason = "u16 fits in usize and From is not const")]
                const BLACK: &[u8] = &[0; MAX_BAND_HEIGHT as usize * BGR_BYTES];
                return Ok(self.vbar_cache.full_column(*index, band_height).unwrap_or(BLACK));
            }
            VBar::ShortCacheHit { index, y_on } => (*index, *y_on),
            VBar::ShortCacheMiss(miss) => {
                let index = self
                    .vbar_cache
                    .store_short_column(miss.y_on, miss.y_off_delta, miss.pixel_data);
                (index, miss.y_on)
            }
        };
        // An empty short slot is a background-only column. The reference
        // supplies a fresh yOn, independent of the position used on insertion.
        let len = self.vbar_cache.get_short_vbar(index).map_or(0, |bar| bar.pixel_count);
        if band_height < u16::from(y_on) + u16::from(len) {
            return Err(invalid_field_err!(
                "shortVBarYOn",
                "y_on + pixel_count exceeds band height"
            ));
        }
        Ok(self
            .vbar_cache
            .expand_short_column(index, y_on, band_height, background))
    }
}

/// A subcodec region that is valid and fits its bitmap, ready to be painted.
struct Region<'a> {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    content: RegionContent<'a>,
}

enum RegionContent<'a> {
    /// BGR
    Raw(&'a [u8]),
    Rlex(RlexData),
    /// BGRA
    NsCodec(Vec<u8>),
}

impl<'a> Region<'a> {
    fn decode(sub: &Subcodec<'a>, bitmap_width: u16, bitmap_height: u16) -> DecodeResult<Self> {
        let x_end = usize::from(sub.x_start) + usize::from(sub.width);
        let y_end = usize::from(sub.y_start) + usize::from(sub.height);
        if x_end > usize::from(bitmap_width) || y_end > usize::from(bitmap_height) {
            return Err(invalid_field_err!("subcodec", "region exceeds surface bounds"));
        }
        let raw_len = usize::from(sub.width)
            .checked_mul(usize::from(sub.height))
            .and_then(|len| len.checked_mul(BGR_BYTES))
            .ok_or_else(|| invalid_field_err!("bitmapDataByteCount", "subcodec dimensions overflow"))?;
        if sub.bitmap_data.len() > raw_len {
            return Err(invalid_field_err!(
                "bitmapDataByteCount",
                "subcodec data exceeds region limit"
            ));
        }

        let content = match sub.codec_id {
            SubcodecId::Raw => {
                if sub.bitmap_data.len() < raw_len {
                    return Err(invalid_field_err!("bitmapData", "raw subcodec data too short"));
                }
                RegionContent::Raw(sub.bitmap_data)
            }
            SubcodecId::Rlex => RegionContent::Rlex(decode_rlex(sub.bitmap_data)?),
            SubcodecId::NsCodec => {
                RegionContent::NsCodec(crate::nscodec::decode(sub.bitmap_data, sub.width, sub.height)?)
            }
        };
        Ok(Self {
            x: sub.x_start,
            y: sub.y_start,
            width: sub.width,
            height: sub.height,
            content,
        })
    }

    /// Decodes every region of a layer before any is painted.
    ///
    /// Returns `None` when one is invalid, or when overlapping regions would together need more memory than the
    /// bitmap they are part of. [`ClearCodecDecoder::decode`] holds one at a time.
    fn decode_all(data: &'a [u8], bitmap_width: u16, bitmap_height: u16) -> Option<Vec<Self>> {
        let subcodecs = decode_subcodec_layer(data).ok()?;
        let mut budget = usize::from(bitmap_width).checked_mul(usize::from(bitmap_height))?;
        // Raw regions are only borrowed. The data of any other is at most a few times larger than its pixels.
        for sub in subcodecs.iter().filter(|sub| sub.codec_id != SubcodecId::Raw) {
            budget = budget.checked_sub(usize::from(sub.width).checked_mul(usize::from(sub.height))?)?;
        }
        subcodecs
            .iter()
            .map(|sub| Self::decode(sub, bitmap_width, bitmap_height).ok())
            .collect()
    }

    /// Paints the region into the bitmap that starts at `pixels`, with rows `stride` pixels apart.
    fn paint<const RGBA: bool>(&self, pixels: &mut [[u8; 4]], stride: usize) {
        let first = usize::from(self.y) * stride + usize::from(self.x);
        let mut rows = Rows::new(&mut pixels[first..], stride, (self.width, self.height));
        let width = usize::from(self.width);
        match &self.content {
            RegionContent::Raw(bgr) => {
                for (row, source) in rows.zip(bgr.chunks_exact(width * BGR_BYTES)) {
                    for (dst, bgr) in row.iter_mut().zip(source.chunks_exact(BGR_BYTES)) {
                        *dst = opaque::<RGBA>(bgr[0], bgr[1], bgr[2]);
                    }
                }
            }
            RegionContent::Rlex(rlex) => {
                let color = |index: u8| {
                    let [blue, green, red] = *rlex.palette.get(usize::from(index))?;
                    Some(opaque::<RGBA>(blue, green, red))
                };
                for segment in &rlex.segments {
                    // Run: repeat start_index color for run_length pixels
                    if let Some(color) = color(segment.start_index) {
                        rows.fill(segment.run_length, color);
                    }
                    // Suite: sequential palette walk from start_index to stop_index
                    for color in (segment.start_index..=segment.stop_index).filter_map(color) {
                        rows.fill(1, color);
                    }
                }
            }
            RegionContent::NsCodec(bgra) => {
                for (row, source) in rows.zip(bgra.chunks_exact(width * 4)) {
                    for (dst, bgra) in row.iter_mut().zip(source.chunks_exact(4)) {
                        *dst = if RGBA {
                            [bgra[2], bgra[1], bgra[0], bgra[3]]
                        } else {
                            [bgra[0], bgra[1], bgra[2], bgra[3]]
                        };
                    }
                }
            }
        }
    }
}

/// The rows of a rectangle inside a larger bitmap, painted from left to right and top to bottom.
struct Rows<'a> {
    rows: core::iter::Take<core::slice::ChunksMut<'a, [u8; 4]>>,
    width: usize,
    /// What [`Self::fill`] has not reached of the row it is on.
    rest: &'a mut [[u8; 4]],
}

impl<'a> Rows<'a> {
    /// `pixels` start at the top left corner, and rows `stride` pixels apart.
    fn new(pixels: &'a mut [[u8; 4]], stride: usize, (width, height): (u16, u16)) -> Self {
        Self {
            rows: pixels.chunks_mut(stride.max(1)).take(usize::from(height)),
            width: usize::from(width),
            rest: &mut [],
        }
    }

    /// Paints the next `count` pixels, or as many as are left.
    fn fill(&mut self, count: u32, color: [u8; 4]) {
        let mut count = usize::try_from(count).unwrap_or(usize::MAX);
        while 0 < count {
            if self.rest.is_empty() {
                let Some(row) = self.next() else {
                    return;
                };
                self.rest = row;
            }
            let painted = count.min(self.rest.len());
            let (run, rest) = core::mem::take(&mut self.rest).split_at_mut(painted);
            run.fill(color);
            count -= painted;
            self.rest = rest;
        }
    }
}

impl<'a> Iterator for Rows<'a> {
    type Item = &'a mut [[u8; 4]];

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(|row| &mut row[..self.width])
    }
}

/// Expands the residual layer over a bitmap, and clears what it leaves out.
///
/// Encoded factors past the last pixel are still validated.
fn paint_residual<const RGBA: bool>(
    data: &[u8],
    pixels: &mut [[u8; 4]],
    stride: usize,
    size: (u16, u16),
) -> DecodeResult<()> {
    let mut rows = Rows::new(pixels, stride, size);
    visit_residual_layer(data, |segment| {
        rows.fill(
            segment.run_length,
            opaque::<RGBA>(segment.blue, segment.green, segment.red),
        );
    })?;
    core::mem::take(&mut rows.rest).fill([0; 4]);
    rows.for_each(|row| row.fill([0; 4]));
    Ok(())
}

fn opaque<const RGBA: bool>(blue: u8, green: u8, red: u8) -> [u8; 4] {
    if RGBA {
        [red, green, blue, 0xFF]
    } else {
        [blue, green, red, 0xFF]
    }
}

impl Default for ClearCodecDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// ClearCodec encoder for server-side bitmap compression.
///
/// Encodes BGRA pixel data into ClearCodec bitmap streams using the residual
/// (BGR RLE) layer. The residual-only strategy gives good compression for
/// solid regions and text without requiring V-bar cache synchronization.
pub struct ClearCodecEncoder {
    seq_number: u8,
    glyph_cache: GlyphCache,
    next_glyph_index: u16,
}

impl ClearCodecEncoder {
    pub fn new() -> Self {
        Self {
            seq_number: 0,
            glyph_cache: GlyphCache::new(),
            next_glyph_index: 0,
        }
    }

    /// Encode BGRA pixel data into a ClearCodec bitmap stream.
    ///
    /// Input: BGRA pixels in row-major order, `width * height * 4` bytes.
    /// Returns the wire-format ClearCodec bitmap stream ready for
    /// `WireToSurface1Pdu.bitmap_data`.
    ///
    /// **Alpha contract:** ClearCodec is lossless on the three color channels
    /// (B, G, R) per MS-RDPEGFX 2.2.4.1. The wire format does not transmit
    /// alpha; this encoder reads only B, G, R from each input pixel and
    /// discards the alpha byte. Callers that need to preserve alpha across
    /// the network must transport it separately.
    pub fn encode(&mut self, bgra: &[u8], width: u16, height: u16) -> Vec<u8> {
        let w = usize::from(width);
        let h = usize::from(height);
        let pixel_count = w.saturating_mul(h);
        let use_glyph = pixel_count <= 1024;

        // Check glyph cache for exact match
        if use_glyph {
            if let Some((hit_index, _)) = self.find_glyph_match(bgra, width, height) {
                return self.encode_glyph_hit(hit_index);
            }
        }

        // Convert BGRA to BGR run segments
        let segments = bgra_to_run_segments(bgra, pixel_count);
        let residual_data = encode_residual_layer(&segments);

        let mut flags = 0u8;
        let glyph_index = if use_glyph {
            flags |= FLAG_GLYPH_INDEX;
            let idx = self.next_glyph_index;
            self.glyph_cache.store(
                idx,
                GlyphEntry {
                    width,
                    height,
                    pixels: bgra.to_vec(),
                },
            );
            self.next_glyph_index = (idx + 1) % GLYPH_CACHE_WRAP;
            Some(idx)
        } else {
            None
        };

        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);

        // Build the wire-format bitmap stream
        let mut out = Vec::with_capacity(2 + 2 + 12 + residual_data.len());
        out.push(flags);
        out.push(seq);

        if let Some(idx) = glyph_index {
            out.extend_from_slice(&idx.to_le_bytes());
        }

        // Composite payload: residual only (bands=0, subcodec=0)
        // ClearCodec tiles are bounded by EGFX surface limits, so residual
        // data for a single tile is always well within u32 range.
        let residual_len = u32::try_from(residual_data.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&residual_len.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // bandsByteCount
        out.extend_from_slice(&0u32.to_le_bytes()); // subcodecByteCount
        out.extend_from_slice(&residual_data);

        out
    }

    /// Encode a cache reset message (FLAG_CACHE_RESET).
    pub fn encode_cache_reset(&mut self) -> Vec<u8> {
        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);
        vec![ironrdp_pdu::codecs::clearcodec::FLAG_CACHE_RESET, seq]
    }

    fn find_glyph_match(&self, bgra: &[u8], width: u16, height: u16) -> Option<(u16, &GlyphEntry)> {
        // Linear scan of recently used glyph indices.
        // For small cache usage this is fine; a hash index could be added later.
        let search_range = GLYPH_CACHE_WRAP;
        for idx in 0..search_range {
            if let Some(entry) = self.glyph_cache.get(idx) {
                if entry.width == width && entry.height == height && entry.pixels == bgra {
                    return Some((idx, entry));
                }
            }
        }
        None
    }

    fn encode_glyph_hit(&mut self, index: u16) -> Vec<u8> {
        let seq = self.seq_number;
        self.seq_number = seq.wrapping_add(1);

        let flags = FLAG_GLYPH_INDEX | ironrdp_pdu::codecs::clearcodec::FLAG_GLYPH_HIT;
        let mut out = Vec::with_capacity(4);
        out.push(flags);
        out.push(seq);
        out.extend_from_slice(&index.to_le_bytes());
        out
    }
}

impl Default for ClearCodecEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert BGRA pixels to BGR run-length segments.
fn bgra_to_run_segments(bgra: &[u8], pixel_count: usize) -> Vec<RgbRunSegment> {
    if pixel_count == 0 {
        return Vec::new();
    }

    // Cap to the number of complete pixels actually present in the input
    let available_pixels = bgra.len() / 4;
    let pixel_count = pixel_count.min(available_pixels);

    let mut segments = Vec::new();
    let mut i = 0;

    while i < pixel_count {
        let offset = i * 4;
        if offset + 2 >= bgra.len() {
            break;
        }

        let blue = bgra[offset];
        let green = bgra[offset + 1];
        let red = bgra[offset + 2];
        // Alpha channel is discarded (ClearCodec is always opaque BGR)

        let mut run_length = 1u32;
        let mut j = i + 1;
        while j < pixel_count {
            let jo = j * 4;
            if jo + 2 >= bgra.len() {
                break;
            }
            if bgra[jo] == blue && bgra[jo + 1] == green && bgra[jo + 2] == red {
                run_length += 1;
                j += 1;
            } else {
                break;
            }
        }

        segments.push(RgbRunSegment {
            blue,
            green,
            red,
            run_length,
        });
        i = j;
    }

    segments
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::codecs::clearcodec::{FLAG_CACHE_RESET, FLAG_GLYPH_HIT};

    use super::*;

    #[test]
    fn clipped_columns_advance_both_caches_and_hits_respect_band_height() {
        // oracle: the second (clipped) column occupies slot 1 of both rings.
        // Its first pixel reappears in the next band. Neither hit may paint the last row.
        let bands = [
            0, 0, 1, 0, 0, 0, 1, 0, 9, 8, 7, 0, 0, 0, 1, 1, 2, 3, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0, 0, 1, 0x80, 0, 0, 0, 0,
            3, 0, 3, 0, 0, 0, 0, 1, 0x40, 0,
        ];
        let mut output = [0; 20];
        ClearCodecDecoder::new()
            .decode_composite(
                &CompositePayload {
                    residual_data: &[],
                    bands_data: &bands,
                    subcodec_data: &[],
                },
                &mut output,
                1,
                5,
            )
            .unwrap();
        assert_eq!(
            output,
            [9, 8, 7, 255, 9, 8, 7, 255, 1, 2, 3, 255, 1, 2, 3, 255, 0, 0, 0, 0]
        );
    }

    #[test]
    fn residual_decoding_still_checks_truncated_factors_after_a_full_run() {
        // oracle: a one-pixel image consumes the first segment, but the next
        // factor is incomplete. The caller must still receive the parse error.
        let mut output = [0; 4];
        let result = ClearCodecDecoder::new().decode_composite(
            &CompositePayload {
                residual_data: &[1, 2, 3, 1, 4, 5, 6, 0xFF],
                bands_data: &[],
                subcodec_data: &[],
            },
            &mut output,
            1,
            1,
        );
        assert!(result.is_err());
    }

    fn make_residual_only_stream(width: u16, height: u16, blue: u8, green: u8, red: u8) -> Vec<u8> {
        let pixel_count = u32::from(width) * u32::from(height);
        let mut data = Vec::new();

        // Flags=0x00 (no glyph, no cache reset), seq=0x00
        data.push(0x00);
        data.push(0x00);

        // Composite payload header
        // Residual: 4 bytes (1 run segment: BGR + short run)
        let run_length = pixel_count;
        let residual = if run_length < 0xFF {
            vec![blue, green, red, u8::try_from(run_length).unwrap()]
        } else if run_length < 0xFFFF {
            let mut v = vec![blue, green, red, 0xFF];
            v.extend_from_slice(&u16::try_from(run_length).unwrap().to_le_bytes());
            v
        } else {
            let mut v = vec![blue, green, red, 0xFF, 0xFF, 0xFF];
            v.extend_from_slice(&run_length.to_le_bytes());
            v
        };
        let residual_len = u32::try_from(residual.len()).unwrap();

        data.extend_from_slice(&residual_len.to_le_bytes()); // residualByteCount
        data.extend_from_slice(&0u32.to_le_bytes()); // bandsByteCount
        data.extend_from_slice(&0u32.to_le_bytes()); // subcodecByteCount
        data.extend_from_slice(&residual);

        data
    }

    #[test]
    fn decode_solid_red_4x4() {
        let mut decoder = ClearCodecDecoder::new();
        let stream = make_residual_only_stream(4, 4, 0x00, 0x00, 0xFF); // red in BGR
        let pixels = decoder.decode(&stream, 4, 4).unwrap();
        assert_eq!(pixels.len(), 4 * 4 * 4);
        // Check first pixel: BGRA
        assert_eq!(pixels[0], 0x00); // B
        assert_eq!(pixels[1], 0x00); // G
        assert_eq!(pixels[2], 0xFF); // R
        assert_eq!(pixels[3], 0xFF); // A
    }

    #[test]
    fn glyph_cache_round_trip() {
        let mut decoder = ClearCodecDecoder::new();

        // First decode: GLYPH_INDEX set, stores in glyph cache
        let mut stream = Vec::new();
        stream.push(FLAG_GLYPH_INDEX); // flags
        stream.push(0x00); // seq
        stream.extend_from_slice(&42u16.to_le_bytes()); // glyph_index = 42
        // Composite with 1-pixel residual (white)
        let residual = [0xFF, 0xFF, 0xFF, 0x01]; // BGR white, run=1
        stream.extend_from_slice(&4u32.to_le_bytes()); // residual bytes
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands bytes
        stream.extend_from_slice(&0u32.to_le_bytes()); // subcodec bytes
        stream.extend_from_slice(&residual);

        let pixels1 = decoder.decode(&stream, 1, 1).unwrap();
        assert_eq!(pixels1.len(), 4);

        // Second decode: GLYPH_HIT - should return cached data
        let mut hit_stream = Vec::new();
        hit_stream.push(FLAG_GLYPH_INDEX | FLAG_GLYPH_HIT); // flags
        hit_stream.push(0x01); // seq = 1
        hit_stream.extend_from_slice(&42u16.to_le_bytes()); // glyph_index = 42

        let pixels2 = decoder.decode(&hit_stream, 1, 1).unwrap();
        assert_eq!(pixels1, pixels2);
    }

    #[test]
    fn raw_subcodec_decode() {
        let mut decoder = ClearCodecDecoder::new();
        let mut stream = Vec::new();
        stream.push(0x00); // flags
        stream.push(0x00); // seq

        // Composite: no residual, no bands, 1 raw subcodec region
        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&2u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(&6u32.to_le_bytes()); // 2 pixels * 3 bytes
        subcodec_data.push(0x00); // SubcodecId::Raw
        subcodec_data.extend_from_slice(&[0x00, 0x00, 0xFF]); // pixel 0: red
        subcodec_data.extend_from_slice(&[0xFF, 0x00, 0x00]); // pixel 1: blue

        let subcodec_len = u32::try_from(subcodec_data.len()).unwrap();
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(&subcodec_len.to_le_bytes()); // subcodec
        stream.extend_from_slice(&subcodec_data);

        let pixels = decoder.decode(&stream, 2, 1).unwrap();
        assert_eq!(pixels.len(), 2 * 4); // 2 pixels * BGRA
        // Pixel 0: red (BGR: 0x00, 0x00, 0xFF)
        assert_eq!(&pixels[0..4], &[0x00, 0x00, 0xFF, 0xFF]);
        // Pixel 1: blue (BGR: 0xFF, 0x00, 0x00)
        assert_eq!(&pixels[4..8], &[0xFF, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn nscodec_subcodec_blits_positioned_region() {
        let mut decoder = ClearCodecDecoder::new();
        let mut nscodec_data = Vec::new();
        nscodec_data.extend_from_slice(&10u32.to_le_bytes()); // Y
        nscodec_data.extend_from_slice(&10u32.to_le_bytes()); // Co
        nscodec_data.extend_from_slice(&7u32.to_le_bytes()); // Cg
        nscodec_data.extend_from_slice(&0u32.to_le_bytes()); // alpha omitted
        nscodec_data.extend_from_slice(&[1, 0, 0, 0]); // CLL=1, no chroma subsampling
        nscodec_data.extend_from_slice(&[100, 100, 8, 80, 80, 4, 80, 80, 80, 80]); // Y RLE
        nscodec_data.extend_from_slice(&[10, 10, 8, 246, 246, 4, 246, 246, 246, 246]); // Co RLE
        nscodec_data.extend_from_slice(&[0, 0, 14, 0, 0, 0, 0]); // Cg RLE

        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&2u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&5u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&4u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(
            &u32::try_from(nscodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        subcodec_data.push(0x01); // SubcodecId::NsCodec
        subcodec_data.extend_from_slice(&nscodec_data);

        let mut stream = vec![0, 0]; // flags, sequence number
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(
            &u32::try_from(subcodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        stream.extend_from_slice(&subcodec_data);

        let pixels = decoder.decode(&stream, 7, 7).unwrap();
        let mut expected = vec![0; 7 * 7 * 4];
        for row in 0..4 {
            let pixel = if row < 2 {
                [90, 100, 110, 0xFF]
            } else {
                [90, 80, 70, 0xFF]
            };
            for col in 0..5 {
                let offset = ((row + 2) * 7 + col + 1) * 4;
                expected[offset..offset + 4].copy_from_slice(&pixel);
            }
        }

        assert_eq!(pixels, expected);
    }

    #[test]
    fn rejects_oversized_subcodec_data() {
        let mut subcodec_data = Vec::new();
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // x_start
        subcodec_data.extend_from_slice(&0u16.to_le_bytes()); // y_start
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // width
        subcodec_data.extend_from_slice(&1u16.to_le_bytes()); // height
        subcodec_data.extend_from_slice(&4u32.to_le_bytes()); // bitmap data exceeds 3 * width * height
        subcodec_data.push(0x01); // SubcodecId::NsCodec
        subcodec_data.extend_from_slice(&[0; 4]);

        let mut stream = vec![0, 0]; // flags, sequence number
        stream.extend_from_slice(&0u32.to_le_bytes()); // residual
        stream.extend_from_slice(&0u32.to_le_bytes()); // bands
        stream.extend_from_slice(
            &u32::try_from(subcodec_data.len())
                .expect("test data length fits")
                .to_le_bytes(),
        );
        stream.extend_from_slice(&subcodec_data);

        assert!(ClearCodecDecoder::new().decode(&stream, 1, 1).is_err());
    }

    #[test]
    fn cache_reset_clears_vbar_cursors() {
        let mut decoder = ClearCodecDecoder::new();
        // Decode something to advance cursors, then reset
        let stream = make_residual_only_stream(1, 1, 0, 0, 0);
        decoder.decode(&stream, 1, 1).unwrap();

        // Cache reset message
        let reset_data = [FLAG_CACHE_RESET, 0x01]; // flags=CACHE_RESET, seq=1
        let _ = decoder.decode(&reset_data, 0, 0); // zero dimensions, but cache reset still processed
    }

    // --- Encoder tests ---

    #[test]
    fn encode_solid_color_round_trip() {
        let mut enc = ClearCodecEncoder::new();
        let mut dec = ClearCodecDecoder::new();

        // 4x4 solid red (BGRA: 0,0,255,255)
        let bgra: Vec<u8> = (0..16).flat_map(|_| [0x00, 0x00, 0xFF, 0xFF]).collect();

        let wire = enc.encode(&bgra, 4, 4);
        let result = dec.decode(&wire, 4, 4).unwrap();

        assert_eq!(result, bgra);
    }

    #[test]
    fn encode_two_color_stripe_round_trip() {
        let mut enc = ClearCodecEncoder::new();
        let mut dec = ClearCodecDecoder::new();

        // 4x1: 2 red + 2 blue pixels
        let mut bgra = Vec::new();
        bgra.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]); // red
        bgra.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]); // red
        bgra.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // blue
        bgra.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // blue

        let wire = enc.encode(&bgra, 4, 1);
        let result = dec.decode(&wire, 4, 1).unwrap();

        assert_eq!(result, bgra);
    }

    #[test]
    fn encode_glyph_cache_hit() {
        let mut encoder = ClearCodecEncoder::new();

        // Small 1x1 pixel (fits glyph cache: area=1 <= 1024)
        let bgra = vec![0xFF, 0x00, 0x00, 0xFF]; // blue

        let first = encoder.encode(&bgra, 1, 1);
        let second = encoder.encode(&bgra, 1, 1);

        // Second encode should be a glyph hit (shorter)
        assert!(
            second.len() < first.len(),
            "glyph hit should be shorter than full encode"
        );

        // Both should decode to the same pixels
        let mut decoder = ClearCodecDecoder::new();
        let p1 = decoder.decode(&first, 1, 1).unwrap();
        let p2 = decoder.decode(&second, 1, 1).unwrap();
        assert_eq!(p1, p2);
        assert_eq!(p1, bgra);
    }

    #[test]
    fn encode_sequence_numbers_increment() {
        let mut encoder = ClearCodecEncoder::new();
        let bgra = vec![0x00, 0x00, 0x00, 0xFF]; // 1x1 black

        let e1 = encoder.encode(&bgra, 1, 1);
        let e2 = encoder.encode(&bgra, 1, 1);

        // Seq numbers are at byte offset 1
        // First frame starts with glyph_index flag + seq=0
        assert_eq!(e1[1], 0x00);
        // Second is glyph hit: seq=1
        assert_eq!(e2[1], 0x01);
    }

    #[test]
    fn encode_cache_reset() {
        let mut encoder = ClearCodecEncoder::new();
        let reset = encoder.encode_cache_reset();

        let mut decoder = ClearCodecDecoder::new();
        let _ = decoder.decode(&reset, 0, 0);
        // Just verifies it doesn't error
    }

    #[test]
    fn bgra_to_run_segments_compresses_runs() {
        // 8 identical pixels should produce 1 segment with run_length=8
        let bgra: Vec<u8> = (0..8).flat_map(|_| [0xAA, 0xBB, 0xCC, 0xFF]).collect();
        let segments = bgra_to_run_segments(&bgra, 8);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].run_length, 8);
        assert_eq!(segments[0].blue, 0xAA);
        assert_eq!(segments[0].green, 0xBB);
        assert_eq!(segments[0].red, 0xCC);
    }

    #[test]
    fn bgra_to_run_segments_unique_pixels() {
        // 3 different pixels produce 3 segments
        let bgra = vec![
            0x01, 0x02, 0x03, 0xFF, // pixel 1
            0x04, 0x05, 0x06, 0xFF, // pixel 2
            0x07, 0x08, 0x09, 0xFF, // pixel 3
        ];
        let segments = bgra_to_run_segments(&bgra, 3);
        assert_eq!(segments.len(), 3);
        for seg in &segments {
            assert_eq!(seg.run_length, 1);
        }
    }
}
