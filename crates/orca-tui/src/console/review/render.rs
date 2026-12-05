use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{
    CommitForm, DiffView, Review, ReviewSnapshot, ReviewState, ReviewStatus, WriteReadiness,
};
use crate::chrome;
use crate::theme::Theme;

pub(crate) fn render_review(
    frame: &mut Frame,
    area: Rect,
    review: &mut Review,
    theme: &Theme,
    working: bool,
) {
    if area.is_empty() || matches!(review.state, ReviewState::NotLoaded) {
        return;
    }
    let can_write = review.write_readiness(working) == WriteReadiness::Ready;
    if let Some(commit) = &mut review.commit {
        render_commit(frame, area, commit, theme, can_write);
        return;
    }
    let mut hints = Vec::new();
    if let Some(diff) = &review.diff {
        if can_write && diff.can_write(review.page_height) {
            hints.push(if diff.file.staged {
                "s to unstage hunk"
            } else {
                "s to stage hunk"
            });
        }
        if diff.selected_hunk(review.page_height).is_some() {
            hints.push("Enter to comment");
        }
        if diff.hunks.len() > 1 {
            hints.push("↑/↓ to select hunk");
        }
        hints.extend(["PgUp/PgDn to scroll", "Esc to return"]);
    } else if let Some(file) = review.selected_file() {
        hints.push("Enter to view diff");
        if can_write && file.can_write() {
            hints.push(if file.staged {
                "s to unstage file"
            } else {
                "s to stage file"
            });
        }
    }
    if can_write && review.has_staged() {
        hints.push("c to commit");
    }
    if review
        .diff
        .as_ref()
        .map(|diff| &diff.file)
        .or_else(|| review.selected_file())
        .is_some_and(|file| file.status != ReviewStatus::Deleted && file.can_write())
    {
        hints.push("o to open in editor");
    }
    if can_write && matches!(&review.state, ReviewState::Ready(snapshot) if snapshot.push.is_ok()) {
        hints.push("p to push");
    }
    hints.push("r to refresh");
    let lines = chrome::hint_sentences(theme, area.width, &hints);
    let hint_height = area.height.min(lines.len() as u16);
    let mut body = Rect {
        height: area.height - hint_height,
        ..area
    };
    if let Some(Err(error)) = &review.notice {
        let height = notice_height(error, body);
        render_notice(frame, Rect { height, ..body }, error, theme);
        body.y += height;
        body.height -= height;
    }
    if let Some(diff) = &mut review.diff {
        review.page_height = render_diff(frame, body, diff, theme);
    } else if let ReviewState::Ready(snapshot) = &review.state
        && !snapshot.files.is_empty()
    {
        render_list(
            frame,
            body,
            snapshot,
            review.selected,
            &mut review.list_scroll,
            &mut review.page_height,
            theme,
        );
    } else {
        let message = match &review.state {
            ReviewState::NotLoaded | ReviewState::Loading => "Loading working-tree changes…",
            ReviewState::NotARepository => "This folder is not a git repository.",
            ReviewState::Ready(_) => "No changes in the working tree.",
            ReviewState::Failed(error) => error,
        };
        frame.render_widget(
            Paragraph::new(message)
                .style(theme.muted_style())
                .wrap(ratatui::widgets::Wrap { trim: true }),
            body,
        );
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(area.x, area.bottom() - hint_height, area.width, hint_height),
    );
}

fn notice_height(message: &str, area: Rect) -> u16 {
    message
        .lines()
        .map(|line| {
            crate::transcript_view::wrapped_row_count(&Line::raw(line), usize::from(area.width))
        })
        .sum::<usize>()
        .min(3)
        .min(usize::from(area.height)) as u16
}

fn render_notice(frame: &mut Frame, area: Rect, message: &str, theme: &Theme) {
    frame.render_widget(
        Paragraph::new(message)
            .style(theme.muted_style())
            .wrap(ratatui::widgets::Wrap { trim: true }),
        area,
    );
}

