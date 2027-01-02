//! Pixel comparison of two captures.
//!
//! Decoded pixels are composited on white and compared per channel.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage};
use serde::{Deserialize, Serialize};

use crate::capture::{LandmarkRect, absolute_output};

/// Reject dimensions and decoded buffers too large to compare safely.
const MAX_DIMENSION: u32 = 32_768;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DIFF_BYTES: u64 = 512 * 1024 * 1024;

/// Difference-image color for a changed pixel.
const CHANGED: [u8; 3] = [255, 0, 0];
/// Difference-image color for union-canvas area neither capture covers.
const BLANK: [u8; 3] = [255, 255, 255];
/// Divider color between panels in a Before | After | Diff strip.
const STRIP_DIVIDER: [u8; 3] = [226, 232, 240];
const STRIP_DIVIDER_PX: usize = 4;
/// YIQ perceptual delta-E^2 threshold scaled for anti-alias tolerance (Kotsarenko & Ramos 2010).
const YIQ_MAX_DELTA: f64 = 35215.0;

#[derive(Debug, Clone, Default)]
pub struct CompareOptions<'a> {
    pub threshold: u8,
    pub perceptual: bool,
    pub output: Option<&'a Path>,
    pub strip: Option<&'a Path>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

/// Smallest rectangle containing every changed pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Bounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub before: Dimensions,
    pub after: Dimensions,
    pub same_dimensions: bool,
    pub changed_pixels: u64,
    /// Pixels in the rectangular union canvas.
    pub total_pixels: u64,
    pub changed_fraction: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Bounds>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LandmarkShift {
    pub selector: String,
    pub tag: String,
    pub dx: f64,
    pub dy: f64,
    pub dw: f64,
    pub dh: f64,
    pub shift_px: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayoutComparison {
    pub before_landmarks: usize,
    pub after_landmarks: usize,
    pub matched_landmarks: usize,
    pub max_shift_px: f64,
    pub layout_shifted: bool,
    pub shifted_landmarks: Vec<LandmarkShift>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_selectors: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_selectors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ReportWithLandmarks {
    #[serde(default)]
    landmarks: Vec<LandmarkRect>,
    #[serde(default)]
    page: Option<PageLandmarksOnly>,
}

#[derive(Debug, Deserialize)]
struct PageLandmarksOnly {
    #[serde(default)]
    landmarks: Vec<LandmarkRect>,
}

fn read_landmarks(path: &Path, role: &str) -> Result<Vec<LandmarkRect>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {role} layout JSON {}", path.display()))?;
    if let Ok(list) = serde_json::from_str::<Vec<LandmarkRect>>(&raw) {
        return Ok(list);
    }
    let report: ReportWithLandmarks = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {role} layout JSON {}", path.display()))?;
    if !report.landmarks.is_empty() {
        return Ok(report.landmarks);
    }
    Ok(report.page.map(|p| p.landmarks).unwrap_or_default())
}

/// Compares landmark geometry manifests between two `iris --json` captures.
pub fn compare_layout(before: &Path, after: &Path, tolerance_px: f64) -> Result<LayoutComparison> {
    let before_list = read_landmarks(before, "before")?;
    let after_list = read_landmarks(after, "after")?;
    let key_of = |l: &LandmarkRect| format!("{}|{}|{}", l.selector, l.tag, l.text);
    let mut after_map: HashMap<String, &LandmarkRect> = HashMap::new();
    for l in &after_list {
        after_map.entry(key_of(l)).or_insert(l);
    }
    let mut before_keys = HashMap::new();
    let mut matched = 0usize;
    let mut max_shift_px = 0.0_f64;
    let mut shifted_landmarks = Vec::new();
    let mut missing_selectors = Vec::new();

    for b in &before_list {
        let k = key_of(b);
        before_keys.insert(k.clone(), ());
        if let Some(a) = after_map.get(&k) {
            matched += 1;
            let dx = ((a.x - b.x) * 100.0).round() / 100.0;
            let dy = ((a.y - b.y) * 100.0).round() / 100.0;
            let dw = ((a.width - b.width) * 100.0).round() / 100.0;
            let dh = ((a.height - b.height) * 100.0).round() / 100.0;
            let shift_px = dx.abs().max(dy.abs()).max(dw.abs()).max(dh.abs());
            if shift_px > max_shift_px {
                max_shift_px = shift_px;
            }
            if shift_px > tolerance_px {
                shifted_landmarks.push(LandmarkShift {
                    selector: b.selector.clone(),
                    tag: b.tag.clone(),
                    dx,
                    dy,
                    dw,
                    dh,
                    shift_px,
                });
            }
        } else {
            missing_selectors.push(b.selector.clone());
        }
    }
    let mut added_selectors = Vec::new();
    for a in &after_list {
        if !before_keys.contains_key(&key_of(a)) {
            added_selectors.push(a.selector.clone());
        }
    }
    let layout_shifted = !shifted_landmarks.is_empty();
    Ok(LayoutComparison {
        before_landmarks: before_list.len(),
        after_landmarks: after_list.len(),
        matched_landmarks: matched,
        max_shift_px,
        layout_shifted,
        shifted_landmarks,
        missing_selectors,
        added_selectors,
    })
}

/// Compares two captures pixel by pixel.
///
/// A pixel changes when its largest composited channel gap is greater than
/// `threshold`.
///
/// Different sizes use the union canvas without rescaling. A pixel covered by
/// only one capture changes.
///
/// When `output` is present, writes a PNG with changes in red and unchanged
/// pixels faded from `after`.
#[cfg(test)]
pub fn compare(
    before: &Path,
    after: &Path,
    threshold: u8,
    output: Option<&Path>,
    is_cancelled: impl Fn() -> bool,
) -> Result<Comparison> {
    compare_with_options(
        before,
        after,
        CompareOptions {
            threshold,
            perceptual: false,
            output,
            strip: None,
        },
        is_cancelled,
    )
}

pub fn compare_with_options(
    before: &Path,
    after: &Path,
    opts: CompareOptions<'_>,
    is_cancelled: impl Fn() -> bool,
) -> Result<Comparison> {
    let threshold = opts.threshold;
    let output = opts.output;
    let strip = opts.strip;
    let need_diff_buf = output.is_some() || strip.is_some();
    ensure!(!is_cancelled(), "comparison cancelled");
    let before_image = decode(before, "before")?;
    ensure!(!is_cancelled(), "comparison cancelled");
    let after_image = decode(after, "after")?;
    ensure!(!is_cancelled(), "comparison cancelled");

    let (before_width, before_height) = before_image.dimensions();
    let (after_width, after_height) = after_image.dimensions();
    let before_width_usize = usize::try_from(before_width)
        .context("before image width exceeds this platform's address space")?;
    let before_height_usize = usize::try_from(before_height)
        .context("before image height exceeds this platform's address space")?;
    let after_width_usize = usize::try_from(after_width)
        .context("after image width exceeds this platform's address space")?;
    let after_height_usize = usize::try_from(after_height)
        .context("after image height exceeds this platform's address space")?;
    let union_width = before_width.max(after_width);
    let union_height = before_height.max(after_height);
    let union_width_usize = usize::try_from(union_width)
        .context("difference image width exceeds this platform's address space")?;
    let union_height_usize = usize::try_from(union_height)
        .context("difference image height exceeds this platform's address space")?;
    let total_pixels = u64::from(union_width) * u64::from(union_height);

    let mut diff = if need_diff_buf {
        let bytes = total_pixels * 3;
        if bytes > MAX_DIFF_BYTES {
            bail!(
                "a {union_width}x{union_height} difference image needs {bytes} bytes of memory; \
                 compare smaller captures or omit the difference output"
            );
        }
        let length = usize::try_from(bytes)
            .context("difference image exceeds this platform's address space")?;
        Some(vec![0; length])
    } else {
        None
    };

    let before_raw = before_image.as_raw();
    let after_raw = after_image.as_raw();
    let diff_stride = union_width_usize * 3;
    let yiq_limit = if opts.perceptual {
        let t = f64::from(threshold.max(12)) / 255.0;
        YIQ_MAX_DELTA * t * t
    } else {
        0.0
    };

    let mut changed_pixels = 0_u64;
    let mut change_box = ChangeBox::new();

    for y in 0..union_height_usize {
        ensure!(!is_cancelled(), "comparison cancelled");
        let before_row = row(before_raw, before_width_usize, before_height_usize, y);
        let after_row = row(after_raw, after_width_usize, after_height_usize, y);
        let overlap = match (before_row, after_row) {
            (Some(_), Some(_)) => before_width_usize.min(after_width_usize),
            _ => 0,
        };
        let mut diff_row = diff
            .as_mut()
            .map(|buffer| &mut buffer[y * diff_stride..][..diff_stride]);

        let mut row_changed = 0_u64;
        let mut first = 0;
        let mut last = 0;

        if let (Some(before_row), Some(after_row)) = (before_row, after_row) {
            let span = overlap * 4;
            let b_slice = &before_row[..span];
            let a_slice = &after_row[..span];

            // Fast-path: identical row bytes have 0 changed pixels!
            if b_slice == a_slice {
                if let Some(target) = diff_row.as_deref_mut() {
                    fill_ghost_row(a_slice, target);
                }
            } else if !opts.perceptual && diff_row.is_none() && row_all_opaque(b_slice) && row_all_opaque(a_slice) {
                // Vectorized opaque fast-path (NEON 16 pixels/iter on aarch64, unrolled scalar elsewhere).
                let (cnt, f, l) = compare_opaque_row_fast(b_slice, a_slice, threshold);
                if cnt > 0 {
                    row_changed = cnt;
                    first = f;
                    last = l;
                }
            } else {
                for (x, (before_pixel, after_pixel)) in b_slice
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(a_slice.as_chunks::<4>().0.iter())
                    .enumerate()
                {
                    let changed = if before_pixel == after_pixel {
                        false
                    } else {
                        let b_rgb = on_white(before_pixel);
                        let a_rgb = on_white(after_pixel);
                        if opts.perceptual {
                            yiq_delta_sq(b_rgb, a_rgb) > yiq_limit
                                && !is_antialiased(&before_image, &after_image, x, y)
                        } else {
                            distance(b_rgb, a_rgb) > threshold
                        }
                    };
                    if changed {
                        if row_changed == 0 {
                            first = x;
                        }
                        last = x;
                        row_changed += 1;
                    }
                    if let Some(target) = diff_row.as_deref_mut() {
                        let color = if changed {
                            CHANGED
                        } else {
                            ghost(on_white(after_pixel))
                        };
                        let at = x * 3;
                        target[at..at + 3].copy_from_slice(&color);
                    }
                }
            }
        }

        let before_has_row = before_row.is_some();
        let after_has_row = after_row.is_some();
        let row_width = if diff_row.is_some() {
            union_width_usize
        } else {
            before_row
                .map_or(0, |row| row.len() / 4)
                .max(after_row.map_or(0, |row| row.len() / 4))
        };
        for x in overlap..row_width {
            let changed = (before_has_row && x < before_width_usize)
                != (after_has_row && x < after_width_usize);
            if changed {
                if row_changed == 0 {
                    first = x;
                }
                last = x;
                row_changed += 1;
            }
            if let Some(target) = diff_row.as_deref_mut() {
                let at = x * 3;
                target[at..at + 3].copy_from_slice(if changed { &CHANGED } else { &BLANK });
            }
        }

        if row_changed > 0 {
            changed_pixels += row_changed;
            change_box.add_row(y, first, last);
        }
    }

    ensure!(!is_cancelled(), "comparison cancelled");
    let output_written = match (output, diff.as_deref()) {
        (Some(path), Some(pixels)) => {
            write_diff(path, union_width, union_height, pixels)?;
            Some(absolute_output(path))
        }
        _ => None,
    };
    let strip_written = match (strip, diff.as_deref()) {
        (Some(path), Some(pixels)) => {
            write_strip(
                path,
                &before_image,
                &after_image,
                pixels,
                union_width,
                union_height,
            )?;
            Some(absolute_output(path))
        }
        _ => None,
    };
    let changed_fraction = if total_pixels == 0 {
        0.0
    } else {
        let changed =
            u32::try_from(changed_pixels).context("changed pixel count exceeds image limits")?;
        let total = u32::try_from(total_pixels).context("pixel count exceeds image limits")?;
        f64::from(changed) / f64::from(total)
    };

    Ok(Comparison {
        before: Dimensions {
            width: before_width,
            height: before_height,
        },
        after: Dimensions {
            width: after_width,
            height: after_height,
        },
        same_dimensions: before_width == after_width && before_height == after_height,
        changed_pixels,
        total_pixels,
        changed_fraction,
        bounds: change_box.finish(),
        output: output_written,
        strip: strip_written,
    })
}

fn decode(path: &Path, role: &str) -> Result<RgbaImage> {
    let mut reader = ImageReader::open(path)
        .with_context(|| format!("failed to open {role} image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("failed to read {role} image {}", path.display()))?;

    // Detect the format from file content, not the extension.
    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP) => {}
        Some(other) => bail!(
            "{role} image {} is {other:?}; iris compares PNG, JPEG and WebP",
            path.display()
        ),
        None => bail!(
            "{role} image {} is in no format iris knows; it compares PNG, JPEG and WebP",
            path.display()
        ),
    }

    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .with_context(|| format!("failed to decode {role} image {}", path.display()))?;
    let rgba_bytes = u64::from(decoded.width()) * u64::from(decoded.height()) * 4;
    if rgba_bytes > MAX_DECODE_BYTES {
        bail!(
            "{role} image needs {rgba_bytes} bytes after RGBA conversion; compare a smaller capture"
        );
    }
    Ok(decoded.into_rgba8())
}

/// One RGBA8 row, or `None` when `y` is outside the image.
#[inline]
fn row(raw: &[u8], width: usize, height: usize, y: usize) -> Option<&[u8]> {
    if y >= height {
        return None;
    }
    let stride = width * 4;
    let start = y * stride;
    Some(&raw[start..start + stride])
}

/// Composites an RGBA8 pixel on white.
#[inline]
fn on_white(pixel: &[u8]) -> [u8; 3] {
    let alpha = u32::from(pixel[3]);
    if alpha == 255 {
        return [pixel[0], pixel[1], pixel[2]];
    }
    let white = 255 * (255 - alpha);
    [pixel[0], pixel[1], pixel[2]].map(|channel| {
        // SAFETY: channel * alpha + white <= 255 * 255, so the rounded quotient fits in a u8.
        u8::try_from((u32::from(channel) * alpha + white + 127) / 255)
            .expect("alpha compositing must stay within a channel")
    })
}

/// Largest per-channel gap between two composited pixels.
#[inline]
fn distance(before: [u8; 3], after: [u8; 3]) -> u8 {
    before[0]
        .abs_diff(after[0])
        .max(before[1].abs_diff(after[1]))
        .max(before[2].abs_diff(after[2]))
}

/// Fades an unchanged pixel in difference output.
#[inline]
fn ghost(pixel: [u8; 3]) -> [u8; 3] {
    let luma =
        (u32::from(pixel[0]) * 299 + u32::from(pixel[1]) * 587 + u32::from(pixel[2]) * 114) / 1000;
    // SAFETY: weights sum to 1000, so luma and its faded value are within 0..=255.
    let gray = u8::try_from(255 - (255 - luma) / 4).expect("luma must stay within a channel");
    [gray; 3]
}

fn fill_ghost_row(rgba_row: &[u8], diff_row: &mut [u8]) {
    for (x, px) in rgba_row.as_chunks::<4>().0.iter().enumerate() {
        let color = ghost(on_white(px));
        let at = x * 3;
        diff_row[at..at + 3].copy_from_slice(&color);
    }
}

/// Checks whether every pixel in an RGBA8 row has alpha == 255 (fast SIMD check on aarch64).
#[inline]
fn row_all_opaque(rgba: &[u8]) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vdupq_n_u8, vld4q_u8, vminvq_u8};
        let mut i = 0;
        let n = rgba.len();
        while i + 64 <= n {
            // SAFETY: i + 64 <= rgba.len() guarantees valid 64-byte read.
            let min_a = unsafe {
                let lanes = vld4q_u8(rgba.as_ptr().add(i));
                vminvq_u8(lanes.3)
            };
            if min_a != 255 {
                return false;
            }
            i += 64;
        }
        let _ = vdupq_n_u8;
        rgba[i..].as_chunks::<4>().0.iter().all(|p| p[3] == 255)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
    }
}

