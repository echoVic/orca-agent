//! Shared visual vocabulary for every TUI surface: one border, one selection
//! marker, one hint-line grammar, one transcript gutter. `ui.rs` composes
//! these instead of hand-rolling blocks and footers per dialog.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::display_text::truncate_to_display_width;
use crate::theme::Theme;

pub(crate) fn renderer_cell_width(text: &str) -> usize {
    text.graphemes(true)
        .map(|grapheme| {
            let mut chars = grapheme.chars();
            let first = chars.next();
            if first.is_some_and(|character| ('\u{ff61}'..='\u{ff9f}').contains(&character))
                && chars
                    .next()
                    .is_some_and(|character| matches!(character, '\u{ff9e}' | '\u{ff9f}'))
            {
                2
            } else {
                UnicodeWidthStr::width(grapheme)
            }
        })
        .sum()
}

pub(crate) fn relative_time(
    at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    match (now - at).num_seconds() {
        ..60 => "just now".into(),
        seconds @ 60..3600 => format!("{} min ago", seconds / 60),
        seconds @ 3600..86_400 => format!("{} h ago", seconds / 3600),
        seconds => format!("{} d ago", seconds / 86_400),
    }
}

pub(crate) fn truncate_renderer_width(text: &str, max_width: usize) -> String {
    if renderer_cell_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    let content_width = max_width.saturating_sub(1);
    let mut output = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let width = renderer_cell_width(grapheme);
        if used + width > content_width {
            break;
        }
        output.push_str(grapheme);
        used += width;
    }
    output.push('…');
    output
}

pub(crate) const BORDER: BorderType = BorderType::Rounded;
pub(crate) const MARK_SELECTED: &str = "›";
pub(crate) const MARK_IDLE: &str = " ";
/// Transcript gutter: one leading space, a one-cell glyph, two spaces.
pub(crate) const GUTTER_WIDTH: usize = 4;
pub(crate) const GUTTER_CONTINUATION: &str = "    ";
/// Opens the row that closes a collapsible message (`└ +N lines · ctrl+o to
/// expand`). The renderer draws it and the hit test looks for it, so both
/// read it from here.
pub(crate) const TAIL_ROW: &str = "    └ ";
const RULE: &str = "─";
pub(crate) const HINT_SEPARATOR: &str = " · ";

/// Rounded panel with a bold, accent-colored title and one cell of interior
/// padding on each side (border, space, content, space, border — matching
/// the mock's `box()` line builder). Every dialog and side panel goes
/// through here so titles, borders and padding never drift apart.
pub(crate) fn panel_block(theme: &Theme, title: &str, accent: Color) -> Block<'static> {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BORDER)
        .border_style(Style::default().fg(accent))
        .padding(Padding::horizontal(1));
    if !title.is_empty() {
        block = block.title(Span::styled(
            format!(" {title} "),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ));
    }
    let _ = theme;
    block
}

#[derive(Clone, Copy)]
pub(crate) enum ColumnSide {
    Left,
    Right,
}

pub(crate) fn column_block(theme: &Theme, side: ColumnSide, focused: bool) -> Block<'static> {
    let border = match side {
        ColumnSide::Left => Borders::LEFT,
        ColumnSide::Right => Borders::RIGHT,
    };
    let style = if focused {
        theme.accent_style()
    } else {
        theme.dim_style()
    };
    Block::default().borders(border).border_style(style)
}

