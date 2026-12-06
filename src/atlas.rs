//! CPU-built textures: the minimap atlas (every file's text, downsampled) and
//! a signed-distance-field atlas of monospace glyphs.

use crate::layout::{Layout, COL_CHARS, LINE_H};
use crate::overlay::{mark_palette, Overlay, M_NONE};
use crate::scan::{SourceFile, GLYPH_OTHER};

pub struct Image {
    pub width: usize,
    pub height: usize,
    /// 0xAARRGGBB per texel, premultiplied alpha.
    pub data: Vec<u32>,
}

fn pack(c: [f32; 3], a: f32) -> u32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    (b(a) << 24) | (b(c[0]) << 16) | (b(c[1]) << 8) | b(c[2])
}

/// The packer gives up once the texel has grown this large: every tile's
/// width and height are already clamped near their 2-texel padding floor by
/// then, so a larger texel cannot shrink the packed layout any further.
const MAX_TEXEL: f32 = 4096.0;

/// The smallest atlas this packer will attempt. Below this, `height`'s
/// rounding to a multiple of 64 has no room to stay within `max_size`, and a
/// handful of files already cannot share even one packed row.
const MIN_ATLAS_SIZE: usize = 64;

/// Packs every file's minimap into one atlas no larger than `max_size`²,
/// choosing the finest texel size (in world units) that fits. Writes each
/// file's normalised uv rectangle into the layout. `mip_levels` reserves room
/// for that many levels of [`append_mip_levels`], so building the chain later
/// does not reallocate the atlas.
///
/// Fails rather than silently exceeding the bound: a `max_size` below
/// [`MIN_ATLAS_SIZE`] (`0` included) is rejected up front, and if no texel up
/// to [`MAX_TEXEL`] packs every file's minimum (2-texel-padded) tile within
/// `max_size`, packing stops and reports it instead of returning an atlas
/// taller than promised.
pub fn build_minimap(
    layout: &mut Layout,
    sources: &[SourceFile],
    palette: &[[f32; 3]],
    overlay: &Overlay,
    max_size: usize,
    mip_levels: usize,
) -> Result<(Image, f32), String> {
    if max_size < MIN_ATLAS_SIZE {
        return Err(format!(
            "atlas size {max_size} is below the minimum of {MIN_ATLAS_SIZE}"
        ));
    }
    let mut order: Vec<usize> = (0..layout.files.len()).collect();
    order.sort_by(|a, b| {
        layout.files[*b]
            .tile
            .h
            .partial_cmp(&layout.files[*a].tile.h)
            .unwrap()
    });
    let mut placed = Vec::new();
    let mut texel;
    let mut height;
    let mut t = 1.0f32;
    loop {
        placed.clear();
        let (mut x, mut y, mut row_h) = (0usize, 0usize, 0usize);
        // A tile wider than max_size can never be placed in any row at this
        // texel (clamping x would just crop it), so this texel is rejected
        // outright rather than packed with an overflowing row.
        let mut every_tile_fits = true;
        for &f in &order {
            let r = layout.files[f].tile;
            let w = (r.w / t).ceil() as usize + 2;
            let h = (r.h / t).ceil() as usize + 2;
            if w > max_size {
                every_tile_fits = false;
                break;
            }
            if x + w > max_size {
                x = 0;
                y += row_h;
                row_h = 0;
            }
            placed.push((f, x, y, w, h));
            x += w;
            row_h = row_h.max(h);
        }
        height = y + row_h;
        texel = t;
        if every_tile_fits && height <= max_size {
            break;
        }
        if t >= MAX_TEXEL {
            return Err(format!(
                "{} files do not fit a {max_size}x{max_size} atlas even at texel {MAX_TEXEL}",
                order.len()
            ));
        }
        t = (t * 1.5).min(MAX_TEXEL);
    }
    let width = max_size;
    // Keep within the promised bound: round up to a 64-texel boundary only
    // when that still fits, instead of letting the rounding itself push a
    // packed height that fit `max_size` back over it (e.g. max_size=1000,
    // packed height 990 must not become 1024).
    let height = height.next_multiple_of(64).min(max_size);
    let mut data = Vec::with_capacity(width * height + mip_chain_extra(width, height, mip_levels));
    data.resize(width * height, 0u32);

    // Rasterise files in parallel; each thread writes to its own buffers.
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let chunk = placed.len().div_ceil(threads).max(1);
    // (file, atlas x, atlas y, width, texels) per rasterised file.
    type Rastered = (usize, usize, usize, usize, Vec<u32>);
    let results: Vec<Vec<Rastered>> = std::thread::scope(|s| {
        let handles: Vec<_> = placed
            .chunks(chunk)
            .map(|part| {
                let layout = &*layout;
                let src_of = Source {
                    layout,
                    sources,
                    palette,
                    overlay,
                };
                s.spawn(move || {
                    part.iter()
                        .map(|&(f, x, y, w, h)| (f, x, y, w, raster_file(src_of, f, w, h, texel)))
                        .collect()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (f, x, y, w, img) in results.into_iter().flatten() {
        let h = img.len() / w;
        for row in 0..h {
            let dst = (y + row) * width + x;
            data[dst..dst + w].copy_from_slice(&img[row * w..(row + 1) * w]);
        }
        let r = layout.files[f].tile;
        layout.files[f].uv = [
            (x as f32 + 1.0) / width as f32,
            (y as f32 + 1.0) / height as f32,
            (x as f32 + 1.0 + r.w / texel) / width as f32,
            (y as f32 + 1.0 + r.h / texel) / height as f32,
        ];
    }
    Ok((
        Image {
            width,
            height,
            data,
        },
        texel,
    ))
}

/// Everything a file's minimap is rasterised from, other than its own size.
#[derive(Clone, Copy)]
struct Source<'a> {
    layout: &'a Layout,
    sources: &'a [SourceFile],
    palette: &'a [[f32; 3]],
    overlay: &'a Overlay,
}

fn raster_file(src_of: Source, f: usize, w: usize, h: usize, texel: f32) -> Vec<u32> {
    let Source {
        layout,
        sources,
        palette,
        overlay,
    } = src_of;
    let node = &layout.files[f];
    let src = &sources[node.file];
    let marks = mark_palette();
    let mut acc = vec![[0f32; 4]; w * h];
    for i in 0..src.line_count() {
        let mark = overlay.mark(node.file, i);
        let (x0, z0) = node.char_pos(i);
        let (x0, z0) = (x0 - node.tile.x, z0 - node.tile.z);
        let ty = 1 + ((z0 + LINE_H * 0.5) / texel) as usize;
        let (text, class) = src.line(i);
        for (c, (&ch, &k)) in text.iter().zip(class).enumerate().take(COL_CHARS) {
            if ch == b' ' {
                continue;
            }
            let tx = 1 + ((x0 + c as f32 + 0.5) / texel) as usize;
            let a = &mut acc[ty.min(h - 1) * w + tx.min(w - 1)];
            let p = if mark == M_NONE {
                palette[k as usize]
            } else {
                marks[mark as usize]
            };
            a[0] += p[0];
            a[1] += p[1];
            a[2] += p[2];
            a[3] += 1.0;
        }
    }
    // Chars that fit in one texel; code is ~40% ink, so boost coverage.
    let capacity = (texel * texel / LINE_H).max(0.5);
    acc.iter()
        .map(|a| {
            if a[3] == 0.0 {
                0
            } else {
                // Premultiplied, so mipmaps average correctly.
                let n = a[3];
                let cov = (n / capacity * 2.0).min(1.0);
                pack([a[0] / n * cov, a[1] / n * cov, a[2] / n * cov], cov)
            }
        })
        .collect()
}

pub const FONT_COLS: usize = 16;
pub const FONT_ROWS: usize = 6;
pub const FONT_CELL_W: usize = 32;
pub const FONT_CELL_H: usize = 64;
/// SDF spread, in low-res texels, mapped onto [0, 1].
pub const FONT_SPREAD: f32 = 4.0;

pub fn glyph_index(ch: u8) -> usize {
    if ch == GLYPH_OTHER || !(32..=126).contains(&ch) {
        95
    } else {
        (ch - 32) as usize
    }
}

/// Builds a 16×6 grid SDF atlas for ASCII 32..126 plus a middle dot, from a
/// monospace TTF whose advance is 0.6 em. One cell is one character wide and
/// one text line tall.
pub fn build_font(ttf: &[u8]) -> Image {
    const HS: usize = 6;
    let font =
        fontdue::Font::from_bytes(ttf, fontdue::FontSettings::default()).expect("font parse");
    let (cw, ch) = (FONT_CELL_W * HS, FONT_CELL_H * HS);
    let px = cw as f32 / 0.6;
    let lm = font.horizontal_line_metrics(px).expect("line metrics");
    let baseline = (ch as f32 - (lm.ascent - lm.descent)) * 0.5 + lm.ascent;
    let width = FONT_COLS * FONT_CELL_W;
    let height = FONT_ROWS * FONT_CELL_H;
    let mut data = vec![0u32; width * height];
    let chars: Vec<char> = (32u8..=126)
        .map(|c| c as char)
        .chain(['\u{00b7}'])
        .collect();
    let spread_hi = FONT_SPREAD * HS as f32;
    for (gi, c) in chars.iter().enumerate() {
        let (m, bmp) = font.rasterize(*c, px);
        let mut inside = vec![false; cw * ch];
        let left = m.xmin;
        let top = baseline as i32 - (m.ymin + m.height as i32);
        for yy in 0..m.height {
            for xx in 0..m.width {
                let (x, y) = (left + xx as i32, top + yy as i32);
                if x >= 0
                    && y >= 0
                    && (x as usize) < cw
                    && (y as usize) < ch
                    && bmp[yy * m.width + xx] >= 128
                {
                    inside[y as usize * cw + x as usize] = true;
                }
            }
        }
        let d_out = edt(&inside, cw, ch, true);
        let d_in = edt(&inside, cw, ch, false);
        let (gx, gy) = (gi % FONT_COLS, gi / FONT_COLS);
        for ly in 0..FONT_CELL_H {
            for lx in 0..FONT_CELL_W {
                let i = (ly * HS + HS / 2) * cw + lx * HS + HS / 2;
                let sd = if inside[i] {
                    d_in[i].sqrt()
                } else {
                    -d_out[i].sqrt()
                } as f32;
                let v = 0.5 + sd / (2.0 * spread_hi);
                data[(gy * FONT_CELL_H + ly) * width + gx * FONT_CELL_W + lx] =
                    pack([v, v, v], 1.0);
            }
        }
    }
    Image {
        width,
        height,
        data,
    }
}

/// Squared Euclidean distance to the nearest pixel where `mask == target`
/// (Felzenszwalb & Huttenlocher lower envelope of parabolas).
/// Texels that mip levels 1..=`levels` of a `width`x`height` image add.
pub fn mip_chain_extra(width: usize, height: usize, levels: usize) -> usize {
    let (mut w, mut h, mut extra) = (width, height, 0);
    for _ in 0..levels {
        (w, h) = ((w / 2).max(1), (h / 2).max(1));
        extra += w * h;
    }
    extra
}

/// Appends mip levels 1..=`levels` to `img.data`, each a 2x2 box average of
/// the level before, in the concatenated level-0-first layout a texture upload
/// reads level by level. Texels are premultiplied, so a plain per-channel mean
/// is the right filter. Odd edges repeat their last row or column.
pub fn append_mip_levels(img: &mut Image, levels: usize) {
    // A no-op when the atlas was built with room for the chain; otherwise it
    // grows once to the exact size instead of doubling.
    img.data
        .reserve_exact(mip_chain_extra(img.width, img.height, levels));
    let (mut w, mut h, mut start) = (img.width, img.height, 0usize);
    for _ in 0..levels {
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        let mut next = Vec::with_capacity(nw * nh);
        for y in 0..nh {
            let (y0, y1) = ((y * 2).min(h - 1), (y * 2 + 1).min(h - 1));
            for x in 0..nw {
                let (x0, x1) = ((x * 2).min(w - 1), (x * 2 + 1).min(w - 1));
                let at = |sx: usize, sy: usize| img.data[start + sy * w + sx];
                next.push(average4([at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1)]));
            }
        }
        start = img.data.len();
        img.data.extend_from_slice(&next);
        (w, h) = (nw, nh);
    }
}

/// Per-channel mean of four 0xAARRGGBB texels, rounded to nearest.
fn average4(t: [u32; 4]) -> u32 {
    let mut out = 0;
    for shift in [0, 8, 16, 24] {
        let sum: u32 = t.iter().map(|v| (v >> shift) & 0xff).sum();
        out |= ((sum + 2) / 4) << shift;
    }
    out
}

fn edt(mask: &[bool], w: usize, h: usize, target: bool) -> Vec<f64> {
    const INF: f64 = 1e20;
    let mut grid: Vec<f64> = mask
        .iter()
        .map(|m| if *m == target { 0.0 } else { INF })
        .collect();
    let n = w.max(h);
    let (mut f, mut d, mut v, mut z) = (
        vec![0f64; n],
        vec![0f64; n],
        vec![0usize; n],
        vec![0f64; n + 1],
    );
    for x in 0..w {
        for y in 0..h {
            f[y] = grid[y * w + x];
        }
        edt_1d(&f[..h], &mut d[..h], &mut v, &mut z);
        for y in 0..h {
            grid[y * w + x] = d[y];
        }
    }
    for y in 0..h {
        f[..w].copy_from_slice(&grid[y * w..(y + 1) * w]);
        edt_1d(&f[..w], &mut d[..w], &mut v, &mut z);
        grid[y * w..(y + 1) * w].copy_from_slice(&d[..w]);
    }
    grid
}

#[allow(clippy::needless_range_loop)] // index form mirrors the paper
fn edt_1d(f: &[f64], d: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    let mut k = 0;
    v[0] = 0;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    for q in 1..n {
        let qf = q as f64;
        let mut s;
        loop {
            let pf = v[k] as f64;
            s = ((f[q] + qf * qf) - (f[v[k]] + pf * pf)) / (2.0 * qf - 2.0 * pf);
            if s <= z[k] {
                k -= 1;
            } else {
                break;
            }
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f64::INFINITY;
    }
    k = 0;
    for q in 0..n {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let dq = q as f64 - v[k] as f64;
        d[q] = dq * dq + f[v[k]];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_levels_halve_and_average() {
        // 4x2 of alternating black and white columns: every 2x2 block of
        // level 0 averages to mid grey, and so does the 1x1 level after it.
        let row = [0xFF000000, 0xFFFFFFFF, 0xFF000000, 0xFFFFFFFF];
        let mut img = Image {
            width: 4,
            height: 2,
            data: [row, row].concat(),
        };
        append_mip_levels(&mut img, 2);
        assert_eq!(img.data.len(), 8 + 2 + 1);
        assert_eq!(&img.data[8..], &[0xFF808080, 0xFF808080, 0xFF808080]);
    }

    #[test]
    fn mip_levels_repeat_the_last_row_and_column() {
        // 3x1: the block past the right edge and below the only row reads
        // the edge texel again, so the mean is (a + b) / 2 per channel.
        let mut img = Image {
            width: 3,
            height: 1,
            data: vec![0x10203040, 0x30405060, 0xFFFFFFFF],
        };
        append_mip_levels(&mut img, 1);
        assert_eq!(img.data.len(), 3 + 1);
        assert_eq!(img.data[3], 0x20304050);
    }

    /// A handful of large synthetic files, each many lines of near-`COL_CHARS`
    /// width, so every tile is already big relative to a small `max_size`.
    fn big_synthetic_repo(files: usize, lines: usize) -> (Layout, Vec<SourceFile>) {
        let line = "x".repeat(COL_CHARS - 1);
        let body = std::iter::repeat_n(line.as_str(), lines)
            .collect::<Vec<_>>()
            .join("\n");
        let sources: Vec<SourceFile> = (0..files)
            .map(|i| crate::scan::classify(format!("f{i}.rs"), &body, crate::scan::Lang::Rust))
            .collect();
        let layout = Layout::build(&sources, "repo");
        (layout, sources)
    }

    #[test]
    fn minimap_never_exceeds_max_size_even_when_nothing_fits_cleanly() {
        // One file whose tile packs (at texel 1.0, with the +2 padding) to
        // exactly height 66 against max_size=66: the loop's own fit check
        // passes immediately, but 66.next_multiple_of(64) == 128. Left
        // unclamped, that rounding alone would hand back an atlas more than
        // twice as tall as the max_size it was asked for.
        let (mut layout, sources) = big_synthetic_repo(1, 32);
        let palette = [[0.0, 0.0, 0.0]; 8];
        let overlay = Overlay::empty(sources.len());
        assert_eq!(layout.files[0].tile.h, 64.0);
        let (img, _texel) =
            build_minimap(&mut layout, &sources, &palette, &overlay, 66, 0).unwrap();
        assert!(img.width <= 66);
        assert!(img.height <= 66);
    }

    #[test]
    fn rejects_an_atlas_too_small_to_hold_anything() {
        let (mut layout, sources) = big_synthetic_repo(1, 10);
        let palette = [[0.0, 0.0, 0.0]; 8];
        let overlay = Overlay::empty(sources.len());
        assert!(build_minimap(&mut layout, &sources, &palette, &overlay, 0, 0).is_err());
    }

    #[test]
    fn errors_instead_of_panicking_when_too_many_files_for_the_atlas() {
        // Even at the coarsest texel on the ladder, every tile settles to
        // its 2-texel padding floor, so ~32 tiles fit per 64-wide row: this
        // many large files can never pack into a 64-tall atlas at any
        // texel, and must error rather than return an atlas taller than
        // promised (or panic, as the original unbounded `width * height`
        // indexing did for `--atlas 0`).
        let (mut layout, sources) = big_synthetic_repo(2000, 20);
        let palette = [[0.0, 0.0, 0.0]; 8];
        let overlay = Overlay::empty(sources.len());
        assert!(build_minimap(&mut layout, &sources, &palette, &overlay, 64, 0).is_err());
    }
}
