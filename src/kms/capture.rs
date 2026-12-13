use std::ffi::c_void;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::ptr;

use anyhow::{bail, Context, Result};
use drm::control::{connector, crtc, framebuffer, plane, Device as ControlDevice};
use drm_fourcc::{DrmFourcc, DrmModifier};
use rustix::mm::{self, MapFlags, ProtFlags};

use super::card::Card;
use super::pixel_format;

use crate::frame_diff::DirtyTiles;

/// How the pixels of a scanout buffer are laid out in memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tiling {
    Linear,
    /// Intel X tiling: 512-byte x 8-row tiles (I915_FORMAT_MOD_X_TILED).
    IntelX,
}

const DRM_PLANE_TYPE_OVERLAY: u64 = 0;

/// Overlay planes of the card. Without the universal-planes client cap the
/// kernel lists only these, but check the "type" property to be sure.
///
/// Kodi (GBM) on Intel puts its GUI on an overlay plane and keeps the primary
/// plane for video, so with nothing playing the CRTC's own framebuffer is empty.
fn overlay_planes(card: &Card) -> Vec<plane::Handle> {
    let Ok(handles) = card.plane_handles() else {
        return Vec::new();
    };
    handles
        .into_iter()
        .filter(|&h| plane_type(card, h).unwrap_or(DRM_PLANE_TYPE_OVERLAY) == DRM_PLANE_TYPE_OVERLAY)
        .collect()
}

fn plane_type(card: &Card, plane: plane::Handle) -> Option<u64> {
    let props = card.get_properties(plane).ok()?;
    for (&id, &value) in props.iter() {
        if let Ok(info) = card.get_property(id) {
            if info.name().to_bytes() == b"type" {
                return Some(value);
            }
        }
    }
    None
}

/// The framebuffer to capture on a CRTC: the topmost overlay plane that is
/// showing something, otherwise the CRTC's primary framebuffer.
fn scanout_fb(
    card: &Card,
    crtc_h: crtc::Handle,
    crtc_info: &crtc::Info,
    overlays: &[plane::Handle],
) -> Option<framebuffer::Handle> {
    overlays
        .iter()
        .rev()
        .filter_map(|&p| card.get_plane(p).ok())
        .find(|p| p.crtc() == Some(crtc_h) && p.framebuffer().is_some())
        .and_then(|p| p.framebuffer())
        .or_else(|| crtc_info.framebuffer())
}

// struct dma_buf_sync from <linux/dma-buf.h>
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;
// _IOW('b', 0, struct dma_buf_sync)
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;

/// Bracket CPU reads of a PRIME-mapped buffer, so the kernel flushes stale
/// CPU cache lines (scanout buffers are not coherent with the CPU cache on
/// Intel). Best effort: drivers without CPU access hooks just return 0.
fn dmabuf_sync(fd: RawFd, flags: u64) {
    let arg: u64 = flags;
    unsafe {
        libc::ioctl(fd, DMA_BUF_IOCTL_SYNC as _, &arg as *const u64);
    }
}

fn exe_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<binary>".into())
}

/// Active output: connector -> encoder -> CRTC chain.
pub struct ActiveOutput {
    pub connector_name: String,
    pub crtc_handle: crtc::Handle,
    pub width: u32,
    pub height: u32,
    pub fb_handle: framebuffer::Handle,
}

/// Open the first DRI card that has connected outputs.
pub fn open_card() -> Result<(Card, Vec<ActiveOutput>)> {
    let mut entries: Vec<_> = fs::read_dir("/dev/dri")?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in &entries {
        let path = entry.path();
        let path_str = path.to_string_lossy();
        let card = match Card::open(&path_str) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("Cannot open {path_str}: {e}");
                continue;
            }
        };

        match probe_outputs(&card) {
            Ok(outputs) if !outputs.is_empty() => {
                tracing::info!(
                    "KMS: using {path_str} with {} active output(s)",
                    outputs.len()
                );
                return Ok((card, outputs));
            }
            Ok(_) => {
                tracing::debug!("{path_str}: no active outputs");
            }
            Err(e) => {
                tracing::debug!("{path_str}: probe failed: {e}");
            }
        }
    }

    bail!(
        "No DRI card with active outputs found. \
         Ensure /dev/dri/card* exists and the process has CAP_SYS_ADMIN \
         (try: sudo setcap cap_sys_admin+ep {})",
        exe_path()
    )
}