/// Vectorized opaque RGBA8 row comparison (NEON 16 pixels/iter on Apple Silicon).
fn compare_opaque_row_fast(b_row: &[u8], a_row: &[u8], threshold: u8) -> (u64, usize, usize) {
    let mut changed = 0_u64;
    let mut first = 0usize;
    let mut last = 0usize;
    let mut px = 0usize;
    let total_px = b_row.len() / 4;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{
            vabdq_u8, vcgtq_u8, vdupq_n_u8, vld4q_u8, vmaxq_u8, vmaxvq_u8, vst1q_u8,
        };
        // SAFETY: aarch64 always has NEON; bounds checked by px + 16 <= total_px.
        unsafe {
            let v_thresh = vdupq_n_u8(threshold);
            let mut mask = [0u8; 16];
            while px + 16 <= total_px {
                let off = px * 4;
                if b_row[off..off + 64] != a_row[off..off + 64] {
                    let b4 = vld4q_u8(b_row.as_ptr().add(off));
                    let a4 = vld4q_u8(a_row.as_ptr().add(off));
                    let dr = vabdq_u8(b4.0, a4.0);
                    let dg = vabdq_u8(b4.1, a4.1);
                    let db = vabdq_u8(b4.2, a4.2);
                    let dmax = vmaxq_u8(vmaxq_u8(dr, dg), db);
                    let gt = vcgtq_u8(dmax, v_thresh);
                    if vmaxvq_u8(gt) != 0 {
                        vst1q_u8(mask.as_mut_ptr(), gt);
                        for (k, &m) in mask.iter().enumerate() {
                            if m != 0 {
                                let x = px + k;
                                if changed == 0 {
                                    first = x;
                                }
                                last = x;
                                changed += 1;
                            }
                        }
                    }
                }
                px += 16;
            }
        }
    }

    while px < total_px {
        let off = px * 4;
        let d = b_row[off]
            .abs_diff(a_row[off])
            .max(b_row[off + 1].abs_diff(a_row[off + 1]))
            .max(b_row[off + 2].abs_diff(a_row[off + 2]));
        if d > threshold {
            if changed == 0 {
                first = px;
            }
            last = px;
            changed += 1;
        }
        px += 1;
    }

    (changed, first, last)
}

