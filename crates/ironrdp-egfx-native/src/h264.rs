//! H.264 headers and reference picture management for stateless decoders.
//!
//! A stateless decoder, such as a GPU's, decodes macroblocks only.
//! The parameter sets, slice headers, picture order counts and reference lists it needs come from here.
//! The section numbers refer to [Rec. ITU-T H.264].
//!
//! Remote desktop encoders send progressive 8-bit 4:2:0 I and P pictures, one per update and in display order.
//! Anything else is reported as an error, so another decoder can take the stream.
//!
//! [Rec. ITU-T H.264]: https://www.itu.int/rec/T-REC-H.264

use core::cmp::Reverse;
use core::iter;

use ironrdp_egfx::decode::{DecoderError, DecoderResult};

/// Largest coded picture side accepted, in macroblocks.
const MAX_SIDE_IN_MBS: u32 = 512;
/// Largest `max_num_ref_frames` (7.4.2.1.1).
pub(crate) const MAX_REFERENCES: usize = 16;
/// Largest `num_ref_idx_l0_active_minus1 + 1` of a frame (7.4.2.2).
const MAX_ACTIVE_REFERENCES: u32 = 32;
/// Longest slice header read, in bytes without emulation prevention.
///
/// 32 weighted references and a full list of marking operations stay below this.
const MAX_SLICE_HEADER: usize = 2048;

const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const ZIGZAG_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54,
    47, 55, 62, 63,
];

// Tables 7-3 and 7-4, in zig-zag order.
const DEFAULT_4X4_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
const DEFAULT_4X4_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25, 25, 25, 27,
    27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33, 33, 33, 36, 36, 36, 36,
    38, 38, 38, 40, 40, 42,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 24,
    24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 30, 30, 30, 30,
    32, 32, 32, 33, 33, 35,
];

fn truncated() -> DecoderError {
    DecoderError::msg("truncated H.264 header")
}

/// Splits an Annex B byte stream into NAL units, without their start codes and trailing zeros.
pub(crate) fn nal_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = after_start_code(stream);
    iter::from_fn(move || {
        let unit = rest?;
        let end = unit
            .windows(3)
            .position(|window| matches!(window, [0, 0, 0 | 1]))
            .unwrap_or(unit.len());
        let (unit, tail) = unit.split_at(end);
        rest = after_start_code(tail);
        Some(unit)
    })
    .filter(|unit| !unit.is_empty())
}

fn after_start_code(stream: &[u8]) -> Option<&[u8]> {
    let start = stream.windows(3).position(|window| window == [0, 0, 1])?;
    stream.get(start + 3..)
}

