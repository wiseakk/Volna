//! Terminal user interface: layout and custom buffer rendering.

use crate::app::{
    AlbumCoverTarget, AlbumGridCover, App, Detail, DragTarget, FocusLyricHits, ListCursor,
    ListKind, LyricsState, Modal, ScrollbarHit, ScrollbarTarget, SettingsRow, ToastKind, View,
};
use crate::config::{
    AlbumViewMode, ColumnMode, CoverSize, Density, MiniMode, Theme, VisualizerMode, color_to_rgb,
};
use crate::lyrics::current_line_index;
use crate::model::{Track, VARIOUS_ARTISTS};
use crate::soulseek;
use crate::terminal::CellSize;
use crate::util::{
    compress_home, display_width, format_time, format_total, lerp_rgb, spinner_frame, truncate,
    truncate_left, wrap_text,
};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

pub const MIN_WIDTH: u16 = 56;
pub const MIN_HEIGHT: u16 = 14;
const SIDEBAR_MIN_WIDTH: u16 = 78;
const SIDEBAR_TOGGLE_WIDTH: u16 = 2;

/// F7 help entry: the Soulseek edition has no native Yandex download key.
#[cfg(feature = "soulseek-edition")]
const CATALOG_KEYS_HINT: &str = "Yandex Music catalogue · Enter search or refresh playlist · Ctrl+D import · Ctrl+A queue · Ctrl+E export";
#[cfg(not(feature = "soulseek-edition"))]
const CATALOG_KEYS_HINT: &str = "Yandex Music catalogue · Enter search or refresh playlist · Ctrl+W download · Ctrl+D import · Ctrl+A queue · Ctrl+E export";

/// Catalogue footer hint, matching the keys the edition actually supports.
#[cfg(feature = "soulseek-edition")]
const CATALOG_FOOTER_HINT: &str =
    "Ctrl+D Luna import · Ctrl+A queue · Ctrl+E export · F8 transfers · Esc";
#[cfg(not(feature = "soulseek-edition"))]
const CATALOG_FOOTER_HINT: &str = "Ctrl+W Yandex download · Ctrl+D Luna import · Ctrl+A queue · Ctrl+E export · F8 transfers · Esc";

#[derive(Clone, Copy, Debug)]
pub struct CoverLayout {
    pub cols: u16,
    pub rows: u16,
    pub rect: Rect,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub area: Rect,
    pub too_small: bool,
    pub header: Rect,
    pub tabs: Option<Rect>,
    pub sidebar: Option<Rect>,
    pub sidebar_sep_x: Option<u16>,
    pub main: Rect,
    pub right: Option<Rect>,
    pub right_sep_x: Option<u16>,
    pub bottom: Rect,
    pub cover: Option<CoverLayout>,
    pub mini: bool,
    pub compact: bool,
    pub focus: bool,
}

/// User-controlled layout inputs. `Default` reproduces the classic wide
/// layout so layout math can be tested without constructing an `App`.
#[derive(Clone, Copy, Debug)]
pub struct LayoutOptions {
    pub show_sidebar: bool,
    pub show_right: bool,
    pub cover_size: CoverSize,
    pub cell: CellSize,
    pub sidebar_width: u16,
    pub right_width: u16,
    pub mini: MiniMode,
    pub density: Density,
    pub focus: bool,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            show_sidebar: true,
            show_right: true,
            cover_size: CoverSize::Medium,
            cell: CellSize::default(),
            sidebar_width: 22,
            right_width: 34,
            mini: MiniMode::Auto,
            density: Density::Comfortable,
            focus: false,
        }
    }
}

fn percent(width: u16, share: u16) -> u16 {
    (u32::from(width) * u32::from(share) / 100) as u16
}

pub fn compute_layout(area: Rect) -> Layout {
    compute_layout_with(area, LayoutOptions::default())
}

pub fn compute_layout_with(area: Rect, opts: LayoutOptions) -> Layout {
    let too_small = area.width < MIN_WIDTH || area.height < MIN_HEIGHT;
    if too_small {
        return Layout {
            area,
            too_small,
            header: Rect::default(),
            tabs: None,
            sidebar: None,
            sidebar_sep_x: None,
            main: Rect::default(),
            right: None,
            right_sep_x: None,
            bottom: Rect::default(),
            cover: None,
            mini: false,
            compact: false,
            focus: false,
        };
    }
    let mini = match opts.mini {
        MiniMode::On => true,
        MiniMode::Off => false,
        MiniMode::Auto => area.width < 72 || area.height < 20,
    };
    let compact = mini || opts.density == Density::Compact;
    let header = Rect::new(area.x, area.y, area.width, 1);
    let focus = opts.focus;
    let bottom_h = if focus || compact { 3u16 } else { 4u16 }.min(area.height);
    let bottom = Rect::new(area.x, area.bottom() - bottom_h, area.width, bottom_h);
    let mut body_y = area.y + 1;
    let body_bottom = bottom.y;
    if focus {
        let body_h = body_bottom.saturating_sub(body_y);
        let pad_x = if area.width >= 80 { 2 } else { 1 };
        let main = Rect::new(
            area.x + pad_x,
            body_y,
            area.width.saturating_sub(pad_x * 2),
            body_h,
        );
        let cover = fit_focus_cover(main, opts.cell, opts.cover_size);
        return Layout {
            area,
            too_small: false,
            header,
            tabs: None,
            sidebar: None,
            sidebar_sep_x: None,
            main,
            right: None,
            right_sep_x: None,
            bottom,
            cover,
            mini,
            compact,
            focus,
        };
    }
    let mut tabs = None;
    let mut sidebar = None;
    let mut sidebar_sep_x = None;
    let mut main_x = area.x;
    let mut main_w = area.width;
    // Panel widths include their margin and separator. Preserve enough space
    // for the title and artist columns before allocating either panel.
    let pad_left = if area.width >= SIDEBAR_MIN_WIDTH {
        2
    } else {
        1
    };
    let padding = pad_left + 1;
    let panel_budget = area.width.saturating_sub(56 + padding);
    let sidebar_allowed = opts.show_sidebar && !mini && area.width >= SIDEBAR_MIN_WIDTH;
    if sidebar_allowed {
        let total_sidebar = opts.sidebar_width.clamp(16, 30).min(panel_budget);
        let sep_x = area.x + total_sidebar - 1;
        sidebar = Some(Rect::new(
            area.x + 1,
            body_y,
            total_sidebar - 2,
            body_bottom.saturating_sub(body_y),
        ));
        sidebar_sep_x = Some(sep_x);
        main_x = area.x + total_sidebar;
        main_w = area.width - total_sidebar;
    } else {
        tabs = Some(Rect::new(area.x, body_y, area.width, 1));
        body_y += 1;
    }
    let body_h = body_bottom.saturating_sub(body_y);
    let right_allowed = opts.show_right && !mini && area.width >= 118 && body_h >= 15;
    let mut right = None;
    let mut right_sep_x = None;
    if right_allowed {
        let remaining = panel_budget.saturating_sub(main_x - area.x);
        let right_total = opts.right_width.clamp(26, 44).min(remaining);
        let sep_x = area.x + area.width - right_total;
        let content_x = sep_x + 2;
        let content_w = right_total - 2;
        right = Some(Rect::new(content_x, body_y, content_w, body_h));
        right_sep_x = Some(sep_x);
        main_w = sep_x.saturating_sub(main_x);
    }
    let main = Rect::new(
        main_x + pad_left,
        body_y,
        main_w.saturating_sub(padding),
        body_h,
    );
    let cover = right.and_then(|content| {
        // Work in real pixels: choose the largest square that fits the panel
        // (height leaves room for metadata and Up Next), scale it by the
        // configured cover size and convert back to cells with the real cell
        // dimensions. The block stays square in pixels for any cell shape.
        let cell_w = f64::from(opts.cell.width.max(1));
        let cell_h = f64::from(opts.cell.height.max(1));
        let max_cols = content.width.saturating_sub(2).max(1);
        let max_rows = content.height.saturating_sub(10).max(2);
        let avail_w = f64::from(max_cols) * cell_w;
        let avail_h = f64::from(max_rows) * cell_h;
        let side = avail_w.min(avail_h) * opts.cover_size.factor();
        let mut cols = (side / cell_w).floor() as u16;
        let mut rows = (side / cell_h).floor() as u16;
        if cols < 6 || rows < 3 {
            return None;
        }
        cols = cols.clamp(6, max_cols);
        rows = rows.clamp(3, max_rows);
        let x = content.x + content.width.saturating_sub(cols) / 2;
        let y = content.y + 2;
        Some(CoverLayout {
            cols,
            rows,
            rect: Rect::new(x, y, cols, rows),
        })
    });
    Layout {
        area,
        too_small: false,
        header,
        tabs,
        sidebar,
        sidebar_sep_x,
        main,
        right,
        right_sep_x,
        bottom,
        cover,
        mini,
        compact,
        focus,
    }
}

#[derive(Clone, Copy)]
enum FocusArrangement {
    Stacked,
    // Short, wide panes: art occupies its own column. Metadata and lyrics
    // share the other column, rather than spending scarce rows above it.
    ArtBesideText(u16),
    // Tall, wide panes: art + metadata on the left, lyrics on the right.
    LyricsBesideArt(u16),
}

fn focus_arrangement(main: Rect) -> FocusArrangement {
    if main.width >= 60 && main.height <= 23 {
        FocusArrangement::ArtBesideText(percent(main.width, 30).clamp(16, 44))
    } else if main.width >= 88 {
        FocusArrangement::LyricsBesideArt(percent(main.width, 40).clamp(28, 52))
    } else {
        FocusArrangement::Stacked
    }
}

fn preferred_strip(height: u16) -> u16 {
    // Roughly a quarter of the viewport, rather than four rows even in fullscreen.
    (height.saturating_add(2) / 4).clamp(2, 20)
}

fn fit_focus_cover(main: Rect, cell: CellSize, size: CoverSize) -> Option<CoverLayout> {
    let arrangement = focus_arrangement(main);
    let cell_w = f64::from(cell.width.max(1));
    let cell_h = f64::from(cell.height.max(1));
    let upper_h = main.height.saturating_sub(preferred_strip(main.height));
    let (column, bounds_w, bounds_h) = match arrangement {
        FocusArrangement::ArtBesideText(width) => (width, width, upper_h),
        FocusArrangement::LyricsBesideArt(width) => {
            (width, width.saturating_sub(2), upper_h.saturating_sub(6))
        }
        FocusArrangement::Stacked => (
            main.width,
            main.width.saturating_sub(4),
            (main.height / 2)
                .saturating_sub(2)
                .min(upper_h.saturating_sub(6))
                .max(3),
        ),
    };
    if bounds_w < 6 || bounds_h < 3 {
        return None;
    }
    let available = (f64::from(bounds_w) * cell_w).min(f64::from(bounds_h) * cell_h);
    let side = (available * size.factor()).max(3.0 * cell_h).min(available);
    let cols = (side / cell_w).round().max(1.0) as u16;
    let rows = (side / cell_h).round().max(1.0) as u16;
    let x = main.x + (column - cols) / 2;
    Some(CoverLayout {
        cols,
        rows,
        rect: Rect::new(x, main.y, cols, rows),
    })
}

pub(crate) struct FocusRegions {
    metadata: Rect,
    lyrics: Rect,
    pub visualizer: Option<Rect>,
}

impl Layout {
    pub(crate) fn focus_regions(&self, mode: VisualizerMode) -> FocusRegions {
        let main = self.main;
        let arrangement = focus_arrangement(main);
        let cover_height = self.cover.map_or(0, |c| c.rows);
        let min_upper = match arrangement {
            FocusArrangement::ArtBesideText(_) => cover_height.max(7),
            FocusArrangement::LyricsBesideArt(_) => cover_height + 6,
            FocusArrangement::Stacked => cover_height + 6,
        };
        let available = main.height.saturating_sub(min_upper);
        let strip = preferred_strip(main.height).min(available);
        let strip_h = if mode == VisualizerMode::Off || strip < 2 {
            0
        } else {
            strip
        };
        let body = Rect::new(main.x, main.y, main.width, main.height - strip_h);
        let visualizer =
            (strip_h > 0).then(|| Rect::new(main.x, body.bottom(), main.width, strip_h));
        let y = self.cover.map_or(main.y, |c| c.rect.bottom());
        let stacked_text = |text: Rect| {
            let meta = Rect::new(
                text.x,
                text.y,
                text.width,
                text.height.saturating_sub(2).min(4),
            );
            let lyrics = Rect::new(text.x, meta.bottom(), text.width, text.height - meta.height);
            (meta, lyrics)
        };
        let (metadata, lyrics) = match arrangement {
            FocusArrangement::ArtBesideText(w) => stacked_text(Rect::new(
                body.x + w + 2,
                body.y,
                body.width - w - 2,
                body.height,
            )),
            FocusArrangement::LyricsBesideArt(w) => {
                let top = y.saturating_add(1).min(body.bottom());
                let meta = Rect::new(body.x, top, w, body.bottom() - top);
                let right = Rect::new(body.x + w + 2, body.y, body.width - w - 2, body.height);
                (meta, right)
            }
            FocusArrangement::Stacked => stacked_text(Rect::new(
                body.x,
                y,
                body.width,
                body.bottom().saturating_sub(y),
            )),
        };
        FocusRegions {
            metadata,
            lyrics,
            visualizer,
        }
    }
}

// ---------------------------------------------------------------- primitives

fn style(_theme: &Theme, fg: Color, bg: Color) -> Style {
    Style::default().fg(fg).bg(bg)
}

fn fill_rect(buf: &mut Buffer, rect: Rect, st: Style) {
    let clipped = rect.intersection(buf.area);
    for y in clipped.top()..clipped.bottom() {
        for x in clipped.left()..clipped.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(st);
            }
        }
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, max_w: u16, text: &str, st: Style) {
    if max_w == 0 || y < buf.area.y || y >= buf.area.bottom() || x >= buf.area.right() {
        return;
    }
    let clipped = Rect::new(x, y, max_w, 1).intersection(buf.area);
    if clipped.is_empty() {
        return;
    }
    let w = clipped.width as usize;
    if display_width(text) <= w {
        buf.set_stringn(clipped.x, clipped.y, text, w, st);
    } else {
        buf.set_stringn(clipped.x, clipped.y, truncate(text, w), w, st);
    }
}

fn put_right(buf: &mut Buffer, x: u16, y: u16, width: u16, text: &str, st: Style) {
    if width == 0 {
        return;
    }
    let shown = truncate(text, width as usize);
    let w = display_width(&shown) as u16;
    let dx = x + width.saturating_sub(w);
    put(buf, dx, y, w, &shown, st);
}

fn put_centered(buf: &mut Buffer, x: u16, y: u16, width: u16, text: &str, st: Style) {
    if width == 0 {
        return;
    }
    let shown = truncate(text, width as usize);
    let w = display_width(&shown) as u16;
    let dx = x + width.saturating_sub(w) / 2;
    put(buf, dx, y, w, &shown, st);
}

/// Draws styled spans left-to-right clipped to `max_w`. Returns cells used.
fn draw_spans(buf: &mut Buffer, x: u16, y: u16, max_w: u16, spans: &[(&str, Style)]) -> u16 {
    let mut cx = x;
    let mut remaining = max_w;
    for (text, st) in spans {
        if remaining == 0 || text.is_empty() {
            continue;
        }
        let w = display_width(text) as u16;
        let shown_w = w.min(remaining);
        put(buf, cx, y, remaining, text, *st);
        cx = cx.saturating_add(shown_w);
        remaining = remaining.saturating_sub(shown_w);
    }
    cx.saturating_sub(x)
}

fn draw_gradient_line(buf: &mut Buffer, x: u16, y: u16, width: u16, theme: &Theme, subtle: f64) {
    let accent = theme.rgb_accent();
    let accent2 = theme.rgb_accent2();
    let surface = color_to_rgb(theme.surface).unwrap_or((0x18, 0x1D, 0x2B));
    let denom = f64::from(width.saturating_sub(1).max(1));
    for i in 0..width {
        let t = f64::from(i) / denom;
        let mixed = lerp_rgb(surface, lerp_rgb(accent, accent2, t), subtle);
        let color = Color::Rgb(mixed.0, mixed.1, mixed.2);
        put(
            buf,
            x + i,
            y,
            1,
            "─",
            Style::default().fg(color).bg(theme.surface),
        );
    }
}

fn draw_separator(buf: &mut Buffer, area: Rect, x: u16, theme: &Theme) {
    for y in area.y..area.bottom() {
        put(buf, x, y, 1, "│", style(theme, theme.border, theme.surface));
    }
}

/// The top of the separator when expanded, or a dedicated slot before the
/// tabs when collapsed. Neither slot intersects any other mouse target.
fn sidebar_toggle_slot(layout: &Layout) -> Option<Rect> {
    (layout.area.width >= SIDEBAR_MIN_WIDTH && !layout.mini).then(|| {
        Rect::new(
            layout.sidebar_sep_x.unwrap_or(layout.area.x),
            layout.header.bottom(),
            SIDEBAR_TOGGLE_WIDTH,
            1,
        )
    })
}

fn draw_sidebar_toggle(buf: &mut Buffer, slot: Rect, expanded: bool, app: &mut App) {
    let theme = app.theme;
    let glyph = if expanded { "◂" } else { "▸" };
    let st = style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD);
    fill_rect(buf, slot, st);
    put(buf, slot.x, slot.y, slot.width, glyph, st);
    app.hits.sidebar_toggle = Some(slot);
}

// --------------------------------------------------------------------- draw

pub fn draw(frame: &mut Frame, app: &mut App) {
    let layout = compute_layout_with(frame.area(), app.layout_options());
    draw_with_layout(frame, app, layout);
}

/// Render the exact geometry used to prepare the current frame.
pub fn draw_with_layout(frame: &mut Frame, app: &mut App, layout: Layout) {
    let area = frame.area();
    app.album_grid_slots.clear();
    app.album_detail_slot = None;
    let mut cursor = None;
    {
        let buf = frame.buffer_mut();
        let theme = app.theme;
        let surface = style(&theme, theme.text, theme.surface);
        if layout.focus {
            // The gradient and playback bar each paint their own background.
            fill_rect(buf, layout.header, surface);
            let margin = layout.main.x - area.x;
            for x in [area.x, layout.main.right()] {
                fill_rect(
                    buf,
                    Rect::new(x, layout.main.y, margin, layout.main.height),
                    surface,
                );
            }
        } else {
            fill_rect(buf, area, surface);
        }
        app.hits = crate::app::HitAreas::default();
        if layout.too_small {
            draw_too_small(buf, area, &theme);
        } else {
            draw_header(buf, &layout, app);
            let main_cursor = if layout.focus {
                draw_focus(buf, &layout, app);
                None
            } else {
                let toggle = sidebar_toggle_slot(&layout);
                if let Some(tabs) = layout.tabs {
                    let reserved = toggle.map_or(0, |slot| slot.width);
                    let tabs = Rect::new(
                        tabs.x + reserved,
                        tabs.y,
                        tabs.width - reserved,
                        tabs.height,
                    );
                    draw_tabs(buf, tabs, app);
                }
                if let Some(sidebar) = layout.sidebar {
                    draw_sidebar(buf, &layout, sidebar, app);
                    if let Some(sep_x) = layout.sidebar_sep_x {
                        draw_separator(buf, sidebar, sep_x, &theme);
                    }
                }
                if let Some(slot) = toggle {
                    draw_sidebar_toggle(buf, slot, layout.sidebar.is_some(), app);
                }
                let cursor = draw_main(buf, &layout, app);
                if let Some(right) = layout.right {
                    if let Some(sep_x) = layout.right_sep_x {
                        draw_separator(buf, right, sep_x, &theme);
                    }
                    draw_right_panel(buf, &layout, right, app);
                }
                cursor
            };
            if layout.focus {
                draw_focus_bottom(buf, &layout, app);
            } else {
                draw_bottom(buf, &layout, app);
            }
            cursor = if let Some(modal) = app.modal.clone() {
                draw_modal(buf, area, app, &modal)
            } else {
                main_cursor
            };
        }
    }
    if let Some(pos) = cursor {
        frame.set_cursor_position(pos);
    }
}

fn draw_too_small(buf: &mut Buffer, area: Rect, theme: &Theme) {
    let title = "Terminal too small";
    let needs = format!("Volna needs at least {MIN_WIDTH}×{MIN_HEIGHT}");
    let current = format!("Current size: {}×{}", area.width, area.height);
    let cy = area.y + area.height / 2;
    put_centered(
        buf,
        area.x,
        cy.saturating_sub(1),
        area.width,
        title,
        style(theme, theme.accent, theme.surface).add_modifier(Modifier::BOLD),
    );
    put_centered(
        buf,
        area.x,
        cy,
        area.width,
        &needs,
        style(theme, theme.muted, theme.surface),
    );
    if cy + 1 < area.bottom() {
        put_centered(
            buf,
            area.x,
            cy + 1,
            area.width,
            &current,
            style(theme, theme.muted, theme.surface),
        );
    }
}

fn draw_header(buf: &mut Buffer, layout: &Layout, app: &mut App) {
    let theme = app.theme;
    let area = layout.header;
    let bg = theme.surface;
    let y = area.y;
    let x = area.x + 1;
    let max_w = area.width.saturating_sub(2);

    // Right side: scan status and toast.
    let scan_text = app.scan.scanning.then(|| {
        format!(
            "{} Scanning {}/{}",
            spinner_frame((app.tick / 2) as usize),
            app.scan.scanned,
            app.scan.total
        )
    });
    let toast = app.toast.as_ref().map(|t| (t.text.clone(), t.kind));
    let toast_color = |kind: ToastKind| match kind {
        ToastKind::Info => theme.accent,
        ToastKind::Success => theme.success,
        ToastKind::Warn => theme.warning,
        ToastKind::Error => theme.error,
    };
    let mut right_text = String::new();
    let mut right_color = theme.accent2;
    if let Some(scan) = &scan_text {
        right_text.push_str(scan);
        right_color = theme.accent2;
    }
    if let Some((text, kind)) = &toast {
        if !right_text.is_empty() {
            right_text.push_str("  ·  ");
        }
        right_text.push_str(text);
        right_color = toast_color(*kind);
    }
    if right_text.is_empty() && app.mpv_error.is_some() {
        right_text = "⚠ audio unavailable".to_string();
        right_color = theme.warning;
    }
    let max_right = max_w / 2;
    let right_shown = truncate_left(&right_text, max_right as usize);
    let right_w = display_width(&right_shown) as u16;
    if !right_shown.is_empty() {
        let rx = x + max_w.saturating_sub(right_w);
        put(
            buf,
            rx,
            y,
            right_w,
            &right_shown,
            style(&theme, right_color, bg),
        );
    }

    let left_max = max_w.saturating_sub(if right_w > 0 { right_w + 2 } else { 0 });
    let wave_flag = if app.radio_enabled { "  ≋ WAVE" } else { "" };
    let brand_style = style(&theme, theme.accent, bg).add_modifier(Modifier::BOLD);
    let crumb_style = style(&theme, theme.muted, bg);
    let crumb = if layout.focus {
        "  /  Focus Mode".to_string()
    } else {
        match (&app.detail, app.view) {
            (Some(Detail::Album(key)), _) => {
                let name = app
                    .library
                    .find_album(key)
                    .map(|i| app.library.albums[i].title.clone())
                    .unwrap_or_else(|| "Album".to_string());
                format!("  /  Albums  /  {name}")
            }
            (Some(Detail::Artist(name)), _) => format!("  /  Artists  /  {name}"),
            (None, view) => format!("  /  {}", view.title()),
        }
    };
    draw_spans(
        buf,
        x,
        y,
        left_max,
        &[
            ("≈ VOLNA", brand_style),
            (wave_flag, brand_style),
            (&crumb, crumb_style),
        ],
    );
}

fn draw_tabs(buf: &mut Buffer, area: Rect, app: &mut App) {
    let theme = app.theme;
    let bg = theme.surface;
    fill_rect(buf, area, style(&theme, theme.muted, bg));
    // The Soulseek entry joins the view tabs so narrow screens (which have
    // no sidebar) still get a visible, clickable point. When the six tabs
    // cannot fit, the number prefixes drop so the entry stays on screen;
    // the number keys keep working as shortcuts either way.
    let soulseek_label = " ⌕ Soulseek ";
    let soulseek_w = display_width(soulseek_label) as u16;
    let view_label = |view: View, numbered: bool| {
        if numbered {
            format!(" {} {} ", view.key(), view.title())
        } else {
            format!(" {} ", view.title())
        }
    };
    let full_w: u16 = View::ALL
        .iter()
        .map(|view| display_width(&view_label(*view, true)) as u16)
        .sum::<u16>()
        + soulseek_w;
    let numbered = full_w <= area.width;
    let mut cx = area.x;
    for view in View::ALL {
        if cx >= area.right() {
            break;
        }
        let label = view_label(view, numbered);
        let w = display_width(&label) as u16;
        let avail = area.right().saturating_sub(cx).min(w);
        let selected = app.view == view && app.detail.is_none();
        let (fg, bg_row, bold) = if selected {
            (theme.accent, theme.surface_hi, true)
        } else {
            (theme.muted, bg, false)
        };
        let mut st = style(&theme, fg, bg_row);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        let rect = Rect::new(cx, area.y, avail, 1);
        fill_rect(buf, rect, st);
        put(
            buf,
            cx + 1,
            area.y,
            avail.saturating_sub(1),
            label.trim_start(),
            st,
        );
        app.hits.tab_items.push((rect, view));
        cx = cx.saturating_add(w);
    }
    // The Soulseek tab comes last; highlighted while its modal is open.
    if cx < area.right() {
        let avail = area.right().saturating_sub(cx).min(soulseek_w);
        let open = matches!(
            app.modal,
            Some(Modal::Soulseek { .. }) | Some(Modal::SoulseekLogin { .. })
        );
        let (fg, bg_row, bold) = if open {
            (theme.accent, theme.surface_hi, true)
        } else {
            (theme.muted, bg, false)
        };
        let mut st = style(&theme, fg, bg_row);
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        let rect = Rect::new(cx, area.y, avail, 1);
        fill_rect(buf, rect, st);
        put(
            buf,
            cx + 1,
            area.y,
            avail.saturating_sub(1),
            soulseek_label.trim_start(),
            st,
        );
        app.hits.soulseek_entry = Some(rect);
    }
}

