//! Terminal width detection and width-fitting helpers shared by the shell and
//! the non-shell table renderers (`voyager exec` and `voyager errors`).

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

/// Width of the attached terminal, falling back to `COLUMNS` and then 80.
pub(crate) fn terminal_width() -> usize {
    let detected = terminal_size::terminal_size().map(|(columns, _)| usize::from(columns.0));
    let columns_env = std::env::var("COLUMNS").ok();
    resolve_terminal_width(detected, columns_env.as_deref())
}

pub(crate) fn resolve_terminal_width(detected: Option<usize>, columns_env: Option<&str>) -> usize {
    detected
        .filter(|columns| *columns > 0)
        .or_else(|| {
            columns_env
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|columns| *columns > 0)
        })
        .unwrap_or(80)
        .max(5)
}

pub(crate) fn display_width(text: &str) -> usize {
    text.width()
}

pub(crate) fn expand_tabs(text: &str) -> String {
    const TAB_WIDTH: usize = 4;
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = TAB_WIDTH - (column % TAB_WIDTH);
            out.push_str(&" ".repeat(spaces));
            column += spaces;
        } else {
            out.push(ch);
            column += ch.width().unwrap_or(0);
        }
    }
    out
}

pub(crate) fn pad_right(text: &str, width: usize) -> String {
    let current = display_width(text);
    if current >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - current))
    }
}

#[cfg(feature = "shell")]
pub(crate) fn pad_left(text: &str, width: usize) -> String {
    let current = display_width(text);
    if current >= width {
        text.to_string()
    } else {
        format!("{}{text}", " ".repeat(width - current))
    }
}

pub(crate) fn truncate_with_ellipsis(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let target = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > target {
            break;
        }
        out.push(ch);
        used += char_width;
    }
    out.push('…');
    out
}

pub(crate) fn fit_widths(natural: &[usize], available: usize) -> Vec<usize> {
    let count = natural.len();
    if count == 0 {
        return Vec::new();
    }
    let minimum = 1usize;
    if available <= count * minimum {
        return vec![minimum; count];
    }
    let max_natural = natural
        .iter()
        .copied()
        .max()
        .unwrap_or(minimum)
        .max(minimum);
    let mut low = minimum;
    let mut high = max_natural;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let total: usize = natural.iter().map(|width| (*width).min(mid)).sum();
        if total <= available {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut widths = natural
        .iter()
        .map(|width| (*width).min(low).max(minimum))
        .collect::<Vec<_>>();
    let mut remaining = available.saturating_sub(widths.iter().sum::<usize>());
    for index in 0..count {
        if remaining == 0 {
            break;
        }
        if widths[index] < natural[index].max(minimum) {
            widths[index] += 1;
            remaining -= 1;
        }
    }
    widths
}

/// Fits a border-and-padding table (`│ cell │`, one column per three extra
/// characters plus the final border) to `width`, dropping columns from the
/// right when even one-cell columns do not fit. Returns the fitted column
/// widths and how many columns were dropped.
pub(crate) fn fit_table_columns(natural: &[usize], width: usize) -> (Vec<usize>, usize) {
    let total = natural.len();
    if total == 0 {
        return (Vec::new(), 0);
    }
    let mut column_count = total;
    while column_count > 1 && width <= column_count * 4 {
        column_count -= 1;
    }
    let dropped = total - column_count;
    let available = width.saturating_sub(column_count * 3 + 1);
    (fit_widths(&natural[..column_count], available), dropped)
}