fn render_commit(
    frame: &mut Frame,
    mut area: Rect,
    commit: &mut CommitForm,
    theme: &Theme,
    can_write: bool,
) {
    const ERROR_ROWS: usize = 3;
    let error_lines = commit.error.as_deref().map_or_else(Vec::new, |error| {
        error
            .lines()
            .flat_map(|line| {
                crate::transcript_view::wrap_styled_line(
                    Line::styled(line.to_owned(), theme.muted_style()),
                    area.width,
                )
            })
            .collect::<Vec<_>>()
    });
    let mut scope_lines = Vec::new();
    let mut append_scope = |line: String| {
        scope_lines.extend(crate::transcript_view::wrap_styled_line(
            Line::styled(line, theme.muted_style()),
            area.width,
        ));
    };
    append_scope(format!(
        "Commits {} staged files in {}",
        commit.scope.count, commit.scope.repository
    ));
    if !commit.scope.outside.is_empty() {
        append_scope("Outside this Review:".into());
        for path in &commit.scope.outside {
            append_scope(format!("  {path}"));
        }
    }
    let mut hints = Vec::new();
    if can_write {
        hints.push("Enter to commit");
    }
    hints.extend(["Ctrl+J for a new line", "Esc to cancel"]);
    if error_lines.len() > ERROR_ROWS {
        hints.push("PgUp/PgDn for hook output");
    } else if commit.error.is_none() && scope_lines.len() > 6 {
        hints.push("PgUp/PgDn for staged files");
    }
    let hints = chrome::hint_sentences(theme, area.width, &hints);
    let hint_height = area.height.saturating_sub(1).min(hints.len() as u16);
    area.height -= hint_height;
    frame.render_widget(
        Paragraph::new(hints),
        Rect::new(area.x, area.bottom(), area.width, hint_height),
    );
    let error_height = error_lines
        .len()
        .min(ERROR_ROWS)
        .min(usize::from(area.height.saturating_sub(1))) as u16;
    let scope_height = scope_lines
        .len()
        .min(6)
        .min(usize::from(area.height.saturating_sub(error_height + 3)));
    commit.scope_scroll = commit.scope_scroll.min(scope_lines.len() - scope_height);
    frame.render_widget(
        Paragraph::new(
            scope_lines
                .into_iter()
                .skip(commit.scope_scroll)
                .take(scope_height)
                .collect::<Vec<_>>(),
        ),
        Rect {
            height: scope_height as u16,
            ..area
        },
    );
    area.y += scope_height as u16;
    area.height -= scope_height as u16;
    let field_height = area.height.saturating_sub(error_height).min(2);
    crate::surface_view::render_form(
        frame,
        Rect {
            height: field_height,
            ..area
        },
        &commit.form,
        &[],
        None,
        theme,
        true,
    );
    area.y += field_height;
    area.height -= field_height;
    let body = commit.message().split_once('\n').map(|(_, body)| body);
    if let Some(body) = body {
        let width = area.width.saturating_sub(2);
        let available = usize::from(area.height.saturating_sub(error_height));
        let mut lines = body
            .split('\n')
            .flat_map(|line| {
                crate::transcript_view::wrap_styled_line(Line::raw(line.to_owned()), width)
            })
            .collect::<Vec<_>>();
        let first = lines.len().saturating_sub(available);
        let height = (lines.len() - first) as u16;
        frame.render_widget(
            Paragraph::new(lines.split_off(first)),
            Rect::new(area.x + 2, area.y, width, height),
        );
        area.y += height;
    }
    if error_height > 0 {
        let last_page = error_lines.len() - usize::from(error_height);
        commit.error_scroll = commit.error_scroll.min(last_page);
        let first = last_page - commit.error_scroll;
        let lines = error_lines
            .into_iter()
            .skip(first)
            .take(usize::from(error_height))
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                height: error_height,
                ..area
            },
        );
    }
}