/// Open a specific DRI card by path.
pub fn open_card_path(path: &str) -> Result<(Card, Vec<ActiveOutput>)> {
    let card = Card::open(path).with_context(|| format!("Cannot open {path}"))?;
    let outputs = probe_outputs(&card)?;
    if outputs.is_empty() {
        bail!("{path}: no active outputs found");
    }
    tracing::info!("KMS: using {path} with {} active output(s)", outputs.len());
    Ok((card, outputs))
}

fn probe_outputs(card: &Card) -> Result<Vec<ActiveOutput>> {
    let res = card.resource_handles()?;
    let overlays = overlay_planes(card);
    let mut outputs = Vec::new();

    for &conn_h in res.connectors() {
        let conn = card.get_connector(conn_h, false)?;
        if conn.state() != connector::State::Connected {
            continue;
        }

        let enc_h = match conn.current_encoder() {
            Some(h) => h,
            None => continue,
        };
        let enc = card.get_encoder(enc_h)?;
        let crtc_h = match enc.crtc() {
            Some(h) => h,
            None => continue,
        };
        let crtc_info = card.get_crtc(crtc_h)?;
        let mode = match crtc_info.mode() {
            Some(m) => m,
            None => continue,
        };
        let fb_h = match scanout_fb(card, crtc_h, &crtc_info, &overlays) {
            Some(h) => h,
            None => continue,
        };

        // An overlay buffer can be smaller than the mode (Kodi's GUI is
        // limited to 1080p on 4K screens and scaled up), so size the output
        // after the buffer we will actually read.
        let (w, h) = if Some(fb_h) == crtc_info.framebuffer() {
            let (w, h) = mode.size();
            (w as u32, h as u32)
        } else {
            let size = card
                .get_planar_framebuffer(fb_h)
                .map(|i| i.size())
                .or_else(|_| card.get_framebuffer(fb_h).map(|i| i.size()));
            match size {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("{conn}: cannot read overlay framebuffer: {e}");
                    continue;
                }
            }
        };
        tracing::debug!(
            "{conn}: capturing {} framebuffer {fb_h:?} ({w}x{h})",
            if Some(fb_h) == crtc_info.framebuffer() { "primary" } else { "overlay" }
        );
        outputs.push(ActiveOutput {
            connector_name: format!("{conn}"),
            crtc_handle: crtc_h,
            width: w,
            height: h,
            fb_handle: fb_h,
        });
    }

    Ok(outputs)
}

// ---------------------------------------------------------------------------
// Persistent DRM capturer with mmap cache
// ---------------------------------------------------------------------------

const MAX_CACHE_ENTRIES: usize = 4;

struct CachedBuffer {
    fb_key: u32,
    gem_handle: drm::buffer::Handle,
    ptr: *mut c_void,
    size: usize,
    format: DrmFourcc,
    pitch: u32,
    tiling: Tiling,
    prime_fd: Option<OwnedFd>,
}

pub struct Capturer {
    card: Card,
    crtc_handle: crtc::Handle,
    default_fb: framebuffer::Handle,
    overlays: Vec<plane::Handle>,
    width: u32,
    height: u32,
    use_fb2: Option<bool>,
    use_prime: Option<bool>,
    cache: Vec<CachedBuffer>,
    last_fb_key: Option<u32>,
    /// Scratch for a tiled buffer rearranged into linear rows.
    detiled: Vec<u8>,
    /// Scratch for a frame converted to BGRA before diffing.
    converted: Vec<u8>,
}

// SAFETY: The mmap pointers in CachedBuffer are read-only and their backing
// resources (prime fd or card fd) are kept alive by Capturer.
unsafe impl Send for Capturer {}

impl Capturer {
    pub fn new(card: Card, output: &ActiveOutput) -> Self {
        Self {
            crtc_handle: output.crtc_handle,
            default_fb: output.fb_handle,
            overlays: overlay_planes(&card),
            width: output.width,
            height: output.height,
            use_fb2: None,
            use_prime: None,
            cache: Vec::new(),
            last_fb_key: None,
            detiled: Vec::new(),
            converted: Vec::new(),
            card,
        }
    }

