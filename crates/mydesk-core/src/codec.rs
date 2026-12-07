//! Tile-based screen codec.
//!
//! The screen is split into 64×64 tiles; only tiles whose content hash changed are sent.
//! Flat tiles become a single colour, tiles that compress well losslessly (text, UI) use
//! LZ4, everything else (photos, gradients) uses JPEG with an adaptive quality.

use anyhow::{bail, ensure, Context, Result};
use mydesk_proto::messages::{Tile, TileEncoding, VideoFrame};
use xxhash_rust::xxh3::xxh3_64;

use crate::platform::Frame;

pub const TILE_SIZE: u32 = 64;
pub const DEFAULT_QUALITY: u8 = 70;
pub const MIN_QUALITY: u8 = 35;
pub const MAX_QUALITY: u8 = 85;

pub struct TileEncoder {
    width: u32,
    height: u32,
    hashes: Vec<Option<u64>>,
    buf: Vec<u8>,
}

impl Default for TileEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TileEncoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            hashes: Vec::new(),
            buf: Vec::new(),
        }
    }

    /// Forgets the previous frame so the next `encode` sends every tile.
    pub fn reset(&mut self) {
        self.hashes.iter_mut().for_each(|h| *h = None);
    }

    /// Returns the tiles that changed since the previous call.
    pub fn encode(&mut self, frame: &Frame, quality: u8) -> Result<Vec<Tile>> {
        ensure!(
            frame.stride >= frame.width as usize * 4
                && frame.data.len() >= frame.stride * frame.height as usize,
            "frame buffer too small"
        );
        if frame.width != self.width || frame.height != self.height {
            self.width = frame.width;
            self.height = frame.height;
            let n = (tiles_along(frame.width) * tiles_along(frame.height)) as usize;
            self.hashes = vec![None; n];
        }
        let cols = tiles_along(frame.width);
        let mut tiles = Vec::new();
        for ty in 0..tiles_along(frame.height) {
            for tx in 0..cols {
                let x = tx * TILE_SIZE;
                let y = ty * TILE_SIZE;
                let w = TILE_SIZE.min(frame.width - x);
                let h = TILE_SIZE.min(frame.height - y);
                copy_tile(frame, x, y, w, h, &mut self.buf);
                let hash = xxh3_64(&self.buf);
                let slot = &mut self.hashes[(ty * cols + tx) as usize];
                if *slot == Some(hash) {
                    continue;
                }
                *slot = Some(hash);
                let (encoding, data) = encode_tile(&self.buf, w, h, quality)?;
                tiles.push(Tile {
                    x,
                    y,
                    width: w,
                    height: h,
                    encoding,
                    data,
                });
            }
        }
        Ok(tiles)
    }
}

fn tiles_along(len: u32) -> u32 {
    len.div_ceil(TILE_SIZE)
}

fn copy_tile(frame: &Frame, x: u32, y: u32, w: u32, h: u32, out: &mut Vec<u8>) {
    out.clear();
    let row = (w * 4) as usize;
    for line in y..y + h {
        let start = line as usize * frame.stride + x as usize * 4;
        out.extend_from_slice(&frame.data[start..start + row]);
    }
}

fn encode_tile(bgra: &[u8], w: u32, h: u32, quality: u8) -> Result<(TileEncoding, Vec<u8>)> {
    let (pixels, _) = bgra.as_chunks::<4>();
    let first = pixels[0];
    if pixels.iter().all(|p| *p == first) {
        return Ok((TileEncoding::Solid, first.to_vec()));
    }
    let lz = lz4_flex::compress_prepend_size(bgra);
    if lz.len() <= bgra.len() / 6 {
        return Ok((TileEncoding::Lz4Bgra, lz));
    }
    let mut jpeg = Vec::with_capacity(bgra.len() / 8);
    jpeg_encoder::Encoder::new(&mut jpeg, quality)
        .encode(bgra, w as u16, h as u16, jpeg_encoder::ColorType::Bgra)
        .context("jpeg encode")?;
    // Fall back to lossless when JPEG does not win anyway.
    if jpeg.len() >= lz.len() {
        return Ok((TileEncoding::Lz4Bgra, lz));
    }
    Ok((TileEncoding::Jpeg, jpeg))
}