/// Kotsarenko & Ramos (2010) perceptual YIQ squared color distance.
#[inline]
fn yiq_delta_sq(b: [u8; 3], a: [u8; 3]) -> f64 {
    let dr = f64::from(b[0]) - f64::from(a[0]);
    let dg = f64::from(b[1]) - f64::from(a[1]);
    let db = f64::from(b[2]) - f64::from(a[2]);
    let y = dr * 0.29889531 + dg * 0.58662247 + db * 0.11448223;
    let i = dr * 0.59597799 - dg * 0.27417610 - db * 0.32180189;
    let q = dr * 0.21147017 - dg * 0.52261711 + db * 0.31114694;
    0.5053 * y * y + 0.299 * i * i + 0.1957 * q * q
}

#[inline]
fn y_luma(raw: &[u8], w: usize, x: usize, y: usize) -> f64 {
    let off = (y * w + x) * 4;
    let rgb = on_white(&raw[off..off + 4]);
    f64::from(rgb[0]) * 0.29889531 + f64::from(rgb[1]) * 0.58662247 + f64::from(rgb[2]) * 0.11448223
}

/// Checks 3x3 neighborhood luminance gradient to detect 1px subpixel anti-aliasing halo pixels.
fn is_antialiased(before: &RgbaImage, after: &RgbaImage, x: usize, y: usize) -> bool {
    let bw = before.width() as usize;
    let bh = before.height() as usize;
    let aw = after.width() as usize;
    let ah = after.height() as usize;
    let before_raw = before.as_raw();
    let after_raw = after.as_raw();
    if x == 0 || y == 0 || x + 1 >= bw.min(aw) || y + 1 >= bh.min(ah) {
        return false;
    }
    let center = y_luma(before_raw, bw, x, y);
    let mut zeroes = 0u32;
    let mut min_d = 0.0_f64;
    let mut max_d = 0.0_f64;
    let mut min_xy = (x, y);
    let mut max_xy = (x, y);
    for dy in -1isize..=1 {
        for dx in -1isize..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = (x as isize + dx) as usize;
            let ny = (y as isize + dy) as usize;
            let d = center - y_luma(before_raw, bw, nx, ny);
            if d.abs() < 1e-6 {
                zeroes += 1;
                if zeroes > 2 {
                    return false;
                }
            } else if d < min_d {
                min_d = d;
                min_xy = (nx, ny);
            } else if d > max_d {
                max_d = d;
                max_xy = (nx, ny);
            }
        }
    }
    if min_d == 0.0 || max_d == 0.0 {
        return false;
    }
    has_many_siblings(before_raw, bw, bh, min_xy.0, min_xy.1)
        && has_many_siblings(after_raw, aw, ah, min_xy.0, min_xy.1)
        || has_many_siblings(before_raw, bw, bh, max_xy.0, max_xy.1)
            && has_many_siblings(after_raw, aw, ah, max_xy.0, max_xy.1)
}