/// Joins fields within each side and aligns the right side to the edge.
/// Optional right fields are dropped in increasing priority order.
/// Required fields that exceed the width are clipped with an ellipsis.
pub(crate) fn top_bar_line(
    theme: &Theme,
    left: Vec<Span<'static>>,
    mut right: Vec<(Span<'static>, Option<u8>)>,
    width: u16,
) -> Line<'static> {
    let width = usize::from(width);
    let left_width = top_bar_fields_width(left.iter());
    let gap = if left.is_empty() || right.is_empty() {
        0
    } else {
        2
    };
    while left_width + gap + top_bar_fields_width(right.iter().map(|(span, _)| span)) > width {
        let Some((index, _)) = right
            .iter()
            .enumerate()
            .filter_map(|(index, (_, priority))| priority.map(|priority| (index, priority)))
            .min_by_key(|(_, priority)| *priority)
        else {
            break;
        };
        right.remove(index);
    }

    let right = fit_top_bar_fields(
        theme,
        right.into_iter().map(|(span, _)| span).collect(),
        width,
    );
    let right_width = right
        .iter()
        .map(|span| renderer_cell_width(&span.content))
        .sum::<usize>();
    let mut spans = fit_top_bar_fields(theme, left, width.saturating_sub(right_width + gap));
    let painted_left = spans
        .iter()
        .map(|span| renderer_cell_width(&span.content))
        .sum::<usize>();
    if !right.is_empty() {
        spans.push(Span::raw(" ".repeat(width - painted_left - right_width)));
        spans.extend(right);
    }
    Line::from(spans)
}

fn top_bar_fields_width<'a, 'text: 'a>(
    fields: impl ExactSizeIterator<Item = &'a Span<'text>>,
) -> usize {
    let separators = fields.len().saturating_sub(1) * UnicodeWidthStr::width(HINT_SEPARATOR);
    separators
        + fields
            .map(|span| renderer_cell_width(&span.content))
            .sum::<usize>()
}

fn fit_top_bar_fields(
    theme: &Theme,
    fields: Vec<Span<'static>>,
    mut budget: usize,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let separator_width = UnicodeWidthStr::width(HINT_SEPARATOR);
    let mut fields = fields.into_iter().peekable();
    while let Some(field) = fields.next() {
        if budget == 0 {
            break;
        }
        if !spans.is_empty() {
            if budget <= separator_width {
                break;
            }
            spans.push(Span::styled(HINT_SEPARATOR, theme.muted_style()));
            budget -= separator_width;
        }
        let text = truncate_renderer_width(&field.content, budget);
        budget -= renderer_cell_width(&text);
        if fields.peek().is_some() && budget <= separator_width && !text.ends_with('…') {
            let text =
                truncate_renderer_width(&format!("{text}…"), renderer_cell_width(&text) + budget);
            spans.push(Span::styled(text, field.style));
            break;
        }
        spans.push(Span::styled(text, field.style));
    }
    spans
}

#[allow(dead_code)] // Used when Threads can preview another conversation.
pub(crate) fn preview_banner(theme: &Theme, text: &str, width: u16) -> Line<'static> {
    Line::styled(
        truncate_renderer_width(text, usize::from(width)),
        theme.accent_style(),
    )
}

#[allow(dead_code)] // Used by the console Usage tab.
pub(crate) fn usage_bar(theme: &Theme, fraction: f64, width: u16) -> Span<'static> {
    const BLOCKS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = (fraction.clamp(0.0, 1.0) * f64::from(width) * 8.0).round() as usize;
    let mut bar = "█".repeat(eighths / 8);
    bar.push_str(BLOCKS[eighths % 8]);
    Span::styled(bar, theme.accent_style())
}

#[allow(dead_code)] // Used by the Details column.
pub(crate) fn tab_strip(
    theme: &Theme,
    tabs: &[&str],
    active: usize,
    focused: bool,
) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, tab) in tabs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let style = if index == active {
            let active_style = if focused {
                theme.accent_style()
            } else {
                Style::default().fg(theme.text)
            };
            active_style.add_modifier(Modifier::UNDERLINED)
        } else {
            theme.muted_style()
        };
        spans.push(Span::styled((*tab).to_owned(), style));
    }
    Line::from(spans)
}