/// Controller-side reconstruction of the remote screen in RGBA.
#[derive(Default)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Bounding box of changed pixels since the last `take_dirty`: (x0, y0, x1, y1).
    dirty: Option<(u32, u32, u32, u32)>,
    resized: bool,
}

/// What changed in the framebuffer since the previous `take_dirty`.
pub enum Dirty {
    None,
    /// The size changed: upload the whole image.
    Full,
    Rect {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
}

impl FrameBuffer {
    pub fn apply(&mut self, frame: &VideoFrame) -> Result<()> {
        ensure!(
            frame.width > 0 && frame.height > 0 && frame.width <= 16384 && frame.height <= 16384,
            "invalid frame size"
        );
        if frame.width != self.width || frame.height != self.height {
            self.width = frame.width;
            self.height = frame.height;
            self.rgba = vec![0; (frame.width * frame.height * 4) as usize];
            self.resized = true;
        }
        for tile in &frame.tiles {
            self.apply_tile(tile)?;
            let (x1, y1) = (tile.x + tile.width, tile.y + tile.height);
            self.dirty = Some(match self.dirty {
                None => (tile.x, tile.y, x1, y1),
                Some((a, b, c, d)) => (a.min(tile.x), b.min(tile.y), c.max(x1), d.max(y1)),
            });
        }
        Ok(())
    }