/// Copies up to `limit` bytes of a NAL unit without its emulation prevention bytes (7.4.1).
fn without_emulation_prevention(unit: &[u8], limit: usize) -> Vec<u8> {
    let mut zeros = 0;
    let mut payload = Vec::with_capacity(unit.len().min(limit));
    for &byte in unit {
        if payload.len() == limit {
            break;
        }
        if 2 <= zeros && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        payload.push(byte);
    }
    payload
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl BitReader<'_> {
    fn flag(&mut self) -> DecoderResult<bool> {
        let byte = self.data.get(self.position / 8).ok_or_else(truncated)?;
        let bit = (byte >> (7 - self.position % 8)) & 1;
        self.position += 1;
        Ok(bit == 1)
    }

    /// u(n)
    fn bits(&mut self, count: u32) -> DecoderResult<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.flag()?);
        }
        Ok(value)
    }

    /// ue(v) (9.1)
    fn unsigned(&mut self) -> DecoderResult<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros == 32 {
                return Err(DecoderError::msg("H.264 header value out of range"));
            }
        }
        Ok((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    /// ue(v) at most `max`
    fn unsigned_up_to(&mut self, max: u32) -> DecoderResult<u32> {
        let value = self.unsigned()?;
        if value <= max {
            Ok(value)
        } else {
            Err(DecoderError::msg("H.264 header value out of range"))
        }
    }

    /// se(v) (9.1.1)
    fn signed(&mut self) -> DecoderResult<i32> {
        let code = i64::from(self.unsigned()?);
        let value = if code % 2 == 1 { (code + 1) / 2 } else { -(code / 2) };
        i32::try_from(value).map_err(|_| DecoderError::msg("H.264 header value out of range"))
    }

    /// se(v) that fits the driver's field
    fn signed_as<T: TryFrom<i32>>(&mut self) -> DecoderResult<T> {
        T::try_from(self.signed()?).map_err(|_| DecoderError::msg("H.264 header value out of range"))
    }

    /// more_rbsp_data() (7.2)
    fn more_data(&self) -> bool {
        let Some(last) = self.data.iter().rposition(|&byte| byte != 0) else {
            return false;
        };
        let trailing = usize::try_from(self.data[last].trailing_zeros()).unwrap_or(0);
        self.position < last * 8 + 7 - trailing
    }
}

/// A scaling list as transmitted (7.3.2.1.1.1), in zig-zag order.
#[derive(Clone, Copy)]
enum ScalingList<const N: usize> {
    /// Not transmitted, so a fall-back rule applies.
    Absent,
    /// The default list was signalled.
    Default,
    Explicit([u8; N]),
}

impl<const N: usize> ScalingList<N> {
    fn parse(reader: &mut BitReader<'_>) -> DecoderResult<Self> {
        if !reader.flag()? {
            return Ok(Self::Absent);
        }
        let mut list = [0; N];
        let (mut previous, mut next) = (8u8, 8u8);
        for (index, entry) in list.iter_mut().enumerate() {
            if next != 0 {
                // The sum is taken modulo 256 (7.4.2.1.1.1).
                let [delta, ..] = reader.signed()?.to_le_bytes();
                next = previous.wrapping_add(delta);
                if index == 0 && next == 0 {
                    return Ok(Self::Default);
                }
            }
            if next != 0 {
                previous = next;
            }
            *entry = previous;
        }
        Ok(Self::Explicit(list))
    }

    fn resolve(self, default: [u8; N], fallback: [u8; N]) -> [u8; N] {
        match self {
            Self::Absent => fallback,
            Self::Default => default,
            Self::Explicit(list) => list,
        }
    }
}

#[derive(Clone, Copy)]
struct TransmittedScaling {
    lists_4x4: [ScalingList<16>; 6],
    lists_8x8: [ScalingList<64>; 2],
}

impl TransmittedScaling {
    fn parse(reader: &mut BitReader<'_>, with_8x8: bool) -> DecoderResult<Self> {
        let mut scaling = Self {
            lists_4x4: [ScalingList::Absent; 6],
            lists_8x8: [ScalingList::Absent; 2],
        };
        for list in &mut scaling.lists_4x4 {
            *list = ScalingList::parse(reader)?;
        }
        if with_8x8 {
            for list in &mut scaling.lists_8x8 {
                *list = ScalingList::parse(reader)?;
            }
        }
        Ok(scaling)
    }

    /// Applies the fall-back rules of table 7-2, where `base` serves the first list of each kind.
    fn resolve(&self, base: &Scaling) -> Scaling {
        let mut resolved = *base;
        for index in 0..6 {
            let default = if index < 3 {
                DEFAULT_4X4_INTRA
            } else {
                DEFAULT_4X4_INTER
            };
            let fallback = if index % 3 == 0 {
                base.lists_4x4[index]
            } else {
                resolved.lists_4x4[index - 1]
            };
            resolved.lists_4x4[index] = self.lists_4x4[index].resolve(default, fallback);
        }
        for (index, default) in [DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER].into_iter().enumerate() {
            resolved.lists_8x8[index] = self.lists_8x8[index].resolve(default, base.lists_8x8[index]);
        }
        resolved
    }
}

/// The scaling lists of a picture, in zig-zag order.
#[derive(Clone, Copy)]
struct Scaling {
    lists_4x4: [[u8; 16]; 6],
    lists_8x8: [[u8; 64]; 2],
}

impl Scaling {
    /// Flat_4x4_16 and Flat_8x8_16
    const FLAT: Self = Self {
        lists_4x4: [[16; 16]; 6],
        lists_8x8: [[16; 64]; 2],
    };
    /// Fall-back rule set A of table 7-2.
    const DEFAULT: Self = Self {
        lists_4x4: [
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTER,
            DEFAULT_4X4_INTER,
            DEFAULT_4X4_INTER,
        ],
        lists_8x8: [DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER],
    };
}

/// Sequence parameter set (7.3.2.1.1).
#[derive(Clone)]
pub(crate) struct Sps {
    id: u32,
    pub(crate) level: u8,
    scaling: Option<TransmittedScaling>,
    pub(crate) log2_max_frame_num: u32,
    pub(crate) poc_type: u32,
    pub(crate) log2_max_poc_lsb: u32,
    pub(crate) max_references: u8,
    pub(crate) gaps_allowed: bool,
    pub(crate) width_in_mbs: u16,
    pub(crate) height_in_mbs: u16,
    pub(crate) direct_8x8_inference: bool,
    /// Left and top offset of the shown picture, both even.
    pub(crate) crop_origin: (u16, u16),
    /// Width and height of the shown picture.
    pub(crate) shown: (u16, u16),
}

impl Sps {
    fn parse(payload: &[u8]) -> DecoderResult<Self> {
        let reader = &mut BitReader {
            data: payload,
            position: 0,
        };
        let profile = reader.bits(8)?;
        let _constraints = reader.bits(8)?;
        let [level, ..] = reader.bits(8)?.to_le_bytes();
        let id = reader.unsigned_up_to(31)?;
        let mut scaling = None;
        match profile {
            66 | 77 => {}
            100 => {
                let chroma_format = reader.unsigned()?;
                let (luma_depth, chroma_depth) = (reader.unsigned()?, reader.unsigned()?);
                let lossless = reader.flag()?;
                if (chroma_format, luma_depth, chroma_depth, lossless) != (1, 0, 0, false) {
                    return Err(DecoderError::msg("H.264 stream is not 8-bit 4:2:0"));
                }
                if reader.flag()? {
                    scaling = Some(TransmittedScaling::parse(reader, true)?);
                }
            }
            _ => return Err(DecoderError::msg("unsupported H.264 profile")),
        }
        let log2_max_frame_num = reader.unsigned_up_to(12)? + 4;
        let poc_type = reader.unsigned()?;
        let log2_max_poc_lsb = match poc_type {
            0 => reader.unsigned_up_to(12)? + 4,
            2 => 4,
            _ => return Err(DecoderError::msg("unsupported H.264 picture order count type")),
        };
        let [max_references, ..] = reader.unsigned_up_to(16)?.to_le_bytes();
        let gaps_allowed = reader.flag()?;
        let width_in_mbs = reader.unsigned_up_to(MAX_SIDE_IN_MBS - 1)? + 1;
        let height_in_mbs = reader.unsigned_up_to(MAX_SIDE_IN_MBS - 1)? + 1;
        if !reader.flag()? {
            return Err(DecoderError::msg("interlaced H.264 stream"));
        }
        let direct_8x8_inference = reader.flag()?;
        let (width, height) = (width_in_mbs * 16, height_in_mbs * 16);
        let mut crop = [0; 4];
        if reader.flag()? {
            for side in &mut crop {
                *side = reader.unsigned_up_to(MAX_SIDE_IN_MBS * 8)? * 2;
            }
        }
        let [left, right, top, bottom] = crop;
        // The remaining VUI parameters describe display timing and color, which the protocol fixes.
        let side = |total: u32, before: u32, after: u32| {
            total
                .checked_sub(before + after)
                .filter(|&shown| shown != 0)
                .and_then(|shown| u16::try_from(shown).ok())
                .ok_or_else(|| DecoderError::msg("H.264 cropping leaves no picture"))
        };
        let narrow = |value: u32| u16::try_from(value).map_err(|_| DecoderError::msg("H.264 picture too large"));
        Ok(Self {
            id,
            level,
            scaling,
            log2_max_frame_num,
            poc_type,
            log2_max_poc_lsb,
            max_references,
            gaps_allowed,
            shown: (side(width, left, right)?, side(height, top, bottom)?),
            crop_origin: (narrow(left)?, narrow(top)?),
            width_in_mbs: narrow(width_in_mbs)?,
            height_in_mbs: narrow(height_in_mbs)?,
            direct_8x8_inference,
        })
    }

    fn max_frame_num(&self) -> i32 {
        1 << self.log2_max_frame_num
    }
}

/// Picture parameter set (7.3.2.2).
#[derive(Clone)]
pub(crate) struct Pps {
    id: u32,
    sps_id: u32,
    pub(crate) entropy_coding: bool,
    pub(crate) bottom_poc_present: bool,
    default_active_references: u32,
    pub(crate) weighted_prediction: bool,
    pub(crate) weighted_biprediction: u32,
    pub(crate) initial_qp: i8,
    pub(crate) initial_sp_qp: i8,
    pub(crate) chroma_qp_offset: i8,
    pub(crate) second_chroma_qp_offset: i8,
    pub(crate) deblocking_control: bool,
    pub(crate) constrained_intra: bool,
    pub(crate) redundant_pictures: bool,
    pub(crate) transform_8x8: bool,
    scaling: Option<TransmittedScaling>,
}

impl Pps {
    fn parse(payload: &[u8]) -> DecoderResult<Self> {
        let reader = &mut BitReader {
            data: payload,
            position: 0,
        };
        let id = reader.unsigned_up_to(255)?;
        let sps_id = reader.unsigned_up_to(31)?;
        let entropy_coding = reader.flag()?;
        let bottom_poc_present = reader.flag()?;
        if reader.unsigned()? != 0 {
            return Err(DecoderError::msg("H.264 slice groups are not supported"));
        }
        let default_active_references = reader.unsigned_up_to(MAX_ACTIVE_REFERENCES - 1)? + 1;
        let _default_active_references_l1 = reader.unsigned_up_to(MAX_ACTIVE_REFERENCES - 1)?;
        let weighted_prediction = reader.flag()?;
        let weighted_biprediction = reader.bits(2)?;
        let initial_qp = reader.signed_as()?;
        let initial_sp_qp = reader.signed_as()?;
        let chroma_qp_offset = reader.signed_as()?;
        let deblocking_control = reader.flag()?;
        let constrained_intra = reader.flag()?;
        let redundant_pictures = reader.flag()?;
        let mut transform_8x8 = false;
        let mut scaling = None;
        let second_chroma_qp_offset = if reader.more_data() {
            transform_8x8 = reader.flag()?;
            if reader.flag()? {
                scaling = Some(TransmittedScaling::parse(reader, transform_8x8)?);
            }
            reader.signed_as()?
        } else {
            chroma_qp_offset
        };
        Ok(Self {
            id,
            sps_id,
            entropy_coding,
            bottom_poc_present,
            default_active_references,
            weighted_prediction,
            weighted_biprediction,
            initial_qp,
            initial_sp_qp,
            chroma_qp_offset,
            second_chroma_qp_offset,
            deblocking_control,
            constrained_intra,
            redundant_pictures,
            transform_8x8,
            scaling,
        })
    }

    /// The scaling lists of a picture using this set, in raster order.
    pub(crate) fn scaling_lists(&self, sps: &Sps) -> ([[u8; 16]; 6], [[u8; 64]; 2]) {
        let sequence = sps.scaling.map(|lists| lists.resolve(&Scaling::DEFAULT));
        let picture = match &self.scaling {
            // Fall-back rule set B applies when the sequence has lists, and set A otherwise.
            Some(lists) => lists.resolve(&sequence.unwrap_or(Scaling::DEFAULT)),
            None => sequence.unwrap_or(Scaling::FLAT),
        };
        return (
            picture.lists_4x4.map(|list| raster(&list, &ZIGZAG_4X4)),
            picture.lists_8x8.map(|list| raster(&list, &ZIGZAG_8X8)),
        );

        fn raster<const N: usize>(list: &[u8; N], order: &[usize; N]) -> [u8; N] {
            let mut out = [0; N];
            for (&value, &position) in list.iter().zip(order) {
                out[position] = value;
            }
            out
        }
    }
}

/// How a P slice changes its initial reference list (7.4.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListChange {
    /// Difference from the previous picture number.
    ShortTerm(i32),
    LongTerm(u32),
}

