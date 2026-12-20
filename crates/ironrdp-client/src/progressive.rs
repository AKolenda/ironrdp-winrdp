//! Keep small regions on the caller and split large ones across at most two reusable workers.
//! Each job owns all passes of one tile in wire order.

use std::sync::OnceLock;

use ironrdp_graphics::progressive::{TileExecutor, TileJob};
use rayon_core::{ThreadPool, ThreadPoolBuilder};

const MIN_TILES: usize = 192;

pub(crate) struct TileWorkers;

fn worker_pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().ok()?.get();
        if cores < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads((cores - 1).min(2))
            .thread_name(|index| format!("rdp-tile-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

impl TileExecutor for TileWorkers {
    fn run(&self, jobs: &mut [TileJob<'_>]) {
        let Some(pool) = (jobs.len() >= MIN_TILES).then(worker_pool).flatten() else {
            jobs.iter_mut().for_each(TileJob::run);
            return;
        };

        let chunk_size = jobs.len().div_ceil(pool.current_num_threads() + 1);
        let (local, rest) = jobs.split_at_mut(chunk_size);
        pool.in_place_scope(|scope| {
            for chunk in rest.chunks_mut(chunk_size) {
                scope.spawn(move |_| chunk.iter_mut().for_each(TileJob::run));
            }
            local.iter_mut().for_each(TileJob::run);
        });
    }
}

// Only the client has access to its private tile executor.
#[cfg(test)]
mod tests {
    use ironrdp_graphics::progressive::{COEFFICIENTS_PER_COMPONENT, ProgressiveDecoder, encode_first_pass};
    use ironrdp_pdu::codecs::rfx::RfxRectangle;
    use ironrdp_pdu::codecs::rfx::progressive::{
        ComponentCodecQuant, ProgressiveBlock, ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu, ProgressiveRegion,
        ProgressiveTile, TileSimple, encode_progressive_stream,
    };
    use rstest::rstest;

    use super::*;

    fn component(sample: i16) -> Vec<u8> {
        let mut samples = [sample; COEFFICIENTS_PER_COMPONENT];
        let mut bytes = vec![0; 8192];
        let lossless = ComponentCodecQuant::LOSSLESS;
        let len = encode_first_pass(&mut samples, &mut bytes, &lossless, &lossless, false).unwrap();
        bytes.truncate(len);
        bytes
    }

    // oracle: mutant a worker swaps pixels or clipped rectangles across a chunk boundary.
    #[rstest]
    #[case(1)]
    #[case(MIN_TILES - 1)]
    #[case(MIN_TILES)]
    #[case(MIN_TILES + 1)]
    fn worker_tiles_match_serial_decoding(#[case] count: usize) {
        let levels = (-4..=4).map(|i| component(i * 24)).collect::<Vec<_>>();
        let tiles = (0..u16::try_from(count).unwrap())
            .map(|i| {
                ProgressiveTile::Simple(TileSimple {
                    quant_idx_y: 0,
                    quant_idx_cb: 0,
                    quant_idx_cr: 0,
                    x_idx: i % 16,
                    y_idx: i / 16,
                    flags: 0,
                    y_data: &levels[usize::from(i) % levels.len()],
                    cb_data: &levels[4],
                    cr_data: &levels[4],
                    tail_data: &[],
                })
            })
            .collect();
        let stream = encode_progressive_stream(&[
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(ProgressiveRegion {
                tile_size: 64,
                rects: vec![RfxRectangle {
                    x: 7,
                    y: 3,
                    width: 1015,
                    height: 828,
                }],
                quant_vals: vec![ComponentCodecQuant::LOSSLESS],
                quant_prog_vals: vec![],
                flags: 0,
                tiles,
            }),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .unwrap();
        let expected = ProgressiveDecoder::new()
            .decode_bitmap(1, 0, 1024, 832, &stream)
            .unwrap();
        let actual = ProgressiveDecoder::with_executor(Box::new(TileWorkers))
            .decode_bitmap(1, 0, 1024, 832, &stream)
            .unwrap();

        assert_eq!(expected.len(), count);
        assert_eq!(actual.len(), count);
        if count > 1 {
            assert_ne!(expected[0].pixels, expected[1].pixels);
        }
        for (tile, reference) in actual.iter().zip(expected) {
            assert_eq!((tile.x_idx, tile.y_idx), (reference.x_idx, reference.y_idx));
            assert_eq!(tile.update_rectangles, reference.update_rectangles);
            assert_eq!(tile.pixels, reference.pixels);
        }
    }
}