fn render_diff(frame: &mut Frame, mut body: Rect, diff: &mut DiffView, theme: &Theme) -> usize {
    if body.is_empty() {
        return 0;
    }
    frame.render_widget(
        Line::styled(
            chrome::truncate_renderer_width(
                &crate::command_surface::single_line(&diff.file.path),
                usize::from(body.width),
            ),
            theme.accent_style(),
        ),
        Rect { height: 1, ..body },
    );
    body.y += 1;
    body.height -= 1;
    let page = usize::from(body.height);
    if diff.width != body.width {
        diff.width = body.width;
        diff.lines = None;
    }
    let Some(result) = &diff.result else {
        frame.render_widget(Line::styled("Loading diff…", theme.muted_style()), body);
        return page;
    };
    let lines = diff.lines.get_or_insert_with(|| {
        let lines = match result {
            Ok(text) if text.is_empty() => vec![Line::styled(
                "No line changes for this file.",
                theme.muted_style(),
            )],
            Ok(text) => crate::diff_highlight::render_review_diff(text, theme),
            Err(error) => vec![Line::styled(error.clone(), theme.muted_style())],
        };
        let mut wrapped = Vec::new();
        diff.hunk_rows.clear();
        let mut hunks = diff.hunks.iter().peekable();
        for (index, mut line) in lines.into_iter().enumerate() {
            if hunks.next_if(|hunk| hunk.rendered_line == index).is_some() {
                diff.hunk_rows.push(wrapped.len());
                line.spans.insert(0, Span::raw("  "));
            }
            wrapped.extend(crate::transcript_view::wrap_styled_line(line, body.width));
        }
        wrapped
    });
    let selected_row = diff.hunk_rows.get(diff.selected_hunk).copied();
    if std::mem::take(&mut diff.jump_to_hunk)
        && let Some(row) = selected_row
    {
        diff.scroll = row;
    }
    diff.scroll = diff.scroll.min(lines.len().saturating_sub(page));
    let visible = lines
        .iter()
        .enumerate()
        .skip(diff.scroll)
        .take(page)
        .map(|(row, line)| {
            let mut line = line.clone();
            if Some(row) == selected_row
                && let Some(marker) = line.spans.first_mut()
            {
                *marker = Span::styled(format!("{} ", chrome::MARK_SELECTED), theme.accent_style());
            }
            line
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), body);
    page
}

fn render_list(
    frame: &mut Frame,
    body: Rect,
    snapshot: &ReviewSnapshot,
    selected: usize,
    scroll: &mut usize,
    page_height: &mut usize,
    theme: &Theme,
) {
    let more = (snapshot.more_files > 0 || snapshot.partial_status) && body.height > 1;
    let page = usize::from(body.height.saturating_sub(u16::from(more)));
    *page_height = page;
    let staged = snapshot.files.partition_point(|file| file.staged);
    let selected_row = selected + 1 + usize::from(staged > 0 && selected >= staged);
    *scroll = (*scroll)
        .min(selected_row)
        .max((selected_row + 1).saturating_sub(page));
    let lines = snapshot
        .files
        .iter()
        .enumerate()
        .flat_map(|(index, file)| {
            let heading = (index == 0 || index == staged)
                .then(|| chrome::group_line(theme, if file.staged { "Staged" } else { "Changes" }));
            let suffix = if file.unreadable {
                "unreadable".into()
            } else if file.binary {
                "binary".into()
            } else {
                format!("+{} −{}", file.insertions, file.deletions)
            };
            let title = format!(
                "{} {}",
                file.status.letter(),
                crate::command_surface::single_line(&file.path)
            );
            let budget = usize::from(body.width).saturating_sub(suffix.chars().count() + 5);
            let title = format!(
                "{} · {suffix}",
                chrome::truncate_renderer_width(&title, budget)
            );
            let [line, _] =
                chrome::item_lines(theme, index == selected, None, &title, &[], body.width);
            heading.into_iter().chain(std::iter::once(line))
        })
        .skip(*scroll)
        .take(page)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    if more {
        let count = crate::surfaces::usage_status::count(snapshot.more_files as u64);
        let text = match (snapshot.partial_status, snapshot.more_files) {
            (true, 0) => "… more files".into(),
            (true, _) => format!("… at least {count} more files"),
            (false, _) => format!("… {count} more files"),
        };
        frame.render_widget(
            Line::styled(text, theme.muted_style()),
            Rect::new(body.x, body.bottom() - 1, body.width, 1),
        );
    }
}