/// memory_management_control_operation (7.4.3.3)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Marking {
    ForgetShortTerm { difference: i32 },
    ForgetLongTerm { long_term_pic_num: u32 },
    KeepLongTerm { difference: i32, index: u32 },
    LimitLongTerm { count: u32 },
    ForgetAll,
    KeepCurrentLongTerm { index: u32 },
}

/// dec_ref_pic_marking() (7.3.3.3)
#[derive(Clone, Debug, PartialEq, Eq)]
enum ReferenceMarking {
    /// The picture is not a reference.
    None,
    KeyFrame {
        long_term: bool,
    },
    SlidingWindow,
    Adaptive(Vec<Marking>),
}

/// Weight and offset of one reference (7.4.3.2).
#[derive(Clone, Copy, Default)]
pub(crate) struct Weight {
    pub(crate) luma: (i16, i16),
    pub(crate) chroma: [(i16, i16); 2],
}

pub(crate) struct WeightTable {
    pub(crate) luma_log2_denominator: u8,
    pub(crate) chroma_log2_denominator: u8,
    pub(crate) weights: Vec<Weight>,
}

/// Slice header (7.3.3).
pub(crate) struct SliceHeader {
    pub(crate) first_mb: u16,
    pub(crate) intra: bool,
    pps_id: u32,
    pub(crate) reference: bool,
    pub(crate) key_frame: bool,
    pub(crate) frame_num: u16,
    poc_lsb: i32,
    poc_bottom_delta: i32,
    pub(crate) active_references: u8,
    list_changes: Vec<ListChange>,
    pub(crate) weights: Option<WeightTable>,
    marking: ReferenceMarking,
    pub(crate) cabac_init: u8,
    pub(crate) qp_delta: i8,
    pub(crate) disable_deblocking: u8,
    pub(crate) alpha_offset: i8,
    pub(crate) beta_offset: i8,
    /// Bits from the NAL unit header to the slice data, without emulation prevention.
    pub(crate) data_bit_offset: u16,
}