    /// Capture a frame into a caller-provided buffer.
    /// Returns `true` if a new frame was captured, `false` if unchanged.
    ///
    /// When `dirty_tiles` is provided AND the buffer already contains a previous
    /// frame (same size), uses incremental tile-by-tile copy for direct-copy
    /// formats (XRGB8888/ARGB8888). Only changed tiles are copied and marked
    /// dirty, avoiding the full-frame memcpy + separate memcmp.
    pub fn capture_into(
        &mut self,
        dst: &mut Vec<u8>,
        force: bool,
        dirty_tiles: Option<&DirtyTiles>,
    ) -> Result<bool> {
        let crtc_info = self
            .card
            .get_crtc(self.crtc_handle)
            .context("Failed to get CRTC")?;
        let fb_handle = scanout_fb(&self.card, self.crtc_handle, &crtc_info, &self.overlays)
            .unwrap_or(self.default_fb);
        let fb_key = u32::from(fb_handle);

        // Skip capture if fb_handle hasn't changed (same page-flip buffer)
        if !force && self.last_fb_key == Some(fb_key) {
            return Ok(false);
        }
        self.last_fb_key = Some(fb_key);

        // Get the current GEM handle (the true identity of the buffer)
        let current_gem = self.get_gem_handle(fb_handle)?;

        // Cache lookup by GEM handle — supports double/triple buffering where
        // the same fb_handle maps to rotating GEM objects.
        if let Some(idx) = self.cache.iter().position(|e| e.gem_handle == current_gem) {
            // Update fb_key in case it changed (fb_handle recycling detection)
            self.cache[idx].fb_key = fb_key;
            let entry = &self.cache[idx];
            let raw =
                unsafe { std::slice::from_raw_parts(entry.ptr.cast::<u8>(), entry.size) };
            let (format, pitch, tiling) = (entry.format, entry.pitch, entry.tiling);
            let prime_fd = entry.prime_fd.as_ref().map(|f| f.as_raw_fd());
            return self.deliver(dst, raw, format, pitch, tiling, prime_fd, false, dirty_tiles);
        }

        // Cache miss — map the buffer
        let entry = self.map_buffer(fb_handle)?;
        let raw = unsafe { std::slice::from_raw_parts(entry.ptr.cast::<u8>(), entry.size) };
        let prime_fd = entry.prime_fd.as_ref().map(|f| f.as_raw_fd());
        let result = self.deliver(
            dst,
            raw,
            entry.format,
            entry.pitch,
            entry.tiling,
            prime_fd,
            true,
            dirty_tiles,
        );

        // Evict oldest entry if cache is full
        if self.cache.len() >= MAX_CACHE_ENTRIES {
            let evicted = self.cache.remove(0);
            self.evict_entry(evicted);
        }
        self.cache.push(entry);

        result
    }

    /// Turn a mapped buffer into a BGRA frame in `dst`: untile it if needed,
    /// then copy or convert, marking only the tiles that changed where possible.
    #[allow(clippy::too_many_arguments)]
    fn deliver(
        &mut self,
        dst: &mut Vec<u8>,
        raw: &[u8],
        format: DrmFourcc,
        pitch: u32,
        tiling: Tiling,
        prime_fd: Option<RawFd>,
        fresh_buffer: bool,
        dirty_tiles: Option<&DirtyTiles>,
    ) -> Result<bool> {
        if let Some(fd) = prime_fd {
            dmabuf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        }
        let mut detiled = std::mem::take(&mut self.detiled);
        let src: &[u8] = match tiling {
            Tiling::Linear => raw,
            Tiling::IntelX => {
                pixel_format::detile_intel_x(&mut detiled, raw, pitch, self.height);
                &detiled
            }
        };
        let result = if !pixel_format::is_direct_copy(format) {
            self.convert_diffed(dst, src, format, pitch, dirty_tiles)
        } else if fresh_buffer {
            self.convert_full(dst, src, format, pitch, dirty_tiles)
        } else {
            self.convert_or_incremental(dst, src, format, pitch, dirty_tiles)
        };
        self.detiled = detiled;
        if let Some(fd) = prime_fd {
            dmabuf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        }
        result
    }

    /// For formats that need per-pixel conversion: convert into scratch, then
    /// copy only the tiles that differ from the previous frame.
    fn convert_diffed(
        &mut self,
        dst: &mut Vec<u8>,
        src: &[u8],
        format: DrmFourcc,
        pitch: u32,
        dirty_tiles: Option<&DirtyTiles>,
    ) -> Result<bool> {
        let expected_size = (self.width * self.height * 4) as usize;
        let Some(dt) = dirty_tiles.filter(|_| dst.len() == expected_size) else {
            return self.convert_full(dst, src, format, pitch, dirty_tiles);
        };
        let mut converted = std::mem::take(&mut self.converted);
        let result = pixel_format::convert_to_bgra_into(
            &mut converted,
            src,
            self.width,
            self.height,
            pitch,
            format,
        )
        .map(|()| {
            pixel_format::copy_rows_incremental(
                dst,
                &converted,
                self.width,
                self.height,
                self.width * 4,
                dt,
            )
        });
        self.converted = converted;
        result.map_err(|e| anyhow::anyhow!(e))
    }