fn format_thousands(value: usize) -> String {
    let raw = value.to_string();
    let mut out = String::new();
    let len = raw.len();
    for (i, ch) in raw.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn draw_sidebar(buf: &mut Buffer, layout: &Layout, sidebar: Rect, app: &mut App) {
    let theme = app.theme;
    let bg = theme.surface;
    let mut y = sidebar.y;
    let bottom = sidebar.bottom();
    let hit_x = sidebar.x.saturating_sub(1);
    let hit_w = sidebar.width + 1;
    let section_style = style(&theme, theme.muted, bg).add_modifier(Modifier::BOLD);
    let draw_section = |buf: &mut Buffer, y: u16, label: &str| {
        put(buf, sidebar.x, y, sidebar.width, label, section_style);
    };
    let spaced = !layout.compact && sidebar.height >= 11;
    let mut drawn_rows: Vec<(View, u16, String)> = Vec::new();
    draw_section(buf, y, "LIBRARY");
    y += 1;
    let counts = [
        (View::Tracks, format_thousands(app.library.tracks.len())),
        (View::Albums, format_thousands(app.library.albums.len())),
        (View::Artists, format_thousands(app.library.artists.len())),
    ];
    for (view, count) in counts {
        drawn_rows.push((view, y, count));
        y += 1;
    }
    if spaced {
        y += 1;
    }
    if y < bottom {
        draw_section(buf, y, "PLAYBACK");
        y += 1;
    }
    if y < bottom {
        drawn_rows.push((View::Queue, y, format_thousands(app.queue.len())));
        y += 1;
    }
    if spaced {
        y += 1;
    }
    if y < bottom {
        draw_section(buf, y, "SYSTEM");
        y += 1;
    }
    if y < bottom {
        drawn_rows.push((View::Settings, y, String::new()));
        y += 1;
    }
    // The visible Soulseek entry sits below Settings. The bottom status row
    // stays reserved, so the entry only appears when a row above it is free.
    let soulseek_row = (y + 1 < bottom).then_some(y);
    for (view, row_y, count) in drawn_rows {
        let selected = app.view == view && app.detail.is_none();
        let row_bg = if selected { theme.surface_hi } else { bg };
        let hit = Rect::new(hit_x, row_y, hit_w, 1);
        if selected {
            fill_rect(buf, hit, style(&theme, theme.text, row_bg));
            put(
                buf,
                hit_x,
                row_y,
                1,
                "▌",
                style(&theme, theme.accent, row_bg),
            );
        }
        let icon_fg = if selected { theme.accent } else { theme.muted };
        let name_style = if selected {
            style(&theme, theme.text, row_bg).add_modifier(Modifier::BOLD)
        } else {
            style(&theme, theme.text, row_bg)
        };
        put(
            buf,
            sidebar.x,
            row_y,
            1,
            view.icon(),
            style(&theme, icon_fg, row_bg),
        );
        put(
            buf,
            sidebar.x + 2,
            row_y,
            sidebar.width.saturating_sub(2),
            view.title(),
            name_style,
        );
        if !count.is_empty()
            && display_width(view.title()) + display_width(&count) + 3 <= usize::from(sidebar.width)
        {
            put_right(
                buf,
                sidebar.x,
                row_y,
                sidebar.width,
                &count,
                style(&theme, theme.muted, row_bg),
            );
        }
        app.hits.sidebar_items.push((hit, view));
    }
    if let Some(row_y) = soulseek_row {
        // Highlighted while a Soulseek modal is open, like a selected view.
        let open = matches!(
            app.modal,
            Some(Modal::Soulseek { .. }) | Some(Modal::SoulseekLogin { .. })
        );
        let row_bg = if open { theme.surface_hi } else { bg };
        let hit = Rect::new(hit_x, row_y, hit_w, 1);
        if open {
            fill_rect(buf, hit, style(&theme, theme.text, row_bg));
            put(
                buf,
                hit_x,
                row_y,
                1,
                "▌",
                style(&theme, theme.accent, row_bg),
            );
        }
        let icon_fg = if open { theme.accent } else { theme.muted };
        let name_style = if open {
            style(&theme, theme.text, row_bg).add_modifier(Modifier::BOLD)
        } else {
            style(&theme, theme.text, row_bg)
        };
        put(
            buf,
            sidebar.x,
            row_y,
            1,
            "⌕",
            style(&theme, icon_fg, row_bg),
        );
        put(
            buf,
            sidebar.x + 2,
            row_y,
            sidebar.width.saturating_sub(2),
            "Soulseek",
            name_style,
        );
        if let Some(session) = &app.soulseek_session {
            // Connection dot: filled while the bundled client runs, hollow
            // once it has exited, so the re-login path is obvious.
            let (dot, color) = if session.alive() {
                ("●", theme.success)
            } else {
                ("○", theme.warning)
            };
            put_right(
                buf,
                sidebar.x,
                row_y,
                sidebar.width,
                dot,
                style(&theme, color, row_bg),
            );
        }
        app.hits.soulseek_entry = Some(hit);
    }
    // Status at the bottom of the sidebar.
    if sidebar.height >= 4 {
        let status_y = bottom - 1;
        let (text, color) = if app.mpv_error.is_some() {
            ("● mpv unavailable", theme.warning)
        } else {
            ("● mpv ready", theme.success)
        };
        put(
            buf,
            sidebar.x,
            status_y,
            sidebar.width,
            text,
            style(&theme, color, bg),
        );
    }
}

fn draw_main(buf: &mut Buffer, layout: &Layout, app: &mut App) -> Option<Position> {
    let main = layout.main;
    if main.width == 0 || main.height == 0 {
        return None;
    }
    let (title, subtitle, back_label, right_hint) = header_info(app);
    let (body_y, cursor) = draw_toolbar(
        buf,
        main,
        app,
        &title,
        &subtitle,
        back_label.as_deref(),
        right_hint.as_deref(),
    );
    if app.detail.is_some() {
        let mut list_body = body_y;
        if matches!(app.detail, Some(Detail::Album(_))) {
            let consumed = draw_album_header(buf, main, body_y, app);
            if consumed > 0 {
                list_body = body_y + consumed;
            }
        }
        draw_track_list(buf, layout, list_body, app, ListKind::Detail);
    } else {
        match app.view {
            View::Tracks => draw_track_list(buf, layout, body_y, app, ListKind::Tracks),
            View::Albums => draw_albums(buf, layout, body_y, app),
            View::Artists => draw_artists(buf, layout, body_y, app),
            View::Queue => draw_queue(buf, layout, body_y, app),
            View::Settings => draw_settings(buf, layout, body_y, app),
        }
    }
    cursor
}

/// Geometry of the album-detail header artwork, shared by `App::prepare` and
/// the renderer so covers can load before the first frame and reserve cells.
pub fn album_header_cover_slot(main: Rect, y: u16, app: &App) -> Option<AlbumGridCover> {
    let Some(Detail::Album(key)) = &app.detail else {
        return None;
    };
    let idx = app.library.find_album(key)?;
    let album = &app.library.albums[idx];
    let available_h = main.bottom().saturating_sub(y);
    if available_h < 9 || main.width < 34 {
        return None;
    }
    let cell = app.cell_size;
    let cover_cols = if main.width >= 72 { 10u16 } else { 8u16 };
    let cover_rows = ((f64::from(cover_cols) * f64::from(cell.width.max(1)))
        / f64::from(cell.height.max(1)))
    .round() as u16;
    let hero_h = cover_rows
        .clamp(3, 6)
        .min(available_h.saturating_sub(6))
        .max(3);
    let album_key = album.key.clone();
    Some(AlbumGridCover {
        album_key: album_key.clone(),
        target: AlbumCoverTarget {
            album_key,
            cols: cover_cols,
            rows: hero_h,
            cell,
        },
        rect: Rect::new(main.x, y, cover_cols, hero_h),
    })
}

/// Dedicated album header: square artwork (pixel aspect aware) and release
/// details such as album artist, year, track/disc counts and release id.
/// Returns the number of rows consumed (0 when there is no room).
fn draw_album_header(buf: &mut Buffer, main: Rect, y: u16, app: &mut App) -> u16 {
    let Some(slot) = album_header_cover_slot(main, y, app) else {
        app.album_detail_slot = None;
        return 0;
    };
    app.album_detail_slot = Some(slot.clone());
    let Some(idx) = app.library.find_album(&slot.album_key) else {
        return 0;
    };
    let app: &App = app;
    let album = app.library.albums[idx].clone();
    let theme = app.theme;
    let cover_cols = slot.target.cols;
    let hero_h = slot.target.rows;
    let has_real_cover = app.kitty_active && app.album_cover_images.contains_key(&slot.target);
    if has_real_cover {
        fill_rect(buf, slot.rect, style(&theme, theme.text, theme.surface));
        for cy in slot.rect.top()..slot.rect.bottom() {
            for cx in slot.rect.left()..slot.rect.right() {
                if let Some(cell) = buf.cell_mut((cx, cy)) {
                    cell.set_symbol(" ");
                }
            }
        }
    } else {
        let (top, bottom) = album_tile_colors(&album.key, &theme);
        for row in 0..hero_h {
            let ty = if hero_h > 1 {
                f64::from(row) / f64::from(hero_h - 1)
            } else {
                0.0
            };
            for col in 0..cover_cols {
                let tx = if cover_cols > 1 {
                    f64::from(col) / f64::from(cover_cols - 1)
                } else {
                    0.0
                };
                let mixed = lerp_rgb(top, bottom, (tx * 0.6 + ty * 0.4).clamp(0.0, 1.0));
                let color = Color::Rgb(mixed.0, mixed.1, mixed.2);
                if let Some(cell) = buf.cell_mut((main.x + col, y + row)) {
                    cell.set_symbol(" ");
                    cell.set_style(Style::default().fg(color).bg(color));
                }
            }
        }
        if hero_h >= 3 && cover_cols >= 5 {
            let initial = album
                .title
                .chars()
                .find(|c| c.is_alphanumeric())
                .and_then(|c| c.to_uppercase().next())
                .unwrap_or('♪');
            if let Some(cell) = buf.cell_mut((main.x + cover_cols / 2, y + hero_h / 2)) {
                cell.set_symbol(&initial.to_string());
                cell.set_style(
                    Style::default()
                        .fg(Color::Rgb(0xF4, 0xF6, 0xFB))
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
    }
    let text_x = main.x + cover_cols + 2;
    let text_w = main.right().saturating_sub(text_x);
    if text_w >= 12 {
        let track_count = album.tracks.len();
        let discs = album.disc_count(&app.library.tracks);
        let mut lines: Vec<(String, Style)> = Vec::new();
        lines.push((
            album.title.clone(),
            style(&theme, theme.text, theme.surface).add_modifier(Modifier::BOLD),
        ));
        lines.push((
            album.artist.clone(),
            style(&theme, theme.accent2, theme.surface),
        ));
        let mut meta = Vec::new();
        if let Some(year) = album.year {
            meta.push(year.to_string());
        }
        meta.push(format!(
            "{track_count} track{}",
            if track_count == 1 { "" } else { "s" }
        ));
        meta.push(format_total(album.duration));
        if discs > 1 {
            meta.push(format!("{discs} discs"));
        }
        lines.push((meta.join(" · "), style(&theme, theme.muted, theme.surface)));
        let is_compilation = album.compilation
            || album
                .album_artist
                .as_deref()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case(VARIOUS_ARTISTS));
        if let Some(artist) = album
            .album_artist
            .as_deref()
            .filter(|a| !a.trim().is_empty())
        {
            let extra = if is_compilation {
                " · Compilation"
            } else {
                ""
            };
            lines.push((
                format!("Album artist: {artist}{extra}"),
                style(&theme, theme.muted, theme.surface),
            ));
        } else if is_compilation {
            lines.push((
                "Compilation".to_string(),
                style(&theme, theme.muted, theme.surface),
            ));
        }
        if let Some(release) = album.release_id.as_deref().filter(|r| !r.trim().is_empty()) {
            lines.push((
                format!("MusicBrainz release: {release}"),
                style(&theme, theme.muted, theme.surface),
            ));
        }
        for (line_no, (text, st)) in lines.into_iter().take(hero_h as usize).enumerate() {
            put(buf, text_x, y + line_no as u16, text_w, &text, st);
        }
    }
    hero_h + 1
}

fn header_info(app: &App) -> (String, String, Option<String>, Option<String>) {
    match &app.detail {
        Some(Detail::Album(key)) => {
            let Some(idx) = app.library.find_album(key) else {
                return (
                    "Album".to_string(),
                    String::new(),
                    Some("← Albums".to_string()),
                    None,
                );
            };
            let album = &app.library.albums[idx];
            let mut parts = vec![album.artist.clone()];
            if let Some(year) = album.year {
                parts.push(year.to_string());
            }
            parts.push(format!("{} tracks", album.tracks.len()));
            parts.push(format_total(album.duration));
            (
                album.title.clone(),
                parts.join(" · "),
                Some("← Albums".to_string()),
                None,
            )
        }
        Some(Detail::Artist(name)) => {
            let Some(idx) = app.library.find_artist(name) else {
                return (
                    "Artist".to_string(),
                    String::new(),
                    Some("← Artists".to_string()),
                    None,
                );
            };
            let artist = &app.library.artists[idx];
            (
                artist.name.clone(),
                format!(
                    "{} albums · {} tracks · {}",
                    artist.album_count,
                    artist.track_count,
                    format_total(artist.duration)
                ),
                Some("← Artists".to_string()),
                None,
            )
        }
        None => match app.view {
            View::Tracks => {
                let shown = app.filtered.tracks.len();
                let total = app.library.tracks.len();
                let duration: f64 = app
                    .filtered
                    .tracks
                    .iter()
                    .filter_map(|&i| app.library.tracks.get(i))
                    .map(|t| t.duration)
                    .sum();
                let sub = if shown == total {
                    format!(
                        "{} tracks · {}",
                        format_thousands(total),
                        format_total(duration)
                    )
                } else {
                    format!(
                        "{} of {} tracks · {}",
                        format_thousands(shown),
                        format_thousands(total),
                        format_total(duration)
                    )
                };
                (
                    if app.favorites_only {
                        "Favorites"
                    } else {
                        "Tracks"
                    }
                    .to_owned(),
                    sub,
                    None,
                    None,
                )
            }
            View::Albums => {
                let shown = app.filtered.albums.len();
                let total = app.library.albums.len();
                let sub = if shown == total {
                    format!("{} albums", format_thousands(total))
                } else {
                    format!(
                        "{} of {} albums",
                        format_thousands(shown),
                        format_thousands(total)
                    )
                };
                ("Albums".to_string(), sub, None, None)
            }
            View::Artists => {
                let shown = app.filtered.artists.len();
                let total = app.library.artists.len();
                let sub = if shown == total {
                    format!("{} artists", format_thousands(total))
                } else {
                    format!(
                        "{} of {} artists",
                        format_thousands(shown),
                        format_thousands(total)
                    )
                };
                ("Artists".to_string(), sub, None, None)
            }
            View::Queue => {
                let duration: f64 = app.queue.iter().map(|t| t.duration).sum();
                let sub = if app.queue.is_empty() {
                    "empty".to_string()
                } else {
                    format!(
                        "{} tracks · {}",
                        format_thousands(app.queue.len()),
                        format_total(duration)
                    )
                };
                (
                    "Queue".to_string(),
                    sub,
                    None,
                    Some("Enter play · x remove · J/K move · c clear".to_string()),
                )
            }
            View::Settings => (
                "Settings".to_string(),
                "Colours, folders and behaviour".to_string(),
                None,
                Some("←→ change · Enter select · d remove folder".to_string()),
            ),
        },
    }
}

fn draw_toolbar(
    buf: &mut Buffer,
    main: Rect,
    app: &mut App,
    title: &str,
    subtitle: &str,
    back: Option<&str>,
    right_hint: Option<&str>,
) -> (u16, Option<Position>) {
    let theme = app.theme;
    let searchable = app.search_available();
    let two_row = searchable && main.width < 46;
    let toolbar_h = if two_row { 2u16 } else { 1u16 };
    let y = main.y;
    let bg = theme.surface;
    let mut cx = main.x;
    let mut left_limit = main.right();
    let mut search_rect = None;
    if searchable {
        if two_row {
            search_rect = Some(Rect::new(main.x, y + 1, main.width, 1));
        } else {
            let sw = (u32::from(main.width) * 32 / 100).clamp(22, 36) as u16;
            let sw = sw.min(main.width.saturating_sub(18)).max(12);
            let rect = Rect::new(main.right().saturating_sub(sw), y, sw, 1);
            left_limit = rect.x.saturating_sub(2);
            search_rect = Some(rect);
        }
    } else if let Some(hint) = right_hint {
        let hw = display_width(hint) as u16;
        if hw + 14 < main.width {
            let rect = Rect::new(main.right().saturating_sub(hw), y, hw, 1);
            put(buf, rect.x, y, hw, hint, style(&theme, theme.muted, bg));
            left_limit = rect.x.saturating_sub(3);
        }
    }
    // Sort (Tracks/Albums) and album view (Albums) controls live in the list
    // header now instead of Settings. Each sort pill is two adjacent buttons:
    // the left half cycles the sort key, the right half only flips the
    // direction. The o/O/V keyboard shortcuts keep working everywhere.
    let pills: Vec<(String, String)> = if app.detail.is_none() {
        match app.view {
            View::Tracks => {
                let label = app.config.sort_key.label();
                let arrow = if app.config.sort_desc { "↓" } else { "↑" };
                vec![(format!("‹ {label} "), format!("{arrow} ›"))]
            }
            View::Albums => {
                let label = app.config.album_sort_key.label();
                let arrow = if app.config.album_sort_desc {
                    "↓"
                } else {
                    "↑"
                };
                vec![
                    (format!("‹ {label} "), format!("{arrow} ›")),
                    (
                        format!("‹ {} ›", app.config.album_view.label()),
                        String::new(),
                    ),
                ]
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    if !pills.is_empty() {
        let widths: Vec<(u16, u16)> = pills
            .iter()
            .map(|(left, right)| (display_width(left) as u16, display_width(right) as u16))
            .collect();
        let total: u16 = widths
            .iter()
            .map(|(left, right)| left + right)
            .sum::<u16>()
            .saturating_add(pills.len() as u16 - 1);
        let pill_x = if two_row {
            main.right().saturating_sub(total)
        } else if let Some(rect) = search_rect {
            rect.x.saturating_sub(total + 2)
        } else {
            left_limit.saturating_sub(total)
        };
        let title_room = display_width(title) as u16 + 4;
        let fits = if two_row {
            pill_x >= main.x + title_room
        } else {
            pill_x >= cx + title_room && pill_x + 2 <= left_limit
        };
        if fits {
            let pill_style =
                style(&theme, theme.accent2, theme.surface_hi).add_modifier(Modifier::BOLD);
            let mut x = pill_x;
            for (idx, (left, right)) in pills.iter().enumerate() {
                let (left_w, right_w) = widths[idx];
                let pill_w = left_w + right_w;
                // One visual surface, but the key and direction keep separate hits.
                fill_rect(buf, Rect::new(x, y, pill_w, 1), pill_style);
                put(buf, x, y, left_w, left, pill_style);
                put(buf, x + left_w, y, right_w, right, pill_style);
                match (app.view, idx) {
                    (View::Tracks, 0) | (View::Albums, 0) => {
                        app.hits.sort_control = Some(Rect::new(x, y, left_w, 1));
                        app.hits.sort_direction = Some(Rect::new(x + left_w, y, right_w, 1));
                    }
                    (View::Albums, 1) => {
                        app.hits.album_view_control = Some(Rect::new(x, y, pill_w, 1))
                    }
                    _ => {}
                }
                x += pill_w + 1;
            }
            left_limit = left_limit.min(pill_x.saturating_sub(2));
        }
    }
    if app.view == View::Tracks && app.detail.is_none() {
        let icon = if app.favorites_only { "★" } else { "☆" };
        let pill = format!(" {icon} {} ", format_thousands(app.favorites.len()));
        let width = display_width(&pill) as u16;
        let px = left_limit.saturating_sub(width);
        let title_room = display_width(title) as u16 + 2;
        if px >= cx.saturating_add(title_room) && px + width <= left_limit {
            let color = if app.favorites_only {
                theme.accent
            } else {
                theme.accent2
            };
            let rect = Rect::new(px, y, width, 1);
            let pill_style = style(&theme, color, theme.surface_hi).add_modifier(Modifier::BOLD);
            fill_rect(buf, rect, pill_style);
            put(buf, px, y, width, &pill, pill_style);
            app.hits.favorites_control = Some(rect);
            left_limit = px.saturating_sub(1);
        }
    }
    if let Some(label) = back {
        let w = display_width(label) as u16 + 2;
        let avail = left_limit.saturating_sub(cx).min(w);
        if avail >= 3 {
            let rect = Rect::new(cx, y, avail, 1);
            fill_rect(buf, rect, style(&theme, theme.accent, theme.surface_hi));
            put(
                buf,
                rect.x + 1,
                y,
                rect.width.saturating_sub(2),
                label,
                style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD),
            );
            app.hits.back_button = Some(rect);
            cx = rect.right() + 1;
        }
    }
    let max_w = left_limit.saturating_sub(cx);
    let title_style = style(&theme, theme.text, bg).add_modifier(Modifier::BOLD);
    let sub_style = style(&theme, theme.muted, bg);
    let sub = if subtitle.is_empty() {
        String::new()
    } else {
        format!("  ·  {subtitle}")
    };
    draw_spans(
        buf,
        cx,
        y,
        max_w,
        &[(title, title_style), (&sub, sub_style)],
    );
    let cursor = if let Some(rect) = search_rect {
        let placeholder = match (&app.detail, app.view) {
            (Some(Detail::Album(_)), _) => "Search in album…",
            (Some(Detail::Artist(_)), _) => "Search in artist…",
            (None, View::Albums) => "Search albums…",
            (None, View::Artists) => "Search artists…",
            _ => "Search tracks, artists, albums…",
        };
        draw_search_box(buf, rect, app, placeholder)
    } else {
        None
    };
    (y + toolbar_h, cursor)
}

fn draw_search_box(
    buf: &mut Buffer,
    rect: Rect,
    app: &mut App,
    placeholder: &str,
) -> Option<Position> {
    let theme = app.theme;
    let focused = app.search_focused;
    let bg = theme.surface_hi;
    fill_rect(buf, rect, style(&theme, theme.text, bg));
    put(
        buf,
        rect.x + 1,
        rect.y,
        1,
        "/",
        style(&theme, theme.accent, bg).add_modifier(Modifier::BOLD),
    );
    app.hits.search_box = Some(rect);
    let text_x = rect.x + 3;
    let avail = rect.right().saturating_sub(text_x + 1);
    if avail == 0 {
        return None;
    }
    if app.search.is_empty() {
        put(
            buf,
            text_x,
            rect.y,
            avail,
            placeholder,
            style(&theme, theme.muted, bg),
        );
        return focused.then(|| Position::new(text_x, rect.y));
    }
    let width_q = display_width(&app.search) as u16;
    let shown = if width_q > avail {
        truncate_left(&app.search, avail as usize)
    } else {
        app.search.clone()
    };
    put(
        buf,
        text_x,
        rect.y,
        avail,
        &shown,
        style(&theme, theme.text, bg),
    );
    if focused {
        let cx = text_x
            .saturating_add(width_q)
            .min(rect.right().saturating_sub(1));
        Some(Position::new(cx, rect.y))
    } else {
        None
    }
}

fn ensure_visible(cursor: &mut ListCursor, len: usize, rows: usize) {
    if rows == 0 || len == 0 {
        cursor.selected = 0;
        cursor.offset = 0;
        return;
    }
    cursor.selected = cursor.selected.min(len - 1);
    if cursor.selected < cursor.offset {
        cursor.offset = cursor.selected;
    }
    if cursor.selected >= cursor.offset + rows {
        cursor.offset = cursor.selected + 1 - rows;
    }
    let max_offset = len.saturating_sub(rows);
    if cursor.offset > max_offset {
        cursor.offset = max_offset;
    }
}

/// Thumb position and height in cells; hit testing uses the same geometry.
pub(crate) fn scrollbar_thumb(height: u16, len: usize, offset: usize, rows: usize) -> (u16, u16) {
    if height == 0 || len == 0 || rows == 0 {
        return (0, 0);
    }
    let h = u128::from(height);
    let thumb = ((rows as u128 * rows as u128) / len as u128).clamp(1, h);
    let max_offset = len.saturating_sub(rows);
    let top = ((offset.min(max_offset) as u128) * (h - thumb))
        .checked_div(max_offset as u128)
        .unwrap_or(0);
    (top as u16, thumb as u16)
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    height: u16,
    len: usize,
    offset: usize,
    rows: usize,
    theme: &Theme,
) {
    if height == 0 {
        return;
    }
    let track_style = style(theme, theme.border, theme.surface);
    for i in 0..height {
        put(buf, x, y + i, 1, "│", track_style);
    }
    if len == 0 || rows == 0 {
        return;
    }
    let (pos, thumb) = scrollbar_thumb(height, len, offset, rows);
    for i in pos..pos + thumb {
        put(
            buf,
            x,
            y + i,
            1,
            "█",
            style(theme, theme.accent, theme.surface),
        );
    }
}

fn draw_draggable_scrollbar(buf: &mut Buffer, app: &mut App, hit: ScrollbarHit, offset: usize) {
    draw_scrollbar(
        buf,
        hit.rect.x,
        hit.rect.y,
        hit.rect.height,
        hit.total,
        offset,
        hit.visible,
        &app.theme,
    );
    app.hits.scrollbar = Some(hit);
}

fn draw_empty_state(
    buf: &mut Buffer,
    area: Rect,
    theme: &Theme,
    icon: &str,
    title: &str,
    lines: &[&str],
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let total_h = 3 + lines.len() as u16;
    let mut y = area.y + area.height.saturating_sub(total_h) / 2;
    if y < area.y {
        y = area.y;
    }
    put_centered(
        buf,
        area.x,
        y,
        area.width,
        icon,
        style(theme, theme.accent, theme.surface).add_modifier(Modifier::BOLD),
    );
    y += 2;
    if y < area.bottom() {
        put_centered(
            buf,
            area.x,
            y,
            area.width,
            title,
            style(theme, theme.text, theme.surface).add_modifier(Modifier::BOLD),
        );
        y += 1;
    }
    for line in lines {
        if y >= area.bottom() {
            break;
        }
        put_centered(
            buf,
            area.x,
            y,
            area.width,
            line,
            style(theme, theme.muted, theme.surface),
        );
        y += 1;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackColsMode {
    Full,
    TitleArtist,
    TitleAlbum,
    TitleOnly,
}

#[derive(Clone, Copy)]
struct TrackColLayout {
    gutter: u16,
    title_x: u16,
    title_w: u16,
    second: Option<(u16, u16)>,
    third: Option<(u16, u16)>,
    dur_x: Option<u16>,
    dur_w: u16,
}

fn track_columns(x: u16, width: u16, mode: TrackColsMode, gutter: u16) -> TrackColLayout {
    let gutter = gutter.min(width);
    let dur_w = if width >= 24 { 7 } else { 0 };
    let dur_x = (dur_w > 0).then(|| x + width - dur_w);
    let content_x = x + gutter;
    let content_w = width.saturating_sub(gutter + if dur_w > 0 { dur_w + 1 } else { 0 });
    let (title_w, second, third) = match mode {
        TrackColsMode::Full if content_w >= 60 => {
            let usable = content_w - 4;
            let title_w = percent(usable, 38);
            let second_w = percent(usable, 26);
            let third_w = usable - title_w - second_w;
            (
                title_w,
                Some((content_x + title_w + 2, second_w)),
                Some((content_x + title_w + 2 + second_w + 2, third_w)),
            )
        }
        TrackColsMode::Full | TrackColsMode::TitleArtist | TrackColsMode::TitleAlbum
            if content_w >= 30 =>
        {
            let usable = content_w - 2;
            let title_w = percent(usable, 55);
            let second_w = usable - title_w;
            (title_w, Some((content_x + title_w + 2, second_w)), None)
        }
        _ => (content_w, None, None),
    };
    TrackColLayout {
        gutter,
        title_x: content_x,
        title_w,
        second,
        third,
        dur_x,
        dur_w,
    }
}

fn draw_track_header(
    buf: &mut Buffer,
    y: u16,
    theme: &Theme,
    cols: &TrackColLayout,
    title_label: &str,
    second_label: &str,
    third_label: &str,
) {
    let st = style(theme, theme.muted, theme.surface).add_modifier(Modifier::BOLD);
    put(buf, cols.title_x, y, cols.title_w, title_label, st);
    if let Some((sx, sw)) = cols.second {
        put(buf, sx, y, sw, second_label, st);
    }
    if let Some((tx, tw)) = cols.third {
        put(buf, tx, y, tw, third_label, st);
    }
    if let Some(dx) = cols.dur_x {
        put_right(buf, dx, y, cols.dur_w, "TIME", st);
    }
}

#[derive(Clone, Copy)]
struct RowPlayback {
    active: bool,
    ended: bool,
    phase: usize,
}

impl RowPlayback {
    fn from_app(app: &App) -> Self {
        Self {
            active: app.active,
            ended: app.ended && !app.active,
            phase: app.row_wave_phase,
        }
    }

    fn badge(self, theme: &Theme) -> (&'static str, Color) {
        if self.ended {
            ("■", theme.muted)
        } else if self.active {
            (row_wave(self.phase), theme.accent)
        } else {
            ("♪", theme.accent)
        }
    }
}

fn row_wave(phase: usize) -> &'static str {
    // One Braille dot per horizontal sub-cell as a small traveling curve.
    const FRAMES: [&str; 8] = ["⡠⠔⠑", "⠤⠊⠢", "⠔⠑⠤", "⠊⠢⢄", "⠑⠤⡠", "⠢⢄⠤", "⠤⡠⠔", "⢄⠤⠊"];
    FRAMES[phase % FRAMES.len()]
}

#[allow(clippy::too_many_arguments)]
fn draw_track_row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    width: u16,
    theme: &Theme,
    cols: &TrackColLayout,
    track: &Track,
    starred: bool,
    number: Option<&str>,
    selected: bool,
    current: bool,
    playback: RowPlayback,
    second: Option<&str>,
    third: Option<&str>,
) {
    let bg = if selected {
        theme.surface_hi
    } else {
        theme.surface
    };
    if selected {
        fill_rect(buf, Rect::new(x, y, width, 1), style(theme, theme.text, bg));
    }
    if current {
        let (glyph, ink) = playback.badge(theme);
        put(buf, x, y, cols.gutter, glyph, style(theme, ink, bg));
    } else if let Some(number) = number {
        put_right(
            buf,
            x,
            y,
            cols.gutter.saturating_sub(1),
            number,
            style(theme, theme.muted, bg),
        );
    }
    let title_fg = if current { theme.accent } else { theme.text };
    let mut ts = style(theme, title_fg, bg);
    if selected || current {
        ts = ts.add_modifier(Modifier::BOLD);
    }
    let marked = starred && cols.title_w >= 4;
    if marked {
        put(
            buf,
            cols.title_x,
            y,
            1,
            "★",
            style(theme, theme.accent2, bg),
        );
    }
    let indent = if marked { 2 } else { 0 };
    put(
        buf,
        cols.title_x + indent,
        y,
        cols.title_w.saturating_sub(indent),
        &track.title,
        ts,
    );
    let muted = style(theme, theme.muted, bg);
    if let (Some((sx, sw)), Some(text)) = (cols.second, second) {
        put(buf, sx, y, sw, text, muted);
    }
    if let (Some((tx, tw)), Some(text)) = (cols.third, third) {
        put(buf, tx, y, tw, text, muted);
    }
    if let Some(dx) = cols.dur_x {
        put_right(buf, dx, y, cols.dur_w, &format_time(track.duration), muted);
    }
}

fn draw_track_list(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App, kind: ListKind) {
    let main = layout.main;
    let compact = layout.compact;
    let theme = app.theme;
    let len = if kind == ListKind::Tracks {
        app.filtered.tracks.len()
    } else {
        app.filtered.detail.len()
    };
    if len == 0 {
        app.hits.list = None;
        app.last_list_rows = body_y.saturating_sub(main.y) as usize;
        if kind == ListKind::Detail {
            app.detail_hit_rows.clear();
        }
        let rect = Rect::new(
            main.x,
            body_y,
            main.width,
            main.bottom().saturating_sub(body_y),
        );
        if kind == ListKind::Detail {
            draw_empty_state(
                buf,
                rect,
                &theme,
                "⌕",
                "Nothing matches here",
                &["Try a different search or press Esc to clear it."],
            );
        } else if app.library.is_empty() {
            if app.scan.scanning {
                draw_empty_state(
                    buf,
                    rect,
                    &theme,
                    "≈",
                    "Scanning your music…",
                    &[
                        "Reading tags and durations — this only happens once.",
                        "You can already browse Settings while waiting.",
                    ],
                );
            } else if app.effective_music_dirs().is_empty() {
                draw_empty_state(
                    buf,
                    rect,
                    &theme,
                    "♪",
                    "No music folders yet",
                    &[
                        "Open Settings (5) and choose “Add music folder…”.",
                        "Volna supports MP3, FLAC, WAV, OGG and Opus.",
                    ],
                );
            } else {
                draw_empty_state(
                    buf,
                    rect,
                    &theme,
                    "♪",
                    "No music found",
                    &[
                        "Add a folder in Settings (5) or drop files into ~/Music.",
                        "Supported: MP3 · FLAC · WAV · OGG · Opus",
                    ],
                );
            }
        } else {
            let query = truncate(&app.search, 32);
            let title = format!("No tracks match “{query}”");
            draw_empty_state(
                buf,
                rect,
                &theme,
                "⌕",
                &title,
                &["Try a different search or press Esc to clear it."],
            );
        }
        return;
    }
    let list_y = body_y + u16::from(!compact);
    if list_y >= main.bottom() {
        app.hits.list = None;
        app.last_list_rows = 0;
        if kind == ListKind::Detail {
            app.detail_hit_rows.clear();
        }
        return;
    }
    let list_rows = (main.bottom() - list_y) as usize;
    let is_artist_detail =
        kind == ListKind::Detail && matches!(app.detail, Some(Detail::Artist(_)));
    let is_album_detail = kind == ListKind::Detail && matches!(app.detail, Some(Detail::Album(_)));
    let album_disc_count = if is_album_detail {
        match &app.detail {
            Some(Detail::Album(key)) => app
                .library
                .find_album(key)
                .map(|i| app.library.albums[i].disc_count(&app.library.tracks))
                .unwrap_or(1),
            _ => 1,
        }
    } else {
        1
    };
    // Enumerate indices before layout so multi-disc headings can affect the
    // scrollbar. The cursor still addresses track indices, not header rows.
    enum AlbumRow {
        Disc(u32),
        Track(usize),
    }
    let multi_disc = is_album_detail && album_disc_count > 1;
    let mut album_rows: Vec<AlbumRow> = Vec::new();
    let mut track_rows = Vec::new();
    if multi_disc {
        let mut last_disc = None;
        let indices: &[usize] = if kind == ListKind::Tracks {
            &app.filtered.tracks
        } else {
            &app.filtered.detail
        };
        for (pos_idx, &lib_idx) in indices.iter().enumerate() {
            let disc = app
                .library
                .tracks
                .get(lib_idx)
                .and_then(|t| t.disc_no)
                .unwrap_or(1);
            if last_disc != Some(disc) {
                album_rows.push(AlbumRow::Disc(disc));
                last_disc = Some(disc);
            }
            track_rows.push(album_rows.len());
            album_rows.push(AlbumRow::Track(pos_idx));
        }
    }
    let scroll_total = if multi_disc { album_rows.len() } else { len };
    let needs_scroll = scroll_total > list_rows;
    let content_w = main.width.saturating_sub(if needs_scroll { 1 } else { 0 });
    let auto_mode = if kind == ListKind::Detail {
        if is_artist_detail && content_w >= 54 {
            TrackColsMode::TitleAlbum
        } else {
            TrackColsMode::TitleOnly
        }
    } else if content_w >= 84 {
        TrackColsMode::Full
    } else if content_w >= 56 {
        TrackColsMode::TitleArtist
    } else {
        TrackColsMode::TitleOnly
    };
    let mode = match app.config.columns {
        ColumnMode::Auto => auto_mode,
        ColumnMode::Full => TrackColsMode::Full,
        ColumnMode::TitleArtist => TrackColsMode::TitleArtist,
        ColumnMode::TitleAlbum => TrackColsMode::TitleAlbum,
        ColumnMode::TitleOnly => TrackColsMode::TitleOnly,
    };
    // ilog10 + 1 gives the digit count. Add a dash after the disc
    // and a space after the track without formatting every row each frame.
    let number_gutter = if is_album_detail {
        app.filtered
            .detail
            .iter()
            .enumerate()
            .filter_map(|(idx, &lib_idx)| {
                let track = app.library.tracks.get(lib_idx)?;
                let disc = if multi_disc {
                    track.disc_no.unwrap_or(1).max(1).ilog10() + 2
                } else {
                    0
                };
                let number = track.track_no.map_or(idx + 1, |n| n as usize);
                Some((disc + number.max(1).ilog10() + 2) as u16)
            })
            .max()
            .unwrap_or(0)
            .max(3)
    } else {
        3
    };
    let cols = track_columns(main.x, content_w, mode, number_gutter);
    let (title_label, second_label, third_label) = match mode {
        TrackColsMode::Full => ("TITLE", "ARTIST", "ALBUM"),
        TrackColsMode::TitleArtist => ("TITLE", "ARTIST", ""),
        TrackColsMode::TitleAlbum => ("TITLE", "ALBUM", ""),
        TrackColsMode::TitleOnly => ("TITLE", "", ""),
    };
    if !compact {
        draw_track_header(
            buf,
            body_y,
            &theme,
            &cols,
            title_label,
            second_label,
            third_label,
        );
    }
    let selected;
    let scroll_offset;
    let mut visible: Vec<AlbumRow> = Vec::with_capacity(list_rows);
    if multi_disc {
        selected = app
            .cursor(ListKind::Detail)
            .selected
            .min(len.saturating_sub(1));
        let sel_row = track_rows[selected];
        let mut start = app.album_detail_scroll;
        if sel_row < start {
            start = sel_row;
        } else if sel_row >= start.saturating_add(list_rows) {
            start = sel_row + 1 - list_rows;
        }
        let max_start = album_rows.len().saturating_sub(list_rows);
        start = start.min(max_start);
        app.album_detail_scroll = start;
        scroll_offset = start;
        let mut hit_rows = vec![None; list_rows];
        for (row, hit) in hit_rows.iter_mut().enumerate().take(list_rows) {
            match album_rows.get(start + row) {
                Some(AlbumRow::Disc(disc)) => visible.push(AlbumRow::Disc(*disc)),
                Some(AlbumRow::Track(idx)) => {
                    *hit = Some(*idx);
                    visible.push(AlbumRow::Track(*idx));
                }
                None => break,
            }
        }
        app.detail_hit_rows = hit_rows;
    } else {
        if kind == ListKind::Detail {
            app.detail_hit_rows.clear();
        }
        let cursor = app.cursor_mut(kind);
        ensure_visible(cursor, len, list_rows);
        selected = cursor.selected;
        scroll_offset = cursor.offset;
        let end = (scroll_offset + list_rows).min(len);
        for pos_idx in scroll_offset..end {
            visible.push(AlbumRow::Track(pos_idx));
        }
    }
    app.hits.list = Some(Rect::new(main.x, list_y, main.width, list_rows as u16));
    app.last_list_rows = list_rows;
    let playback = RowPlayback::from_app(app);
    let app_ref: &App = app;
    let indices: &[usize] = if kind == ListKind::Tracks {
        &app_ref.filtered.tracks
    } else {
        &app_ref.filtered.detail
    };
    let current_id = app_ref.active_track().map(|t| t.id.as_str());
    for (row, item) in visible.into_iter().enumerate() {
        let y = list_y + row as u16;
        let pos_idx = match item {
            AlbumRow::Disc(disc) => {
                let label = format!("  ── Disc {disc} ──");
                put(
                    buf,
                    main.x,
                    y,
                    content_w,
                    &label,
                    style(&theme, theme.accent2, theme.surface).add_modifier(Modifier::BOLD),
                );
                continue;
            }
            AlbumRow::Track(pos_idx) => pos_idx,
        };
        let Some(&lib_idx) = indices.get(pos_idx) else {
            continue;
        };
        let Some(track) = app_ref.library.tracks.get(lib_idx) else {
            continue;
        };
        let selected_row = pos_idx == selected;
        let current = current_id == Some(track.id.as_str());
        let (second, third) = match mode {
            TrackColsMode::Full => (Some(track.artist.as_str()), Some(track.album.as_str())),
            TrackColsMode::TitleArtist => (Some(track.artist.as_str()), None),
            TrackColsMode::TitleAlbum => (Some(track.album.as_str()), None),
            TrackColsMode::TitleOnly => (None, None),
        };
        let number_label = if is_album_detail {
            let mut label = String::new();
            if album_disc_count > 1 {
                label.push_str(&track.disc_no.unwrap_or(1).to_string());
                label.push('-');
            }
            if let Some(no) = track.track_no {
                label.push_str(&no.to_string());
            } else {
                label.push_str(&(pos_idx + 1).to_string());
            }
            label
        } else {
            String::new()
        };
        draw_track_row(
            buf,
            main.x,
            y,
            content_w,
            &theme,
            &cols,
            track,
            app_ref.favorites.contains(&track.id),
            is_album_detail.then_some(number_label.as_str()),
            selected_row,
            current,
            playback,
            second,
            third,
        );
    }
    if needs_scroll {
        let rect = Rect::new(main.right() - 1, list_y, 1, list_rows as u16);
        let hit = if multi_disc {
            ScrollbarHit {
                rect,
                target: ScrollbarTarget::DiscDetail,
                total: scroll_total,
                visible: list_rows,
                track_rows,
            }
        } else {
            ScrollbarHit::list(rect, kind, scroll_total)
        };
        draw_draggable_scrollbar(buf, app, hit, scroll_offset);
    }
}

fn draw_albums(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App) {
    let main = layout.main;
    let compact = layout.compact;
    let theme = app.theme;
    let len = app.filtered.albums.len();
    if len == 0 {
        app.album_grid_cols = 0;
        app.album_grid_tile_w = 0;
        app.album_grid_tile_h = 0;
        app.album_grid_offset_row = 0;
        app.hits.list = None;
        app.last_list_rows = 0;
        let rect = Rect::new(
            main.x,
            body_y,
            main.width,
            main.bottom().saturating_sub(body_y),
        );
        if app.library.is_empty() {
            draw_empty_state(
                buf,
                rect,
                &theme,
                "▦",
                "No albums yet",
                &["Albums appear automatically once your library is scanned."],
            );
        } else {
            let query = truncate(&app.search, 32);
            let title = format!("No albums match “{query}”");
            draw_empty_state(
                buf,
                rect,
                &theme,
                "⌕",
                &title,
                &["Try a different search or press Esc to clear it."],
            );
        }
        return;
    }
    let available_h = main.bottom().saturating_sub(body_y);
    let use_grid = match app.config.album_view {
        AlbumViewMode::Grid => available_h >= 3,
        AlbumViewMode::List => false,
        AlbumViewMode::Auto => main.width >= 52 && available_h >= 8,
    };
    if use_grid {
        draw_album_grid(buf, layout, body_y, app);
        return;
    }
    app.album_grid_cols = 0;
    app.album_grid_tile_w = 0;
    app.album_grid_tile_h = 0;
    app.album_grid_offset_row = 0;
    let list_y = body_y + u16::from(!compact);
    if list_y >= main.bottom() {
        app.hits.list = None;
        app.last_list_rows = 0;
        return;
    }
    let list_rows = (main.bottom() - list_y) as usize;
    let needs_scroll = len > list_rows;
    let list_w = main.width.saturating_sub(if needs_scroll { 1 } else { 0 });
    let x0 = main.x;
    let gutter = 3u16.min(list_w);
    let dur_w = if list_w >= 30 { 7u16 } else { 0 };
    let dur_x = (dur_w > 0).then(|| x0 + list_w - dur_w);
    let show_artist = list_w >= 62;
    let show_tracks = list_w >= 84;
    let show_year = list_w >= 98;
    let mut right = dur_x.map(|d| d.saturating_sub(1)).unwrap_or(x0 + list_w);
    let tracks_w = if show_tracks { 6u16 } else { 0 };
    let tracks_x = if show_tracks {
        right.saturating_sub(tracks_w)
    } else {
        right
    };
    if show_tracks {
        right = tracks_x.saturating_sub(2);
    }
    let year_w = if show_year { 4u16 } else { 0 };
    let year_x = if show_year {
        right.saturating_sub(year_w)
    } else {
        right
    };
    if show_year {
        right = year_x.saturating_sub(2);
    }
    let artist_w = if show_artist {
        percent(list_w, 26).clamp(10, 28)
    } else {
        0
    };
    let artist_x = if show_artist {
        right.saturating_sub(artist_w)
    } else {
        right
    };
    if show_artist {
        right = artist_x.saturating_sub(2);
    }
    let title_x = x0 + gutter;
    let title_w = right.saturating_sub(title_x);
    if !compact {
        let header_style = style(&theme, theme.muted, theme.surface).add_modifier(Modifier::BOLD);
        put(buf, title_x, body_y, title_w, "ALBUM", header_style);
        if show_artist {
            put(buf, artist_x, body_y, artist_w, "ARTIST", header_style);
        }
        if show_year {
            put(buf, year_x, body_y, year_w, "YEAR", header_style);
        }
        if show_tracks {
            put_right(buf, tracks_x, body_y, tracks_w, "TRACKS", header_style);
        }
        if let Some(dx) = dur_x {
            put_right(buf, dx, body_y, dur_w, "TIME", header_style);
        }
    }
    let (offset, selected) = {
        let cursor = app.cursor_mut(ListKind::Albums);
        ensure_visible(cursor, len, list_rows);
        (cursor.offset, cursor.selected)
    };
    app.hits.list = Some(Rect::new(main.x, list_y, main.width, list_rows as u16));
    app.last_list_rows = list_rows;
    let app_ref: &App = app;
    let current_album = app_ref.active_track().map(crate::model::track_album_key);
    let end = (offset + list_rows).min(len);
    for (row, pos_idx) in (offset..end).enumerate() {
        let Some(&album_idx) = app_ref.filtered.albums.get(pos_idx) else {
            continue;
        };
        let Some(album) = app_ref.library.albums.get(album_idx) else {
            continue;
        };
        let y = list_y + row as u16;
        let selected_row = pos_idx == selected;
        let current = current_album.as_deref() == Some(album.key.as_str());
        let bg = if selected_row {
            theme.surface_hi
        } else {
            theme.surface
        };
        if selected_row {
            fill_rect(
                buf,
                Rect::new(x0, y, list_w, 1),
                style(&theme, theme.text, bg),
            );
        }
        if current {
            put(
                buf,
                x0,
                y,
                gutter,
                "♪",
                style(&theme, theme.accent, bg).add_modifier(Modifier::BOLD),
            );
        }
        let title_fg = if current { theme.accent } else { theme.text };
        let mut title_style = style(&theme, title_fg, bg);
        if selected_row || current {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        put(buf, title_x, y, title_w, &album.title, title_style);
        let muted = style(&theme, theme.muted, bg);
        if show_artist {
            put(buf, artist_x, y, artist_w, &album.artist, muted);
        }
        if show_year {
            put(
                buf,
                year_x,
                y,
                year_w,
                &album
                    .year
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "—".into()),
                muted,
            );
        }
        if show_tracks {
            put_right(
                buf,
                tracks_x,
                y,
                tracks_w,
                &album.tracks.len().to_string(),
                muted,
            );
        }
        if let Some(dx) = dur_x {
            put_right(buf, dx, y, dur_w, &format_time(album.duration), muted);
        }
    }
    if needs_scroll {
        let rect = Rect::new(main.right() - 1, list_y, 1, list_rows as u16);
        draw_draggable_scrollbar(
            buf,
            app,
            ScrollbarHit::list(rect, ListKind::Albums, len),
            offset,
        );
    }
}

fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> (u8, u8, u8) {
    let h = (hue.rem_euclid(360.0)) / 60.0;
    let c = value * saturation;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = value - c;
    let to_u8 = |v: f64| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_u8(r1), to_u8(g1), to_u8(b1))
}

/// Deterministic, theme-aware two-colour gradient for an album placeholder.
fn album_tile_colors(key: &str, theme: &Theme) -> ((u8, u8, u8), (u8, u8, u8)) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let surface = color_to_rgb(theme.surface).unwrap_or((24, 29, 43));
    let base_hue = (hash % 360) as f64;
    let top = hsv_to_rgb(base_hue, 0.42, 0.62);
    let bottom = hsv_to_rgb(base_hue + 42.0, 0.52, 0.40);
    (
        lerp_rgb(surface, top, 0.62),
        lerp_rgb(surface, bottom, 0.62),
    )
}

#[derive(Clone, Debug)]
struct AlbumGridTile {
    idx: usize,
    album_idx: usize,
    album_key: String,
    x: u16,
    y: u16,
}

struct AlbumGridPlan {
    cols: usize,
    pitch_w: u16,
    pitch_h: u16,
    content_w: u16,
    cover_w: u16,
    cover_rows: u16,
    cover_x_off: u16,
    tile_rows: u16,
    compact: bool,
    selected: usize,
    offset_row: usize,
    visible_rows: usize,
    total_rows: usize,
    tiles: Vec<AlbumGridTile>,
}

fn album_grid_plan(layout: &Layout, body_y: u16, app: &App) -> Option<AlbumGridPlan> {
    let main = layout.main;
    let len = app.filtered.albums.len();
    if len == 0 {
        return None;
    }
    let area_h = main.bottom().saturating_sub(body_y);
    if area_h == 0 {
        return None;
    }
    let use_grid = match app.config.album_view {
        AlbumViewMode::Grid => area_h >= 3,
        AlbumViewMode::List => false,
        AlbumViewMode::Auto => main.width >= 52 && area_h >= 8,
    };
    if !use_grid {
        return None;
    }
    let compact = layout.compact;
    let list_w = main.width.saturating_sub(1).max(1);
    let gap_x = 2u16;
    let min_pitch = 24u16;
    let cols = (((list_w + gap_x) / min_pitch).max(1) as usize).min(len.max(1));
    let pitch_w = ((list_w + gap_x) / cols as u16).max(10);
    let content_w = pitch_w.saturating_sub(gap_x).clamp(8, 30);
    let cell = app.cell_size;
    let cell_w = u32::from(cell.width.max(1));
    let cell_h = u32::from(cell.height.max(1));
    let text_rows = if compact { 1u16 } else { 2u16 };
    let natural_rows = (u32::from(content_w) * cell_w + cell_h / 2) / cell_h;
    let max_rows_by_height = area_h.saturating_sub(text_rows + 1).max(3);
    let cover_rows = (natural_rows as u16).clamp(3, 12).min(max_rows_by_height);
    let cover_w =
        (((u32::from(cover_rows) * cell_h + cell_w / 2) / cell_w) as u16).clamp(4, content_w);
    let cover_x_off = (content_w - cover_w) / 2;
    let tile_rows = cover_rows + text_rows;
    let pitch_h = tile_rows + 1;
    let visible_rows = ((area_h + 1) / pitch_h).max(1) as usize;
    let total_rows = len.div_ceil(cols);
    let (selected, mut offset_row) = {
        let cursor = app.cursor(ListKind::Albums);
        (cursor.selected.min(len - 1), app.album_grid_offset_row)
    };
    let selected_row = selected / cols;
    if selected_row < offset_row {
        offset_row = selected_row;
    } else if selected_row >= offset_row + visible_rows {
        offset_row = selected_row + 1 - visible_rows;
    }
    offset_row = offset_row.min(total_rows.saturating_sub(1));

    let mut tiles = Vec::new();
    for row in 0..visible_rows {
        for col in 0..cols {
            let idx = (offset_row + row) * cols + col;
            let Some(&album_idx) = app.filtered.albums.get(idx) else {
                continue;
            };
            let Some(album) = app.library.albums.get(album_idx) else {
                continue;
            };
            let x = main.x + col as u16 * pitch_w;
            let y = body_y + row as u16 * pitch_h;
            if y >= main.bottom() {
                continue;
            }
            tiles.push(AlbumGridTile {
                idx,
                album_idx,
                album_key: album.key.clone(),
                x,
                y,
            });
        }
    }
    Some(AlbumGridPlan {
        cols,
        pitch_w,
        pitch_h,
        content_w,
        cover_w,
        cover_rows,
        cover_x_off,
        tile_rows,
        compact,
        selected,
        offset_row,
        visible_rows,
        total_rows,
        tiles,
    })
}

/// Visible album-grid cover rectangles in row-major order. Shared by
/// `App::prepare` (to start async loads before the first frame) and the
/// renderer (to reserve cells and place Kitty images after drawing).
pub fn album_grid_cover_slots(layout: &Layout, body_y: u16, app: &App) -> Vec<AlbumGridCover> {
    album_grid_plan(layout, body_y, app)
        .map(|plan| plan.cover_slots(layout.main, app.cell_size))
        .unwrap_or_default()
}

impl AlbumGridPlan {
    fn cover_slots(&self, main: Rect, cell: CellSize) -> Vec<AlbumGridCover> {
        self.tiles
            .iter()
            .filter(|tile| tile.y.saturating_add(self.cover_rows) <= main.bottom())
            .map(|tile| AlbumGridCover {
                album_key: tile.album_key.clone(),
                target: AlbumCoverTarget {
                    album_key: tile.album_key.clone(),
                    cols: self.cover_w,
                    rows: self.cover_rows,
                    cell,
                },
                rect: Rect::new(
                    tile.x + self.cover_x_off,
                    tile.y,
                    self.cover_w,
                    self.cover_rows,
                ),
            })
            .collect()
    }
}

fn draw_album_grid(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App) {
    let theme = app.theme;
    let main = layout.main;
    let Some(plan) = album_grid_plan(layout, body_y, app) else {
        app.album_grid_slots.clear();
        app.hits.list = None;
        app.last_list_rows = 0;
        return;
    };
    let list_w = main.width.saturating_sub(1).max(1);
    let area_h = main.bottom().saturating_sub(body_y);
    app.album_grid_cols = plan.cols;
    app.album_grid_tile_w = plan.pitch_w;
    app.album_grid_tile_h = plan.pitch_h;
    app.album_grid_offset_row = plan.offset_row;
    app.last_list_rows = plan.visible_rows;
    app.hits.list = Some(Rect::new(main.x, body_y, list_w, area_h));
    app.album_grid_slots = plan.cover_slots(main, app.cell_size);
    let app_ref: &App = app;
    let current_album = app_ref.active_track().map(crate::model::track_album_key);
    for tile in &plan.tiles {
        let Some(album) = app_ref.library.albums.get(tile.album_idx) else {
            continue;
        };
        let is_selected = tile.idx == plan.selected;
        let is_current = current_album.as_deref() == Some(album.key.as_str());
        let target = AlbumCoverTarget {
            album_key: album.key.clone(),
            cols: plan.cover_w,
            rows: plan.cover_rows,
            cell: app_ref.cell_size,
        };
        let has_real_cover = app_ref.kitty_active
            && tile.y.saturating_add(plan.cover_rows) <= main.bottom()
            && app_ref.album_cover_images.contains_key(&target);
        if has_real_cover {
            // Reserve blank cells; the Kitty image is drawn over them after
            // the frame and must not be diffed away on the next redraw.
            let rect = Rect::new(
                tile.x + plan.cover_x_off,
                tile.y,
                plan.cover_w,
                plan.cover_rows,
            );
            fill_rect(buf, rect, style(&theme, theme.text, theme.surface));
            for cy in rect.top()..rect.bottom() {
                for cx in rect.left()..rect.right() {
                    if let Some(cell) = buf.cell_mut((cx, cy)) {
                        cell.set_symbol(" ");
                    }
                }
            }
        } else {
            let (top, bottom) = album_tile_colors(&album.key, &theme);
            let max_cover_rows = plan.cover_rows.min(main.bottom().saturating_sub(tile.y));
            for cy in 0..max_cover_rows {
                let ty = if plan.cover_rows > 1 {
                    f64::from(cy) / f64::from(plan.cover_rows - 1)
                } else {
                    0.0
                };
                for cx in 0..plan.cover_w {
                    let tx = if plan.cover_w > 1 {
                        f64::from(cx) / f64::from(plan.cover_w - 1)
                    } else {
                        0.0
                    };
                    let mixed = lerp_rgb(top, bottom, (tx * 0.6 + ty * 0.4).clamp(0.0, 1.0));
                    let color = Color::Rgb(mixed.0, mixed.1, mixed.2);
                    if let Some(cell) = buf.cell_mut((tile.x + plan.cover_x_off + cx, tile.y + cy))
                    {
                        cell.set_symbol(" ");
                        cell.set_style(Style::default().fg(color).bg(color));
                    }
                }
            }
            if plan.cover_rows >= 3
                && plan.cover_w >= 5
                && tile.y + plan.cover_rows / 2 < main.bottom()
            {
                let initial = album
                    .title
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .and_then(|c| c.to_uppercase().next())
                    .unwrap_or('♪');
                let cx = tile.x + plan.cover_x_off + plan.cover_w / 2;
                let cy = tile.y + plan.cover_rows / 2;
                if let Some(cell) = buf.cell_mut((cx, cy)) {
                    cell.set_symbol(&initial.to_string());
                    cell.set_style(
                        Style::default()
                            .fg(Color::Rgb(0xF4, 0xF6, 0xFB))
                            .add_modifier(Modifier::BOLD),
                    );
                }
            }
        }
        if (is_selected || is_current) && !has_real_cover {
            let badge = if is_selected { "▸" } else { "♪" };
            let bx = if is_selected {
                tile.x + plan.cover_x_off + 1
            } else {
                tile.x + plan.cover_x_off + plan.cover_w.saturating_sub(1)
            };
            if let Some(cell) = buf.cell_mut((bx, tile.y)) {
                cell.set_symbol(badge);
                cell.set_style(
                    Style::default()
                        .fg(Color::Rgb(0xF4, 0xF6, 0xFB))
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
        let title_y = tile.y + plan.cover_rows;
        if title_y < main.bottom() {
            let bg = if is_selected {
                theme.surface_hi
            } else {
                theme.surface
            };
            if is_selected {
                let h = plan
                    .tile_rows
                    .min(main.bottom().saturating_sub(title_y))
                    .min(1 + u16::from(!plan.compact && title_y + 1 < main.bottom()));
                fill_rect(
                    buf,
                    Rect::new(tile.x, title_y, plan.content_w, h),
                    style(&theme, theme.text, bg),
                );
            }
            let title_fg = if is_current { theme.accent } else { theme.text };
            let mut st = style(&theme, title_fg, bg);
            if is_selected || is_current {
                st = st.add_modifier(Modifier::BOLD);
            }
            put_centered(buf, tile.x, title_y, plan.content_w, &album.title, st);
            if !plan.compact && title_y + 1 < main.bottom() {
                let muted = style(&theme, theme.muted, bg);
                put_centered(
                    buf,
                    tile.x,
                    title_y + 1,
                    plan.content_w,
                    &album.artist,
                    muted,
                );
            }
        }
    }
    if plan.total_rows > plan.visible_rows {
        let hit = ScrollbarHit {
            rect: Rect::new(main.right() - 1, body_y, 1, area_h),
            target: ScrollbarTarget::AlbumGrid,
            total: plan.total_rows,
            visible: plan.visible_rows,
            track_rows: Vec::new(),
        };
        draw_draggable_scrollbar(buf, app, hit, plan.offset_row);
    }
}

fn draw_artists(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App) {
    let main = layout.main;
    let compact = layout.compact;
    let theme = app.theme;
    let len = app.filtered.artists.len();
    if len == 0 {
        app.hits.list = None;
        app.last_list_rows = 0;
        let rect = Rect::new(
            main.x,
            body_y,
            main.width,
            main.bottom().saturating_sub(body_y),
        );
        if app.library.is_empty() {
            draw_empty_state(
                buf,
                rect,
                &theme,
                "★",
                "No artists yet",
                &["Artists appear automatically once your library is scanned."],
            );
        } else {
            let query = truncate(&app.search, 32);
            let title = format!("No artists match “{query}”");
            draw_empty_state(
                buf,
                rect,
                &theme,
                "⌕",
                &title,
                &["Try a different search or press Esc to clear it."],
            );
        }
        return;
    }
    let list_y = body_y + u16::from(!compact);
    if list_y >= main.bottom() {
        app.hits.list = None;
        app.last_list_rows = 0;
        return;
    }
    let list_rows = (main.bottom() - list_y) as usize;
    let needs_scroll = len > list_rows;
    let list_w = main.width.saturating_sub(if needs_scroll { 1 } else { 0 });
    let x0 = main.x;
    let gutter = 3u16.min(list_w);
    let dur_w = if list_w >= 30 { 7u16 } else { 0 };
    let dur_x = (dur_w > 0).then(|| x0 + list_w - dur_w);
    let show_counts = list_w >= 70;
    let mut right = dur_x.map(|d| d.saturating_sub(1)).unwrap_or(x0 + list_w);
    let tracks_w = if show_counts { 6u16 } else { 0 };
    let tracks_x = if show_counts {
        right.saturating_sub(tracks_w)
    } else {
        right
    };
    if show_counts {
        right = tracks_x.saturating_sub(2);
    }
    let albums_w = if show_counts { 6u16 } else { 0 };
    let albums_x = if show_counts {
        right.saturating_sub(albums_w)
    } else {
        right
    };
    if show_counts {
        right = albums_x.saturating_sub(2);
    }
    let name_x = x0 + gutter;
    let name_w = right.saturating_sub(name_x);
    if !compact {
        let header_style = style(&theme, theme.muted, theme.surface).add_modifier(Modifier::BOLD);
        put(buf, name_x, body_y, name_w, "ARTIST", header_style);
        if show_counts {
            put_right(buf, albums_x, body_y, albums_w, "ALBUMS", header_style);
            put_right(buf, tracks_x, body_y, tracks_w, "TRACKS", header_style);
        }
        if let Some(dx) = dur_x {
            put_right(buf, dx, body_y, dur_w, "TIME", header_style);
        }
    }
    let (offset, selected) = {
        let cursor = app.cursor_mut(ListKind::Artists);
        ensure_visible(cursor, len, list_rows);
        (cursor.offset, cursor.selected)
    };
    app.hits.list = Some(Rect::new(main.x, list_y, main.width, list_rows as u16));
    app.last_list_rows = list_rows;
    let app_ref: &App = app;
    let playback = RowPlayback::from_app(app_ref);
    let current_artist = app_ref.active_track().map(|t| t.artist.to_lowercase());
    let end = (offset + list_rows).min(len);
    for (row, pos_idx) in (offset..end).enumerate() {
        let Some(&artist_idx) = app_ref.filtered.artists.get(pos_idx) else {
            continue;
        };
        let Some(artist) = app_ref.library.artists.get(artist_idx) else {
            continue;
        };
        let y = list_y + row as u16;
        let selected_row = pos_idx == selected;
        let current = current_artist.as_deref() == Some(artist.name.to_lowercase().as_str());
        let bg = if selected_row {
            theme.surface_hi
        } else {
            theme.surface
        };
        if selected_row {
            fill_rect(
                buf,
                Rect::new(x0, y, list_w, 1),
                style(&theme, theme.text, bg),
            );
        }
        if current {
            let (glyph, ink) = playback.badge(&theme);
            put(
                buf,
                x0,
                y,
                gutter,
                glyph,
                style(&theme, ink, bg).add_modifier(Modifier::BOLD),
            );
        }
        let name_fg = if current { theme.accent } else { theme.text };
        let mut name_style = style(&theme, name_fg, bg);
        if selected_row || current {
            name_style = name_style.add_modifier(Modifier::BOLD);
        }
        put(buf, name_x, y, name_w, &artist.name, name_style);
        let muted = style(&theme, theme.muted, bg);
        if show_counts {
            put_right(
                buf,
                albums_x,
                y,
                albums_w,
                &artist.album_count.to_string(),
                muted,
            );
            put_right(
                buf,
                tracks_x,
                y,
                tracks_w,
                &artist.track_count.to_string(),
                muted,
            );
        }
        if let Some(dx) = dur_x {
            put_right(buf, dx, y, dur_w, &format_time(artist.duration), muted);
        }
    }
    if needs_scroll {
        let rect = Rect::new(main.right() - 1, list_y, 1, list_rows as u16);
        draw_draggable_scrollbar(
            buf,
            app,
            ScrollbarHit::list(rect, ListKind::Artists, len),
            offset,
        );
    }
}

fn draw_queue(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App) {
    let main = layout.main;
    let compact = layout.compact;
    let theme = app.theme;
    let len = app.queue.len();
    if len == 0 {
        app.hits.list = None;
        app.last_list_rows = 0;
        let rect = Rect::new(
            main.x,
            body_y,
            main.width,
            main.bottom().saturating_sub(body_y),
        );
        draw_empty_state(
            buf,
            rect,
            &theme,
            "≡",
            "The queue is empty",
            &[
                "Press Enter on a track to play it, or a on an album to queue it.",
                "Shuffle (s) and repeat (r) live in the playback bar below.",
            ],
        );
        return;
    }
    let list_y = body_y + u16::from(!compact);
    if list_y >= main.bottom() {
        app.hits.list = None;
        app.last_list_rows = 0;
        return;
    }
    let list_rows = (main.bottom() - list_y) as usize;
    let needs_scroll = len > list_rows;
    let content_w = main.width.saturating_sub(if needs_scroll { 1 } else { 0 });
    let mode = if content_w >= 72 {
        TrackColsMode::TitleArtist
    } else {
        TrackColsMode::TitleOnly
    };
    let gutter = (len.ilog10() as u16 + 2).max(3);
    let cols = track_columns(main.x, content_w, mode, gutter);
    let (title_label, second_label) = if mode == TrackColsMode::TitleArtist {
        ("TITLE", "ARTIST")
    } else {
        ("TITLE", "")
    };
    if !compact {
        draw_track_header(buf, body_y, &theme, &cols, title_label, second_label, "");
    }
    let (offset, selected) = {
        let cursor = app.cursor_mut(ListKind::Queue);
        ensure_visible(cursor, len, list_rows);
        (cursor.offset, cursor.selected)
    };
    app.hits.list = Some(Rect::new(main.x, list_y, main.width, list_rows as u16));
    app.last_list_rows = list_rows;
    let playback = RowPlayback::from_app(app);
    let current = app.current;
    let end = (offset + list_rows).min(len);
    for (row, pos_idx) in (offset..end).enumerate() {
        let Some(track) = app.queue.get(pos_idx) else {
            continue;
        };
        let y = list_y + row as u16;
        let selected_row = pos_idx == selected;
        let is_current = current == Some(pos_idx);
        let second = (mode == TrackColsMode::TitleArtist).then_some(track.artist.as_str());
        let number = (pos_idx + 1).to_string();
        draw_track_row(
            buf,
            main.x,
            y,
            content_w,
            &theme,
            &cols,
            track,
            app.favorites.contains(&track.id),
            Some(number.as_str()),
            selected_row,
            is_current,
            playback,
            second,
            None,
        );
    }
    if needs_scroll {
        let rect = Rect::new(main.right() - 1, list_y, 1, list_rows as u16);
        draw_draggable_scrollbar(
            buf,
            app,
            ScrollbarHit::list(rect, ListKind::Queue, len),
            offset,
        );
    }
}

fn draw_settings(buf: &mut Buffer, layout: &Layout, body_y: u16, app: &mut App) {
    let main = layout.main;
    let compact = layout.compact;
    let theme = app.theme;
    let rows = app.settings_rows();
    let len = rows.len();
    let list_y = body_y + u16::from(!compact);
    if list_y >= main.bottom() {
        app.hits.list = None;
        app.last_list_rows = 0;
        return;
    }
    let list_rows = (main.bottom() - list_y) as usize;
    let needs_scroll = len > list_rows;
    let content_w = main.width.saturating_sub(if needs_scroll { 1 } else { 0 });
    let (offset, selected) = {
        let cursor = app.cursor_mut(ListKind::Settings);
        ensure_visible(cursor, len, list_rows);
        (cursor.offset, cursor.selected)
    };
    app.hits.list = Some(Rect::new(main.x, list_y, main.width, list_rows as u16));
    app.last_list_rows = list_rows;
    let header_style = style(&theme, theme.muted, theme.surface).add_modifier(Modifier::BOLD);
    let value_x = main.x + percent(content_w, 42);
    let value_w = main.x + content_w - value_x;
    if !compact {
        put(
            buf,
            main.x + 3,
            body_y,
            25,
            "APPEARANCE & BEHAVIOUR",
            header_style,
        );
        put(buf, value_x, body_y, value_w, "VALUE", header_style);
    }
    let value_for = |row: &SettingsRow| -> String {
        match row {
            SettingsRow::Theme => format!("‹ {} ›", Theme::display_name(&app.config.theme)),
            SettingsRow::CoverMode => {
                let detected = if app.kitty_active {
                    " · active"
                } else {
                    " · inactive"
                };
                format!("‹ {} ›{detected}", app.config.cover_mode.label())
            }
            SettingsRow::CoverSize => format!("‹ {} ›", app.config.cover_size.label()),
            SettingsRow::SidebarWidth => format!("‹ {} cols ›", app.config.sidebar_width),
            SettingsRow::RightPanelWidth => {
                format!("‹ {} cols ›", app.config.right_panel_width)
            }
            SettingsRow::Columns => format!("‹ {} ›", app.config.columns.label()),
            SettingsRow::Crossfade => match app.config.crossfade_seconds {
                seconds @ 1..=3 => format!("‹ {seconds} s ›"),
                _ => "‹ Off ›".to_string(),
            },
            SettingsRow::Visualizer => format!("‹ {} ›", app.config.visualizer_mode.label()),
            SettingsRow::VisualizerFps => {
                format!("‹ {} fps ›", app.config.visualizer_fps.clamp(8, 60))
            }
            SettingsRow::Fps => format!("‹ {} fps ›", app.config.fps.clamp(10, 60)),
            SettingsRow::Density => format!("‹ {} ›", app.config.density.label()),
            SettingsRow::MiniMode => format!("‹ {} ›", app.config.mini_mode.label()),
            SettingsRow::Online => {
                if app.config.online {
                    "‹ On ›".to_string()
                } else {
                    "‹ Off ›".to_string()
                }
            }
            SettingsRow::Sidebar => {
                if app.config.show_sidebar {
                    "‹ Shown ›".to_string()
                } else {
                    "‹ Hidden ›".to_string()
                }
            }
            SettingsRow::RightPanel => {
                if app.config.show_right_panel {
                    "‹ Shown ›".to_string()
                } else {
                    "‹ Hidden ›".to_string()
                }
            }
            SettingsRow::Mouse => {
                if app.config.mouse {
                    "‹ On ›".to_string()
                } else {
                    "‹ Off ›".to_string()
                }
            }
            SettingsRow::Folder(_) => String::new(),
            SettingsRow::AddFolder => "＋ Add music folder…".to_string(),
            SettingsRow::Rescan => "↻ Rescan library".to_string(),
            SettingsRow::SoulseekDir => match &app.config.soulseek_download_dir {
                Some(dir) => format!("‹ {} ›", compress_home(dir)),
                None => "‹ default ›".to_string(),
            },
            SettingsRow::Help => "? Open help".to_string(),
        }
    };
    let end = (offset + list_rows).min(len);
    for (row, pos_idx) in (offset..end).enumerate() {
        let Some(row_item) = rows.get(pos_idx) else {
            continue;
        };
        let y = list_y + row as u16;
        let selected_row = pos_idx == selected;
        let bg = if selected_row {
            theme.surface_hi
        } else {
            theme.surface
        };
        if selected_row {
            fill_rect(
                buf,
                Rect::new(main.x, y, content_w, 1),
                style(&theme, theme.text, bg),
            );
            put(buf, main.x, y, 1, "▌", style(&theme, theme.accent, bg));
        }
        let label = match row_item {
            SettingsRow::Theme => "Theme".to_string(),
            SettingsRow::CoverMode => "Album covers".to_string(),
            SettingsRow::CoverSize => "Cover size".to_string(),
            SettingsRow::Sidebar => "Sidebar".to_string(),
            SettingsRow::SidebarWidth => "Sidebar width".to_string(),
            SettingsRow::RightPanel => "Now Playing panel".to_string(),
            SettingsRow::RightPanelWidth => "Now Playing width".to_string(),
            SettingsRow::Columns => "Track columns".to_string(),
            SettingsRow::Crossfade => "Crossfade".to_string(),
            SettingsRow::Visualizer => "Visualizer".to_string(),
            SettingsRow::VisualizerFps => "Visualizer FPS".to_string(),
            SettingsRow::Fps => "Animation FPS".to_string(),
            SettingsRow::Density => "Density".to_string(),
            SettingsRow::MiniMode => "Mini mode".to_string(),
            SettingsRow::Online => "Online covers & lyrics".to_string(),
            SettingsRow::Mouse => "Mouse support".to_string(),
            SettingsRow::Folder(idx) => {
                let dir = app
                    .effective_music_dirs()
                    .get(*idx)
                    .cloned()
                    .unwrap_or_default();
                format!("Folder  {}", compress_home(&dir))
            }
            SettingsRow::AddFolder => "Add music folder…".to_string(),
            SettingsRow::Rescan => "Rescan library".to_string(),
            SettingsRow::SoulseekDir => "Soulseek downloads".to_string(),
            SettingsRow::Help => "Keyboard help".to_string(),
        };
        let label_style = if selected_row {
            style(&theme, theme.text, bg).add_modifier(Modifier::BOLD)
        } else {
            let is_action = matches!(
                row_item,
                SettingsRow::AddFolder
                    | SettingsRow::Rescan
                    | SettingsRow::SoulseekDir
                    | SettingsRow::Help
            );
            style(
                &theme,
                if is_action { theme.accent } else { theme.text },
                bg,
            )
        };
        let prefix_x = main.x + 3;
        let is_folder = matches!(row_item, SettingsRow::Folder(_));
        put(
            buf,
            main.x + 1,
            y,
            2,
            if is_folder { "  " } else { "" },
            style(&theme, theme.muted, bg),
        );
        let label_x = if is_folder { main.x + 1 } else { prefix_x };
        let label_w = value_x.saturating_sub(label_x + 2);
        put(buf, label_x, y, label_w, &label, label_style);
        if is_folder {
            put(
                buf,
                main.x + content_w.saturating_sub(3),
                y,
                3,
                " d ",
                style(&theme, theme.muted, bg),
            );
        }
        let value = value_for(row_item);
        if !value.is_empty() {
            let val_fg = if selected_row {
                theme.accent2
            } else {
                theme.muted
            };
            put(
                buf,
                value_x,
                y,
                value_w,
                &value,
                style(&theme, val_fg, bg).add_modifier(if selected_row {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
            );
        }
    }
    if needs_scroll {
        draw_scrollbar(
            buf,
            main.x + main.width - 1,
            list_y,
            list_rows as u16,
            len,
            offset,
            list_rows,
            &theme,
        );
    }
}

fn draw_right_panel(buf: &mut Buffer, layout: &Layout, right: Rect, app: &mut App) {
    let theme = app.theme;
    let bg = theme.surface;
    let mut y = right.y;
    let bottom = right.bottom();
    let section_style = style(&theme, theme.muted, bg).add_modifier(Modifier::BOLD);
    put(buf, right.x, y, right.width, "NOW PLAYING", section_style);
    y += 1;
    if let Some(cover) = layout.cover {
        app.hits.cover = Some(cover.rect);
        // The panel background already reserves blank cells for Kitty.
        if !(app.kitty_active && app.cover_image.is_some()) {
            draw_cover_placeholder(buf, cover, app, &theme);
        }
        y = cover.rect.y + cover.rows + 1;
    }
    let track = app.active_track();
    if let Some(track) = track {
        if y + 2 < bottom + 1 {
            let title_x = right.x;
            let title_max = right.width;
            let title_style = style(&theme, theme.text, bg).add_modifier(Modifier::BOLD);
            for line in wrap_text(&track.title, title_max as usize, 2).into_iter() {
                if y >= bottom {
                    break;
                }
                put(buf, title_x, y, title_max, &line, title_style);
                y += 1;
            }
            if y < bottom {
                put(
                    buf,
                    title_x,
                    y,
                    title_max,
                    &track.artist,
                    style(&theme, theme.accent2, bg),
                );
                y += 1;
            }
            if y < bottom && track.album != crate::model::UNKNOWN_ALBUM {
                let album_line = if let Some(year) = app
                    .library
                    .find_album(&crate::model::track_album_key(track))
                    .and_then(|i| app.library.albums[i].year)
                {
                    format!("{} · {}", track.album, year)
                } else {
                    track.album.clone()
                };
                put(
                    buf,
                    title_x,
                    y,
                    title_max,
                    &album_line,
                    style(&theme, theme.muted, bg),
                );
                y += 1;
            } else if y < bottom {
                y += 1;
            }
            if y < bottom {
                let tech = track.technical_line();
                put(
                    buf,
                    title_x,
                    y,
                    title_max,
                    &tech,
                    style(&theme, theme.muted, bg),
                );
                y += 2;
            } else {
                y += 1;
            }
        }
    } else {
        if y + 2 < bottom {
            put(
                buf,
                right.x,
                y,
                right.width,
                "Nothing playing",
                style(&theme, theme.muted, bg),
            );
            y += 2;
        }
    }
    y = y.saturating_add(u16::from(!layout.compact));
    if y < bottom {
        put(buf, right.x, y, right.width, "UP NEXT", section_style);
        y += 1;
        let upcoming = app.up_next(4);
        if upcoming.is_empty() {
            let msg = if app.queue.is_empty() {
                "Queue is empty"
            } else if app.repeat == crate::config::RepeatMode::One {
                "Repeating this track"
            } else {
                "End of queue"
            };
            put(
                buf,
                right.x,
                y,
                right.width,
                msg,
                style(&theme, theme.muted, bg),
            );
        } else {
            for (i, idx) in upcoming.into_iter().enumerate() {
                if y >= bottom {
                    break;
                }
                let Some(t) = app.queue.get(idx) else {
                    continue;
                };
                let num = format!("{}.", i + 1);
                let sep_style = style(&theme, theme.accent, bg);
                let num_w = 3u16.min(right.width);
                put(buf, right.x, y, num_w, &num, sep_style);
                put(
                    buf,
                    right.x + num_w,
                    y,
                    right.width.saturating_sub(num_w),
                    &t.title,
                    style(&theme, theme.text, bg),
                );
                y += 1;
                if y < bottom {
                    put(
                        buf,
                        right.x + num_w,
                        y,
                        right.width.saturating_sub(num_w),
                        &t.artist,
                        style(&theme, theme.muted, bg),
                    );
                    y += 1;
                }
            }
        }
    }
}

fn fg_only(fg: Color) -> Style {
    Style::default().fg(fg)
}

fn fg_bold(fg: Color) -> Style {
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

fn raw_art_colors(app: &App) -> ((u8, u8, u8), (u8, u8, u8)) {
    let palette = if app.uses_cover_theme() {
        &app.cover_palette[..]
    } else {
        &[]
    };
    let to_tuple = |c: [u8; 3]| (c[0], c[1], c[2]);
    let a = palette
        .first()
        .copied()
        .map(to_tuple)
        .or_else(|| color_to_rgb(app.theme.accent))
        .unwrap_or((0x7A, 0xA2, 0xF7));
    let b = palette
        .get(1)
        .copied()
        .map(to_tuple)
        .or_else(|| color_to_rgb(app.theme.accent2))
        .unwrap_or((0xBB, 0x9A, 0xF7));
    (a, b)
}

// Foreground inks use the corrected cover roles; the background and artwork
// retain the unmodified pigments. Static presets keep their previous colours.
fn palette_colors(app: &App) -> ((u8, u8, u8), (u8, u8, u8)) {
    if app.cover_palette.len() >= 2 && app.uses_cover_theme() {
        (app.theme.rgb_accent(), app.theme.rgb_accent2())
    } else {
        raw_art_colors(app)
    }
}

fn draw_focus(buf: &mut Buffer, layout: &Layout, app: &mut App) {
    draw_focus_background(buf, layout.main, app);
    if let Some(cover) = layout.cover {
        draw_focus_cover(buf, cover, app);
    }
    let regions = layout.focus_regions(app.config.visualizer_mode);
    draw_focus_metadata(buf, regions.metadata, app, app.active_track());
    app.hits.focus_lyrics = draw_focus_lyrics(buf, regions.lyrics, app);
    app.hits.focus_plain_area =
        matches!(&app.lyrics, LyricsState::Found(l) if !l.synced && !l.lines.is_empty())
            .then_some(regions.lyrics.intersection(buf.area));
    if let Some(vis) = regions.visualizer {
        draw_visualizer(buf, vis, app);
    }
}

fn draw_focus_background(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    if !app.uses_cover_theme() {
        fill_rect(buf, area, style(&theme, theme.text, theme.surface));
        return;
    }
    let surface = color_to_rgb(theme.surface).unwrap_or((24, 29, 43));
    let (accent, accent2) = raw_art_colors(app);
    let w = f64::from(area.width.max(1));
    let h = f64::from(area.height.max(1));
    let clipped = area.intersection(buf.area);
    for y in clipped.top()..clipped.bottom() {
        let ty = f64::from(y - clipped.y) / h;
        for x in clipped.left()..clipped.right() {
            let tx = f64::from(x - clipped.x) / w;
            let mixed = lerp_rgb(accent, accent2, (tx * 0.55 + ty * 0.45).clamp(0.0, 1.0));
            let tone = (0.09 + 0.13 * ty + 0.05 * tx).min(crate::config::FOCUS_TINT_MAX);
            let c = lerp_rgb(surface, mixed, tone);
            let color = Color::Rgb(c.0, c.1, c.2);
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(Style::default().fg(color).bg(color));
            }
        }
    }
}

fn draw_focus_cover(buf: &mut Buffer, cover: CoverLayout, app: &mut App) {
    let rect = cover.rect;
    app.hits.cover = Some(rect);
    if app.kitty_active && app.cover_image.is_some() {
        return;
    }
    let theme = app.theme;
    let (accent, accent2) = raw_art_colors(app);
    let base = color_to_rgb(theme.surface_hi).unwrap_or((34, 40, 58));
    let top = lerp_rgb(base, accent, 0.62);
    let bottom = lerp_rgb(base, accent2, 0.52);
    for cy in 0..cover.rows {
        let ty = if cover.rows > 1 {
            f64::from(cy) / f64::from(cover.rows - 1)
        } else {
            0.0
        };
        for cx in 0..cover.cols {
            let tx = if cover.cols > 1 {
                f64::from(cx) / f64::from(cover.cols - 1)
            } else {
                0.0
            };
            let c = lerp_rgb(top, bottom, ((tx + ty) / 2.0).clamp(0.0, 1.0));
            let color = Color::Rgb(c.0, c.1, c.2);
            if let Some(cell) = buf.cell_mut((rect.x + cx, rect.y + cy)) {
                cell.set_symbol(" ");
                cell.set_style(Style::default().fg(color).bg(color));
            }
        }
    }
    if cover.rows >= 3 && cover.cols >= 5 {
        let glyph = if app.active_track().is_some() {
            "♪"
        } else {
            "≈"
        };
        let cx = rect.x + cover.cols / 2;
        let cy = rect.y + cover.rows / 2;
        if let Some(cell) = buf.cell_mut((cx, cy)) {
            cell.set_symbol(glyph);
            cell.set_style(
                Style::default()
                    .fg(Color::Rgb(0xF4, 0xF6, 0xFB))
                    .add_modifier(Modifier::BOLD),
            );
        }
    }
}

fn draw_focus_metadata(buf: &mut Buffer, area: Rect, app: &App, track: Option<&Track>) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let mut y = area.y;
    let bottom = area.bottom();
    match track {
        Some(track) => {
            let lines = wrap_text(&track.title, area.width as usize, 2);
            for line in lines {
                if y >= bottom {
                    break;
                }
                put(buf, area.x, y, area.width, &line, fg_bold(theme.text));
                y += 1;
            }
            if y < bottom {
                put(
                    buf,
                    area.x,
                    y,
                    area.width,
                    &track.artist,
                    fg_only(theme.accent2),
                );
                y += 1;
            }
            if y < bottom {
                let mut parts = Vec::new();
                if track.album != crate::model::UNKNOWN_ALBUM {
                    parts.push(track.album.clone());
                }
                if let Some(year) = track.year {
                    parts.push(year.to_string());
                }
                let discs = app
                    .active_track()
                    .and_then(|t| app.library.find_album(&crate::model::track_album_key(t)))
                    .map(|i| app.library.albums[i].disc_count(&app.library.tracks))
                    .unwrap_or(1);
                if let (Some(disc), Some(no)) = (track.disc_no, track.track_no) {
                    if discs > 1 {
                        parts.push(format!("disc {disc} · track {no}"));
                    } else {
                        parts.push(format!("track {no}"));
                    }
                }
                if !parts.is_empty() {
                    let line = parts.join(" · ");
                    put(buf, area.x, y, area.width, &line, fg_only(theme.muted));
                    y += 1;
                }
            }
            if y < bottom {
                let tech = track.technical_line();
                put(buf, area.x, y, area.width, &tech, fg_only(theme.muted));
            }
        }
        None => {
            put(
                buf,
                area.x,
                y,
                area.width,
                "Nothing playing",
                fg_bold(theme.text),
            );
            y += 1;
            if y < bottom {
                put(
                    buf,
                    area.x,
                    y,
                    area.width,
                    "Pick a track in the library to start listening.",
                    fg_only(theme.muted),
                );
            }
        }
    }
}

fn draw_focus_lyrics(buf: &mut Buffer, area: Rect, app: &App) -> Option<FocusLyricHits> {
    let area = area.intersection(buf.area);
    if area.width < 6 || area.height < 2 {
        return None;
    }
    let theme = app.theme;
    let x = area.x;
    let w = area.width;
    let bottom = area.bottom();
    let mut y = area.y;
    if let LyricsState::Found(lyrics) = &app.lyrics {
        let compact = if lyrics.synced { "SYNCED" } else { "PLAIN" };
        let full = if lyrics.synced {
            "LYRICS · SYNCED"
        } else {
            "LYRICS · UNSYNCED"
        };
        let header = if display_width(full) <= usize::from(w) {
            full
        } else {
            compact
        };
        put(buf, x, y, w, header, fg_bold(theme.muted));
        let source = lyrics.source.label();
        let scroll_hint = !lyrics.synced && lyrics.lines.len() > usize::from(area.height - 1);
        let suffix = if scroll_hint {
            format!("scroll ↕ · {source}")
        } else {
            source.to_owned()
        };
        for label in [suffix.as_str(), source] {
            if display_width(header) + 2 + display_width(label) <= usize::from(w) {
                put_right(buf, x, y, w, label, fg_only(theme.muted));
                break;
            }
        }
    } else {
        put(buf, x, y, w, "LYRICS", fg_bold(theme.muted));
    }
    y += 1;
    let rows = (bottom - y) as usize;
    match &app.lyrics {
        LyricsState::Idle => {}
        LyricsState::Loading => {
            let text = format!(
                "{} Looking for lyrics…",
                spinner_frame((app.tick / 2) as usize)
            );
            put(buf, x, y, w, &text, fg_only(theme.muted));
        }
        LyricsState::NotFound => {
            put(buf, x, y, w, "No lyrics found", fg_only(theme.text));
            if y + 1 < bottom {
                put(
                    buf,
                    x,
                    y + 1,
                    w,
                    "Checked local .lrc/.txt, tags, cache and LRCLIB (if online).",
                    fg_only(theme.muted),
                );
            }
        }
        LyricsState::Error(err) => {
            put(buf, x, y, w, "Lyrics lookup failed", fg_only(theme.warning));
            if y + 1 < bottom {
                put(buf, x, y + 1, w, err, fg_only(theme.muted));
            }
        }
        LyricsState::Found(lyrics) => {
            let lines = &lyrics.lines;
            if lines.is_empty() {
                put(buf, x, y, w, "No lyrics found", fg_only(theme.muted));
                return None;
            }
            let active = if lyrics.synced {
                current_line_index(lines, app.lyric_position())
            } else {
                None
            };
            let start = if lyrics.synced {
                match active {
                    Some(idx) => idx
                        .saturating_sub(rows / 2)
                        .min(lines.len().saturating_sub(rows)),
                    None => 0,
                }
            } else {
                // Plain lyrics have no timing. Never infer a line from playback percentage.
                app.plain_lyric_offset.min(lines.len().saturating_sub(rows))
            };
            let clickable = lyrics.synced
                && app
                    .active_track()
                    .is_some_and(|track| track.id == lyrics.track_id);
            let mut hits = Vec::new();
            for (row, idx) in (start..lines.len()).take(rows).enumerate() {
                let line = &lines[idx];
                let is_active = active == Some(idx);
                let style = if is_active {
                    Style::default()
                        .fg(theme.on_accent)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else if active.is_some_and(|a| idx < a) {
                    fg_only(theme.muted)
                } else {
                    fg_only(theme.text)
                };
                let trimmed = line.text.trim();
                let text = if is_active {
                    format!("▸ {trimmed}")
                } else {
                    format!("  {trimmed}")
                };
                let row_y = y + row as u16;
                if is_active {
                    fill_rect(buf, Rect::new(x, row_y, w, 1), style);
                }
                let shown = truncate(&text, usize::from(w));
                let (end_x, _) = buf.set_stringn(x, row_y, shown, usize::from(w), style);
                // Exclude the blank two-column indent on inactive rows and
                // use the actual grapheme end so clipped or wide text works.
                let start_x = x + if is_active { 0 } else { 2 };
                if clickable
                    && !trimmed.is_empty()
                    && end_x > x + 2
                    && let Some(time) = line.time.filter(|&time| {
                        time.is_finite()
                            && time >= 0.0
                            && (app.duration <= 0.0 || time <= app.duration)
                    })
                {
                    hits.push((Rect::new(start_x, row_y, end_x - start_x, 1), time));
                }
            }
            if !hits.is_empty() {
                return Some(FocusLyricHits {
                    track_id: lyrics.track_id.clone(),
                    rows: hits,
                });
            }
        }
    }
    None
}

/// Draw a crisp, continuous bottom-up spectrum. Full cells use the
/// background color so the body has no glyph gaps. Only its top cell uses a
/// fractional block with the full ink color; no tinted halo above the edge.
fn draw_wave(buf: &mut Buffer, area: Rect, bands: &[f32], color_at: impl Fn(usize) -> Color) {
    if area.is_empty() {
        return;
    }
    const STEPS_PER_ROW: u32 = 8;
    let amplitude = f32::from(area.height) * STEPS_PER_ROW as f32 * 0.82;
    for (col, value) in crate::visualizer::wave_envelope(bands, usize::from(area.width)).enumerate()
    {
        let steps = ((value * amplitude).round() as u32).max(1);
        let x = area.x + col as u16;
        let ink = color_at(col);
        for row in 0..steps.div_ceil(STEPS_PER_ROW).min(u32::from(area.height)) {
            let filled = (steps - row * STEPS_PER_ROW).min(STEPS_PER_ROW);
            let cell = &mut buf[(x, area.bottom() - 1 - row as u16)];
            if filled == STEPS_PER_ROW {
                cell.set_char(' ').set_bg(ink);
            } else {
                let edge = crate::visualizer::bar_glyph(
                    filled as f32 / STEPS_PER_ROW as f32,
                    STEPS_PER_ROW as u16,
                );
                cell.set_char(edge).set_fg(ink);
            }
        }
    }
}

fn draw_visualizer(buf: &mut Buffer, area: Rect, app: &App) {
    if app.config.visualizer_mode == VisualizerMode::Off || area.width < 2 || area.height == 0 {
        return;
    }
    let clipped = area.intersection(buf.area);
    if clipped.is_empty() {
        return;
    }
    let width = clipped.width as usize;
    let height = clipped.height;
    let (a, b) = palette_colors(app);
    let color_at = |col: usize| -> Color {
        let t = if width <= 1 {
            0.0
        } else {
            col as f64 / (width - 1) as f64
        };
        let c = lerp_rgb(a, b, t);
        Color::Rgb(c.0, c.1, c.2)
    };
    match app.config.visualizer_mode {
        VisualizerMode::Off => {}
        VisualizerMode::Bars => {
            let bands = crate::visualizer::resample_bands(&app.visualizer_bands, width);
            for col in 0..width {
                let v = bands.get(col).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let total = v * f32::from(height);
                let color = color_at(col);
                for r in 0..height {
                    let amount = (total - f32::from(r)).clamp(0.0, 1.0);
                    if amount <= 0.03 {
                        continue;
                    }
                    let glyph = if amount >= 0.995 {
                        '█'
                    } else {
                        crate::visualizer::bar_glyph(amount, 8)
                    };
                    let y = area.bottom() - 1 - r;
                    buf[(area.x + col as u16, y)].set_char(glyph).set_fg(color);
                }
            }
        }
        VisualizerMode::Wave => draw_wave(buf, clipped, &app.visualizer_bands, color_at),
        VisualizerMode::Symbols => {
            let bands = crate::visualizer::resample_bands(&app.visualizer_bands, width);
            // Same audio bars as Bars mode, but each cell renders a character
            // from a changing alphabet; colours still come from the active
            // theme (or cover palette), not a fixed hue.
            for col in 0..width {
                let v = bands.get(col).copied().unwrap_or(0.0).clamp(0.0, 1.0);
                let total = v * f32::from(height);
                let color = color_at(col);
                for r in 0..height {
                    let amount = (total - f32::from(r)).clamp(0.0, 1.0);
                    if amount <= 0.03 {
                        continue;
                    }
                    let glyph =
                        crate::visualizer::symbol_glyph(col, r, app.visualizer_symbol_phase);
                    let y = area.bottom() - 1 - r;
                    buf[(area.x + col as u16, y)].set_char(glyph).set_fg(color);
                }
            }
        }
    }
}

fn draw_cover_placeholder(
    buf: &mut Buffer,
    cover: crate::ui::CoverLayout,
    app: &App,
    theme: &Theme,
) {
    let rect = cover.rect;
    let accent = theme.rgb_accent();
    let accent2 = theme.rgb_accent2();
    let base = color_to_rgb(theme.surface_hi).unwrap_or((0x22, 0x28, 0x3A));
    for cy in 0..cover.rows {
        for cx in 0..cover.cols {
            let tx = if cover.cols > 1 {
                f64::from(cx) / f64::from(cover.cols - 1)
            } else {
                0.0
            };
            let ty = if cover.rows > 1 {
                f64::from(cy) / f64::from(cover.rows - 1)
            } else {
                0.0
            };
            let t = ((tx + ty) / 2.0).clamp(0.0, 1.0);
            let mixed = lerp_rgb(base, lerp_rgb(accent, accent2, t), 0.35);
            let st = Style::default()
                .fg(Color::Rgb(mixed.0, mixed.1, mixed.2))
                .bg(Color::Rgb(mixed.0, mixed.1, mixed.2));
            put(buf, rect.x + cx, rect.y + cy, 1, " ", st);
        }
    }
    if cover.rows >= 3 && cover.cols >= 5 {
        let cx = rect.x + cover.cols / 2;
        let cy = rect.y + cover.rows / 2;
        let glyph = if app.active_track().is_some() {
            "♪"
        } else {
            "≈"
        };
        if let Some(cell) = buf.cell_mut((cx, cy)) {
            cell.set_symbol(glyph);
            cell.set_style(Style::default().fg(theme.on_accent).bg(theme.accent));
        }
    }
}

fn mute_label(muted: bool) -> &'static str {
    // Same button width in both states; no font-dependent emoji.
    if muted { "muted" } else { "mute " }
}

/// Compact Focus Mode bottom bar: track line, progress, transport and volume.
fn draw_focus_bottom(buf: &mut Buffer, layout: &Layout, app: &mut App) {
    let theme = app.theme;
    let area = layout.bottom;
    if area.height < 3 || area.width < MIN_WIDTH {
        return;
    }
    let bg = theme.surface;
    fill_rect(buf, area, style(&theme, theme.text, bg));
    let (row_info, row_progress, row_controls) = if area.height >= 4 {
        draw_gradient_line(buf, area.x, area.y, area.width, &theme, 0.55);
        (area.y + 1, area.y + 2, area.y + 3)
    } else {
        (area.y, area.y + 1, area.y + 2)
    };
    let pad = 2u16.min(area.width);
    let x = area.x + pad;
    let w = area.width.saturating_sub(pad * 2);
    let track = app.active_track();
    let playing = app.is_playing();
    let cx = x;
    let hint = format!("{} / Esc  exit focus", app.config.keys.focus_mode);
    let hint_w = display_width(&hint);
    let avail = if hint_w + 20 <= usize::from(w) {
        put_right(buf, cx, row_info, w, &hint, style(&theme, theme.muted, bg));
        w - hint_w as u16 - 2
    } else {
        w
    };
    if let Some(track) = track {
        // The old accent-colored equalizer glyph before the title was removed:
        // the track name starts flush at the left padding so no empty gap is
        // left under where the icon used to sit. Play state stays visible in
        // the controls row (▶/❚❚) and the progress bar.
        let spans: Vec<(&str, Style)> = vec![
            (
                track.title.as_str(),
                style(&theme, theme.text, bg).add_modifier(Modifier::BOLD),
            ),
            ("  ·  ", style(&theme, theme.muted, bg)),
            (track.artist.as_str(), style(&theme, theme.accent2, bg)),
        ];
        draw_spans(buf, cx, row_info, avail, &spans);
    } else {
        put(
            buf,
            cx,
            row_info,
            avail,
            "Nothing playing",
            style(&theme, theme.muted, bg),
        );
    }
    // Progress row.
    let pos = app.position.max(0.0);
    let dur = app.duration.max(0.0);
    let time_w = 7u16.min(w / 5).max(4);
    let bar_x = x + time_w + 1;
    let bar_w = w.saturating_sub((time_w + 1) * 2);
    put(
        buf,
        x,
        row_progress,
        time_w,
        &format_time(pos),
        style(&theme, theme.accent, bg),
    );
    if bar_w > 0 {
        let frac = if dur > 0.0 {
            (pos / dur).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let filled = ((frac * f64::from(bar_w)).round() as u16).min(bar_w);
        let accent = theme.rgb_accent();
        let accent2 = theme.rgb_accent2();
        let border = color_to_rgb(theme.border).unwrap_or((0x3A, 0x44, 0x5C));
        for i in 0..bar_w {
            if i < filled {
                let t = if filled > 1 {
                    f64::from(i) / f64::from(filled - 1)
                } else {
                    0.0
                };
                let c = lerp_rgb(accent, accent2, t);
                put(
                    buf,
                    bar_x + i,
                    row_progress,
                    1,
                    if i + 1 == filled && filled < bar_w && dur > 0.0 {
                        "●"
                    } else {
                        "━"
                    },
                    Style::default().fg(Color::Rgb(c.0, c.1, c.2)).bg(bg),
                );
            } else {
                put(
                    buf,
                    bar_x + i,
                    row_progress,
                    1,
                    "─",
                    Style::default()
                        .fg(Color::Rgb(border.0, border.1, border.2))
                        .bg(bg),
                );
            }
        }
        app.hits.progress_bar = Some(Rect::new(bar_x, row_progress, bar_w, 1));
    }
    put_right(
        buf,
        x,
        row_progress,
        w,
        &if dur > 0.0 {
            format_time(dur)
        } else {
            "--:--".to_string()
        },
        style(&theme, theme.muted, bg),
    );
    // Keep all six targets and a small volume slider on the existing row.
    // Fixed button widths keep neighboring hitboxes stable as states change.
    let cy = row_controls;
    let vol_w = 10;
    let vol_label = format!("{:>3}%", app.volume);
    let vol_total = vol_w + 1 + display_width(&vol_label) as u16;
    let vol_x = x + w - vol_total;
    let mut spinner_buf = [0; 4];
    let play_glyph: &str = if playing {
        "❚❚"
    } else if app.awaiting_load {
        spinner_frame((app.tick / 2) as usize).encode_utf8(&mut spinner_buf)
    } else {
        "▶"
    };
    let repeat_glyph = match app.repeat {
        crate::config::RepeatMode::Off => "↻",
        crate::config::RepeatMode::All => "↻ all",
        crate::config::RepeatMode::One => "↻ 1",
    };
    let idle = style(&theme, theme.text, bg);
    let toggle = |active| {
        if active {
            style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD)
        } else {
            idle
        }
    };
    let play_style = style(&theme, theme.on_accent, theme.accent).add_modifier(Modifier::BOLD);
    let buttons = [
        ("⏮", 3, idle),
        (play_glyph, 6, play_style),
        ("⏭", 3, idle),
        ("⇄", 3, toggle(app.shuffle)),
        (
            repeat_glyph,
            7,
            toggle(app.repeat != crate::config::RepeatMode::Off),
        ),
        (mute_label(app.muted), 7, toggle(app.muted)),
    ];
    let controls_w = buttons.iter().map(|(_, width, _)| width + 1).sum::<u16>() - 1;
    let mut bx = x + (vol_x - x).saturating_sub(controls_w + 2) / 2;
    let [prev, play, next, shuffle, repeat, mute] = buttons.map(|(label, width, st)| {
        let rect = Rect::new(bx, cy, width, 1);
        fill_rect(buf, rect, st);
        put_centered(buf, bx, cy, width, label, st);
        bx += width + 1;
        Some(rect)
    });
    app.hits.prev_button = prev;
    app.hits.play_button = play;
    app.hits.next_button = next;
    app.hits.shuffle_button = shuffle;
    app.hits.repeat_button = repeat;
    app.hits.mute_button = mute;
    let filled = ((f64::from(app.volume.min(100)) / 100.0) * f64::from(vol_w)).round() as u16;
    for i in 0..vol_w {
        if i < filled.min(vol_w) {
            put(
                buf,
                vol_x + i,
                cy,
                1,
                "━",
                style(
                    &theme,
                    if app.muted {
                        theme.muted
                    } else {
                        theme.accent2
                    },
                    bg,
                ),
            );
        } else {
            put(buf, vol_x + i, cy, 1, "─", style(&theme, theme.border, bg));
        }
    }
    app.hits.volume_bar = Some(Rect::new(vol_x, cy, vol_w, 1));
    put(
        buf,
        vol_x + vol_w + 1,
        cy,
        display_width(&vol_label) as u16,
        &vol_label,
        style(&theme, theme.muted, bg),
    );
}

fn draw_bottom(buf: &mut Buffer, layout: &Layout, app: &mut App) {
    let theme = app.theme;
    let area = layout.bottom;
    if area.height == 0 {
        return;
    }
    let bg = theme.surface;
    let (row_info, row_progress, row_controls) = if area.height >= 4 {
        // Row 0: thin gradient separator.
        draw_gradient_line(buf, area.x, area.y, area.width, &theme, 0.75);
        (area.y + 1, area.y + 2, area.y + 3)
    } else if area.height == 3 {
        (area.y, area.y + 1, area.y + 2)
    } else {
        return;
    };
    let pad = 2u16.min(area.width);
    let x = area.x + pad;
    let w = area.width.saturating_sub(pad * 2);
    let track = app.active_track();
    let playing = app.is_playing();
    let active = app.active;
    let ended = app.ended && !app.active;
    // --- Info row: title / artist on the left, state badges on the right.
    let state_text = if app.mpv_error.is_some() {
        "audio error".to_string()
    } else if track.is_none() {
        "nothing playing".to_string()
    } else if app.awaiting_load {
        "loading…".to_string()
    } else if playing {
        "playing".to_string()
    } else if ended {
        "ended".to_string()
    } else if active || app.paused {
        "paused".to_string()
    } else {
        "ready".to_string()
    };
    let mut right_parts: Vec<(String, Color)> = Vec::new();
    if app.repeat != crate::config::RepeatMode::Off {
        let label = match app.repeat {
            crate::config::RepeatMode::All => "↻ all",
            crate::config::RepeatMode::One => "↻ one",
            crate::config::RepeatMode::Off => "",
        };
        right_parts.push((label.to_string(), theme.accent2));
    }
    if app.shuffle {
        right_parts.push(("⇄ shuffle".to_string(), theme.accent2));
    }
    if app.muted {
        right_parts.push(("muted".to_string(), theme.warning));
    }
    right_parts.push((
        state_text,
        if playing { theme.success } else { theme.muted },
    ));
    let right_text: String = right_parts
        .iter()
        .map(|(t, _)| t.as_str())
        .collect::<Vec<_>>()
        .join("  ·  ");
    let right_w = (display_width(&right_text) as u16).min(w / 2);
    if right_w > 0 {
        let shown = truncate_left(&right_text, right_w as usize);
        put_right(buf, x, row_info, w, &shown, style(&theme, theme.muted, bg));
    }
    let left_w = w.saturating_sub(if right_w > 0 { right_w + 2 } else { 0 });
    if let Some(track) = track {
        // The glyph block in front of the title was removed: terminals
        // without block-element glyphs rendered it as a white cube. The
        // track name now starts flush at the left padding; play state stays
        // visible in the status badges and the ▶/❚❚ controls row.
        let mut spans: Vec<(&str, Style)> = Vec::new();
        spans.push((
            track.title.as_str(),
            style(&theme, theme.text, bg).add_modifier(Modifier::BOLD),
        ));
        let dash = "  —  ";
        let dash_w = display_width(dash) as u16;
        let title_w = display_width(&track.title) as u16;
        if title_w + dash_w + 4 <= left_w {
            spans.push((dash, style(&theme, theme.muted, bg)));
            spans.push((track.artist.as_str(), style(&theme, theme.accent2, bg)));
        }
        draw_spans(buf, x, row_info, left_w, &spans);
    } else {
        put(
            buf,
            x,
            row_info,
            left_w,
            "Press Enter on a track to start listening",
            style(&theme, theme.muted, bg),
        );
    }
    // --- Progress row: elapsed, bar, duration.
    let pos = app.position.max(0.0);
    let dur = app.duration.max(0.0);
    let elapsed = format_time(pos);
    let total = if dur > 0.0 {
        format_time(dur)
    } else {
        "--:--".to_string()
    };
    let time_w = 7u16.min(w / 5).max(4);
    let bar_x = x + time_w + 1;
    let bar_w = w.saturating_sub((time_w + 1) * 2);
    put(
        buf,
        x,
        row_progress,
        time_w,
        &elapsed,
        style(&theme, theme.accent, bg),
    );
    if bar_w > 0 {
        let frac = if dur > 0.0 {
            (pos / dur).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let filled = ((frac * f64::from(bar_w)).round() as u16).min(bar_w);
        let accent = theme.rgb_accent();
        let accent2 = theme.rgb_accent2();
        let track_rgb = color_to_rgb(theme.border).unwrap_or((0x3A, 0x44, 0x5C));
        for i in 0..bar_w {
            if i < filled {
                let t = if filled > 1 {
                    f64::from(i) / f64::from(filled - 1)
                } else {
                    0.0
                };
                let c = lerp_rgb(accent, accent2, t);
                let color = Color::Rgb(c.0, c.1, c.2);
                let glyph = if i + 1 == filled && filled < bar_w && dur > 0.0 {
                    "●"
                } else {
                    "━"
                };
                put(
                    buf,
                    bar_x + i,
                    row_progress,
                    1,
                    glyph,
                    Style::default().fg(color).bg(bg),
                );
            } else {
                put(
                    buf,
                    bar_x + i,
                    row_progress,
                    1,
                    "─",
                    Style::default()
                        .fg(Color::Rgb(track_rgb.0, track_rgb.1, track_rgb.2))
                        .bg(bg),
                );
            }
        }
        app.hits.progress_bar = Some(Rect::new(bar_x, row_progress, bar_w, 1));
    }
    put_right(
        buf,
        x,
        row_progress,
        w,
        &total,
        style(&theme, theme.muted, bg),
    );
    // --- Controls row: transport buttons, volume, hint.
    let cy = row_controls;
    let mut cx = x;
    let btn_style = |active_bool: bool, theme: &Theme, bg: Color| {
        if active_bool {
            style(theme, theme.accent, bg).add_modifier(Modifier::BOLD)
        } else {
            style(theme, theme.text, bg)
        }
    };
    let play_glyph: String = if playing {
        "❚❚".to_string()
    } else if app.awaiting_load {
        spinner_frame((app.tick / 2) as usize).to_string()
    } else {
        "▶".to_string()
    };
    let draw_button =
        |buf: &mut Buffer, cx: &mut u16, label: &str, st: Style, bg: Color, theme: &Theme| {
            let label_w = display_width(label) as u16;
            let hit_w = label_w + 2;
            let rect = Rect::new(*cx, cy, hit_w, 1);
            fill_rect(buf, rect, style(theme, st.fg.unwrap_or(theme.text), bg));
            put_centered(buf, rect.x, cy, hit_w, label, st);
            *cx = cx.saturating_add(hit_w + 1);
            (rect, st)
        };
    let (prev_rect, _) = draw_button(buf, &mut cx, "⏮", btn_style(false, &theme, bg), bg, &theme);
    app.hits.prev_button = Some(prev_rect);
    let (play_rect, _) = draw_button(
        buf,
        &mut cx,
        &format!(" {play_glyph} "),
        style(&theme, theme.surface, theme.accent).add_modifier(Modifier::BOLD),
        theme.accent,
        &theme,
    );
    app.hits.play_button = Some(play_rect);
    let (next_rect, _) = draw_button(buf, &mut cx, "⏭", btn_style(false, &theme, bg), bg, &theme);
    app.hits.next_button = Some(next_rect);
    cx = cx.saturating_add(1);
    let (shuffle_rect, _) = draw_button(
        buf,
        &mut cx,
        "⇄",
        btn_style(app.shuffle, &theme, bg),
        if app.shuffle { theme.surface_hi } else { bg },
        &theme,
    );
    app.hits.shuffle_button = Some(shuffle_rect);
    let repeat_glyph = match app.repeat {
        crate::config::RepeatMode::Off => "↻",
        crate::config::RepeatMode::All => "↻ all",
        crate::config::RepeatMode::One => "↻ 1",
    };
    let (repeat_rect, _) = draw_button(
        buf,
        &mut cx,
        repeat_glyph,
        btn_style(app.repeat != crate::config::RepeatMode::Off, &theme, bg),
        if app.repeat != crate::config::RepeatMode::Off {
            theme.surface_hi
        } else {
            bg
        },
        &theme,
    );
    app.hits.repeat_button = Some(repeat_rect);
    cx = cx.saturating_add(1);
    let (mute_rect, _) = draw_button(
        buf,
        &mut cx,
        mute_label(app.muted),
        btn_style(app.muted, &theme, bg),
        if app.muted { theme.surface_hi } else { bg },
        &theme,
    );
    app.hits.mute_button = Some(mute_rect);
    // Volume bar on the right side, hint on the left of it if room.
    let vol_w = 12u16.min(w / 4).max(6);
    let vol_label = format!("{:>3}%", app.volume);
    let vol_total = vol_w + 1 + display_width(&vol_label) as u16;
    if cx + vol_total <= x + w {
        let hint = if cx + 36 < x + w.saturating_sub(vol_total) {
            "? help  ·  / search  ·  R mix"
        } else {
            "? help  ·  / search"
        };
        let hint_w = display_width(hint) as u16;
        let vol_x = x + w - vol_total;
        if cx + hint_w + 2 <= vol_x {
            put(
                buf,
                cx,
                cy,
                vol_x.saturating_sub(cx + 1),
                hint,
                style(&theme, theme.muted, bg),
            );
        }
        let vol_frac = f64::from(app.volume.min(100)) / 100.0;
        let filled = ((vol_frac * f64::from(vol_w)).round() as u16).min(vol_w);
        for i in 0..vol_w {
            if i < filled {
                let color = if app.muted {
                    theme.muted
                } else {
                    theme.accent2
                };
                put(buf, vol_x + i, cy, 1, "━", style(&theme, color, bg));
            } else {
                put(buf, vol_x + i, cy, 1, "─", style(&theme, theme.border, bg));
            }
        }
        app.hits.volume_bar = Some(Rect::new(vol_x, cy, vol_w, 1));
        put(
            buf,
            vol_x + vol_w + 1,
            cy,
            display_width(&vol_label) as u16,
            &vol_label,
            style(&theme, theme.muted, bg),
        );
    }
    let _ = (row_info, row_progress, row_controls);
}

// -------------------------------------------------------------------- modal

// The visualizer help lines name the platform audio-capture backend;
// Linux stays the reference wording, Windows/macOS describe their own
// front-ends (see src/visualizer*.rs).
#[cfg(target_os = "linux")]
const VISUALIZER_CAPTURE: &str =
    "PulseAudio/PipeWire monitor capture via parec; playback stays in mpv";
#[cfg(target_os = "windows")]
const VISUALIZER_CAPTURE: &str =
    "WASAPI loopback capture of the playback device; audio stays in mpv";
#[cfg(target_os = "macos")]
const VISUALIZER_CAPTURE: &str =
    "CoreAudio process-tap capture of the playback device; audio stays in mpv";
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
const VISUALIZER_CAPTURE: &str =
    "PulseAudio/PipeWire monitor capture via parec; playback stays in mpv";

pub const HELP_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Playback",
        &[
            ("Space", "Play / pause the current track"),
            ("Enter", "Play track, open album/artist, jump in queue"),
            ("n / p", "Next / previous track (p restarts after 3s)"),
            ("← / →", "Seek backwards / forwards 5 seconds"),
            (", / .", "Seek backwards / forwards 1 second"),
            ("+ / -", "Volume up / down by 5%"),
            ("= / _", "Volume up / down by 5% (same as + / -)"),
            ("m", "Mute / unmute"),
            ("s", "Toggle shuffle"),
            ("r", "Cycle repeat: off → all → one"),
            ("f", "Toggle Focus Mode (fullscreen player + lyrics)"),
            ("v", "Cycle visualizer: off → bars → wave → symbols"),
            ("[ / ]", "Show or hide sidebar / Now Playing panel"),
            ("M", "Cycle mini mode: auto → on → off"),
        ],
    ),
    (
        "Library & views",
        &[
            ("1 … 5", "Tracks, Albums, Artists, Queue, Settings"),
            ("Tab / Shift+Tab", "Cycle views"),
            ("↑ ↓ / j k", "Move selection (grid: by row/column)"),
            ("PgUp / PgDn", "Move a page"),
            ("g / G, Home/End", "Jump to first / last item"),
            ("/", "Focus search (live filter)"),
            (
                "F6",
                "Soulseek search via local slskd — also the sidebar/tab entry, rebindable as `soulseek` in config; Enter searches, Ctrl+T album tab, Ctrl+D track/album, Ctrl+A album, Ctrl+F FLAC filter, Ctrl+S sort",
            ),
            ("F7", CATALOG_KEYS_HINT),
            (
                "F8",
                "Transfers and session history · Delete removes a pending job",
            ),
            ("Esc", "Clear search / close detail / exit Focus Mode"),
            ("Ctrl+U", "Clear search while typing"),
            ("a", "Add selected track / album / artist to queue"),
            (
                "b / B",
                "Star selected or playing track / show favorite tracks",
            ),
            ("A", "Add everything visible in the current list"),
            (
                "R",
                "Crate Mix: preview local picks for this seed, then queue them next",
            ),
            (
                "o / O",
                "Cycle sort key / reverse direction (Tracks and Albums)",
            ),
            ("V", "Cycle Albums layout: auto → grid → list"),
            ("x / Delete", "Remove selected item (queue or folder)"),
            ("J / K", "Move queue item down / up (or Shift+↑/↓)"),
            ("c", "Clear the queue (in Queue view)"),
            ("?", "Open this help (also F1)"),
            ("q", "Quit Volna (also Ctrl+C)"),
        ],
    ),
    (
        "Focus Mode, lyrics & visualizer",
        &[
            (
                "Focus layout",
                "Cover, metadata, progress, transport and volume",
            ),
            (
                "Background",
                "Cover gradient in adaptive themes; selected surface in fixed themes",
            ),
            (
                "Lyrics",
                "Local .lrc/.txt → embedded tags → cache → LRCLIB (online)",
            ),
            (
                "Synchronized lyrics",
                "Current line is highlighted and auto-scrolls with playback",
            ),
            (
                "Plain lyrics",
                "Shown when no timestamps are available; scrolls with progress",
            ),
            (
                "Visualizer",
                "Full-width strip above the player; real spectrum from system audio capture (built-in FFT)",
            ),
            (
                "Visualizer modes",
                "Bars, Wave, Symbols; FPS configurable in Settings",
            ),
        ],
    ),
    (
        "Mouse",
        &[
            ("Click sidebar / tabs", "Switch view"),
            ("Click list row", "Select; click again to play / open"),
            ("Click album tile", "Select; click again to open album"),
            (
                "Click controls",
                "Play, previous, next, repeat, shuffle, mute",
            ),
            ("Click cover", "Play / pause"),
            (
                "Click / drag progress bar",
                "Seek to a position; keep the button down to scrub",
            ),
            ("Click timed lyric", "Seek to that line in Focus Mode"),
            ("Drag volume bar", "Set the volume level"),
            ("Scroll wheel", "Move through lists and help"),
            ("Click search box", "Focus the search field"),
            ("Click Soulseek entry", "Open Soulseek search or sign-in"),
        ],
    ),
    (
        "Queue & session",
        &[
            (
                "Enter on a track",
                "Replaces the queue with the visible list and plays",
            ),
            (
                "a on album / artist",
                "Appends all tracks of that group to the queue",
            ),
            (
                "Queue view",
                "Enter jumps to a track without restarting playback",
            ),
            (
                "Shuffle",
                "Keeps the current track first, then plays a shuffled order",
            ),
            ("Repeat one", "Replays the same track when it ends"),
            (
                "Persistence",
                "Queue, position, volume, repeat, shuffle & theme are saved",
            ),
            (
                "State files",
                "~/.config/volna/config.toml · state.json · ~/.cache/volna/library.json",
            ),
        ],
    ),
    (
        "Settings & customization",
        &[
            ("← / → or Enter", "Change the focused setting"),
            (
                "Themes",
                "Midnight, Nord, Gruvbox, Rosé, Ocean, Catppuccin Mocha, Tokyo Night, Dracula, Rosé Pine, Everforest, Kanagawa, One Dark, Dynamic, From cover (Focus)",
            ),
            ("Album covers", "Auto (Kitty detect), Kitty (force), Off"),
            ("Cover size", "Small, Medium, Large (pixel-accurate square)"),
            (
                "Panels",
                "Toggle sidebar / Now Playing and adjust their widths",
            ),
            (
                "List-header controls",
                "Tracks: pill left half cycles the key (o), right half flips ↑/↓ (O). Albums: view pill (click or V)",
            ),
            (
                "Columns",
                "Auto, Title/Artist/Album, Title/Artist, Title/Album, Title only",
            ),
            ("Visualizer", "Off, Bars, Wave, Symbols + visualizer FPS"),
            (
                "FPS / Density / Mini",
                "Animation FPS, Comfortable/Compact rows, Mini Mode auto/on/off",
            ),
            (
                "Online covers & lyrics",
                "Toggle MusicBrainz/Cover Art Archive/iTunes and LRCLIB lookups",
            ),
            ("Mouse support", "Turn mouse capture on or off immediately"),
            (
                "Add music folder",
                "Accepts ~ and relative paths; saved to config",
            ),
            ("d / Delete on folder", "Remove folder and rescan"),
            (
                "Custom colours",
                "Override theme colours under [colors] in config.toml",
            ),
            (
                "Custom hotkeys",
                "Remap actions under [keys] in config.toml",
            ),
        ],
    ),
    (
        "Supported formats & services",
        &[
            (
                "MP3 · FLAC · WAV · OGG · Opus",
                "Local files scanned with Lofty",
            ),
            ("Audio engine", "mpv controlled over a JSON IPC socket"),
            (
                "Local art",
                "Embedded art, then cover/folder/front/album/artwork/albumart files",
            ),
            (
                "Online art",
                "MusicBrainz + Cover Art Archive → iTunes Search fallback (cached)",
            ),
            (
                "Lyrics",
                "Local .lrc/.txt, embedded tags, cache, then LRCLIB (plain or synced)",
            ),
            ("Visualizer", VISUALIZER_CAPTURE),
            (
                "Future services",
                "Sources are pluggable behind MediaResolver; streaming is not implemented",
            ),
        ],
    ),
];

fn help_line_count() -> usize {
    let mut total = 0usize;
    for (title, items) in HELP_SECTIONS {
        total += 2; // title + blank
        total += items.len();
        total += 1; // spacing
        let _ = title;
    }
    total
}

fn draw_help(buf: &mut Buffer, area: Rect, app: &mut App, scroll: usize) -> Option<Position> {
    let theme = app.theme;
    let width = area.width.saturating_sub(6).clamp(40, 86);
    let height = area.height.saturating_sub(4).clamp(8, 40);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let rect = Rect::new(x, y, width, height);
    // Dim background.
    for dy in area.y..area.bottom() {
        for dx in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((dx, dy)) {
                let old = cell.style();
                let fg = old.fg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.muted);
                let bg = old.bg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.surface);
                cell.set_style(Style::default().fg(fg).bg(bg));
            }
        }
    }
    fill_rect(buf, rect, style(&theme, theme.text, theme.surface_hi));
    // Border.
    for bx in rect.left()..rect.right() {
        put(
            buf,
            bx,
            rect.top(),
            1,
            "─",
            style(&theme, theme.border, theme.surface_hi),
        );
        put(
            buf,
            bx,
            rect.bottom() - 1,
            1,
            "─",
            style(&theme, theme.border, theme.surface_hi),
        );
    }
    for by in rect.top()..rect.bottom() {
        put(
            buf,
            rect.left(),
            by,
            1,
            "│",
            style(&theme, theme.border, theme.surface_hi),
        );
        put(
            buf,
            rect.right() - 1,
            by,
            1,
            "│",
            style(&theme, theme.border, theme.surface_hi),
        );
    }
    let title = " Help · keys & mouse ";
    put(
        buf,
        rect.x + 2,
        rect.top(),
        title.len() as u16,
        title,
        style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD),
    );
    let inner_x = rect.x + 2;
    let inner_y = rect.y + 1;
    let inner_w = rect.width.saturating_sub(4);
    let inner_h = rect.height.saturating_sub(2) as usize;
    let key_w = 24u16.min(inner_w / 3).max(10);
    let desc_x = inner_x + key_w + 2;
    let desc_w = inner_w.saturating_sub(key_w + 2);
    let max_scroll = help_line_count().saturating_sub(inner_h);
    let scroll = scroll.min(max_scroll);
    if let Some(Modal::Help { scroll: s }) = &mut app.modal {
        *s = scroll;
    }
    let area_rect = Rect::new(inner_x, inner_y, inner_w, inner_h as u16);
    app.hits.list = Some(area_rect);
    let mut line_idx = 0usize;
    for (section, items) in HELP_SECTIONS {
        let draw_line = |buf: &mut Buffer, row: usize, key: &str, desc: &str, section: bool| {
            if row >= inner_h {
                return;
            }
            let y = inner_y + row as u16;
            if section {
                put(
                    buf,
                    inner_x,
                    y,
                    inner_w,
                    key,
                    style(&theme, theme.accent2, theme.surface_hi).add_modifier(Modifier::BOLD),
                );
            } else {
                let ks = style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD);
                put(buf, inner_x, y, key_w, key, ks);
                put(
                    buf,
                    desc_x,
                    y,
                    desc_w,
                    desc,
                    style(&theme, theme.text, theme.surface_hi),
                );
            }
        };
        if line_idx >= scroll {
            draw_line(buf, line_idx - scroll, section, "", true);
        }
        line_idx += 1; // blank after title
        for (key, desc) in *items {
            if line_idx >= scroll && line_idx < scroll + inner_h {
                draw_line(buf, line_idx - scroll, key, desc, false);
            }
            line_idx += 1;
        }
        line_idx += 1; // blank after section
    }
    let footer_y = rect.bottom().saturating_sub(1);
    let footer = format!(
        "↑↓ scroll  ·  PgUp/PgDn  ·  Esc / ? close  ·  {}/{}",
        scroll + 1,
        max_scroll + 1
    );
    put_right(
        buf,
        rect.x + 2,
        footer_y,
        rect.width.saturating_sub(4),
        &footer,
        style(&theme, theme.muted, theme.surface_hi),
    );
    if scroll > 0 {
        put(
            buf,
            rect.right() - 3,
            rect.top(),
            1,
            "▲",
            style(&theme, theme.accent, theme.surface_hi),
        );
    }
    if scroll < max_scroll {
        put(
            buf,
            rect.right() - 3,
            rect.bottom() - 1,
            1,
            "▼",
            style(&theme, theme.accent, theme.surface_hi),
        );
    }
    None
}

fn dim_color(color: Color, factor: f32) -> Color {
    if let Some((r, g, b)) = color_to_rgb(color) {
        Color::Rgb(
            (r as f32 * factor) as u8,
            (g as f32 * factor) as u8,
            (b as f32 * factor) as u8,
        )
    } else {
        color
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_folder_input(
    buf: &mut Buffer,
    area: Rect,
    app: &mut App,
    input: &str,
    title: &str,
    description: &str,
    placeholder: &str,
    hint: &str,
) -> Option<Position> {
    let theme = app.theme;
    let modal_w = area.width.saturating_sub(8).clamp(36, 64);
    let modal_h = 7u16.min(area.height.saturating_sub(2)).max(5);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);
    for dy in area.y..area.bottom() {
        for dx in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((dx, dy)) {
                let old = cell.style();
                let fg = old.fg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.muted);
                let bg = old.bg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.surface);
                cell.set_style(Style::default().fg(fg).bg(bg));
            }
        }
    }
    fill_rect(buf, rect, style(&theme, theme.text, theme.surface_hi));
    for bx in rect.left()..rect.right() {
        put(
            buf,
            bx,
            rect.top(),
            1,
            "─",
            style(&theme, theme.border, theme.surface_hi),
        );
        put(
            buf,
            bx,
            rect.bottom() - 1,
            1,
            "─",
            style(&theme, theme.border, theme.surface_hi),
        );
    }
    for by in rect.top()..rect.bottom() {
        put(
            buf,
            rect.left(),
            by,
            1,
            "│",
            style(&theme, theme.border, theme.surface_hi),
        );
        put(
            buf,
            rect.right() - 1,
            by,
            1,
            "│",
            style(&theme, theme.border, theme.surface_hi),
        );
    }
    put(
        buf,
        rect.x + 2,
        rect.top(),
        title.len() as u16,
        title,
        style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD),
    );
    let inner_x = rect.x + 2;
    let inner_w = rect.width.saturating_sub(4);
    let mut cy = rect.y + 1;
    if modal_h >= 7 {
        put(
            buf,
            inner_x,
            cy,
            inner_w,
            description,
            style(&theme, theme.muted, theme.surface_hi),
        );
        cy += 1;
    }
    let field = Rect::new(inner_x, cy, inner_w, 1);
    fill_rect(buf, field, style(&theme, theme.text, theme.surface));
    put(
        buf,
        field.x + 1,
        cy,
        field.width.saturating_sub(2),
        if input.is_empty() { placeholder } else { input },
        if input.is_empty() {
            style(&theme, theme.muted, theme.surface)
        } else {
            style(&theme, theme.text, theme.surface)
        },
    );
    app.hits.list = None;
    cy += 2;
    if cy < rect.bottom().saturating_sub(1) {
        put(
            buf,
            inner_x,
            cy,
            inner_w,
            hint,
            style(&theme, theme.muted, theme.surface_hi),
        );
    }
    let input_w = display_width(input) as u16;
    let cursor_x = (field.x + 1 + input_w).min(field.right().saturating_sub(1));
    Some(Position::new(cursor_x, field.y))
}

