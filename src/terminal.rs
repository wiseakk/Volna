//! Terminal cell metrics.
//!
//! Terminals report the window size in cells and (optionally) in pixels. The
//! pixel size is what makes artwork look square: a cell is rarely 10x20
//! pixels, and high-DPI or large-font terminals differ a lot. When the
//! terminal does not report pixels we fall back to a conservative estimate.

/// Approximate pixel dimensions of one terminal cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CellSize {
    pub width: u16,
    pub height: u16,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width: 10,
            height: 20,
        }
    }
}

impl CellSize {
    /// Derives the cell size from a `TIOCGWINSZ`-style report. Zero pixel
    /// values (common in multiplexers and some terminals) fall back to the
    /// default estimate. The result is clamped to plausible values so a
    /// broken report cannot produce gigantic image payloads.
    pub fn from_window(columns: u16, rows: u16, pixel_width: u16, pixel_height: u16) -> Self {
        if columns == 0 || rows == 0 || pixel_width == 0 || pixel_height == 0 {
            return Self::default();
        }
        let width = pixel_width / columns;
        let height = pixel_height / rows;
        if !(4..=40).contains(&width) || !(6..=64).contains(&height) {
            return Self::default();
        }
        Self { width, height }
    }

    /// Pixel width of a block of `cols` cells.
    pub fn px_width(self, cols: u16) -> u32 {
        u32::from(cols) * u32::from(self.width)
    }

    /// Pixel height of a block of `rows` cells.
    pub fn px_height(self, rows: u16) -> u32 {
        u32::from(rows) * u32::from(self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_cells_and_falls_back() {
        assert_eq!(
            CellSize::from_window(100, 40, 1000, 800),
            CellSize {
                width: 10,
                height: 20
            }
        );
        assert_eq!(
            CellSize::from_window(80, 24, 960, 576),
            CellSize {
                width: 12,
                height: 24
            }
        );
        assert_eq!(CellSize::from_window(100, 40, 0, 0), CellSize::default());
        assert_eq!(CellSize::from_window(0, 40, 1000, 800), CellSize::default());
        // Implausible reports are ignored.
        assert_eq!(
            CellSize::from_window(10, 10, 10_000, 10_000),
            CellSize::default()
        );
    }

    #[test]
    fn pixel_helpers() {
        let cell = CellSize {
            width: 8,
            height: 16,
        };
        assert_eq!(cell.px_width(10), 80);
        assert_eq!(cell.px_height(10), 160);
    }
}