/// The parameter sets received so far.
#[derive(Default)]
pub(crate) struct ParameterSets {
    sps: Vec<Sps>,
    pps: Vec<Pps>,
}

/// What a NAL unit is to the decoder.
pub(crate) enum Unit {
    Slice(SliceHeader),
    /// A parameter set, which has been stored, or a unit that does not affect decoding.
    Other,
}

impl ParameterSets {
    /// The sets a slice refers to.
    pub(crate) fn active(&self, slice: &SliceHeader) -> DecoderResult<(&Sps, &Pps)> {
        self.sets(slice.pps_id)
    }

    fn sets(&self, pps_id: u32) -> DecoderResult<(&Sps, &Pps)> {
        let pps = self.pps.iter().find(|pps| pps.id == pps_id);
        pps.and_then(|pps| Some((self.sps.iter().find(|sps| sps.id == pps.sps_id)?, pps)))
            .ok_or_else(|| DecoderError::msg("H.264 slice without its parameter sets"))
    }

    /// Stores a parameter set or parses a slice header.
    pub(crate) fn read(&mut self, unit: &[u8]) -> DecoderResult<Unit> {
        let (&header, payload) = unit.split_first().ok_or_else(truncated)?;
        let reference = (header >> 5) & 3 != 0;
        match header & 0x1F {
            kind @ (1 | 5) => {
                let payload = without_emulation_prevention(payload, MAX_SLICE_HEADER);
                self.slice(&payload, kind == 5, reference).map(Unit::Slice)
            }
            2..=4 => Err(DecoderError::msg("H.264 data partitions are not supported")),
            7 => {
                let sps = Sps::parse(&without_emulation_prevention(payload, usize::MAX))?;
                self.sps.retain(|known| known.id != sps.id);
                self.sps.push(sps);
                Ok(Unit::Other)
            }
            8 => {
                let pps = Pps::parse(&without_emulation_prevention(payload, usize::MAX))?;
                self.pps.retain(|known| known.id != pps.id);
                self.pps.push(pps);
                Ok(Unit::Other)
            }
            _ => Ok(Unit::Other),
        }
    }

