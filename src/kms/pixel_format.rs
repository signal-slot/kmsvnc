use drm_fourcc::DrmFourcc;

use crate::frame_diff::{DirtyTiles, TILE_SIZE};

/// Returns true if format is direct-copy (mmap bytes == BGRA output bytes).
pub fn is_direct_copy(format: DrmFourcc) -> bool {
    matches!(format, DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888)
}

/// Incremental copy for direct-copy formats (XRGB8888/ARGB8888).
/// Compares mmap `src` with `dst` (previous frame) in row-first order,
/// reading mmap sequentially left-to-right within each row. This access
/// pattern is critical for uncached GPU mmap where bus burst efficiency
/// depends on sequential reads.
/// Only copies tile segments that differ. Sets dirty bits in `dirty_tiles`.
/// Returns true if any tile changed.
pub fn copy_rows_incremental(
    dst: &mut [u8],
    src: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    dirty_tiles: &DirtyTiles,
) -> bool {
    let row_bytes = (width * 4) as usize;
    let tiles_x = width.div_ceil(TILE_SIZE) as usize;
    let mut any_dirty = false;

    for y in 0..height {
        let src_row = (y * pitch) as usize;
        let dst_row = y as usize * row_bytes;
        let ty = (y / TILE_SIZE) as usize;

        for tx in 0..tiles_x {
            let x0 = tx * TILE_SIZE as usize * 4;
            let tw = (TILE_SIZE.min(width - tx as u32 * TILE_SIZE) * 4) as usize;

            if dst[dst_row + x0..dst_row + x0 + tw]
                != src[src_row + x0..src_row + x0 + tw]
            {
                dst[dst_row + x0..dst_row + x0 + tw]
                    .copy_from_slice(&src[src_row + x0..src_row + x0 + tw]);
                dirty_tiles.set(ty * tiles_x + tx);
                any_dirty = true;
            }
        }
    }
    any_dirty
}

/// Convert raw framebuffer pixels to BGRA8888 format into a caller-provided buffer.
/// The buffer is cleared and resized as needed.
pub fn convert_to_bgra_into(
    dst: &mut Vec<u8>,
    src: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    format: DrmFourcc,
) -> Result<(), String> {
    match format {
        DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => copy_rows_into(dst, src, width, height, pitch),
        DrmFourcc::Xbgr8888 => convert_xbgr8888_into(dst, src, width, height, pitch),
        DrmFourcc::Abgr8888 => convert_abgr8888_into(dst, src, width, height, pitch),
        DrmFourcc::Rgb565 => convert_rgb565_into(dst, src, width, height, pitch),
        DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 => {
            convert_2101010_into(dst, src, width, height, pitch, false)
        }
        DrmFourcc::Xbgr2101010 | DrmFourcc::Abgr2101010 => {
            convert_2101010_into(dst, src, width, height, pitch, true)
        }
        other => return Err(format!("Unsupported pixel format: {other:?}")),
    }
    Ok(())
}

/// Rearrange an Intel X-tiled surface into linear rows with the same pitch.
///
/// X tiles are 512 bytes wide and 8 rows tall (4 KiB), stored left to right
/// and then top to bottom; inside a tile the 8 rows of 512 bytes follow each
/// other. Gen8+ display hardware uses no bit-6 swizzling, so none is undone.
/// Reads the source strictly in memory order, which keeps uncached
/// (write-combined) mappings fast.
pub fn detile_intel_x(dst: &mut Vec<u8>, src: &[u8], pitch: u32, height: u32) {
    const TILE_W: usize = 512;
    const TILE_H: usize = 8;
    const TILE_BYTES: usize = TILE_W * TILE_H;

    let pitch = pitch as usize;
    let height = height as usize;
    let tiles_per_row = pitch / TILE_W;
    dst.clear();
    dst.resize(pitch * height, 0);

    for tile_row in 0..height.div_ceil(TILE_H) {
        for tx in 0..tiles_per_row {
            let tile = &src[(tile_row * tiles_per_row + tx) * TILE_BYTES..][..TILE_BYTES];
            for r in 0..TILE_H {
                let y = tile_row * TILE_H + r;
                if y >= height {
                    break;
                }
                let out = y * pitch + tx * TILE_W;
                dst[out..out + TILE_W].copy_from_slice(&tile[r * TILE_W..(r + 1) * TILE_W]);
            }
        }
    }
}