/// A preview tape, not a second player. The dial indicates a local take, not
/// an audio level; the source, reasons and confirmation keys survive resizing.
fn draw_crate_mix(buf: &mut Buffer, area: Rect, app: &mut App, modal: &Modal) -> Option<Position> {
    let Modal::CrateMix {
        seed_id,
        seed_title,
        seed_artist,
        entries,
        spin,
        scroll,
        ..
    } = modal
    else {
        return None;
    };
    let theme = app.theme;
    let width = area
        .width
        .saturating_sub(if area.width < 72 { 2 } else { 6 })
        .min(92);
    let height = area
        .height
        .saturating_sub(if area.height < 18 { 0 } else { 4 })
        .min(26);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let compact = width < 72;
    let st = |fg, bg| style(&theme, fg, bg);
    let body = theme.surface;
    let head = theme.surface_hi;
    let strong = st(theme.accent, head).add_modifier(Modifier::BOLD);
    let text = st(theme.text, body);
    let muted = st(theme.muted, body);
    for cy in area.y..area.bottom() {
        for cx in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((cx, cy)) {
                let old = cell.style();
                let fg = old.fg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.muted);
                let bg = old.bg.map(|c| dim_color(c, 0.45)).unwrap_or(theme.surface);
                cell.set_style(Style::default().fg(fg).bg(bg));
            }
        }
    }
    app.hits = crate::app::HitAreas::default();
    fill_rect(buf, rect, text);
    let x = rect.x + 2;
    let w = rect.width.saturating_sub(4);
    let top = rect.y;
    let right = x + w;
    fill_rect(
        buf,
        Rect::new(rect.x, top, rect.width, 2),
        st(theme.text, head),
    );
    put(buf, x, top, w, "◉  CRATE MIX", strong);
    let take = format!("LOCAL  /  TAKE {:02}", u64::from(*spin) + 1);
    put_right(buf, x, top, w, &take, st(theme.accent2, head));
    // Draw the scale and its single tuner needle. It never uses random data
    // or implies that audio is being measured.
    let marks = usize::from(w);
    let needle = (usize::try_from(*spin).unwrap_or_default() % marks.max(1)).saturating_mul(7)
        % marks.max(1);
    for i in 0..w {
        let cur = usize::from(i) == needle;
        let glyph = if cur {
            "◆"
        } else if i.is_multiple_of(8) {
            "┬"
        } else {
            "─"
        };
        put(
            buf,
            x + i,
            top + 1,
            1,
            glyph,
            if cur { strong } else { st(theme.border, head) },
        );
    }

    let seed_line = if seed_id.is_some() {
        format!("{seed_title}  /  {seed_artist}")
    } else {
        "WHOLE LIBRARY  /  RANDOM DRAW".to_owned()
    };
    put(buf, x, top + 3, 5, "FROM", st(theme.muted, body));
    put(
        buf,
        x + 6,
        top + 3,
        w.saturating_sub(6),
        &seed_line,
        st(theme.text, body).add_modifier(Modifier::BOLD),
    );

    let row_top = top + 6;
    let footer = rect.bottom().saturating_sub(2);
    let row_step = if compact { 2 } else { 1 };
    let row_count = footer.saturating_sub(row_top) / row_step;
    let max_scroll = entries.len().saturating_sub(usize::from(row_count));
    let offset = (*scroll).min(max_scroll);
    if let Some(Modal::CrateMix { scroll: actual, .. }) = &mut app.modal {
        *actual = offset;
    }
    let label = if entries.is_empty() {
        "TRACKLIST  /  EMPTY".to_owned()
    } else {
        let end = (offset + usize::from(row_count)).min(entries.len());
        format!(
            "TRACKLIST  /  {:02}—{:02} OF {:02}",
            offset + 1,
            end,
            entries.len()
        )
    };
    put(
        buf,
        x,
        top + 5,
        w,
        &label,
        st(theme.accent2, body).add_modifier(Modifier::BOLD),
    );
    let why_width = 21u16.min(w / 3);
    if !compact && !entries.is_empty() {
        put(
            buf,
            right - why_width,
            top + 5,
            why_width,
            "WHY THIS CUT",
            muted,
        );
    }

    if entries.is_empty() {
        let empty = if seed_id.is_none() {
            "No other local tracks found."
        } else {
            "No cuts after current."
        };
        put(buf, x, row_top, w, empty, text);
        put(
            buf,
            x,
            row_top + 1,
            w,
            "Try earlier in the queue or add more music.",
            muted,
        );
    } else {
        let artist_width = (w / 4).clamp(10, 22);
        let title_width = w.saturating_sub(artist_width + why_width + 8);
        for (n, entry) in entries
            .iter()
            .enumerate()
            .skip(offset)
            .take(usize::from(row_count))
        {
            let cy = row_top + (n - offset) as u16 * row_step;
            let number = format!("{:02}", n + 1);
            let plate = if (n - offset).is_multiple_of(2) {
                theme.surface_hi
            } else {
                body
            };
            fill_rect(buf, Rect::new(x, cy, w, row_step), st(theme.text, plate));
            put(buf, x, cy, 2, &number, st(theme.accent, plate));
            if compact {
                put(
                    buf,
                    x + 3,
                    cy,
                    w.saturating_sub(3),
                    &entry.title,
                    st(theme.text, plate).add_modifier(Modifier::BOLD),
                );
                let aw = w.saturating_sub(why_width + 5);
                put(
                    buf,
                    x + 3,
                    cy + 1,
                    aw,
                    &entry.artist,
                    st(theme.muted, plate),
                );
                put_right(
                    buf,
                    right - why_width,
                    cy + 1,
                    why_width,
                    entry.reason,
                    st(theme.accent2, plate),
                );
            } else {
                put(
                    buf,
                    x + 4,
                    cy,
                    title_width,
                    &entry.title,
                    st(theme.text, plate).add_modifier(Modifier::BOLD),
                );
                put(
                    buf,
                    x + 5 + title_width,
                    cy,
                    artist_width,
                    &entry.artist,
                    st(theme.muted, plate),
                );
                put(
                    buf,
                    right - why_width,
                    cy,
                    why_width,
                    entry.reason,
                    st(theme.accent2, plate),
                );
            }
        }
        app.hits.list = Some(Rect::new(x, row_top, w, row_count * row_step));
    }
    fill_rect(
        buf,
        Rect::new(rect.x, footer, rect.width, 2),
        st(theme.text, head),
    );
    let controls = if entries.is_empty() {
        "Esc  close"
    } else if compact {
        "Enter queue next  ·  Tab remix  ·  ↑↓  ·  Esc"
    } else {
        "Enter  queue next     Tab  remix     ↑↓  scroll     Esc  cancel"
    };
    put(buf, x, footer, w, controls, strong);
    put(
        buf,
        x,
        footer + 1,
        w,
        "Offline mix  /  playback and queue unchanged",
        st(theme.muted, head),
    );
    None
}

