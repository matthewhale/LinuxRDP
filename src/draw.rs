//! Software painting for the connection form, the top pane, and the tab strip.

use crate::font::FONT8X8;

pub const BG: u32 = 0x00121418;
pub const PANEL: u32 = 0x001c242e;
pub const BAR: u32 = 0x00222b36;
pub const EDGE: u32 = 0x003a4654;
pub const TEXT: u32 = 0x00e7eef6;
pub const MUTED: u32 = 0x00b8c5d1;
pub const ACCENT: u32 = 0x002f6feb;
pub const ACCENT_TEXT: u32 = 0x00f4f8ff;
pub const FIELD: u32 = 0x00141a22;
pub const DANGER: u32 = 0x00843333;

pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
}

impl Canvas<'_> {
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.w);
        let y1 = (y + h).min(self.h);
        for row in y0..y1 {
            let start = (row * self.w + x0) as usize;
            let end = (row * self.w + x1) as usize;
            self.px[start..end].fill(color);
        }
    }

    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        self.rect(x, y, w, 1, color);
        self.rect(x, y + h - 1, w, 1, color);
        self.rect(x, y, 1, h, color);
        self.rect(x + w - 1, y, 1, h, color);
    }

    pub fn text(&mut self, x: i32, y: i32, text: &str, color: u32, scale: i32) -> i32 {
        let scale = scale.max(1);
        let mut cursor = x;
        for ch in text.chars() {
            cursor += self.glyph(cursor, y, ch, color, scale) + scale;
        }
        cursor - x
    }

    fn glyph(&mut self, x: i32, y: i32, ch: char, color: u32, scale: i32) -> i32 {
        let index = u32::from(ch);
        let glyph = if index < 128 {
            FONT8X8[index as usize]
        } else {
            FONT8X8[b'?' as usize]
        };
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..8 {
                // font8x8_basic: LSB is the leftmost pixel in each row.
                if bits & (1 << col) != 0 {
                    self.rect(
                        x + col * scale,
                        y + row as i32 * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
        8 * scale
    }

    /// Copy `src` into the rectangle, stretching with fast nearest-neighbor sampling.
    pub fn blit(&mut self, dx: i32, dy: i32, dw: i32, dh: i32, src: &[u32], sw: i32, sh: i32) {
        if dw <= 0 || dh <= 0 || sw <= 0 || sh <= 0 || src.is_empty() {
            return;
        }
        let expected_src = (sw as usize).saturating_mul(sh as usize);
        if src.len() < expected_src {
            return;
        }
        if sw == dw && sh == dh && dx == 0 && dy == 0 && sw == self.w && sh == self.h && src.len() == self.px.len() {
            self.px.copy_from_slice(src);
            return;
        }
        let row_start = (-dy).max(0);
        let row_end = dh.min(self.h - dy);
        let col_start = (-dx).max(0);
        let col_end = dw.min(self.w - dx);
        if row_start >= row_end || col_start >= col_end {
            return;
        }
        let dst_w = self.w as usize;
        let src_w = sw as usize;

        // 1:1 pixel copy fast path (memcpy per row — works at any x/y offset).
        if sw == dw && sh == dh {
            let copy_len = (col_end - col_start) as usize;
            let src_x = col_start as usize;
            let dst_x = (dx + col_start) as usize;
            for row in row_start..row_end {
                let s_off = (row as usize) * src_w + src_x;
                let d_off = ((dy + row) as usize) * dst_w + dst_x;
                self.px[d_off..d_off + copy_len].copy_from_slice(&src[s_off..s_off + copy_len]);
            }
            return;
        }

        // Scaled fast path: precompute source X indices once (zero per-pixel division).
        let x_lut: Vec<usize> = (col_start..col_end)
            .map(|col| ((col as i64 * sw as i64) / dw as i64) as usize)
            .collect();
        let dst_x = (dx + col_start) as usize;
        let vis_w = x_lut.len();
        for row in row_start..row_end {
            let sy = ((row as i64 * sh as i64) / dh as i64) as usize;
            let s_row = &src[sy * src_w..(sy + 1) * src_w];
            let d_off = ((dy + row) as usize) * dst_w + dst_x;
            let d_row = &mut self.px[d_off..d_off + vis_w];
            for (dst_px, &sx) in d_row.iter_mut().zip(&x_lut) {
                *dst_px = s_row[sx];
            }
        }
    }
}

pub fn text_width(text: &str, scale: i32) -> i32 {
    let scale = scale.max(1);
    let chars = text.chars().count() as i32;
    if chars == 0 {
        0
    } else {
        chars * 9 * scale - scale
    }
}

pub fn fit_text(text: &str, max_px: i32, scale: i32) -> String {
    if text_width(text, scale) <= max_px {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let next = format!("{out}{ch}...");
        if text_width(&next, scale) > max_px {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "...".to_owned()
    } else {
        format!("{out}...")
    }
}

pub fn wrap_lines(text: &str, max_px: i32, scale: i32, max_lines: usize) -> Vec<String> {
    if max_lines == 0 || text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if text_width(&candidate, scale) <= max_px {
            current = candidate;
        } else if lines.len() + 1 >= max_lines {
            let rest = if current.is_empty() {
                word.to_owned()
            } else {
                format!("{current} {word}")
            };
            lines.push(fit_text(&rest, max_px, scale));
            return lines;
        } else {
            if !current.is_empty() {
                lines.push(current);
            }
            current = fit_text(word, max_px, scale);
        }
    }
    if !current.is_empty() {
        lines.push(fit_text(&current, max_px, scale));
    }
    lines
}