/// `↑↓ move · Enter confirm · Esc cancel`: keys in accent, verbs muted. Items
/// are dropped from the right until the line fits `width`.
pub(crate) fn hint_line(theme: &Theme, width: usize, items: &[(&str, &str)]) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0usize;
    for (index, (keys, action)) in items.iter().enumerate() {
        let separator = if index == 0 { "" } else { HINT_SEPARATOR };
        let item_width = UnicodeWidthStr::width(separator)
            + UnicodeWidthStr::width(*keys)
            + 1
            + UnicodeWidthStr::width(*action);
        if used + item_width > width {
            break;
        }
        used += item_width;
        if !separator.is_empty() {
            spans.push(Span::styled(separator.to_string(), theme.muted_style()));
        }
        spans.push(Span::styled((*keys).to_string(), theme.accent_style()));
        spans.push(Span::styled(format!(" {action}"), theme.muted_style()));
    }
    Line::from(spans)
}

/// `› 1  label   detail`. The selected row gets the selection background so
/// it still reads on 16-color and monochrome terminals.
pub(crate) fn option_line(
    theme: &Theme,
    selected: bool,
    key: &str,
    label: &str,
    label_width: usize,
    detail: &str,
    width: usize,
) -> Line<'static> {
    let marker = if selected { MARK_SELECTED } else { MARK_IDLE };
    let marker_style = if selected {
        theme.accent_style().add_modifier(Modifier::BOLD)
    } else {
        theme.muted_style()
    };
    let key_style = if selected {
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text)
    };
    let label_style = if selected {
        theme
            .selection_style()
            .fg(theme.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text)
    };
    let padding = label_width.saturating_sub(UnicodeWidthStr::width(label));
    let padded_label = format!("{label}{}", " ".repeat(padding));
    // An empty key (menus without numbers) collapses its column entirely.
    let key_cell = if key.is_empty() {
        String::new()
    } else {
        format!("{key}  ")
    };
    let used = UnicodeWidthStr::width(marker)
        + 1
        + UnicodeWidthStr::width(key_cell.as_str())
        + UnicodeWidthStr::width(padded_label.as_str())
        + 2;
    let detail = truncate_to_display_width(detail, width.saturating_sub(used));
    Line::from(vec![
        Span::styled(format!("{marker} "), marker_style),
        Span::styled(key_cell, key_style),
        Span::styled(padded_label, label_style),
        Span::styled(format!("  {detail}"), theme.muted_style()),
    ])
}

/// A horizontal rule the width of the area; accent when the surface owns the
/// keyboard, dim otherwise.
pub(crate) fn rule_line(theme: &Theme, width: u16, focused: bool) -> Line<'static> {
    let style = if focused {
        theme.accent_style()
    } else {
        theme.dim_style()
    };
    Line::from(Span::styled(RULE.repeat(usize::from(width)), style))
}

pub(crate) fn surface_rule(theme: &Theme, width: u16) -> Line<'static> {
    rule_line(theme, width, true)
}

pub(crate) fn surface_title_line(
    theme: &Theme,
    title: &str,
    tabs: &[&str],
    active_tab: usize,
    width: u16,
) -> Line<'static> {
    let width = usize::from(width);
    let title_style = theme.accent_style().add_modifier(Modifier::BOLD);
    let tab_width = tabs
        .iter()
        .map(|tab| UnicodeWidthStr::width(*tab) + 2)
        .sum::<usize>();
    if tabs.is_empty() {
        return Line::styled(truncate_to_display_width(title, width), title_style);
    }
    let active = active_tab.min(tabs.len() - 1);
    if UnicodeWidthStr::width(title) + tab_width > width {
        let counter = format!("{}/{}", active + 1, tabs.len());
        let title = truncate_to_display_width(title, width.saturating_sub(counter.len() + 2));
        let counter = if title.is_empty() {
            truncate_to_display_width(&counter, width)
        } else {
            format!("  {counter}")
        };
        return Line::from(vec![
            Span::styled(title, title_style),
            Span::styled(counter, theme.muted_style()),
        ]);
    }
    let mut spans = vec![Span::styled(title.to_owned(), title_style)];
    for (index, tab) in tabs.iter().enumerate() {
        spans.push(Span::raw("  "));
        let style = if index == active {
            Style::default()
                .fg(theme.text)
                .add_modifier(Modifier::UNDERLINED)
        } else {
            theme.muted_style()
        };
        spans.push(Span::styled((*tab).to_owned(), style));
    }
    Line::from(spans)
}

