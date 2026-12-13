//! Rectangle encodings for FramebufferUpdate: Raw, ZRLE and Tight.
//!
//! Tight is used only with JPEG (and solid fills), so it needs the client to
//! ask for a JPEG quality level. ZRLE is lossless and understood by nearly
//! every viewer. Raw is the fallback.

use anyhow::{Context, Result};
use flate2::{Compress, Compression, FlushCompress};
use jpeg_encoder::{ColorType, Encoder as JpegEncoder};

use super::server::{convert_row_into, ClientPixelFormat};
use crate::frame_diff::DirtyRect;

pub const ENC_RAW: i32 = 0;
pub const ENC_TIGHT: i32 = 7;
pub const ENC_ZRLE: i32 = 16;
/// Pseudo-encodings -32..=-23: JPEG quality level 0..=9.
const ENC_QUALITY_LEVEL_0: i32 = -32;
/// Pseudo-encodings -256..=-247: compression level 0..=9.
const ENC_COMPRESS_LEVEL_0: i32 = -256;

/// JPEG quality per Tight quality level (the values TigerVNC uses).
const JPEG_QUALITY: [u8; 10] = [15, 29, 41, 42, 62, 77, 79, 86, 92, 100];
/// zlib level when the client doesn't send one: cheap on small CPUs.
const DEFAULT_ZLIB_LEVEL: u32 = 1;
const ZRLE_TILE: usize = 64;
/// Widest rectangle Tight clients are required to accept.
const TIGHT_MAX_WIDTH: u16 = 2048;

/// What the client said in SetEncodings.
#[derive(Clone, Debug, Default)]
pub struct ClientEncodings {
    /// Real encodings in the client's order of preference.
    order: Vec<i32>,
    quality: Option<u8>,
    compress: Option<u8>,
}

impl ClientEncodings {
    pub fn from_list(list: &[i32]) -> Self {
        let mut encs = Self::default();
        for &e in list {
            match e {
                q if (ENC_QUALITY_LEVEL_0..=ENC_QUALITY_LEVEL_0 + 9).contains(&q) => {
                    encs.quality = Some((q - ENC_QUALITY_LEVEL_0) as u8);
                }
                c if (ENC_COMPRESS_LEVEL_0..=ENC_COMPRESS_LEVEL_0 + 9).contains(&c) => {
                    encs.compress = Some((c - ENC_COMPRESS_LEVEL_0) as u8);
                }
                e if e >= 0 => encs.order.push(e),
                _ => {}
            }
        }
        encs
    }

    /// The first encoding in the client's list that we can send.
    pub fn choose(&self, pf: &ClientPixelFormat) -> i32 {
        for &e in &self.order {
            match e {
                // JPEG needs a quality level and 8 bits per colour.
                ENC_TIGHT if self.quality.is_some() && is_rgb888(pf) => return ENC_TIGHT,
                ENC_ZRLE | ENC_RAW => return e,
                _ => {}
            }
        }
        ENC_RAW
    }

    pub fn name(encoding: i32) -> &'static str {
        match encoding {
            ENC_TIGHT => "Tight (JPEG)",
            ENC_ZRLE => "ZRLE",
            _ => "Raw",
        }
    }
}

fn is_rgb888(pf: &ClientPixelFormat) -> bool {
    pf.bpp == 32 && pf.depth == 24 && pf.red_max == 255 && pf.green_max == 255 && pf.blue_max == 255
}

/// Per-connection encoder state (ZRLE keeps one zlib stream per connection).
#[derive(Default)]
pub struct RectEncoder {
    zlib: Option<Compress>,
    tile: Vec<u8>,
    converted: Vec<u8>,
    pixels: Vec<u8>,
    zbuf: Vec<u8>,
    jpeg: Vec<u8>,
}

