//! Keep small paints on the caller and share large visible REGIONs with at
//! most two reusable workers. Only the inverse transforms and color conversion
//! run here. The protocol thread still updates all coefficients in wire order.

use std::sync::OnceLock;

use ironrdp_graphics::progressive::{DecodedTile, SurfaceTiles};
use rayon_core::{ThreadPool, ThreadPoolBuilder};

const MIN_TILES: usize = 192;

pub(crate) fn render(surface: &SurfaceTiles, tiles: &mut [DecodedTile]) {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    if tiles.len() < MIN_TILES {
        return surface.reconstruct_tiles(tiles);
    }

    let Some(pool) = POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().ok()?.get();
        if cores < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads((cores - 1).min(2))
            .thread_name(|index| format!("rdp-tile-{index}"))
            .build()
            .ok()
    }) else {
        return surface.reconstruct_tiles(tiles);
    };

    let chunk_size = tiles.len().div_ceil(pool.current_num_threads() + 1);
    let (local, rest) = tiles.split_at_mut(chunk_size);
    pool.in_place_scope(|scope| {
        for chunk in rest.chunks_mut(chunk_size) {
            scope.spawn(move |_| surface.reconstruct_tiles(chunk));
        }
        surface.reconstruct_tiles(local);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: the serial decoder reconstructs each tile from exactly the same
    // state. Distinct coefficients and an uneven last chunk expose reordering.
    #[test]
    fn rendering_matches_serial_reconstruction_at_the_threshold_and_across_chunks() {
        let mut surface = SurfaceTiles::new(1024, 832, false).unwrap();
        for count in [1, MIN_TILES - 1, MIN_TILES, MIN_TILES + 1] {
            let mut tiles = Vec::with_capacity(count);
            for i in 0..u16::try_from(count).unwrap() {
                let (x_idx, y_idx) = (i % 16, i / 16);
                let state = surface.get_or_create(x_idx, y_idx).unwrap();
                state.use_reduce_extrapolate = i % 2 == 1;
                state.coefficients[0][4095] = i16::try_from(i).unwrap() - 90;
                tiles.push(DecodedTile {
                    x_idx,
                    y_idx,
                    pixels: Vec::new(),
                    update_rectangles: Vec::new(),
                });
            }
            render(&surface, &mut tiles);
            let mut expected = vec![0; 64 * 64 * 4];
            for tile in tiles {
                surface
                    .get(tile.x_idx, tile.y_idx)
                    .unwrap()
                    .reconstruct_to_rgba(&mut expected);
                assert_eq!(tile.pixels, expected);
            }
        }
    }
}