    fn apply_tile(&mut self, t: &Tile) -> Result<()> {
        ensure!(
            t.width > 0
                && t.height > 0
                && t.x.checked_add(t.width).is_some_and(|v| v <= self.width)
                && t.y.checked_add(t.height).is_some_and(|v| v <= self.height),
            "tile out of bounds"
        );
        let pixels = (t.width * t.height) as usize;
        match t.encoding {
            TileEncoding::Solid => {
                ensure!(t.data.len() == 4, "bad solid tile");
                let px = [t.data[2], t.data[1], t.data[0], 255];
                self.write_rows(t, |row, out| {
                    let _ = row;
                    for p in out.as_chunks_mut::<4>().0 {
                        *p = px;
                    }
                });
            }
            TileEncoding::Lz4Bgra => {
                let bgra = lz4_flex::decompress_size_prepended(&t.data).context("lz4 tile")?;
                ensure!(bgra.len() == pixels * 4, "bad lz4 tile size");
                let w = t.width as usize * 4;
                self.write_rows(t, |row, out| {
                    let src = &bgra[row * w..(row + 1) * w];
                    for (o, s) in out
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        *o = [s[2], s[1], s[0], 255];
                    }
                });
            }
            TileEncoding::Jpeg => {
                let mut dec = jpeg_decoder::Decoder::new(&t.data[..]);
                let data = dec.decode().context("jpeg tile")?;
                let info = dec.info().context("jpeg info")?;
                ensure!(
                    u32::from(info.width) == t.width && u32::from(info.height) == t.height,
                    "jpeg tile size mismatch"
                );
                let w = t.width as usize;
                match info.pixel_format {
                    jpeg_decoder::PixelFormat::RGB24 => {
                        ensure!(data.len() == pixels * 3, "bad jpeg data");
                        self.write_rows(t, |row, out| {
                            let src = &data[row * w * 3..(row + 1) * w * 3];
                            let src = src.as_chunks::<3>().0;
                            for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                                *o = [s[0], s[1], s[2], 255];
                            }
                        });
                    }
                    jpeg_decoder::PixelFormat::L8 => {
                        ensure!(data.len() == pixels, "bad jpeg data");
                        self.write_rows(t, |row, out| {
                            let src = &data[row * w..(row + 1) * w];
                            for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                                *o = [*s, *s, *s, 255];
                            }
                        });
                    }
                    other => bail!("unsupported jpeg pixel format {other:?}"),
                }
            }
        }
        Ok(())
    }

    fn write_rows(&mut self, t: &Tile, mut f: impl FnMut(usize, &mut [u8])) {
        let stride = self.width as usize * 4;
        for row in 0..t.height as usize {
            let start = (t.y as usize + row) * stride + t.x as usize * 4;
            f(row, &mut self.rgba[start..start + t.width as usize * 4]);
        }
    }

    pub fn take_dirty(&mut self) -> Dirty {
        let dirty = self.dirty.take();
        if std::mem::take(&mut self.resized) {
            return Dirty::Full;
        }
        match dirty {
            None => Dirty::None,
            Some((x0, y0, x1, y1)) => Dirty::Rect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            },
        }
    }

    /// Copies a sub-rectangle as tightly packed RGBA.
    pub fn sub_image(&self, x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        let stride = self.width as usize * 4;
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for row in y..y + height {
            let start = row as usize * stride + x as usize * 4;
            out.extend_from_slice(&self.rgba[start..start + width as usize * 4]);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Frame {
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&f(x, y));
            }
        }
        Frame {
            width: w,
            height: h,
            stride: (w * 4) as usize,
            data,
        }
    }

    #[test]
    fn lossless_roundtrip_and_dedup() {
        // Flat areas and a sharp pattern: should be Solid / LZ4 and decode exactly.
        let f = frame(150, 70, |x, y| {
            if x < 64 {
                [10, 20, 30, 255]
            } else {
                let v = if (x / 4 + y / 4) % 2 == 0 { 0 } else { 255 };
                [v, v, v, 255]
            }
        });
        let mut enc = TileEncoder::new();
        let tiles = enc.encode(&f, 70).unwrap();
        assert_eq!(tiles.len(), 3 * 2);
        assert!(tiles.iter().any(|t| t.encoding == TileEncoding::Solid));
        assert!(tiles.iter().all(|t| t.encoding != TileEncoding::Jpeg));
        let mut fb = FrameBuffer::default();
        fb.apply(&VideoFrame {
            seq: 1,
            width: 150,
            height: 70,
            tiles,
        })
        .unwrap();
        for y in 0..70 {
            for x in 0..150 {
                let i = ((y * 150 + x) * 4) as usize;
                let s = &f.data[i..i + 4];
                assert_eq!(&fb.rgba[i..i + 4], &[s[2], s[1], s[0], 255]);
            }
        }
        assert!(matches!(fb.take_dirty(), Dirty::Full));
        // Unchanged frame -> no tiles.
        assert!(enc.encode(&f, 70).unwrap().is_empty());
        enc.reset();
        assert_eq!(enc.encode(&f, 70).unwrap().len(), 6);
    }

    #[test]
    fn noisy_tiles_use_jpeg() {
        let f = frame(64, 64, |x, y| {
            let v = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) as u8;
            [v, v.wrapping_mul(3), v.wrapping_add(x as u8), 255]
        });
        let mut enc = TileEncoder::new();
        let tiles = enc.encode(&f, 60).unwrap();
        assert_eq!(tiles.len(), 1);
        let mut fb = FrameBuffer::default();
        fb.apply(&VideoFrame {
            seq: 1,
            width: 64,
            height: 64,
            tiles,
        })
        .unwrap();
        assert_eq!(fb.rgba.len(), 64 * 64 * 4);
    }

    #[test]
    fn rejects_out_of_bounds_tiles() {
        let mut fb = FrameBuffer::default();
        let bad = VideoFrame {
            seq: 1,
            width: 10,
            height: 10,
            tiles: vec![Tile {
                x: 8,
                y: 0,
                width: 4,
                height: 4,
                encoding: TileEncoding::Solid,
                data: vec![0, 0, 0, 0],
            }],
        };
        assert!(fb.apply(&bad).is_err());
    }
}