    fn slice(&self, payload: &[u8], key_frame: bool, reference: bool) -> DecoderResult<SliceHeader> {
        let reader = &mut BitReader {
            data: payload,
            position: 0,
        };
        let first_mb = u16::try_from(reader.unsigned()?)
            .map_err(|_| DecoderError::msg("H.264 slice starts outside the picture"))?;
        let intra = match reader.unsigned_up_to(9)? % 5 {
            0 => false,
            2 => true,
            _ => return Err(DecoderError::msg("only I and P slices are supported")),
        };
        let pps_id = reader.unsigned_up_to(255)?;
        let (sps, pps) = self.sets(pps_id)?;
        let frame_num = u16::try_from(reader.bits(sps.log2_max_frame_num)?).map_err(|_| truncated())?;
        if key_frame {
            let _idr_pic_id = reader.unsigned()?;
        }
        let (mut poc_lsb, mut poc_bottom_delta) = (0, 0);
        if sps.poc_type == 0 {
            poc_lsb = i32::try_from(reader.bits(sps.log2_max_poc_lsb)?).map_err(|_| truncated())?;
            if pps.bottom_poc_present {
                poc_bottom_delta = reader.signed()?;
            }
        }
        if pps.redundant_pictures && reader.unsigned()? != 0 {
            return Err(DecoderError::msg("redundant H.264 pictures are not supported"));
        }

        let mut active_references = 0;
        let mut list_changes = Vec::new();
        let mut weights = None;
        if !intra {
            active_references = if reader.flag()? {
                reader.unsigned_up_to(MAX_ACTIVE_REFERENCES - 1)? + 1
            } else {
                pps.default_active_references
            };
            if reader.flag()? {
                list_changes = parse_list_changes(reader, sps)?;
            }
            if pps.weighted_prediction {
                weights = Some(parse_weights(reader, active_references)?);
            }
        }
        let marking = if reference {
            parse_marking(reader, key_frame)?
        } else {
            ReferenceMarking::None
        };
        let cabac_init = if pps.entropy_coding && !intra {
            reader.unsigned_up_to(2)?
        } else {
            0
        };
        let qp_delta = reader.signed_as()?;
        let (mut disable_deblocking, mut alpha_offset, mut beta_offset) = (0, 0, 0);
        if pps.deblocking_control {
            disable_deblocking = reader.unsigned_up_to(2)?;
            if disable_deblocking != 1 {
                alpha_offset = reader.signed_as()?;
                beta_offset = reader.signed_as()?;
            }
        }
        let byte = |value: u32| u8::try_from(value).map_err(|_| truncated());
        Ok(SliceHeader {
            first_mb,
            intra,
            pps_id,
            reference,
            key_frame,
            frame_num,
            poc_lsb,
            poc_bottom_delta,
            active_references: byte(active_references)?,
            list_changes,
            weights,
            marking,
            cabac_init: byte(cabac_init)?,
            qp_delta,
            disable_deblocking: byte(disable_deblocking)?,
            alpha_offset,
            beta_offset,
            data_bit_offset: u16::try_from(8 /* NAL unit header */ + reader.position).map_err(|_| truncated())?,
        })
    }
}

fn parse_list_changes(reader: &mut BitReader<'_>, sps: &Sps) -> DecoderResult<Vec<ListChange>> {
    let mut changes = Vec::new();
    loop {
        let change = match reader.unsigned()? {
            operation @ (0 | 1) => {
                let difference = i32::try_from(reader.unsigned()?)
                    .ok()
                    .filter(|&difference| difference < sps.max_frame_num())
                    .ok_or_else(|| DecoderError::msg("H.264 reference picture number out of range"))?
                    + 1;
                ListChange::ShortTerm(if operation == 0 { -difference } else { difference })
            }
            2 => ListChange::LongTerm(reader.unsigned()?),
            3 => return Ok(changes),
            _ => return Err(DecoderError::msg("invalid H.264 reference list change")),
        };
        if usize::try_from(MAX_ACTIVE_REFERENCES).is_ok_and(|max| max <= changes.len()) {
            return Err(DecoderError::msg("too many H.264 reference list changes"));
        }
        changes.push(change);
    }
}

fn parse_weights(reader: &mut BitReader<'_>, references: u32) -> DecoderResult<WeightTable> {
    let [luma_log2_denominator, ..] = reader.unsigned_up_to(7)?.to_le_bytes();
    let [chroma_log2_denominator, ..] = reader.unsigned_up_to(7)?.to_le_bytes();
    let unweighted = Weight {
        luma: (1 << luma_log2_denominator, 0),
        chroma: [(1 << chroma_log2_denominator, 0); 2],
    };
    let mut weights = Vec::new();
    for _ in 0..references {
        let mut weight = unweighted;
        if reader.flag()? {
            weight.luma = (reader.signed_as()?, reader.signed_as()?);
        }
        if reader.flag()? {
            for plane in &mut weight.chroma {
                *plane = (reader.signed_as()?, reader.signed_as()?);
            }
        }
        weights.push(weight);
    }
    Ok(WeightTable {
        luma_log2_denominator,
        chroma_log2_denominator,
        weights,
    })
}

