use crate::state::{FRAME_HEIGHT, FRAME_WIDTH};

/// Planar I420 frame buffer (Y, U, V planes).
#[derive(Debug, Clone)]
pub struct I420Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420Frame {
    pub fn new(width: usize, height: usize) -> Self {
        let y_len = width * height;
        let uv_w = width.div_ceil(2);
        let uv_h = height.div_ceil(2);
        let uv_len = uv_w * uv_h;
        Self {
            width,
            height,
            y: vec![0x10; y_len],
            u: vec![0x80; uv_len],
            v: vec![0x80; uv_len],
        }
    }

    pub fn uv_width(&self) -> usize {
        self.width.div_ceil(2)
    }

    /// Pre-allocated BT.709 video black frame (Y=16, U=128, V=128).
    #[allow(dead_code)]
    pub fn black(width: usize, height: usize) -> Self {
        Self::new(width, height)
    }

    pub fn fill_black(&mut self) {
        self.y.fill(0x10);
        self.u.fill(0x80);
        self.v.fill(0x80);
    }
}

/// Pre-allocated 1280×720 UYVY BT.709 video black frame:
/// `[U=0x80, Y0=0x10, V=0x80, Y1=0x10]` repeated across every pixel pair.
pub fn black_uyvy_frame(width: usize, height: usize) -> Vec<u8> {
    let w = width & !1;
    let mut buf = vec![0u8; w * height * 2];
    fill_black_uyvy(&mut buf);
    buf
}

fn fill_black_uyvy(buf: &mut [u8]) {
    for chunk in buf.chunks_exact_mut(4) {
        chunk[0] = 0x80; // U
        chunk[1] = 0x10; // Y0
        chunk[2] = 0x80; // V
        chunk[3] = 0x10; // Y1
    }
}

pub fn default_black_uyvy_720p() -> Vec<u8> {
    black_uyvy_frame(FRAME_WIDTH, FRAME_HEIGHT)
}

/// Converts planar I420 (with arbitrary strides) to packed UYVY (`width * height * 2`).
/// Falls back to BT.709 black instead of panicking if any plane is truncated.
pub fn i420_to_uyvy(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    width: usize,
    height: usize,
    out: &mut Vec<u8>,
) {
    let w = width & !1;
    out.resize(w * height * 2, 0);
    if w == 0 || height == 0 || y_stride < w || u_stride < w / 2 || v_stride < w / 2 {
        fill_black_uyvy(out);
        return;
    }

    let out_stride = w * 2;
    let half_w = w / 2;

    for row in 0..height {
        let y_start = row.saturating_mul(y_stride);
        let uv_row = row / 2;
        let u_start = uv_row.saturating_mul(u_stride);
        let v_start = uv_row.saturating_mul(v_stride);
        let dst = &mut out[row * out_stride..(row + 1) * out_stride];

        if y_start.saturating_add(w) > y_plane.len()
            || u_start.saturating_add(half_w) > u_plane.len()
            || v_start.saturating_add(half_w) > v_plane.len()
        {
            fill_black_uyvy(dst);
            continue;
        }

        let y_row = &y_plane[y_start..y_start + w];
        let u_row = &u_plane[u_start..u_start + half_w];
        let v_row = &v_plane[v_start..v_start + half_w];

        for pair in 0..half_w {
            let x = pair * 2;
            let o = pair * 4;
            dst[o] = u_row[pair];
            dst[o + 1] = y_row[x];
            dst[o + 2] = v_row[pair];
            dst[o + 3] = y_row[x + 1];
        }
    }
}