/// Status line for a search that returned no rows. An empty raw result
/// means the network never distributed the query — Soulseek does not relay
/// searches containing certain artist/album names — so point at track
/// titles rather than blaming the format filter. When hits exist but the
/// filter hid them, name the filter instead.
fn empty_status(hits_empty: bool, flac_only: bool, noun: &str) -> String {
    if hits_empty {
        "No results · Soulseek blocks some artist/album names — try a track title".to_string()
    } else {
        format!("No {} {noun}", if flac_only { "FLAC" } else { "audio" })
    }
}

fn draw_soulseek(buf: &mut Buffer, area: Rect, app: &mut App, modal: &Modal) -> Option<Position> {
    let Modal::Soulseek {
        query,
        waiting,
        response,
        scroll,
        selected,
        flac_only,
        sort,
        tab,
    } = modal
    else {
        return None;
    };
    let w = area.width.saturating_sub(4).min(88);
    let h = area.height.saturating_sub(4).min(24);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let theme = app.theme;
    let accent = style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD);
    let normal = style(&theme, theme.text, theme.surface_hi);
    let muted = style(&theme, theme.muted, theme.surface_hi);
    fill_rect(buf, rect, normal);
    let x = rect.x + 1;
    let y = rect.y;
    let w = w - 2;
    put(buf, x, y, w, "Soulseek search", accent);
    put(
        buf,
        x + 35,
        y,
        w.saturating_sub(35),
        "Tab → Yandex · F8 transfers",
        muted,
    );
    // Tab strip: the active tab is bold, the other stays muted; Ctrl+T
    // switches between them.
    let tab_x = x + display_width("Soulseek search · ") as u16;
    let tracks_active = matches!(tab, soulseek::SearchTab::Tracks);
    put(
        buf,
        tab_x,
        y,
        w.saturating_sub(18),
        "Tracks",
        if tracks_active { accent } else { muted },
    );
    put(buf, tab_x + 7, y, w.saturating_sub(25), "|", muted);
    put(
        buf,
        tab_x + 9,
        y,
        w.saturating_sub(27),
        "Albums",
        if tracks_active { muted } else { accent },
    );
    let input = truncate_left(query, usize::from(w - 3));
    put(buf, x, y + 1, w, &format!("> {input}"), normal);
    // Download progress gets its own line so the result list stays readable.
    let download = app.soulseek_download.as_ref().map(|state| {
        if let Some(message) = state.error {
            format!("↓ failed · {message}")
        } else if state.finished {
            match &state.progress {
                Some(progress) => format!(
                    "↓ {} checked · {} unverified · {} failed · {} refused",
                    progress.completed, progress.unverified, progress.failed, state.refused
                ),
                None => "↓ done".to_string(),
            }
        } else if let Some(progress) = &state.progress {
            let mut line = format!(
                "↓ {}/{} files · {:.1}/{:.1} MiB",
                progress.completed + progress.failed,
                progress.total,
                progress.bytes as f64 / 1_048_576.0,
                progress.total_bytes as f64 / 1_048_576.0
            );
            if progress.speed > 0.0 {
                line.push_str(&format!(" · {:.1} MiB/s", progress.speed / 1_048_576.0));
            }
            if state.refused > 0 {
                line.push_str(&format!(" · {} refused", state.refused));
            }
            line
        } else {
            let mut line = "↓ queued…".to_string();
            if state.refused > 0 {
                line.push_str(&format!(" ({} refused)", state.refused));
            }
            line
        }
    });
    if let Some(line) = download {
        put(buf, x, y + 2, w, &line, accent);
    } else if let Some(Ok(hits)) = response {
        match tab {
            soulseek::SearchTab::Tracks => {
                // Album context for the selected result, when its peer
                // shares a folder with more than one matching file.
                if let Some(hit) = soulseek::view(hits, *flac_only, *sort).get(*selected) {
                    let album_files = soulseek::album_files(hits, hit, *flac_only);
                    if !hit.dir.is_empty() && album_files.len() >= 2 {
                        let album = if hit.album.is_empty() {
                            hit.dir.as_str()
                        } else {
                            hit.album.as_str()
                        };
                        put(
                            buf,
                            x,
                            y + 2,
                            w,
                            &format!(
                                "album: {album} · {} files · Ctrl+A downloads matched files",
                                album_files.len()
                            ),
                            muted,
                        );
                    }
                }
            }
            soulseek::SearchTab::Albums => {
                if let Some(album) = soulseek::albums(hits, *flac_only, *sort).get(*selected)
                    && album.peers >= 2
                {
                    put(
                        buf,
                        x,
                        y + 2,
                        w,
                        &format!(
                            "{} peers share this album · Ctrl+D picks most matching files",
                            album.peers
                        ),
                        muted,
                    );
                }
            }
        }
    }
    let visible = usize::from(h - 5);
    let status = match response {
        Some(Ok(hits)) => match tab {
            soulseek::SearchTab::Tracks => {
                let view = soulseek::view(hits, *flac_only, *sort);
                if view.is_empty() {
                    empty_status(hits.is_empty(), *flac_only, "results")
                } else {
                    let from = (*scroll).min(view.len().saturating_sub(visible));
                    if let Some(Modal::Soulseek { scroll, .. }) = &mut app.modal {
                        *scroll = from;
                    }
                    for (idx, hit) in view.iter().skip(from).take(visible).enumerate() {
                        let row = y + 4 + idx as u16;
                        let selected_row = from + idx == *selected;
                        // Filenames often omit the artist, so the row leads
                        // with the parsed artist and the track-number-free
                        // title.
                        let mut line = String::new();
                        if !hit.artist.is_empty() {
                            line.push_str(&hit.artist);
                            line.push_str(" — ");
                        }
                        line.push_str(&hit.title);
                        put(
                            buf,
                            x,
                            row,
                            w.saturating_sub(22),
                            &line,
                            if selected_row { accent } else { normal },
                        );
                        put_result_columns(
                            buf,
                            x,
                            row,
                            w,
                            hit.speed,
                            hit.size,
                            if selected_row { accent } else { muted },
                        );
                    }
                    format!(
                        "{} {} · sort {} · {}–{}",
                        view.len(),
                        if *flac_only { "FLAC" } else { "audio" },
                        sort.label(),
                        from + 1,
                        (from + visible).min(view.len())
                    )
                }
            }
            soulseek::SearchTab::Albums => {
                let rows = soulseek::albums(hits, *flac_only, *sort);
                if rows.is_empty() {
                    empty_status(hits.is_empty(), *flac_only, "albums")
                } else {
                    let from = (*scroll).min(rows.len().saturating_sub(visible));
                    if let Some(Modal::Soulseek { scroll, .. }) = &mut app.modal {
                        *scroll = from;
                    }
                    for (idx, album) in rows.iter().skip(from).take(visible).enumerate() {
                        let row = y + 4 + idx as u16;
                        let selected_row = from + idx == *selected;
                        // "Artist — Album · N files"; odd layouts fall back
                        // to whichever label exists, then to the folder.
                        let mut line = if !album.artist.is_empty() && !album.album.is_empty() {
                            format!("{} — {}", album.artist, album.album)
                        } else if !album.artist.is_empty() {
                            album.artist.clone()
                        } else if !album.album.is_empty() {
                            album.album.clone()
                        } else {
                            album.dir.clone()
                        };
                        line.push_str(&format!(
                            " · {} file{} matched",
                            album.files.len(),
                            if album.files.len() == 1 { "" } else { "s" }
                        ));
                        put(
                            buf,
                            x,
                            row,
                            w.saturating_sub(22),
                            &line,
                            if selected_row { accent } else { normal },
                        );
                        put_result_columns(
                            buf,
                            x,
                            row,
                            w,
                            album.speed,
                            album.size,
                            if selected_row { accent } else { muted },
                        );
                    }
                    let unit = match (rows.len() == 1, *flac_only) {
                        (true, true) => "FLAC album",
                        (true, false) => "album",
                        (false, true) => "FLAC albums",
                        (false, false) => "albums",
                    };
                    format!(
                        "{} {} · sort {} · {}–{}",
                        rows.len(),
                        unit,
                        sort.label(),
                        from + 1,
                        (from + visible).min(rows.len())
                    )
                }
            }
        },
        Some(Err(error)) => (*error).into(),
        None if *waiting => "Searching via local slskd…".into(),
        None => "Artist, album or track · sent to Soulseek on Enter".into(),
    };
    put(buf, x, y + 3, w, &status, muted);
    let footer = match tab {
        soulseek::SearchTab::Tracks => format!(
            "Ctrl+T Albums · Ctrl+D track · Ctrl+A matches · Ctrl+F {} · Ctrl+S {} · Esc",
            if *flac_only { "FLAC-only" } else { "all audio" },
            sort.label()
        ),
        soulseek::SearchTab::Albums => format!(
            "Ctrl+T Tracks · Ctrl+D/A matched files · Ctrl+F {} · Ctrl+S {} · Esc",
            if *flac_only { "FLAC-only" } else { "all audio" },
            sort.label()
        ),
    };
    put(buf, x, rect.bottom() - 1, w, &footer, accent);
    (!waiting).then(|| Position::new(x + 2 + display_width(&input) as u16, y + 1))
}

