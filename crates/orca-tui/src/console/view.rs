use std::path::Path;

use chrono::{DateTime, Utc};
use orca_runtime::pricing::rates;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui_textarea::TextArea;

use super::{ConsoleFocus, ConsoleLayout};
use crate::chrome::{self, HINT_SEPARATOR};
use crate::theme::Theme;
use crate::types::{AppState, AppStatus};
use crate::ui::{
    StackOptions, command_surface_visible, displayed_model_name, paint_command_surface,
    render_conversation_stack,
};
use crate::workspace_status::GitIdentity;

pub(crate) fn render_console(
    frame: &mut Frame,
    layout: ConsoleLayout,
    state: &mut AppState,
    textarea: &TextArea,
    theme: &Theme,
) {
    let console = state.console.as_ref().expect("console is open");
    let focus = console.focus;
    let tab = console.details_tab;
    let [top, threads, center, details] = render_console_columns(frame, layout, focus, theme);
    #[cfg(test)]
    let now = console.clock.unwrap_or_else(rates::off_peak_instant);
    #[cfg(not(test))]
    let now = Utc::now();
    frame.render_widget(Paragraph::new(top_bar(state, theme, top.width, now)), top);
    let threads = Rect {
        width: threads.width.saturating_sub(1),
        ..threads
    };
    super::threads::render(frame, threads, state, theme);
    super::preview::sync_preview(state);
    let page_visible = command_surface_visible(state);
    let details_overlay = state.details_overlay_visible();
    let console = state.console.as_mut().unwrap();
    console.threads_area = Some(threads);
    let details = if details.width > 0 {
        Some(Rect::new(
            details.x + 1,
            details.y,
            details.width - 1,
            details.height,
        ))
    } else if details_overlay {
        Some(center)
    } else {
        None
    };
    console.details_area = details;
    if page_visible {
        state.viewport.stack_area = Some(center);
        let surface = state.command_surface.as_ref().expect("visible page");
        let view = crate::surfaces::view_with_theme(state, surface, center.width, Some(theme));
        paint_command_surface(frame, center, details, state, &view, theme, true);
        return;
    }
    if let Some(details) = details {
        if tab == super::DetailsTab::Overview {
            super::overview::render(frame, details, state, theme);
        } else {
            let status = if tab == super::DetailsTab::Review {
                state
                    .review_write
                    .as_ref()
                    .and_then(super::review::PendingWrite::status)
                    .or_else(|| console.review.title_status(state.review_write.is_some()))
            } else {
                None
            };
            let title =
                status.map_or_else(|| format!("← Overview · {}", tab.label()), str::to_owned);
            frame.render_widget(
                chrome::preview_banner(theme, &title, details.width),
                Rect {
                    height: 1,
                    ..details
                },
            );
            let body = Rect {
                y: details.y + 1,
                height: details.height.saturating_sub(1),
                ..details
            };
            if tab == super::DetailsTab::Review {
                super::review::render_review(
                    frame,
                    body,
                    &mut state.console.as_mut().unwrap().review,
                    theme,
                    state.review_write.is_some(),
                );
            } else {
                super::details::render_details(frame, body, state, theme, now, tab);
            }
        }
    }
    if !details_overlay {
        if super::overview::shell_output_open(state) && state.blocking_layer().is_none() {
            super::overview::render_shell_output(frame, center, state, theme);
            return;
        }
        let mut center = center;
        if state.panel_mode == crate::types::PanelMode::Conversation
            && state.console.as_ref().unwrap().preview.active.is_none()
            && let Some(header) = super::overview::child_header(state, theme, center.width)
        {
            let area = Rect {
                height: 1,
                ..center
            };
            frame.render_widget(header, area);
            state.console.as_mut().unwrap().child_header_area = Some(area);
            center.y += 1;
            center.height = center.height.saturating_sub(1);
        }
        render_conversation_stack(
            frame,
            center,
            state,
            textarea,
            theme,
            StackOptions {
                status_line: false,
                option_row: true,
            },
        );
    }
}