    /// Try incremental copy if possible, otherwise fall back to full copy.
    fn convert_or_incremental(
        &self,
        dst: &mut Vec<u8>,
        raw: &[u8],
        format: DrmFourcc,
        pitch: u32,
        dirty_tiles: Option<&DirtyTiles>,
    ) -> Result<bool> {
        let expected_size = (self.width * self.height * 4) as usize;

        // Incremental path: direct-copy format + warm buffer + dirty_tiles available
        if let Some(dt) = dirty_tiles {
            if pixel_format::is_direct_copy(format) && dst.len() == expected_size {
                let changed = pixel_format::copy_rows_incremental(
                    dst, raw, self.width, self.height, pitch, dt,
                );
                return Ok(changed);
            }
        }

        // Full copy fallback
        self.convert_full(dst, raw, format, pitch, dirty_tiles)
    }

    /// Full pixel format conversion. Marks all tiles dirty.
    fn convert_full(
        &self,
        dst: &mut Vec<u8>,
        raw: &[u8],
        format: DrmFourcc,
        pitch: u32,
        dirty_tiles: Option<&DirtyTiles>,
    ) -> Result<bool> {
        pixel_format::convert_to_bgra_into(dst, raw, self.width, self.height, pitch, format)
            .map_err(|e| anyhow::anyhow!(e))?;
        if let Some(dt) = dirty_tiles {
            dt.set_all();
        }
        Ok(true)
    }

    /// Capture a frame. If `force` is true, always capture regardless of fb_handle.
    pub fn capture(&mut self, force: bool) -> Result<Option<Vec<u8>>> {
        let mut dst = Vec::new();
        if self.capture_into(&mut dst, force, None)? {
            Ok(Some(dst))
        } else {
            Ok(None)
        }
    }

    /// Get the current GEM handle for a framebuffer, to detect fb_handle recycling.
    fn get_gem_handle(&self, fb_handle: framebuffer::Handle) -> Result<drm::buffer::Handle> {
        match self.use_fb2 {
            Some(true) | None => {
                if let Ok(info) = self.card.get_planar_framebuffer(fb_handle) {
                    if let Some(gem) = info.buffers()[0] {
                        return Ok(gem);
                    }
                }
                if self.use_fb2 == Some(true) {
                    bail!("GET_FB2 failed for gem handle query");
                }
            }
            Some(false) => {}
        }
        let info = self
            .card
            .get_framebuffer(fb_handle)
            .context("GET_FB failed for gem handle query")?;
        info.buffer().context("No buffer handle from GET_FB")
    }

    fn map_buffer(&mut self, fb_handle: framebuffer::Handle) -> Result<CachedBuffer> {
        // Try FB2 first (gives pixel format), latch choice after first success/failure
        match self.use_fb2 {
            Some(true) | None => match self.map_fb2(fb_handle) {
                Ok(entry) => {
                    self.use_fb2 = Some(true);
                    return Ok(entry);
                }
                Err(e) => {
                    if self.use_fb2 == Some(true) {
                        return Err(e);
                    }
                    tracing::debug!("GET_FB2 failed ({e}), trying GET_FB");
                }
            },
            Some(false) => {}
        }

        let entry = self.map_fb1(fb_handle)?;
        self.use_fb2 = Some(false);
        Ok(entry)
    }

    fn map_fb2(&mut self, fb_handle: framebuffer::Handle) -> Result<CachedBuffer> {
        let info = self
            .card
            .get_planar_framebuffer(fb_handle)
            .context("GET_FB2 failed")?;

        let pitch = info.pitches()[0];
        let tiling = match info.modifier() {
            None | Some(DrmModifier::Linear) => Tiling::Linear,
            Some(DrmModifier::I915_x_tiled) => {
                if pitch % 512 != 0 {
                    bail!("X-tiled framebuffer with pitch {pitch}, not a multiple of 512");
                }
                Tiling::IntelX
            }
            Some(modifier) => bail!(
                "Framebuffer has modifier {modifier:?}; only linear and \
                 Intel X-tiled buffers can be read via mmap"
            ),
        };

        let (fb_w, fb_h) = info.size();
        if fb_w < self.width || fb_h < self.height {
            bail!(
                "Framebuffer is {fb_w}x{fb_h}, smaller than the {}x{} output \
                 (resolution changed? restart kmsvnc)",
                self.width,
                self.height
            );
        }

        let gem_handle = info.buffers()[0].context("No buffer handle in framebuffer")?;
        let format = info.pixel_format();
        tracing::debug!(
            "FB2: format={format:?}, pitch={pitch}, modifier={:?}",
            info.modifier()
        );

        self.map_gem_cached(fb_handle, gem_handle, pitch, format, tiling)
    }