/// Converts packed UYVY to planar I420 and scales/letterboxes into `dst` (e.g. 1280×720).
pub fn uyvy_to_i420_letterbox(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut I420Frame,
) {
    if src_w < 2 || src_h == 0 || src_stride == 0 || src.is_empty() || dst.width < 2 || dst.height < 2 {
        dst.fill_black();
        return;
    }

    let dst_uv_w = dst.uv_width();

    // Fast path: exact dimensions
    if src_w == dst.width && src_h == dst.height {
        let half_w = src_w / 2;
        for row in 0..src_h {
            let row_start = row.saturating_mul(src_stride);
            if row_start >= src.len() {
                break;
            }
            let s_row = &src[row_start..];
            let y_row = &mut dst.y[row * dst.width..(row + 1) * dst.width];
            let uv_write = (row & 1) == 0;
            let uv_row_idx = row / 2;
            let uv_base = uv_row_idx * dst_uv_w;

            for pair in 0..half_w {
                let s = pair * 4;
                if s + 3 >= s_row.len() {
                    break;
                }
                let u = s_row[s];
                let y0 = s_row[s + 1];
                let v = s_row[s + 2];
                let y1 = s_row[s + 3];
                y_row[pair * 2] = y0;
                y_row[pair * 2 + 1] = y1;
                if uv_base + pair < dst.u.len() {
                    if uv_write {
                        dst.u[uv_base + pair] = u;
                        dst.v[uv_base + pair] = v;
                    } else {
                        // Average top & bottom chroma samples for cleaner 4:2:0 subsampling
                        dst.u[uv_base + pair] = ((dst.u[uv_base + pair] as u16 + u as u16) >> 1) as u8;
                        dst.v[uv_base + pair] = ((dst.v[uv_base + pair] as u16 + v as u16) >> 1) as u8;
                    }
                }
            }
        }
        return;
    }

    // Letterbox math preserving aspect ratio
    dst.fill_black();
    let (fit_w, fit_h, off_x, off_y) = compute_letterbox_rect(src_w, src_h, dst.width, dst.height);
    let fit_w_even = (fit_w & !1).max(2).min(dst.width);
    let off_x_even = (off_x & !1).min(dst.width.saturating_sub(fit_w_even));
    let off_y_even = (off_y & !1).min(dst.height.saturating_sub(fit_h));

    for dy in 0..fit_h {
        let sy = (dy * src_h) / fit_h;
        let row_start = sy.saturating_mul(src_stride);
        if row_start >= src.len() {
            continue;
        }
        let s_row = &src[row_start..];
        let target_y = off_y_even + dy;
        if target_y >= dst.height {
            break;
        }
        let y_row = &mut dst.y[target_y * dst.width..(target_y + 1) * dst.width];
        let uv_row = target_y / 2;

        for dx in (0..fit_w_even).step_by(2) {
            let sx = ((dx * src_w) / fit_w_even) & !1;
            let s = sx * 2;
            if s + 3 >= s_row.len() {
                break;
            }
            let tx = off_x_even + dx;
            if tx + 1 >= y_row.len() {
                break;
            }
            y_row[tx] = s_row[s + 1];
            y_row[tx + 1] = s_row[s + 3];
            if (dy & 1) == 0 {
                let uv_idx = uv_row * dst_uv_w + tx / 2;
                if uv_idx < dst.u.len() {
                    dst.u[uv_idx] = s_row[s];
                    dst.v[uv_idx] = s_row[s + 2];
                }
            }
        }
    }
}

/// Converts RGBA or BGRA pixels into planar I420 with letterboxing (BT.709 limited range).
pub fn rgba_to_i420_letterbox(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    is_bgra: bool,
    dst: &mut I420Frame,
) {
    if src_w == 0 || src_h == 0 || src_stride == 0 || src.is_empty() || dst.width < 2 || dst.height < 2 {
        dst.fill_black();
        return;
    }

    dst.fill_black();
    let (fit_w, fit_h, off_x, off_y) = compute_letterbox_rect(src_w, src_h, dst.width, dst.height);
    let fit_w_even = (fit_w & !1).max(2).min(dst.width);
    let off_x_even = (off_x & !1).min(dst.width.saturating_sub(fit_w_even));
    let off_y_even = (off_y & !1).min(dst.height.saturating_sub(fit_h));
    let dst_uv_w = dst.uv_width();

    for dy in 0..fit_h {
        let sy = (dy * src_h) / fit_h;
        let row_start = sy.saturating_mul(src_stride);
        if row_start >= src.len() {
            continue;
        }
        let s_row = &src[row_start..];
        let target_y = off_y_even + dy;
        if target_y >= dst.height {
            break;
        }
        let y_row = &mut dst.y[target_y * dst.width..(target_y + 1) * dst.width];
        let uv_row = target_y / 2;

        for dx in 0..fit_w_even {
            let sx = (dx * src_w) / fit_w_even;
            let p = sx * 4;
            if p + 2 >= s_row.len() {
                break;
            }
            let (r, g, b) = if is_bgra {
                (s_row[p + 2] as i32, s_row[p + 1] as i32, s_row[p] as i32)
            } else {
                (s_row[p] as i32, s_row[p + 1] as i32, s_row[p + 2] as i32)
            };

            // BT.709 limited range (Y: 16..235, U/V: 16..240; neutral gray -> U=V=128)
            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[off_x_even + dx] = y.clamp(16, 235) as u8;

            if (dy & 1) == 0 && (dx & 1) == 0 {
                let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                let uv_idx = uv_row * dst_uv_w + (off_x_even + dx) / 2;
                if uv_idx < dst.u.len() {
                    dst.u[uv_idx] = u.clamp(16, 240) as u8;
                    dst.v[uv_idx] = v.clamp(16, 240) as u8;
                }
            }
        }
    }
}