fn has_many_siblings(raw: &[u8], w: usize, h: usize, x: usize, y: usize) -> bool {
    let x0 = x.saturating_sub(1);
    let y0 = y.saturating_sub(1);
    let x1 = (x + 1).min(w - 1);
    let y1 = (y + 1).min(h - 1);
    let c_off = (y * w + x) * 4;
    let c = &raw[c_off..c_off + 4];
    let mut same = 0u32;
    for ny in y0..=y1 {
        for nx in x0..=x1 {
            if nx == x && ny == y {
                continue;
            }
            let off = (ny * w + nx) * 4;
            if &raw[off..off + 4] == c {
                same += 1;
                if same > 2 {
                    return true;
                }
            }
        }
    }
    false
}

/// Composes a side-by-side `Before | After | Diff` strip image.
fn write_strip(
    path: &Path,
    before: &RgbaImage,
    after: &RgbaImage,
    diff_rgb: &[u8],
    panel_w: u32,
    panel_h: u32,
) -> Result<()> {
    let pw = usize::try_from(panel_w)?;
    let ph = usize::try_from(panel_h)?;
    let strip_w_usize = pw * 3 + STRIP_DIVIDER_PX * 2;
    let strip_w = u32::try_from(strip_w_usize)?;
    let total_bytes = strip_w_usize * ph * 3;
    if u64::try_from(total_bytes)? > MAX_DIFF_BYTES {
        bail!("strip image exceeds memory limit");
    }
    let mut buf = vec![255u8; total_bytes];
    let bw = usize::try_from(before.width())?;
    let bh = usize::try_from(before.height())?;
    let aw = usize::try_from(after.width())?;
    let ah = usize::try_from(after.height())?;
    let b_raw = before.as_raw();
    let a_raw = after.as_raw();

    let d1 = pw;
    let p2 = pw + STRIP_DIVIDER_PX;
    let d2 = p2 + pw;
    let p3 = d2 + STRIP_DIVIDER_PX;

    for y in 0..ph {
        let out_row = &mut buf[y * strip_w_usize * 3..(y + 1) * strip_w_usize * 3];
        if let Some(brow) = row(b_raw, bw, bh, y) {
            for (x, px) in brow.as_chunks::<4>().0.iter().enumerate() {
                let c = on_white(px);
                let at = x * 3;
                out_row[at..at + 3].copy_from_slice(&c);
            }
        }
        for x in d1..p2 {
            let at = x * 3;
            out_row[at..at + 3].copy_from_slice(&STRIP_DIVIDER);
        }
        if let Some(arow) = row(a_raw, aw, ah, y) {
            for (x, px) in arow.as_chunks::<4>().0.iter().enumerate() {
                let c = on_white(px);
                let at = (p2 + x) * 3;
                out_row[at..at + 3].copy_from_slice(&c);
            }
        }
        for x in d2..p3 {
            let at = x * 3;
            out_row[at..at + 3].copy_from_slice(&STRIP_DIVIDER);
        }
        let d_src = &diff_rgb[y * pw * 3..(y + 1) * pw * 3];
        out_row[p3 * 3..(p3 + pw) * 3].copy_from_slice(d_src);
    }
    write_diff(path, strip_w, panel_h, &buf)
}

