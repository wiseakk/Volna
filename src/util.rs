use std::path::{Path, PathBuf};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Formats seconds as `m:ss` (or `h:mm:ss` for long tracks).
pub fn format_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Formats a total duration compactly, e.g. `2h 14m` or `48:12`.
pub fn format_total(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    if total >= 3600 {
        let (h, m) = (total / 3600, (total % 3600) / 60);
        format!("{h}h {m:02}m")
    } else {
        format!("{}:{:02}", total / 60, total % 60)
    }
}

/// Number of terminal cells a string occupies.
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncates a string to at most `max` terminal cells, appending an ellipsis
/// when shortened. Wide characters are never split.
pub fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(s) <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let budget = max - 1;
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            continue;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Truncates from the left, preserving the tail of the string (useful for
/// long file paths).
pub fn truncate_left(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(s) <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let budget = max - 1;
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<char> = Vec::new();
    let mut used = 0;
    for &ch in chars.iter().rev() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.reverse();
    format!("…{}", out.into_iter().collect::<String>())
}

/// Pads a string on the right to `width` terminal cells.
pub fn pad_right(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        return truncate(s, width);
    }
    format!("{s}{}", " ".repeat(width - w))
}

/// Pads a string on the left to `width` terminal cells.
pub fn pad_left(s: &str, width: usize) -> String {
    let w = display_width(s);
    if w >= width {
        return truncate(s, width);
    }
    format!("{}{s}", " ".repeat(width - w))
}

/// Wraps text into at most `max_lines` lines of `width` cells. The last line
/// gets an ellipsis if the text did not fit. Words are not broken unless a
/// single word is wider than the line.
pub fn wrap_text(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        let mut current_w = 0usize;
        for word in paragraph.split_whitespace() {
            let ww = display_width(word);
            if !current.is_empty() && current_w + 1 + ww > width {
                lines.push(std::mem::take(&mut current));
                current_w = 0;
            }
            if current.is_empty() {
                if ww <= width {
                    current.push_str(word);
                    current_w = ww;
                } else {
                    // Break a too-long word across cells.
                    let mut rest = word;
                    while display_width(rest) > width {
                        let chunk = take_width(rest, width);
                        let len = chunk.len();
                        lines.push(chunk);
                        rest = &rest[len..];
                    }
                    current.push_str(rest);
                    current_w = display_width(rest);
                }
            } else {
                current.push(' ');
                current.push_str(word);
                current_w += 1 + ww;
            }
        }
        lines.push(current);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last() {
            let ell = format!("{last}…");
            lines[max_lines - 1] = truncate(&ell, width);
        }
    }
    lines
}

fn take_width(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Replaces the home directory prefix with `~` for display and compact config.
pub fn compress_home(path: &Path) -> String {
    if let Some(home) = home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        if rest.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

pub fn home_dir() -> Option<PathBuf> {
    // Windows always sets USERPROFILE; HOME only appears in shells that set
    // it (Git Bash, MSYS), so prefer the native variable there.
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

pub fn spinner_frame(frame: usize) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[frame % FRAMES.len()]
}

/// Small animated equalizer glyphs used for the playing track indicator.
pub fn equalizer(frame: usize) -> &'static str {
    const FRAMES: [&str; 4] = ["▂▅", "▅▇", "▇▃", "▃▆"];
    FRAMES[frame % FRAMES.len()]
}

/// Interpolates between two RGB colors.
pub fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(59.6), "1:00");
        assert_eq!(format_time(125.0), "2:05");
        assert_eq!(format_time(3661.0), "1:01:01");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(-5.0), "0:00");
        assert_eq!(format_total(3725.0), "1h 02m");
        assert_eq!(format_total(125.0), "2:05");
    }

    #[test]
    fn truncation_respects_width_and_ellipsis() {
        assert_eq!(truncate("Hello world", 20), "Hello world");
        assert_eq!(truncate("Hello world", 5), "Hell…");
        assert_eq!(truncate("Hello", 1), "…");
        assert_eq!(truncate("", 0), "");
        // Cyrillic is single-width.
        assert_eq!(display_width("Волна"), 5);
        assert_eq!(truncate("Волна света", 8), "Волна с…");
    }

    #[test]
    fn truncate_left_keeps_tail() {
        assert_eq!(
            truncate_left("/home/user/music/song.flac", 10),
            "…song.flac"
        );
        assert_eq!(truncate_left("short", 10), "short");
    }

    #[test]
    fn wrapping_limits_lines() {
        let lines = wrap_text("one two three four five", 9, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| display_width(l) <= 9));
        assert!(lines[1].ends_with('…'));
        let lines = wrap_text("tiny", 10, 3);
        assert_eq!(lines, vec!["tiny"]);
    }

    #[test]
    fn pad_helpers() {
        assert_eq!(pad_right("ab", 4), "ab  ");
        assert_eq!(pad_left("42", 4), "  42");
        assert_eq!(display_width(&pad_right("Волна", 8)), 8);
    }
}