    fn map_fb1(&mut self, fb_handle: framebuffer::Handle) -> Result<CachedBuffer> {
        let info = self
            .card
            .get_framebuffer(fb_handle)
            .context("GET_FB failed")?;

        let gem_handle = info.buffer().with_context(|| {
            format!(
                "No buffer handle from GET_FB. \
                 CAP_SYS_ADMIN is required (try: sudo setcap cap_sys_admin+ep {})",
                exe_path()
            )
        })?;

        let pitch = info.pitch();
        let bpp = info.bpp();
        let depth = info.depth();

        let format = match (bpp, depth) {
            (32, 24) => DrmFourcc::Xrgb8888,
            (32, 32) => DrmFourcc::Argb8888,
            (16, 16) => DrmFourcc::Rgb565,
            _ => bail!("Unsupported framebuffer format: {bpp}bpp depth={depth}"),
        };

        self.map_gem_cached(fb_handle, gem_handle, pitch, format, Tiling::Linear)
    }

    fn map_gem_cached(
        &mut self,
        fb_handle: framebuffer::Handle,
        gem_handle: drm::buffer::Handle,
        pitch: u32,
        format: DrmFourcc,
        tiling: Tiling,
    ) -> Result<CachedBuffer> {
        // A tiled buffer covers whole tile rows (8 for X tiling).
        let rows = match tiling {
            Tiling::Linear => self.height,
            Tiling::IntelX => self.height.div_ceil(8) * 8,
        };
        let size = (rows as usize) * (pitch as usize);
        let fb_key = u32::from(fb_handle);

        // Try PRIME first, latch choice after first success/failure
        match self.use_prime {
            Some(true) | None => {
                match self.map_prime_cached(fb_key, gem_handle, size, format, pitch, tiling) {
                    Ok(entry) => {
                        self.use_prime = Some(true);
                        return Ok(entry);
                    }
                    Err(e) => {
                        if self.use_prime == Some(true) {
                            return Err(e);
                        }
                        tracing::debug!("PRIME mmap failed ({e}), trying dumb buffer mmap");
                    }
                }
            }
            Some(false) => {}
        }

        let entry = self.map_dumb_cached(fb_key, gem_handle, size, format, pitch, tiling)?;
        self.use_prime = Some(false);
        Ok(entry)
    }

    fn map_prime_cached(
        &self,
        fb_key: u32,
        gem_handle: drm::buffer::Handle,
        size: usize,
        format: DrmFourcc,
        pitch: u32,
        tiling: Tiling,
    ) -> Result<CachedBuffer> {
        let prime_fd: OwnedFd = self
            .card
            .buffer_to_prime_fd(gem_handle, drm::RDWR)
            .context("PRIME export failed")?;

        let ptr = unsafe {
            mm::mmap(
                ptr::null_mut(),
                size,
                ProtFlags::READ,
                MapFlags::SHARED,
                &prime_fd,
                0,
            )
            .context("PRIME mmap failed")?
        };

        Ok(CachedBuffer {
            fb_key,
            gem_handle,
            ptr,
            size,
            format,
            pitch,
            tiling,
            prime_fd: Some(prime_fd),
        })
    }

    fn map_dumb_cached(
        &self,
        fb_key: u32,
        gem_handle: drm::buffer::Handle,
        size: usize,
        format: DrmFourcc,
        pitch: u32,
        tiling: Tiling,
    ) -> Result<CachedBuffer> {
        let map_result =
            drm_ffi::mode::dumbbuffer::map(self.card.as_fd(), u32::from(gem_handle), 0, 0)
                .context("DRM_IOCTL_MODE_MAP_DUMB failed")?;

        let ptr = unsafe {
            mm::mmap(
                ptr::null_mut(),
                size,
                ProtFlags::READ,
                MapFlags::SHARED,
                self.card.as_fd(),
                map_result.offset,
            )
            .context("dumb buffer mmap failed")?
        };

        Ok(CachedBuffer {
            fb_key,
            gem_handle,
            ptr,
            size,
            format,
            pitch,
            tiling,
            prime_fd: None,
        })
    }

    fn evict_entry(&self, entry: CachedBuffer) {
        unsafe {
            let _ = mm::munmap(entry.ptr, entry.size);
        }
        let _ = self.card.close_buffer(entry.gem_handle);
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        for entry in self.cache.drain(..) {
            unsafe {
                let _ = mm::munmap(entry.ptr, entry.size);
            }
            let _ = self.card.close_buffer(entry.gem_handle);
        }
    }
}