/// Converts packed RGB24 pixels into planar I420 with letterboxing (BT.709 limited range).
pub fn rgb24_to_i420_letterbox(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut I420Frame,
) {
    if src_w == 0
        || src_h == 0
        || dst.width < 2
        || dst.height < 2
        || src.len() < src_w.saturating_mul(src_h).saturating_mul(3)
    {
        dst.fill_black();
        return;
    }

    dst.fill_black();
    let (fit_w, fit_h, off_x, off_y) = compute_letterbox_rect(src_w, src_h, dst.width, dst.height);
    let fit_w_even = (fit_w & !1).max(2).min(dst.width);
    let off_x_even = (off_x & !1).min(dst.width.saturating_sub(fit_w_even));
    let off_y_even = (off_y & !1).min(dst.height.saturating_sub(fit_h));
    let dst_uv_w = dst.uv_width();

    for dy in 0..fit_h {
        let sy = (dy * src_h) / fit_h;
        let target_y = off_y_even + dy;
        if target_y >= dst.height {
            break;
        }
        let y_row = &mut dst.y[target_y * dst.width..(target_y + 1) * dst.width];
        let uv_row = target_y / 2;

        for dx in 0..fit_w_even {
            let sx = (dx * src_w) / fit_w_even;
            let p = (sy * src_w + sx) * 3;
            let r = src[p] as i32;
            let g = src[p + 1] as i32;
            let b = src[p + 2] as i32;

            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_row[off_x_even + dx] = y.clamp(16, 235) as u8;

            if (dy & 1) == 0 && (dx & 1) == 0 {
                let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                let uv_idx = uv_row * dst_uv_w + (off_x_even + dx) / 2;
                if uv_idx < dst.u.len() {
                    dst.u[uv_idx] = u.clamp(16, 240) as u8;
                    dst.v[uv_idx] = v.clamp(16, 240) as u8;
                }
            }
        }
    }
}