/// The speed and size columns shared by track and album rows; `meta` is
/// the accent style for the selected row, the muted style otherwise.
fn put_result_columns(
    buf: &mut Buffer,
    x: u16,
    row: u16,
    w: u16,
    speed: u64,
    size: u64,
    meta: Style,
) {
    put_right(
        buf,
        x + w.saturating_sub(22),
        row,
        10,
        &speed_label(speed),
        meta,
    );
    let label = if size == 0 {
        String::new()
    } else {
        format!("{:.1} MiB", size as f64 / 1_048_576.0)
    };
    put_right(buf, x + w.saturating_sub(11), row, 11, &label, meta);
}

/// Human-readable peer upload speed for result rows; zero means unknown.
fn speed_label(speed: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1_048_576.0;
    const GIB: f64 = 1_073_741_824.0;
    let value = speed as f64;
    if value >= GIB {
        format!("{:.1} GiB/s", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB/s", value / MIB)
    } else if value >= KIB {
        format!("{} KiB/s", (value / KIB) as u64)
    } else if speed > 0 {
        format!("{speed} B/s")
    } else {
        "—".to_string()
    }
}

fn draw_catalog(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    browser: &crate::catalog::Browser,
) -> Option<Position> {
    let w = area.width.saturating_sub(4).min(100);
    let h = area.height.saturating_sub(4).min(26);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let theme = app.theme;
    let accent = style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD);
    let normal = style(&theme, theme.text, theme.surface_hi);
    let muted = style(&theme, theme.muted, theme.surface_hi);
    fill_rect(buf, rect, normal);
    let (x, y, w) = (rect.x + 1, rect.y, w - 2);
    put(
        buf,
        x,
        y,
        w,
        "Yandex Music · Catalogue    Tab → Soulseek",
        accent,
    );
    let input = truncate_left(&browser.query, usize::from(w - 3));
    put(buf, x, y + 1, w, &format!("> {input}"), normal);
    let message = if browser.message.is_empty() {
        "Enter a track title or paste a playlist, album or track URL"
    } else {
        &browser.message
    };
    put(buf, x, y + 2, w, message, muted);
    if let Some(page) = &browser.page {
        let visible = usize::from(h - 6);
        let from = browser
            .selected
            .saturating_sub(visible / 2)
            .min(page.rows.len().saturating_sub(visible));
        put(buf, x, y + 3, w, &page.label, accent);
        for (i, row) in page.rows.iter().enumerate().skip(from).take(visible) {
            let style = if browser.selected == i {
                accent
            } else {
                normal
            };
            let line = format!(
                "{} {:04}  {} — {}",
                if browser.selected == i { "›" } else { " " },
                i + 1,
                row.artist,
                row.title
            );
            let line_y = y + 4 + (i - from) as u16;
            put(buf, x, line_y, w - 19, &line, style);
            put(
                buf,
                x + w - 18,
                line_y,
                18,
                &format!(
                    "{:>6}  {}",
                    format_time(row.duration_ms as f64 / 1000.),
                    row.local.label()
                ),
                style,
            );
        }
        if let Some(row) = page.rows.get(browser.selected) {
            put(
                buf,
                x,
                rect.bottom() - 2,
                w,
                &format!("ID {} · {} · {}", row.id, row.album, row.title),
                muted,
            );
        }
    }
    put(buf, x, rect.bottom() - 1, w, CATALOG_FOOTER_HINT, accent);
    Some(Position::new(x + 2 + display_width(&input) as u16, y + 1))
}

