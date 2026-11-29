//! Centered confirmation for restoring files with `/rewind`.

use ratatui::Frame;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use crate::display_text::truncate_to_display_width;
use crate::rewind_actions::{REWIND_PREVIEW_FILES, rewind_mode_label};
use crate::theme::Theme;
use crate::types::{AppState, RewindState};
use orca_core::rewind::{RewindCheckpointView, RewindReport};

/// `/rewind`: the picker, whichever step it is on. Without a picker in
/// `state` it draws nothing.
pub(crate) fn render_rewind_dialog(frame: &mut Frame, state: &AppState, theme: &Theme) -> bool {
    let Some(rewind) = state.rewind.as_ref() else {
        return false;
    };
    let area = frame.area();
    if area.width < 8 || area.height < 8 {
        return false;
    }
    let width = dialog_width(area);
    let inner_width = usize::from(width.saturating_sub(4));
    // The borders, and the blank row plus the keys under the body.
    let rows = usize::from(area.height.saturating_sub(4));
    let lines = confirm_lines(rewind, theme, inner_width, rows);
    let popup = crate::chrome::dialog_rect(area, width, lines.len() as u16, area.height);
    frame.render_widget(Clear, popup);
    let block = crate::chrome::panel_block(theme, "Rewind · confirm", theme.border);
    let inner = block.inner(popup);
    let armed = usize::from(inner.height) >= lines.len()
        && inner_width >= "y/Enter apply".len()
        && rewind.checkpoint.is_some();
    frame.render_widget(Paragraph::new(lines).block(block), popup);
    armed
}

fn dialog_width(area: ratatui::layout::Rect) -> u16 {
    let preferred = u16::try_from(u32::from(area.width) * 7 / 10).unwrap_or(u16::MAX);
    preferred.max(50).min(area.width.saturating_sub(4)).max(8)
}

