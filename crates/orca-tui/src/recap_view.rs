//! The session recap in the activity strip. The full text uses a collapsible transcript message.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::chrome::hint_line;
use crate::display_text::{truncate_to_display_width, wrap_to_display_width};
use crate::theme::Theme;
use crate::types::RecapState;

const STRIP_ROWS: usize = 3;
const GLYPH: &str = "↳";
const LABEL: &str = "Recap";
/// ` ↳ Recap  `: the first row's label; later rows hang under its text.
const INDENT: usize = 10;
/// Below this many columns of text a recap reads as noise, so it is dropped.
const MIN_TEXT_WIDTH: usize = 12;
const HINT_SEPARATOR: &str = " · ";
pub(crate) const TRANSCRIPT_HEADER: &str = "Recap\n";

/// The strip's rows for `width` columns: at most three, never more than
/// `max_rows`, and none when the terminal is too narrow for them to read.
pub(crate) fn strip_lines(
    state: &RecapState,
    width: u16,
    max_rows: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let max_rows = max_rows.min(STRIP_ROWS);
    // One column stays free on the right, like the rest of the activity area.
    let text_width = usize::from(width).saturating_sub(INDENT + 1);
    if max_rows == 0 || text_width < MIN_TEXT_WIDTH {
        return Vec::new();
    }
    let (text, style, hint) = match state {
        RecapState::Hidden => return Vec::new(),
        RecapState::Requested | RecapState::Pending { .. } => (
            "summarizing this conversation…".to_string(),
            theme.muted_style(),
            None,
        ),
        RecapState::Ready {
            text,
            transcript_index,
            ..
        } => (
            text.clone(),
            Style::default().fg(theme.text),
            transcript_index.is_none().then_some(("/recap", "view")),
        ),
        RecapState::Failed { message, .. } => (
            format!("couldn't summarize: {message}"),
            Style::default().fg(theme.warning),
            Some(("/recap", "retry")),
        ),
        RecapState::Notice(message) => (message.clone(), theme.muted_style(), None),
    };
    let always_hint = matches!(state, RecapState::Failed { .. });

    let mut rows = wrap_to_display_width(&text, text_width);
    let overflow = rows.len() > max_rows;
    rows.truncate(max_rows);
    let hint_width = |(key, verb): (&str, &str)| {
        UnicodeWidthStr::width(HINT_SEPARATOR)
            + UnicodeWidthStr::width(key)
            + 1
            + UnicodeWidthStr::width(verb)
    };
    // The hint needs a few columns of text beside it to read as a hint.
    let hint = hint
        .filter(|_| overflow || always_hint)
        .filter(|&hint| hint_width(hint) + 8 <= text_width);
    let hint_width = hint.map_or(0, hint_width);
    let room = text_width.saturating_sub(hint_width);
    let last_fits = rows
        .last()
        .is_some_and(|last| UnicodeWidthStr::width(last.as_str()) <= room);
    let mut hint_row = None;
    if !overflow && !last_fits && hint.is_some() && rows.len() < max_rows {
        hint_row = Some(rows.len());
        rows.push(String::new());
    } else if (overflow || !last_fits)
        && let Some(last) = rows.last_mut()
    {
        *last = truncate_to_display_width(&format!("{last}…"), room);
    }

    let last_row = rows.len().saturating_sub(1);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let mut spans = if index == 0 {
                vec![
                    Span::raw(" "),
                    Span::styled(format!("{GLYPH} {LABEL}"), theme.accent_style()),
                    Span::raw("  "),
                ]
            } else {
                vec![Span::raw(" ".repeat(INDENT))]
            };
            if !row.is_empty() {
                spans.push(Span::styled(row, style));
            }
            if index == last_row
                && let Some((key, verb)) = hint
            {
                // A hint alone on its row starts at the text column.
                if hint_row != Some(index) {
                    spans.push(Span::styled(HINT_SEPARATOR, theme.muted_style()));
                }
                spans.extend(hint_line(theme, hint_width, &[(key, verb)]).spans);
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::SessionAttachmentId;
    use orca_core::config::ThemeName;

    fn theme() -> Theme {
        Theme::named(ThemeName::Dark)
    }

    fn ready(text: &str) -> RecapState {
        let cursor = crate::surface_projection::test_surface_cursor(1);
        RecapState::Ready {
            attachment: SessionAttachmentId::new(1),
            source: orca_runtime::recap::RecapSourceFence {
                marker: orca_runtime::recap::RecapContentMarker {
                    thread_id: cursor.thread_id.clone(),
                    incarnation: cursor.incarnation.clone(),
                    completed_user_operations: 3,
                    evidence_digest: orca_runtime::surface::Sha256Digest::digest("view-test"),
                },
                cursor,
            },
            text: text.to_string(),
            usage: orca_runtime::recap::RecapUsage::Cached,
            transcript_index: None,
        }
    }

    fn failed(message: &str) -> RecapState {
        let RecapState::Ready {
            attachment, source, ..
        } = ready("")
        else {
            unreachable!()
        };
        RecapState::Failed {
            attachment,
            source,
            message: message.to_string(),
        }
    }

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    const LONG: &str = "已完成 TUI 视觉统一并接入鲸鱼欢迎页 👨‍👩‍👧‍👦；仍有 1 个 PR 待合并 \
        https://example.com/a/very/long/path/that/does/not/break/anywhere/naturally \
        and the release notes still need a pass before tagging.";

    #[test]
    fn strip_rows_fit_the_width_in_every_state() {
        let states = [
            ready(LONG),
            ready("done"),
            failed(LONG),
            RecapState::Requested,
            RecapState::Notice("available once the current turn finishes".to_string()),
        ];
        for state in &states {
            for width in 0..=100 {
                for max_rows in 0..=4 {
                    let lines = strip_lines(state, width, max_rows, &theme());
                    assert!(lines.len() <= max_rows.min(STRIP_ROWS), "{state:?} {width}");
                    for line in &lines {
                        assert!(
                            line.width() < usize::from(width),
                            "{width} cols: {:?}",
                            text(line)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_recap_that_fits_shows_whole_and_one_that_does_not_points_at_the_full_text() {
        let short = strip_lines(&ready("Fixed the relay drain."), 80, 3, &theme());
        assert_eq!(
            short.iter().map(text).collect::<Vec<_>>(),
            [" ↳ Recap  Fixed the relay drain."]
        );

        let long = strip_lines(&ready(LONG), 60, 3, &theme());
        assert_eq!(long.len(), 3);
        let rows = long.iter().map(text).collect::<Vec<_>>();
        assert!(rows[0].starts_with(" ↳ Recap  已完成"), "{rows:?}");
        assert!(rows[1].starts_with(&" ".repeat(INDENT)), "{rows:?}");
        assert!(rows[2].ends_with("… · /recap view"), "{rows:?}");

        // The same recap with its detail open needs no pointer to it.
        let mut recap = ready(LONG);
        if let RecapState::Ready {
            transcript_index, ..
        } = &mut recap
        {
            *transcript_index = Some(0);
        }
        let open = strip_lines(&recap, 60, 3, &theme());
        assert!(text(&open[2]).ends_with('…'), "{:?}", text(&open[2]));
    }

    #[test]
    fn a_short_activity_area_gets_fewer_recap_rows_and_a_narrow_one_none() {
        assert_eq!(strip_lines(&ready(LONG), 60, 1, &theme()).len(), 1);
        assert!(strip_lines(&ready(LONG), 60, 0, &theme()).is_empty());
        assert!(strip_lines(&ready(LONG), 20, 3, &theme()).is_empty());
        assert!(strip_lines(&RecapState::Hidden, 80, 3, &theme()).is_empty());
    }

    #[test]
    fn a_failed_recap_always_offers_a_retry() {
        let rows = strip_lines(&failed("provider timed out"), 80, 3, &theme())
            .iter()
            .map(text)
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [" ↳ Recap  couldn't summarize: provider timed out · /recap retry"]
        );
    }
}