fn draw_soulseek_login(buf: &mut Buffer, area: Rect, app: &App, modal: &Modal) -> Option<Position> {
    let Modal::SoulseekLogin {
        credentials,
        secret_field,
        remember,
        waiting,
        error,
    } = modal
    else {
        return None;
    };
    let w = area.width.saturating_sub(4).min(76);
    let h = 9;
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let theme = app.theme;
    let accent = style(&theme, theme.accent, theme.surface_hi).add_modifier(Modifier::BOLD);
    let normal = style(&theme, theme.text, theme.surface_hi);
    let muted = style(&theme, theme.muted, theme.surface_hi);
    fill_rect(buf, rect, normal);
    let x = rect.x + 1;
    let y = rect.y;
    let w = w - 2;
    put(buf, x, y, w, "Soulseek sign in", accent);
    let user = truncate_left(&credentials.username, usize::from(w - 12));
    let masked = "•".repeat(
        credentials
            .password
            .chars()
            .count()
            .min(usize::from(w - 12)),
    );
    put(
        buf,
        x,
        y + 2,
        w,
        &format!("Login:    {user}"),
        if *secret_field { normal } else { accent },
    );
    put(
        buf,
        x,
        y + 3,
        w,
        &format!("Password: {masked}"),
        if *secret_field { accent } else { normal },
    );
    let save = if *remember {
        "F2  Remember: on (system keyring)"
    } else {
        "F2  Remember: off (this session only)"
    };
    put(buf, x, y + 5, w, save, muted);
    let status = if *waiting {
        "Connecting…  Esc to close"
    } else {
        error.unwrap_or("Use your existing Soulseek account. Search only.")
    };
    put(buf, x, y + 6, w, status, muted);
    put(
        buf,
        x,
        y + 8,
        w,
        "Tab  switch field   Enter  sign in   Esc  close",
        accent,
    );
    if *waiting {
        None
    } else {
        let offset = if *secret_field {
            display_width(&masked)
        } else {
            display_width(&user)
        } as u16;
        Some(Position::new(
            x + 10 + offset,
            y + if *secret_field { 3 } else { 2 },
        ))
    }
}

fn draw_modal(buf: &mut Buffer, area: Rect, app: &mut App, modal: &Modal) -> Option<Position> {
    match modal {
        Modal::CrateMix { .. } => draw_crate_mix(buf, area, app, modal),
        Modal::Transfers(offset) => {
            let rect = Rect::new(area.x + 2, area.y + 2, area.width - 4, area.height - 4);
            let normal = style(&app.theme, app.theme.text, app.theme.surface_hi);
            let accent = style(&app.theme, app.theme.accent, app.theme.surface_hi)
                .add_modifier(Modifier::BOLD);
            fill_rect(buf, rect, normal);
            let (x, y, w) = (rect.x + 1, rect.y, rect.width - 2);
            let jobs = &app.transfers;
            put(
                buf,
                x,
                y,
                w,
                &format!(
                    "Transfers · {} pending · {} recent",
                    jobs.pending.len(),
                    jobs.history.len()
                ),
                accent,
            );
            let active = jobs
                .active
                .as_ref()
                .map(|job| job.label())
                .unwrap_or("Idle".into());
            put(buf, x, y + 1, w, &format!("Active · {active}"), normal);
            // The flag only feeds the Yandex progress line below, which the
            // Soulseek edition compiles out; gate the whole mechanism there.
            #[cfg(not(feature = "soulseek-edition"))]
            let mut progress_drawn = false;
            if let Some(state) = app.soulseek_download.as_ref().filter(|s| !s.finished)
                && let Some(p) = &state.progress
            {
                let line = format!(
                    "{}/{} files · {:.1}/{:.1} MiB · {:.1} MiB/s",
                    p.completed + p.failed,
                    p.total,
                    p.bytes as f64 / 1048576.0,
                    p.total_bytes as f64 / 1048576.0,
                    p.speed / 1048576.0
                );
                put(buf, x, y + 2, w, &line, normal);
                #[cfg(not(feature = "soulseek-edition"))]
                {
                    progress_drawn = true;
                }
            }
            // Jobs run serially, so Yandex progress only appears between
            // Soulseek transfers; both never share the progress line.
            #[cfg(not(feature = "soulseek-edition"))]
            if !progress_drawn && let Some((track, bytes)) = &jobs.yandex_progress {
                put(
                    buf,
                    x,
                    y + 2,
                    w,
                    &format!("{track} · {:.1} MiB downloaded", *bytes as f64 / 1048576.0),
                    normal,
                );
            }
            let visible = usize::from(rect.height - 4);
            let from = offset.saturating_sub(visible - 1);
            let lines = jobs
                .pending
                .iter()
                .map(|job| format!("Pending · {}", job.label()))
                .chain(jobs.history.iter().cloned());
            for (i, line) in lines.enumerate().skip(from).take(visible) {
                put(
                    buf,
                    x,
                    y + 3 + (i - from) as u16,
                    w,
                    &line,
                    if i == *offset { accent } else { normal },
                );
            }
            put(
                buf,
                x,
                rect.bottom() - 1,
                w,
                "↑↓ select · Delete remove pending · Esc",
                accent,
            );
            None
        }
        Modal::Catalog(browser) => draw_catalog(buf, area, app, browser),
        Modal::SoulseekLogin { .. } => draw_soulseek_login(buf, area, app, modal),
        Modal::Soulseek { .. } => draw_soulseek(buf, area, app, modal),
        Modal::Help { scroll } => draw_help(buf, area, app, *scroll),
        Modal::AddFolder { input } => draw_folder_input(
            buf,
            area,
            app,
            input,
            " Add music folder ",
            "Path to a folder with music (supports ~ and relative paths):",
            "~/Music",
            "Enter add · Esc cancel · Ctrl+U clear",
        ),
        Modal::SoulseekDir { input } => draw_folder_input(
            buf,
            area,
            app,
            input,
            " Soulseek download folder ",
            "Folder for bundled-slskd downloads (supports ~; empty restores the default):",
            "default folder",
            "Enter save · Esc cancel · Ctrl+U clear",
        ),
    }
}