/// Computes `(fit_w, fit_h, offset_x, offset_y)` preserving source aspect ratio inside `dst`.
pub fn compute_letterbox_rect(
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> (usize, usize, usize, usize) {
    let src_ratio = src_w as f64 / src_h as f64;
    let dst_ratio = dst_w as f64 / dst_h as f64;
    if src_ratio > dst_ratio {
        let fit_w = dst_w;
        let fit_h = ((dst_w as f64 / src_ratio).round() as usize).clamp(2.min(dst_h), dst_h);
        let off_y = (dst_h - fit_h) / 2;
        (fit_w, fit_h, 0, off_y)
    } else {
        let fit_h = dst_h;
        let fit_w = ((dst_h as f64 * src_ratio).round() as usize).clamp(2.min(dst_w), dst_w);
        let off_x = (dst_w - fit_w) / 2;
        (fit_w, fit_h, off_x, 0)
    }
}

/// Scales/letterboxes an I420 frame from `(src_w, src_h)` to a packed UYVY buffer of `(dst_w, dst_h)`.
#[allow(clippy::too_many_arguments)]
pub fn i420_to_uyvy_letterbox(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    out: &mut Vec<u8>,
) {
    if src_w == dst_w && src_h == dst_h {
        i420_to_uyvy(
            y_plane, y_stride, u_plane, u_stride, v_plane, v_stride, dst_w, dst_h, out,
        );
        return;
    }

    let dw = dst_w & !1;
    out.resize(dw * dst_h * 2, 0);
    fill_black_uyvy(out);

    if src_w == 0 || src_h == 0 || dw < 2 || dst_h == 0 || y_stride == 0 || u_stride == 0 || v_stride == 0 {
        return;
    }

    let (fit_w, fit_h, off_x, off_y) = compute_letterbox_rect(src_w, src_h, dw, dst_h);
    let fit_w_even = (fit_w & !1).max(2).min(dw);
    let off_x_even = (off_x & !1).min(dw.saturating_sub(fit_w_even));
    let off_y_clamped = off_y.min(dst_h.saturating_sub(fit_h));
    let out_stride = dw * 2;

    for dy in 0..fit_h {
        let sy = (dy * src_h) / fit_h;
        let suv_y = sy / 2;
        let y_start = sy.saturating_mul(y_stride);
        let u_start = suv_y.saturating_mul(u_stride);
        let v_start = suv_y.saturating_mul(v_stride);
        if y_start >= y_plane.len() || u_start >= u_plane.len() || v_start >= v_plane.len() {
            continue;
        }
        let y_row = &y_plane[y_start..];
        let u_row = &u_plane[u_start..];
        let v_row = &v_plane[v_start..];
        let target_y = off_y_clamped + dy;
        if target_y >= dst_h {
            break;
        }
        let dst_row = &mut out[target_y * out_stride..(target_y + 1) * out_stride];

        for dx in (0..fit_w_even).step_by(2) {
            let sx0 = (dx * src_w) / fit_w_even;
            let sx1 = (((dx + 1) * src_w) / fit_w_even).min(src_w.saturating_sub(1));
            let suv_x = sx0 / 2;
            if sx0 >= y_row.len()
                || sx1 >= y_row.len()
                || suv_x >= u_row.len()
                || suv_x >= v_row.len()
            {
                break;
            }
            let o = (off_x_even + dx) * 2;
            if o + 3 >= dst_row.len() {
                break;
            }
            dst_row[o] = u_row[suv_x];
            dst_row[o + 1] = y_row[sx0];
            dst_row[o + 2] = v_row[suv_x];
            dst_row[o + 3] = y_row[sx1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_uyvy_pattern_is_bt709_black() {
        let frame = black_uyvy_frame(8, 4);
        assert_eq!(frame.len(), 8 * 4 * 2);
        for chunk in frame.chunks_exact(4) {
            assert_eq!(chunk, &[0x80, 0x10, 0x80, 0x10]);
        }
    }

    #[test]
    fn i420_to_uyvy_and_back_preserves_pixels() {
        let w = 4;
        let h = 2;
        let y = vec![16, 100, 180, 235, 20, 110, 190, 230];
        let u = vec![90, 140];
        let v = vec![110, 160];

        let mut uyvy = Vec::new();
        i420_to_uyvy(&y, w, &u, w / 2, &v, w / 2, w, h, &mut uyvy);
        assert_eq!(uyvy.len(), w * h * 2);
        assert_eq!(&uyvy[0..4], &[90, 16, 110, 100]);
        assert_eq!(&uyvy[4..8], &[140, 180, 160, 235]);

        let mut back = I420Frame::new(w, h);
        uyvy_to_i420_letterbox(&uyvy, w * 2, w, h, &mut back);
        assert_eq!(back.y, y);
        assert_eq!(back.u, u);
        assert_eq!(back.v, v);
    }

    #[test]
    fn truncated_and_odd_inputs_never_panic() {
        let mut dst = I420Frame::new(16, 10);
        // Truncated UYVY buffer with oversized stride
        uyvy_to_i420_letterbox(&[0x80, 0x10, 0x80, 0x10], 1024, 16, 10, &mut dst);
        rgba_to_i420_letterbox(&[255, 255, 255, 255], 1024, 15, 9, false, &mut dst);

        // Odd source dimensions into even UYVY
        let odd_y = vec![128u8; 15 * 9];
        let odd_uv = vec![128u8; 8 * 5];
        let mut out = Vec::new();
        i420_to_uyvy_letterbox(&odd_y, 15, &odd_uv, 8, &odd_uv, 8, 15, 9, 16, 10, &mut out);
        assert_eq!(out.len(), 16 * 10 * 2);

        // Truncated I420 planes fall back cleanly
        i420_to_uyvy(&[16u8; 4], 8, &[128u8; 1], 4, &[128u8; 1], 4, 8, 4, &mut out);
        assert_eq!(out.len(), 8 * 4 * 2);
    }

    #[test]
    fn rgb_white_maps_to_neutral_bt709_chroma() {
        let mut dst = I420Frame::new(4, 2);
        let white = vec![255u8; 4 * 2 * 3];
        rgb24_to_i420_letterbox(&white, 4, 2, &mut dst);
        assert_eq!(dst.y[0], 235);
        assert_eq!(dst.u[0], 128);
        assert_eq!(dst.v[0], 128);
    }

    #[test]
    fn letterbox_rect_preserves_aspect_ratio() {
        // 16:9 inside 16:9 fills exactly
        assert_eq!(compute_letterbox_rect(1920, 1080, 1280, 720), (1280, 720, 0, 0));
        // 4:3 inside 16:9 pillarboxes horizontally
        let (w, h, ox, oy) = compute_letterbox_rect(640, 480, 1280, 720);
        assert_eq!(h, 720);
        assert_eq!(oy, 0);
        assert_eq!(w, 960);
        assert_eq!(ox, 160);
    }
}