impl RectEncoder {
    /// Encode `rect` of a BGRA `frame` (row stride `stride` bytes), headers
    /// included, appending to `out`. Returns how many rectangles were written.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        out: &mut Vec<u8>,
        frame: &[u8],
        stride: usize,
        rect: &DirtyRect,
        pf: &ClientPixelFormat,
        encs: &ClientEncodings,
        encoding: i32,
    ) -> Result<u16> {
        match encoding {
            ENC_TIGHT => {
                let quality = JPEG_QUALITY[encs.quality.unwrap_or(6).min(9) as usize];
                self.tight(out, frame, stride, rect, quality)
            }
            ENC_ZRLE => {
                let level = encs.compress.map_or(DEFAULT_ZLIB_LEVEL, |c| c.min(9) as u32);
                self.zrle(out, frame, stride, rect, pf, level)?;
                Ok(1)
            }
            _ => {
                self.raw(out, frame, stride, rect, pf);
                Ok(1)
            }
        }
    }

    fn raw(
        &mut self,
        out: &mut Vec<u8>,
        frame: &[u8],
        stride: usize,
        rect: &DirtyRect,
        pf: &ClientPixelFormat,
    ) {
        rect_header(out, rect, ENC_RAW);
        let convert = !pf.matches_server_default();
        for row in rows(frame, stride, rect) {
            if convert {
                convert_row_into(row, pf, &mut self.converted);
                out.extend_from_slice(&self.converted);
            } else {
                out.extend_from_slice(row);
            }
        }
    }

    /// ZRLE: 64x64 tiles, each solid (subencoding 1) or raw CPIXELs
    /// (subencoding 0), all through the connection's zlib stream.
    fn zrle(
        &mut self,
        out: &mut Vec<u8>,
        frame: &[u8],
        stride: usize,
        rect: &DirtyRect,
        pf: &ClientPixelFormat,
        level: u32,
    ) -> Result<()> {
        let layout = CpixelLayout::new(pf);
        let convert = !pf.matches_server_default();
        let bpp = layout.bytes_pp;
        let (rx, ry) = (rect.x as usize, rect.y as usize);
        let (rw, rh) = (rect.width as usize, rect.height as usize);

        self.tile.clear();
        for ty in (0..rh).step_by(ZRLE_TILE) {
            let th = ZRLE_TILE.min(rh - ty);
            for tx in (0..rw).step_by(ZRLE_TILE) {
                let tw = ZRLE_TILE.min(rw - tx);
                // Client-format pixels of this tile, row after row.
                self.pixels.clear();
                for y in ry + ty..ry + ty + th {
                    let start = y * stride + (rx + tx) * 4;
                    let row = &frame[start..start + tw * 4];
                    if convert {
                        convert_row_into(row, pf, &mut self.converted);
                        self.pixels.extend_from_slice(&self.converted);
                    } else {
                        self.pixels.extend_from_slice(row);
                    }
                }
                let first = &self.pixels[..bpp];
                if self.pixels.chunks_exact(bpp).all(|p| p == first) {
                    self.tile.push(1);
                    self.tile.extend_from_slice(layout.cpixel(first));
                } else {
                    self.tile.push(0);
                    for p in self.pixels.chunks_exact(bpp) {
                        self.tile.extend_from_slice(layout.cpixel(p));
                    }
                }
            }
        }

        let z = self
            .zlib
            .get_or_insert_with(|| Compress::new(Compression::new(level), true));
        self.zbuf.clear();
        self.zbuf.reserve(self.tile.len() / 2 + 1024);
        let mut input = &self.tile[..];
        loop {
            if self.zbuf.capacity() - self.zbuf.len() < 1024 {
                self.zbuf.reserve(self.zbuf.capacity().max(4096));
            }
            let before_in = z.total_in();
            z.compress_vec(input, &mut self.zbuf, FlushCompress::Sync)
                .context("zlib")?;
            input = &input[(z.total_in() - before_in) as usize..];
            // The sync flush is complete once all input is in and the
            // output didn't fill the buffer.
            if input.is_empty() && self.zbuf.len() < self.zbuf.capacity() {
                break;
            }
        }

        rect_header(out, rect, ENC_ZRLE);
        out.extend_from_slice(&(self.zbuf.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.zbuf);
        Ok(())
    }

    /// Tight with JPEG for pictures and a fill for single-colour rectangles.
    fn tight(
        &mut self,
        out: &mut Vec<u8>,
        frame: &[u8],
        stride: usize,
        rect: &DirtyRect,
        quality: u8,
    ) -> Result<u16> {
        let mut count = 0;
        let mut x = rect.x;
        let end = rect.x + rect.width;
        while x < end {
            let part = DirtyRect {
                x,
                y: rect.y,
                width: TIGHT_MAX_WIDTH.min(end - x),
                height: rect.height,
            };
            count += self.tight_part(out, frame, stride, &part, quality)?;
            x += part.width;
        }
        Ok(count)
    }

    fn tight_part(
        &mut self,
        out: &mut Vec<u8>,
        frame: &[u8],
        stride: usize,
        rect: &DirtyRect,
        quality: u8,
    ) -> Result<u16> {
        let header_at = out.len();
        rect_header(out, rect, ENC_TIGHT);

        let first = {
            let start = rect.y as usize * stride + rect.x as usize * 4;
            [frame[start], frame[start + 1], frame[start + 2]]
        };
        let solid = rows(frame, stride, rect)
            .all(|row| row.chunks_exact(4).all(|p| p[..3] == first));
        if solid {
            // Fill: TPIXEL is R, G, B for 8-bit-per-colour formats.
            out.extend_from_slice(&[0x80, first[2], first[1], first[0]]);
            return Ok(1);
        }

        self.pixels.clear();
        for row in rows(frame, stride, rect) {
            self.pixels.extend_from_slice(row);
        }
        self.jpeg.clear();
        JpegEncoder::new(&mut self.jpeg, quality)
            .encode(&self.pixels, rect.width, rect.height, ColorType::Bgra)
            .context("JPEG encoding")?;

        if self.jpeg.len() > TIGHT_MAX_LEN && rect.height > 1 {
            // Too big for Tight's length field: send it as two halves.
            out.truncate(header_at);
            let top = rect.height / 2;
            let upper = DirtyRect { height: top, ..*rect };
            let lower = DirtyRect {
                y: rect.y + top,
                height: rect.height - top,
                ..*rect
            };
            return Ok(self.tight_part(out, frame, stride, &upper, quality)?
                + self.tight_part(out, frame, stride, &lower, quality)?);
        }

        out.push(0x90); // JPEG compression
        compact_len(out, self.jpeg.len());
        out.extend_from_slice(&self.jpeg);
        Ok(1)
    }
}