fn parse_marking(reader: &mut BitReader<'_>, key_frame: bool) -> DecoderResult<ReferenceMarking> {
    if key_frame {
        let _no_output_of_prior_pictures = reader.flag()?;
        return Ok(ReferenceMarking::KeyFrame {
            long_term: reader.flag()?,
        });
    }
    if !reader.flag()? {
        return Ok(ReferenceMarking::SlidingWindow);
    }
    let mut operations = Vec::new();
    loop {
        let operation = reader.unsigned()?;
        let difference = |reader: &mut BitReader<'_>| {
            i32::try_from(reader.unsigned()?)
                .ok()
                .and_then(|difference| difference.checked_add(1))
                .ok_or_else(|| DecoderError::msg("H.264 reference picture number out of range"))
        };
        operations.push(match operation {
            0 => return Ok(ReferenceMarking::Adaptive(operations)),
            1 => Marking::ForgetShortTerm {
                difference: difference(reader)?,
            },
            2 => Marking::ForgetLongTerm {
                long_term_pic_num: reader.unsigned()?,
            },
            3 => Marking::KeepLongTerm {
                difference: difference(reader)?,
                index: reader.unsigned()?,
            },
            4 => Marking::LimitLongTerm {
                count: reader.unsigned()?,
            },
            5 => Marking::ForgetAll,
            6 => Marking::KeepCurrentLongTerm {
                index: reader.unsigned()?,
            },
            _ => return Err(DecoderError::msg("invalid H.264 reference marking")),
        });
        if 2 * MAX_REFERENCES + 3 < operations.len() {
            return Err(DecoderError::msg("too many H.264 reference markings"));
        }
    }
}

/// A picture later pictures can refer to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reference {
    /// The caller's handle for the decoded picture.
    pub(crate) surface: u32,
    pub(crate) frame_num: u16,
    /// LongTermFrameIdx, for a long-term reference.
    pub(crate) long_term: Option<u32>,
    /// TopFieldOrderCnt and BottomFieldOrderCnt
    pub(crate) poc: (i32, i32),
}

/// The decoded reference pictures, and what the next picture's numbering depends on.
#[derive(Default)]
pub(crate) struct References {
    /// INVARIANT: at most [`MAX_REFERENCES`] entries once a picture is finished.
    pictures: Vec<Reference>,
    /// A key frame has been decoded.
    started: bool,
    /// PrevRefFrameNum
    previous_reference_frame_num: u16,
    /// prevPicOrderCntMsb and prevPicOrderCntLsb
    previous_poc: (i32, i32),
    /// prevFrameNumOffset and prevFrameNum
    previous_frame: (i32, u16),
}