/// XRGB2101010 / XBGR2101010 (10 bits per colour, little-endian u32,
/// [X:2][R:10][G:10][B:10] or [X:2][B:10][G:10][R:10]).
/// Keeps the top 8 bits of each colour. Output BGRA, forced opaque.
fn convert_2101010_into(
    dst: &mut Vec<u8>,
    src: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    bgr: bool,
) {
    let total = (width * height * 4) as usize;
    dst.clear();
    dst.reserve(total);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for px in row[..width as usize * 4].chunks_exact(4) {
            let p = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let low = (p >> 2) as u8; // bits 2..9
            let mid = (p >> 12) as u8; // bits 12..19
            let high = (p >> 22) as u8; // bits 22..29
            let (r, g, b) = if bgr { (low, mid, high) } else { (high, mid, low) };
            dst.extend_from_slice(&[b, g, r, 0xFF]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an X-tiled buffer from a linear one, the way the GPU lays it out.
    fn tile_intel_x(linear: &[u8], pitch: usize, height: usize) -> Vec<u8> {
        let rows = height.div_ceil(8) * 8;
        let mut tiled = vec![0u8; pitch * rows];
        for y in 0..height {
            for x in 0..pitch {
                let (tx, ty) = (x / 512, y / 8);
                let off = (ty * (pitch / 512) + tx) * 4096 + (y % 8) * 512 + x % 512;
                tiled[off] = linear[y * pitch + x];
            }
        }
        tiled
    }

    #[test]
    fn detile_intel_x_roundtrip() {
        // 3 tiles wide, 13 rows (last tile row partly used).
        let (pitch, height) = (1536usize, 13usize);
        let linear: Vec<u8> = (0..pitch * height).map(|i| (i * 7 + i / 512) as u8).collect();
        let tiled = tile_intel_x(&linear, pitch, height);
        let mut out = Vec::new();
        detile_intel_x(&mut out, &tiled, pitch as u32, height as u32);
        assert_eq!(out, linear);
    }

    #[test]
    fn xrgb2101010_to_bgra() {
        // R = 0x3FF (white-ish), G = 0x200 (half), B = 0x004 (almost none)
        let p: u32 = (0b11 << 30) | (0x3FF << 20) | (0x200 << 10) | 0x004;
        let mut src = p.to_le_bytes().to_vec();
        src.extend_from_slice(&[0; 4]); // padding up to pitch
        let mut dst = Vec::new();
        convert_to_bgra_into(&mut dst, &src, 1, 1, 8, DrmFourcc::Xrgb2101010).unwrap();
        assert_eq!(dst, vec![0x01, 0x80, 0xFF, 0xFF]);
        convert_to_bgra_into(&mut dst, &src, 1, 1, 8, DrmFourcc::Xbgr2101010).unwrap();
        assert_eq!(dst, vec![0xFF, 0x80, 0x01, 0xFF]);
    }
}

/// Row-copy for formats whose memory layout matches VNC's BGRX byte order.
fn copy_rows_into(dst: &mut Vec<u8>, src: &[u8], width: u32, height: u32, pitch: u32) {
    let row_bytes = (width * 4) as usize;
    let total = row_bytes * height as usize;
    dst.clear();
    dst.reserve(total);
    if pitch as usize == row_bytes {
        dst.extend_from_slice(&src[..total]);
    } else {
        for y in 0..height as usize {
            let row_start = y * pitch as usize;
            dst.extend_from_slice(&src[row_start..row_start + row_bytes]);
        }
    }
}

/// XBGR8888: memory layout [R, G, B, X] per pixel (little-endian u32 = 0xXXBBGGRR)
/// Output BGRA: [B, G, R, 0xFF]
fn convert_xbgr8888_into(dst: &mut Vec<u8>, src: &[u8], width: u32, height: u32, pitch: u32) {
    let total = (width * height * 4) as usize;
    dst.clear();
    dst.reserve(total);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 4;
            dst.push(row[off + 2]); // B
            dst.push(row[off + 1]); // G
            dst.push(row[off]);     // R
            dst.push(0xFF);         // A
        }
    }
}

/// ABGR8888: memory layout [R, G, B, A] per pixel (little-endian u32 = 0xAABBGGRR)
/// Output BGRA: [B, G, R, 0xFF] (force opaque -- VNC has no alpha channel)
fn convert_abgr8888_into(dst: &mut Vec<u8>, src: &[u8], width: u32, height: u32, pitch: u32) {
    let total = (width * height * 4) as usize;
    dst.clear();
    dst.reserve(total);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 4;
            dst.push(row[off + 2]); // B
            dst.push(row[off + 1]); // G
            dst.push(row[off]);     // R
            dst.push(0xFF);         // A (force opaque)
        }
    }
}

/// RGB565: memory layout [GGGBBBBB, RRRRRGGG] per pixel (little-endian u16)
/// Output BGRA
fn convert_rgb565_into(dst: &mut Vec<u8>, src: &[u8], width: u32, height: u32, pitch: u32) {
    let total = (width * height * 4) as usize;
    dst.clear();
    dst.reserve(total);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 2;
            let lo = row[off] as u16;
            let hi = row[off + 1] as u16;
            let pixel = lo | (hi << 8);
            let r = ((pixel >> 11) & 0x1F) as u8;
            let g = ((pixel >> 5) & 0x3F) as u8;
            let b = (pixel & 0x1F) as u8;
            dst.push((b << 3) | (b >> 2)); // B
            dst.push((g << 2) | (g >> 4)); // G
            dst.push((r << 3) | (r >> 2)); // R
            dst.push(0xFF);                // A
        }
    }
}