/// The confirm page: what the dry-run reported, with the warnings it raised,
/// the files it would skip, optionally the per-file unified diffs, then
/// Apply / Cancel. While the apply runs it says what the runtime is doing.
fn confirm_lines(
    rewind: &RewindState,
    theme: &Theme,
    width: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let report = &rewind.report;
    let mut lines = Vec::new();
    let view = rewind.checkpoint.as_ref();
    lines.push(match view {
        Some(view) => Line::from(vec![
            Span::styled(
                format!("#{}  ", view.ordinal + 1),
                theme.accent_style().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_to_display_width(&preview_text(view), width.saturating_sub(5)),
                Style::default().fg(theme.text),
            ),
        ]),
        None => Line::from(Span::styled(
            "This checkpoint is no longer available.",
            theme.muted_style(),
        )),
    });
    lines.push(Line::from(vec![
        Span::styled("Mode  ", theme.muted_style()),
        Span::styled(
            rewind_mode_label(rewind.mode),
            Style::default().fg(theme.text),
        ),
    ]));
    let mut body = Vec::new();
    // Files.
    let files = &report.files;
    body.push(Line::from(Span::styled(
        "File plan",
        theme.accent_style().add_modifier(Modifier::BOLD),
    )));
    body.push(Line::from(Span::styled(
        format!(
            "{} to restore · {} to delete · {} unchanged",
            files.changed, files.deleted, files.unchanged
        ),
        Style::default().fg(theme.text),
    )));
    if report.stats.insertions > 0 || report.stats.deletions > 0 || report.stats.omitted {
        let mut stats = format!("+{} −{}", report.stats.insertions, report.stats.deletions);
        if report.stats.omitted {
            stats.push_str(" (line counts omitted)");
        }
        body.push(Line::from(Span::styled(stats, theme.muted_style())));
    }
    let mut skipped_slots = 3usize;
    for skip in &files.skipped {
        if skipped_slots == 0 {
            break;
        }
        skipped_slots -= 1;
        body.push(Line::from(Span::styled(
            format!("Skip  {} ({})", skip.path, skip.reason),
            Style::default().fg(theme.warning),
        )));
    }
    if !report.warnings.is_empty() {
        body.push(Line::from(Span::styled(
            "Warnings",
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        )));
        let mut warning_slots = 6usize;
        for warning in report.warnings.iter() {
            if warning_slots == 0 {
                break;
            }
            warning_slots -= 1;
            let mut text = warning_text(warning);
            if !warning.paths.is_empty() {
                text.push_str(": ");
                text.push_str(&warning.paths.join(", "));
            }
            if let Some(detail) = &warning.detail {
                text.push_str(" — ");
                text.push_str(detail);
            }
            body.push(Line::from(Span::styled(
                truncate_to_display_width(&text, width),
                Style::default().fg(theme.warning),
            )));
        }
    }
    if let Some(conversation) = &report.conversation {
        body.push(Line::from(Span::styled(
            format!(
                "Conversation: {} · keeps {} messages",
                conversation.kind, conversation.kept_messages
            ),
            theme.muted_style(),
        )));
    }

    if rewind.show_preview {
        body.push(Line::from(Span::styled(
            "Diff preview",
            theme.accent_style().add_modifier(Modifier::BOLD),
        )));
        let previews = diff_preview_lines(report, theme);
        if previews.is_empty() {
            body.push(Line::from(Span::styled(
                "No file diffs: the dry-run returned none for this action.",
                theme.muted_style(),
            )));
        } else {
            body.extend(previews);
        }
    }

    let status = rewind
        .error
        .as_deref()
        .or(rewind.pending.then_some("Applying the rewind…"));
    let budget = rows.saturating_sub(lines.len() + 3 + usize::from(status.is_some()));
    if body.len() > budget && budget > 0 {
        let page = budget.saturating_sub(1).max(1);
        let scroll = rewind.preview_scroll.min(body.len().saturating_sub(page));
        let total = body.len();
        lines.extend(body.into_iter().skip(scroll).take(page));
        if budget > 1 {
            lines.push(Line::styled(
                format!(
                    "… lines {}–{} of {total} · PgUp/PgDn scroll",
                    scroll + 1,
                    scroll + page
                ),
                theme.dim_style(),
            ));
        }
    } else if budget > 0 {
        if body.len() + 2 <= budget {
            lines.push(Line::from(""));
            lines.extend(body);
            lines.push(Line::from(""));
        } else {
            lines.extend(body);
        }
    }
    if rewind.pending {
        lines.push(Line::styled(
            "Applying the rewind…",
            Style::default().fg(theme.warning),
        ));
    }
    let apply_detail = if rewind.pending {
        "waiting for the runtime…"
    } else {
        "rewind now"
    };
    lines.push(crate::chrome::option_line(
        theme,
        rewind.selected == 0,
        "y",
        "Apply",
        6,
        apply_detail,
        width,
    ));
    lines.push(crate::chrome::option_line(
        theme,
        rewind.selected == 1,
        "n",
        "Cancel",
        6,
        "go back",
        width,
    ));
    if let Some(error) = &rewind.error {
        lines.push(Line::from(Span::styled(
            truncate_to_display_width(error, width),
            Style::default().fg(theme.error),
        )));
    }
    let hints: &[(&str, &str)] = if rewind.pending {
        &[("Esc", "hide"), ("Ctrl+C", "close")]
    } else {
        &[("y/Enter", "apply"), ("n/Esc", "back"), ("Tab", "diff")]
    };
    lines.push(crate::chrome::hint_line(theme, width, hints));
    lines
}

/// The per-file unified diffs of a dry-run, each under its path with its line
/// stats; binary files and capped diffs are marked instead of rendered.
pub(crate) fn diff_preview_lines(report: &RewindReport, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for preview in report.previews.iter().take(REWIND_PREVIEW_FILES) {
        let mut header = vec![Span::styled(
            preview.path.clone(),
            theme.accent_style().add_modifier(Modifier::BOLD),
        )];
        header.push(Span::styled(
            format!("  +{} −{}", preview.insertions, preview.deletions),
            theme.muted_style(),
        ));
        if preview.binary {
            header.push(Span::styled("  binary", Style::default().fg(theme.warning)));
        }
        if preview.truncated {
            header.push(Span::styled(
                "  truncated",
                Style::default().fg(theme.warning),
            ));
        }
        lines.push(Line::from(header));
        if preview.binary {
            lines.push(Line::from(Span::styled(
                "  binary file: no text diff",
                theme.dim_style(),
            )));
            continue;
        }
        if preview.diff.trim().is_empty() {
            lines.push(Line::from(Span::styled(
                "  (no diff text)",
                theme.dim_style(),
            )));
            continue;
        }
        lines.extend(crate::diff_highlight::render_unified_diff(
            &preview.diff,
            theme,
            None,
        ));
        if preview.truncated {
            lines.push(Line::from(Span::styled(
                "  … diff truncated",
                theme.dim_style(),
            )));
        }
    }
    if report.previews.len() > REWIND_PREVIEW_FILES {
        lines.push(Line::from(Span::styled(
            format!(
                "… and {} more file(s)",
                report.previews.len() - REWIND_PREVIEW_FILES
            ),
            theme.dim_style(),
        )));
    }
    lines
}

