//! NV12 pictures, which native H.264 decoders return.

use ironrdp_egfx::decode::{DecodedFrame, DecoderResult, Yuv420Frame, YuvMatrix};

/// A decoded picture in memory the decoder owns.
pub(crate) struct Picture<'a> {
    /// Starts at the first shown pixel.
    ///
    /// INVARIANT: holds `height` rows `luma_stride` apart, of which the last is at least `width` bytes.
    luma: &'a [u8],
    luma_stride: usize,
    /// U and V samples in turn, starting at those of the first shown pixel.
    ///
    /// INVARIANT: holds `height / 2` rows (rounded up) `chroma_stride` apart, of which the last is at least `width`
    /// bytes (rounded up to a pair).
    chroma: &'a [u8],
    chroma_stride: usize,
    width: u16,
    height: u16,
}

impl<'a> Picture<'a> {
    /// Finds the `shown` part of a picture whose planes start at an offset in `data`, each with its stride.
    ///
    /// Returns `None` when `data` is too small for the picture.
    pub(crate) fn new(
        data: &'a [u8],
        (luma_offset, luma_stride): (usize, usize),
        (chroma_offset, chroma_stride): (usize, usize),
        (left, top): (u16, u16),
        (width, height): (u16, u16),
    ) -> Option<Self> {
        let (left, top) = (usize::from(left & !1), usize::from(top & !1));
        let plane = |offset: usize, stride: usize, top: usize, row: usize, rows: usize| {
            let start = offset.checked_add(top.checked_mul(stride)?)?.checked_add(left)?;
            let length = stride.checked_mul(rows.checked_sub(1)?)?.checked_add(row)?;
            (left + row <= stride).then(|| data.get(start..start.checked_add(length)?))?
        };
        let rows = usize::from(height);
        let pairs = usize::from(width).next_multiple_of(2);
        Some(Self {
            luma: plane(luma_offset, luma_stride, top, usize::from(width), rows)?,
            luma_stride,
            chroma: plane(chroma_offset, chroma_stride, top / 2, pairs, rows.div_ceil(2))?,
            chroma_stride,
            width,
            height,
        })
    }

    pub(crate) fn copy_into(&self, out: &mut Yuv420Frame) -> DecoderResult<()> {
        out.refill_from_nv12(
            self.width,
            self.height,
            self.luma,
            self.luma_stride,
            self.chroma,
            self.chroma_stride,
        )
    }

    /// Converts the picture to tightly packed RGBA.
    pub(crate) fn to_rgba(&self, matrix: YuvMatrix) -> DecodedFrame {
        let (scale, black, [v_to_r, u_to_g, v_to_g, u_to_b]) = coefficients(matrix);
        let width = usize::from(self.width);
        let mut rgba = Vec::with_capacity(width * usize::from(self.height) * 4);
        for (row, luma) in self.luma.chunks(self.luma_stride).enumerate() {
            let chroma = &self.chroma[row / 2 * self.chroma_stride..][..width.next_multiple_of(2)];
            for (pair, luma) in chroma.chunks_exact(2).zip(luma[..width].chunks(2)) {
                let (u, v) = (i32::from(pair[0]) - 128, i32::from(pair[1]) - 128);
                for &luma in luma {
                    let luma = (i32::from(luma) - black) * scale + (1 << 15);
                    rgba.extend_from_slice(&[
                        clamp_channel((luma + v_to_r * v) >> 16),
                        clamp_channel((luma - u_to_g * u - v_to_g * v) >> 16),
                        clamp_channel((luma + u_to_b * u) >> 16),
                        0xFF,
                    ]);
                }
            }
        }
        DecodedFrame::new(rgba, u32::from(self.width), u32::from(self.height))
    }
}

/// Luma scale and offset, then V-to-R, U-to-G, V-to-G and U-to-B factors, in 16.16 fixed point.
fn coefficients(matrix: YuvMatrix) -> (i32, i32, [i32; 4]) {
    match matrix {
        // 255/219, 1.596, 0.392, 0.813, 2.017
        YuvMatrix::Bt601Limited => (76_309, 16, [104_597, 25_675, 53_279, 132_201]),
        // 1, 1.5748, 0.1873, 0.4681, 1.8556
        YuvMatrix::Bt709Full => (65_536, 0, [103_206, 12_276, 30_679, 121_609]),
    }
}

fn clamp_channel(value: i32) -> u8 {
    // The clamped value is its own low byte.
    let [low, ..] = value.clamp(0, 255).to_le_bytes();
    low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_converts_with_both_matrices() {
        // A 2x2 picture with a 4-byte stride: limited-range white, then one chroma pair.
        let nv12 = [235, 235, 0, 0, 235, 235, 0, 0, 128, 128, 0, 0];
        let picture = Picture::new(&nv12, (0, 4), (8, 4), (0, 0), (2, 2)).unwrap();
        assert_eq!(picture.to_rgba(YuvMatrix::Bt601Limited).data(), [255; 16]);

        let nv12 = [0, 0, 0, 0, 128, 128];
        let picture = Picture::new(&nv12, (0, 2), (4, 2), (0, 0), (2, 2)).unwrap();
        assert_eq!(
            picture.to_rgba(YuvMatrix::Bt709Full).data(),
            [0, 0, 0, 255].repeat(4).as_slice()
        );

        assert!(Picture::new(&nv12[..5], (0, 2), (4, 2), (0, 0), (2, 2)).is_none());
    }

    #[test]
    fn cropping_moves_both_planes() {
        // 4x4 luma numbered by position, then two chroma rows.
        let mut nv12: Vec<u8> = (0..16).collect();
        nv12.extend([100, 200, 101, 201, 102, 202, 103, 203]);
        let picture = Picture::new(&nv12, (0, 4), (16, 4), (2, 2), (2, 2)).unwrap();
        let mut planes = Yuv420Frame::default();
        picture.copy_into(&mut planes).unwrap();
        assert_eq!(planes.luma_row(0), Some(&[10, 11][..]));
        assert_eq!(planes.luma_row(1), Some(&[14, 15][..]));
        assert_eq!((planes.u_row(0), planes.v_row(0)), (Some(&[103][..]), Some(&[203][..])));
    }
}
