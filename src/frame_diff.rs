use std::sync::atomic::{AtomicU64, Ordering};

pub const TILE_SIZE: u32 = 64;

/// A dirty rectangle (coordinates only, no pixel data).
#[derive(Clone, Copy, Debug)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Lock-free dirty tile accumulator shared between capture and VNC threads.
///
/// The capture thread sets bits for tiles that changed.
/// The VNC server drains (reads + clears) accumulated bits to get dirty rects.
/// Supports up to 512 tiles (e.g., 22×22 tiles for 1408×1408 at 64px tiles).
pub struct DirtyTiles {
    bits: [AtomicU64; 8],
    tiles_x: u32,
    tiles_y: u32,
    width: u32,
    height: u32,
}

impl DirtyTiles {
    pub fn new(width: u32, height: u32) -> Self {
        let tiles_x = width.div_ceil(TILE_SIZE);
        let tiles_y = height.div_ceil(TILE_SIZE);
        assert!(
            (tiles_x * tiles_y) as usize <= 512,
            "Too many tiles ({tiles_x}x{tiles_y}), max 512"
        );
        Self {
            bits: std::array::from_fn(|_| AtomicU64::new(0)),
            tiles_x,
            tiles_y,
            width,
            height,
        }
    }

    /// Mark a tile as dirty (by tile index).
    #[inline]
    pub fn set(&self, tile_idx: usize) {
        let word = tile_idx / 64;
        let bit = tile_idx % 64;
        self.bits[word].fetch_or(1 << bit, Ordering::Relaxed);
    }

    /// Mark all tiles as dirty.
    pub fn set_all(&self) {
        let total = (self.tiles_x * self.tiles_y) as usize;
        for word in 0..(total / 64) {
            self.bits[word].store(u64::MAX, Ordering::Relaxed);
        }
        let remaining = total % 64;
        if remaining > 0 {
            let mask = (1u64 << remaining) - 1;
            self.bits[total / 64].fetch_or(mask, Ordering::Relaxed);
        }
    }

    /// Atomically drain all dirty bits and convert to DirtyRect list.
    ///
    /// Neighbouring dirty tiles are merged: runs of tiles in a tile row become
    /// one rectangle, and a run that spans the same columns as a run in the
    /// row above extends that rectangle downwards. A fully changed screen is
    /// then a single rectangle, which matters for encodings with a per-rect
    /// cost (JPEG headers, rect headers).
    pub fn drain_to_rects(&self) -> Vec<DirtyRect> {
        // Atomically swap all words to 0
        let mut words = [0u64; 8];
        for (i, w) in words.iter_mut().enumerate() {
            *w = self.bits[i].swap(0, Ordering::Relaxed);
        }
        let dirty = |tx: u32, ty: u32| {
            let idx = (ty * self.tiles_x + tx) as usize;
            words[idx / 64] & (1 << (idx % 64)) != 0
        };

        // Rectangles in tile units: (tx0, tx1 exclusive, ty0, ty1 exclusive).
        let mut done: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut open: Vec<(u32, u32, u32, u32)> = Vec::new();
        for ty in 0..self.tiles_y {
            let mut runs = Vec::new();
            let mut tx = 0;
            while tx < self.tiles_x {
                if dirty(tx, ty) {
                    let start = tx;
                    while tx < self.tiles_x && dirty(tx, ty) {
                        tx += 1;
                    }
                    runs.push((start, tx));
                } else {
                    tx += 1;
                }
            }
            let mut next_open = Vec::with_capacity(runs.len());
            for (x0, x1) in runs {
                match open.iter().position(|r| r.0 == x0 && r.1 == x1) {
                    Some(i) => {
                        let mut r = open.swap_remove(i);
                        r.3 = ty + 1;
                        next_open.push(r);
                    }
                    None => next_open.push((x0, x1, ty, ty + 1)),
                }
            }
            done.append(&mut open);
            open = next_open;
        }
        done.append(&mut open);
        done.sort_by_key(|r| (r.2, r.0));

        done.into_iter()
            .map(|(tx0, tx1, ty0, ty1)| {
                let x0 = tx0 * TILE_SIZE;
                let y0 = ty0 * TILE_SIZE;
                let x1 = (tx1 * TILE_SIZE).min(self.width);
                let y1 = (ty1 * TILE_SIZE).min(self.height);
                DirtyRect {
                    x: x0 as u16,
                    y: y0 as u16,
                    width: (x1 - x0) as u16,
                    height: (y1 - y0) as u16,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects(dt: &DirtyTiles) -> Vec<(u16, u16, u16, u16)> {
        dt.drain_to_rects()
            .into_iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect()
    }

    #[test]
    fn whole_screen_is_one_rect() {
        let dt = DirtyTiles::new(1920, 1080);
        dt.set_all();
        assert_eq!(rects(&dt), vec![(0, 0, 1920, 1080)]);
        assert!(rects(&dt).is_empty());
    }

    #[test]
    fn runs_merge_across_and_down() {
        // 4 x 3 tiles: a 2x2 block at the top left, a lone tile bottom right.
        let dt = DirtyTiles::new(256, 192);
        for idx in [0, 1, 4, 5, 11] {
            dt.set(idx);
        }
        assert_eq!(rects(&dt), vec![(0, 0, 128, 128), (192, 128, 64, 64)]);
    }

    #[test]
    fn different_runs_stay_separate() {
        // Row 0: tiles 0-2; row 1: tiles 1-2 only.
        let dt = DirtyTiles::new(192, 128);
        for idx in [0, 1, 2, 4, 5] {
            dt.set(idx);
        }
        assert_eq!(rects(&dt), vec![(0, 0, 192, 64), (64, 64, 128, 64)]);
    }
}
