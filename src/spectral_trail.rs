//! Spectral Trail: a scrolling print of the actual FFT, not a decorative animation.
//! Left to right follows the analyser's logarithmic bands; time flows bottom to top.

use crate::config::Theme;
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::collections::VecDeque;

type Rgb = [u8; 3];

// The resolved presets use truecolor, but custom themes may use ANSI names.
fn rgb(c: Color, fallback: Rgb) -> Rgb {
    const ANSI: [Rgb; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    let i = match c {
        Color::Reset => return fallback,
        Color::Rgb(r, g, b) => return [r, g, b],
        Color::Indexed(i) => i,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
    };
    match i {
        0..=15 => ANSI[usize::from(i)],
        16..=231 => {
            let v = i - 16;
            let axis = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            [axis(v / 36), axis(v / 6 % 6), axis(v % 6)]
        }
        _ => [8 + 10 * (i - 232); 3],
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| {
        (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t).round() as u8
    })
}

fn luma(c: Rgb) -> f32 {
    let [r, g, b] = c.map(|n| {
        let v = f32::from(n) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

// Only adjust a theme hue when it would disappear against the canvas. Three
// anchors are corrected once per draw, not per pixel. Light themes darken ink.
fn readable(ink: Rgb, paper: f32) -> Rgb {
    if contrast(luma(ink), paper) >= 4.5 {
        return ink;
    }
    let pole = if contrast(0.0, paper) > contrast(1.0, paper) {
        [0; 3]
    } else {
        [255; 3]
    };
    for step in 1..16 {
        let c = mix(ink, pole, step as f32 / 16.0);
        if contrast(luma(c), paper) >= 4.5 {
            return c;
        }
    }
    pole
}

fn amplitude(frame: &[f32], x: usize, width: usize) -> f32 {
    let n = frame.len();
    let clean = |v: f32| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    if n == 0 {
        return 0.0;
    }
    if n >= width {
        // Peak pool, rather than point sample: thin terminal views must not
        // discard isolated bass hits or high-frequency transients.
        return frame[x * n / width..(x + 1) * n / width]
            .iter()
            .copied()
            .map(clean)
            .fold(0.0, f32::max);
    }
    let p = x as f32 * (n - 1) as f32 / (width - 1) as f32;
    let lo = (p as usize).min(n - 1);
    let hi = (lo + 1).min(n - 1);
    let a = clean(frame[lo]);
    a + (clean(frame[hi]) - a) * p.fract()
}

/// Draw two instants per cell, oldest above newest. History is never stretched
/// vertically: an impulse moves upward by half a cell for each captured frame.
pub fn draw_trail(buf: &mut Buffer, rect: Rect, theme: &Theme, history: &VecDeque<Vec<f32>>) {
    let clip = rect.intersection(buf.area);
    if clip.is_empty() {
        return;
    }
    let canvas = rgb(theme.surface, [20, 24, 34]);
    let paper = luma(canvas);
    let raw = [
        rgb(theme.accent2, [156, 126, 234]),
        rgb(theme.accent, [86, 204, 207]),
        rgb(theme.warning, [243, 181, 107]),
    ];
    let stops = raw.map(|c| readable(c, paper));
    let frame = |age: usize| {
        history
            .len()
            .checked_sub(age + 1)
            .and_then(|i| history.get(i))
            .map_or(&[][..], Vec::as_slice)
    };
    let width = usize::from(rect.width);
    for sx in clip.left()..clip.right() {
        let x = usize::from(sx - rect.left());
        let f = x as f32 / width.saturating_sub(1).max(1) as f32;
        // The three continuous frequency regions are the guides: no idle
        // grid, clock-driven sparks or painted-in noise floor.
        let ink = if f < 0.5 {
            mix(stops[0], stops[1], f * 2.0)
        } else {
            mix(stops[1], stops[2], f * 2.0 - 1.0)
        };
        let swatches: [Color; 16] = std::array::from_fn(|level| {
            let [r, g, b] = mix(canvas, ink, level as f32 / 15.0);
            Color::Rgb(r, g, b)
        });
        let sample = |s: &[f32]| {
            let v = amplitude(s, x, width);
            if v <= 0.018 {
                0
            } else {
                (v.sqrt() * 15.0).round() as usize
            }
        };
        for sy in clip.top()..clip.bottom() {
            let age = usize::from(rect.bottom() - 1 - sy) * 2;
            let (upper, lower) = (sample(frame(age + 1)), sample(frame(age)));
            let cell = &mut buf[(sx, sy)];
            cell.reset();
            match (upper, lower) {
                (0, 0) => {
                    cell.set_bg(theme.surface);
                }
                (u, 0) => {
                    cell.set_char('▀').set_fg(swatches[u]).set_bg(theme.surface);
                }
                (0, d) => {
                    cell.set_char('▄').set_fg(swatches[d]).set_bg(theme.surface);
                }
                (u, d) => {
                    cell.set_char('▀').set_fg(swatches[u]).set_bg(swatches[d]);
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_climbs_one_half_cell_per_frame_and_drains() {
        let rect = Rect::new(0, 0, 1, 2);
        let theme = Theme::preset("midnight");
        let mut b = Buffer::empty(rect);
        let mut h = VecDeque::from([vec![1.0]]);
        for expected in [[" ", "▄"], [" ", "▀"], ["▄", " "], ["▀", " "], [" ", " "]] {
            draw_trail(&mut b, rect, &theme, &h);
            assert_eq!([b[(0, 0)].symbol(), b[(0, 1)].symbol()], expected);
            h.push_back(vec![0.0]);
        }
    }

    #[test]
    fn narrow_view_keeps_edges_and_a_one_bin_transient_wide_view_spans_full_width() {
        let theme = Theme::preset("midnight");
        let rect = Rect::new(0, 0, 3, 1);
        let mut b = Buffer::empty(rect);
        let mut s = vec![0.0; 20];
        s[0] = 1.0;
        s[9] = 1.0;
        s[19] = 1.0;
        draw_trail(&mut b, rect, &theme, &VecDeque::from([s]));
        for x in 0..3 {
            assert_eq!(b[(x, 0)].symbol(), "▄");
        }
        let rect = Rect::new(0, 0, 81, 1);
        let mut b = Buffer::empty(rect);
        draw_trail(&mut b, rect, &theme, &VecDeque::from([vec![1.0; 2]]));
        assert!(b.content.iter().all(|c| c.symbol() == "▄"));
        assert_ne!(b[(0, 0)].fg, b[(40, 0)].fg);
        assert_ne!(b[(40, 0)].fg, b[(80, 0)].fg);
    }

    #[test]
    fn silence_nonfinite_and_empty_spectrum_leave_no_marks() {
        let rect = Rect::new(4, 8, 6, 2);
        let mut b = Buffer::empty(rect);
        let theme = Theme::preset("nord");
        let h = VecDeque::from([
            vec![],
            vec![f32::INFINITY, f32::NAN, -1.0, 0.0],
            vec![0.004],
        ]);
        for c in &mut b.content {
            c.set_char('█').set_bg(Color::Red);
        }
        draw_trail(&mut b, rect, &theme, &h);
        assert!(
            b.content
                .iter()
                .all(|c| c.symbol() == " " && c.bg == theme.surface)
        );
    }

    #[test]
    fn clipped_view_samples_the_original_coordinates_without_touching_neighbors() {
        let theme = Theme::preset("nord");
        let rect = Rect::new(1, 1, 5, 3);
        let mut full = Buffer::empty(rect);
        let bounds = Rect::new(3, 2, 5, 3);
        let mut clip = Buffer::empty(bounds);
        let h = VecDeque::from([vec![0.2], vec![0.0, 0.3, 1.0], vec![0.8, 0.05]]);
        for c in &mut clip.content {
            c.set_char('!');
        }
        draw_trail(&mut full, rect, &theme, &h);
        draw_trail(&mut clip, rect, &theme, &h);
        for y in bounds.top()..bounds.bottom() {
            for x in bounds.left()..bounds.right() {
                if x < rect.right() && y < rect.bottom() {
                    assert_eq!(clip[(x, y)], full[(x, y)]);
                } else {
                    assert_eq!(clip[(x, y)].symbol(), "!");
                }
            }
        }
        draw_trail(&mut clip, Rect::new(13, 10, 0, 0), &theme, &h);
    }

    #[test]
    fn high_energy_ink_remains_visible_on_extreme_dark_and_light_custom_themes() {
        let mut theme = Theme::preset("midnight");
        let rect = Rect::new(0, 0, 3, 1);
        for color in [Color::Black, Color::White] {
            theme.surface = color;
            theme.accent = color;
            theme.accent2 = color;
            theme.warning = color;
            let mut b = Buffer::empty(rect);
            draw_trail(
                &mut b,
                rect,
                &theme,
                &VecDeque::from([vec![0.15], vec![1.0]]),
            );
            let cell = &b[(1, 0)];
            let paper = luma(rgb(theme.surface, [0; 3]));
            assert!(contrast(luma(rgb(cell.bg, [0; 3])), paper) >= 4.5);
            assert_ne!(cell.fg, cell.bg);
        }
    }
}