fn warning_text(warning: &orca_core::rewind::RewindWarning) -> String {
    match warning.kind.as_str() {
        "untracked_change" => "files changed since the snapshot (overwritten)".to_string(),
        "root_mismatch" => "the snapshot is for a different workspace root".to_string(),
        "blob_missing" => "the snapshot is missing file content".to_string(),
        "snapshot_evicted" => "the snapshot was evicted by retention".to_string(),
        "pending_journal" => "an earlier rewind was interrupted".to_string(),
        other => format!("{other}"),
    }
}

/// The first line of a checkpoint's prompt, as the rows show it.
pub(crate) fn preview_text(view: &RewindCheckpointView) -> String {
    let preview = view
        .prompt_preview
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if preview.is_empty() {
        "(empty prompt)".to_string()
    } else {
        preview
    }
}

pub(crate) fn relative_time(view: &RewindCheckpointView) -> String {
    let Some(at) = view.recorded_at else {
        return String::new();
    };
    let now = chrono::Utc::now();
    if at > now {
        return "just now".to_string();
    }
    let seconds = (now - at).num_seconds();
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::frame_string;
    use crate::types::RewindState;
    use crossbeam_channel as mpsc;
    use orca_core::rewind::RewindMode;

    fn test_state() -> AppState {
        let (tx, _rx) = mpsc::unbounded();
        AppState::new(
            tx,
            "0.0.0".to_string(),
            "deepseek".to_string(),
            "/tmp".to_string(),
        )
    }

    fn checkpoint(ordinal: u32, files: bool) -> RewindCheckpointView {
        RewindCheckpointView {
            message_id: format!("item_{ordinal}"),
            ordinal,
            prompt_preview: format!("fix parser bug {ordinal}"),
            recorded_at: None,
            files_changed: if files { 3 } else { 0 },
            insertions: 41,
            deletions: 7,
            has_snapshot: files,
            snapshot_evicted: false,
            conversation_available: true,
            files_available: files,
            unavailable_reasons: Vec::new(),
        }
    }

    fn preview(path: &str, diff: &str) -> orca_core::rewind::RewindFilePreview {
        orca_core::rewind::RewindFilePreview {
            path: path.to_string(),
            diff: diff.to_string(),
            truncated: false,
            binary: false,
            insertions: 1,
            deletions: 1,
        }
    }

    fn report(mode: &str) -> RewindReport {
        RewindReport {
            target_message_id: "item_1".to_string(),
            ordinal: 1,
            mode: mode.to_string(),
            dry_run: true,
            files: orca_core::rewind::RewindFilesReport {
                changed: 3,
                deleted: 1,
                unchanged: 5,
                skipped: vec![orca_core::rewind::RewindSkip {
                    path: "a.bin".to_string(),
                    reason: "blob missing".to_string(),
                }],
            },
            stats: orca_core::rewind::RewindStats {
                insertions: 41,
                deletions: 7,
                omitted: false,
            },
            warnings: vec![orca_core::rewind::RewindWarning {
                kind: "untracked_change".to_string(),
                paths: vec!["docs/x.md".to_string()],
                detail: None,
            }],
            conversation: Some(orca_core::rewind::ConversationRewindReport {
                kind: "truncate".to_string(),
                kept_messages: 12,
            }),
            rewind_id: None,
            op_id: None,
            previews: Vec::new(),
        }
    }

    #[test]
    fn the_confirm_page_shows_the_plan_warnings_and_skipped_files() {
        let mut state = test_state();
        let mut rewind = RewindState::new(Some(checkpoint(1, true)));
        rewind.mode = RewindMode::Both;
        rewind.report = report("both");
        rewind.show_preview = false;
        rewind.preview_scroll = 0;
        state.rewind = Some(rewind);
        let frame = frame_string(&mut state, 100, 34);
        assert!(
            frame.contains("3 to restore · 1 to delete · 5 unchanged"),
            "{frame}"
        );
        assert!(frame.contains("Skip  a.bin (blob missing)"), "{frame}");
        assert!(frame.contains("docs/x.md"), "{frame}");
        assert!(frame.contains("keeps 12 messages"), "{frame}");
        assert!(frame.contains("Apply"), "{frame}");
        assert!(frame.contains("y/Enter apply"), "{frame}");
    }

    #[test]
    fn no_dialog_is_drawn_without_a_rewind_state() {
        let mut state = test_state();
        let frame = frame_string(&mut state, 100, 30);
        assert!(!frame.contains("Rewind"), "{frame}");
    }

    #[test]
    fn a_narrow_window_still_fits_the_dialog() {
        let mut state = test_state();
        state.rewind = Some(RewindState::new(Some(checkpoint(0, true))));
        let frame = frame_string(&mut state, 60, 20);
        assert!(frame.contains("Rewind"), "{frame}");
        assert!(frame.contains("#1"), "{frame}");
    }

    #[test]
    fn relative_time_reads_as_an_age() {
        let mut view = checkpoint(0, true);
        assert_eq!(relative_time(&view), "");
        view.recorded_at = Some(chrono::Utc::now() - chrono::Duration::minutes(5));
        assert_eq!(relative_time(&view), "5m ago");
        view.recorded_at = Some(chrono::Utc::now() - chrono::Duration::hours(3));
        assert_eq!(relative_time(&view), "3h ago");
        view.recorded_at = Some(chrono::Utc::now() - chrono::Duration::days(2));
        assert_eq!(relative_time(&view), "2d ago");
    }

    #[test]
    fn the_confirm_page_renders_real_unified_diffs_on_tab() {
        let mut state = test_state();
        let mut rewind = RewindState::new(Some(checkpoint(1, true)));
        let mut report = report("both");
        report.previews = vec![
            preview(
                "src/main.rs",
                "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@\n-fn old() {}\n+fn new() {}\n",
            ),
            orca_core::rewind::RewindFilePreview {
                binary: true,
                truncated: true,
                ..preview("assets/logo.bin", "")
            },
        ];
        rewind.mode = RewindMode::Both;
        rewind.report = report;
        rewind.show_preview = true;
        rewind.preview_scroll = 0;
        state.rewind = Some(rewind);
        let frame = frame_string(&mut state, 120, 40);
        assert!(frame.contains("Diff preview"), "{frame}");
        assert!(frame.contains("src/main.rs"), "{frame}");
        assert!(frame.contains("fn old() {}"), "{frame}");
        assert!(frame.contains("fn new() {}"), "{frame}");
        assert!(frame.contains("assets/logo.bin"), "{frame}");
        assert!(frame.contains("binary file: no text diff"), "{frame}");
        // Both flags are marked on the file's header row.
        assert!(frame.contains("binary  truncated"), "{frame}");
        assert!(frame.contains("Tab diff"), "{frame}");
    }

    #[test]
    fn the_diff_preview_scrolls_and_says_where_it_is() {
        let mut state = test_state();
        let mut rewind = RewindState::new(Some(checkpoint(1, true)));
        let mut report = report("both");
        let mut diff = String::from("--- a/big.rs\n+++ b/big.rs\n@@ -1,30 +1,30 @@\n");
        for line in 0..30 {
            diff.push_str(&format!("-old line {line}\n+new line {line}\n"));
        }
        report.previews = vec![preview("big.rs", &diff)];
        rewind.mode = RewindMode::Both;
        rewind.report = report;
        rewind.show_preview = true;
        rewind.preview_scroll = 20;
        state.rewind = Some(rewind);
        let frame = frame_string(&mut state, 120, 30);
        assert!(frame.contains("lines 21–"), "{frame}");
        assert!(frame.contains("PgUp/PgDn scroll"), "{frame}");
    }
}