fn rect_header(out: &mut Vec<u8>, rect: &DirtyRect, encoding: i32) {
    out.extend_from_slice(&rect.x.to_be_bytes());
    out.extend_from_slice(&rect.y.to_be_bytes());
    out.extend_from_slice(&rect.width.to_be_bytes());
    out.extend_from_slice(&rect.height.to_be_bytes());
    out.extend_from_slice(&encoding.to_be_bytes());
}

/// The BGRA rows of `rect`.
fn rows<'a>(
    frame: &'a [u8],
    stride: usize,
    rect: &'a DirtyRect,
) -> impl Iterator<Item = &'a [u8]> + 'a {
    (rect.y as usize..rect.y as usize + rect.height as usize).map(move |y| {
        let start = y * stride + rect.x as usize * 4;
        &frame[start..start + rect.width as usize * 4]
    })
}

/// Largest length Tight's 3-byte compact length can carry.
const TIGHT_MAX_LEN: usize = (1 << 22) - 1;

/// Tight's compact length: 7 bits per byte (8 in the third), low bits first.
fn compact_len(out: &mut Vec<u8>, len: usize) {
    debug_assert!(len <= TIGHT_MAX_LEN);
    if len < 1 << 7 {
        out.push(len as u8);
    } else if len < 1 << 14 {
        out.extend_from_slice(&[(len as u8 & 0x7F) | 0x80, (len >> 7) as u8]);
    } else {
        out.extend_from_slice(&[
            (len as u8 & 0x7F) | 0x80,
            ((len >> 7) as u8 & 0x7F) | 0x80,
            (len >> 14) as u8,
        ]);
    }
}

/// Which bytes of a client-format pixel make up a ZRLE CPIXEL.
struct CpixelLayout {
    bytes_pp: usize,
    start: usize,
    len: usize,
}