impl References {
    pub(crate) fn pictures(&self) -> &[Reference] {
        &self.pictures
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Prepares for the picture `slice` starts, and returns its order counts (8.2.1).
    pub(crate) fn begin(&mut self, sps: &Sps, slice: &SliceHeader) -> DecoderResult<(i32, i32)> {
        if slice.key_frame {
            *self = Self {
                started: true,
                ..Self::default()
            };
        } else if !self.started {
            return Err(DecoderError::msg("H.264 stream does not start with a key frame"));
        } else {
            self.fill_gap(sps, slice.frame_num);
        }

        if sps.poc_type == 0 {
            // 8.2.1.1
            let max_lsb = 1 << sps.log2_max_poc_lsb;
            let (cycle, previous) = self.previous_poc;
            let msb = if slice.poc_lsb < previous && max_lsb / 2 <= previous - slice.poc_lsb {
                cycle.wrapping_add(max_lsb)
            } else if previous < slice.poc_lsb && max_lsb / 2 < slice.poc_lsb - previous {
                cycle.wrapping_sub(max_lsb)
            } else {
                cycle
            };
            if slice.reference {
                self.previous_poc = (msb, slice.poc_lsb);
            }
            let top = msb.wrapping_add(slice.poc_lsb);
            return Ok((top, top.wrapping_add(slice.poc_bottom_delta)));
        }

        // 8.2.1.3
        let (mut offset, previous) = self.previous_frame;
        if slice.frame_num < previous {
            offset = offset.wrapping_add(sps.max_frame_num());
        }
        self.previous_frame = (offset, slice.frame_num);
        let order = offset
            .wrapping_add(i32::from(slice.frame_num))
            .wrapping_mul(2)
            .wrapping_sub(i32::from(!slice.reference));
        Ok((order, order))
    }

    /// Stands in for pictures the encoder skipped or the server dropped (8.2.5.2).
    fn fill_gap(&mut self, sps: &Sps, frame_num: u16) {
        let max = sps.max_frame_num();
        let previous = i32::from(self.previous_reference_frame_num);
        let current = i32::from(frame_num);
        let missing = (current - previous).rem_euclid(max) - 1;
        let Some(&latest) = self.pictures.last() else {
            return;
        };
        if 0 < missing {
            // The inferred pictures are references, so the next one counts from the last of them (7.4.3).
            self.previous_reference_frame_num = u16::try_from((current - 1).rem_euclid(max)).unwrap_or_default();
        }
        // Only the last pictures of a long gap survive the sliding window.
        let kept = missing.min(i32::from(sps.max_references.max(1)));
        for back in (1..=kept).rev() {
            self.slide(sps);
            self.pictures.push(Reference {
                frame_num: u16::try_from((current - back).rem_euclid(max)).unwrap_or_default(),
                long_term: None,
                ..latest
            });
        }
    }

    /// Reference list 0 of a P slice (8.2.4), `None` for entries that refer to nothing.
    pub(crate) fn list(&self, sps: &Sps, slice: &SliceHeader) -> Vec<Option<Reference>> {
        let current = i32::from(slice.frame_num);
        let max = sps.max_frame_num();
        let length = usize::from(slice.active_references);

        let mut short: Vec<_> = self
            .pictures
            .iter()
            .filter(|r| r.long_term.is_none())
            .copied()
            .collect();
        short.sort_by_key(|reference| Reverse(pic_num(reference, current, max)));
        let mut long: Vec<_> = self
            .pictures
            .iter()
            .filter(|r| r.long_term.is_some())
            .copied()
            .collect();
        long.sort_by_key(|reference| reference.long_term);
        let mut list: Vec<_> = short.into_iter().chain(long).map(Some).collect();
        list.resize(length, None);

        // 8.2.4.3
        let mut predicted = current;
        for (index, change) in slice.list_changes.iter().take(length).enumerate() {
            let target = match *change {
                ListChange::ShortTerm(difference) => {
                    predicted = (predicted + difference).rem_euclid(max);
                    let number = if current < predicted {
                        predicted - max
                    } else {
                        predicted
                    };
                    self.pictures
                        .iter()
                        .find(|r| r.long_term.is_none() && pic_num(r, current, max) == number)
                }
                ListChange::LongTerm(number) => self.pictures.iter().find(|r| r.long_term == Some(number)),
            };
            list.insert(index, target.copied());
            if target.is_some() {
                let duplicate = list.iter().skip(index + 1).position(|entry| entry.as_ref() == target);
                if let Some(duplicate) = duplicate {
                    list.remove(index + 1 + duplicate);
                }
            }
            list.truncate(length);
        }
        list
    }

    /// Marks the references once the picture `slice` belongs to is decoded into `surface` (8.2.5).
    pub(crate) fn finish(&mut self, sps: &Sps, slice: &SliceHeader, surface: u32, poc: (i32, i32)) {
        let max = sps.max_frame_num();
        let current = i32::from(slice.frame_num);
        let mut picture = Reference {
            surface,
            frame_num: slice.frame_num,
            long_term: None,
            poc,
        };
        match &slice.marking {
            ReferenceMarking::None => return,
            ReferenceMarking::KeyFrame { long_term } => picture.long_term = long_term.then_some(0),
            ReferenceMarking::SlidingWindow => self.slide(sps),
            ReferenceMarking::Adaptive(operations) => {
                for operation in operations {
                    match *operation {
                        Marking::ForgetShortTerm { difference } => self
                            .pictures
                            .retain(|r| r.long_term.is_some() || pic_num(r, current, max) != current - difference),
                        Marking::ForgetLongTerm { long_term_pic_num } => {
                            self.pictures.retain(|r| r.long_term != Some(long_term_pic_num));
                        }
                        Marking::KeepLongTerm { difference, index } => {
                            self.pictures.retain(|r| r.long_term != Some(index));
                            let kept = self
                                .pictures
                                .iter_mut()
                                .find(|r| r.long_term.is_none() && pic_num(r, current, max) == current - difference);
                            if let Some(kept) = kept {
                                kept.long_term = Some(index);
                            }
                        }
                        Marking::LimitLongTerm { count } => {
                            self.pictures.retain(|r| r.long_term.is_none_or(|index| index < count));
                        }
                        Marking::ForgetAll => {
                            // The picture counts as frame 0 from here on (8.2.1).
                            self.pictures.clear();
                            let first = picture.poc.0.min(picture.poc.1);
                            picture.poc = (picture.poc.0 - first, picture.poc.1 - first);
                            picture.frame_num = 0;
                            self.previous_poc = (0, picture.poc.0);
                            self.previous_frame = (0, 0);
                        }
                        Marking::KeepCurrentLongTerm { index } => {
                            self.pictures.retain(|r| r.long_term != Some(index));
                            picture.long_term = Some(index);
                        }
                    }
                }
                // A conforming stream leaves room for the picture.
                self.slide(sps);
            }
        }
        self.previous_reference_frame_num = picture.frame_num;
        self.pictures.push(picture);
    }

    /// Makes room for one more reference (8.2.5.3).
    fn slide(&mut self, sps: &Sps) {
        let capacity = usize::from(sps.max_references.max(1));
        while capacity <= self.pictures.len() {
            // Pictures are kept in decoding order, so the first short-term one is the oldest.
            let oldest = self.pictures.iter().position(|r| r.long_term.is_none()).unwrap_or(0);
            self.pictures.remove(oldest);
        }
    }
}

/// PicNum of a short-term reference frame (8.2.4.1).
fn pic_num(reference: &Reference, current: i32, max: i32) -> i32 {
    let frame_num = i32::from(reference.frame_num);
    if current < frame_num {
        frame_num - max
    } else {
        frame_num
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sps() -> Sps {
        Sps {
            id: 0,
            level: 40,
            scaling: None,
            log2_max_frame_num: 4,
            poc_type: 0,
            log2_max_poc_lsb: 4,
            max_references: 3,
            gaps_allowed: false,
            width_in_mbs: 1,
            height_in_mbs: 1,
            direct_8x8_inference: true,
            crop_origin: (0, 0),
            shown: (16, 16),
        }
    }

    fn slice(frame_num: u16, marking: ReferenceMarking) -> SliceHeader {
        SliceHeader {
            first_mb: 0,
            intra: false,
            pps_id: 0,
            reference: marking != ReferenceMarking::None,
            key_frame: matches!(marking, ReferenceMarking::KeyFrame { .. }),
            frame_num,
            poc_lsb: i32::from(frame_num) * 2 % 16,
            poc_bottom_delta: 0,
            active_references: 3,
            list_changes: Vec::new(),
            weights: None,
            marking,
            cabac_init: 0,
            qp_delta: 0,
            disable_deblocking: 0,
            alpha_offset: 0,
            beta_offset: 0,
            data_bit_offset: 0,
        }
    }

    fn decode(references: &mut References, slice: &SliceHeader, surface: u32) -> (i32, i32) {
        let poc = references.begin(&sps(), slice).unwrap();
        references.finish(&sps(), slice, surface, poc);
        poc
    }

    fn surfaces(list: &[Option<Reference>]) -> Vec<Option<u32>> {
        list.iter()
            .map(|entry| entry.map(|reference| reference.surface))
            .collect()
    }

    const KEY_FRAME: ReferenceMarking = ReferenceMarking::KeyFrame { long_term: false };

    #[test]
    fn nal_units_lose_start_codes_and_padding() {
        let stream = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 0, 1, 0x65, 0, 3];
        let units: Vec<_> = nal_units(&stream).collect();
        assert_eq!(units, [&[0x67, 1][..], &[0x68, 2], &[0x65, 0, 3]]);
        assert_eq!(
            without_emulation_prevention(&[1, 0, 0, 3, 1, 0, 0, 3], 100),
            [1, 0, 0, 1, 0, 0]
        );
    }

    #[test]
    fn exponential_golomb_codes_match_table_9_2() {
        // Codes 0, 1, 2, 3 and 4 as ue(v), then code 3 and 4 as se(v).
        let mut reader = BitReader {
            data: &[0b1010_0110, 0b0100_0010, 0b1001_0000, 0b1010_0000],
            position: 0,
        };
        for expected in 0..=4 {
            assert_eq!(reader.unsigned().unwrap(), expected);
        }
        assert_eq!(reader.signed().unwrap(), 2);
        assert_eq!(reader.signed().unwrap(), -2);
    }

    #[test]
    fn frame_numbers_wrap_and_the_oldest_reference_leaves_first() {
        let mut references = References::default();
        assert!(
            references
                .begin(&sps(), &slice(1, ReferenceMarking::SlidingWindow))
                .is_err()
        );
        decode(&mut references, &slice(0, KEY_FRAME), 0);
        let mut order = 0;
        for number in 1..=17u16 {
            let slice = slice(number % 16, ReferenceMarking::SlidingWindow);
            let poc = decode(&mut references, &slice, u32::from(number));
            order += 2;
            assert_eq!(poc, (order, order));
        }
        let next = slice(2, ReferenceMarking::SlidingWindow);
        references.begin(&sps(), &next).unwrap();
        assert_eq!(
            surfaces(&references.list(&sps(), &next)),
            [Some(17), Some(16), Some(15)]
        );
    }

    #[test]
    fn list_changes_and_long_term_references_follow_the_encoder() {
        let mut references = References::default();
        decode(&mut references, &slice(0, KEY_FRAME), 10);
        decode(
            &mut references,
            &slice(
                1,
                ReferenceMarking::Adaptive(vec![
                    Marking::LimitLongTerm { count: 1 },
                    Marking::KeepLongTerm {
                        difference: 1,
                        index: 0,
                    },
                ]),
            ),
            11,
        );
        decode(&mut references, &slice(2, ReferenceMarking::SlidingWindow), 12);
        let mut next = slice(3, ReferenceMarking::SlidingWindow);
        references.begin(&sps(), &next).unwrap();
        assert_eq!(
            surfaces(&references.list(&sps(), &next)),
            [Some(12), Some(11), Some(10)]
        );
        next.list_changes = vec![ListChange::LongTerm(0), ListChange::ShortTerm(-2)];
        assert_eq!(
            surfaces(&references.list(&sps(), &next)),
            [Some(10), Some(11), Some(12)]
        );

        // The window drops short-term pictures only.
        references.finish(&sps(), &next, 13, (6, 6));
        let kept: Vec<_> = references.pictures().iter().map(|r| r.surface).collect();
        assert_eq!(kept, [10, 12, 13]);

        decode(
            &mut references,
            &slice(4, ReferenceMarking::Adaptive(vec![Marking::ForgetAll])),
            14,
        );
        assert_eq!(references.pictures().len(), 1);
        assert_eq!(references.pictures()[0].frame_num, 0);
    }

    #[test]
    fn a_gap_repeats_the_latest_picture() {
        let mut references = References::default();
        decode(&mut references, &slice(0, KEY_FRAME), 1);
        let after_gap = slice(3, ReferenceMarking::SlidingWindow);
        references.begin(&sps(), &after_gap).unwrap();
        let numbers: Vec<_> = references.pictures().iter().map(|r| (r.frame_num, r.surface)).collect();
        assert_eq!(numbers, [(0, 1), (1, 1), (2, 1)]);
    }

    #[test]
    fn a_gap_before_a_picture_nothing_refers_to_is_filled_once() {
        let mut references = References::default();
        decode(&mut references, &slice(0, KEY_FRAME), 10);
        decode(&mut references, &slice(1, ReferenceMarking::SlidingWindow), 11);
        decode(&mut references, &slice(3, ReferenceMarking::None), 12);
        let next = slice(3, ReferenceMarking::SlidingWindow);
        references.begin(&sps(), &next).unwrap();
        let numbers: Vec<_> = references.pictures().iter().map(|r| (r.frame_num, r.surface)).collect();
        assert_eq!(numbers, [(0, 10), (1, 11), (2, 11)]);
    }
}