pub(crate) fn surface_title_with_note(
    theme: &Theme,
    title: &str,
    note: &str,
    width: u16,
) -> Line<'static> {
    let width = usize::from(width);
    let note = truncate_to_display_width(note, width.saturating_sub(2));
    let title = truncate_to_display_width(
        title,
        width.saturating_sub(2 + UnicodeWidthStr::width(note.as_str())),
    );
    let padding = width.saturating_sub(
        UnicodeWidthStr::width(title.as_str()) + UnicodeWidthStr::width(note.as_str()),
    );
    Line::from(vec![
        Span::styled(title, theme.accent_style().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(padding)),
        Span::styled(note, theme.muted_style()),
    ])
}

pub(crate) fn surface_tabs_with_note(
    theme: &Theme,
    title: &str,
    tabs: &[&str],
    active: usize,
    note: &str,
    width: u16,
) -> Line<'static> {
    let mut line = surface_title_line(theme, title, tabs, active, width);
    let padding = usize::from(width).saturating_sub(line.width() + UnicodeWidthStr::width(note));
    if padding >= 2 {
        line.spans.push(Span::raw(" ".repeat(padding)));
        line.spans
            .push(Span::styled(note.to_owned(), theme.muted_style()));
    }
    line
}

pub(crate) fn search_line(
    theme: &Theme,
    query: &str,
    placeholder: &str,
    cursor: usize,
    focused: bool,
    width: u16,
) -> Line<'static> {
    search_line_with_cursor(theme, query, placeholder, cursor, focused, width).0
}