impl CpixelLayout {
    fn new(pf: &ClientPixelFormat) -> Self {
        let bytes_pp = (pf.bpp / 8).max(1) as usize;
        let mask = (pf.red_max as u32) << pf.red_shift
            | (pf.green_max as u32) << pf.green_shift
            | (pf.blue_max as u32) << pf.blue_shift;
        // 3-byte CPIXEL: 32bpp, depth <= 24, colours in the low or high 3 bytes.
        if pf.bpp == 32 && pf.depth <= 24 {
            let low = mask & 0xFF00_0000 == 0;
            let high = mask & 0x0000_00FF == 0;
            if low {
                let start = if pf.big_endian { 1 } else { 0 };
                return Self { bytes_pp, start, len: 3 };
            }
            if high {
                let start = if pf.big_endian { 0 } else { 1 };
                return Self { bytes_pp, start, len: 3 };
            }
        }
        Self {
            bytes_pp,
            start: 0,
            len: bytes_pp,
        }
    }

    fn cpixel<'p>(&self, pixel: &'p [u8]) -> &'p [u8] {
        &pixel[self.start..self.start + self.len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_lengths() {
        let enc = |n| {
            let mut v = Vec::new();
            compact_len(&mut v, n);
            v
        };
        assert_eq!(enc(0x45), vec![0x45]);
        assert_eq!(enc(0x2AB), vec![0xAB, 0x05]);
        assert_eq!(enc(0x3FFFFF), vec![0xFF, 0xFF, 0xFF]);
        assert_eq!(enc(10000), vec![0x90, 0x4E]);
    }

    #[test]
    fn choose_follows_client_order() {
        let pf = ClientPixelFormat::server_default();
        let e = |l: &[i32]| ClientEncodings::from_list(l).choose(&pf);
        assert_eq!(e(&[7, 16, 0, -26]), ENC_TIGHT);
        // Tight without a quality level would need zlib Tight: skip it.
        assert_eq!(e(&[7, 16, 0]), ENC_ZRLE);
        assert_eq!(e(&[16, 7, -26]), ENC_ZRLE);
        assert_eq!(e(&[5, 2, 1]), ENC_RAW);
        assert_eq!(e(&[]), ENC_RAW);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// Rough numbers for a 1080p menu-like frame:
    /// cargo test --release encode_1080p -- --ignored --nocapture
    #[test]
    #[ignore]
    fn encode_1080p() {
        let (w, h) = (1920usize, 1080usize);
        let mut frame = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                // Dark gradient background, a lighter panel, "text" lines.
                let mut c = [(20 + y / 30) as u8, (25 + y / 40) as u8, (40 + x / 60) as u8];
                if (200..900).contains(&x) && (150..950).contains(&y) {
                    c = [60, 55, 50];
                    if (y / 40) % 2 == 0 && y % 40 > 10 && y % 40 < 30 && (x * 7 + y) % 11 < 6 {
                        c = [230, 230, 230];
                    }
                }
                frame[(y * w + x) * 4..][..4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        let rect = DirtyRect { x: 0, y: 0, width: w as u16, height: h as u16 };
        let pf = ClientPixelFormat::server_default();
        for (name, list) in [
            ("Raw", vec![ENC_RAW]),
            ("ZRLE", vec![ENC_ZRLE]),
            ("Tight q6", vec![ENC_TIGHT, ENC_QUALITY_LEVEL_0 + 6]),
            ("Tight q8", vec![ENC_TIGHT, ENC_QUALITY_LEVEL_0 + 8]),
        ] {
            let encs = ClientEncodings::from_list(&list);
            let enc = encs.choose(&pf);
            let mut e = RectEncoder::default();
            let mut out = Vec::new();
            let t = std::time::Instant::now();
            for _ in 0..5 {
                out.clear();
                e.encode(&mut out, &frame, w * 4, &rect, &pf, &encs, enc).unwrap();
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
            eprintln!("{name:9} {:>8} KB  {ms:6.1} ms", out.len() / 1024);
        }
    }
}
