use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui_textarea::TextArea;

use super::{ConsoleFocus, ConsoleLayout};
use crate::chrome::HINT_SEPARATOR;
use crate::theme::Theme;
use crate::types::AppState;
use crate::ui::{StackOptions, displayed_model_name, render_conversation_stack};

pub(crate) fn render_console(
    frame: &mut Frame,
    layout: ConsoleLayout,
    state: &mut AppState,
    textarea: &TextArea,
    theme: &Theme,
) {
    let focus = state.console.as_ref().expect("console is open").focus;
    let center = render_console_columns(frame, layout, focus, theme);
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

pub(crate) fn render_option_row(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let options = format!(
        "{}{HINT_SEPARATOR}{}{HINT_SEPARATOR}⇧Tab {}{HINT_SEPARATOR}local",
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
) -> Rect {
    use crate::chrome::{ColumnSide, column_block};

    let (threads, details) = match layout {
        ConsoleLayout::Three { threads, details } => (threads, details),
        ConsoleLayout::Two { threads } => (threads, 0),
        ConsoleLayout::Off => return frame.area(),
    };
    let [_, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(frame.area());
    let [threads, center, details] = Layout::horizontal([
        Constraint::Length(threads),
        Constraint::Fill(1),
        Constraint::Length(details),
    ])
    .areas(body);
    frame.render_widget(
        column_block(theme, ColumnSide::Right, focus != ConsoleFocus::Details),
        threads,
    );
    if details.width > 0 {
        frame.render_widget(
            column_block(theme, ColumnSide::Left, focus != ConsoleFocus::Threads),
            details,
        );
    }
    center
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