pub(crate) fn search_line_with_cursor(
    theme: &Theme,
    query: &str,
    placeholder: &str,
    cursor: usize,
    focused: bool,
    width: u16,
) -> (Line<'static>, Option<u16>) {
    const SEARCH_PREFIX: &str = "⌕ ";
    let width = usize::from(width);
    let available = width.saturating_sub(UnicodeWidthStr::width(SEARCH_PREFIX));
    let prefix_style = if focused {
        theme.accent_style()
    } else {
        theme.muted_style()
    };
    let mut spans = vec![Span::styled(
        truncate_to_display_width(SEARCH_PREFIX, width),
        prefix_style,
    )];
    if query.is_empty() || !focused || available == 0 {
        let (text, style) = if query.is_empty() {
            (placeholder, theme.muted_style())
        } else {
            (query, Style::default().fg(theme.text))
        };
        let visible = truncate_to_display_width(text, available);
        let cursor = (focused && query.is_empty()).then_some(UnicodeWidthStr::width(SEARCH_PREFIX));
        spans.push(Span::styled(visible, style));
        return (
            Line::from(spans),
            cursor.and_then(|cursor| u16::try_from(cursor).ok()),
        );
    }

    let style = Style::default().fg(theme.text);
    let mut graphemes = query.grapheme_indices(true);
    let (offset, at_cursor) = graphemes
        .find(|(offset, grapheme)| offset + grapheme.len() > cursor)
        .unwrap_or((query.len(), " "));
    let before = &query[..offset];
    let cursor_width = renderer_cell_width(at_cursor).max(1).min(available);
    let before_budget = available - cursor_width;
    let mut start = before.len();
    let mut used = 0;
    for (index, grapheme) in before.grapheme_indices(true).rev() {
        used += UnicodeWidthStr::width(grapheme);
        if used > before_budget {
            break;
        }
        start = index;
    }
    let before = &before[start..];
    let after_budget = before_budget.saturating_sub(UnicodeWidthStr::width(before));
    let after = query.get(offset + at_cursor.len()..).unwrap_or_default();
    spans.push(Span::styled(before.to_owned(), style));
    let cursor_text = if renderer_cell_width(at_cursor) == 0 {
        " ".to_owned()
    } else {
        truncate_renderer_width(at_cursor, cursor_width)
    };
    spans.push(Span::styled(
        cursor_text,
        theme
            .selection_style()
            .fg(theme.text)
            .add_modifier(Modifier::UNDERLINED),
    ));
    spans.push(Span::styled(
        truncate_to_display_width(after, after_budget),
        style,
    ));
    let cursor_x = UnicodeWidthStr::width(SEARCH_PREFIX) + UnicodeWidthStr::width(before);
    (Line::from(spans), u16::try_from(cursor_x).ok())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MetaField {
    pub text: String,
    pub priority: u8,
}

pub(crate) fn item_lines(
    theme: &Theme,
    selected: bool,
    marker: Option<Span<'static>>,
    title: &str,
    meta: &[MetaField],
    width: u16,
) -> [Line<'static>; 2] {
    let width = usize::from(width);
    let (selected_marker, title_style) = if selected {
        (
            MARK_SELECTED,
            theme.accent_style().add_modifier(Modifier::BOLD),
        )
    } else {
        (MARK_IDLE, Style::default().fg(theme.text))
    };
    let mut spans = vec![Span::styled(
        truncate_to_display_width(&format!("{selected_marker} "), width),
        title_style,
    )];
    let mut remaining = width.saturating_sub(2);
    if let Some(marker) = marker.filter(|marker| marker.width() < remaining) {
        remaining -= marker.width() + 1;
        spans.push(marker);
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(
        truncate_renderer_width(title, remaining),
        title_style,
    ));

    let mut fields: Vec<&MetaField> = meta.iter().filter(|field| !field.text.is_empty()).collect();
    let mut meta_width = fields
        .iter()
        .map(|field| UnicodeWidthStr::width(field.text.as_str()))
        .sum::<usize>()
        + fields.len().saturating_sub(1) * UnicodeWidthStr::width(HINT_SEPARATOR);
    let meta_budget = width.saturating_sub(2);
    while fields.len() > 1 && meta_width > meta_budget {
        let (index, field) = fields
            .iter()
            .enumerate()
            .rev()
            .min_by_key(|(_, field)| field.priority)
            .unwrap();
        meta_width -=
            UnicodeWidthStr::width(field.text.as_str()) + UnicodeWidthStr::width(HINT_SEPARATOR);
        fields.remove(index);
    }
    let meta_text = fields
        .iter()
        .map(|field| field.text.as_str())
        .collect::<Vec<_>>()
        .join(HINT_SEPARATOR);
    let metadata = if meta_text.is_empty() || meta_budget == 0 {
        Line::default()
    } else {
        Line::styled(
            format!("  {}", truncate_to_display_width(&meta_text, meta_budget)),
            theme.muted_style(),
        )
    };
    [Line::from(spans), metadata]
}

pub(crate) fn highlight_item_matches(theme: &Theme, title: &mut Line<'static>, indices: &[u32]) {
    if indices.is_empty() {
        return;
    }
    let Some(label) = title.spans.pop() else {
        return;
    };
    let mut index = 0;
    for grapheme in label.content.graphemes(true) {
        let end = index + grapheme.chars().count() as u32;
        let matched = indices
            .get(indices.partition_point(|matched| *matched < index))
            .is_some_and(|matched| *matched < end);
        let style = if matched && grapheme != "…" {
            label.style.fg(theme.warning).add_modifier(Modifier::BOLD)
        } else {
            label.style
        };
        title.spans.push(Span::styled(grapheme.to_owned(), style));
        index = end;
    }
}

pub(crate) fn surface_item_marker(style: Style) -> Span<'static> {
    Span::styled("●", style)
}

pub(crate) fn group_line(theme: &Theme, title: &str) -> Line<'static> {
    Line::styled(title.to_owned(), theme.muted_style())
}

pub(crate) fn hint_sentences(theme: &Theme, width: u16, sentences: &[&str]) -> Vec<Line<'static>> {
    let style = theme.muted_style().add_modifier(Modifier::ITALIC);
    wrap_hint_sentences(width, sentences)
        .into_iter()
        .map(|line| Line::styled(line, style))
        .collect()
}