fn write_diff(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let file = File::create(path).with_context(|| format!("failed to write {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    PngEncoder::new_with_quality(&mut writer, CompressionType::Fast, FilterType::Adaptive)
        .write_image(pixels, width, height, ExtendedColorType::Rgb8)
        .with_context(|| format!("failed to write {}", path.display()))?;
    writer
        .flush()
        .with_context(|| format!("failed to write {}", path.display()))
}

struct ChangeBox {
    any: bool,
    min_x: usize,
    max_x: usize,
    min_y: usize,
    max_y: usize,
}

impl ChangeBox {
    const fn new() -> Self {
        Self {
            any: false,
            min_x: usize::MAX,
            max_x: 0,
            min_y: 0,
            max_y: 0,
        }
    }

    fn add_row(&mut self, y: usize, first: usize, last: usize) {
        if !self.any {
            self.any = true;
            self.min_y = y;
        }
        self.max_y = y;
        self.min_x = self.min_x.min(first);
        self.max_x = self.max_x.max(last);
    }

    fn finish(&self) -> Option<Bounds> {
        if !self.any {
            return None;
        }
        Some(Bounds {
            x: u32::try_from(self.min_x).expect("change bounds are within image limits"),
            y: u32::try_from(self.min_y).expect("change bounds are within image limits"),
            width: u32::try_from(self.max_x - self.min_x + 1)
                .expect("change bounds are within image limits"),
            height: u32::try_from(self.max_y - self.min_y + 1)
                .expect("change bounds are within image limits"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("iris-compare-{label}-{}", std::process::id()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Encodes a PNG fixture.
    fn write_rgba(path: &Path, width: u32, height: u32, pixels: &[u8]) {
        let mut writer = BufWriter::new(File::create(path).expect("create fixture"));
        PngEncoder::new(&mut writer)
            .write_image(pixels, width, height, ExtendedColorType::Rgba8)
            .expect("encode fixture");
        writer.flush().expect("flush fixture");
    }

    #[test]
    fn transparent_pixels_match_the_white_behind_them() {
        let dir = TempDir::new("alpha");
        let before = dir.join("before.png");
        let after = dir.join("after.png");

        // Transparent source colors do not affect composited output.
        write_rgba(&before, 2, 1, &[0, 0, 0, 0, 17, 99, 200, 0]);
        write_rgba(&after, 2, 1, &[255; 8]);

        let result = compare(&before, &after, 0, None, || false).expect("compare");

        assert_eq!(result.changed_pixels, 0);
        assert_eq!(result.bounds, None);
        assert!(result.same_dimensions);
    }

    #[test]
    fn area_only_one_capture_covers_counts_as_changed() {
        let dir = TempDir::new("union");
        let before = dir.join("before.png");
        let after = dir.join("after.png");

        write_rgba(&before, 2, 2, &[255; 16]);
        write_rgba(&after, 3, 2, &[255; 24]);

        let result = compare(&before, &after, 0, None, || false).expect("compare");

        assert!(!result.same_dimensions);
        // The extra column must change.
        assert_eq!(result.total_pixels, 6);
        assert_eq!(result.changed_pixels, 2);
        assert_eq!(
            result.bounds,
            Some(Bounds {
                x: 2,
                y: 0,
                width: 1,
                height: 2
            })
        );
    }

    #[test]
    fn threshold_forgives_its_own_distance_and_bounds_frame_the_rest() {
        let dir = TempDir::new("threshold");
        let before = dir.join("before.png");
        let after = dir.join("after.png");

        let white = [255u8; 36];
        let mut altered = white;
        let at = |x: usize, y: usize| (y * 3 + x) * 4;
        altered[at(1, 1)] = 245;
        altered[at(2, 2)] = 0;
        altered[at(2, 2) + 1] = 0;

        write_rgba(&before, 3, 3, &white);
        write_rgba(&after, 3, 3, &altered);

        let forgiven = compare(&before, &after, 10, None, || false).expect("compare");
        assert_eq!(forgiven.changed_pixels, 1);
        assert_eq!(
            forgiven.bounds,
            Some(Bounds {
                x: 2,
                y: 2,
                width: 1,
                height: 1
            })
        );

        let counted = compare(&before, &after, 9, None, || false).expect("compare");
        assert_eq!(counted.changed_pixels, 2);
        assert_eq!(
            counted.bounds,
            Some(Bounds {
                x: 1,
                y: 1,
                width: 2,
                height: 2
            })
        );
    }

    #[test]
    fn neon_opaque_fast_path_and_strip_output_match_expected_dimensions() {
        let dir = TempDir::new("neon-strip");
        let before = dir.join("before.png");
        let after = dir.join("after.png");
        let strip = dir.join("strip.png");

        // 40x8 opaque images exercise >= 2 NEON 16-pixel iterations plus scalar tail.
        let (w, h) = (40u32, 8u32);
        let base = vec![255u8; (w * h * 4) as usize];
        let mut mod_img = base.clone();
        // Flip pixels at (5, 2) and (37, 6)
        for &(x, y) in &[(5usize, 2usize), (37usize, 6usize)] {
            let off = (y * w as usize + x) * 4;
            mod_img[off] = 0;
            mod_img[off + 1] = 0;
            mod_img[off + 2] = 0;
        }
        write_rgba(&before, w, h, &base);
        write_rgba(&after, w, h, &mod_img);

        let fast = compare(&before, &after, 0, None, || false).expect("fast neon compare");
        assert_eq!(fast.changed_pixels, 2);
        assert_eq!(
            fast.bounds,
            Some(Bounds {
                x: 5,
                y: 2,
                width: 33,
                height: 5
            })
        );

        let with_strip = compare_with_options(
            &before,
            &after,
            CompareOptions {
                threshold: 0,
                perceptual: false,
                output: None,
                strip: Some(&strip),
            },
            || false,
        )
        .expect("strip compare");
        assert_eq!(with_strip.changed_pixels, 2);
        assert!(with_strip.strip.is_some());
        let decoded_strip = ImageReader::open(&strip)
            .expect("open strip")
            .decode()
            .expect("decode strip");
        assert_eq!(decoded_strip.width(), w * 3 + (STRIP_DIVIDER_PX as u32) * 2);
        assert_eq!(decoded_strip.height(), h);
    }

    #[test]
    fn compare_layout_detects_shifted_landmarks() {
        let dir = TempDir::new("layout-diff");
        let before = dir.join("before.json");
        let after = dir.join("after.json");
        std::fs::write(
            &before,
            r##"{"landmarks":[{"selector":"#hero","tag":"h1","text":"Title","x":10,"y":20,"width":200,"height":40}]}"##,
        )
        .unwrap();
        std::fs::write(
            &after,
            r##"{"landmarks":[{"selector":"#hero","tag":"h1","text":"Title","x":10,"y":36,"width":200,"height":40}]}"##,
        )
        .unwrap();
        let diff = compare_layout(&before, &after, 0.0).expect("layout compare");
        assert!(diff.layout_shifted);
        assert_eq!(diff.max_shift_px, 16.0);
        assert_eq!(diff.shifted_landmarks.len(), 1);
        assert_eq!(diff.shifted_landmarks[0].selector, "#hero");
        assert_eq!(diff.shifted_landmarks[0].dy, 16.0);
    }
}