// Keep unused helper imports referenced for future layout changes.
#[allow(dead_code)]
fn _unused(_: DragTarget, _: SettingsRow) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppEvent, HitAreas};
    use crate::config::{Config, Paths};
    use crate::library::Library;
    use crate::lyrics::{LyricLine, Lyrics, LyricsSource};
    use crate::model::TrackSource;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn crate_mix_fixture(count: usize, scroll: usize) -> Modal {
        Modal::CrateMix {
            seed_id: Some("seed".into()),
            entropy: 0,
            seed_title: "Northern Dial".into(),
            seed_artist: "Quiet Signal".into(),
            entries: (1..=count)
                .map(|i| crate::mix::MixEntry {
                    track_id: format!("track-{i}"),
                    title: format!("Cut {i:02}"),
                    artist: format!("Artist {i:02}"),
                    reason: "same era",
                })
                .collect(),
            spin: 0,
            scroll,
        }
    }

    #[test]
    fn crate_mix_minimum_size_keeps_source_reason_and_controls() {
        let (mut app, root) = test_app("mix-compact");
        app.modal = Some(crate_mix_fixture(12, usize::MAX));
        let text = render(&mut app, 56, 14);
        for expected in [
            "CRATE MIX",
            "LOCAL",
            "Northern Dial",
            "Cut 12",
            "same era",
            "Enter queue next",
            "Tab",
            "Esc",
            "playback and queue unchanged",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(!text.contains("Cut 01"));
        assert!(app.hits.progress_bar.is_none());
        assert!(app.take_post_draw_kitty().is_none());
        finish(&mut app, root);
    }

    #[test]
    fn empty_status_separates_blocked_query_from_format_filter() {
        assert_eq!(
            empty_status(true, true, "results"),
            "No results · Soulseek blocks some artist/album names — try a track title"
        );
        assert_eq!(empty_status(false, true, "results"), "No FLAC results");
        assert_eq!(empty_status(false, false, "albums"), "No audio albums");
    }

    #[test]
    fn crate_mix_empty_preview_never_promises_queue_next() {
        let (mut app, root) = test_app("mix-empty");
        app.modal = Some(crate_mix_fixture(0, 0));
        let text = render(&mut app, 110, 30);
        assert!(text.contains("No cuts after current"));
        assert!(text.contains("Esc"));
        assert!(!text.contains("queue next"));
        finish(&mut app, root);
    }

    fn opts() -> LayoutOptions {
        LayoutOptions::default()
    }

    #[test]
    fn tracks_scrollbar_drag_uses_drawn_thumb_without_selecting_or_playing_a_row() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, base) = test_app("tracks-scrollbar");
        let len = 75;
        app.library = Library::new(
            (0..len)
                .map(|i| {
                    track(
                        &i.to_string(),
                        "A",
                        "B",
                        &format!("Track {i:03}"),
                        None,
                        None,
                    )
                })
                .collect(),
        );
        app.filtered.dirty = true;
        app.prepare_lists();
        render(&mut app, 120, 32);
        let list = app.hits.list.unwrap();
        let x = list.right() - 1;
        let h = usize::from(list.height);
        let thumb = (h * h / len).max(1);
        assert!(thumb >= 2 && thumb < h);
        let left = MouseButton::Left;
        let send = |app: &mut App, kind, column, row| {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })));
        };
        // Grab the second cell of a multi-row thumb: no jump and no row click.
        send(&mut app, MouseEventKind::Down(left), x, list.y + 1);
        assert_eq!(*app.cursor(ListKind::Tracks), ListCursor::default());
        send(
            &mut app,
            MouseEventKind::Drag(left),
            x - 5,
            list.bottom() - thumb as u16 + 1,
        );
        render(&mut app, 120, 32);
        assert_eq!(app.cursor(ListKind::Tracks).offset, len - h);
        assert!((len - h..len).contains(&app.cursor(ListKind::Tracks).selected));
        assert!(app.queue.is_empty());
        // Drag out and release over the player: still a library drag and never a seek.
        app.position = 10.0;
        app.duration = 90.0;
        send(&mut app, MouseEventKind::Up(left), x - 5, list.bottom() + 1);
        send(&mut app, MouseEventKind::Drag(left), x, list.y);
        assert_eq!(app.cursor(ListKind::Tracks).offset, len - h);
        assert_eq!(app.position, 10.0);
        // Click near the top of the rail, continue dragging past the top.
        send(&mut app, MouseEventKind::Down(left), x, list.y + 2);
        send(&mut app, MouseEventKind::Drag(left), x, 0);
        send(&mut app, MouseEventKind::Up(left), x, 0);
        render(&mut app, 120, 32);
        assert_eq!(app.cursor(ListKind::Tracks).offset, 0);
        assert!(app.queue.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn tracks_scrollbar_large_list_grab_preserves_offset_but_drag_hits_exact_ends() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, base) = test_app("large-scrollbar");
        let len = 3867;
        app.library = Library::new(
            (0..len)
                .map(|i| track(&i.to_string(), "A", "B", "Track", None, None))
                .collect(),
        );
        app.filtered.dirty = true;
        app.prepare_lists();
        *app.cursor_mut(ListKind::Tracks) = ListCursor {
            offset: 75,
            selected: 75,
        };
        render(&mut app, 120, 32);
        let rail = app.hits.scrollbar.as_ref().unwrap().rect;
        let rows = usize::from(rail.height);
        assert_eq!(scrollbar_thumb(rail.height, len, 75, rows), (0, 1));
        let left = MouseButton::Left;
        let send = |app: &mut App, kind, column, row| {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })));
        };
        // Merely grabbing, moving horizontally or releasing does not snap.
        send(&mut app, MouseEventKind::Down(left), rail.x, rail.y);
        send(&mut app, MouseEventKind::Drag(left), rail.x - 1, rail.y);
        send(&mut app, MouseEventKind::Up(left), rail.x - 1, rail.y);
        assert_eq!(app.cursor(ListKind::Tracks).offset, 75);
        // Same rendered cell, but deliberately moving up is an endpoint action.
        send(&mut app, MouseEventKind::Down(left), rail.x, rail.y);
        send(&mut app, MouseEventKind::Drag(left), rail.x, rail.y - 1);
        assert_eq!(app.cursor(ListKind::Tracks).offset, 0);
        send(&mut app, MouseEventKind::Up(left), rail.x, rail.y - 1);
        // A release can be the first event with a different vertical coordinate.
        send(&mut app, MouseEventKind::Down(left), rail.x, rail.y);
        send(
            &mut app,
            MouseEventKind::Up(left),
            rail.x,
            rail.bottom() - 1,
        );
        assert_eq!(app.cursor(ListKind::Tracks).offset, len - rows);
        assert!(app.queue.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn tracks_scrollbar_uses_filtered_length_and_discards_stale_grab_on_resize() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (mut app, base) = test_app("filtered-scrollbar");
        app.library = Library::new(
            (0..500)
                .map(|i| {
                    track(
                        &i.to_string(),
                        "A",
                        "B",
                        &format!("{} {i}", if i < 80 { "match" } else { "other" }),
                        None,
                        None,
                    )
                })
                .collect(),
        );
        app.search = "match".into();
        app.filtered.dirty = true;
        app.prepare_lists();
        render(&mut app, 120, 32);
        let rail = app.hits.scrollbar.as_ref().unwrap().rect;
        let press = |kind, y| {
            AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column: rail.x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }))
        };
        app.handle_event(press(MouseEventKind::Down(MouseButton::Left), rail.y));
        app.handle_event(press(
            MouseEventKind::Drag(MouseButton::Left),
            rail.bottom(),
        ));
        assert_eq!(
            app.cursor(ListKind::Tracks).offset,
            80 - usize::from(rail.height)
        );
        app.handle_event(AppEvent::Input(Event::Resize(72, 20)));
        render(&mut app, 72, 20);
        let before = *app.cursor(ListKind::Tracks);
        app.handle_event(press(MouseEventKind::Drag(MouseButton::Left), rail.y));
        assert_eq!(
            *app.cursor(ListKind::Tracks),
            before,
            "resize must cancel stale drag"
        );
        app.search = "match 79".into();
        app.filtered.dirty = true;
        app.prepare_lists();
        render(&mut app, 72, 20);
        assert!(app.hits.scrollbar.is_none());
        assert_eq!(*app.cursor(ListKind::Tracks), ListCursor::default());
        finish(&mut app, base);
    }

    fn scroll_drag(app: &mut App, x: u16, from: u16, to: u16) {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let left = MouseButton::Left;
        for (kind, column, row) in [
            (MouseEventKind::Down(left), x, from),
            (MouseEventKind::Drag(left), x - 1, to),
            (MouseEventKind::Up(left), x - 1, to),
        ] {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })));
        }
    }

    #[test]
    fn scrollbars_drag_filtered_album_and_artist_lists_and_queue_without_activation() {
        let (mut app, base) = test_app("library-list-scrollbars");
        let tracks: Vec<_> = (0..100)
            .map(|i| {
                let group = if i < 48 { "Keep" } else { "Drop" };
                track(
                    &i.to_string(),
                    &format!("{group} Artist {i:03}"),
                    &format!("{group} Album {i:03}"),
                    &format!("Track {i:03}"),
                    None,
                    None,
                )
            })
            .collect();
        app.library = Library::with_sort(tracks.clone(), app.config.sort_key, true);
        app.config.album_view = AlbumViewMode::List;
        app.queue = tracks;
        app.current = Some(7);
        app.search = "keep".into();
        app.filtered.dirty = true;
        app.prepare_lists();
        for (view, kind, len) in [
            (View::Albums, ListKind::Albums, 48),
            (View::Artists, ListKind::Artists, 48),
            (View::Queue, ListKind::Queue, 100),
        ] {
            app.view = view;
            assert_eq!(app.list_len(kind), len);
            render(&mut app, 120, 32);
            let list = app.hits.list.unwrap();
            let x = list.right() - 1;
            scroll_drag(&mut app, x, list.y, list.bottom());
            render(&mut app, 120, 32);
            assert_eq!(
                app.cursor(kind).offset,
                len - usize::from(list.height),
                "{view:?}"
            );
            assert!(app.detail.is_none(), "drag must not open a detail page");
            assert_eq!(app.current, Some(7), "drag must not change playback");
            scroll_drag(&mut app, x, list.bottom() - 1, 0);
            render(&mut app, 120, 32);
            assert_eq!(app.cursor(kind).offset, 0, "{view:?}");
        }
        finish(&mut app, base);
    }

    #[test]
    fn album_grid_scrollbar_maps_tiles_to_rows_in_a_partial_last_row() {
        let (mut app, base) = test_app("album-grid-scrollbar");
        let len = 19;
        app.library = Library::new(
            (0..len)
                .map(|i| {
                    track(
                        &i.to_string(),
                        "Artist",
                        &format!("Album {i:02}"),
                        "Track",
                        None,
                        None,
                    )
                })
                .collect(),
        );
        app.view = View::Albums;
        app.config.album_view = AlbumViewMode::Grid;
        app.filtered.dirty = true;
        app.prepare_lists();
        render(&mut app, 120, 34);
        let list = app.hits.list.unwrap();
        let cols = app.album_grid_cols;
        let rows = app.last_list_rows;
        assert!(cols > 1 && len % cols > 0);
        let bottom = len.div_ceil(cols) - rows;
        assert!(bottom > 1);
        let x = list.right();
        app.cursor_mut(ListKind::Albums).selected = 1;
        scroll_drag(&mut app, x, list.y, list.bottom());
        render(&mut app, 120, 34);
        assert_eq!(app.album_grid_offset_row, bottom);
        assert_eq!(
            app.cursor(ListKind::Albums).selected,
            (bottom * cols + 1).min(len - 1)
        );
        assert!(app.detail.is_none());
        scroll_drag(&mut app, x, list.bottom() - 1, 0);
        render(&mut app, 120, 34);
        assert_eq!(app.album_grid_offset_row, 0);
        assert!(app.queue.is_empty());
        finish(&mut app, base);
    }

    #[test]
    fn detail_scrollbars_respect_rendered_rows_with_and_without_disc_headings() {
        let (mut app, base) = test_app("detail-scrollbars");
        let len = 45;
        app.library = Library::new(
            (0..len)
                .map(|i| {
                    track(
                        &i.to_string(),
                        "Artist",
                        "Album",
                        &format!("Track {i:02}"),
                        Some((i / 15 + 1) as u32),
                        Some((i % 15 + 1) as u32),
                    )
                })
                .collect(),
        );
        let album = app.library.albums[0].key.clone();
        for (view, detail, headings) in [
            (View::Artists, Detail::Artist("Artist".into()), 0),
            (View::Albums, Detail::Album(album), 3),
        ] {
            app.view = view;
            app.detail = Some(detail);
            app.filtered.dirty = true;
            app.prepare_lists();
            assert_eq!(app.list_len(ListKind::Detail), len);
            render(&mut app, 120, 24);
            let list = app.hits.list.unwrap();
            let x = list.right() - 1;
            scroll_drag(&mut app, x, list.y, list.bottom());
            render(&mut app, 120, 24);
            let offset = len + headings - usize::from(list.height);
            if headings == 0 {
                assert_eq!(app.cursor(ListKind::Detail).offset, offset);
            } else {
                assert_eq!(app.album_detail_scroll, offset);
                assert_eq!(app.detail_hit_rows.last(), Some(&Some(len - 1)));
            }
            scroll_drag(&mut app, x, list.bottom() - 1, 0);
            render(&mut app, 120, 24);
            assert!(app.cursor(ListKind::Detail).selected < usize::from(list.height));
            if headings > 0 {
                assert_eq!(app.album_detail_scroll, 0);
                assert_eq!(app.detail_hit_rows.first(), Some(&None));
            }
            assert!(
                app.queue.is_empty(),
                "scrollbar interaction must not start playback"
            );
        }
        finish(&mut app, base);
    }

    #[test]
    fn layout_thresholds_and_panel_toggles_are_independent() {
        let wide = Rect::new(0, 0, 120, 30);
        let layout = compute_layout_with(wide, opts());
        assert!(layout.sidebar.is_some());
        assert!(layout.right.is_some());
        assert!(!layout.mini);
        let sidebar = layout.sidebar.unwrap();
        assert_eq!(sidebar.x, 1);
        assert_eq!(sidebar.width, 20);
        assert_eq!(layout.sidebar_sep_x, Some(21));
        assert_eq!(layout.right.unwrap().width, 32);
        assert_eq!(layout.main.x, 24);
        assert_eq!(layout.main.width, 61);

        let no_sidebar = compute_layout_with(
            wide,
            LayoutOptions {
                show_sidebar: false,
                ..opts()
            },
        );
        assert!(no_sidebar.sidebar.is_none());
        assert!(no_sidebar.tabs.is_some());
        assert!(no_sidebar.right.is_some());
        assert_eq!(no_sidebar.main.x, 2);

        let no_right = compute_layout_with(
            wide,
            LayoutOptions {
                show_right: false,
                ..opts()
            },
        );
        assert!(no_right.sidebar.is_some());
        assert!(no_right.right.is_none());
        assert!(no_right.cover.is_none());
        assert_eq!(no_right.main.width, 95);

        // Below 78 columns the sidebar disappears; below 118 the right panel
        // disappears; below 56x14 the whole UI reports too small.
        let narrow = compute_layout_with(Rect::new(0, 0, 77, 24), opts());
        assert!(narrow.sidebar.is_none());
        assert!(narrow.tabs.is_some());
        assert!(narrow.right.is_none());
        let mid = compute_layout_with(Rect::new(0, 0, 110, 24), opts());
        assert!(mid.sidebar.is_some());
        assert!(mid.right.is_none());
        let tiny = compute_layout_with(Rect::new(0, 0, 55, 13), opts());
        assert!(tiny.too_small);

        // Mini mode hides both panels and uses compact chrome.
        let mini = compute_layout_with(
            Rect::new(0, 0, 140, 40),
            LayoutOptions {
                mini: MiniMode::On,
                ..opts()
            },
        );
        assert!(mini.mini);
        assert!(mini.compact);
        assert!(mini.sidebar.is_none());
        assert!(mini.right.is_none());
        assert_eq!(mini.bottom.height, 3);
        let auto_small = compute_layout_with(Rect::new(0, 0, 70, 18), opts());
        assert!(auto_small.mini);
        let auto_off = compute_layout_with(
            Rect::new(0, 0, 70, 18),
            LayoutOptions {
                mini: MiniMode::Off,
                ..opts()
            },
        );
        assert!(!auto_off.mini);
    }

    #[test]
    fn panel_widths_are_clamped() {
        let area = Rect::new(0, 0, 200, 40);
        let layout = compute_layout_with(
            area,
            LayoutOptions {
                sidebar_width: 200,
                right_width: 200,
                ..opts()
            },
        );
        // Sidebar gets a separator column as part of its total width.
        assert_eq!(layout.sidebar.unwrap().width, 28);
        assert_eq!(layout.right.unwrap().width, 42);
        let small = compute_layout_with(
            Rect::new(0, 0, 90, 30),
            LayoutOptions {
                sidebar_width: 1,
                right_width: 1,
                ..opts()
            },
        );
        // The configured minimum is 16 including the margin and separator.
        assert_eq!(small.sidebar.unwrap().width, 14);
        assert!(small.right.is_none());
        let compact = compute_layout_with(
            Rect::new(0, 0, 90, 30),
            LayoutOptions {
                sidebar_width: 19,
                ..opts()
            },
        );
        assert_eq!(compact.sidebar.unwrap().width, 17);
    }

    #[test]
    fn panels_use_available_space_without_squeezing_the_track_list() {
        let options = LayoutOptions {
            sidebar_width: 30,
            right_width: 44,
            ..opts()
        };
        for width in 78..=150 {
            let layout = compute_layout_with(Rect::new(4, 3, width, 25), options);
            assert!(layout.main.width >= 56, "width {width}");
            assert_eq!(
                layout.sidebar.unwrap().right(),
                layout.sidebar_sep_x.unwrap()
            );
            assert_eq!(layout.main.x, layout.sidebar_sep_x.unwrap() + 3);
            let end = layout.right_sep_x.unwrap_or(layout.area.right());
            assert_eq!(layout.main.right() + 1, end);
            if let Some(right) = layout.right {
                assert_eq!(right.right(), layout.area.right());
                assert_eq!(right.x, end + 2);
            }
        }
        let wide = compute_layout_with(Rect::new(0, 0, 134, 25), options);
        assert_eq!(wide.right.unwrap().width, 42);
        let no_sidebar = compute_layout_with(
            Rect::new(0, 0, 118, 25),
            LayoutOptions {
                show_sidebar: false,
                ..options
            },
        );
        assert_eq!(no_sidebar.right.unwrap().width, 42);
    }

    #[test]
    fn mini_uses_compact_lists_and_restores_the_configured_density() {
        let (mut app, base) = test_app("mini");
        app.library = Library::new(vec![track("1", "Artist", "Record", "Song", None, Some(1))]);
        app.filtered.dirty = true;
        app.prepare_lists();
        for (mode, w, h, mini) in [
            (MiniMode::On, 140, 32, true),
            (MiniMode::Auto, 72, 20, false),
            (MiniMode::Auto, 71, 20, true),
            (MiniMode::Auto, 120, 19, true),
            (MiniMode::Auto, 56, 14, true),
            (MiniMode::Off, 78, 14, false),
        ] {
            app.config.mini_mode = mode;
            let frame = render(&mut app, w, h);
            let layout = compute_layout_with(Rect::new(0, 0, w, h), app.layout_options());
            assert_eq!(layout.mini, mini);
            assert_eq!(app.hits.list.unwrap().bottom(), layout.bottom.y);
            assert_eq!(
                app.hits.list.unwrap().y,
                layout.main.y + 1 + u16::from(!mini)
            );
            assert_eq!(frame.contains("TITLE"), !mini);
            assert_eq!(app.hits.tab_items.len() + app.hits.sidebar_items.len(), 5);
            assert!(frame.contains("Settings"));
            assert!(app.hits.volume_bar.is_some());
        }
        finish(&mut app, base);
    }

    #[test]
    fn sidebar_soulseek_entry_is_visible_and_clickable() {
        let (mut app, base) = test_app("soulseek-sidebar-entry");
        let frame = render(&mut app, 110, 30);
        assert!(frame.contains("Soulseek"));
        let entry = app.hits.soulseek_entry.expect("sidebar entry hit area");
        // The row sits below Settings and above the bottom status row.
        assert!(entry.width >= 2);
        if crate::soulseek::external_selected(&app.paths.config_dir) {
            click(&mut app, entry.x + 1, entry.y);
            assert!(matches!(app.modal, Some(Modal::Soulseek { .. })));
        } else {
            click(&mut app, entry.x + 1, entry.y);
            assert!(matches!(app.modal, Some(Modal::SoulseekLogin { .. })));
        }
        finish(&mut app, base);
    }

    #[test]
    fn narrow_screens_get_a_soulseek_tab_that_adapts_its_labels() {
        let (mut app, base) = test_app("soulseek-narrow-tab");
        // 71 columns: mini layout with the tab strip; the numbered prefixes
        // still fit alongside the Soulseek entry.
        let frame = render(&mut app, 71, 20);
        let row: String = frame.lines().nth(1).unwrap().chars().take(71).collect();
        assert!(
            row.contains("1 Tracks"),
            "numbered tabs at 71 columns: {row}"
        );
        assert!(
            row.contains("Soulseek"),
            "soulseek tab at 71 columns: {row}"
        );
        // 56 columns: the numbers drop so all six entries stay on screen.
        let frame = render(&mut app, 56, 14);
        let row: String = frame.lines().nth(1).unwrap().chars().take(56).collect();
        for title in [
            "Tracks", "Albums", "Artists", "Queue", "Settings", "Soulseek",
        ] {
            assert!(row.contains(title), "missing {title} at 56 columns: {row}");
        }
        assert!(!row.contains("1 Tracks"), "numbers must drop at 56: {row}");
        let entry = app.hits.soulseek_entry.expect("tab entry hit area");
        assert!(entry.right() <= 56);
        if crate::soulseek::external_selected(&app.paths.config_dir) {
            click(&mut app, entry.x + 1, entry.y);
            assert!(matches!(app.modal, Some(Modal::Soulseek { .. })));
        } else {
            click(&mut app, entry.x + 1, entry.y);
            assert!(matches!(app.modal, Some(Modal::SoulseekLogin { .. })));
        }
        finish(&mut app, base);
    }

    #[test]
    fn sidebar_dot_tracks_the_bundled_companion_liveness() {
        use crate::soulseek::managed;
        let (mut app, base) = test_app("soulseek-dot");
        let runtime = base.join("slskd-runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let entry_row = |app: &App, frame: &str| -> String {
            let entry = app.hits.soulseek_entry.expect("sidebar entry");
            frame
                .lines()
                .nth(entry.y as usize)
                .unwrap()
                .chars()
                .take(110)
                .collect()
        };
        // Live companion: filled dot on the Soulseek row.
        let child = managed::spawn_shell(managed::live_script());
        app.soulseek_session = Some(std::sync::Arc::new(managed::test_session(
            child,
            &runtime,
            base.join("downloads"),
        )));
        let frame = render(&mut app, 110, 30);
        let row = entry_row(&app, &frame);
        assert!(row.contains("Soulseek"), "soulseek row: {row}");
        assert!(
            row.contains('●'),
            "live companion shows a filled dot: {row}"
        );
        app.soulseek_session = None;
        // Dead companion: hollow dot instead.
        std::fs::create_dir_all(&runtime).unwrap();
        let mut child = managed::spawn_shell("exit 0");
        managed::wait_until_exited(&mut child);
        app.soulseek_session = Some(std::sync::Arc::new(managed::test_session(
            child,
            &runtime,
            base.join("downloads"),
        )));
        let frame = render(&mut app, 110, 30);
        let row = entry_row(&app, &frame);
        assert!(
            row.contains('○'),
            "dead companion shows a hollow dot: {row}"
        );
        finish(&mut app, base);
    }

    #[test]
    fn cover_layout_is_square_in_pixels_and_scales_with_cover_size() {
        let area = Rect::new(0, 0, 160, 40);
        let cell = CellSize {
            width: 9,
            height: 21,
        };
        let mut sizes = Vec::new();
        for size in [CoverSize::Small, CoverSize::Medium, CoverSize::Large] {
            let layout = compute_layout_with(
                area,
                LayoutOptions {
                    cell,
                    cover_size: size,
                    ..opts()
                },
            );
            let cover = layout.cover.expect("right panel has room for a cover");
            let px_w = cover.cols * cell.width;
            let px_h = cover.rows * cell.height;
            let diff = px_w.abs_diff(px_h);
            assert!(
                diff <= cell.width.max(cell.height),
                "cover {cover:?} px_w={px_w} px_h={px_h}"
            );
            assert!(cover.rect.x >= layout.right.unwrap().x);
            assert!(cover.rect.right() <= layout.right.unwrap().right());
            sizes.push(u32::from(cover.cols) * u32::from(cover.rows));
        }
        assert!(sizes[0] < sizes[1] && sizes[1] < sizes[2], "{sizes:?}");

        // Same pixels are always square regardless of the cell aspect ratio.
        for (cw, ch) in [(8, 16), (12, 24), (20, 20)] {
            let cell = CellSize {
                width: cw,
                height: ch,
            };
            let layout = compute_layout_with(
                area,
                LayoutOptions {
                    cell,
                    cover_size: CoverSize::Large,
                    ..opts()
                },
            );
            let cover = layout.cover.unwrap();
            let px_w = u32::from(cover.cols) * u32::from(cw);
            let px_h = u32::from(cover.rows) * u32::from(ch);
            assert!(px_w.abs_diff(px_h) <= u32::from(cw.max(ch)));
        }
    }

    fn measured_cell_contrast(fg: Color, bg: Color) -> f64 {
        let luma = |c: Color| {
            let (r, g, b) = color_to_rgb(c).expect("RGB palette");
            let chan = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
        };
        let (a, b) = (luma(fg), luma(bg));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn click_lyric_cell(app: &mut App, x: u16, y: u16) {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            })));
        }
    }

    fn screen_marker(screen: &str, marker: &str) -> (u16, u16) {
        screen
            .lines()
            .enumerate()
            .find_map(|(y, row)| {
                let byte = row.find(marker)?;
                Some((display_width(&row[..byte]) as u16, y as u16))
            })
            .expect("marker must be in the actual frame")
    }

    #[test]
    fn focus_lyrics_plain_stays_put_until_scrolled_and_timed_follows_the_clock() {
        use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        let (mut app, base) = test_app("focus-lyrics-timing");
        let song = track("current", "Artist", "Album", "Title", None, None);
        let id = song.id.clone();
        app.queue = vec![song];
        app.current = Some(0);
        app.active = true;
        app.focus_mode = true;
        app.duration = 90.0;
        app.position = 50.0;
        let mut lyrics = Lyrics {
            track_id: id,
            lines: (0..70)
                .map(|i| LyricLine {
                    time: None,
                    text: format!("Fixture{i:02}"),
                })
                .collect(),
            synced: false,
            source: LyricsSource::Lrclib,
        };
        app.lyrics = LyricsState::Found(lyrics.clone());
        let screen = render(&mut app, 120, 26);
        assert!(
            screen.contains("UNSYNCED"),
            "plain and synced must be distinguishable"
        );
        let (x, y) = screen_marker(&screen, "Fixture00");
        assert!(!screen.contains("▸ Fixture"));
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })));
        app.position = 3.0;
        let screen = render(&mut app, 120, 26);
        assert!(!screen.contains("Fixture00"));
        assert!(screen.contains("Fixture03"));
        lyrics.synced = true;
        for (i, l) in lyrics.lines.iter_mut().enumerate() {
            l.time = Some(i as f64);
        }
        app.lyrics = LyricsState::Found(lyrics);
        for i in [3, 43, 7] {
            app.position = f64::from(i);
            let screen = render(&mut app, 120, 26);
            assert!(screen.contains("SYNCED") && !screen.contains("UNSYNCED"));
            let marker = format!("▸ Fixture{i:02}");
            let (x, y) = screen_marker(&screen, &marker);
            let buf = render_buffer(&mut app, 120, 26);
            assert_eq!(buf[(x, y)].bg, app.theme.accent);
            assert_eq!(
                buf[(x + 16, y)].bg,
                app.theme.accent,
                "entire active row should stand out"
            );
        }
        finish(&mut app, base);
    }

    #[test]
    fn clicking_a_scrolled_sync_lyric_seeks_to_the_painted_lines_timestamp() {
        let (mut app, base) = test_app("lyric-seek");
        let first = track("current", "Artist", "Album", "Title", None, None);
        let second = track("next", "Artist", "Album", "Next", None, None);
        let lyrics = Lyrics {
            track_id: first.id.clone(),
            lines: (0..60)
                .map(|i| LyricLine {
                    time: Some(f64::from(i) * 2.5),
                    text: format!("Line{i:02}"),
                })
                .collect(),
            synced: true,
            source: LyricsSource::LocalLrc,
        };
        app.queue = vec![first, second];
        app.current = Some(0);
        app.active = true;
        app.paused = true;
        app.duration = 180.0;
        app.position = 100.25;
        app.focus_mode = true;
        app.lyrics = LyricsState::Found(lyrics);
        let screen = render(&mut app, 120, 26);
        assert!(
            !screen.contains("Line00"),
            "lyrics must already be scrolled"
        );
        let (x, y) = screen_marker(&screen, "Line42");
        // If the clock changes before the redraw, hit the row we actually saw.
        app.position = 135.9;
        click_lyric_cell(&mut app, x, y);
        assert_eq!(app.position, 105.0);
        assert!(app.paused, "seeking should not unpause the track");
        assert_eq!(app.current, Some(0));
        use crate::player::PlayerEvent;
        app.handle_event(AppEvent::Player(PlayerEvent::SeekFinished {
            id: 1,
            position: Some(105.0),
            success: true,
        }));
        app.handle_event(AppEvent::Player(PlayerEvent::TimePos(104.814)));
        assert_eq!(app.position, 104.814, "retain the real engine clock");
        assert!(
            render(&mut app, 120, 26).contains("▸ Line42"),
            "the clicked line should stay highlighted when a paused sample sits just before its exact timestamp"
        );
        // A replaced track cannot receive an old lyric row's hit before redraw.
        app.current = Some(1);
        app.position = 0.0;
        click_lyric_cell(&mut app, x, y);
        assert_eq!(app.position, 0.0);
        finish(&mut app, base);
    }

    #[test]
    fn focus_lyric_click_ignores_plain_untimed_empty_metadata_blank_and_stale_geometry() {
        use crossterm::event::Event;
        let (mut app, base) = test_app("lyric-seek-negative");
        let song = track("current", "Artist", "Album", "Title", None, None);
        let mut lyrics = Lyrics {
            track_id: song.id.clone(),
            lines: vec![
                LyricLine {
                    time: Some(5.5),
                    text: "Timed sentinel".into(),
                },
                LyricLine {
                    time: Some(10.0),
                    text: "   ".into(),
                },
                LyricLine {
                    time: None,
                    text: "Untimed sentinel".into(),
                },
            ],
            synced: false,
            source: LyricsSource::LocalLrc,
        };
        app.queue = vec![song];
        app.current = Some(0);
        app.duration = 60.0;
        app.position = 1.0;
        app.focus_mode = true;
        app.lyrics = LyricsState::Found(lyrics.clone());
        let screen = render(&mut app, 120, 26);
        let (x, y) = screen_marker(&screen, "Timed sentinel");
        click_lyric_cell(&mut app, x, y);
        assert_eq!(app.position, 1.0, "plain lyrics must not seek");
        lyrics.synced = true;
        app.lyrics = LyricsState::Found(lyrics);
        let screen = render(&mut app, 120, 26);
        let (header_x, header_y) = screen_marker(&screen, "LYRICS");
        let (x, y) = screen_marker(&screen, "Timed sentinel");
        let (untimed_x, untimed_y) = screen_marker(&screen, "Untimed sentinel");
        for (x, y) in [
            (header_x, header_y),
            (x + 20, y), // Right of the visible text.
            (x, y + 1),  // The textless timestamp.
            (untimed_x, untimed_y),
            (x, untimed_y + 1),
        ] {
            click_lyric_cell(&mut app, x, y);
            assert_eq!(app.position, 1.0, "blank or untimed cell ({x}, {y})");
        }
        app.handle_event(AppEvent::Input(Event::Resize(90, 20)));
        click_lyric_cell(&mut app, x, y);
        assert_eq!(app.position, 1.0, "resize must invalidate old hits");
        finish(&mut app, base);
    }

    #[test]
    fn focus_fixed_theme_does_not_change_with_cover_art() {
        let (mut app, base) = test_app("focus-fixed-theme");
        let tracks = vec![track("1", "Artist", "Album", "Title", None, None)];
        app.library = Library::new(tracks.clone());
        app.queue = tracks;
        app.current = Some(0);
        app.active = true;
        app.focus_mode = true;
        app.config.theme = "midnight".into();
        app.lyrics = LyricsState::Found(Lyrics {
            track_id: "local:/m/1.flac".into(),
            lines: vec![LyricLine {
                time: Some(0.0),
                text: "Synthetic example".into(),
            }],
            synced: true,
            source: LyricsSource::LocalLrc,
        });
        app.visualizer_bands = vec![0.5; crate::visualizer::BAND_COUNT];
        for mode in [
            VisualizerMode::Bars,
            VisualizerMode::Wave,
            VisualizerMode::Symbols,
        ] {
            app.config.visualizer_mode = mode;
            app.cover_palette.clear();
            app.apply_theme();
            let original = render_buffer(&mut app, 120, 40);
            app.cover_palette = vec![[250, 50, 20], [20, 240, 100]];
            app.apply_theme();
            let recolored = render_buffer(&mut app, 120, 40);
            assert!(
                original == recolored,
                "fixed Focus palette drifted with cover art in {mode:?}"
            );
        }
        finish(&mut app, base);
    }

    #[test]
    fn focus_adaptive_palette_keeps_artist_controls_and_lyrics_legible() {
        let (mut app, base) = test_app("focus-contrast");
        let tracks = vec![track("1", "Дора", "Album", "Title", None, None)];
        app.library = Library::new(tracks.clone());
        app.queue = tracks;
        app.current = Some(0);
        app.active = true;
        app.focus_mode = true;
        let area = Rect::new(0, 0, 120, 40);
        let layout = compute_layout_with(
            area,
            LayoutOptions {
                focus: true,
                ..opts()
            },
        );
        let regions = layout.focus_regions(VisualizerMode::Bars);
        app.lyrics = LyricsState::Found(Lyrics {
            track_id: "local:/m/1.flac".into(),
            lines: vec![LyricLine {
                time: Some(0.0),
                text: "active lyric".into(),
            }],
            synced: true,
            source: LyricsSource::LocalLrc,
        });
        for theme_id in ["dynamic", "from_cover"] {
            app.config.theme = theme_id.into();
            for palette in [
                [[24, 18, 23], [5, 4, 8], [42, 37, 48]],
                [[35, 33, 58], [27, 28, 40], [50, 52, 68]],
                [[255, 245, 230], [20, 10, 5], [255, 255, 255]],
                [[240, 24, 90], [20, 230, 224], [245, 230, 240]],
            ] {
                app.cover_palette = palette.to_vec();
                app.apply_theme();
                let mut buf = Buffer::empty(area);
                draw_focus_background(&mut buf, layout.main, &app);
                draw_focus_metadata(&mut buf, regions.metadata, &app, app.active_track());
                let _ = draw_focus_lyrics(&mut buf, regions.lyrics, &app);
                draw_focus_bottom(&mut buf, &layout, &mut app);
                for (label, x, y, minimum) in [
                    ("artist", regions.metadata.x, regions.metadata.y + 1, 4.5),
                    ("active lyric", regions.lyrics.x, regions.lyrics.y + 1, 4.5),
                    ("time", layout.bottom.x + 2, layout.bottom.y + 1, 4.5),
                    (
                        "seek",
                        app.hits.progress_bar.unwrap().x,
                        layout.bottom.y + 1,
                        3.0,
                    ),
                ] {
                    let c = &buf[(x, y)];
                    assert_ne!(c.symbol(), " ", "{label} wasn't painted");
                    let ratio = measured_cell_contrast(c.fg, c.bg);
                    assert!(
                        ratio >= minimum,
                        "{theme_id} {label}: {ratio:.2}:1 on {palette:?}"
                    );
                }
                let button = app.hits.play_button.unwrap();
                let c = &buf[(button.x + button.width / 2, button.y)];
                assert!(measured_cell_contrast(c.fg, c.bg) >= 4.5);
            }
        }
        finish(&mut app, base);
    }

    #[test]
    fn focus_adaptive_layout_claims_space_and_uses_left_cover_on_short_wide_windows() {
        for (w, h, min_strip, beside) in [
            (124, 62, 12, false),
            (120, 32, 7, false),
            (90, 22, 5, true),
            (64, 20, 4, true),
        ] {
            let l = compute_layout_with(
                Rect::new(0, 0, w, h),
                LayoutOptions {
                    focus: true,
                    ..opts()
                },
            );
            let c = l.cover.unwrap().rect;
            let r = l.focus_regions(VisualizerMode::Bars);
            let strip = r.visualizer.unwrap();
            assert!(
                strip.height >= min_strip,
                "{w}x{h} strip {} < {min_strip}",
                strip.height
            );
            assert!(
                c.bottom() <= strip.y
                    && r.metadata.bottom() <= strip.y
                    && r.lyrics.bottom() <= strip.y
            );
            assert!(r.metadata.height >= 3 && r.lyrics.height >= 3);
            if beside {
                assert!(
                    c.right() < r.metadata.x && r.metadata.y == c.y && r.lyrics.x == r.metadata.x
                );
            }
        }
    }

    #[test]
    fn small_focus_cover_uses_a_single_pixel_side_for_both_axes() {
        for (width, height) in [(12, 12), (9, 18), (8, 24), (10, 28)] {
            let cell = CellSize { width, height };
            let layout = compute_layout_with(
                Rect::new(0, 0, 56, 14),
                LayoutOptions {
                    focus: true,
                    cell,
                    ..opts()
                },
            );
            let c = layout.cover.unwrap();
            let delta = cell.px_width(c.cols).abs_diff(cell.px_height(c.rows));
            assert!(delta <= u32::from(width.max(height)), "{cell:?} {c:?}");
            let regions = layout.focus_regions(VisualizerMode::Bars);
            assert!(regions.lyrics.height >= 2);
            assert!(regions.metadata.y >= c.rect.bottom());
            assert!(regions.lyrics.y >= regions.metadata.bottom());
            assert!(regions.lyrics.bottom() <= layout.bottom.y);
        }
    }

    #[test]
    fn focus_visualizer_is_a_full_width_strip_above_the_player() {
        let (mut app, base) = test_app("focus-strip");
        for (w, h) in [(120, 32), (92, 18), (64, 20)] {
            let layout = compute_layout_with(
                Rect::new(0, 0, w, h),
                LayoutOptions {
                    focus: true,
                    ..opts()
                },
            );
            let regions = layout.focus_regions(VisualizerMode::Bars);
            let vis = regions
                .visualizer
                .unwrap_or_else(|| panic!("{w}x{h}: visualiser strip missing"));
            assert_eq!(
                vis.width, layout.main.width,
                "{w}x{h}: strip must span main"
            );
            assert_eq!(
                vis.bottom(),
                layout.bottom.y,
                "{w}x{h}: strip must sit directly above the player"
            );
            assert!(regions.metadata.bottom() <= vis.y, "{w}x{h}");
            assert!(regions.lyrics.bottom() <= vis.y, "{w}x{h}");
            assert!(
                regions.lyrics.height >= 2 || regions.metadata.height >= 2,
                "{w}x{h}: text areas squeezed below the strip"
            );
            // Off mode releases the strip rows back to the text areas.
            let off = layout.focus_regions(VisualizerMode::Off);
            assert!(off.visualizer.is_none(), "{w}x{h}");
            assert!(
                off.lyrics.height >= regions.lyrics.height,
                "{w}x{h}: off mode should not lose lyric rows"
            );
        }
        // The smallest valid focus layout keeps the lyrics usable and simply
        // omits the strip instead of squeezing the text.
        let tight = compute_layout_with(
            Rect::new(0, 0, 56, 14),
            LayoutOptions {
                focus: true,
                ..opts()
            },
        );
        let tight_regions = tight.focus_regions(VisualizerMode::Bars);
        assert!(tight_regions.lyrics.height >= 2, "56x14 lyrics squeezed");
        assert!(
            tight_regions.metadata.height >= 2,
            "56x14 metadata squeezed"
        );
        let _ = app;
        finish(&mut app, base);
    }

    #[test]
    fn focus_layout_drops_panels_and_switches_to_two_columns_only_when_wide() {
        let wide = compute_layout_with(
            Rect::new(0, 0, 120, 30),
            LayoutOptions {
                focus: true,
                ..opts()
            },
        );
        assert!(wide.focus);
        assert!(wide.sidebar.is_none());
        assert!(wide.right.is_none());
        assert!(wide.tabs.is_none());
        assert_eq!(wide.bottom.height, 3);
        let cover = wide.cover.unwrap();
        assert!(cover.cols >= 20 && cover.rows >= 8);
        let px_w = f64::from(cover.cols) * 10.0;
        let px_h = f64::from(cover.rows) * 20.0;
        assert!((px_w - px_h).abs() <= 20.0);

        let narrow = compute_layout_with(
            Rect::new(0, 0, 70, 24),
            LayoutOptions {
                focus: true,
                ..opts()
            },
        );
        assert!(narrow.focus);
        let cover = narrow.cover.unwrap();
        // Keep art within its allocated column at intermediate widths.
        assert!(cover.rect.x >= narrow.main.x);
        assert!(cover.rect.right() <= narrow.main.right());
        assert!(cover.cols < 20);

        // Very tight but valid terminal still yields a usable focus cover.
        let tight = compute_layout_with(
            Rect::new(0, 0, 56, 14),
            LayoutOptions {
                focus: true,
                ..opts()
            },
        );
        assert!(tight.cover.is_some());
    }

    fn wait_for_scan(rx: &Receiver<AppEvent>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::Scan(crate::library::ScanEvent::Finished { .. })) => return,
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }

    fn test_app(tag: &str) -> (App, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "volna-ui-test-{}-{tag}-{nanos}",
            std::process::id()
        ));
        let music = base.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let paths = Paths::with_base(base.join("config"), base.join("cache"), base.join("data"));
        let (tx, rx) = channel();
        let app = App::new(paths, Config::default(), Some(vec![music]), false, tx);
        wait_for_scan(&rx);
        (app, base)
    }

    fn finish(app: &mut App, base: PathBuf) {
        app.shutdown();
        let _ = std::fs::remove_dir_all(base);
    }

    fn track(
        id: &str,
        artist: &str,
        album: &str,
        title: &str,
        disc: Option<u32>,
        no: Option<u32>,
    ) -> Track {
        Track {
            id: format!("local:/m/{id}.flac"),
            source: TrackSource::Local {
                path: PathBuf::from(format!("/m/{id}.flac")),
            },
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            genre: None,
            album_artist: Some("Album Artist".into()),
            track_no: no,
            disc_no: disc,
            year: Some(1999),
            release_id: None,
            luna_id: None,
            luna_replacement: false,
            compilation: false,
            added_at: None,
            duration: 90.0,
            sample_rate: Some(44_100),
            bitrate: Some(900),
            format: "FLAC".into(),
        }
    }

    fn render_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn click(app: &mut App, column: u16, row: u16) {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        app.handle_event(AppEvent::Input(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })));
    }

    #[test]
    fn row_polish_sort_pill_shares_background_but_keeps_distinct_clicks() {
        let (mut app, base) = test_app("sort-pill-style");
        app.view = View::Tracks;
        let buffer = render_buffer(&mut app, 120, 32);
        let key = app.hits.sort_control.unwrap();
        let direction = app.hits.sort_direction.unwrap();
        assert_eq!(key.right(), direction.x);
        assert_eq!(key.y, direction.y);
        for x in key.x..direction.right() {
            assert_eq!(buffer.cell((x, key.y)).unwrap().bg, app.theme.surface_hi);
        }
        let original_key = app.config.sort_key;
        let original_desc = app.config.sort_desc;
        click(&mut app, direction.x, direction.y);
        assert_eq!(app.config.sort_key, original_key);
        assert_ne!(app.config.sort_desc, original_desc);
        render_buffer(&mut app, 120, 32);
        let key = app.hits.sort_control.unwrap();
        let direction_after_toggle = app.config.sort_desc;
        click(&mut app, key.x, key.y);
        assert_ne!(app.config.sort_key, original_key);
        assert_eq!(app.config.sort_desc, direction_after_toggle);
        finish(&mut app, base);
    }

    #[test]
    fn albums_view_sort_pill_cycles_album_sort() {
        let (mut app, base) = test_app("albums-sort-pill");
        app.view = View::Albums;
        render_buffer(&mut app, 120, 32);
        let key = app.hits.sort_control.expect("album sort pill");
        let direction = app.hits.sort_direction.expect("album direction pill");
        let mode = app.hits.album_view_control.expect("album view pill");
        assert!(key.right() <= direction.x, "sort halves stay adjacent");
        assert!(
            direction.right() < mode.x,
            "view pill follows the sort pill"
        );
        let original_key = app.config.album_sort_key;
        let track_desc = app.config.sort_desc;
        click(&mut app, direction.x, direction.y);
        assert_eq!(app.config.album_sort_key, original_key);
        assert!(app.config.album_sort_desc);
        assert_eq!(app.config.sort_desc, track_desc, "track sort untouched");
        render_buffer(&mut app, 120, 32);
        let key = app.hits.sort_control.unwrap();
        click(&mut app, key.x, key.y);
        assert_ne!(app.config.album_sort_key, original_key);
        assert!(app.config.album_sort_desc);
        finish(&mut app, base);
    }

    #[test]
    fn row_polish_sidebar_arrow_stays_at_the_top_without_stealing_tabs_after_resize() {
        let (mut app, base) = test_app("top-sidebar-arrow");
        app.config.show_sidebar = true;
        app.config.sidebar_width = 28;
        app.view = View::Queue;
        for (width, height) in [(140, 38), (81, 24), (78, 22)] {
            let buffer = render_buffer(&mut app, width, height);
            let layout = compute_layout_with(Rect::new(0, 0, width, height), app.layout_options());
            let hit = app.hits.sidebar_toggle.unwrap();
            assert_eq!(hit.y, layout.header.bottom());
            assert_eq!(hit.x, layout.sidebar_sep_x.unwrap());
            assert_eq!(buffer.cell((hit.x, hit.y)).unwrap().symbol(), "◂");
            click(&mut app, hit.x, hit.y);
            assert!(!app.config.show_sidebar);

            let buffer = render_buffer(&mut app, width, height);
            let tab_row = compute_layout_with(Rect::new(0, 0, width, height), app.layout_options())
                .tabs
                .unwrap();
            let hit = app.hits.sidebar_toggle.unwrap();
            assert_eq!(hit.y, tab_row.y);
            assert!(
                app.hits
                    .tab_items
                    .iter()
                    .all(|(rect, _)| !rect.intersects(hit))
            );
            assert_eq!(buffer.cell((hit.x, hit.y)).unwrap().symbol(), "▸");
            click(&mut app, hit.x, hit.y);
            assert!(app.config.show_sidebar);
            assert_eq!(app.view, View::Queue);
        }
        render_buffer(&mut app, 77, 22);
        assert!(app.hits.sidebar_toggle.is_none());
        assert_eq!(app.hits.tab_items.len(), 5);
        app.focus_mode = true;
        render_buffer(&mut app, 140, 38);
        assert!(app.hits.sidebar_toggle.is_none());
        finish(&mut app, base);
    }

    #[test]
    fn playing_wave_matches_across_music_lists_and_freezes_on_pause() {
        let (mut app, base) = test_app("row-wave");
        let song = track("1", "Artist", "Album", "Song", None, None);
        app.library = Library::new(vec![song.clone()]);
        app.queue = vec![song];
        app.current = Some(0);
        app.active = true;
        app.paused = false;
        app.scan.scanning = false;
        app.filtered.dirty = true;
        app.prepare_lists();
        let start = app.last_tick;
        let wave = |app: &mut App| {
            let mut glyphs = Vec::new();
            let album = app.library.albums[0].key.clone();
            for (view, detail, name) in [
                (View::Tracks, None, "S"),
                (View::Queue, None, "S"),
                (View::Artists, None, "A"),
                (View::Artists, Some(Detail::Artist("Artist".into())), "S"),
                (View::Albums, Some(Detail::Album(album)), "S"),
            ] {
                app.view = view;
                app.detail = detail;
                app.filtered.dirty = true;
                app.prepare_lists();
                let buffer = render_buffer(app, 120, 32);
                let list = app.hits.list.unwrap();
                glyphs.push(
                    (list.x..list.x + 3)
                        .map(|x| buffer.cell((x, list.y)).unwrap().symbol())
                        .collect::<String>(),
                );
                let title = buffer.cell((list.x + 3, list.y)).unwrap();
                assert_eq!(title.symbol(), name, "{view:?} {:?}", app.detail);
                assert_eq!(title.fg, app.theme.accent);
                assert_eq!(title.bg, app.theme.surface_hi);
            }
            assert!(glyphs.iter().all(|glyph| glyph == &glyphs[0]), "{glyphs:?}");
            glyphs.remove(0)
        };

        let initial = wave(&mut app);
        assert!(
            initial
                .chars()
                .all(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
        );
        app.on_frame(start + Duration::from_millis(200));
        let moving = wave(&mut app);
        assert_ne!(moving, initial);
        app.paused = true;
        app.scan.scanning = true; // Another animation can still repaint while paused.
        app.on_frame(start + Duration::from_millis(420));
        assert_eq!(wave(&mut app), moving);
        app.on_frame(start + Duration::from_millis(630));
        assert_eq!(wave(&mut app), moving);
        app.paused = false;
        app.on_frame(start + Duration::from_millis(740));
        assert_ne!(wave(&mut app), moving);
        finish(&mut app, base);
    }

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let buffer = render_buffer(app, width, height);
        let area = buffer.area;
        let mut out = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                out.push_str(buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn crossfade_setting_renders_cycles_and_saves_from_key_or_mouse() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let (mut app, base) = test_app("crossfade-setting");
        app.view = View::Settings;
        let render_setting = |app: &mut App, value: &str| {
            let frame = render(app, 120, 34);
            let (y, line) = frame
                .lines()
                .enumerate()
                .find(|(_, line)| line.contains("Crossfade"))
                .expect("Crossfade settings row");
            assert!(line.contains(value), "{line}");
            y as u16
        };
        let key = |app: &mut App, code| {
            app.handle_event(AppEvent::Input(Event::Key(KeyEvent::new(
                code,
                KeyModifiers::NONE,
            ))));
        };
        let config_path = app.paths.config_file();
        let row = render_setting(&mut app, "‹ Off ›");
        let x = app.hits.list.unwrap().x + 3;
        click(&mut app, x, row); // Unselected row: select it first.
        assert_eq!(app.config.crossfade_seconds, 0);
        key(&mut app, KeyCode::Right);
        render_setting(&mut app, "‹ 1 s ›");
        key(&mut app, KeyCode::Enter);
        render_setting(&mut app, "‹ 2 s ›");
        click(&mut app, x, row);
        render_setting(&mut app, "‹ 3 s ›");
        let (config, warnings) = Config::load_or_init(&config_path);
        assert!(warnings.is_empty());
        assert_eq!(config.crossfade_seconds, 3);

        key(&mut app, KeyCode::Right);
        render_setting(&mut app, "‹ Off ›");
        assert_eq!(Config::load_or_init(&config_path).0.crossfade_seconds, 0);
        key(&mut app, KeyCode::Left);
        render_setting(&mut app, "‹ 3 s ›");
        finish(&mut app, base);
    }

    #[test]
    fn renders_album_grid_and_detail_with_multidisc_headings() {
        let (mut app, base) = test_app("album");
        let tracks = vec![
            track("1", "Artist A", "Double", "Opening", Some(1), Some(1)),
            track("2", "Artist B", "Double", "Middle", Some(1), Some(2)),
            track("3", "Artist C", "Double", "Finale", Some(2), Some(1)),
            track("4", "Artist A", "Single", "Only", Some(1), Some(1)),
            track("5", "Artist C", "Double", "Bonus", Some(2), Some(12345)),
        ];
        app.library = Library::new(tracks);
        app.filtered.dirty = true;
        app.view = View::Albums;
        app.config.album_view = AlbumViewMode::Grid;
        app.prepare_lists();
        let frame = render(&mut app, 110, 32);
        assert!(app.album_grid_active(), "grid should be active");
        assert!(app.album_grid_cols >= 1);
        assert!(app.album_grid_tile_w >= 10);
        assert!(
            frame.contains("Double"),
            "frame missing album title:\n{frame}"
        );

        // Open the multi-disc album: header + Disc headings + numbered rows.
        let key = crate::model::track_album_key(&app.library.tracks[0]);
        app.detail = Some(Detail::Album(key));
        app.filtered.dirty = true;
        app.prepare_lists();
        let frame = render(&mut app, 110, 32);
        assert!(frame.contains("Double"));
        assert!(frame.contains("Album artist: Album Artist"));
        assert!(frame.contains("2 discs"));
        assert!(frame.contains("Disc 1"), "missing Disc 1 heading:\n{frame}");
        assert!(frame.contains("Disc 2"), "missing Disc 2 heading:\n{frame}");
        assert!(frame.contains("1-1"));
        assert!(frame.contains("2-1 "));
        assert!(frame.contains("2-12345 Bonus"));
        assert_eq!(app.hits.list.unwrap().bottom(), 28);
        // Heading rows are not clickable track rows.
        let first_track_row = app
            .detail_hit_rows
            .iter()
            .position(|row| row.is_some())
            .expect("clickable track rows");
        assert!(
            app.detail_hit_rows[..first_track_row]
                .iter()
                .all(|r| r.is_none())
        );
        finish(&mut app, base);
    }

    #[test]
    fn album_grid_and_detail_reserve_cells_for_loaded_covers() {
        let (mut app, base) = test_app("cover-slots");
        app.config.album_view = AlbumViewMode::Grid;
        app.kitty_active = true;
        app.library = Library::new(vec![
            track("1", "Artist A", "Record", "One", Some(1), Some(1)),
            track("2", "Artist B", "Other", "Two", Some(1), Some(1)),
        ]);
        app.filtered.dirty = true;
        app.view = View::Albums;
        app.prepare_lists();
        let _ = render(&mut app, 110, 32);
        let slot = app.album_grid_slots[0].clone();
        let width = slot.target.cell.px_width(slot.target.cols);
        let height = slot.target.cell.px_height(slot.target.rows);
        app.album_cover_images.insert(
            slot.target.clone(),
            crate::cover::CoverImage {
                cols: slot.target.cols,
                rows: slot.target.rows,
                pixel_width: width,
                pixel_height: height,
                rgb: vec![0; (width * height * 3) as usize],
            },
        );
        let frame = render(&mut app, 110, 32);
        for cy in slot.rect.top()..slot.rect.bottom() {
            for cx in slot.rect.left()..slot.rect.right() {
                let row = frame.lines().nth(cy as usize).unwrap();
                assert_eq!(row.chars().nth(cx as usize), Some(' '));
            }
        }
        let placed = app.take_post_draw_kitty().expect("grid placement");
        assert!(placed.contains("a=T"));

        // Opening the album uses a separate detail-header geometry and still
        // records a placeable cover slot.
        app.detail = Some(Detail::Album(slot.album_key.clone()));
        app.filtered.dirty = true;
        app.prepare_lists();
        let _ = render(&mut app, 110, 32);
        assert!(app.album_grid_slots.is_empty());
        let detail_slot = app.album_detail_slot.clone().expect("header cover slot");
        assert_ne!(detail_slot.target, slot.target);
        assert!(
            app.take_post_draw_kitty()
                .is_some_and(|seq| seq.contains("a=d")),
            "leaving the grid should delete its placement"
        );
        let dw = detail_slot.target.cell.px_width(detail_slot.target.cols);
        let dh = detail_slot.target.cell.px_height(detail_slot.target.rows);
        app.album_cover_images.insert(
            detail_slot.target.clone(),
            crate::cover::CoverImage {
                cols: detail_slot.target.cols,
                rows: detail_slot.target.rows,
                pixel_width: dw,
                pixel_height: dh,
                rgb: vec![0; (dw * dh * 3) as usize],
            },
        );
        let _ = render(&mut app, 110, 32);
        let placed = app.take_post_draw_kitty().expect("header placement");
        assert!(placed.contains("a=T"));
        finish(&mut app, base);
    }

    #[test]
    fn renders_track_columns_from_config() {
        let (mut app, base) = test_app("columns");
        app.library = Library::new(vec![
            track("1", "Artist A", "Record", "Song One", None, Some(1)),
            track("2", "Artist B", "Record Two", "Song Two", None, Some(2)),
        ]);
        app.filtered.dirty = true;
        app.view = View::Tracks;
        app.config.columns = ColumnMode::TitleOnly;
        app.prepare_lists();
        let frame = render(&mut app, 130, 30);
        assert!(frame.contains("Song One"));
        assert!(
            !frame.contains("ARTIST"),
            "title-only mode leaked artist column"
        );
        assert!(
            !frame.contains("ALBUM"),
            "title-only mode leaked album column"
        );

        app.config.columns = ColumnMode::Full;
        let frame = render(&mut app, 130, 30);
        assert!(frame.contains("ARTIST"));
        assert!(frame.contains("ALBUM"));
        assert!(frame.contains("Artist A"));
        finish(&mut app, base);
    }

    #[test]
    fn focus_switches_columns_and_keeps_visualizer_out_of_the_library() {
        let (mut app, base) = test_app("focus-size");
        app.config.visualizer_mode = VisualizerMode::Bars;
        app.visualizer_bands = vec![1.0; crate::visualizer::BAND_COUNT];
        assert!(!render(&mut app, 120, 32).contains("VISUALIZER"));
        app.focus_mode = true;
        app.config.keys.focus_mode = "z".into();
        for (w, h, split) in [
            (56, 14, false),
            (91, 24, false),
            (92, 18, false),
            (1800, 20, false),
            (120, 34, true),
        ] {
            let frame = render(&mut app, w, h);
            assert!(!frame.contains("Looking for lyrics"));
            let lyrics_y = frame.lines().position(|l| l.contains("LYRICS")).unwrap();
            assert_eq!(lyrics_y == 1, split);
            assert!(app.hits.list.is_none() && app.hits.tab_items.is_empty());
            if h >= 18 {
                assert!(frame.contains("█"));
                assert!(frame.contains("z / Esc"));
            }
        }
        finish(&mut app, base);
    }

    #[test]
    fn renders_focus_mode_with_lyrics_visualizer_and_playback_controls() {
        let (mut app, base) = test_app("focus");
        let tracks = vec![track(
            "1",
            "Artist A",
            "Record",
            "Focus Song",
            Some(1),
            Some(1),
        )];
        app.library = Library::new(tracks.clone());
        app.queue = tracks;
        app.current = Some(0);
        app.active = true;
        app.duration = 200.0;
        app.position = 42.0;
        app.focus_mode = true;
        app.config.visualizer_mode = VisualizerMode::Bars;
        app.visualizer_bands = vec![0.5; crate::visualizer::BAND_COUNT];
        app.lyrics = LyricsState::Found(Lyrics {
            track_id: "local:/m/1.flac".into(),
            lines: vec![
                LyricLine {
                    time: Some(0.0),
                    text: "First line".into(),
                },
                LyricLine {
                    time: Some(40.0),
                    text: "Second line".into(),
                },
            ],
            synced: true,
            source: LyricsSource::LocalLrc,
        });
        app.lyrics_track_id = Some("local:/m/1.flac".into());
        app.prepare_lists();

        let frame = render(&mut app, 124, 34);
        assert!(frame.contains("Focus Song"));
        assert!(frame.contains("Focus Mode"));
        assert!(frame.contains("LYRICS"));
        assert!(frame.contains("Second line"));
        assert!(frame.contains("exit focus"));
        assert!(app.hits.progress_bar.is_some());
        assert!(app.hits.play_button.is_some());
        assert!(app.hits.prev_button.is_some());
        assert!(app.hits.next_button.is_some());
        assert!(app.hits.volume_bar.is_some());
        assert!(app.hits.shuffle_button.is_some());
        assert!(app.hits.repeat_button.is_some());
        assert!(app.hits.mute_button.is_some());

        // Narrow terminals stack layout without panicking and still expose
        // seek/volume hit areas.
        app.hits = HitAreas::default();
        let frame = render(&mut app, 64, 20);
        assert!(frame.contains("Focus Song"));
        assert!(app.hits.progress_bar.is_some());
        assert!(app.hits.play_button.is_some());
        finish(&mut app, base);
    }

    #[test]
    fn wave_edge_uses_only_full_ink_and_backdrop_above_a_seamless_body() {
        let area = Rect::new(0, 0, 96, 8);
        let mut bands = vec![0.0; crate::visualizer::BAND_COUNT];
        bands[6] = 0.9;
        bands[17] = 0.8;
        let ink = Color::Rgb(200, 150, 255);
        let backdrop = Color::Rgb(30, 20, 10);
        let mut buf = Buffer::empty(area);
        for cell in &mut buf.content {
            cell.set_bg(backdrop);
        }
        draw_wave(&mut buf, area, &bands, |_| ink);
        assert!(
            buf.content.iter().all(|cell| {
                (cell.bg == backdrop || cell.bg == ink) && (cell.symbol() == " " || cell.fg == ink)
            }),
            "Wave must not paint a translucent halo on the silhouette"
        );
        assert!(
            buf.content
                .iter()
                .any(|cell| cell.symbol() == " " && cell.bg == ink),
            "filled body must not rely on equal adjacent block glyphs"
        );
    }

    #[test]
    fn focus_controls_are_visible_and_clickable_at_narrow_and_wide_widths() {
        let (mut app, base) = test_app("focus-controls");
        app.focus_mode = true;
        for width in [MIN_WIDTH, 64, 124] {
            app.repeat = crate::config::RepeatMode::Off;
            app.shuffle = false;
            app.muted = false;
            let buf = render_buffer(&mut app, width, 20);
            let targets = [
                app.hits.prev_button.expect("previous"),
                app.hits.play_button.expect("play"),
                app.hits.next_button.expect("next"),
                app.hits.shuffle_button.expect("shuffle"),
                app.hits.repeat_button.expect("repeat"),
                app.hits.mute_button.expect("mute"),
                app.hits.volume_bar.expect("volume"),
            ];
            assert!(targets.iter().all(|r| r.right() <= width && r.y < 20));
            assert!(targets.windows(2).all(|p| p[0].right() <= p[1].x));
            let label = |rect: Rect| {
                (rect.x..rect.right())
                    .map(|x| buf[(x, rect.y)].symbol())
                    .collect::<String>()
            };
            assert!(label(targets[3]).contains('⇄'));
            assert!(label(targets[4]).contains('↻'));
            assert_eq!(label(targets[5]).trim(), "mute");
            for rect in targets[3..6].iter().copied() {
                click(&mut app, rect.x + rect.width / 2, rect.y);
            }
            assert!(app.shuffle);
            assert_eq!(app.repeat, crate::config::RepeatMode::All);
            assert!(app.muted);
            let after = render(&mut app, width, 20);
            assert!(after.lines().last().unwrap().contains("muted"));
            assert_eq!(app.hits.mute_button, Some(targets[5]), "stable hitbox");
            let repeat = app.hits.repeat_button.unwrap();
            click(&mut app, repeat.x, repeat.y);
            assert_eq!(app.repeat, crate::config::RepeatMode::One);
        }
        finish(&mut app, base);
    }

    #[test]
    fn normal_footer_mute_is_plain_text_and_remains_clickable() {
        let (mut app, base) = test_app("normal-mute-label");
        app.muted = true;
        let buf = render_buffer(&mut app, 96, 22);
        let hit = app.hits.mute_button.unwrap();
        let label = (hit.x..hit.right())
            .map(|x| buf[(x, hit.y)].symbol())
            .collect::<String>();
        assert_eq!(label.trim(), "muted");
        click(&mut app, hit.x + 1, hit.y);
        assert!(!app.muted);
        let buf = render_buffer(&mut app, 96, 22);
        let next = app.hits.mute_button.unwrap();
        assert_eq!(hit, next);
        let label = (next.x..next.right())
            .map(|x| buf[(x, next.y)].symbol())
            .collect::<String>();
        assert_eq!(label.trim(), "mute");
        finish(&mut app, base);
    }

    #[test]
    fn wave_silence_only_paints_the_bottom_baseline() {
        let (mut app, base) = test_app("wave-silence");
        app.config.visualizer_mode = VisualizerMode::Wave;
        app.visualizer_bands = vec![0.0; crate::visualizer::BAND_COUNT];
        let area = Rect::new(0, 0, 96, 8);
        let mut buf = Buffer::empty(area);
        draw_visualizer(&mut buf, area, &app);
        for x in 0..area.width {
            assert_eq!(buf[(x, area.bottom() - 1)].symbol(), "▁");
            assert!((0..area.bottom() - 1).all(|y| buf[(x, y)].symbol() == " "));
        }
        finish(&mut app, base);
    }

    #[test]
    fn wave_fills_two_smooth_hills_above_the_baseline_when_two_bands_are_loud() {
        let mut bands = vec![0.0; crate::visualizer::BAND_COUNT];
        bands[6] = 0.9;
        bands[17] = 0.8;
        let area = Rect::new(0, 0, 96, 8);
        let mut buf = Buffer::empty(area);
        draw_wave(&mut buf, area, &bands, |_| Color::Rgb(255, 255, 255));
        // Treat solid background cells as the filled body and count the
        // actual fractional height of the crisp glyph at the edge.
        let levels: Vec<f32> = (0..area.width)
            .map(|x| {
                let mut filled = 0.0;
                let mut ended = false;
                for y in (0..area.bottom()).rev() {
                    let cell = &buf[(x, y)];
                    let glyph = cell.symbol().chars().next().unwrap();
                    let coverage = if cell.bg == Color::Rgb(255, 255, 255) {
                        1.0
                    } else {
                        " ▁▂▃▄▅▆▇"
                            .chars()
                            .position(|edge| edge == glyph)
                            .expect("no outlines or freestanding dots")
                            as f32
                            / 8.0
                    };
                    assert!(!ended || coverage == 0.0, "gap beneath hill at column {x}");
                    ended |= coverage == 0.0;
                    filled += coverage;
                }
                filled
            })
            .collect();
        assert!((levels[0] - 0.125).abs() < 0.02);
        assert!((levels[95] - 0.125).abs() < 0.02);
        assert!(levels.iter().all(|n| *n > 0.0), "unbroken baseline");
        assert!(levels[15..36].iter().filter(|n| **n >= 15.0 / 8.0).count() >= 9);
        assert!(levels[60..81].iter().filter(|n| **n >= 13.0 / 8.0).count() >= 9);
        assert!(levels[25] > levels[47] + 1.25);
        assert!(levels[70] > levels[47] + 1.25);
        assert!(levels.windows(2).all(|n| (n[0] - n[1]).abs() <= 0.65));
        assert!(
            levels.iter().any(|n| *n > 1.0 && n.fract() > 0.03),
            "sub-row edge"
        );
    }

    #[test]
    fn symbols_include_letters_and_digits() {
        let (mut app, base) = test_app("symbols-alphabet");
        app.config.visualizer_mode = VisualizerMode::Symbols;
        app.visualizer_bands = vec![1.0; crate::visualizer::BAND_COUNT];
        let area = Rect::new(0, 0, 50, 6);
        let mut buf = Buffer::empty(area);
        draw_visualizer(&mut buf, area, &app);
        assert!(
            buf.content
                .iter()
                .any(|c| c.symbol().bytes().any(|b| b.is_ascii_alphabetic()))
        );
        assert!(
            buf.content
                .iter()
                .any(|c| c.symbol().bytes().any(|b| b.is_ascii_digit()))
        );
        let mut again = Buffer::empty(area);
        draw_visualizer(&mut again, area, &app);
        assert_eq!(buf, again, "no random flicker on unrelated UI redraw");
        app.visualizer_symbol_phase += 1;
        draw_visualizer(&mut again, area, &app);
        let changed = buf
            .content
            .iter()
            .zip(&again.content)
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            (30..250).contains(&changed),
            "staggered animation: {changed}"
        );

        finish(&mut app, base);
    }

    #[test]
    fn symbols_visualizer_renders_theme_coloured_character_ramp() {
        let (mut app, base) = test_app("symbols");
        let tracks = vec![track(
            "1",
            "Artist A",
            "Record",
            "Focus Song",
            Some(1),
            Some(1),
        )];
        app.library = Library::new(tracks.clone());
        app.queue = tracks;
        app.current = Some(0);
        app.active = true;
        app.duration = 200.0;
        app.position = 42.0;
        app.focus_mode = true;
        // Varying bands so columns reach different heights and the ramp shows
        // several characters.
        app.visualizer_bands = (0..crate::visualizer::BAND_COUNT)
            .map(|i| (i as f64 / 3.0).sin().abs() as f32 * 0.8 + 0.1)
            .collect();

        // A drawn symbol in the actual visualizer uses the active theme gradient.
        app.config.visualizer_mode = VisualizerMode::Symbols;
        let backend = TestBackend::new(124, 34);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let area = compute_layout_with(buffer.area, app.layout_options())
            .focus_regions(VisualizerMode::Symbols)
            .visualizer
            .unwrap();
        assert!(
            (area.y..area.bottom()).any(|y| (area.x..area.right()).any(|x| {
                let c = &buffer[(x, y)];
                c.symbol() != " " && matches!(c.fg, Color::Rgb(r,g,b) if b>r && b>g)
            }))
        );
        // The same audio in Bars mode uses block glyphs instead, confirming
        // the two modes are visually distinct.
        app.config.visualizer_mode = VisualizerMode::Bars;
        let bars_frame = render(&mut app, 124, 34);
        assert!(
            bars_frame.contains("█"),
            "bars mode should use block glyphs"
        );

        app.config.visualizer_mode = VisualizerMode::Off;
        finish(&mut app, base);
    }
}