pub(crate) fn final_hint_fits(width: u16, hints: &[String], hint: &str) -> bool {
    let sentences: Vec<_> = hints.iter().map(String::as_str).collect();
    wrap_hint_sentences(width, &sentences)
        .last()
        .is_some_and(|last| {
            UnicodeWidthStr::width(last.as_str())
                + UnicodeWidthStr::width(HINT_SEPARATOR)
                + UnicodeWidthStr::width(hint)
                <= usize::from(width)
        })
}

pub(crate) fn wrap_hint_sentences(width: u16, sentences: &[&str]) -> Vec<String> {
    let width = usize::from(width);
    let mut lines = Vec::new();
    let mut line = String::new();
    for sentence in sentences
        .iter()
        .copied()
        .filter(|sentence| !sentence.is_empty() && width != 0)
    {
        let sentence = truncate_to_display_width(sentence, width);
        if !line.is_empty() {
            if UnicodeWidthStr::width(line.as_str())
                + UnicodeWidthStr::width(HINT_SEPARATOR)
                + UnicodeWidthStr::width(sentence.as_str())
                > width
            {
                lines.push(std::mem::take(&mut line));
            } else {
                line.push_str(HINT_SEPARATOR);
            }
        }
        line.push_str(&sentence);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Role gutter for transcript rows: `" ›  "`, `" ●  "`, always four cells.
pub(crate) fn gutter(theme: &Theme, glyph: &str, color: Color) -> Span<'static> {
    let _ = theme;
    Span::styled(format!(" {glyph}  "), Style::default().fg(color))
}

/// A centered rectangle sized to `content_rows` plus the two border rows,
/// clamped to `max_height` and to `area` (with a two-cell margin).
pub(crate) fn dialog_rect(area: Rect, width: u16, content_rows: u16, max_height: u16) -> Rect {
    let width = width.min(area.width.saturating_sub(4)).max(1);
    let height = content_rows
        .saturating_add(2)
        .min(max_height)
        .min(area.height.saturating_sub(2))
        .max(1);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use orca_core::config::ThemeName;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;

    use super::*;
    use crate::theme::Theme;

    fn theme() -> Theme {
        Theme::named(ThemeName::Dark)
    }

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn usage_bar_uses_eighth_blocks() {
        for (fraction, width, expected) in [
            (0.5, 8, "████"),
            (0.06, 8, "▌"),
            (0.0, 8, ""),
            (1.5, 2, "██"),
            (1.0, 0, ""),
        ] {
            assert_eq!(usage_bar(&theme(), fraction, width).content, expected);
        }
    }

    #[test]
    fn column_block_is_accented_only_when_focused() {
        use ratatui::{buffer::Buffer, widgets::Widget};

        for (side, column) in [(ColumnSide::Left, 0), (ColumnSide::Right, 3)] {
            let area = Rect::new(0, 0, 4, 2);
            for (focused, style) in [(false, theme().dim_style()), (true, theme().accent_style())] {
                let mut buffer = Buffer::empty(area);
                column_block(&theme(), side, focused).render(area, &mut buffer);
                let border = &buffer[(column, 0)];
                assert_eq!(border.symbol(), "│");
                assert_eq!(border.style().fg, style.fg);
                assert_eq!(border.style().add_modifier, style.add_modifier);
                assert_eq!(buffer[(3 - column, 0)].symbol(), " ");
            }
        }
    }

    #[test]
    fn top_bar_fits_when_a_truncated_field_leaves_no_room_for_the_next_separator() {
        let line = top_bar_line(
            &theme(),
            vec![
                Span::raw("a".repeat(24)),
                Span::raw(format!("{}…", "b".repeat(23))),
                Span::raw("third"),
            ],
            vec![],
            52,
        );
        assert_eq!(
            text(&line),
            format!("{}{HINT_SEPARATOR}{}…", "a".repeat(24), "b".repeat(23))
        );
    }

    #[test]
    fn top_bar_drops_right_fields_before_overflowing() {
        let render = |width| {
            top_bar_line(
                &theme(),
                vec![Span::raw("项目"), Span::raw("main")],
                [
                    ("Idle", None),
                    ("flash", Some(1)),
                    ("cache 81%", Some(2)),
                    ("Off-peak · half price", None),
                ]
                .into_iter()
                .map(|(text, priority)| (Span::raw(text), priority))
                .collect(),
                width,
            )
        };
        let wide = render(64);
        assert_eq!(wide.width(), 64);
        assert!(text(&wide).starts_with("项目 · main"));
        assert!(text(&wide).ends_with("Idle · flash · cache 81% · Off-peak · half price"));
        let narrow = render(54);
        assert_eq!(narrow.width(), 54);
        assert!(text(&narrow).ends_with("Idle · cache 81% · Off-peak · half price"));
        let tight = render(28);
        assert_eq!(text(&tight), "Idle · Off-peak · half price");
        assert!(text(&render(20)).ends_with('…'));
        assert_eq!(text(&render(5)), "Idle…");
    }

    #[test]
    fn tab_strip_marks_the_active_tab() {
        let focused = tab_strip(&theme(), &["Review", "Plan", "Usage"], 1, true);
        let inactive = tab_strip(&theme(), &["Review", "Plan", "Usage"], 1, false);
        assert_eq!(text(&focused), "Review  Plan  Usage");
        for line in [&focused, &inactive] {
            for span in line
                .spans
                .iter()
                .filter(|span| !span.content.trim().is_empty())
            {
                assert_eq!(
                    span.style.add_modifier.contains(Modifier::UNDERLINED),
                    span.content == "Plan"
                );
            }
        }
        assert_eq!(focused.spans[2].style.fg, Some(theme().border));
        assert_eq!(inactive.spans[2].style.fg, Some(theme().text));
    }

    #[test]
    fn preview_banner_truncates_by_display_width() {
        let line = preview_banner(&theme(), "Preview · 打开会话", 13);
        assert!(line.width() <= 13);
        assert!(text(&line).ends_with('…'));
    }

    #[test]
    fn hint_line_keeps_key_action_pairs_and_drops_from_the_right_when_narrow() {
        let items = [("↑↓", "move"), ("Enter", "confirm"), ("Esc", "cancel")];
        let wide = hint_line(&theme(), 80, &items);
        assert_eq!(text(&wide), "↑↓ move · Enter confirm · Esc cancel");
        let narrow = hint_line(&theme(), 24, &items);
        assert_eq!(text(&narrow), "↑↓ move · Enter confirm");
        assert_eq!(wide.spans[0].style.fg, Some(theme().border));
        assert_eq!(wide.spans[1].style.fg, Some(theme().muted));
    }

    #[test]
    fn option_line_marks_selection_with_background_and_pads_labels() {
        let selected = option_line(&theme(), true, "1", "Allow once", 12, "run it now", 60);
        assert_eq!(text(&selected), "› 1  Allow once    run it now");
        assert_eq!(selected.spans[2].style.bg, Some(theme().selection_bg));
        assert!(
            selected.spans[2]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        let idle = option_line(&theme(), false, "2", "Deny", 12, "stop", 60);
        assert_eq!(text(&idle), "  2  Deny          stop");
        assert_eq!(idle.spans[2].style.bg, None);
    }

    #[test]
    fn option_line_without_a_key_collapses_the_key_column() {
        let line = option_line(&theme(), false, "", "/new", 8, "Start", 40);
        assert_eq!(text(&line), "  /new      Start");
    }

    #[test]
    fn option_line_truncates_detail_to_width() {
        let line = option_line(
            &theme(),
            false,
            "1",
            "Allow",
            5,
            "a very long explanation",
            24,
        );
        assert_eq!(text(&line), "  1  Allow  a very long…");
    }

    #[test]
    fn rule_line_spans_the_width_and_dims_when_unfocused() {
        let focused = rule_line(&theme(), 10, true);
        assert_eq!(text(&focused), "──────────");
        assert_eq!(focused.spans[0].style.fg, Some(theme().border));
        let unfocused = rule_line(&theme(), 4, false);
        assert!(
            unfocused.spans[0]
                .style
                .add_modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn gutter_is_four_cells_wide() {
        let span = gutter(&theme(), "›", theme().user);
        assert_eq!(span.content.as_ref(), " ›  ");
    }

    #[test]
    fn dialog_rect_fits_content_and_stays_inside_area() {
        let area = Rect::new(0, 5, 100, 40);
        let rect = dialog_rect(area, 72, 6, 20);
        assert_eq!((rect.width, rect.height), (72, 8));
        assert_eq!(rect.x, 14);
        assert_eq!(rect.y, 5 + (40 - 8) / 2);
        let clamped = dialog_rect(Rect::new(0, 0, 30, 10), 72, 30, 20);
        assert_eq!((clamped.width, clamped.height), (26, 8));
    }
    #[test]
    fn item_lines_drop_low_priority_meta_before_truncating() {
        let meta = [
            MetaField {
                text: "Today".into(),
                priority: 3,
            },
            MetaField {
                text: "branch: feature/surfaces".into(),
                priority: 2,
            },
            MetaField {
                text: "Size: 52 KB".into(),
                priority: 1,
            },
        ];
        let [_, metadata] = item_lines(&theme(), false, None, "A session", &meta, 40);
        assert!(metadata.width() <= 40);
        assert_eq!(
            text(&metadata).trim_start(),
            "Today · branch: feature/surfaces"
        );
    }

    #[test]
    fn item_lines_truncate_cjk_titles_by_display_width() {
        let [title, _] = item_lines(
            &theme(),
            true,
            None,
            "修复登录页面在窄屏下的布局问题和一些别的事情",
            &[],
            20,
        );
        assert!(title.width() <= 20);
        assert!(text(&title).starts_with(MARK_SELECTED));
        assert!(text(&title).ends_with('…'));
    }

    #[test]
    fn item_lines_truncate_halfwidth_katakana_using_terminal_cells() {
        let [title, _] = item_lines(&theme(), false, None, "ｶﾞX", &[], 4);
        assert!(title.to_string().ends_with('…'), "{title:?}");
    }

    #[test]
    fn zero_width_search_cursor_has_a_visible_cell() {
        let line = search_line(&theme(), "\u{200b}", "Search", 0, true, 5);
        assert!(line.to_string().contains(' '), "{line:?}");
        assert!(
            line.spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
        );
    }

    #[test]
    fn hint_sentences_wrap_between_sentences_not_inside_them() {
        let hints = hint_sentences(
            &theme(),
            29,
            &["Enter to resume", "Ctrl+F to fork", "Esc to close"],
        );
        assert_eq!(
            hints.iter().map(text).collect::<Vec<_>>(),
            ["Enter to resume", "Ctrl+F to fork · Esc to close"]
        );
        assert!(hints[0].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn surface_title_line_collapses_tabs_that_do_not_fit() {
        let tabs = ["Servers", "Tools", "Prompts"];
        let wide = surface_title_line(&theme(), "MCP", &tabs, 1, 80);
        assert!(text(&wide).contains("Servers"));
        assert!(wide.spans.iter().any(|span| span.content == "Tools"
            && span.style.add_modifier.contains(Modifier::UNDERLINED)));
        let narrow = surface_title_line(&theme(), "MCP", &tabs, 1, 10);
        assert_eq!(text(&narrow), "MCP  2/3");
    }

    #[test]
    fn surface_search_and_group_tokens_fit_and_use_the_theme() {
        assert_eq!(surface_rule(&theme(), 10).width(), 10);
        assert_eq!(text(&group_line(&theme(), "Sessions")), "Sessions");
        assert_eq!(
            text(&search_line(&theme(), "", "Search sessions", 0, true, 40)),
            "⌕ Search sessions"
        );
        let query = "一二三四五";
        let focused = search_line(&theme(), query, "", query.len(), true, 8);
        assert!(focused.width() <= 8);
        assert!(text(&focused).ends_with("五 "));
    }
}

pub(crate) const TREE_EXPANDED: &str = "▾ ";
pub(crate) const TREE_COLLAPSED: &str = "▸ ";