fn top_bar(state: &AppState, theme: &Theme, width: u16, now: DateTime<Utc>) -> Line<'static> {
    const LABEL_WIDTH: usize = 24;
    let basename = Path::new(&state.workspace_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&state.workspace_path);
    let label = |text: &str| {
        chrome::truncate_renderer_width(&crate::command_surface::single_line(text), LABEL_WIDTH)
    };
    let mut left = vec![Span::styled(
        label(basename),
        theme.accent_style().add_modifier(Modifier::BOLD),
    )];
    if let Some(git) = state.workspace_git.as_ref().map(GitIdentity::label) {
        left.push(Span::styled(label(&git), theme.muted_style()));
    }
    if let Some((insertions, deletions, partial)) = state
        .console
        .as_ref()
        .and_then(|console| console.review.last_stats)
    {
        left.push(Span::styled(
            format!(
                "{}+{insertions} −{deletions}",
                if partial { "≥" } else { "" }
            ),
            theme.muted_style(),
        ));
    }

    let (status, style) = match state.status {
        AppStatus::Setup => ("Setup", theme.muted_style()),
        AppStatus::Idle => ("Idle", theme.muted_style()),
        AppStatus::Running => ("Running", Style::default().fg(theme.success)),
        AppStatus::Compacting => ("Compacting", theme.accent_style()),
        AppStatus::WaitingApproval => ("Needs approval", Style::default().fg(theme.warning)),
        AppStatus::WaitingUserInput => ("Needs input", Style::default().fg(theme.warning)),
    };
    let usage = state.usage();
    let mut right = vec![
        (Span::styled(status, style), None),
        (
            Span::styled(
                displayed_model_name(&state.model_name).to_owned(),
                theme.muted_style(),
            ),
            Some(2),
        ),
        (
            Span::styled(
                crate::surfaces::usage_status::money(usage.estimated_cost_usd),
                theme.muted_style(),
            ),
            None,
        ),
    ];
    if usage.input_tokens > 0 {
        let hits = usage.cache_tokens.min(usage.input_tokens);
        let percent = 100.0 * hits as f64 / usage.input_tokens as f64;
        right.push((
            Span::styled(format!("cache {percent:.0}%"), theme.muted_style()),
            Some(1),
        ));
    }
    let limit = state.context_limit_tokens();
    if limit > 0 {
        let used = state.context_used_tokens().min(limit);
        let percent = (used as u128 * 100) / limit as u128;
        right.push((
            Span::styled(format!("ctx {percent}%"), theme.muted_style()),
            Some(0),
        ));
    }
    let pricing = if rates::is_peak(now) {
        Span::styled("Peak", theme.muted_style())
    } else {
        Span::styled("Off-peak · half price", Style::default().fg(theme.success))
    };
    right.push((pricing, None));
    chrome::top_bar_line(theme, left, right, width)
}

pub(crate) fn render_option_row(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let mode_key = if crate::key_event_actions::can_cycle_approval_mode(state) {
        "⇧Tab "
    } else {
        ""
    };
    let options = format!(
        "{}{HINT_SEPARATOR}{}{HINT_SEPARATOR}{mode_key}{}{HINT_SEPARATOR}local",
        displayed_model_name(&state.model_name),
        state.reasoning_effort.as_str(),
        state.approval_mode.as_str()
    );
    frame.render_widget(
        Paragraph::new(Line::styled(options, theme.muted_style())),
        area,
    );
}

fn render_console_columns(
    frame: &mut Frame,
    layout: ConsoleLayout,
    focus: ConsoleFocus,
    theme: &Theme,
) -> [Rect; 4] {
    use crate::chrome::{ColumnSide, column_block};

    let (threads, details) = match layout {
        ConsoleLayout::Three { threads, details } => (threads, details),
        ConsoleLayout::Two { threads } => (threads, 0),
        ConsoleLayout::Off => {
            return [
                Rect::default(),
                Rect::default(),
                frame.area(),
                Rect::default(),
            ];
        }
    };
    let [top, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(frame.area());
    let [threads, center, details] = Layout::horizontal([
        Constraint::Length(threads),
        Constraint::Fill(1),
        Constraint::Length(details),
    ])
    .areas(body);
    frame.render_widget(
        column_block(theme, ColumnSide::Right, focus == ConsoleFocus::Threads),
        threads,
    );
    if details.width > 0 {
        frame.render_widget(
            column_block(theme, ColumnSide::Left, focus == ConsoleFocus::Details),
            details,
        );
    }
    [top, threads, center, details]
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_core::config::ThemeName;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn golden_console_skeleton() {
        let mut terminal = Terminal::new(TestBackend::new(160, 40)).unwrap();
        terminal
            .draw(|frame| {
                render_console_columns(
                    frame,
                    ConsoleLayout::for_size(160, 40),
                    ConsoleFocus::Center,
                    &Theme::named(ThemeName::Dark),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content()
            .chunks(160)
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text.lines()
                .filter(|row| row.matches('│').count() == 2)
                .count(),
            39
        );
        crate::test_support::assert_golden("console-skeleton-160x40", &text);
    }
}
