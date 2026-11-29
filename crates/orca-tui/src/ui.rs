use chrono::{DateTime, Utc};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::Frame;
use ratatui::layout::{Constraint, HorizontalAlignment, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui_textarea::{DataCursor, TextArea};
use std::ops::Range;
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use orca_core::approval_types::ApprovalMode;
use orca_core::task_types::{
    BackgroundTaskSummary, TaskActivitySummary, TaskStatus, TaskType, WorkflowAgentTaskSummary,
};
use orca_core::workflow_types::{
    WorkflowAgentStatus, WorkflowDraft, WorkflowRunStatus, WorkflowSourceMutationRisk,
};
use orca_file_search::SearchPhase;
use orca_runtime::history::{SessionSummary, StoredSessionHealth};
use orca_runtime::surface::{TaskTranscriptItem, TaskTranscriptToolStatus};

use crate::agent_workspace::{AgentHitArea, AgentHitTarget, AgentWorkspaceRow};
use crate::chrome::{GUTTER_CONTINUATION, GUTTER_WIDTH, TAIL_ROW};
use crate::diagnostics::{DiagnosticContext, DiagnosticLevel, TuiDiagnostic};
use crate::display_text::{compact_long_text, path_for_display, truncate_to_display_width};
use crate::protocol::TaskTranscriptResult;
use crate::queued_input::QueuedPreviewSnapshot;
use crate::recap_view;
use crate::selection::{TranscriptSelection, apply_style_to_line_range};
use crate::session_picker::SessionPickerRow;
use crate::session_picker_actions::available_session_actions_with_health;
use crate::shortcuts::{self, ShortcutScope};
use crate::surface_view;
use crate::syntax_highlight::highlight_code;
use crate::theme::Theme;
use crate::transcript_search::TranscriptSearchState;
use crate::transcript_state::ChatMessage;
use crate::transcript_view::{TranscriptRenderContext, viewport_paragraph};
use crate::types::{
    AppState, AppStatus, ApprovalDialog, ApprovalOption, BlockingLayer, ConfigDialog, PanelMode,
    SessionPickerPhase,
};
use crate::user_input_dialog::{UserInputDialog, UserInputDialogMode};
use crate::workspace_status::{GitIdentity, compact_cwd};

/// What the user sees for the model: an unset/auto selection shows the model
/// it routes to by default, so the welcome screen and status bar never read "auto".
pub(crate) fn displayed_model_name(model_name: &str) -> &str {
    if model_name == orca_core::model::AUTO_MODEL {
        orca_core::model::FLASH_MODEL
    } else {
        model_name
    }
}

pub fn render(frame: &mut Frame, state: &mut AppState, textarea: &TextArea, theme: &Theme) {
    // Recomputed below when the widgets are actually shown; cleared here so
    // panel/status switches never leave stale mouse hit targets behind.
    state.viewport.jump_to_bottom_area = None;
    state.viewport.frame_area = Some(frame.area());
    state.viewport.input_area = None;
    state.surface_geometry = None;
    state.confirm_visible = false;
    state.viewport.search_area = None;
    state.viewport.recap_strip_area = None;
    state.viewport.recap_detail_area = None;
    state.agent_hit_areas = Vec::new();
    state.begin_image_render_frame();
    if state.status == AppStatus::Setup {
        render_setup(frame, state, textarea, theme);
        return;
    }
    if state.status == AppStatus::SessionPicker {
        render_session_picker(frame, state, theme);
        return;
    }

    let search_height = u16::from(search_visible(state));
    let input_region = input_region(state);
    let show_composer_hardware_cursor =
        main_composer_hardware_cursor_visible(state) && search_height == 0;
    let composer_layout = (input_region == InputRegion::Composer)
        .then(|| composer_visual_layout(frame.area().width, textarea, theme));
    let surface_view = (input_region == InputRegion::Surface).then(|| {
        let surface = state.command_surface.as_ref().expect("surface is open");
        crate::surfaces::view(state, surface, frame.area().width)
    });
    let mut input_height = match input_region {
        InputRegion::Hidden => 0,
        InputRegion::Surface => surface_view::surface_height(
            frame.area().height,
            surface_view.as_ref().expect("surface view is ready"),
            state.command_surface.as_ref().expect("surface is open"),
            frame.area().width,
        ),
        InputRegion::Composer => composer_layout
            .as_ref()
            .map(composer_input_height)
            .unwrap_or(0),
        InputRegion::Interaction => state
            .user_input_dialog
            .as_ref()
            .map(|dialog| user_input_region_height(frame.area().width, dialog))
            .unwrap_or(0),
        InputRegion::Approval => state
            .approval_dialog
            .as_ref()
            .map(|dialog| approval_region_height(frame.area(), dialog))
            .unwrap_or(0),
    }
    .min(frame.area().height.saturating_sub(3));

    let goal_height: u16 = if state.current_goal().is_some() { 3 } else { 0 };
    let plan_height = if input_region == InputRegion::Surface {
        plan_panel_height(state).min(
            frame
                .area()
                .height
                .saturating_sub(goal_height + input_height + 2),
        )
    } else {
        plan_panel_height(state)
    };
    // Live child work is visible from the conversation view. Keep the stack bounded so
    // a large fan-out cannot displace the transcript and composer entirely.
    let (activity_lines, activity_targets): (Vec<_>, Vec<_>) =
        activity_rows(state, theme, frame.area().width)
            .into_iter()
            .unzip();
    let queue_preview_lines = queued_preview_lines(state, frame.area().width, theme);
    let queue_preview_height = queue_preview_lines.len().min(3) as u16;
    if input_region == InputRegion::Surface {
        let surface = state.command_surface.as_ref().expect("surface is open");
        let view = surface_view.as_ref().expect("surface view is ready");
        let budget = frame
            .area()
            .height
            .saturating_sub(goal_height)
            .saturating_sub(plan_height)
            .saturating_sub(queue_preview_height)
            .saturating_sub(search_height)
            .saturating_sub(2); // transcript + status
        input_height = surface_view::surface_height(
            budget.saturating_add(2),
            view,
            surface,
            frame.area().width,
        );
    }
    let available_activity_height = frame
        .area()
        .height
        .saturating_sub(goal_height)
        .saturating_sub(plan_height)
        .saturating_sub(search_height)
        .saturating_sub(input_height)
        .saturating_sub(queue_preview_height)
        .saturating_sub(2); // status + at least one transcript row
    // The recap only gets the rows the activity rows leave over (after the
    // spacer), so a short terminal drops it before any activity row.
    let recap_lines = if state.panel_mode == PanelMode::Conversation {
        recap_view::strip_lines(
            state.visible_recap(),
            frame.area().width,
            usize::from(available_activity_height.saturating_sub(1))
                .saturating_sub(activity_lines.len()),
            theme,
        )
    } else {
        Vec::new()
    };
    let desired_activity_height = 1_u16
        .saturating_add(activity_lines.len() as u16)
        .saturating_add(recap_lines.len() as u16);
    let activity_height: u16 =
        if activity_lines.is_empty() && recap_lines.is_empty() || available_activity_height < 2 {
            0
        } else {
            desired_activity_height.min(available_activity_height)
        };
    let chunks = main_layout(
        frame.area(),
        goal_height,
        plan_height,
        activity_height,
        queue_preview_height,
        search_height,
        input_height,
    );

    if goal_height > 0 {
        render_goal_banner(frame, chunks[0], state, theme);
    }
    match state.panel_mode {
        PanelMode::Conversation => render_live_messages(frame, chunks[1], state, theme),
        PanelMode::Workflows => render_workflows_panel(frame, chunks[1], state, theme),
        PanelMode::Agents => render_agents_panel(frame, chunks[1], state, theme),
    }
    if plan_height > 0 {
        render_plan_panel(frame, chunks[2], state, theme);
    }
    if activity_height > 0 {
        let area = chunks[3];
        // `render_activity` leaves the area's first row blank as a spacer;
        // the recap rows follow the activity rows. Both the drawing and the
        // click targets below come from these two counts.
        let visible_rows = usize::from(area.height.saturating_sub(1));
        let activity_count = activity_lines.len().min(visible_rows);
        let recap_count = recap_lines.len().min(visible_rows - activity_count);
        let mut lines = activity_lines;
        lines.truncate(activity_count);
        lines.extend(recap_lines.into_iter().take(recap_count));
        render_activity(frame, area, &lines);
        state.agent_hit_areas.extend(
            activity_targets
                .into_iter()
                .take(activity_count)
                .enumerate()
                .filter_map(|(row, target)| {
                    Some(AgentHitArea {
                        rect: Rect::new(area.x, area.y + 1 + row as u16, area.width, 1),
                        target: target?,
                    })
                }),
        );
        if recap_count > 0 {
            state.viewport.recap_strip_area = Some(Rect::new(
                area.x,
                area.y + 1 + activity_count as u16,
                area.width,
                recap_count as u16,
            ));
        }
    }
    if queue_preview_height > 0 {
        frame.render_widget(Paragraph::new(queue_preview_lines), chunks[4]);
    }
    if search_height > 0 {
        state.viewport.search_area = Some(chunks[5]);
        render_search_bar(frame, chunks[5], state, theme);
    }
    match input_region {
        InputRegion::Hidden => {}
        InputRegion::Surface => {
            let surface_focused = state.confirm.is_none();
            let surface = state.command_surface.as_mut().expect("surface is open");
            let geometry = surface_view::render_command_surface(
                frame,
                chunks[6],
                surface_view.as_ref().expect("surface view is ready"),
                surface,
                theme,
                surface_focused,
            );
            surface.scroll = geometry.first_item;
            state.surface_geometry = Some(geometry);
        }
        InputRegion::Composer => {
            state.viewport.input_area = Some(chunks[6]);
            render_composer(
                frame,
                chunks[6],
                textarea,
                composer_layout.as_ref().expect("visible composer layout"),
                state,
                theme,
                show_composer_hardware_cursor,
            );
        }
        InputRegion::Interaction => {
            state.viewport.input_area = Some(chunks[6]);
            render_user_input_dialog(
                frame,
                chunks[6],
                state.user_input_dialog.as_ref().expect("dialog checked"),
                theme,
            );
        }
        InputRegion::Approval => {
            state.viewport.input_area = Some(chunks[6]);
            render_approval_panel(
                frame,
                chunks[6],
                state.approval_dialog.as_ref().expect("dialog checked"),
                theme,
            );
        }
    }
    if state.panel_mode == PanelMode::Conversation {
        render_jump_to_bottom_pill(frame, state, theme);
    }
    render_status(frame, chunks[7], state, theme);
    if state.panel_mode == PanelMode::Conversation && input_region != InputRegion::Surface {
        state.viewport.recap_detail_area =
            recap_view::render_detail(frame, frame.area(), state.visible_recap(), theme);
    }

    if state.blocking_layer().is_none()
        && !state.transcript.search.open
        && state.slash_menu.is_some()
    {
        render_slash_menu(frame, chunks[6], state, theme);
    }

    if state.blocking_layer().is_none()
        && !state.transcript.search.open
        && state.mention.phase.is_some()
        && state.slash_menu.is_none()
    {
        render_mention_candidates(frame, chunks[6], state, theme);
    }

    if composer_visible(state)
        && state.panel_mode == PanelMode::Conversation
        && state.blocking_layer().is_none()
        && state.slash_menu.is_none()
        && state.mention.phase.is_none()
        && let Some(image) = state.composer_images.preview_at_cursor(
            &crate::composer_textarea::textarea_text(textarea),
            crate::composer_textarea::textarea_cursor_byte_index(textarea),
        )
    {
        crate::image_preview::render_composer_preview(
            frame,
            chunks[1],
            &image,
            &mut state.image_renderer,
            theme,
        );
    }

    if state.status == AppStatus::Idle && state.plan_approval_dialog.is_some() {
        render_plan_approval_dialog(frame, state, theme);
    }

    if state.status == AppStatus::Idle && state.recovery_prompt_visible {
        render_recovery_prompt(frame, state, theme);
    }

    if state.config_dialog.is_some() {
        render_config_dialog(frame, state, theme);
    }

    if state.mcp_dialog.is_some() {
        crate::mcp_panel::render_mcp_dialog(frame, state, theme);
    }

    if state.rewind.is_some() {
        crate::rewind_panel::render_rewind_dialog(frame, state, theme);
    }

    if state.full_access_confirmation.is_some() {
        render_full_access_confirmation(frame, state, theme);
    }

    if state.show_shortcuts {
        render_shortcuts(frame, state, theme);
    }
    if state.blocking_layer() == Some(BlockingLayer::Confirm)
        && let Some(confirm) = &state.confirm
    {
        surface_view::render_confirm(frame, confirm, theme);
        state.confirm_visible = true;
    }
    if let Some(viewer) = state.image_viewer.clone() {
        crate::image_preview::render_viewer(frame, &viewer, &mut state.image_renderer, theme);
    }
}

fn render_recovery_prompt(frame: &mut Frame, state: &AppState, theme: &Theme) {
    let area = frame.area();
    let width = 72u16.min(area.width.saturating_sub(4));
    let inner_width = usize::from(width.saturating_sub(4));

    let labels = ["Continue", "Cancel operation"];
    let label_width = labels
        .iter()
        .map(|label| UnicodeWidthStr::width(*label))
        .max()
        .unwrap_or(0);
    // Pre-wrap instead of relying on `Paragraph::wrap`: the popup is sized from
    // `content.len()` below, so the row count has to be known before the popup
    // (and therefore the `Paragraph`) exists.
    let mut content: Vec<Line<'static>> = wrap_text(
        "A suspended operation can continue from its last checkpoint.",
        inner_width,
    )
    .into_iter()
    .map(|line| Line::from(Span::styled(line, Style::default().fg(theme.text))))
    .collect();
    content.push(Line::from(""));
    content.push(crate::chrome::option_line(
        theme,
        state.recovery_prompt_selected == 0,
        "1",
        labels[0],
        label_width,
        "",
        inner_width,
    ));
    content.push(crate::chrome::option_line(
        theme,
        state.recovery_prompt_selected == 1,
        "2",
        labels[1],
        label_width,
        "",
        inner_width,
    ));
    content.push(Line::from(""));
    content.push(crate::chrome::hint_line(
        theme,
        inner_width,
        &[("↑↓", "move"), ("Enter", "confirm"), ("Esc", "cancel")],
    ));

    let popup = crate::chrome::dialog_rect(area, width, content.len() as u16, 14);
    frame.render_widget(Clear, popup);
    let block = crate::chrome::panel_block(theme, "Recover operation", theme.border);
    frame.render_widget(Paragraph::new(content).block(block), popup);
}

fn main_layout(
    area: Rect,
    goal_height: u16,
    plan_height: u16,
    activity_height: u16,
    queue_preview_height: u16,
    search_height: u16,
    input_height: u16,
) -> std::rc::Rc<[Rect]> {
    // The fixed chrome (goal banner, plan, activity line, input box, status line) MUST keep
    // its height so the input box stays pinned at the bottom; the message transcript takes
    // whatever is left. In ratatui 0.29 `Min` has the HIGHEST solver priority and `Fill` the
    // LOWEST, so giving the transcript `Min(5)` made it steal rows from the `Length` chrome
    // when the transcript overflowed — the input box got squeezed off-screen and the
    // auto-scrolled tail landed behind it. `Fill(1)` makes the transcript yield instead.
    let fixed_without_queue = goal_height
        .saturating_add(plan_height)
        .saturating_add(activity_height)
        .saturating_add(search_height)
        .saturating_add(input_height)
        .saturating_add(1);
    let queue_preview_height =
        queue_preview_height.min(area.height.saturating_sub(fixed_without_queue));
    Layout::vertical([
        Constraint::Length(goal_height),
        Constraint::Fill(1),
        Constraint::Length(plan_height),
        Constraint::Length(activity_height),
        Constraint::Length(queue_preview_height),
        Constraint::Length(search_height),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .split(area)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputRegion {
    Hidden,
    Composer,
    Interaction,
    Approval,
    Surface,
}

fn input_region(state: &AppState) -> InputRegion {
    if state.plan_approval_dialog.is_some() {
        InputRegion::Hidden
    } else if matches!(state.status, AppStatus::WaitingApproval) && state.approval_dialog.is_some()
    {
        InputRegion::Approval
    } else if state.user_input_dialog.is_some() {
        InputRegion::Interaction
    } else if state.command_surface.is_some()
        && matches!(
            state.blocking_layer(),
            Some(BlockingLayer::CommandSurface | BlockingLayer::Confirm)
        )
    {
        InputRegion::Surface
    } else {
        InputRegion::Composer
    }
}

fn composer_visible(state: &AppState) -> bool {
    input_region(state) == InputRegion::Composer
}

fn main_composer_hardware_cursor_visible(state: &AppState) -> bool {
    composer_visible(state) && state.blocking_layer().is_none()
}

fn search_visible(state: &AppState) -> bool {
    state.transcript.search.open
        && state.blocking_layer().is_none()
        && state.panel_mode == PanelMode::Conversation
        && matches!(
            state.status,
            AppStatus::Idle | AppStatus::Running | AppStatus::WaitingUserInput
        )
}

fn user_input_region_height(area_width: u16, dialog: &UserInputDialog) -> u16 {
    let inner_width = area_width.saturating_sub(4).max(1) as usize;
    let question_rows = wrap_text(dialog.question(), inner_width).len().max(1) as u16;
    let header_rows = u16::from(dialog.question_count() == 1);
    let navigation_rows = u16::from(dialog.question_count() > 1) * 2;
    let content_rows = match dialog.mode() {
        UserInputDialogMode::Choices => {
            let stacked_preview = if area_width < 72 {
                dialog
                    .selected_preview()
                    .map_or(0, |preview| preview.lines().count().clamp(1, 4) as u16 + 1)
            } else {
                0
            };
            dialog.choices().len() as u16 + 1 + stacked_preview
        }
        UserInputDialogMode::CustomAnswer { value } | UserInputDialogMode::Chat { value } => {
            wrap_text(value, inner_width.saturating_sub(4)).len().max(1) as u16 + 1
        }
        UserInputDialogMode::ConfirmUnanswered { .. } => 4,
    };
    (2 + header_rows + navigation_rows + question_rows + 1 + content_rows + 2).clamp(8, 18)
}

fn render_user_input_dialog(
    frame: &mut Frame,
    area: Rect,
    dialog: &UserInputDialog,
    theme: &Theme,
) {
    if area.is_empty() {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.border));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return;
    }

    let mut y = inner.y;
    if dialog.question_count() == 1 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(" ◆ {} · 1/1", dialog.header()),
                Style::default()
                    .fg(theme.border)
                    .add_modifier(Modifier::BOLD),
            )),
            Rect::new(inner.x, y, inner.width, 1),
        );
        y = y.saturating_add(1);
    } else {
        let mut tabs = Vec::new();
        let question_tabs = dialog.question_tabs().collect::<Vec<_>>();
        let position = format!(
            " {}/{} ",
            dialog.active_index() + 1,
            dialog.question_count()
        );
        let expanded_width = question_tabs
            .iter()
            .map(|(header, _)| UnicodeWidthStr::width(*header) + 4)
            .sum::<usize>()
            + UnicodeWidthStr::width(" ⏎ Submit ")
            + UnicodeWidthStr::width(position.as_str());
        if expanded_width > inner.width as usize {
            let answered = question_tabs
                .iter()
                .filter(|(_, answered)| *answered)
                .count();
            tabs.push(Span::styled(
                format!(
                    " ▸ {} · {}/{} ",
                    dialog.header(),
                    dialog.active_index() + 1,
                    dialog.question_count()
                ),
                Style::default()
                    .fg(theme.border)
                    .add_modifier(Modifier::BOLD),
            ));
            tabs.push(Span::styled(
                format!(" {answered}/{} answered ", dialog.question_count()),
                Style::default().fg(theme.muted),
            ));
        } else {
            for (index, (header, answered)) in question_tabs.into_iter().enumerate() {
                let marker = if index == dialog.active_index() {
                    "▸"
                } else if answered {
                    "✓"
                } else {
                    "○"
                };
                let style = if index == dialog.active_index() {
                    Style::default()
                        .fg(theme.border)
                        .add_modifier(Modifier::BOLD)
                } else if answered {
                    Style::default().fg(theme.success)
                } else {
                    Style::default().fg(theme.muted)
                };
                tabs.push(Span::styled(format!(" {marker} {header} "), style));
            }
        }
        tabs.push(Span::styled(
            if dialog.all_answered() {
                " ⏎ Submit "
            } else {
                " ○ Submit "
            },
            Style::default().fg(if dialog.all_answered() {
                theme.success
            } else {
                theme.muted
            }),
        ));
        if expanded_width <= inner.width as usize {
            tabs.push(Span::styled(position, Style::default().fg(theme.muted)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(tabs)),
            Rect::new(inner.x, y, inner.width, 1),
        );
        y = y.saturating_add(1);
        frame.render_widget(
            Paragraph::new(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(theme.muted),
            )),
            Rect::new(inner.x, y, inner.width, 1),
        );
        y = y.saturating_add(1);
    }

    let available_above_footer = inner.bottom().saturating_sub(y).saturating_sub(1);
    let question_lines = wrap_text(dialog.question(), inner.width.saturating_sub(2) as usize);
    let question_height = (question_lines.len() as u16).min(available_above_footer);
    if question_height > 0 {
        frame.render_widget(
            Paragraph::new(
                question_lines
                    .into_iter()
                    .map(|line| Line::from(Span::styled(line, Style::default().fg(theme.text))))
                    .collect::<Vec<_>>(),
            ),
            Rect::new(
                inner.x + 1,
                y,
                inner.width.saturating_sub(2),
                question_height,
            ),
        );
        y = y.saturating_add(question_height).saturating_add(1);
    }

    let footer_y = inner.bottom().saturating_sub(1);
    let content_height = footer_y.saturating_sub(y);
    let content = Rect::new(
        inner.x + 1,
        y,
        inner.width.saturating_sub(2),
        content_height,
    );
    match dialog.mode() {
        UserInputDialogMode::Choices => render_user_input_choices(frame, content, dialog, theme),
        UserInputDialogMode::CustomAnswer { value } => {
            render_user_input_text_mode(frame, content, "Custom answer", value, theme)
        }
        UserInputDialogMode::Chat { value } => {
            render_user_input_text_mode(frame, content, "Chat about this", value, theme)
        }
        UserInputDialogMode::ConfirmUnanswered { .. } => {
            render_user_input_unanswered_confirmation(frame, content, dialog, theme)
        }
    }

    let footer = match dialog.mode() {
        UserInputDialogMode::Choices if dialog.multi_select() => {
            "↑↓ select · Space toggle · ←/→ questions · Enter confirm · Ctrl+T chat".to_string()
        }
        UserInputDialogMode::Choices if dialog.choices().is_empty() => {
            "Type a custom answer · Ctrl+T chat · Esc cancel".to_string()
        }
        UserInputDialogMode::Choices => format!(
            "↑↓ select · 1-{} pick · ←/→ questions · Enter next · Ctrl+T chat",
            dialog.choices().len()
        ),
        UserInputDialogMode::CustomAnswer { .. } => "Enter save answer · Esc choices".to_string(),
        UserInputDialogMode::Chat { .. } => "Enter send to agent · Esc choices".to_string(),
        UserInputDialogMode::ConfirmUnanswered { .. } => {
            "↑↓ select · Enter confirm · Esc back".to_string()
        }
    };
    frame.render_widget(
        Paragraph::new(Span::styled(footer, Style::default().fg(theme.muted))),
        Rect::new(inner.x + 1, footer_y, inner.width.saturating_sub(2), 1),
    );
}

fn render_user_input_choices(
    frame: &mut Frame,
    area: Rect,
    dialog: &UserInputDialog,
    theme: &Theme,
) {
    let preview = dialog.selected_preview();
    let show_preview = preview.is_some() && !dialog.multi_select() && area.width >= 72;
    let (choices_area, preview_area) = if show_preview {
        let split = Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)])
            .split(area);
        (split[0], Some(split[1]))
    } else {
        (area, None)
    };
    let option_prefix_width = if dialog.multi_select() { 8 } else { 6 };
    let max_label_width = dialog
        .choices()
        .iter()
        .map(|choice| UnicodeWidthStr::width(choice.label()))
        .max()
        .unwrap_or(0);
    let label_column_width = max_label_width
        .min((choices_area.width as usize / 2).saturating_sub(option_prefix_width + 2));
    let mut lines = Vec::new();
    for (index, choice) in dialog.choices().iter().enumerate() {
        let focused = dialog.selected() == index;
        let marker = if dialog.multi_select() {
            if dialog.is_checked(index) {
                "[x]"
            } else {
                "[ ]"
            }
        } else if focused {
            "›"
        } else {
            " "
        };
        let style = if focused {
            Style::default()
                .fg(theme.border)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        let choice_label = truncate_to_display_width(choice.label(), label_column_width);
        let label_padding =
            label_column_width.saturating_sub(UnicodeWidthStr::width(choice_label.as_str()));
        let label = format!(
            " {marker} {}  {choice_label}{}",
            index + 1,
            " ".repeat(label_padding)
        );
        let label_width = UnicodeWidthStr::width(label.as_str());
        let detail = truncate_to_display_width(
            choice.description(),
            choices_area.width.saturating_sub(label_width as u16 + 2) as usize,
        );
        lines.push(Line::from(vec![
            Span::styled(label, style),
            Span::styled(format!("  {detail}"), Style::default().fg(theme.muted)),
        ]));
    }
    let custom_focused = dialog.selected() == dialog.choices().len();
    lines.push(Line::from(Span::styled(
        if custom_focused {
            " › z  Type a custom answer"
        } else {
            "   z  Type a custom answer"
        },
        if custom_focused {
            Style::default()
                .fg(theme.border)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.muted)
        },
    )));
    frame.render_widget(Paragraph::new(lines), choices_area);

    if let (Some(preview), Some(preview_area)) = (preview, preview_area) {
        frame.render_widget(
            Paragraph::new(
                preview
                    .lines()
                    .map(|line| Line::from(Span::styled(line, Style::default().fg(theme.muted))))
                    .collect::<Vec<_>>(),
            )
            .block(
                Block::default()
                    .borders(Borders::LEFT)
                    .title(" preview ")
                    .border_style(Style::default().fg(theme.muted)),
            )
            .wrap(Wrap { trim: false }),
            preview_area,
        );
    } else if let Some(preview) = preview {
        let preview_y = choices_area
            .y
            .saturating_add(dialog.choices().len() as u16 + 1);
        if preview_y < choices_area.bottom() {
            let preview_height = choices_area.bottom().saturating_sub(preview_y);
            frame.render_widget(
                Paragraph::new(
                    std::iter::once(Line::from(Span::styled(
                        "preview",
                        Style::default().fg(theme.muted),
                    )))
                    .chain(preview.lines().take(4).map(|line| {
                        Line::from(Span::styled(
                            line.to_string(),
                            Style::default().fg(theme.muted),
                        ))
                    }))
                    .collect::<Vec<_>>(),
                )
                .wrap(Wrap { trim: false }),
                Rect::new(
                    choices_area.x,
                    preview_y,
                    choices_area.width,
                    preview_height,
                ),
            );
        }
    }
}

fn render_user_input_text_mode(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    value: &str,
    theme: &Theme,
) {
    let mut text = value.to_string();
    text.push('▍');
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(label, Style::default().fg(theme.muted))),
            Line::from(Span::styled(text, Style::default().fg(theme.text))),
        ])
        .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_user_input_unanswered_confirmation(
    frame: &mut Frame,
    area: Rect,
    dialog: &UserInputDialog,
    theme: &Theme,
) {
    let selected = dialog.confirmation_selected().unwrap_or(0);
    let lines = vec![
        Line::from(Span::styled(
            "Some questions are unanswered.",
            Style::default().fg(theme.warning),
        )),
        Line::from(""),
        Line::from(Span::styled(
            if selected == 0 {
                " › Go back and answer"
            } else {
                "   Go back and answer"
            },
            Style::default().fg(if selected == 0 {
                theme.border
            } else {
                theme.text
            }),
        )),
        Line::from(Span::styled(
            if selected == 1 {
                " › Submit answered questions"
            } else {
                "   Submit answered questions"
            },
            Style::default().fg(if selected == 1 {
                theme.border
            } else {
                theme.text
            }),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_config_dialog(frame: &mut Frame, state: &AppState, theme: &Theme) {
    let Some(dialog) = state.config_dialog.as_ref() else {
        return;
    };
    let popup = crate::chrome::dialog_rect(frame.area(), 72, 7, 12);
    frame.render_widget(Clear, popup);
    let inner_width = usize::from(popup.width.saturating_sub(4));

    let rows = [
        ("Model", dialog.model.as_str()),
        ("Reasoning effort", dialog.reasoning_effort.as_str()),
        ("Approval mode", dialog.approval_mode.as_str()),
    ];
    let mut lines = vec![
        Line::from(Span::styled(
            "Changes apply to the current session.",
            theme.muted_style(),
        )),
        Line::from(""),
    ];
    for (index, (label, value)) in rows.into_iter().enumerate() {
        lines.push(config_dialog_row(
            dialog,
            index,
            label,
            value,
            18,
            theme,
            inner_width,
        ));
    }
    lines.extend([
        Line::from(""),
        crate::chrome::hint_line(
            theme,
            inner_width,
            &[
                ("↑↓", "move"),
                ("←→", "change"),
                ("Enter", "apply"),
                ("Esc", "cancel"),
            ],
        ),
    ]);

    let block = crate::chrome::panel_block(theme, "Runtime settings", theme.border);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn render_full_access_confirmation(frame: &mut Frame, state: &AppState, theme: &Theme) {
    let Some(confirmation) = state.full_access_confirmation.as_ref() else {
        return;
    };
    let area = frame.area();
    let width = 72u16.min(area.width.saturating_sub(4));
    let inner_width = usize::from(width.saturating_sub(4));

    let labels = ["Continue with Full Access", "Cancel"];
    let label_width = labels
        .iter()
        .map(|label| UnicodeWidthStr::width(*label))
        .max()
        .unwrap_or(0);
    // Pre-wrap instead of relying on `Paragraph::wrap`: the popup below is
    // sized from `lines.len()`, so the row count has to be known first. This
    // is security-consent text, so it must never silently clip.
    let notices = [
        (
            "Full Access removes command approvals and OS sandbox restrictions.",
            Style::default().fg(theme.warning),
        ),
        (
            "Commands may modify any file and access the network.",
            Style::default().fg(theme.text),
        ),
        (
            "The active task will use this authority from its next tool call.",
            Style::default().fg(theme.text),
        ),
        (
            "Tools already running keep the policy they started with.",
            Style::default().fg(theme.text),
        ),
    ];
    let notice: Vec<Line<'static>> = notices
        .into_iter()
        .flat_map(|(text, style)| {
            wrap_text(text, inner_width)
                .into_iter()
                .map(move |row| Line::from(Span::styled(row, style)))
        })
        .collect();
    let choices = [0, 1].map(|index| {
        crate::chrome::option_line(
            theme,
            confirmation.selected == index,
            "",
            labels[index],
            label_width,
            "",
            inner_width,
        )
    });
    let hint = crate::chrome::hint_line(
        theme,
        inner_width,
        &[("↑↓", "move"), ("Enter", "confirm"), ("Esc", "cancel")],
    );

    // The choices and their keys always show. A window too short for all of
    // it loses the blank rows first, then the end of the notice, marked `…`.
    // Rows inside the borders of a dialog with a free row above and below:
    let room = usize::from(area.height.saturating_sub(4));
    let spaced = notice.len() + choices.len() + 3 <= room;
    let notice_room = room.saturating_sub(choices.len() + 1);
    let mut lines: Vec<Line<'static>> = if notice.len() <= notice_room {
        notice
    } else {
        let mut shown: Vec<_> = notice
            .into_iter()
            .take(notice_room.saturating_sub(1))
            .collect();
        shown.push(Line::from(Span::styled("…", theme.muted_style())));
        shown
    };
    if spaced {
        lines.push(Line::from(""));
    }
    lines.extend(choices);
    if spaced {
        lines.push(Line::from(""));
    }
    lines.push(hint);

    let popup = crate::chrome::dialog_rect(area, width, lines.len() as u16, area.height);
    frame.render_widget(Clear, popup);
    let block = crate::chrome::panel_block(theme, "Enable Full Access?", theme.error);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn config_dialog_row(
    dialog: &ConfigDialog,
    index: usize,
    label: &str,
    value: &str,
    label_width: usize,
    theme: &Theme,
    width: usize,
) -> Line<'static> {
    let selected = dialog.selected == index;
    let value_text = if selected {
        format!("‹ {value} ›")
    } else {
        value.to_string()
    };
    crate::chrome::option_line(theme, selected, "", label, label_width, &value_text, width)
}

fn queued_preview_lines(state: &AppState, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    if state.panel_mode != PanelMode::Conversation || width == 0 {
        return Vec::new();
    }
    let width = width as usize;
    // What is held back for the conversation to start is not in the runtime's
    // queue yet, and is listed on its own until it is, whatever runs before
    // the conversation starts: a command typed before the history (a
    // `/compact`), or an approval or a question, whose panel takes the
    // composer's place. The strip has no keys of its own, and `main_layout`
    // gives it only the rows that panel leaves.
    if let Some(held) = state.held_submissions_preview() {
        let header = format!(" Held until the conversation starts · {}", held.len);
        return preview_strip(header, theme.muted, held, width, theme);
    }
    // The runtime's queue is listed with keys that act from the composer.
    if !matches!(state.status, AppStatus::Idle | AppStatus::Running)
        || !state.queued_follow_up_pending_or_in_flight()
    {
        return Vec::new();
    }
    let Some(view) = state.queued_submission_view() else {
        return Vec::new();
    };
    let snapshot = view.preview;
    let header = view.error.as_ref().map_or_else(
        || {
            format!(
                " Queued {} · Ctrl+Enter send now · Alt+Up edit latest",
                snapshot.len
            )
        },
        |error| format!(" Queue error · {error}"),
    );
    let header_color = if view.error.is_some() {
        theme.error
    } else {
        theme.muted
    };
    preview_strip(header, header_color, snapshot, width, theme)
}

/// The rows above the composer that list queued messages: `header`, then the
/// first and the second, or the first and the latest, of `snapshot`.
fn preview_strip(
    header: String,
    header_color: Color,
    snapshot: QueuedPreviewSnapshot,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled(
        truncate_to_display_width(&header, width),
        Style::default().fg(header_color),
    ))];
    let item_style = Style::default()
        .fg(theme.muted)
        .add_modifier(Modifier::ITALIC);
    lines.push(Line::from(Span::styled(
        truncate_to_display_width(&format!(" ↳ {}", snapshot.first), width),
        item_style,
    )));
    if let Some(second) = snapshot.second {
        lines.push(Line::from(Span::styled(
            truncate_to_display_width(&format!(" ↳ {second}"), width),
            item_style,
        )));
    } else if let Some(latest) = snapshot.latest {
        lines.push(Line::from(Span::styled(
            truncate_to_display_width(
                &format!(
                    " … {} more · latest: {latest}",
                    snapshot.len.saturating_sub(1)
                ),
                width,
            ),
            item_style,
        )));
    }
    lines.truncate(3);
    lines
}

fn render_goal_banner(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    use orca_core::goal_types::{
        ThreadGoalStatus, format_goal_elapsed_seconds, format_tokens_compact, goal_status_label,
    };

    let Some(goal) = state.current_goal() else {
        return;
    };

    let status_color = match goal.status {
        ThreadGoalStatus::Active => theme.success,
        ThreadGoalStatus::Paused => theme.warning,
        ThreadGoalStatus::Blocked => theme.error,
        ThreadGoalStatus::UsageLimited
        | ThreadGoalStatus::BudgetLimited
        | ThreadGoalStatus::Stalled => theme.warning,
        ThreadGoalStatus::Complete => theme.success,
    };

    let block = crate::chrome::panel_block(theme, "Goal", theme.border);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut metadata_spans = vec![Span::styled(
        format!("● {}", goal_status_label(goal.status)),
        Style::default().fg(status_color),
    )];
    if goal.time_used_seconds > 0 {
        metadata_spans.push(Span::styled(
            format!(
                "  · {}",
                format_goal_elapsed_seconds(goal.time_used_seconds)
            ),
            Style::default().fg(theme.muted),
        ));
    }
    if goal.tokens_used > 0 {
        metadata_spans.push(Span::styled(
            format!("  · {} tok", format_tokens_compact(goal.tokens_used)),
            Style::default().fg(theme.muted),
        ));
    }
    if goal.status.should_continue() {
        metadata_spans.push(Span::styled(
            "  · auto-continue",
            Style::default().fg(theme.muted),
        ));
    }

    let metadata_width = metadata_spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum::<usize>();
    let separator_width = 2usize;
    let objective_width = (inner.width as usize)
        .saturating_sub(metadata_width)
        .saturating_sub(separator_width);
    let objective = goal
        .objective
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let objective = truncate_to_display_width(&objective, objective_width);
    let has_objective = !objective.is_empty();

    let mut spans = vec![Span::styled(
        objective,
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
    )];
    if has_objective {
        spans.push(Span::raw("  "));
    }
    spans.append(&mut metadata_spans);

    let paragraph = Paragraph::new(Line::from(spans));
    frame.render_widget(paragraph, inner);
}

/// Human-friendly age of `updated_at` relative to `now`: `just now` under a
/// minute, minutes and hours out to a day, `yesterday` for the next day, and
/// whole days after that. `now` is a parameter so the mapping stays
/// deterministic under test; the renderer always passes `Utc::now()`.
fn relative_time(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - updated_at).num_seconds();
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 60 * 60 {
        format!("{} min ago", seconds / 60)
    } else if seconds < 24 * 60 * 60 {
        format!("{} h ago", seconds / 3600)
    } else if seconds < 48 * 60 * 60 {
        "yesterday".to_string()
    } else {
        format!("{} d ago", seconds / 86_400)
    }
}

fn render_session_picker(frame: &mut Frame, state: &mut AppState, theme: &Theme) {
    let area = frame.area();
    let block = crate::chrome::panel_block(theme, "Resume", theme.border);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let inner_width = usize::from(inner.width);
    let filtered = state.filtered_session_indices();
    let loaded = state.session_picker_sessions.len();
    let hidden = state.hidden_test_session_count();

    let mut lines = Vec::new();

    // Search field: live query + match count.
    let query_display = if state.session_picker_query.is_empty() {
        Span::styled("type to filter…", theme.muted_style())
    } else {
        Span::styled(
            state.session_picker_query.clone(),
            Style::default().fg(theme.text),
        )
    };
    let hidden_suffix = if hidden > 0 {
        format!(
            " · {} hidden",
            counted(hidden, "test session", "test sessions")
        )
    } else {
        String::new()
    };
    let count_text = if state.session_picker_backfill_complete {
        format!(
            "{}{hidden_suffix}",
            counted(filtered.len(), "session", "sessions")
        )
    } else {
        format!(
            "{} of {loaded} · indexing history…{hidden_suffix}",
            filtered.len()
        )
    };
    lines.push(Line::from(vec![
        Span::styled("⌕ ", theme.accent_style()),
        query_display,
        Span::styled(format!("    {count_text}"), theme.muted_style()),
    ]));
    let hints: &[(&str, &str)] = match state.session_picker_phase {
        SessionPickerPhase::Browsing => &[
            ("↑↓", "move"),
            ("Enter", "resume"),
            ("Tab", "actions"),
            ("Ctrl+T", "show/hide test sessions"),
            ("Esc", "back"),
        ],
        SessionPickerPhase::Actions { .. } => &[
            ("↑↓", "select action"),
            ("Enter", "choose"),
            ("Esc", "sessions"),
        ],
        SessionPickerPhase::Renaming { .. } => &[("Enter", "rename"), ("Esc", "actions")],
        SessionPickerPhase::ConfirmArchive { .. } | SessionPickerPhase::ConfirmDelete { .. } => {
            &[("←→", "choose"), ("Enter", "confirm"), ("Esc", "cancel")]
        }
    };
    lines.push(crate::chrome::hint_line(theme, inner_width, hints));
    lines.push(Line::from(""));

    if filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No sessions match this filter.",
            theme.muted_style(),
        )));
    }

    let rows = state.session_picker_rows();
    let browsing = state.session_picker_phase == SessionPickerPhase::Browsing;
    let selected_index = state.session_picker_selected;
    let query = state.session_picker_query.to_lowercase();
    let visible_rows: Vec<&SessionPickerRow> = if browsing {
        rows.iter().collect()
    } else {
        rows.iter()
            .filter(
                |row| matches!(row, SessionPickerRow::Session(index) if *index == selected_index),
            )
            .collect()
    };

    let title_width = visible_rows
        .iter()
        .filter_map(|row| match row {
            SessionPickerRow::Session(index) => Some(UnicodeWidthStr::width(
                state.session_picker_sessions[*index].title.as_str(),
            )),
            SessionPickerRow::Group { .. } => None,
        })
        .max()
        .unwrap_or(0)
        .min(50);

    let now = Utc::now();
    let mut selected_line_offset: u16 = lines.len() as u16;
    for row in &visible_rows {
        match row {
            SessionPickerRow::Group { label, current } => {
                let mut spans = vec![Span::styled(
                    label.clone(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                )];
                if *current {
                    spans.push(Span::styled("   current project", theme.muted_style()));
                }
                lines.push(Line::from(spans));
            }
            SessionPickerRow::Session(index) => {
                let index = *index;
                let session = &state.session_picker_sessions[index];
                let selected = index == state.session_picker_selected;
                let title = if UnicodeWidthStr::width(session.title.as_str()) > title_width {
                    truncate_to_display_width(&session.title, title_width)
                } else {
                    session.title.clone()
                };
                let detail = format!(
                    "{} · {}",
                    relative_time(session.updated_at, now),
                    session.provider
                );
                let mut line = if query.is_empty() {
                    crate::chrome::option_line(
                        theme,
                        selected,
                        "",
                        &title,
                        title_width,
                        &detail,
                        inner_width,
                    )
                } else {
                    session_row_with_highlight(
                        theme,
                        selected,
                        &title,
                        &query,
                        title_width,
                        &detail,
                        inner_width,
                    )
                };
                if session.health != StoredSessionHealth::Healthy {
                    let label = match session.health {
                        StoredSessionHealth::NewerVersion => "  [Newer version]".to_string(),
                        health => format!("  [{health:?}]"),
                    };
                    line.spans
                        .push(Span::styled(label, Style::default().fg(theme.error)));
                }
                lines.push(line);

                if let Some(metadata) = session_permission_metadata_label(session) {
                    lines.push(Line::from(vec![
                        Span::styled("    ", Style::default()),
                        Span::styled(metadata, theme.muted_style()),
                    ]));
                }
                if selected {
                    selected_line_offset = lines.len() as u16;
                }
            }
        }
    }

    if let Some(error) = state.session_picker_error.as_deref() {
        lines.push(Line::from(""));
        append_diagnostic_lines(
            &mut lines,
            &TuiDiagnostic::from_message(DiagnosticContext::Operation, error),
            theme,
        );
    }

    match &state.session_picker_phase {
        SessionPickerPhase::Browsing => {}
        SessionPickerPhase::Actions {
            session_id,
            selected,
        } => {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Session actions",
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            )));
            let session = state.session_picker_sessions.iter().find(|session| {
                session.session_id == *session_id || session.storage_identity == *session_id
            });
            let health = session
                .map(|session| session.health)
                .unwrap_or(StoredSessionHealth::Healthy);
            for (index, action) in available_session_actions_with_health(
                state.current_session_id(),
                session
                    .map(|session| session.session_id.as_str())
                    .unwrap_or(session_id),
                health,
            )
            .into_iter()
            .enumerate()
            {
                let style = if index == *selected {
                    Style::default()
                        .fg(theme.border)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text)
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{} {}",
                        if index == *selected { ">" } else { " " },
                        action.label()
                    ),
                    style,
                )));
            }
        }
        SessionPickerPhase::Renaming { value, .. } => {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("New title: ", Style::default().fg(theme.muted)),
                Span::styled(format!("{value}_"), Style::default().fg(theme.text)),
            ]));
        }
        SessionPickerPhase::ConfirmArchive {
            title, selected, ..
        } => {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("Archive \"{title}\"?"),
                Style::default().fg(theme.text),
            )));
            lines.push(confirmation_line(*selected, "Archive", theme));
        }
        SessionPickerPhase::ConfirmDelete {
            title, selected, ..
        } => {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("Permanently delete \"{title}\"?"),
                Style::default().fg(theme.error),
            )));
            lines.push(confirmation_line(*selected, "Delete", theme));
        }
    }

    let available_height = inner.height as u16;
    let scroll_offset = if selected_line_offset + 1 >= available_height {
        (selected_line_offset + 1).saturating_sub(available_height)
    } else {
        0
    };

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_offset, 0));
    frame.render_widget(paragraph, inner);
}

/// Same geometry and styling as `chrome::option_line` called with an empty
/// key, but the label is `title` with the first case-insensitive occurrence
/// of `needle` highlighted (via `highlight_match`) instead of one plain span.
/// Used instead of `option_line` only while a search query is active, so the
/// match stays visible; kept in lock-step with `option_line`'s width math so
/// the detail column lines up whether or not a query is active.
fn session_row_with_highlight(
    theme: &Theme,
    selected: bool,
    title: &str,
    needle: &str,
    title_width: usize,
    detail: &str,
    width: usize,
) -> Line<'static> {
    let marker = if selected {
        crate::chrome::MARK_SELECTED
    } else {
        crate::chrome::MARK_IDLE
    };
    let marker_style = if selected {
        theme.accent_style().add_modifier(Modifier::BOLD)
    } else {
        theme.muted_style()
    };
    let label_style = if selected {
        theme
            .selection_style()
            .fg(theme.text)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text)
    };
    // Mirrors option_line's `used` math: marker (1) + trailing space (1) +
    // an empty key cell (0) + the padded label (title_width) + "  " (2).
    let used = UnicodeWidthStr::width(marker) + 1 + title_width + 2;
    let detail = truncate_to_display_width(detail, width.saturating_sub(used));

    let mut spans = vec![Span::styled(format!("{marker} "), marker_style)];
    spans.extend(highlight_match(title, needle, label_style, theme));
    let padding = title_width.saturating_sub(UnicodeWidthStr::width(title));
    if padding > 0 {
        // Padding shares the label style so a selected row's highlight
        // background still fills the column, matching `option_line`.
        spans.push(Span::styled(" ".repeat(padding), label_style));
    }
    spans.push(Span::styled(format!("  {detail}"), theme.muted_style()));
    Line::from(spans)
}

/// Split `text` into styled spans, highlighting the first case-insensitive
/// occurrence of `needle` with the theme warning color. Empty needle returns
/// the whole text in `base` style.
fn highlight_match(text: &str, needle: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    if needle.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let Some(range) = crate::transcript_search::case_insensitive_ranges(text, needle)
        .into_iter()
        .next()
    else {
        return vec![Span::styled(text.to_string(), base)];
    };
    let (start, end) = (range.start, range.end);
    let hl = base.fg(theme.warning).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled(text[..start].to_string(), base));
    }
    spans.push(Span::styled(text[start..end].to_string(), hl));
    if end < text.len() {
        spans.push(Span::styled(text[end..].to_string(), base));
    }
    spans
}

fn confirmation_line<'a>(selected: usize, confirm_label: &'a str, theme: &Theme) -> Line<'a> {
    let cancel = if selected == 0 {
        Style::default()
            .fg(theme.border)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text)
    };
    let confirm = if selected == 1 {
        Style::default()
            .fg(theme.error)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.muted)
    };
    Line::from(vec![
        Span::styled(
            if selected == 0 {
                "> Cancel"
            } else {
                "  Cancel"
            },
            cancel,
        ),
        Span::raw("    "),
        Span::styled(
            format!("{} {confirm_label}", if selected == 1 { ">" } else { " " }),
            confirm,
        ),
    ])
}

fn session_permission_metadata_label(session: &SessionSummary) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(profile) = &session.active_permission_profile {
        parts.push(format!("profile {}", profile.id));
    }
    if session.permission_rule_count > 0 {
        parts.push(format!(
            "{} rule{}",
            session.permission_rule_count,
            if session.permission_rule_count == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if !session.additional_working_directories.is_empty() {
        let labels = session
            .additional_working_directories
            .iter()
            .map(|entry| {
                format!(
                    "{} {}",
                    entry.source,
                    workspace_relative_path_label(&entry.path, &session.runtime_workspace_roots)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("dirs {labels}"));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("  "))
    }
}

fn workspace_relative_path_label(path: &Path, runtime_workspace_roots: &[PathBuf]) -> String {
    let Some(root) = runtime_workspace_roots
        .iter()
        .filter(|root| path == root.as_path() || path.starts_with(root))
        .max_by_key(|root| root.components().count())
    else {
        return path.display().to_string();
    };

    match path.strip_prefix(root) {
        Ok(relative) if relative.as_os_str().is_empty() => ":workspace_roots".to_string(),
        Ok(relative) => format!(":workspace_roots/{}", relative.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Render the transcript messages into `area` with no border. While `auto_scroll` is on
/// the newest content is pinned to the bottom of `area`; once the user scrolls up
/// (PageUp, k/j, etc.) `auto_scroll` clears and the pane honours `scroll_offset`.
/// Overlay the mouse selection on materialized transcript rows. The render
/// caches stay selection-agnostic so highlighting never invalidates them.
fn apply_transcript_overlays(
    mut lines: Vec<ratatui::text::Line<'static>>,
    search: &TranscriptSearchState,
    selection: Option<TranscriptSelection>,
    base_row: usize,
    theme: &Theme,
) -> Vec<ratatui::text::Line<'static>> {
    let end_row = base_row.saturating_add(lines.len());
    for (index, found) in search.visible_matches(base_row, end_row) {
        let style = if search.active_index() == Some(index) {
            theme.search_match_active_style()
        } else {
            theme.search_match_style()
        };
        for absolute_row in found.start.row..=found.last_covered_row() {
            let Some(line) = lines.get_mut(absolute_row.saturating_sub(base_row)) else {
                continue;
            };
            let Some((col_start, col_end)) = found.cols_on_row(absolute_row) else {
                continue;
            };
            let current = std::mem::take(line);
            *line = apply_style_to_line_range(current, col_start, col_end, style);
        }
    }

    let Some(selection) = selection else {
        return lines;
    };
    lines
        .into_iter()
        .enumerate()
        .map(
            |(index, line)| match selection.cols_on_row(base_row + index) {
                Some((col_start, col_end)) => {
                    apply_style_to_line_range(line, col_start, col_end, theme.selection_style())
                }
                None => line,
            },
        )
        .collect()
}

pub(crate) fn render_live_messages(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    theme: &Theme,
) {
    let width = area.width.max(1) as usize;
    let visible_height = area.height as usize;
    state.reconcile_message_tracking();
    state.viewport.transcript_area = Some(area);
    // Cleared unconditionally so a frame that takes the empty-transcript
    // branch below never leaves a stale hit area pointing at a message
    // index that no longer exists; the non-empty path further down
    // overwrites this with the real rebuild.
    state.collapsible_hit_areas = Vec::new();

    if state.transcript.messages.is_empty() {
        state
            .transcript
            .search
            .clear_matches(state.transcript.render_cache.content_generation());
        // The welcome screen renders through its own cache so its text is
        // selectable and copyable exactly like transcript content.
        let lines = build_welcome_lines(state, theme, width, visible_height);
        let welcome_message = [ChatMessage::System {
            text: String::new(),
            expanded: false,
        }];
        // Invalidating only makes the cache look at the entry again; it
        // rebuilds it when the revision or the width differs. So the revision
        // is the content itself: the mode, the model, and the layout (which
        // follows the height) change at any width.
        let welcome_revisions = [{
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            lines.hash(&mut hasher);
            hasher.finish()
        }];
        state.transcript.welcome_render_cache.invalidate(0);
        state.transcript.welcome_render_cache.prepare(
            &welcome_message,
            &welcome_revisions,
            TranscriptRenderContext::new(theme, width, state.tick, false),
            |_, _, _, _, _, _| lines.clone(),
        );
        let requested_scroll = if state.viewport.auto_scroll {
            usize::MAX
        } else {
            state.viewport.scroll_offset
        };
        let viewport =
            state
                .transcript
                .welcome_render_cache
                .viewport(0, requested_scroll, visible_height);
        state.viewport.total_lines = viewport.total_height;
        state.viewport.visible_height = visible_height;
        state.viewport.scroll_offset = viewport.scroll_offset;
        state.viewport.viewport_base_row = viewport.base_row;
        let lines = apply_transcript_overlays(
            viewport.lines,
            &state.transcript.search,
            state.viewport.selection,
            viewport.base_row,
            theme,
        );
        frame.render_widget(viewport_paragraph(lines), area);
        return;
    }

    let mut requested_scroll = if state.viewport.auto_scroll {
        usize::MAX
    } else {
        state.viewport.scroll_offset
    };
    let live_start = state
        .transcript
        .flushed_count
        .min(state.transcript.messages.len());
    let messages = &state.transcript.messages;
    let revisions = &state.transcript.message_revisions;
    let highlights = state.edit_highlights.applied();
    {
        let cache = &mut state.transcript.render_cache;
        let outcome = cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(theme, width, state.tick, false).with_reflow_window(
                live_start,
                requested_scroll,
                visible_height,
            ),
            |index, message, theme, width, tick, force_expand| {
                let refined = AppState::refined_diff_styles_for_message(
                    revisions, highlights, index, message,
                );
                let previous = index.checked_sub(1).and_then(|i| messages.get(i));
                build_lines_for_message_after(
                    previous,
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    refined,
                )
            },
        );
        requested_scroll = outcome.adjusted_scroll.unwrap_or(requested_scroll);
    }
    state.refresh_transcript_search();
    let viewport =
        state
            .transcript
            .render_cache
            .viewport(live_start, requested_scroll, visible_height);
    state.viewport.total_lines = viewport.total_height;
    state.viewport.visible_height = visible_height;
    state.viewport.scroll_offset = viewport.scroll_offset;
    state.viewport.viewport_base_row = viewport.base_row;

    // Overlay the mouse selection on the materialized rows; the render cache
    // itself stays selection-agnostic so highlighting never invalidates it.
    let lines = apply_transcript_overlays(
        viewport.lines,
        &state.transcript.search,
        state.viewport.selection,
        viewport.base_row,
        theme,
    );

    let visible_start = viewport.base_row;
    let visible_end = visible_start.saturating_add(visible_height);
    state.image_hit_areas = state
        .transcript
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let ChatMessage::Image(image) = message else {
                return None;
            };
            let range = state.transcript.render_cache.message_row_range(index)?;
            let start = range.start.max(visible_start);
            let end = range.end.min(visible_end);
            let preview_start = range.start.saturating_add(1);
            let preview_end = preview_start.saturating_add(usize::from(
                crate::image_preview::thumbnail_preview_rows(image, width),
            ));
            let preview_rect = (preview_start < preview_end
                && preview_start >= visible_start
                && preview_end <= visible_end
                && area.width > 4)
                .then(|| {
                    Rect::new(
                        area.x.saturating_add(2),
                        area.y + preview_start.saturating_sub(visible_start) as u16,
                        area.width.saturating_sub(4).min(40),
                        preview_end.saturating_sub(preview_start) as u16,
                    )
                });
            (start < end).then(|| crate::image_preview::ImageHitArea {
                rect: Rect::new(
                    area.x,
                    area.y + start.saturating_sub(visible_start) as u16,
                    area.width,
                    end.saturating_sub(start) as u16,
                ),
                preview_rect,
                target: crate::image_preview::ImageHitTarget::Image(image.clone()),
            })
        })
        .collect();

    for (index, message) in state.transcript.messages.iter().enumerate() {
        let ChatMessage::ToolCall {
            id,
            output: Some(output),
            ..
        } = message
        else {
            continue;
        };
        let Some(range) = state.transcript.render_cache.message_row_range(index) else {
            continue;
        };
        let start = range.start.max(visible_start);
        let end = range.end.min(visible_end);
        if start >= end {
            continue;
        }
        let markers = output
            .lines()
            .filter(|line| is_tool_image_marker(line.trim()))
            .collect::<Vec<_>>();
        if markers.is_empty() {
            continue;
        }
        for row in start..end {
            if state
                .transcript
                .render_cache
                .row_text_at(row)
                .is_some_and(|text| {
                    markers.iter().any(|marker| {
                        text.trim().strip_prefix("│").unwrap_or(text.trim()).trim() == marker.trim()
                    })
                })
            {
                state
                    .image_hit_areas
                    .push(crate::image_preview::ImageHitArea {
                        rect: Rect::new(
                            area.x,
                            area.y + row.saturating_sub(visible_start) as u16,
                            area.width,
                            1,
                        ),
                        preview_rect: None,
                        target: crate::image_preview::ImageHitTarget::ToolResult {
                            call_id: id.clone(),
                        },
                    });
            }
        }
    }

    state.collapsible_hit_areas = crate::transcript_hit::collapsible_hit_areas(
        &state.transcript.messages,
        |index| state.transcript.render_cache.message_row_range(index),
        |row| state.transcript.render_cache.row_text_at(row),
        visible_start,
        visible_height,
        area,
    );

    frame.render_widget(viewport_paragraph(lines), area);
    let native_previews = state
        .image_hit_areas
        .iter()
        .filter_map(|hit| match &hit.target {
            crate::image_preview::ImageHitTarget::Image(image) => {
                hit.preview_rect.map(|rect| (rect, image.clone()))
            }
            crate::image_preview::ImageHitTarget::ToolResult { .. } => None,
        })
        .collect::<Vec<_>>();
    for (rect, image) in native_previews {
        state.image_renderer.paint_native(
            frame,
            &image,
            rect,
            crate::image_preview::ImageRenderSurface::Transcript,
            100,
            0,
            0,
        );
    }
}

/// Floating "jump to bottom" pill, shown while the user has scrolled away
/// from the tail (auto-follow disarmed). While detached it doubles as an
/// unread indicator: messages landing below bump `unseen_messages`. Clicking
/// it re-arms follow and clears the count.
///
/// Drawn from `render()` after both the transcript and the input row are on
/// screen, so it can sit on top of whichever is showing: right-aligned on
/// the composer's (or another input widget's) top rule, or — only when the
/// input row is hidden entirely (approval / plan-approval dialogs) — centered
/// on the transcript's last row, same as before. A live copy notice on the
/// composer rule wins over the pill for that frame rather than sharing cells.
fn render_jump_to_bottom_pill(frame: &mut Frame, state: &mut AppState, theme: &Theme) {
    let detached =
        !state.viewport.auto_scroll && state.viewport.total_lines > state.viewport.visible_height;
    if !detached || state.copy_notice_at(std::time::Instant::now()).is_some() {
        return;
    }
    let label = match state.viewport.unseen_messages {
        0 => " Jump to bottom (click) ↓ ".to_string(),
        1 => " 1 new message (click) ↓ ".to_string(),
        count => format!(" {count} new messages (click) ↓ "),
    };
    let pill_width = UnicodeWidthStr::width(label.as_str()) as u16;
    let pill = if let Some(input_area) = state.viewport.input_area {
        (input_area.height >= 3 && pill_width + 2 < input_area.width).then(|| Rect {
            x: input_area.x + input_area.width - pill_width - 2,
            y: input_area.y,
            width: pill_width,
            height: 1,
        })
    } else {
        state.viewport.transcript_area.and_then(|area| {
            (area.height > 0 && area.width >= pill_width).then(|| Rect {
                x: area.x + (area.width - pill_width) / 2,
                y: area.y + area.height - 1,
                width: pill_width,
                height: 1,
            })
        })
    };
    let Some(pill) = pill else {
        return;
    };
    frame.render_widget(Clear, pill);
    frame.render_widget(
        Paragraph::new(Span::styled(label, theme.selection_style().fg(theme.text))),
        pill,
    );
    state.viewport.jump_to_bottom_area = Some(pill);
}

/// A short, centered notice shown instead of a full-height panel when there
/// is nothing to list yet, so an empty view doesn't pad a whole screen of
/// blank space under a single sentence.
fn render_empty_tasks_notice(frame: &mut Frame, area: Rect, theme: &Theme, title: &str) {
    let width = 64u16.min(area.width.saturating_sub(4));
    let inner_width = usize::from(width.saturating_sub(4));
    let mut content = vec![Line::from("")];
    content.extend(
        wrap_text(
            "No tasks yet · they appear here when background work starts",
            inner_width,
        )
        .into_iter()
        .map(|row| Line::from(Span::styled(row, theme.muted_style()))),
    );
    content.push(Line::from(Span::styled("Esc back", theme.muted_style())));

    let popup = crate::chrome::dialog_rect(area, width, content.len() as u16, 9);
    frame.render_widget(Clear, popup);
    let block = crate::chrome::panel_block(theme, title, theme.border);
    frame.render_widget(
        Paragraph::new(content)
            .alignment(HorizontalAlignment::Center)
            .block(block),
        popup,
    );
}

fn render_workflows_panel(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    let selected_index = state.workflow_selected_index();
    let task_rows = state.workflow_visible_tasks();

    if task_rows.is_empty() {
        render_empty_tasks_notice(frame, area, theme, "Tasks");
        return;
    }

    let block = crate::chrome::panel_block(theme, "Tasks", theme.border);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // One hint row + one header row + task rows. The selected workflow expands into
    // phase and per-agent rows so the panel can act as a lightweight dashboard.
    let hint_h: u16 = 1;
    let header_h: u16 = 1;
    let row_h: u16 = 2;
    let mut constraints = vec![Constraint::Length(hint_h), Constraint::Length(header_h)];
    constraints.extend(task_rows.iter().enumerate().map(|(index, row)| {
        let task = row.task;
        let detail_rows = if index == selected_index {
            workflow_metadata_row_count(task)
                + workflow_phase_detail_rows(task).len() as u16
                + workflow_agent_row_count(task)
        } else {
            0
        };
        Constraint::Length(row_h.saturating_add(detail_rows))
    }));
    constraints.push(Constraint::Min(0));
    let rows = Layout::vertical(constraints).split(inner);

    let selected_task = state.selected_workflow_task();
    frame.render_widget(
        Paragraph::new(workflow_panel_action_hint(selected_task, theme)),
        rows[0],
    );

    let header = Paragraph::new(Line::from(vec![
        Span::styled(" Name", Style::default().fg(theme.muted)),
        Span::styled("   Type", Style::default().fg(theme.muted)),
        Span::styled("       Status", Style::default().fg(theme.muted)),
        Span::styled("      Detail", Style::default().fg(theme.muted)),
    ]));
    frame.render_widget(header, rows[1]);

    for (index, row) in task_rows.iter().enumerate() {
        let task = row.task;
        let row_area = rows[index + 2];
        let selected = index == selected_index;
        let marker = if selected { ">" } else { " " };
        let tree_indent = "  ".repeat(row.depth);
        let tree_marker = match (row.has_children, row.expanded) {
            (true, true) => "v ",
            (true, false) => "> ",
            (false, _) => "  ",
        };
        let name = task.name.as_deref().unwrap_or(task.description.as_str());
        let task_type = task_type_label(task);
        let status = task_status_label(task.status);
        let status_color = task_status_color(task.status, theme);
        let detail = task_detail_label(task);
        let name_style = if selected {
            Style::default()
                .fg(theme.border)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };

        // Split the row into a label line, a gauge line, and optional agent rows.
        let mut row_constraints = vec![Constraint::Length(1), Constraint::Length(1)];
        let metadata_rows = if selected {
            workflow_metadata_rows(task, theme)
        } else {
            Vec::new()
        };
        if selected {
            row_constraints.extend(metadata_rows.iter().map(|_| Constraint::Length(1)));
            row_constraints.extend(
                workflow_phase_detail_rows(task)
                    .iter()
                    .map(|_| Constraint::Length(1)),
            );
            for _agent in &task.workflow_agents {
                row_constraints.push(Constraint::Length(1));
            }
        }
        let parts = Layout::vertical(row_constraints).split(row_area);

        let label = Paragraph::new(Line::from(vec![
            Span::styled(
                format!("{marker} {tree_indent}{tree_marker}{name}"),
                name_style,
            ),
            Span::styled("  ", Style::default()),
            Span::styled(task_type, Style::default().fg(theme.muted)),
            Span::styled("  ", Style::default()),
            Span::styled(status.to_string(), Style::default().fg(status_color)),
            Span::styled(format!("  {detail}"), Style::default().fg(theme.muted)),
        ]));
        frame.render_widget(label, parts[0]);

        // Gauge ratio reflects lifecycle, not fabricated progress: terminal
        // states fill the bar, queued/paused stay empty, and a running task
        // shows a tick-driven activity pulse. The status word stays in the
        // label so a moving bar can't be misread as a real percentage.
        let ratio = workflow_gauge_ratio(task.status, state.tick);
        let gauge = Gauge::default()
            .gauge_style(Style::default().fg(status_color).bg(theme.muted))
            .ratio(ratio)
            .label(Span::styled(
                workflow_gauge_label(task.status),
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
            ));
        frame.render_widget(gauge, parts[1]);

        if selected {
            let phase_rows = workflow_phase_detail_rows(task);
            for (metadata_index, line) in metadata_rows.iter().enumerate() {
                frame.render_widget(Paragraph::new(line.clone()), parts[metadata_index + 2]);
            }
            let detail_offset = metadata_rows.len() + 2;
            for (phase_index, phase) in phase_rows.iter().enumerate() {
                let line = Paragraph::new(workflow_phase_row_label(phase, theme));
                frame.render_widget(line, parts[detail_offset + phase_index]);
            }
            let mut agent_row_index = detail_offset + phase_rows.len();
            for agent in &task.workflow_agents {
                let line = Paragraph::new(agent_row_label(agent, theme));
                frame.render_widget(line, parts[agent_row_index]);
                agent_row_index += 1;
            }
        }
    }
}

fn workflow_panel_action_hint<'a>(
    selected_task: Option<&BackgroundTaskSummary>,
    theme: &Theme,
) -> Line<'a> {
    let mut spans = vec![Span::styled(
        " ↑↓ select · ← collapse · → expand",
        Style::default().fg(theme.muted),
    )];
    if selected_task.is_some_and(is_approval_actionable_task) {
        spans.push(Span::styled(
            " · Enter approve",
            Style::default().fg(theme.muted),
        ));
    } else if selected_task.is_some_and(is_transcript_readable_task) {
        spans.push(Span::styled(
            " · Enter transcript",
            Style::default().fg(theme.muted),
        ));
    }
    if selected_task.is_some_and(is_stoppable_task) {
        spans.push(Span::styled(" · s stop", Style::default().fg(theme.muted)));
    }
    if selected_task.is_some_and(is_foregroundable_task) {
        spans.push(Span::styled(
            " · f foreground",
            Style::default().fg(theme.muted),
        ));
    }
    spans.push(Span::styled(
        " · Esc close",
        Style::default().fg(theme.muted),
    ));
    Line::from(spans)
}

fn is_approval_actionable_task(task: &BackgroundTaskSummary) -> bool {
    task.status == TaskStatus::ApprovalRequired && task.pending_tool_call.is_some()
}

fn is_transcript_readable_task(task: &BackgroundTaskSummary) -> bool {
    task.task_type == TaskType::Subagent && task.publication_revision.is_some()
}

fn is_stoppable_task(task: &BackgroundTaskSummary) -> bool {
    !matches!(
        task.status,
        TaskStatus::Completed
            | TaskStatus::Failed
            | TaskStatus::Blocked
            | TaskStatus::Cancelled
            | TaskStatus::Stopped
    )
}

fn is_foregroundable_task(task: &BackgroundTaskSummary) -> bool {
    task.task_type == TaskType::MainSession
        && task.status == TaskStatus::Running
        && task.is_backgrounded
}

fn render_agents_panel(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    let showing_transcript = state.task_transcript().is_some();
    let title = if showing_transcript {
        "Agent Transcript"
    } else {
        "Tasks Workspace"
    };

    if !showing_transcript && state.agent_rows().is_empty() {
        render_empty_tasks_notice(frame, area, theme, title);
        return;
    }

    let block = crate::chrome::panel_block(theme, title, theme.border);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if showing_transcript {
        render_agent_transcript(frame, inner, state, theme);
        return;
    }

    let rows = state.agent_rows();

    if inner.height < 3 || inner.width == 0 {
        return;
    }

    let selected_index = state.agent_selected_index().min(rows.len() - 1);
    let selected = rows[selected_index];
    let summary = agent_workspace_summary_line(&rows, theme);
    let hint = agent_workspace_action_hint(selected, theme, state);
    let focus_lines =
        agent_workspace_focus_lines(selected, theme, inner.width as usize, state.tick);
    let fixed_height = 2_u16;
    let max_focus_height = inner.height.saturating_sub(fixed_height + 1);
    let focus_height = (focus_lines.len() as u16).min(max_focus_height);
    let list_height = inner
        .height
        .saturating_sub(fixed_height)
        .saturating_sub(focus_height);
    let areas = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(list_height),
        Constraint::Length(focus_height),
    ])
    .split(inner);

    frame.render_widget(Paragraph::new(summary), areas[0]);
    frame.render_widget(Paragraph::new(hint), areas[1]);

    if list_height > 0 {
        let item_width = inner.width.saturating_sub(3) as usize;
        let items = rows
            .iter()
            .copied()
            .map(|row| agent_workspace_list_item(row, theme, item_width, state.tick))
            .collect::<Vec<_>>();
        let list = List::new(items).highlight_symbol("› ").highlight_style(
            theme
                .selection_style()
                .fg(theme.text)
                .add_modifier(Modifier::BOLD),
        );
        let mut list_state = ListState::default();
        list_state.select(Some(selected_index));
        frame.render_stateful_widget(list, areas[2], &mut list_state);
        let list_area = areas[2];
        state.agent_hit_areas.extend(
            (list_state.offset()..rows.len())
                .take(usize::from(list_area.height))
                .enumerate()
                .map(|(row, index)| AgentHitArea {
                    rect: Rect::new(list_area.x, list_area.y + row as u16, list_area.width, 1),
                    target: AgentHitTarget::WorkspaceRow(index),
                }),
        );
    }

    if focus_height > 0 {
        frame.render_widget(
            Paragraph::new(
                focus_lines
                    .into_iter()
                    .take(focus_height as usize)
                    .collect::<Vec<_>>(),
            ),
            areas[3],
        );
    }
}

fn render_agent_transcript(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let Some(view) = state.task_transcript() else {
        return;
    };
    let task = state
        .workflow_tasks()
        .iter()
        .find(|task| task.id == view.request.task_id);
    let task_name = task
        .map(|task| task.name.as_deref().unwrap_or(task.description.as_str()))
        .unwrap_or(view.request.task_id.as_str());
    let mut lines = Vec::new();
    match view.result.as_ref() {
        None => {
            lines.push(Line::from(Span::styled(
                format!(" Esc back · {task_name}"),
                Style::default().fg(theme.muted),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Loading safe transcript checkpoint...",
                Style::default().fg(theme.warning),
            )));
        }
        Some(TaskTranscriptResult::Found(snapshot)) => {
            let lifecycle = if snapshot.complete {
                "complete"
            } else {
                "live"
            };
            lines.push(Line::from(vec![
                Span::styled(" Esc back", Style::default().fg(theme.muted)),
                Span::styled(
                    format!(" · {task_name}"),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " · checkpoint {} · turn {} · {lifecycle}",
                        snapshot.checkpoint_revision, snapshot.turn
                    ),
                    Style::default().fg(theme.muted),
                ),
            ]));
            lines.push(Line::from(Span::styled(
                format!(
                    " {} tool calls · {}",
                    snapshot.usage.tool_calls,
                    format_elapsed_compact(snapshot.usage.wall_time_ms / 1_000)
                ),
                Style::default().fg(theme.muted),
            )));
            lines.push(Line::from(""));
            for item in &snapshot.items {
                match item {
                    TaskTranscriptItem::User { content } => push_agent_transcript_text(
                        &mut lines,
                        "you › ",
                        content.as_str(),
                        theme.text,
                    ),
                    TaskTranscriptItem::Assistant { content } => push_agent_transcript_text(
                        &mut lines,
                        "agent › ",
                        content.as_str(),
                        theme.text,
                    ),
                    TaskTranscriptItem::ToolCall { name, .. } => lines.push(Line::from(vec![
                        Span::styled("tool ↗ ", Style::default().fg(theme.warning)),
                        Span::styled(name.as_str().to_string(), Style::default().fg(theme.text)),
                    ])),
                    TaskTranscriptItem::ToolResult {
                        content, status, ..
                    } => {
                        let (prefix, color) = match status {
                            TaskTranscriptToolStatus::Completed => ("tool ✓ ", theme.success),
                            TaskTranscriptToolStatus::Failed => ("tool × ", theme.error),
                            TaskTranscriptToolStatus::Denied => ("tool denied ", theme.approval),
                            TaskTranscriptToolStatus::NotImplemented => {
                                ("tool unsupported ", theme.warning)
                            }
                            TaskTranscriptToolStatus::Cancelled => ("tool cancelled ", theme.muted),
                            TaskTranscriptToolStatus::Indeterminate => {
                                ("tool indeterminate ", theme.warning)
                            }
                        };
                        let terminal =
                            crate::terminal_output::terminal_output_display(content.as_str());
                        let text = terminal
                            .as_ref()
                            .map_or(content.as_str(), |terminal| terminal.output.as_str());
                        push_agent_transcript_text(&mut lines, prefix, text, color);
                    }
                }
            }
        }
        // A running agent has no checkpoint until its first step settles;
        // until then its live activity is all there is to show. A child on a
        // thread of this process keeps no checkpoints at all.
        Some(TaskTranscriptResult::Unavailable(_))
            if task.is_some_and(|task| task.status.is_active()) =>
        {
            lines.push(Line::from(Span::styled(
                format!(" Esc back · {task_name}"),
                Style::default().fg(theme.muted),
            )));
            lines.push(Line::from(""));
            let heading = if task.is_some_and(|task| task.subagent_child_thread_id.is_some()) {
                " Live activity"
            } else {
                " No transcript checkpoint yet · one appears after the agent's first step"
            };
            lines.push(Line::from(Span::styled(
                heading,
                Style::default().fg(theme.warning),
            )));
            lines.push(Line::from(""));
            let history = task
                .map(|task| task.subagent_activity_history.as_slice())
                .unwrap_or_default();
            for entry in history.iter().rev().take(12).rev() {
                let turn = entry
                    .turn
                    .map(|turn| format!(" · turn {turn}"))
                    .unwrap_or_default();
                lines.push(Line::from(Span::styled(
                    format!(" {}{turn}", entry.activity),
                    Style::default().fg(theme.text),
                )));
            }
        }
        Some(TaskTranscriptResult::NotFound(error))
        | Some(TaskTranscriptResult::Invalid(error))
        | Some(TaskTranscriptResult::Stale(error))
        | Some(TaskTranscriptResult::Unavailable(error)) => {
            lines.push(Line::from(Span::styled(
                format!(" Esc back · {task_name}"),
                Style::default().fg(theme.muted),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!(" Transcript unavailable · {}", error.message),
                Style::default().fg(theme.error),
            )));
            if let Some(current_revision) = error.current_revision {
                lines.push(Line::from(Span::styled(
                    format!(" Current task revision: {current_revision}"),
                    Style::default().fg(theme.muted),
                )));
            }
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((state.task_transcript_scroll(), 0)),
        area,
    );
}

fn push_agent_transcript_text<'a>(
    lines: &mut Vec<Line<'a>>,
    prefix: &str,
    content: &str,
    color: Color,
) {
    let content = crate::terminal_output::printable_output(content);
    let mut content_lines = content.lines();
    if let Some(first) = content_lines.next() {
        lines.push(Line::from(vec![
            Span::styled(prefix.to_string(), Style::default().fg(color)),
            Span::styled(first.to_string(), Style::default().fg(color)),
        ]));
    }
    let indent = " ".repeat(prefix.chars().count());
    lines.extend(content_lines.map(|line| {
        Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(line.to_string(), Style::default().fg(color)),
        ])
    }));
}

fn agent_workspace_summary_line<'a>(rows: &[AgentWorkspaceRow<'_>], theme: &Theme) -> Line<'a> {
    let active = rows.iter().filter(|row| row.is_active()).count();
    let attention = rows.iter().filter(|row| row.requires_attention()).count();
    let noun = if rows.len() == 1 { "task" } else { "tasks" };
    let mut spans = vec![
        Span::styled(
            format!(" {} {noun}", rows.len()),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {active} active"),
            Style::default().fg(theme.muted),
        ),
    ];
    if attention > 0 {
        spans.push(Span::styled(
            format!(" · {} approval", counted(attention, "needs", "need")),
            Style::default().fg(theme.approval),
        ));
    }
    Line::from(spans)
}

fn agent_workspace_action_hint<'a>(
    row: AgentWorkspaceRow<'_>,
    theme: &Theme,
    state: &AppState,
) -> Line<'a> {
    let mut text = " Esc close · ↑↓ select".to_string();
    match row {
        AgentWorkspaceRow::Subagent { task, .. } => {
            if task.publication_revision.is_some() {
                if crate::agent_workspace_actions::agent_open_target(state, task)
                    != crate::agent_workspace_actions::AgentOpenTarget::Panel
                {
                    text.push_str(" · Enter open conversation");
                } else {
                    text.push_str(" · Enter transcript");
                }
            }
            if is_stoppable_task(task) {
                text.push_str(" · s stop");
            }
            if task
                .continuation
                .as_ref()
                .is_some_and(|continuation| continuation.resumable && !continuation.indeterminate)
            {
                text.push_str(" · r resume · R retry · /task-follow-up");
            }
        }
        AgentWorkspaceRow::BackgroundTask { task, .. } => {
            if task.task_type == TaskType::Workflow {
                text.push_str(" · workflow controls in /workflows");
            } else if is_stoppable_task(task) {
                text.push_str(" · s stop");
            }
        }
        AgentWorkspaceRow::WorkflowAgent { .. } => {
            text.push_str(" · workflow-owned · read only");
        }
    }
    Line::from(Span::styled(text, Style::default().fg(theme.muted)))
}

fn agent_workspace_list_item<'a>(
    row: AgentWorkspaceRow<'_>,
    theme: &Theme,
    width: usize,
    tick: u64,
) -> ListItem<'a> {
    let (name, status, detail, color, running) = match row {
        AgentWorkspaceRow::Subagent { task, .. } => {
            let name = task.name.as_deref().unwrap_or(task.description.as_str());
            let detail = match live_activity(task) {
                Some(activity) => format!("subagent · {activity}"),
                None if is_live(task) => "subagent · waiting for activity".to_string(),
                None => "subagent".to_string(),
            };
            (
                name.to_string(),
                task_status_label(task.status).to_string(),
                detail,
                task_status_color(task.status, theme),
                task.status == TaskStatus::Running,
            )
        }
        AgentWorkspaceRow::BackgroundTask { task, .. } => {
            let name = task.name.as_deref().unwrap_or(task.description.as_str());
            let kind = task_type_label(task);
            let detail = match live_activity(task).or(task.tool.as_deref()) {
                Some(activity) if is_live(task) => format!("{kind} · {activity}"),
                _ if is_live(task) => format!("{kind} · waiting for activity"),
                _ => kind.to_string(),
            };
            (
                name.to_string(),
                task_status_label(task.status).to_string(),
                detail,
                task_status_color(task.status, theme),
                task.status == TaskStatus::Running,
            )
        }
        AgentWorkspaceRow::WorkflowAgent { workflow, agent } => {
            let workflow_name = workflow
                .name
                .as_deref()
                .unwrap_or(workflow.description.as_str());
            let team = agent
                .team
                .as_deref()
                .map(|team| format!("team {team} · "))
                .unwrap_or_default();
            (
                format!("{workflow_name} / {}", agent.call_path),
                workflow_agent_status_label(agent.status).to_string(),
                format!("{team}attempt {}/{}", agent.attempt, agent.max_attempts),
                workflow_agent_status_color(agent.status, theme),
                agent.status == WorkflowAgentStatus::Running,
            )
        }
    };
    let icon = if running { spinner_frame(tick) } else { "●" };
    let text = truncate_to_display_width(&format!("{icon} {name} · {status} · {detail}"), width);
    ListItem::new(Line::from(Span::styled(text, Style::default().fg(color))))
}

fn agent_workspace_focus_lines<'a>(
    row: AgentWorkspaceRow<'_>,
    theme: &Theme,
    width: usize,
    tick: u64,
) -> Vec<Line<'a>> {
    let line = |text: String, color: Color| {
        Line::from(Span::styled(
            truncate_to_display_width(&text, width),
            Style::default().fg(color),
        ))
    };
    match row {
        AgentWorkspaceRow::Subagent { task, parent } => {
            let name = task.name.as_deref().unwrap_or(task.description.as_str());
            let parent = parent
                .map(|parent| {
                    parent
                        .name
                        .as_deref()
                        .unwrap_or(parent.description.as_str())
                })
                .unwrap_or("session");
            let mut metadata = vec![format!("parent {parent}")];
            metadata.push(format!(
                "subagent {}",
                task.agent_type.as_deref().unwrap_or("general")
            ));
            if let Some(turn) = task.subagent_turn {
                metadata.push(format!("turn {turn}"));
            }
            if let Some(usage) = task.usage {
                metadata.push(format!("{} tok", usage.total_tokens()));
            }
            metadata.push(elapsed_label(task));

            let mut lines = vec![
                line(format!(" Focus {name}"), theme.text),
                line(format!(" {}", metadata.join(" · ")), theme.muted),
            ];
            if let Some(activity) = live_activity(task) {
                let marker = if task.status == TaskStatus::Running {
                    spinner_frame(tick)
                } else {
                    "●"
                };
                lines.push(line(format!(" {marker} now {activity}"), theme.warning));
            }
            for entry in task
                .subagent_activity_history
                .iter()
                .rev()
                .take(orca_core::task_types::MAX_SUBAGENT_ACTIVITY_HISTORY)
                .rev()
            {
                let turn = entry
                    .turn
                    .map(|turn| format!(" · turn {turn}"))
                    .unwrap_or_default();
                lines.push(line(
                    format!(" · history {}{turn}", entry.activity),
                    theme.muted,
                ));
            }
            if let Some(continuation) = task.continuation.as_ref() {
                let recovery = if continuation.indeterminate {
                    format!(
                        " recovery indeterminate · revision {}",
                        continuation.revision
                    )
                } else if continuation.resumable {
                    format!(
                        " recovery resumable {} · revision {}",
                        continuation.continuation_id, continuation.revision
                    )
                } else {
                    format!(" recovery active · revision {}", continuation.revision)
                };
                lines.push(line(recovery, theme.muted));
            }
            lines
        }
        AgentWorkspaceRow::BackgroundTask { task, parent } => {
            let name = task.name.as_deref().unwrap_or(task.description.as_str());
            let parent = parent
                .map(|parent| {
                    parent
                        .name
                        .as_deref()
                        .unwrap_or(parent.description.as_str())
                })
                .unwrap_or("session");
            let mut metadata = vec![
                format!("parent {parent}"),
                task_type_label(task).to_string(),
            ];
            if let Some(usage) = task.usage {
                metadata.push(format!("{} tok", usage.total_tokens()));
            }
            metadata.push(elapsed_label(task));
            let mut lines = vec![
                line(format!(" Focus {name}"), theme.text),
                line(format!(" {}", metadata.join(" · ")), theme.muted),
            ];
            if let Some(activity) = live_activity(task) {
                lines.push(line(format!(" now {activity}"), theme.warning));
            }
            lines
        }
        AgentWorkspaceRow::WorkflowAgent { workflow, agent } => {
            let workflow_name = workflow
                .name
                .as_deref()
                .unwrap_or(workflow.description.as_str());
            let mut metadata = vec![
                format!("parent {workflow_name}"),
                "workflow agent".to_string(),
            ];
            if let Some(team) = agent.team.as_deref() {
                metadata.push(format!("team {team}"));
            }
            metadata.push(format!("attempt {}/{}", agent.attempt, agent.max_attempts));
            if let Some(usage) = agent.usage {
                metadata.push(format!("{} tok", usage.total_tokens()));
            }
            if let Some(elapsed) = agent_elapsed_label(agent) {
                metadata.push(elapsed);
            }
            vec![
                line(format!(" Focus {}", agent.call_path), theme.text),
                line(format!(" {}", metadata.join(" · ")), theme.muted),
                line(" workflow-owned · read only".to_string(), theme.muted),
            ]
        }
    }
}

fn workflow_phase_detail_rows(
    task: &BackgroundTaskSummary,
) -> Vec<&orca_core::task_types::WorkflowPhaseTaskSummary> {
    task.workflow_phases
        .iter()
        .filter(|phase| {
            phase.error.is_some()
                || phase.fallback.is_some()
                || matches!(
                    phase.status,
                    WorkflowRunStatus::Failed
                        | WorkflowRunStatus::Cancelled
                        | WorkflowRunStatus::Stopped
                )
        })
        .collect()
}

const TASK_DETAIL_MAX_LINES: usize = 3;
const TASK_DETAIL_MAX_CHARS: usize = 120;

fn workflow_metadata_row_count(task: &BackgroundTaskSummary) -> u16 {
    u16::from(task.workflow_run_id.is_some())
        + u16::from(task.workflow_script_path.is_some())
        + u16::from(task.workflow_launch_input.is_some())
        + u16::from(task.workflow_failure_count > 0)
        + u16::from(task.workflow_final_summary.is_some())
        + task
            .result
            .as_deref()
            .map(task_detail_line_count)
            .unwrap_or_default() as u16
        + visible_task_error(task)
            .map(task_detail_line_count)
            .unwrap_or_default() as u16
}

fn workflow_agent_row_count(task: &BackgroundTaskSummary) -> u16 {
    task.workflow_agents.len().min(u16::MAX as usize) as u16
}

fn workflow_metadata_rows<'a>(task: &BackgroundTaskSummary, theme: &Theme) -> Vec<Line<'a>> {
    let mut rows = Vec::new();
    if let Some(run_id) = &task.workflow_run_id {
        rows.push(Line::from(vec![
            Span::styled("    run ", Style::default().fg(theme.muted)),
            Span::styled(run_id.clone(), Style::default().fg(theme.text)),
        ]));
    }
    if let Some(script_path) = &task.workflow_script_path {
        rows.push(Line::from(vec![
            Span::styled("    script ", Style::default().fg(theme.muted)),
            Span::styled(script_path.clone(), Style::default().fg(theme.text)),
        ]));
    }
    if let Some(launch_input) = &task.workflow_launch_input {
        rows.push(Line::from(vec![
            Span::styled("    launch ", Style::default().fg(theme.muted)),
            Span::styled(
                workflow_launch_input_label(launch_input),
                Style::default().fg(theme.text),
            ),
        ]));
    }
    if task.workflow_failure_count > 0 {
        rows.push(Line::from(vec![
            Span::styled("    failures ", Style::default().fg(theme.muted)),
            Span::styled(
                task.workflow_failure_count.to_string(),
                Style::default().fg(theme.error),
            ),
        ]));
    }
    if let Some(summary) = &task.workflow_final_summary {
        rows.push(Line::from(vec![
            Span::styled("    final ", Style::default().fg(theme.muted)),
            Span::styled(summary.clone(), Style::default().fg(theme.text)),
        ]));
    }
    if let Some(result) = &task.result {
        rows.extend(task_detail_text_rows(
            "result",
            result,
            Style::default().fg(theme.success),
            Style::default().fg(theme.text),
        ));
    }
    if let Some(error) = visible_task_error(task) {
        rows.extend(task_detail_text_rows(
            "error",
            error,
            Style::default().fg(theme.error),
            Style::default().fg(theme.error),
        ));
    }
    rows
}

fn task_detail_line_count(text: &str) -> usize {
    text.lines().count().max(1).min(TASK_DETAIL_MAX_LINES)
}

fn visible_task_error(task: &BackgroundTaskSummary) -> Option<&str> {
    task.error
        .as_deref()
        .filter(|_| task.task_type != TaskType::Subagent || task.status != TaskStatus::Cancelled)
}

fn task_detail_text_rows<'a>(
    label: &str,
    text: &str,
    label_style: Style,
    text_style: Style,
) -> Vec<Line<'a>> {
    let mut lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push("");
    }
    let truncated = lines.len() > TASK_DETAIL_MAX_LINES;
    lines.truncate(TASK_DETAIL_MAX_LINES);

    let prefix = format!("    {label} ");
    let continuation_prefix = " ".repeat(prefix.chars().count());
    let last_index = lines.len().saturating_sub(1);

    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let prefix_text = if index == 0 {
                prefix.clone()
            } else {
                continuation_prefix.clone()
            };
            let mut detail = clamp_label(line, TASK_DETAIL_MAX_CHARS);
            if truncated && index == last_index && !detail.ends_with('…') {
                detail.push('…');
            }
            Line::from(vec![
                Span::styled(prefix_text, label_style),
                Span::styled(detail, text_style),
            ])
        })
        .collect()
}

fn workflow_launch_input_label(input: &orca_core::workflow_types::WorkflowInput) -> String {
    let mut parts = Vec::new();
    if let Some(draft_id) = input.draft_id.as_deref() {
        parts.push(format!("draftId={draft_id}"));
    }
    if let Some(name) = input.name.as_deref() {
        parts.push(format!("name={name}"));
    }
    if let Some(script_path) = input.script_path.as_deref() {
        parts.push(format!("scriptPath={script_path}"));
    }
    if let Some(resume_from) = input.resume_from_run_id.as_deref() {
        parts.push(format!("resumeFrom={resume_from}"));
    }
    if let Some(args) = &input.args {
        parts.push(format!("args={args}"));
    }
    if parts.is_empty() {
        "inline script".to_string()
    } else {
        parts.join(" ")
    }
}

/// Truthful gauge fill for a workflow lifecycle state.
///
/// We don't have a completed-phase count in the task model, so we never
/// invent a percentage. Terminal states fill the bar; queued/paused are
/// empty; running animates a bounded pulse from the UI tick.
fn workflow_gauge_ratio(status: TaskStatus, tick: u64) -> f64 {
    match status {
        TaskStatus::Completed => 1.0,
        TaskStatus::Failed | TaskStatus::Blocked | TaskStatus::Cancelled => 1.0,
        TaskStatus::Queued
        | TaskStatus::Paused
        | TaskStatus::Stopped
        | TaskStatus::ApprovalRequired => 0.0,
        TaskStatus::Running | TaskStatus::Stopping => {
            // Triangle wave in [0.15, 0.85] so the bar visibly breathes.
            let period = 20u64;
            let phase = (tick % period) as f64 / period as f64;
            let tri = if phase < 0.5 {
                phase * 2.0
            } else {
                2.0 - phase * 2.0
            };
            0.15 + tri * 0.7
        }
    }
}

fn workflow_gauge_label(status: TaskStatus) -> String {
    match status {
        TaskStatus::Completed => "done".to_string(),
        TaskStatus::Blocked => "blocked".to_string(),
        TaskStatus::Failed => "failed".to_string(),
        TaskStatus::ApprovalRequired => "approval required".to_string(),
        TaskStatus::Cancelled => "cancelled".to_string(),
        TaskStatus::Queued => "queued".to_string(),
        TaskStatus::Paused => "paused".to_string(),
        TaskStatus::Stopped => "stopped".to_string(),
        TaskStatus::Running => "running…".to_string(),
        TaskStatus::Stopping => "stopping…".to_string(),
    }
}

fn task_type_label(task: &BackgroundTaskSummary) -> &'static str {
    match task.task_type {
        TaskType::MainSession => "session",
        TaskType::Workflow => "workflow",
        TaskType::Subagent => "subagent",
        TaskType::Shell => "shell",
        TaskType::Monitor => "monitor",
    }
}

fn task_detail_label(task: &BackgroundTaskSummary) -> String {
    let detail = match task.task_type {
        TaskType::Workflow => workflow_progress_label(task),
        TaskType::Subagent => subagent_progress_label(task),
        TaskType::MainSession
            if task.is_backgrounded && task.status == TaskStatus::ApprovalRequired =>
        {
            if let Some(tool) = task.tool.as_deref() {
                return format!("waiting on {tool} • backgrounded • {}", elapsed_label(task));
            }
            format!("backgrounded • {}", elapsed_label(task))
        }
        TaskType::MainSession if task.is_backgrounded => {
            format!("backgrounded • {}", elapsed_label(task))
        }
        TaskType::MainSession | TaskType::Shell | TaskType::Monitor => elapsed_label(task),
    };

    let mut visibility = Vec::new();
    if task.retry_count > 0 {
        visibility.push(format!("retried {}", task.retry_count));
    }
    if task.output_truncated {
        visibility.push("output truncated".to_string());
    }
    if visibility.is_empty() {
        detail
    } else {
        format!("{detail} • {}", visibility.join(" • "))
    }
}

fn workflow_progress_label(task: &BackgroundTaskSummary) -> String {
    let total_phases = task.phase_count.unwrap_or_default();
    let Some(progress) = task.workflow_progress else {
        return match task.phase_count {
            Some(count) => counted(count, "phase", "phases"),
            None => "phases -".to_string(),
        };
    };

    let mut parts = vec![format!(
        "agents {}/{}",
        progress.completed_agents, progress.total_agents
    )];
    if progress.running_agents > 0 {
        parts.push(format!("running {}", progress.running_agents));
    }
    if progress.failed_agents > 0 {
        parts.push(format!("failed {}", progress.failed_agents));
    }

    let phase_total = if total_phases == 0 {
        progress
            .completed_phases
            .saturating_add(progress.running_phases)
            .saturating_add(progress.failed_phases)
    } else {
        total_phases
    };
    parts.push(format!(
        "phases {}/{}",
        progress.completed_phases, phase_total
    ));
    parts.join(", ")
}

fn agent_row_label<'a>(agent: &WorkflowAgentTaskSummary, theme: &Theme) -> Line<'a> {
    let status = workflow_agent_status_label(agent.status);
    let status_color = workflow_agent_status_color(agent.status, theme);
    let attempt = format!("attempt {}/{}", agent.attempt, agent.max_attempts);
    let retry = if agent.previous_errors.is_empty() {
        "retry errors 0".to_string()
    } else {
        format!("retry errors {}", agent.previous_errors.len())
    };
    let team = agent
        .team
        .as_deref()
        .map(|team| format!("  team {team}"))
        .unwrap_or_default();
    let elapsed = agent_elapsed_label(agent)
        .map(|elapsed| format!("  {elapsed}"))
        .unwrap_or_default();
    let usage = agent
        .usage
        .map(|usage| {
            format!(
                "  {} tok ${:.6}",
                usage.total_tokens(),
                usage.estimated_cost_usd
            )
        })
        .unwrap_or_default();
    let error = agent
        .error
        .as_deref()
        .or_else(|| agent.previous_errors.last().map(String::as_str));
    let detail = error.map(|error| format!("  {error}")).unwrap_or_default();

    Line::from(vec![
        Span::styled("    ", Style::default()),
        Span::styled(agent.call_path.clone(), Style::default().fg(theme.text)),
        Span::styled("  ", Style::default()),
        Span::styled(status, Style::default().fg(status_color)),
        Span::styled(team, Style::default().fg(theme.muted)),
        Span::styled(format!("  {attempt}"), Style::default().fg(theme.muted)),
        Span::styled(format!("  {retry}"), Style::default().fg(theme.muted)),
        Span::styled(elapsed, Style::default().fg(theme.muted)),
        Span::styled(usage, Style::default().fg(theme.muted)),
        Span::styled(detail, Style::default().fg(theme.error)),
    ])
}

fn workflow_phase_row_label<'a>(
    phase: &orca_core::task_types::WorkflowPhaseTaskSummary,
    theme: &Theme,
) -> Line<'a> {
    let status = task_status_from_workflow_status(phase.status);
    let status_color = task_status_color(status, theme);
    let fallback = phase
        .fallback
        .as_deref()
        .map(|fallback| format!("  fallback {fallback}"))
        .unwrap_or_default();
    let error = phase
        .error
        .as_deref()
        .map(|error| format!("  {error}"))
        .unwrap_or_default();

    Line::from(vec![
        Span::styled("    phase ", Style::default().fg(theme.muted)),
        Span::styled(phase.name.clone(), Style::default().fg(theme.text)),
        Span::styled("  ", Style::default()),
        Span::styled(
            workflow_run_status_label(phase.status),
            Style::default().fg(status_color),
        ),
        Span::styled(
            format!("  agents {}", phase.agent_count),
            Style::default().fg(theme.muted),
        ),
        Span::styled(fallback, Style::default().fg(theme.muted)),
        Span::styled(error, Style::default().fg(theme.error)),
    ])
}

fn workflow_run_status_label(status: WorkflowRunStatus) -> &'static str {
    match status {
        WorkflowRunStatus::Queued => "queued",
        WorkflowRunStatus::Running => "running",
        WorkflowRunStatus::AsyncLaunched => "async",
        WorkflowRunStatus::Paused => "paused",
        WorkflowRunStatus::Stopping => "stopping",
        WorkflowRunStatus::Stopped => "stopped",
        WorkflowRunStatus::Completed => "completed",
        WorkflowRunStatus::Failed => "failed",
        WorkflowRunStatus::Cancelled => "cancelled",
    }
}

fn task_status_from_workflow_status(status: WorkflowRunStatus) -> TaskStatus {
    match status {
        WorkflowRunStatus::Queued => TaskStatus::Queued,
        WorkflowRunStatus::Running | WorkflowRunStatus::AsyncLaunched => TaskStatus::Running,
        WorkflowRunStatus::Paused => TaskStatus::Paused,
        WorkflowRunStatus::Stopping => TaskStatus::Stopping,
        WorkflowRunStatus::Stopped => TaskStatus::Stopped,
        WorkflowRunStatus::Completed => TaskStatus::Completed,
        WorkflowRunStatus::Failed => TaskStatus::Failed,
        WorkflowRunStatus::Cancelled => TaskStatus::Cancelled,
    }
}

fn workflow_agent_status_label(status: WorkflowAgentStatus) -> &'static str {
    match status {
        WorkflowAgentStatus::Pending => "pending",
        WorkflowAgentStatus::Running => "running",
        WorkflowAgentStatus::Cached => "cached",
        WorkflowAgentStatus::Completed => "completed",
        WorkflowAgentStatus::Failed => "failed",
        WorkflowAgentStatus::Cancelled => "cancelled",
    }
}

fn workflow_agent_status_color(status: WorkflowAgentStatus, theme: &Theme) -> Color {
    match status {
        WorkflowAgentStatus::Completed | WorkflowAgentStatus::Cached => theme.success,
        WorkflowAgentStatus::Failed | WorkflowAgentStatus::Cancelled => theme.error,
        WorkflowAgentStatus::Running => theme.warning,
        WorkflowAgentStatus::Pending => theme.muted,
    }
}

/// Whether a task can still be doing something: running, queued, paused,
/// stopping, or waiting on an approval.
fn is_live(task: &BackgroundTaskSummary) -> bool {
    task.status.is_active() || task.status.requires_attention()
}

/// What an agent is doing now. A finished one is doing nothing, whatever it
/// last reported.
fn live_activity(task: &BackgroundTaskSummary) -> Option<&str> {
    is_live(task)
        .then_some(task.subagent_current_activity.as_deref())
        .flatten()
}

fn subagent_progress_label(task: &BackgroundTaskSummary) -> String {
    subagent_progress_label_with_activity_limit(task, Some(32))
}

fn subagent_progress_label_with_activity_limit(
    task: &BackgroundTaskSummary,
    activity_limit: Option<usize>,
) -> String {
    let mut parts = Vec::new();
    if let Some(activity) = live_activity(task) {
        parts.push(
            activity_limit
                .map(|limit| clamp_label(activity, limit))
                .unwrap_or_else(|| activity.to_string()),
        );
    }
    if let Some(agent_type) = task.agent_type.as_deref() {
        parts.push(agent_type.to_string());
    }
    if let Some(turn) = task.subagent_turn {
        parts.push(format!("turn {turn}"));
    }
    parts.push(elapsed_label(task));
    if let Some(usage) = task.usage {
        parts.push(format!(
            "{} tok ${:.6}",
            usage.total_tokens(),
            usage.estimated_cost_usd
        ));
    }
    if let Some(continuation) = task.continuation.as_ref() {
        if continuation.indeterminate {
            parts.push("continuation indeterminate".to_string());
        } else if continuation.resumable {
            parts.push(format!(
                "resumable {}",
                clamp_label(&continuation.continuation_id, 12)
            ));
        } else {
            parts.push("continuation active".to_string());
        }
    }
    parts.join(", ")
}

fn clamp_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let clamped: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{clamped}…")
}

fn elapsed_label(task: &BackgroundTaskSummary) -> String {
    let Some(started_at_ms) = task.started_at_ms else {
        return "not started".to_string();
    };
    let end_ms = task.completed_at_ms.unwrap_or_else(current_time_ms);
    let elapsed_ms = end_ms.saturating_sub(started_at_ms);
    format!(
        "elapsed {}",
        format_elapsed_compact((elapsed_ms / 1000) as u64)
    )
}

fn agent_elapsed_label(agent: &WorkflowAgentTaskSummary) -> Option<String> {
    let started_at_ms = agent.started_at_ms?;
    let end_ms = agent.completed_at_ms.unwrap_or_else(current_time_ms);
    let elapsed_ms = end_ms.saturating_sub(started_at_ms);
    Some(format!(
        "elapsed {}",
        format_elapsed_compact((elapsed_ms / 1000) as u64)
    ))
}

fn current_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

// The terminal mark is a compact braille rendering of the same spraying whale
// used by the site icon, so the startup screen keeps the product's actual
// silhouette instead of a generic whale emoji or blob. None of these rows
// exceed `WELCOME_ART_WIDTH` display columns, and every glyph here is
// single-width, so plain character-count padding lines the art up with the
// right column without pulling in unicode-width machinery.
const WELCOME_WHALE_ART: [&str; 14] = [
    r"             ⢀⣤⣶⣶⣶⣶⣄⢀⣤⣶",
    r"           ⡠⠾⠿⠿⢿⣿⠻⠿⢻⣿⠿⠋",
    r"                 ⣿⣿",
    r"               ⢀⣀⣿⣿⡀    ⢠⡄",
    r"    ⣀⣤⣴⣶⣶⣿⣿⣿⣶⣾⣿⣿⣿⣿⠋     ⣿⣿⣶⣤⡀    ⣀⣠⣦",
    r"  ⣠⣾⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣦⣄   ⢻⣿⣿⣿⣿⣴⣿⣿⣿⣿⣿⠇",
    r"⢀⣾⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣿⣦⡀ ⠙⠻⣿⣿⣿⣿⣿⠿⠟⠁",
    r"⣼⣿⡏⠉⠉⠉⠉⠙⠛⠻⢿⣿⣿⣿⣿⣿⣿⣿⡿⠛⠻⢿⣿⣿⣷⣦⣼⣿⣿⣿",
    r"⣿⣿⣧        ⠈⠙⠿⣿⣿⣿⣿⣿⣹⡆ ⠙⢿⣿⣿⣿⣿⣿⠏",
    r"⢸⣿⣿⣆          ⠈⠻⣿⣿⣿⣿⣿⣦⣤⣴⣿⣿⣿⣿⡟",
    r" ⠻⣿⣿⣧⡀          ⠙⢿⣿⣿⣿⣿⣿⣿⣿⣿⣿⠋",
    r"  ⠙⢿⣿⣿⣶⣄⡀  ⠘⢿⣷⣦⣄  ⠙⢿⣿⣿⣿⣿⣿⣟⠁",
    r"    ⠉⠻⢿⣿⣿⣷⣶⣶⣾⣿⣿⣿⣿⣶⣤⣤⣬⣿⠿⠿⣿⣿⣿⡷⠆",
    r"       ⠈⠉⠛⠻⠿⠿⠿⠿⠿⠿⠿⠛⠋⠉",
];

/// Art column width the whale silhouette is padded to in the two-column
/// layout.
const WELCOME_ART_WIDTH: usize = 36;
/// Gap between the padded art column and the right (wordmark/status) column.
const WELCOME_COLUMN_GAP: usize = 4;
/// Below this width the whale art is dropped; only the right column renders.
const WELCOME_TEXT_ONLY_MAX_WIDTH: usize = 44;

/// The wordmark/status/tips column shown beside (or beneath) the whale art. Row `n`
/// sits beside art row `n` in the two-column layout. `text_width` bounds the cwd, the
/// one row that shrinks to fit; `wordmark` picks the ASCII-art wordmark over a one-line
/// title for windows too short for it.
fn welcome_right_column(
    state: &AppState,
    theme: &Theme,
    text_width: usize,
    wordmark: bool,
) -> Vec<Vec<Span<'static>>> {
    let whale = theme.accent_style();
    let muted = theme.muted_style();
    let text = Style::default().fg(theme.text);
    let mode = Span::styled(
        state.approval_mode.as_str().to_string(),
        Style::default().fg(approval_mode_color(state.approval_mode, theme)),
    );
    let branch = state
        .workspace_git
        .as_ref()
        .map(GitIdentity::label)
        .map(|git| format!(" · {git}"))
        .unwrap_or_default();
    let cwd_width = 48.min(text_width.saturating_sub(8 + UnicodeWidthStr::width(branch.as_str())));
    let first_tip = if state
        .first_run
        .as_ref()
        .is_some_and(|first_run| !first_run.workspace_trusted)
    {
        vec![
            Span::styled("› ", whale),
            Span::styled("/trust", muted),
            Span::styled(" to let Orca read and edit this directory", text),
        ]
    } else {
        vec![
            Span::styled("› ", whale),
            Span::styled("/resume", muted),
            Span::styled(" to continue a saved conversation", text),
        ]
    };
    let version = Span::styled(format!("  v{}", state.app_version), muted);
    let mut rows = vec![vec![]];
    if wordmark {
        rows.extend([
            vec![Span::styled("   ___                ", whale)],
            vec![Span::styled("  / _ \\ _ __ ___ __ _ ", whale)],
            vec![Span::styled(" | | | | '__/ __/ _` |", whale)],
            vec![Span::styled(" | |_| | | | (_| (_| |", whale)],
            vec![Span::styled("  \\___/|_|  \\___\\__,_|", whale), version],
        ]);
    } else {
        rows.push(vec![Span::styled("Orca", whale), version]);
    }
    rows.extend([
        vec![],
        vec![
            Span::styled("model   ", muted),
            Span::styled(displayed_model_name(&state.model_name).to_string(), text),
            Span::styled(format!(" · {} · ", state.reasoning_effort.as_str()), muted),
            mode,
        ],
        vec![
            Span::styled("cwd     ", muted),
            Span::styled(compact_cwd(&state.cwd, cwd_width), text),
            Span::styled(branch, muted),
        ],
        vec![],
        first_tip,
        vec![
            Span::styled("› ", whale),
            Span::styled("? ", muted),
            Span::styled("keys · ", text),
            Span::styled("/ ", muted),
            Span::styled("commands · ", text),
            Span::styled("@ ", muted),
            Span::styled("files · ", text),
            Span::styled("$ ", muted),
            Span::styled("skills", text),
        ],
    ]);
    rows
}

/// Builds the welcome screen: the braille whale mark beside the wordmark, current
/// model/directory status and two contextual tips. The layout is the first that fits
/// the transcript's `width` x `height`: the text beside the whale, the whale above it,
/// the text alone, and the text under a one-line title. Nothing wraps beside the whale,
/// and nothing is cut off the top of a short window.
fn build_welcome_lines<'a>(
    state: &AppState,
    theme: &Theme,
    width: usize,
    height: usize,
) -> Vec<Line<'a>> {
    let art_style = |index: usize| {
        if index < 2 {
            Style::default().fg(theme.plan_mode)
        } else {
            theme.accent_style()
        }
    };
    let row_width = |row: &[Span]| {
        row.iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum::<usize>()
    };
    // A blank row above and below every layout.
    let art_height = WELCOME_WHALE_ART.len() + 2;
    let column = 2 + WELCOME_ART_WIDTH + WELCOME_COLUMN_GAP;

    let mut lines = vec![Line::from("")];
    let beside = welcome_right_column(state, theme, width.saturating_sub(column), true);
    if height >= art_height && beside.iter().all(|row| column + row_width(row) <= width) {
        for (index, art_row) in WELCOME_WHALE_ART.iter().enumerate() {
            let padded = format!("  {art_row:<WELCOME_ART_WIDTH$}");
            let mut spans = vec![Span::styled(padded, art_style(index))];
            let art_width = 2 + UnicodeWidthStr::width(art_row.trim_end());
            spans.push(Span::raw(" ".repeat(
                column.saturating_sub(art_width.max(2 + WELCOME_ART_WIDTH)),
            )));
            spans.extend(beside.get(index).cloned().unwrap_or_default());
            lines.push(Line::from(spans));
        }
    } else {
        let text_width = width.saturating_sub(2);
        let mut rows = welcome_right_column(state, theme, text_width, true);
        let stacked = width > WELCOME_TEXT_ONLY_MAX_WIDTH && height >= art_height + rows.len();
        if stacked {
            for (index, art_row) in WELCOME_WHALE_ART.iter().enumerate() {
                lines.push(Line::from(Span::styled(
                    format!("  {art_row}"),
                    art_style(index),
                )));
            }
        } else if height < rows.len() + 1 {
            rows = welcome_right_column(state, theme, text_width, false);
        }
        // The column's first row is blank to line the wordmark up with the
        // art; without the art beside it, it only separates the art above.
        for row in rows.into_iter().skip(usize::from(!stacked)) {
            let mut spans = vec![Span::raw("  ")];
            // A tip that overflows would wrap onto a continuation row with no
            // `›` marker, so cut it at the pane edge instead.
            spans.extend(fit_welcome_row(row, text_width));
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::from(""));
    lines
}

/// Cuts a welcome row to `width` display cells, ending in an ellipsis when
/// anything was dropped. The welcome is drawn inside a paragraph that wraps, so
/// a row wider than the pane would otherwise continue on an unmarked line.
fn fit_welcome_row(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    if total <= width {
        return spans;
    }
    let budget = width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let span_width = UnicodeWidthStr::width(span.content.as_ref());
        if used + span_width <= budget {
            used += span_width;
            out.push(span);
            continue;
        }
        let room = width - used;
        if room > 0 {
            out.push(Span::styled(
                truncate_to_display_width(span.content.as_ref(), room),
                span.style,
            ));
        }
        return out;
    }
    out
}

/// Render the lines for a contiguous slice of messages. Used both to flush a settled
/// prefix into the terminal scrollback and to draw the live bottom pane, so the two
/// surfaces stay pixel-identical.
///
/// `force_expand` overrides each tool/subagent's collapsed view and renders its full
/// output. The flush path sets this so a completed tool's output is committed to the
/// immutable scrollback in full — once flushed it can never be re-expanded, so we must
/// not freeze a truncated view. The live pane passes `false` and honours the per-message
/// `expanded` flag that `e` toggles.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_lines_for_messages(
    messages: &[ChatMessage],
    theme: &Theme,
    width: usize,
    tick: u64,
    force_expand: bool,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut previous: Option<&ChatMessage> = None;
    for msg in messages {
        lines.extend(build_lines_for_message_after(
            previous,
            msg,
            theme,
            width,
            tick,
            force_expand,
            None,
        ));
        previous = Some(msg);
    }
    lines
}

/// `build_lines_for_message_after` with no preceding message: no leading
/// blank row, and a streamed `AssistantChunk` is always treated as the first
/// chunk of its turn.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_lines_for_message(
    message: &ChatMessage,
    theme: &Theme,
    width: usize,
    tick: u64,
    force_expand: bool,
    refined_diff: Option<&crate::diff_highlight::RefinedDiffStyles>,
) -> Vec<Line<'static>> {
    build_lines_for_message_after(
        None,
        message,
        theme,
        width,
        tick,
        force_expand,
        refined_diff,
    )
}

/// Whether `message` starts with a blank separator row. Decided from the
/// previous message's kind only. A message's predecessor can change when an
/// earlier message is removed (a turn collapsing tool calls, a discarded
/// attempt); `TranscriptRenderCache::retain` marks a survivor dirty whenever
/// its predecessor was dropped, so this may assume `previous` is always the
/// message immediately before `message` in the *current* transcript.
fn leading_blank(previous: Option<&ChatMessage>, message: &ChatMessage) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let previous_ends_blank = matches!(
        previous,
        ChatMessage::AssistantChunk {
            trailing_blank: true,
            ..
        }
    );
    if previous_ends_blank {
        return false;
    }
    match message {
        ChatMessage::User(_)
        | ChatMessage::Diagnostic(_)
        | ChatMessage::Error(_)
        | ChatMessage::System { .. }
        | ChatMessage::ProposedPlan(_)
        | ChatMessage::PlanUpdate { .. } => true,
        ChatMessage::Assistant(_) | ChatMessage::AssistantChunk { .. } => matches!(
            previous,
            ChatMessage::ToolCall { .. }
                | ChatMessage::Diagnostic(_)
                | ChatMessage::Error(_)
                | ChatMessage::System { .. }
                | ChatMessage::User(_)
                | ChatMessage::Image(_)
        ),
        ChatMessage::ToolCall { .. } => matches!(
            previous,
            ChatMessage::Assistant(_)
                | ChatMessage::AssistantChunk { .. }
                | ChatMessage::Reasoning { .. }
                | ChatMessage::User(_)
        ),
        ChatMessage::Reasoning { .. }
        | ChatMessage::Image(_)
        | ChatMessage::AssistantCutShort(_) => false,
    }
}

/// Whether `e` has something to show or hide on `message` at `width`: a tool
/// still running (its output is on the way), or a collapsible message whose
/// collapsed and expanded renderings differ. It asks the renderer, which is
/// what decides what a collapsed message hides.
pub(crate) fn expanding_changes_view(message: &ChatMessage, width: usize) -> bool {
    let mut flipped = message.clone();
    match &mut flipped {
        ChatMessage::ToolCall {
            status, expanded, ..
        } => {
            if matches!(status.as_str(), "running" | "receiving") {
                return true;
            }
            *expanded = !*expanded;
        }
        ChatMessage::Reasoning { expanded, .. } | ChatMessage::System { expanded, .. } => {
            *expanded = !*expanded;
        }
        _ => return false,
    }
    // Only the text is compared, so any theme will do.
    let theme = Theme::named(orca_core::config::ThemeName::Dark);
    let rows = |message: &ChatMessage| {
        build_lines_for_message_after(None, message, &theme, width, 0, false, None)
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    };
    rows(message) != rows(&flipped)
}

/// Render the lines for one message, given the message immediately before it
/// in the transcript (`None` when it opens the slice being rendered).
pub(crate) fn build_lines_for_message_after(
    previous: Option<&ChatMessage>,
    message: &ChatMessage,
    theme: &Theme,
    width: usize,
    tick: u64,
    force_expand: bool,
    refined_diff: Option<&crate::diff_highlight::RefinedDiffStyles>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if leading_blank(previous, message) {
        lines.push(Line::from(""));
    }
    append_message_lines(
        &mut lines,
        previous,
        message,
        theme,
        width,
        tick,
        force_expand,
        refined_diff,
    );
    lines
}

/// Append the rendered lines for a single chat message. Pure with respect to global
/// state: the only dynamic input is `tick`, which drives the running-tool spinner.
#[allow(clippy::too_many_arguments)]
fn append_message_lines(
    lines: &mut Vec<Line<'static>>,
    previous: Option<&ChatMessage>,
    msg: &ChatMessage,
    theme: &Theme,
    width: usize,
    tick: u64,
    force_expand: bool,
    refined_diff: Option<&crate::diff_highlight::RefinedDiffStyles>,
) {
    match msg {
        ChatMessage::User(text) => {
            let text = compact_long_text(text, width.saturating_sub(GUTTER_WIDTH).max(1), 3);
            let mut rows = text.lines();
            let first = rows.next().unwrap_or_default().to_string();
            lines.push(Line::from(vec![
                crate::chrome::gutter(theme, "›", theme.user)
                    .patch_style(Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(first, Style::default().fg(theme.user)),
            ]));
            for row in rows {
                lines.push(Line::from(vec![
                    Span::raw(GUTTER_CONTINUATION),
                    Span::styled(row.to_string(), Style::default().fg(theme.user)),
                ]));
            }
        }
        ChatMessage::Image(image) => {
            lines.extend(crate::image_preview::thumbnail_lines(image, width, theme));
        }
        ChatMessage::Reasoning { text, expanded } => {
            append_reasoning_lines(lines, text, *expanded, force_expand, width, theme);
        }
        ChatMessage::Assistant(text) => {
            // A streamed reply freezes its finished blocks into chunks and
            // keeps the still-growing tail as `Assistant`; the chunk already
            // drew the reply's bullet, so the tail only continues it.
            let first_of_turn = !matches!(previous, Some(ChatMessage::AssistantChunk { .. }));
            append_assistant_markdown(lines, text, width, theme, false, first_of_turn);
        }
        ChatMessage::AssistantChunk {
            text,
            trailing_blank,
        } => {
            let first_of_turn = !matches!(previous, Some(ChatMessage::AssistantChunk { .. }));
            append_assistant_markdown(lines, text, width, theme, *trailing_blank, first_of_turn);
        }
        ChatMessage::ProposedPlan(text) => {
            append_proposed_plan_lines(lines, text, width, theme);
        }
        ChatMessage::ToolCall {
            name,
            target,
            status,
            output,
            diff,
            kind,
            expanded,
            ..
        } => {
            let neutral_completed =
                status == "completed" && matches!(kind.as_deref(), Some("empty" | "no_matches"));
            let is_edit =
                diff.is_some() || matches!(name.as_str(), "edit" | "write_file" | "apply_patch");
            let icon = match status.as_str() {
                "completed" if is_edit => "✎",
                "completed" => "✓",
                "running" | "receiving" => spinner_frame(tick),
                "denied" | "failed" => "✗",
                "cancelled" => "×",
                "indeterminate" => "?",
                _ => "·",
            };
            let color = match status.as_str() {
                "completed" if neutral_completed => theme.muted,
                "completed" if is_edit => theme.warning,
                "completed" => theme.success,
                "running" | "receiving" => theme.warning,
                "denied" | "failed" => theme.error,
                "cancelled" | "indeterminate" => theme.warning,
                _ => theme.muted,
            };
            let status_suffix = match status.as_str() {
                "completed" | "running" | "receiving" => None,
                "cancelled" => Some("interrupted"),
                "indeterminate" => Some("state unknown"),
                other => Some(other),
            };
            // A shell result is the runtime's JSON envelope around the
            // command's output; show the output, and the envelope only where
            // it changes what the output means.
            let terminal = output
                .as_deref()
                .and_then(crate::terminal_output::terminal_output_display);
            let mut spans = vec![
                Span::raw(GUTTER_CONTINUATION),
                Span::styled(format!("{icon} "), Style::default().fg(color)),
                Span::styled(
                    tool_display_name(name).to_string(),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ),
            ];
            let used = GUTTER_WIDTH + 2 + UnicodeWidthStr::width(tool_display_name(name));
            if let Some(target) = target {
                let budget = width.saturating_sub(used + 2 + 24).max(8);
                let target = crate::terminal_output::printable_output(target);
                spans.push(Span::styled(
                    format!("  {}", truncate_to_display_width(&target, budget)),
                    theme.muted_style(),
                ));
            }
            if let Some(diff) = diff {
                let (added, removed) = diff_summary(diff);
                spans.push(Span::styled(
                    format!("  +{added} "),
                    Style::default().fg(theme.diff_add),
                ));
                spans.push(Span::styled(
                    format!("−{removed}"),
                    Style::default().fg(theme.diff_remove),
                ));
            }
            if let Some(suffix) = status_suffix {
                spans.push(Span::styled(
                    format!(" · {suffix}"),
                    Style::default().fg(color),
                ));
            }
            if let Some(note) = terminal
                .as_ref()
                .and_then(|terminal| terminal.note.as_ref())
            {
                spans.push(Span::styled(
                    format!(" · {note}"),
                    Style::default().fg(theme.warning),
                ));
            }
            lines.push(Line::from(spans));
            if let Some(terminal) = terminal.as_ref() {
                append_tool_output_lines(
                    lines,
                    &terminal.output,
                    *expanded,
                    force_expand,
                    width,
                    theme,
                );
            } else if let Some(out) = output {
                // While its arguments arrive, a script's row is any tool's:
                // its output says how much has come.
                if name == crate::script_run::SCRIPT_TOOL && status != "receiving" {
                    append_script_run_lines(lines, out, *expanded, force_expand, theme);
                } else if !is_workflow_draft_tool(name)
                    || !append_workflow_draft_preview_lines(
                        lines,
                        out,
                        *expanded,
                        force_expand,
                        theme,
                    )
                {
                    append_tool_output_lines(lines, out, *expanded, force_expand, width, theme);
                }
            }
            if let Some(diff) = diff {
                append_diff_lines(lines, diff, theme, refined_diff);
            }
        }
        ChatMessage::PlanUpdate { explanation, plan } => {
            append_archived_plan_lines(lines, explanation.as_deref(), plan, width, theme);
        }
        ChatMessage::Error(text) => {
            append_diagnostic_lines(
                lines,
                &TuiDiagnostic::from_message(DiagnosticContext::Runtime, text),
                theme,
            );
        }
        ChatMessage::AssistantCutShort(reason) => {
            let marker = match reason {
                orca_core::conversation::CutShort::Interrupted => "(interrupted)",
                orca_core::conversation::CutShort::OutputLimit => "(stopped at the output limit)",
            };
            lines.push(Line::from(vec![
                Span::raw(GUTTER_CONTINUATION),
                Span::styled(marker, theme.dim_style()),
            ]));
        }
        ChatMessage::Diagnostic(diagnostic) => {
            append_diagnostic_lines(lines, diagnostic, theme);
        }
        ChatMessage::System { text, expanded } => {
            append_system_lines(lines, text, *expanded, force_expand, width, theme);
        }
    }
}

fn append_diagnostic_lines(
    lines: &mut Vec<Line<'static>>,
    diagnostic: &TuiDiagnostic,
    theme: &Theme,
) {
    let (icon, accent) = match diagnostic.level() {
        DiagnosticLevel::Error => ("✗", theme.error),
        DiagnosticLevel::Warning => ("⚠", theme.warning),
        DiagnosticLevel::Info => ("ℹ", theme.muted),
    };
    lines.push(Line::from(vec![
        Span::raw(GUTTER_CONTINUATION),
        Span::styled(format!("{icon} "), Style::default().fg(accent)),
        Span::styled(
            diagnostic.title().to_string(),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  [{}]", diagnostic.code()), theme.dim_style()),
    ]));
    append_labeled_diagnostic_text(lines, "cause", diagnostic.detail(), theme);
    if let Some(action) = diagnostic.action() {
        append_labeled_diagnostic_text(lines, "next", action, theme);
    }
}

fn append_labeled_diagnostic_text(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    text: &str,
    theme: &Theme,
) {
    for (index, line) in text.lines().enumerate() {
        let label = if index == 0 {
            format!("      {label:<5}  ")
        } else {
            "             ".to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(label, theme.dim_style()),
            Span::styled(line.to_string(), theme.muted_style()),
        ]));
    }
}

/// Render assistant markdown with the role gutter: the first non-empty line
/// gets the `●` glyph (only when `first_of_turn`; a mid-turn streamed chunk
/// gets the plain continuation indent instead), every later non-empty line
/// gets the continuation indent, and blank paragraph-break rows stay empty.
fn append_assistant_markdown(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
    trailing_blank: bool,
    first_of_turn: bool,
) {
    let mut placed_first = false;
    for mut line in render_markdown(text, width.saturating_sub(GUTTER_WIDTH), theme) {
        if line.to_string().is_empty() {
            lines.push(line);
            continue;
        }
        let prefix = if !placed_first && first_of_turn {
            crate::chrome::gutter(theme, "●", theme.border)
        } else {
            Span::raw(GUTTER_CONTINUATION)
        };
        placed_first = true;
        line.spans.insert(0, prefix);
        lines.push(line);
    }
    if trailing_blank {
        lines.push(Line::from(""));
    }
}

/// Render a collapsed (or expanded) reasoning block: `⋯ thinking · <first line>`
/// when collapsed, the full text (still line-capped unless `force_expand`)
/// when expanded. `force_expand` is set only when flushing to the immutable
/// scrollback, where a truncated view could never be re-expanded.
fn append_reasoning_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    expanded: bool,
    force_expand: bool,
    width: usize,
    theme: &Theme,
) {
    let style = theme.muted_style().add_modifier(Modifier::ITALIC);
    let mut rows = text.lines().filter(|row| !row.trim().is_empty());
    let first = rows.next().unwrap_or_default();
    let prefix = "    ⋯ thinking · ";
    if !(expanded || force_expand) {
        let budget = width.saturating_sub(UnicodeWidthStr::width(prefix)).max(1);
        lines.push(Line::from(vec![
            Span::styled(prefix.to_string(), style),
            Span::styled(truncate_to_display_width(first, budget), style),
        ]));
        return;
    }
    lines.push(Line::from(vec![
        Span::styled(prefix.to_string(), style),
        Span::styled(first.to_string(), style),
    ]));
    let limit = if force_expand { usize::MAX } else { 11 };
    for row in rows.take(limit) {
        lines.push(Line::from(Span::styled(format!("      {row}"), style)));
    }
}

/// A system notice collapses to its first row plus a tail row, matching
/// `append_tool_output_lines`'s `└ ` convention, once it takes more than two
/// rows at `width` — counted after wrapping, so a single long line such as the
/// sandbox warning folds too — unless `expanded` or `force_expand` (the
/// scrollback flush path, which must commit every line) says otherwise. A
/// notice of one or two rows has no affordance: `transcript_hit::is_collapsible`
/// asks `system_notice_rows` the same question, so the two never disagree
/// about whether a notice is worth a hit area.
fn append_system_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    expanded: bool,
    force_expand: bool,
    width: usize,
    theme: &Theme,
) {
    let notice = system_notice_lines(text, theme.muted_style());
    let rows = notice_rows(&notice, width);
    if rows <= 2 || expanded || force_expand {
        lines.extend(notice);
        return;
    }
    let first = text.lines().next().unwrap_or_default();
    // `    ℹ ` takes six columns; the rest of the row holds the first line, cut
    // so the collapsed row never wraps into a second one.
    let budget = width.saturating_sub(GUTTER_WIDTH + 2);
    lines.push(Line::from(vec![
        Span::raw(GUTTER_CONTINUATION),
        Span::styled(
            format!("ℹ {}", truncate_to_display_width(first, budget)),
            theme.muted_style(),
        ),
    ]));
    let hidden = rows - 1;
    lines.push(Line::from(vec![
        Span::styled(TAIL_ROW.to_string(), theme.dim_style()),
        Span::styled(
            format!("+{} · click or ctrl+o to expand", line_count(hidden)),
            theme.muted_style(),
        ),
    ]));
}

/// Every line of a notice as drawn in full: `ℹ` opens the first, the rest
/// hang six columns in, under its text.
fn system_notice_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    let mut rows = text.lines();
    let first = rows.next().unwrap_or_default();
    let mut lines = vec![Line::from(vec![
        Span::raw(GUTTER_CONTINUATION),
        Span::styled(format!("ℹ {first}"), style),
    ])];
    lines.extend(rows.map(|row| Line::from(Span::styled(format!("      {row}"), style))));
    lines
}

fn notice_rows(lines: &[Line<'_>], width: usize) -> usize {
    lines
        .iter()
        .map(|line| crate::transcript_view::wrapped_row_count(line, width))
        .sum()
}

/// Rows a notice takes in full once the transcript wraps it at `width`: what
/// decides whether it collapses, for the renderer and the hit test alike.
pub(crate) fn system_notice_rows(text: &str, width: usize) -> usize {
    notice_rows(&system_notice_lines(text, Style::default()), width)
}

fn plan_panel_height(state: &AppState) -> u16 {
    match state.current_plan() {
        Some((_, plan)) => {
            let items = plan.len() as u16;
            // 2 for border, 1 for title = items + 2, capped at 10
            (items + 2).min(10)
        }
        None => 0,
    }
}

fn render_plan_panel(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    use orca_core::plan_types::PlanStatus;

    let Some((_, plan)) = state.current_plan() else {
        return;
    };

    let (title, accent) = if state.plan_update_failed() {
        ("Plan · last update failed", theme.warning)
    } else {
        ("Plan", theme.border)
    };
    let block = crate::chrome::panel_block(theme, title, accent);

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    let step_width = (inner.width as usize).saturating_sub(3);
    for item in plan {
        let (icon, color) = match item.status {
            PlanStatus::Completed => ("✓", theme.success),
            PlanStatus::InProgress => ("→", theme.warning),
            PlanStatus::Pending => ("•", theme.muted),
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {icon} "), Style::default().fg(color)),
            Span::styled(
                truncate_to_display_width(&item.step.replace('\n', " "), step_width),
                Style::default().fg(color),
            ),
        ]));
    }

    let paragraph = Paragraph::new(lines);
    frame.render_widget(paragraph, inner);
}

/// Render a finished plan as an inline checklist in the scrollback. Completed steps are dimmed and
/// struck through; the in-progress/pending steps keep their live-panel styling so the archived view
/// matches what the user saw in the bottom panel.
fn append_archived_plan_lines(
    lines: &mut Vec<Line<'static>>,
    explanation: Option<&str>,
    plan: &[orca_core::plan_types::PlanItem],
    width: usize,
    theme: &Theme,
) {
    use orca_core::plan_types::PlanStatus;

    lines.push(Line::from(Span::styled(
        "  Task Plan",
        Style::default()
            .fg(theme.muted)
            .add_modifier(Modifier::BOLD),
    )));

    if let Some(note) = explanation.map(str::trim).filter(|n| !n.is_empty()) {
        lines.push(Line::from(Span::styled(
            format!("  {note}"),
            Style::default()
                .fg(theme.muted)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    for item in plan {
        let (icon, text_style) = match item.status {
            PlanStatus::Completed => (
                "✓",
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::CROSSED_OUT),
            ),
            PlanStatus::InProgress => ("→", Style::default().fg(theme.warning)),
            PlanStatus::Pending => ("•", Style::default().fg(theme.muted)),
        };
        let icon_style = match item.status {
            PlanStatus::Completed => Style::default().fg(theme.success),
            PlanStatus::InProgress => Style::default().fg(theme.warning),
            PlanStatus::Pending => Style::default().fg(theme.muted),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {icon} "), icon_style),
            Span::styled(
                truncate_to_display_width(&item.step.replace('\n', " "), width.saturating_sub(4)),
                text_style,
            ),
        ]));
    }

    lines.push(Line::from(""));
}

fn append_proposed_plan_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
) {
    lines.push(Line::from(vec![Span::styled(
        "  Proposed Plan",
        Style::default()
            .fg(theme.approval)
            .add_modifier(Modifier::BOLD),
    )]));
    for mut line in render_markdown(text, width.saturating_sub(2), theme) {
        line.spans
            .insert(0, Span::styled("  ", Style::default().fg(theme.muted)));
        lines.push(line);
    }
    lines.push(Line::from(""));
}

/// "1 line", "3 lines".
fn line_count(count: usize) -> String {
    counted(count, "line", "lines")
}

/// `count` and the word that agrees with it: "1 line", "2 lines",
/// "1 needs", "2 need".
fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Short, human tool names for transcript rows. Unknown names pass through;
/// `tool:<id>` placeholders (history without a recorded name) become "tool".
pub(crate) fn tool_display_name(name: &str) -> &str {
    if name.starts_with("tool:") {
        return "tool";
    }
    match name {
        "read_file" => "read",
        "write_file" => "write",
        "list_files" => "ls",
        "git_status" => "git status",
        "ask_user_question" => "ask",
        "update_plan" => "plan",
        "web_search" => "search",
        "task_read_output" => "task output",
        "task_send_input" => "task input",
        "task_wait" => "task wait",
        "task_stop" => "task stop",
        "task_list" => "tasks",
        "subagent_message" => "agent message",
        "WorkflowDraft" | "workflow_draft" => "workflow draft",
        "WorkflowDraftAction" => "workflow action",
        "Workflow" => "workflow",
        other => other,
    }
}

fn diff_summary(diff: &str) -> (usize, usize) {
    diff.lines().fold((0, 0), |(added, removed), line| {
        if line.starts_with("+++") || line.starts_with("---") {
            (added, removed)
        } else if line.starts_with('+') {
            (added + 1, removed)
        } else if line.starts_with('-') {
            (added, removed + 1)
        } else {
            (added, removed)
        }
    })
}

fn append_diff_lines(
    lines: &mut Vec<Line<'static>>,
    diff: &str,
    theme: &Theme,
    refined: Option<&crate::diff_highlight::RefinedDiffStyles>,
) {
    let rail = Span::styled("    │ ".to_string(), theme.dim_style());
    for mut line in crate::diff_highlight::render_unified_diff(diff, theme, refined) {
        line.spans.insert(0, rail.clone());
        lines.push(line);
    }
}

fn is_tool_image_marker(line: &str) -> bool {
    #[cfg(test)]
    tests::TOOL_IMAGE_MARKER_CHECKS.with(|checks| checks.set(checks.get() + 1));
    if line == "[1 image attached]" {
        return true;
    }
    line.strip_prefix('[')
        .and_then(|line| line.strip_suffix(" images attached]"))
        .is_some_and(|count| {
            !count.is_empty()
                && count.bytes().all(|byte| byte.is_ascii_digit())
                && count.parse::<usize>().is_ok_and(|count| count > 0)
        })
}

/// How many rows of an expanded script run the live pane shows. A run is
/// opened to be read through, so far more than a tool's output gets.
const SCRIPT_RUN_LIVE_ROWS: usize = 200;

/// A script run under its first line: nothing but a way to open it when
/// collapsed; the script, the calls and what went back when expanded.
fn append_script_run_lines(
    lines: &mut Vec<Line<'static>>,
    body: &str,
    expanded: bool,
    force_expand: bool,
    theme: &Theme,
) {
    let body = crate::terminal_output::printable_output(body);
    let total = body.lines().count();
    if total == 0 {
        return;
    }
    if !(expanded || force_expand) {
        lines.push(Line::from(vec![
            Span::styled(TAIL_ROW.to_string(), theme.dim_style()),
            Span::styled(
                format!("+{} · click or ctrl+o to expand", line_count(total)),
                theme.muted_style(),
            ),
        ]));
        return;
    }
    let shown = if force_expand {
        usize::MAX
    } else {
        SCRIPT_RUN_LIVE_ROWS
    };
    let rail = Span::styled("    │ ".to_string(), theme.dim_style());
    for line in body.lines().take(shown) {
        let style = if crate::script_run::is_section_title(line) {
            Style::default().fg(theme.text)
        } else {
            theme.muted_style()
        };
        lines.push(Line::from(vec![
            rail.clone(),
            Span::styled(line.to_string(), style),
        ]));
    }
    if force_expand {
        return;
    }
    let tail = if total > shown {
        format!("{shown} of {total} lines shown · ctrl+o to collapse")
    } else {
        format!("{} · ctrl+o to collapse", line_count(total))
    };
    lines.push(Line::from(vec![
        Span::styled(TAIL_ROW.to_string(), theme.dim_style()),
        Span::styled(tail, theme.muted_style()),
    ]));
}

fn append_tool_output_lines(
    lines: &mut Vec<Line<'static>>,
    output: &str,
    expanded: bool,
    force_expand: bool,
    width: usize,
    theme: &Theme,
) {
    // Flushing to the immutable scrollback (`force_expand`) commits the entire output so
    // nothing is hidden behind a stub that Ctrl+O can no longer reveal. The live pane caps
    // the expanded view at 40 rows and the collapsed view at 2.
    let output = crate::terminal_output::printable_output(output);
    let total = output.lines().count();
    let shown = if force_expand {
        usize::MAX
    } else if expanded {
        40
    } else {
        2
    };
    // The collapsed view keeps each line to a single row: one long line (a
    // minified payload, a log line) would otherwise wrap into dozens of rows.
    let row_budget = (!expanded && !force_expand).then(|| width.saturating_sub(6).max(8));
    let mut clipped = false;
    let rail = Span::styled("    │ ".to_string(), theme.dim_style());
    for line in output.lines().take(shown) {
        let line = match row_budget {
            Some(budget) if UnicodeWidthStr::width(line) > budget => {
                clipped = true;
                truncate_to_display_width(line, budget)
            }
            _ => line.to_string(),
        };
        lines.push(Line::from(vec![
            rail.clone(),
            Span::styled(line, theme.muted_style()),
        ]));
    }
    if force_expand {
        return;
    }
    // Attachment rows stay reachable even when the surrounding output is folded.
    let mut attachment_rows = 0;
    for marker in output
        .lines()
        .skip(shown)
        .filter(|line| is_tool_image_marker(line.trim()))
    {
        lines.push(Line::from(vec![
            rail.clone(),
            Span::styled(marker.to_string(), theme.muted_style()),
        ]));
        attachment_rows += 1;
    }
    let hidden = total.saturating_sub(shown).saturating_sub(attachment_rows);
    let visible = shown.min(total) + attachment_rows;
    let tail = if expanded && hidden > 0 {
        format!("{visible} of {total} lines shown · ctrl+o to collapse")
    } else if hidden > 0 {
        format!("+{} · ctrl+o to expand", line_count(hidden))
    } else if clipped {
        "ctrl+o to expand".to_string()
    } else if expanded && total > 2 {
        format!("{total} lines · ctrl+o to collapse")
    } else {
        return;
    };
    lines.push(Line::from(vec![
        Span::styled(TAIL_ROW.to_string(), theme.dim_style()),
        Span::styled(tail, theme.muted_style()),
    ]));
}

fn is_workflow_draft_tool(name: &str) -> bool {
    matches!(name, "WorkflowDraft" | "workflow_draft")
}

fn append_workflow_draft_preview_lines(
    lines: &mut Vec<Line<'static>>,
    output: &str,
    expanded: bool,
    force_expand: bool,
    theme: &Theme,
) -> bool {
    let Ok(draft) = serde_json::from_str::<WorkflowDraft>(output) else {
        return false;
    };
    let risk = match draft.source_mutation_risk {
        WorkflowSourceMutationRisk::ReadOnlyLikely => "read only likely",
        WorkflowSourceMutationRisk::SourceMutationPossible => "source mutation possible",
    };
    let agents = draft
        .estimated_agent_count
        .map(|count| counted(count as usize, "agent", "agents"))
        .unwrap_or_else(|| "dynamic agent count".to_string());
    lines.push(Line::from(vec![
        Span::styled(
            "    │ Workflow preview · ",
            Style::default()
                .fg(theme.approval)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            draft.name.clone(),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!("    │ {}", draft.description),
        Style::default().fg(theme.text),
    )));
    lines.push(Line::from(vec![
        Span::styled("    │ phases · ", Style::default().fg(theme.muted)),
        Span::styled(draft.phases.join(" → "), Style::default().fg(theme.border)),
    ]));
    lines.push(Line::from(Span::styled(
        format!(
            "    │ {agents} · concurrency {} · {risk}",
            draft.max_configured_concurrent_agents
        ),
        Style::default().fg(match draft.source_mutation_risk {
            WorkflowSourceMutationRisk::ReadOnlyLikely => theme.muted,
            WorkflowSourceMutationRisk::SourceMutationPossible => theme.warning,
        }),
    )));
    lines.push(Line::from(Span::styled(
        format!("    │ draft · {}", draft.draft_id),
        Style::default().fg(theme.muted),
    )));

    if expanded || force_expand {
        lines.push(Line::from(Span::styled(
            "    │ JavaScript",
            Style::default()
                .fg(theme.approval)
                .add_modifier(Modifier::BOLD),
        )));
        let max_lines = if force_expand { usize::MAX } else { 40 };
        let mut script_lines = draft.script.lines();
        for script_line in script_lines.by_ref().take(max_lines) {
            lines.push(Line::from(Span::styled(
                format!("      {script_line}"),
                Style::default().fg(theme.muted),
            )));
        }
        let hidden = script_lines.count();
        if hidden > 0 {
            lines.push(Line::from(Span::styled(
                format!("      [+{hidden} lines]"),
                Style::default().fg(theme.muted),
            )));
        }
    }
    true
}

fn spinner_frame(tick: u64) -> &'static str {
    const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    SPINNER_FRAMES[((tick / 2) as usize) % SPINNER_FRAMES.len()]
}

fn task_status_label(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Stopping => "stopping",
        TaskStatus::Stopped => "stopped",
        TaskStatus::Completed => "completed",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Failed => "failed",
        TaskStatus::ApprovalRequired => "approval required",
        TaskStatus::Cancelled => "cancelled",
    }
}

fn task_status_color(status: TaskStatus, theme: &Theme) -> Color {
    match status {
        TaskStatus::Running | TaskStatus::Stopping => theme.warning,
        TaskStatus::Completed => theme.success,
        TaskStatus::Failed | TaskStatus::Blocked => theme.error,
        TaskStatus::ApprovalRequired => theme.warning,
        TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Stopped | TaskStatus::Cancelled => {
            theme.muted
        }
    }
}

/// `" › "`: three columns, replacing the composer's left border.
pub(crate) const COMPOSER_PROMPT: &str = " › ";
const COMPOSER_PROMPT_WIDTH: u16 = 3;

/// The editable cells of the composer: below the top rule, right of the prompt,
/// above the bottom rule.
pub(crate) fn composer_inner(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(COMPOSER_PROMPT_WIDTH),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(COMPOSER_PROMPT_WIDTH),
        height: area.height.saturating_sub(2),
    }
}

/// The composer owns the keyboard (and so draws its accent rule) whenever no
/// other surface is modal over it.
fn composer_focused(state: &AppState) -> bool {
    state.blocking_layer().is_none() && !state.transcript.search.open
}

/// Draws the composer as two horizontal rules around a `›` prompt and the
/// textarea content, replacing the old bordered " Input " block.
fn render_composer(
    frame: &mut Frame,
    area: Rect,
    textarea: &TextArea,
    layout: &TextareaVisualLayout,
    state: &AppState,
    theme: &Theme,
    show_hardware_cursor: bool,
) {
    if area.height < 3 || area.width <= COMPOSER_PROMPT_WIDTH {
        return;
    }
    let focused = composer_focused(state);
    let rule = crate::chrome::rule_line(theme, area.width, focused);
    frame.render_widget(
        Paragraph::new(rule.clone()),
        Rect::new(area.x, area.y, area.width, 1),
    );
    frame.render_widget(
        Paragraph::new(rule),
        Rect::new(area.x, area.y + area.height - 1, area.width, 1),
    );
    let prompt_style = if focused {
        theme.accent_style()
    } else {
        theme.dim_style()
    };
    frame.render_widget(
        Paragraph::new(Span::styled(COMPOSER_PROMPT, prompt_style)),
        Rect::new(area.x, area.y + 1, COMPOSER_PROMPT_WIDTH, 1),
    );
    // Transient "copied N chars" feedback sits on the right end of the top rule.
    if let Some(notice) = state.copy_notice_at(std::time::Instant::now()) {
        let text = if notice.local_only {
            format!(
                " copied {} (local clipboard only) ",
                counted(notice.chars, "char", "chars")
            )
        } else {
            format!(
                " copied {} to clipboard ",
                counted(notice.chars, "char", "chars")
            )
        };
        let text_width = UnicodeWidthStr::width(text.as_str()) as u16;
        if text_width + 2 < area.width {
            frame.render_widget(
                Paragraph::new(Span::styled(text, Style::default().fg(theme.approval))),
                Rect::new(area.x + area.width - text_width - 2, area.y, text_width, 1),
            );
        }
    }
    render_textarea_surface(
        frame,
        composer_inner(area),
        textarea,
        Some(layout),
        theme,
        show_hardware_cursor,
    );
}

fn render_search_bar(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    if area.is_empty() {
        return;
    }
    let count = format!(
        " {}/{} ",
        state.transcript.search.active_ordinal().unwrap_or(0),
        state.transcript.search.match_count()
    );
    let count_width = UnicodeWidthStr::width(count.as_str()).min(area.width as usize) as u16;
    let prefix = if area.width.saturating_sub(count_width) >= 7 {
        " Find: "
    } else {
        "F:"
    };
    let prefix_width = UnicodeWidthStr::width(prefix).min(area.width as usize) as u16;
    let query_width = area.width.saturating_sub(prefix_width + count_width);

    if prefix_width > 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(prefix, Style::default().fg(theme.muted))),
            Rect::new(area.x, area.y, prefix_width, 1),
        );
    }
    if count_width > 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(count, Style::default().fg(theme.muted))),
            Rect::new(area.right() - count_width, area.y, count_width, 1),
        );
    }
    if query_width == 0 {
        return;
    }

    let mut textarea = TextArea::from([state.transcript.search.query()]);
    textarea.set_cursor_line_style(Style::default());
    textarea.set_cursor_style(
        Style::default()
            .fg(theme.border)
            .add_modifier(Modifier::REVERSED),
    );
    let cursor_column = state.transcript.search.query()[..state.transcript.search.cursor()]
        .chars()
        .count()
        .min(u16::MAX as usize) as u16;
    textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, cursor_column));
    render_textarea_surface(
        frame,
        Rect::new(area.x + prefix_width, area.y, query_width, 1),
        &textarea,
        None,
        theme,
        state.blocking_layer().is_none(),
    );
}

fn render_textarea_surface(
    frame: &mut Frame,
    area: Rect,
    textarea: &TextArea,
    precomputed_layout: Option<&TextareaVisualLayout>,
    theme: &Theme,
    show_hardware_cursor: bool,
) {
    let inner = render_textarea_block(frame, area, textarea);
    if inner.is_empty() {
        return;
    }

    let computed_layout;
    let layout = if let Some(layout) = precomputed_layout {
        layout
    } else {
        computed_layout = textarea_visual_layout_with_selection(
            textarea,
            inner.width as usize,
            theme.selection_style(),
        );
        &computed_layout
    };
    let visible_height = inner.height as usize;
    let start = textarea_visible_start(layout, visible_height);
    let end = (start + visible_height).min(layout.lines.len());
    let visible = layout.lines[start..end].to_vec();
    let paragraph = Paragraph::new(visible)
        .style(textarea.style())
        .alignment(layout.alignment);
    frame.render_widget(paragraph, inner);

    if show_hardware_cursor && let Some(position) = visible_textarea_cursor(layout, inner) {
        frame.set_cursor_position(position);
    }
}

/// Renders the textarea's own block (search bar and setup screens still use a
/// bordered `Block`; the composer no longer does) and returns its inner rect,
/// or `area` unchanged when the textarea carries no block. The transient copy
/// notice is composer-only chrome now; see `render_composer`.
fn render_textarea_block(frame: &mut Frame, area: Rect, textarea: &TextArea) -> Rect {
    if let Some(block) = textarea.block() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    }
}

/// Total composer height: the visible textarea lines plus the top and bottom
/// rules.
fn composer_input_height(layout: &TextareaVisualLayout) -> u16 {
    (layout.lines.len().max(1) as u16).saturating_add(2)
}

fn composer_visual_layout(
    area_width: u16,
    textarea: &TextArea,
    theme: &Theme,
) -> TextareaVisualLayout {
    let inner_width = usize::from(area_width.saturating_sub(COMPOSER_PROMPT_WIDTH)).max(1);
    textarea_visual_layout_with_selection(textarea, inner_width, theme.selection_style())
}

struct TextareaVisualLayout {
    lines: Vec<Line<'static>>,
    cursor_visual_row: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    cursor_display_col: usize,
    cursor_cell_width: usize,
    alignment: HorizontalAlignment,
    rows: Vec<TextareaVisualRow>,
}

struct TextareaVisualRow {
    logical_row: usize,
    logical_range: Range<usize>,
    graphemes: Vec<TextareaHitGrapheme>,
}

struct TextareaHitGrapheme {
    logical_range: Range<usize>,
    width: usize,
}

#[derive(Clone, Copy)]
enum TextareaCursorCell {
    Occupied { display_col: usize, width: usize },
    Space,
}

impl TextareaCursorCell {
    fn display_col(self, raw_display_col: usize) -> usize {
        match self {
            Self::Occupied { display_col, .. } => display_col,
            Self::Space => raw_display_col,
        }
    }

    fn width(self) -> usize {
        match self {
            Self::Occupied { width, .. } => width,
            Self::Space => 1,
        }
    }
}

/// Layout without an explicit selection style: the production caller
/// (`composer_click_target`) only reads cursor/row geometry and never paints
/// `.lines()`, so the exact selection color is moot there; tests that do
/// inspect styled spans need a real, theme-adapted style to tell selected
/// text apart from plain text, so this falls back to the dark theme's own
/// `selection_style()` instead of an arbitrary literal color.
fn textarea_visual_layout(textarea: &TextArea, width: usize) -> TextareaVisualLayout {
    let theme = Theme::named(orca_core::config::ThemeName::Dark);
    textarea_visual_layout_with_selection(textarea, width, theme.selection_style())
}

fn textarea_visual_layout_with_selection(
    textarea: &TextArea,
    width: usize,
    selection_style: Style,
) -> TextareaVisualLayout {
    if textarea.is_empty() {
        let mut spans = vec![Span::styled(" ", textarea.cursor_style())];
        if let Some(style) = textarea.placeholder_style() {
            spans.push(Span::styled(textarea.placeholder_text().to_string(), style));
        }
        return TextareaVisualLayout {
            lines: vec![Line::from(spans)],
            cursor_visual_row: 0,
            cursor_display_col: 0,
            cursor_cell_width: 1,
            alignment: textarea.alignment(),
            rows: vec![TextareaVisualRow {
                logical_row: 0,
                logical_range: 0..0,
                graphemes: Vec::new(),
            }],
        };
    }

    let DataCursor(cursor_row, cursor_col) = textarea.cursor();
    let selection = textarea.selection_range();
    let mut visual_lines = Vec::new();
    let mut visual_rows = Vec::new();
    let mut cursor_visual_line = 0usize;
    let mut cursor_display_col = 0usize;
    let mut cursor_cell_width = 0usize;

    for (row, original_line) in textarea.lines().iter().enumerate() {
        let display_line = textarea_display_line(textarea, original_line);
        let graphemes = textarea_graphemes(&display_line);
        let ranges = textarea_wrap_ranges(&graphemes, display_line.chars().count(), width);
        for (range_index, range) in ranges.iter().enumerate() {
            let range_graphemes = textarea_graphemes_in_range(&graphemes, range);
            let visual_index = visual_lines.len();
            let is_last_range = range_index + 1 == ranges.len();
            let contains_cursor = row == cursor_row
                && cursor_in_visual_range(
                    cursor_col,
                    range,
                    is_last_range,
                    original_line.chars().count(),
                );
            let raw_cursor_display_col = contains_cursor
                .then(|| textarea_display_width(&display_line, range.start, cursor_col));
            let cursor_inside_grapheme = contains_cursor
                && range_graphemes.iter().any(|grapheme| {
                    grapheme.logical_range.start < cursor_col
                        && cursor_col < grapheme.logical_range.end
                });
            let needs_synthetic_cursor = raw_cursor_display_col
                .is_some_and(|display_col| width > 0 && display_col >= width)
                && !cursor_inside_grapheme;
            let cursor_cell = raw_cursor_display_col.and_then(|raw_display_col| {
                if needs_synthetic_cursor || width == 0 {
                    None
                } else {
                    let cursor_cell =
                        textarea_cursor_cell(range_graphemes, cursor_col, raw_display_col);
                    cursor_visual_line = visual_index;
                    cursor_display_col = cursor_cell.display_col(raw_display_col);
                    cursor_cell_width = cursor_cell.width();
                    Some(cursor_cell)
                }
            });
            visual_lines.push(render_textarea_visual_line(
                original_line,
                row,
                range.clone(),
                textarea,
                selection,
                cursor_cell,
                range_graphemes,
                selection_style,
            ));
            visual_rows.push(TextareaVisualRow {
                logical_row: row,
                logical_range: range.clone(),
                graphemes: range_graphemes
                    .iter()
                    .map(|grapheme| TextareaHitGrapheme {
                        logical_range: grapheme.logical_range.clone(),
                        width: grapheme.width,
                    })
                    .collect(),
            });
            if needs_synthetic_cursor {
                cursor_visual_line = visual_lines.len();
                cursor_display_col = 0;
                cursor_cell_width = 1;
                visual_lines.push(Line::from(Span::styled(" ", textarea.cursor_style())));
                visual_rows.push(TextareaVisualRow {
                    logical_row: row,
                    logical_range: cursor_col..cursor_col,
                    graphemes: Vec::new(),
                });
            }
        }
    }

    if visual_lines.is_empty() {
        visual_lines.push(Line::from(Span::styled(" ", textarea.cursor_style())));
        visual_rows.push(TextareaVisualRow {
            logical_row: 0,
            logical_range: 0..0,
            graphemes: Vec::new(),
        });
    }

    TextareaVisualLayout {
        lines: visual_lines,
        cursor_visual_row: cursor_visual_line,
        cursor_display_col,
        cursor_cell_width,
        alignment: textarea.alignment(),
        rows: visual_rows,
    }
}

fn textarea_display_line(textarea: &TextArea, logical_line: &str) -> String {
    match textarea.mask_char() {
        Some(mask) => std::iter::repeat(mask)
            .take(logical_line.chars().count())
            .collect(),
        None => logical_line.to_string(),
    }
}

struct TextareaGrapheme<'a> {
    text: &'a str,
    logical_range: Range<usize>,
    width: usize,
}

#[cfg(test)]
thread_local! {
    static TEXTAREA_GRAPHEME_TOKENIZATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_textarea_grapheme_tokenization_count() {
    TEXTAREA_GRAPHEME_TOKENIZATIONS.set(0);
}

#[cfg(test)]
fn textarea_grapheme_tokenization_count() -> usize {
    TEXTAREA_GRAPHEME_TOKENIZATIONS.get()
}

fn textarea_graphemes(line: &str) -> Vec<TextareaGrapheme<'_>> {
    #[cfg(test)]
    TEXTAREA_GRAPHEME_TOKENIZATIONS.with(|count| count.set(count.get() + 1));
    let mut logical_start = 0usize;
    line.graphemes(true)
        .map(|text| {
            let logical_end = logical_start + text.chars().count();
            let grapheme = TextareaGrapheme {
                text,
                logical_range: logical_start..logical_end,
                width: UnicodeWidthStr::width(text),
            };
            logical_start = logical_end;
            grapheme
        })
        .collect()
}

fn textarea_graphemes_in_range<'a>(
    graphemes: &'a [TextareaGrapheme<'a>],
    range: &Range<usize>,
) -> &'a [TextareaGrapheme<'a>] {
    let start = graphemes.partition_point(|grapheme| grapheme.logical_range.end <= range.start);
    let end = graphemes.partition_point(|grapheme| grapheme.logical_range.start < range.end);
    &graphemes[start.min(end)..end]
}

fn cursor_in_visual_range(
    cursor_col: usize,
    range: &Range<usize>,
    is_last_range: bool,
    line_len: usize,
) -> bool {
    range.contains(&cursor_col) || (is_last_range && cursor_col == line_len)
}

fn textarea_display_width(display_line: &str, start: usize, end: usize) -> usize {
    UnicodeWidthStr::width(textarea_char_slice(display_line, start, end))
}

fn textarea_char_slice(text: &str, start: usize, end: usize) -> &str {
    let start = textarea_char_byte_index(text, start);
    let end = textarea_char_byte_index(text, end);
    &text[start.min(end)..end]
}

fn textarea_char_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte_index, _)| byte_index)
}

fn textarea_cursor_cell(
    graphemes: &[TextareaGrapheme<'_>],
    cursor_col: usize,
    raw_display_col: usize,
) -> TextareaCursorCell {
    let mut display_col = 0usize;
    let mut cursor_in_zero_width_grapheme = false;
    for grapheme in graphemes {
        let next_display_col = display_col + grapheme.width;
        if grapheme.width == 0 {
            cursor_in_zero_width_grapheme |= grapheme.logical_range.contains(&cursor_col);
        } else if grapheme.logical_range.contains(&cursor_col)
            || cursor_in_zero_width_grapheme
            || raw_display_col < next_display_col
        {
            return TextareaCursorCell::Occupied {
                display_col,
                width: grapheme.width,
            };
        }
        display_col = next_display_col;
    }
    TextareaCursorCell::Space
}

fn textarea_visible_start(layout: &TextareaVisualLayout, visible_height: usize) -> usize {
    if layout.lines.len() <= visible_height {
        0
    } else if layout.cursor_visual_row >= visible_height {
        layout.cursor_visual_row + 1 - visible_height
    } else {
        0
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn visible_textarea_cursor(layout: &TextareaVisualLayout, inner: Rect) -> Option<Position> {
    if inner.is_empty()
        || layout.alignment != HorizontalAlignment::Left
        || layout.cursor_visual_row >= layout.lines.len()
        || layout
            .cursor_display_col
            .checked_add(layout.cursor_cell_width)?
            > inner.width as usize
    {
        return None;
    }
    let start = textarea_visible_start(layout, inner.height as usize);
    let row = layout.cursor_visual_row.checked_sub(start)?;
    if row >= inner.height as usize {
        return None;
    }
    Some(Position::new(
        inner
            .x
            .checked_add(layout.cursor_display_col.try_into().ok()?)?,
        inner.y.checked_add(row.try_into().ok()?)?,
    ))
}

fn render_textarea_visual_line(
    original_line: &str,
    row: usize,
    range: Range<usize>,
    textarea: &TextArea,
    selection: Option<((usize, usize), (usize, usize))>,
    cursor_cell: Option<TextareaCursorCell>,
    graphemes: &[TextareaGrapheme<'_>],
    selection_style: Style,
) -> Line<'static> {
    let base_style = textarea.style();
    let cursor_style = textarea.cursor_style();
    let cursor_line_style = textarea.cursor_line_style();
    let mut spans = Vec::new();
    let mut pending = String::new();
    let mut pending_style = base_style;
    let mut attached_zero_width = String::new();
    let mut attached_logical_start = None;
    let mut rendered_visible_grapheme = false;
    let mut display_col = 0usize;

    for grapheme in graphemes {
        if grapheme.width == 0 {
            attached_logical_start.get_or_insert(grapheme.logical_range.start);
            attached_zero_width.push_str(grapheme.text);
            continue;
        }
        let logical_range = attached_logical_start
            .take()
            .unwrap_or(grapheme.logical_range.start)
            ..grapheme.logical_range.end;
        let next_display_col = display_col + grapheme.width;
        let style = if matches!(
            cursor_cell,
            Some(TextareaCursorCell::Occupied {
                display_col: cursor_col,
                ..
            }) if display_col == cursor_col
        ) {
            cursor_style
        } else if logical_range
            .clone()
            .any(|col| selection_contains(selection, row, col))
        {
            selection_style
        } else if row == textarea.cursor().0 {
            cursor_line_style
        } else {
            base_style
        };
        let mut rendered_grapheme = std::mem::take(&mut attached_zero_width);
        rendered_grapheme.push_str(grapheme.text);
        attached_zero_width.clear();
        push_styled_text(
            &mut spans,
            &mut pending,
            &mut pending_style,
            &rendered_grapheme,
            style,
        );
        rendered_visible_grapheme = true;
        display_col = next_display_col;
    }

    let zero_width_cursor_cell = !attached_zero_width.is_empty() && !rendered_visible_grapheme;
    if zero_width_cursor_cell {
        let logical_start = attached_logical_start.unwrap_or(range.end);
        let logical_range = logical_start..range.end;
        let style = if cursor_cell.is_some() {
            cursor_style
        } else if logical_range
            .clone()
            .any(|col| selection_contains(selection, row, col))
        {
            selection_style
        } else if row == textarea.cursor().0 {
            cursor_line_style
        } else {
            base_style
        };
        let mut cursor_cell = String::from(" ");
        cursor_cell.push_str(&attached_zero_width);
        push_styled_text(
            &mut spans,
            &mut pending,
            &mut pending_style,
            &cursor_cell,
            style,
        );
    } else if !attached_zero_width.is_empty() {
        pending.push_str(&attached_zero_width);
    }
    flush_pending_span(&mut spans, &mut pending, pending_style);

    if matches!(cursor_cell, Some(TextareaCursorCell::Space)) && !zero_width_cursor_cell {
        spans.push(Span::styled(" ", cursor_style));
    } else if selection_contains(selection, row, range.end)
        && range.end == original_line.chars().count()
    {
        spans.push(Span::styled(" ", selection_style));
    }

    Line::from(spans)
}

fn selection_contains(
    selection: Option<((usize, usize), (usize, usize))>,
    row: usize,
    col: usize,
) -> bool {
    let Some(((start_row, start_col), (end_row, end_col))) = selection else {
        return false;
    };
    (row > start_row || (row == start_row && col >= start_col))
        && (row < end_row || (row == end_row && col < end_col))
}

fn push_styled_text(
    spans: &mut Vec<Span<'static>>,
    pending: &mut String,
    pending_style: &mut Style,
    text: &str,
    style: Style,
) {
    if pending.is_empty() {
        *pending_style = style;
    } else if *pending_style != style {
        flush_pending_span(spans, pending, *pending_style);
        *pending_style = style;
    }
    pending.push_str(text);
}

fn flush_pending_span(spans: &mut Vec<Span<'static>>, pending: &mut String, pending_style: Style) {
    if !pending.is_empty() {
        spans.push(Span::styled(std::mem::take(pending), pending_style));
    }
}

fn textarea_wrap_ranges(
    graphemes: &[TextareaGrapheme<'_>],
    line_len: usize,
    width: usize,
) -> Vec<Range<usize>> {
    if graphemes.is_empty() || width == 0 {
        return vec![0..line_len];
    }

    let mut ranges = Vec::new();
    let mut current_start = None;
    let mut current_end = 0usize;
    let mut current_width = 0usize;
    let mut segment_start = 0;

    for segment_end in 1..=graphemes.len() {
        let final_grapheme = &graphemes[segment_end - 1];
        if segment_end < graphemes.len() && !textarea_grapheme_ends_segment(final_grapheme) {
            continue;
        }
        let segment = &graphemes[segment_start..segment_end];
        let segment_logical_start = segment[0].logical_range.start;
        let segment_logical_end = segment
            .last()
            .map(|grapheme| grapheme.logical_range.end)
            .unwrap_or(segment_logical_start);
        let segment_width = segment.iter().map(|grapheme| grapheme.width).sum::<usize>();

        if segment_width > width {
            if let Some(start) = current_start.take() {
                ranges.push(start..current_end);
            }
            let (start, end, display_width) =
                push_hard_wrapped_segment(&mut ranges, segment, width);
            current_start = Some(start);
            current_end = end;
            current_width = display_width;
        } else if current_start.is_none() {
            current_start = Some(segment_logical_start);
            current_end = segment_logical_end;
            current_width = segment_width;
        } else if current_width + segment_width <= width {
            current_end = segment_logical_end;
            current_width += segment_width;
        } else {
            ranges.push(current_start.unwrap_or(segment_logical_start)..current_end);
            current_start = Some(segment_logical_start);
            current_end = segment_logical_end;
            current_width = segment_width;
        }

        segment_start = segment_end;
    }

    if let Some(start) = current_start {
        ranges.push(start..current_end);
    } else if ranges.is_empty() {
        ranges.push(0..line_len);
    }
    ranges
}

fn textarea_grapheme_ends_segment(grapheme: &TextareaGrapheme<'_>) -> bool {
    grapheme
        .text
        .chars()
        .next()
        .is_some_and(|ch| ch.is_whitespace() || ch == '/' || ch == '-')
}

fn push_hard_wrapped_segment(
    ranges: &mut Vec<Range<usize>>,
    segment: &[TextareaGrapheme<'_>],
    width: usize,
) -> (usize, usize, usize) {
    let mut chunk_start = segment
        .first()
        .map(|grapheme| grapheme.logical_range.start)
        .unwrap_or(0);
    let mut current_col = chunk_start;
    let mut current_width = 0usize;

    for grapheme in segment {
        if current_width > 0 && grapheme.width > 0 && current_width + grapheme.width > width {
            ranges.push(chunk_start..current_col);
            chunk_start = grapheme.logical_range.start;
            current_width = 0;
        }
        current_col = grapheme.logical_range.end;
        current_width += grapheme.width;
    }

    (chunk_start, current_col, current_width)
}

fn render_status(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    // The live status dot + elapsed time moved to the activity line above the composer
    // (see `render_activity`); this bottom line is now purely persistent metadata.
    let line = status_line(state, theme, area.width as usize);

    let paragraph = Paragraph::new(line);
    frame.render_widget(paragraph, area);
}

fn workspace_status_spans(
    state: &AppState,
    theme: &Theme,
    available_width: usize,
) -> Vec<Span<'static>> {
    let separator = " · ";
    let separator_width = UnicodeWidthStr::width(separator);
    if available_width <= separator_width {
        return Vec::new();
    }

    let git_label = state.workspace_git.as_ref().map(GitIdentity::label);
    let git_width = git_label
        .as_deref()
        .map(|label| separator_width + UnicodeWidthStr::width(label))
        .unwrap_or(0);

    let make_spans = |cwd: String, git: Option<String>| {
        let mut spans = vec![Span::styled(cwd, Style::default().fg(theme.muted))];
        if let Some(git) = git {
            spans.push(Span::styled(
                format!("{separator}{git}"),
                Style::default().fg(theme.muted),
            ));
        }
        spans
    };

    if let Some(git) = git_label.as_ref()
        && available_width > separator_width + git_width
    {
        let cwd = compact_cwd(
            &state.cwd,
            available_width
                .saturating_sub(separator_width)
                .saturating_sub(git_width),
        );
        if !cwd.is_empty() {
            return make_spans(cwd, Some(git.clone()));
        }
    }

    let cwd = compact_cwd(&state.cwd, available_width - separator_width);
    if cwd.is_empty() {
        Vec::new()
    } else {
        make_spans(cwd, None)
    }
}

fn status_line(state: &AppState, theme: &Theme, width: usize) -> Line<'static> {
    if let Some(retry) = state
        .provider_retry
        .as_ref()
        .or_else(|| state.workflow_provider_retries.values().next_back())
    {
        let reason: String = retry
            .reason
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let status = format!(
            " Retrying in {}s (attempt {} of {}): {reason}",
            retry.delay_ms.div_ceil(1000),
            retry.attempt,
            retry.max_attempts
        );
        return Line::from(Span::styled(
            crate::display_text::truncate_to_display_width(&status, width),
            Style::default().fg(theme.warning),
        ));
    }
    let separator = " · ";
    // Left zone: mode chip (or side-conversation label) plus vim mode.
    let mut left: Vec<Span<'static>> = vec![Span::raw(" ")];
    if state.side_conversation_active()
        && let Some(side) = state.side_conversation.as_ref()
    {
        left.push(Span::styled(
            format!("Side · {} · Ctrl+/ back", side.parent_status.label()),
            Style::default().fg(theme.plan_mode),
        ));
    } else {
        let shortcuts_owned = matches!(
            state.blocking_layer(),
            Some(BlockingLayer::CommandSurface | BlockingLayer::Confirm)
        );
        left.push(Span::styled(
            if shortcuts_owned {
                state.approval_mode.as_str().to_owned()
            } else {
                format!("⇧Tab {}", state.approval_mode.as_str())
            },
            Style::default()
                .fg(approval_mode_color(state.approval_mode, theme))
                .add_modifier(Modifier::BOLD),
        ));
        if state.side_conversation_available() {
            left.push(Span::styled(
                "  Side · Ctrl+/".to_string(),
                Style::default().fg(theme.plan_mode),
            ));
        }
    }
    if let Some(label) = state.vim_mode_label {
        left.push(Span::styled(
            format!("  {label}"),
            Style::default().fg(theme.warning),
        ));
    }

    // Right zone, shrunk in this order: tokens · cost first, then the model ·
    // effort cell (down to an 8-cell floor), then `ctx ◔ N%`, then the
    // `? help` hint, and only then the model itself. Identity outranks the
    // hint on a 40-cell terminal: `?` is still discoverable without it.
    let mut model_text = format!(
        "{}{separator}{}",
        displayed_model_name(&state.model_name),
        state.reasoning_effort.as_str()
    );
    let context_span = (state.context_limit_tokens() > 0).then(|| context_cell(state, theme));
    let context_width = context_span
        .as_ref()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .unwrap_or(0);
    let usage = state.usage();
    let usage_span = (usage.total_tokens() > 0).then(|| {
        Span::styled(
            format!(
                "{separator}{}{separator}{}",
                format_token_count(usage.total_tokens()),
                format_cost(usage.estimated_cost_usd)
            ),
            theme.muted_style(),
        )
    });
    let usage_width = usage_span
        .as_ref()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .unwrap_or(0);
    let shortcuts_owned = matches!(
        state.blocking_layer(),
        Some(BlockingLayer::CommandSurface | BlockingLayer::Confirm)
    );
    let help_text = if shortcuts_owned {
        String::new()
    } else {
        format!("{separator}? help ")
    };
    let help_width = UnicodeWidthStr::width(help_text.as_str());

    let span_width = |spans: &[Span<'static>]| -> usize {
        spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum()
    };
    let left_width = span_width(&left);

    // Total right-zone width for a given state of the shrinkable cells.
    let total = |model_width: usize, has_context: bool, has_usage: bool, has_help: bool| {
        left_width
            + model_width
            + if has_context { context_width } else { 0 }
            + if has_usage { usage_width } else { 0 }
            + if has_help { help_width } else { 0 }
            + 2
    };

    const MODEL_MIN_WIDTH: usize = 8;
    let mut has_context = context_span.is_some();
    let mut has_usage = usage_span.is_some();
    let mut has_help = !shortcuts_owned;
    let mut has_model = true;
    let mut model_width = UnicodeWidthStr::width(model_text.as_str());

    // 1. Drop tokens/cost first.
    if has_usage && total(model_width, has_context, has_usage, has_help) > width {
        has_usage = false;
    }
    // 2. Truncate model · effort down to the 8-cell floor.
    if total(model_width, has_context, has_usage, has_help) > width {
        let reserved = left_width
            + if has_help { help_width } else { 0 }
            + 2
            + if has_context { context_width } else { 0 };
        let floor = MODEL_MIN_WIDTH.min(model_width);
        let budget = width.saturating_sub(reserved).max(floor);
        if budget < model_width {
            model_text = truncate_to_display_width(&model_text, budget);
            model_width = UnicodeWidthStr::width(model_text.as_str());
        }
    }
    // 3. Drop context entirely.
    if has_context && total(model_width, has_context, has_usage, has_help) > width {
        has_context = false;
    }
    // 4. Drop the `? help` hint before the model.
    if has_help && total(model_width, has_context, has_usage, has_help) > width {
        has_help = false;
    }
    // 5. Drop model · effort entirely — only once everything else is gone.
    if has_model && total(model_width, has_context, has_usage, has_help) > width {
        has_model = false;
    }

    let mut right: Vec<Span<'static>> = Vec::new();
    if has_model {
        right.push(Span::styled(model_text, theme.muted_style()));
    }
    if has_context {
        right.push(context_span.expect("has_context implies context_span is Some"));
    }
    if has_usage {
        right.push(usage_span.expect("has_usage implies usage_span is Some"));
    }
    if has_help {
        right.push(Span::styled(help_text, theme.muted_style()));
    }
    let right_width = span_width(&right);

    // Middle zone: cwd · branch, only when there is room for at least 12 cells.
    let mut spans = left;
    let available = width.saturating_sub(left_width + right_width);
    let middle = workspace_status_spans(state, theme, available.saturating_sub(4));
    let middle_width = span_width(&middle);
    if middle_width > 0 && available >= middle_width + 4 {
        let gap = (available - middle_width) / 2;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.extend(middle);
        spans.push(Span::raw(" ".repeat(available - middle_width - gap)));
    } else {
        spans.push(Span::raw(" ".repeat(available)));
    }
    spans.extend(right);
    Line::from(spans)
}

/// Humanize token counts for the status bar: 950 → "950", 8_664 → "8.7k",
/// 1_250_000 → "1.3M". Full precision lives in `/cost`.
fn format_token_count(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    }
}

/// Session cost with just enough precision to be meaningful: sub-cent costs
/// show four decimals, anything larger the familiar two.
fn format_cost(cost_usd: f64) -> String {
    if cost_usd < 0.01 {
        format!("${cost_usd:.4}")
    } else {
        format!("${cost_usd:.2}")
    }
}

fn approval_mode_color(mode: ApprovalMode, theme: &Theme) -> Color {
    match mode {
        ApprovalMode::Suggest => theme.border,
        ApprovalMode::AutoEdit => theme.approval,
        ApprovalMode::FullAuto => theme.error,
        ApprovalMode::Plan => theme.plan_mode,
    }
}

/// First activity row used by focused unit tests. Production rendering uses the full
/// bounded stack returned by `activity_lines`.
#[cfg(test)]
fn activity_line(state: &AppState, theme: &Theme) -> Option<String> {
    // Width is generous and unused by any non-hint row; focused tests here
    // never assert on the expanded dock's trailing hint line.
    activity_lines(state, theme, 120)
        .into_iter()
        .next()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
}

const MAX_DEFAULT_SUBAGENTS: usize = 4;
/// Row cap for the subagent list once the tasks dock is expanded (`/tasks`
/// or an automatic reveal). Higher than the compact default because the
/// dock now owns the activity area instead of sharing it with a panel.
const MAX_EXPANDED_SUBAGENTS: usize = 6;

#[cfg(test)]
fn activity_lines(state: &AppState, theme: &Theme, width: u16) -> Vec<Line<'static>> {
    activity_rows(state, theme, width)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// The activity area's lines, each with what a click on it reaches.
fn activity_rows(
    state: &AppState,
    theme: &Theme,
    width: u16,
) -> Vec<(Line<'static>, Option<AgentHitTarget>)> {
    let mut rows = Vec::new();
    if state.composer_images.is_paste_in_flight() {
        rows.push((
            Line::from(Span::styled(
                " ● reading image...".to_string(),
                Style::default().fg(theme.warning),
            )),
            None,
        ));
    } else if let Some(line) = foreground_activity_line(state, theme) {
        rows.push((line, None));
    }
    if let Some(line) = main_behind_child_line(state, theme) {
        rows.push((line, Some(AgentHitTarget::Main)));
    }

    if matches!(
        state.panel_mode,
        PanelMode::Conversation | PanelMode::Agents
    ) {
        rows.extend(background_task_activity_rows(
            state.workflow_tasks(),
            theme,
            state.tick,
            state.agent_dock_focus(),
            state.tasks_dock_visible(),
            state.status == AppStatus::Idle,
            width,
        ));
    }
    rows
}

/// Name and target of the tool currently executing in the live pane, if any.
fn current_tool_label(state: &AppState) -> Option<String> {
    state
        .transcript
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            ChatMessage::ToolCall {
                name,
                target,
                status,
                ..
            } if matches!(status.as_str(), "running" | "receiving") => {
                let name = tool_display_name(name);
                Some(match target {
                    Some(target) => format!("{name} {}", truncate_to_display_width(target, 48)),
                    None => name.to_string(),
                })
            }
            _ => None,
        })
}

fn stream_phase_label(state: &AppState) -> &'static str {
    match state.transcript.messages.last() {
        Some(ChatMessage::Reasoning { .. }) => "thinking",
        Some(ChatMessage::AssistantChunk { .. }) | Some(ChatMessage::Assistant(_)) => "writing",
        // Before its first model request, a turn waits for the MCP servers
        // still connecting.
        _ if !turn_has_model_output(state)
            && state.mcp_catalog.servers.iter().any(|server| {
                server.status == crate::surface_projection::McpServerStatusView::Starting
            }) =>
        {
            "connecting MCP servers"
        }
        _ => "working",
    }
}

/// Whether the model has said or done anything since the user's last
/// message: thought, written, planned, or called a tool.
fn turn_has_model_output(state: &AppState) -> bool {
    state
        .transcript
        .messages
        .iter()
        .rev()
        .take_while(|message| !matches!(message, ChatMessage::User(_)))
        .any(|message| {
            matches!(
                message,
                ChatMessage::Reasoning { .. }
                    | ChatMessage::Assistant(_)
                    | ChatMessage::AssistantChunk { .. }
                    | ChatMessage::ProposedPlan(_)
                    | ChatMessage::ToolCall { .. }
                    | ChatMessage::PlanUpdate { .. }
            )
        })
}

/// Under a child's conversation: what the main conversation is doing, when
/// that matters to what the user can do here. A click on it returns.
fn main_behind_child_line(state: &AppState, theme: &Theme) -> Option<Line<'static>> {
    state.conversation_target().task_id()?;
    let (text, color) = match state.main_behind_child? {
        crate::types::SideParentStatus::Running => ("Main is running · Esc return", theme.warning),
        crate::types::SideParentStatus::NeedsApproval => {
            ("Main needs your approval · Esc return", theme.approval)
        }
        crate::types::SideParentStatus::NeedsInput => {
            ("Main needs your answer · Esc return", theme.approval)
        }
        _ if state.finished_child => ("Main is idle · Esc return", theme.muted),
        _ => return None,
    };
    Some(Line::from(Span::styled(
        format!(" ● {text}"),
        Style::default().fg(color),
    )))
}

fn foreground_activity_line(state: &AppState, theme: &Theme) -> Option<Line<'static>> {
    let spinner = spinner_frame(state.tick);
    match &state.status {
        AppStatus::Idle | AppStatus::Setup | AppStatus::SessionPicker => None,
        AppStatus::Running => {
            let live_elapsed = state
                .running_started_at
                .map(|started| started.elapsed().as_secs())
                .unwrap_or_default();
            let persisted_goal_elapsed = state
                .current_goal()
                .filter(|goal| goal.status.should_continue())
                .map(|goal| goal.time_used_seconds.max(0) as u64)
                .unwrap_or_default();
            let elapsed =
                format_elapsed_compact(persisted_goal_elapsed.saturating_add(live_elapsed));
            let detail =
                current_tool_label(state).unwrap_or_else(|| stream_phase_label(state).to_string());
            let mut spans = vec![
                Span::styled(
                    format!(" {spinner} Running {elapsed}"),
                    Style::default().fg(theme.warning),
                ),
                Span::styled(format!(" · {detail}"), theme.muted_style()),
            ];
            if state.conversation_target().task_id().is_none() {
                spans.push(Span::styled(" · Esc interrupt", theme.dim_style()));
            }
            Some(Line::from(spans))
        }
        AppStatus::Compacting => Some(Line::from(Span::styled(
            format!(" {spinner} Compacting context…"),
            Style::default().fg(theme.warning),
        ))),
        AppStatus::WaitingApproval => Some(Line::from(Span::styled(
            " ● Waiting for your approval".to_string(),
            Style::default().fg(theme.approval),
        ))),
        AppStatus::WaitingUserInput => Some(Line::from(Span::styled(
            " ● Waiting for your answer".to_string(),
            Style::default().fg(theme.approval),
        ))),
    }
}

#[cfg(test)]
fn background_task_activity_lines(
    tasks: &[BackgroundTaskSummary],
    theme: &Theme,
    tick: u64,
    selected_task_id: Option<&str>,
    expanded: bool,
    width: u16,
) -> Vec<Line<'static>> {
    background_task_activity_rows(
        tasks,
        theme,
        tick,
        crate::workflow_panel::AgentDockFocus {
            selected: selected_task_id,
            viewed: None,
        },
        expanded,
        true,
        width,
    )
    .into_iter()
    .map(|(line, _)| line)
    .collect()
}

/// The subagent rows the dock draws when there are more than it has room for:
/// In a visit the mark stays visible; otherwise attention takes priority.
/// The rows come back in list (start) order, never priority order.
fn dock_rows<'a>(
    visible: &[&'a BackgroundTaskSummary],
    focus: crate::workflow_panel::AgentDockFocus<'_>,
    cap: usize,
) -> Vec<&'a BackgroundTaskSummary> {
    if visible.len() <= cap {
        return visible.to_vec();
    }
    let priority = |task: &BackgroundTaskSummary| -> u8 {
        if focus.viewed.is_some() && focus.selected == Some(task.id.as_str()) {
            0
        } else if task.status.requires_attention() {
            1
        } else if focus.selected == Some(task.id.as_str()) {
            2
        } else {
            3
        }
    };
    let mut picked = (0..visible.len()).collect::<Vec<_>>();
    // Stable: ties keep list order.
    picked.sort_by_key(|&index| priority(visible[index]));
    picked.truncate(cap);
    picked.sort_unstable();
    picked.into_iter().map(|index| visible[index]).collect()
}

/// `idle` is whether Enter can open a background approval now: opening one
/// takes over the status line, so it waits for a running turn to end.
fn background_task_activity_rows(
    tasks: &[BackgroundTaskSummary],
    theme: &Theme,
    tick: u64,
    focus: crate::workflow_panel::AgentDockFocus<'_>,
    expanded: bool,
    idle: bool,
    width: u16,
) -> Vec<(Line<'static>, Option<AgentHitTarget>)> {
    let activity_row = |text: String, color: Color| -> Line<'static> {
        Line::from(Span::styled(format!(" {text}"), Style::default().fg(color)))
    };
    let mut lines = Vec::new();

    // Expanded is the `/tasks` dock: it always shows a header (even with
    // nothing running) so the dock has something to display and advertise
    // its close hint, and its counts span every task type -- not just
    // subagents -- so a MainSession approval is reflected even though it
    // never becomes a selectable row below.
    if expanded {
        let overall = TaskActivitySummary::from_tasks(tasks);
        lines.push((
            activity_row(
                format!(
                    "◆ Tasks · {} active · {} approval",
                    overall.active_count,
                    counted(overall.attention_count, "needs", "need")
                ),
                if overall.requires_attention() {
                    theme.approval
                } else {
                    theme.warning
                },
            ),
            Some(AgentHitTarget::Workspace),
        ));
    }

    let visible_subagents = tasks
        .iter()
        .filter(|task| focus.includes(task))
        .collect::<Vec<_>>();
    if !visible_subagents.is_empty() {
        let subagent_cap = if expanded {
            MAX_EXPANDED_SUBAGENTS
        } else {
            MAX_DEFAULT_SUBAGENTS
        };
        if !expanded {
            let active = visible_subagents
                .iter()
                .filter(|task| task.status.is_active())
                .count();
            let attention = visible_subagents
                .iter()
                .filter(|task| task.status.requires_attention())
                .count();
            let mut header = format!("● Agents {active} active");
            if attention > 0 {
                header.push_str(&format!(" · {attention} attention"));
            }
            header.push_str(" · /agents view");
            lines.push((
                activity_row(
                    header,
                    if attention > 0 {
                        theme.approval
                    } else {
                        theme.warning
                    },
                ),
                Some(AgentHitTarget::Workspace),
            ));
        }
        lines.push((
            activity_row("  ○ Main [default]".to_string(), theme.text),
            Some(AgentHitTarget::Main),
        ));

        for task in dock_rows(&visible_subagents, focus, subagent_cap) {
            let selected = focus.selected == Some(task.id.as_str());
            let selection = if selected { "›" } else { "○" };
            let status = task_status_label(task.status);
            let name = task.name.as_deref().unwrap_or(task.description.as_str());
            let icon = if task.status == TaskStatus::Running {
                spinner_frame(tick)
            } else {
                "●"
            };
            let color = task_status_color(task.status, theme);
            let marker = if task.status == TaskStatus::Running && !selected {
                icon
            } else {
                selection
            };
            let target = Some(AgentHitTarget::DockAgent(task.id.clone()));
            lines.push((
                activity_row(format!("  {marker} {name} · {status}"), color),
                target.clone(),
            ));
            let detail = if live_activity(task).is_some() || !is_live(task) {
                subagent_progress_label_with_activity_limit(task, Some(64))
            } else {
                let mut detail = vec!["waiting for activity".to_string()];
                if let Some(agent_type) = task.agent_type.as_deref() {
                    detail.push(agent_type.to_string());
                }
                if let Some(turn) = task.subagent_turn {
                    detail.push(format!("turn {turn}"));
                }
                detail.push(elapsed_label(task));
                detail.join(", ")
            };
            lines.push((activity_row(format!("    {detail}"), theme.muted), target));
        }
        let overflow = visible_subagents.len().saturating_sub(subagent_cap);
        if overflow > 0 {
            lines.push((
                activity_row(format!("  +{overflow} more · /tasks manage"), theme.muted),
                Some(AgentHitTarget::Workspace),
            ));
        }
    }

    let pending_approval = tasks
        .iter()
        .any(crate::workflow_panel::is_pending_background_approval);
    let activity = tasks
        .iter()
        .filter(|task| task.task_type != TaskType::Subagent)
        .fold(TaskActivitySummary::default(), |mut activity, task| {
            if task.status.is_active() {
                activity.active_count += 1;
            }
            if task.status.requires_attention() {
                activity.attention_count += 1;
            }
            activity
        });
    if activity.has_active_tasks() || activity.requires_attention() {
        let mut labels = Vec::with_capacity(2);
        if activity.active_count > 0 {
            let noun = if activity.active_count == 1 {
                "task"
            } else {
                "tasks"
            };
            labels.push(format!(
                "{} background {noun} running",
                activity.active_count
            ));
        }
        if activity.attention_count > 0 {
            let verb = if activity.attention_count == 1 {
                "needs"
            } else {
                "need"
            };
            labels.push(format!("{} {verb} approval", activity.attention_count));
        }

        let color = if activity.requires_attention() {
            theme.approval
        } else {
            theme.warning
        };
        lines.push((
            activity_row(format!("● {}", labels.join(" · ")), color),
            pending_approval.then_some(AgentHitTarget::BackgroundApproval),
        ));
    }

    // Trailing hint row: leading space matches `activity_row`'s left margin
    // so the hint lines up with every other row in the dock. It lists only
    // keys that do something now: Shift+Up/Down picks an agent, and Enter
    // opens the picked agent, or else the first background approval.
    if expanded {
        let agent_selected = focus
            .selected
            .is_some_and(|selected| visible_subagents.iter().any(|task| task.id == selected));
        let mut keys = Vec::with_capacity(3);
        if !visible_subagents.is_empty() {
            keys.push(("Shift+↑↓", "select"));
        }
        if agent_selected {
            keys.push(("Enter", "open"));
        } else if pending_approval && idle {
            keys.push(("Enter", "approve"));
        }
        keys.push(("Esc", "close"));
        let hint = crate::chrome::hint_line(theme, usize::from(width).saturating_sub(1), &keys);
        let mut spans = vec![Span::raw(" ")];
        spans.extend(hint.spans);
        lines.push((Line::from(spans), None));
    }

    lines
}

fn render_activity(frame: &mut Frame, area: Rect, activity_lines: &[Line<'static>]) {
    if area.height == 0 {
        return;
    }
    // First row stays blank as a spacer between the transcript tail and the indicator.
    let mut lines = vec![Line::from("")];
    let visible_rows = usize::from(area.height.saturating_sub(1));
    lines.extend(activity_lines.iter().take(visible_rows).cloned());
    let paragraph = Paragraph::new(lines);
    frame.render_widget(paragraph, area);
}

fn format_elapsed_compact(elapsed_secs: u64) -> String {
    if elapsed_secs < 60 {
        return format!("{elapsed_secs}s");
    }
    if elapsed_secs < 3600 {
        let minutes = elapsed_secs / 60;
        let seconds = elapsed_secs % 60;
        return format!("{minutes}m {seconds:02}s");
    }
    let hours = elapsed_secs / 3600;
    let minutes = (elapsed_secs % 3600) / 60;
    let seconds = elapsed_secs % 60;
    format!("{hours}h {minutes:02}m {seconds:02}s")
}

/// Consumed share of the compaction line, as a ring glyph beside the same
/// number (0% = empty, 100% = automatic compaction is due). Fed by the
/// provider-reported prompt tokens once a turn completes. Pure local
/// observability — never sent upstream, so it cannot affect DeepSeek's prefix
/// cache. Hidden until a real budget is known.
fn context_cell(state: &AppState, theme: &Theme) -> Span<'static> {
    let used_tokens = state.context_used_tokens();
    let limit_tokens = state.context_limit_tokens();
    if limit_tokens == 0 {
        return Span::raw("");
    }
    let used = used_tokens.min(limit_tokens);
    let percent = u32::try_from((used * 100) / limit_tokens).unwrap_or(u32::MAX);
    let color = if percent < 50 {
        theme.success
    } else if percent < 80 {
        theme.warning
    } else {
        theme.error
    };
    Span::styled(
        format!(" · ctx {} {percent}%", context_ring(percent)),
        Style::default().fg(color),
    )
}

/// A quarter-step ring that fills with the number beside it, so the glyph
/// cannot be read as the opposite of the percentage: `○ 0%` is an untouched
/// window, `● 100%` is the line where compaction starts.
fn context_ring(percent: u32) -> &'static str {
    match percent {
        0..=12 => "○",
        13..=37 => "◔",
        38..=62 => "◑",
        63..=87 => "◕",
        _ => "●",
    }
}

/// The help panel's rows and how many of them fit in `area`.
fn shortcuts_layout(
    state: &AppState,
    theme: &Theme,
    area: Rect,
) -> (u16, usize, Vec<Line<'static>>, usize) {
    let width = 78u16.min(area.width.saturating_sub(4));
    // The true content width inside the panel's left/right border-and-padding
    // cells; `shortcut_lines` sizes its wrapped action column to fit exactly.
    let inner_width = usize::from(width.saturating_sub(4));
    let scopes = active_shortcut_scopes(state);
    let body = shortcuts::shortcut_lines(&scopes, theme, inner_width);
    // Borders take two rows; a blank row and the hint row follow the body.
    let visible = usize::from(area.height.saturating_sub(4))
        .saturating_sub(4)
        .min(body.len());
    (width, inner_width, body, visible)
}

/// The furthest the help panel scrolls in the current window.
pub(crate) fn shortcuts_max_scroll(state: &AppState) -> usize {
    let area = state.viewport.frame_area.unwrap_or_default();
    let (_, _, body, visible) = shortcuts_layout(
        state,
        &Theme::named(orca_core::config::ThemeName::Dark),
        area,
    );
    body.len().saturating_sub(visible)
}

fn render_shortcuts(frame: &mut Frame, state: &AppState, theme: &Theme) {
    let area = frame.area();
    let (width, inner_width, body, visible) = shortcuts_layout(state, theme, area);
    let overflow = body.len() > visible;
    let scroll = state
        .shortcuts_scroll
        .min(body.len().saturating_sub(visible));
    let mut lines: Vec<Line<'static>> = body.into_iter().skip(scroll).take(visible).collect();
    lines.push(Line::from(""));
    let hints: &[(&str, &str)] = if overflow {
        &[("↑↓", "scroll"), ("?", "or Esc close")]
    } else {
        &[("?", "or Esc close")]
    };
    lines.push(crate::chrome::hint_line(theme, inner_width, hints));
    let popup = crate::chrome::dialog_rect(
        area,
        width,
        lines.len() as u16,
        area.height.saturating_sub(4),
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(crate::chrome::panel_block(theme, "Help", theme.border)),
        popup,
    );
}

fn active_shortcut_scopes(state: &AppState) -> Vec<ShortcutScope> {
    let mut scopes = match state.status {
        AppStatus::Idle => vec![
            ShortcutScope::Global,
            ShortcutScope::Editor,
            ShortcutScope::Idle,
        ],
        AppStatus::Running | AppStatus::Compacting => {
            vec![
                ShortcutScope::Global,
                ShortcutScope::Editor,
                ShortcutScope::Running,
            ]
        }
        AppStatus::WaitingApproval => vec![ShortcutScope::Global, ShortcutScope::Approval],
        AppStatus::WaitingUserInput => vec![
            ShortcutScope::Global,
            ShortcutScope::Editor,
            ShortcutScope::Idle,
        ],
        AppStatus::Setup | AppStatus::SessionPicker => vec![ShortcutScope::Global],
    };
    if state.image_viewer.is_some() {
        scopes.push(ShortcutScope::ImageViewer);
    }
    scopes
}

struct ComposerPopup {
    title: String,
    items: Vec<crate::command_surface::SurfaceItem>,
    selected: usize,
    status: Option<String>,
    hints: &'static [&'static str],
}

impl ComposerPopup {
    fn slash(menu: &crate::types::SlashMenu) -> Self {
        if let Some(sub) = &menu.sub_menu {
            return Self {
                title: sub.title.clone(),
                items: sub
                    .items
                    .iter()
                    .map(|title| popup_item(title, "", None))
                    .collect(),
                selected: sub.selected,
                status: None,
                hints: &["Enter to select", "Esc to close"],
            };
        }
        Self {
            title: "Commands".into(),
            items: menu
                .items
                .iter()
                .map(|item| {
                    popup_item(
                        &item.command,
                        &item.description,
                        Some(crate::commands::command_group(&item.command)),
                    )
                })
                .collect(),
            selected: menu.selected,
            status: None,
            hints: &["Enter to run", "Tab to complete", "Esc to close"],
        }
    }

    fn mentions(state: &AppState) -> Option<Self> {
        let phase = state.mention.phase.as_ref()?;
        let candidates = &state.mention.candidates;
        let skills = state.mention.sigil == Some(orca_runtime::mentions::MentionSigil::Dollar);
        let status = if skills {
            Some(if candidates.is_empty() {
                "No matching skills.".to_string()
            } else {
                format!(
                    "{}/{}",
                    state.mention.selected.saturating_add(1),
                    candidates.len()
                )
            })
        } else {
            mention_status_text(
                phase,
                state.mention.progress.scanned_paths,
                candidates.is_empty(),
            )
        };
        Some(Self {
            title: if skills { "Skills" } else { "Mentions" }.into(),
            items: candidates
                .iter()
                .map(|candidate| {
                    use orca_runtime::mentions::MentionKind;
                    let description = candidate.description.as_str();
                    let description = if candidate.kind == MentionKind::Skill {
                        // The catalog supplies a display name followed by the skill description.
                        description.split_once(" — ").map_or_else(
                            || {
                                if description == candidate.display {
                                    ""
                                } else {
                                    description
                                }
                            },
                            |(_, detail)| detail,
                        )
                    } else {
                        description
                    };
                    let metadata = if skills {
                        description.to_owned()
                    } else if description.is_empty() {
                        candidate.kind.label().to_owned()
                    } else {
                        format!(
                            "{}{separator}{description}",
                            candidate.kind.label(),
                            separator = crate::chrome::HINT_SEPARATOR
                        )
                    };
                    popup_item(&candidate.display, &metadata, None)
                })
                .collect(),
            selected: state.mention.selected,
            status,
            hints: &["Enter to insert", "PgUp/PgDn to page", "Esc to close"],
        })
    }
}

fn popup_item(
    title: &str,
    description: &str,
    group: Option<&str>,
) -> crate::command_surface::SurfaceItem {
    crate::command_surface::SurfaceItem {
        id: String::new(),
        title: title.to_owned(),
        meta: vec![crate::chrome::MetaField {
            text: description.to_owned(),
            priority: 1,
        }],
        marker: None,
        group: group.map(str::to_owned),
    }
}

struct PopupGeometry {
    area: Rect,
    rows: Vec<surface_view::ListRow>,
    show_status: bool,
    hint_rows: usize,
}

impl PopupGeometry {
    fn hit(&self, column: u16, row: u16) -> Option<usize> {
        let relative = row.checked_sub(self.area.y + 2)?;
        if !self.area.contains(Position::new(column, row)) {
            return None;
        }
        self.rows.iter().find_map(|entry| match *entry {
            surface_view::ListRow::Item { item, row }
                if (row..entry.bottom()).contains(&relative) =>
            {
                Some(item)
            }
            _ => None,
        })
    }
}

fn popup_geometry(frame: Rect, input: Rect, popup: &ComposerPopup) -> Option<PopupGeometry> {
    let left = input.x.max(frame.x);
    let width = input.right().min(frame.right()).checked_sub(left)?;
    let bottom = input.y.clamp(frame.y, frame.bottom());
    let available = bottom.saturating_sub(frame.y).checked_sub(2)?;
    if width == 0 {
        return None;
    }

    let status_space = available.saturating_sub(if popup.items.is_empty() { 0 } else { 2 });
    let show_status = popup.status.is_some() && status_space > 0;
    let hint_rows = crate::chrome::wrap_hint_sentences(width, popup.hints)
        .len()
        .min(usize::from(status_space - u16::from(show_status)));
    let list_height = available - u16::from(show_status) - hint_rows as u16;
    let (_, rows) = surface_view::list_window(&popup.items, popup.selected, 0, list_height, 12);
    let height =
        2 + rows.last().map_or(0, |row| row.bottom()) + u16::from(show_status) + hint_rows as u16;
    Some(PopupGeometry {
        area: Rect::new(left, bottom - height, width, height),
        rows,
        show_status,
        hint_rows,
    })
}

fn composer_popup_geometry(state: &AppState, popup: &ComposerPopup) -> Option<PopupGeometry> {
    if state.blocking_layer().is_some() || state.transcript.search.open {
        return None;
    }
    popup_geometry(
        state.viewport.frame_area?,
        state.viewport.input_area?,
        popup,
    )
}

pub(crate) fn slash_menu_hit_index(state: &AppState, column: u16, row: u16) -> Option<usize> {
    let popup = ComposerPopup::slash(state.slash_menu.as_ref()?);
    composer_popup_geometry(state, &popup)?.hit(column, row)
}

pub(crate) fn mention_menu_hit_index(state: &AppState, column: u16, row: u16) -> Option<usize> {
    if state.slash_menu.is_some() {
        return None;
    }
    composer_popup_geometry(state, &ComposerPopup::mentions(state)?)?.hit(column, row)
}

pub(crate) fn mention_menu_page_size(state: &AppState) -> usize {
    let Some(popup) = ComposerPopup::mentions(state) else {
        return 1;
    };
    composer_popup_geometry(state, &popup)
        .map(|geometry| {
            geometry
                .rows
                .iter()
                .filter(|row| matches!(row, surface_view::ListRow::Item { .. }))
                .count()
                .max(1)
        })
        .unwrap_or(1)
}

pub(crate) fn composer_popup_contains(state: &AppState, column: u16, row: u16) -> bool {
    let popup = state
        .slash_menu
        .as_ref()
        .map(ComposerPopup::slash)
        .or_else(|| ComposerPopup::mentions(state));
    popup
        .and_then(|popup| composer_popup_geometry(state, &popup))
        .is_some_and(|geometry| geometry.area.contains(Position::new(column, row)))
}

fn render_slash_menu(frame: &mut Frame, input: Rect, state: &AppState, theme: &Theme) {
    if let Some(menu) = &state.slash_menu {
        render_composer_popup(frame, input, &ComposerPopup::slash(menu), &[], theme);
    }
}

fn render_mention_candidates(frame: &mut Frame, input: Rect, state: &AppState, theme: &Theme) {
    if let Some(popup) = ComposerPopup::mentions(state) {
        render_composer_popup(frame, input, &popup, &state.mention.candidates, theme);
    }
}

fn render_composer_popup(
    frame: &mut Frame,
    input: Rect,
    popup: &ComposerPopup,
    matches: &[orca_runtime::mentions::MentionCandidate],
    theme: &Theme,
) {
    let Some(geometry) = popup_geometry(frame.area(), input, popup) else {
        return;
    };
    let area = geometry.area;
    frame.render_widget(Clear, area);
    let mut lines = vec![
        crate::chrome::surface_rule(theme, area.width),
        crate::chrome::surface_title_line(theme, &popup.title, &[], 0, area.width),
    ];
    for entry in geometry.rows {
        match entry {
            surface_view::ListRow::Group { item, row } => {
                lines.resize(usize::from(row) + 2, Line::default());
                lines.push(crate::chrome::group_line(
                    theme,
                    popup.items[item].group.as_deref().unwrap_or_default(),
                ));
            }
            surface_view::ListRow::Item { item, row } => {
                lines.resize(usize::from(row) + 2, Line::default());
                let [mut title, metadata] = surface_view::surface_item_lines(
                    theme,
                    &popup.items[item],
                    item == popup.selected,
                    area.width,
                );
                if let Some(candidate) = matches.get(item) {
                    crate::chrome::highlight_item_matches(theme, &mut title, &candidate.indices);
                }
                lines.extend([title, metadata]);
            }
        }
    }
    if geometry.show_status
        && let Some(status) = &popup.status
    {
        lines.push(Line::styled(
            truncate_to_display_width(status, usize::from(area.width)),
            theme.muted_style(),
        ));
    }
    lines.extend(
        crate::chrome::hint_sentences(theme, area.width, popup.hints)
            .into_iter()
            .take(geometry.hint_rows),
    );
    frame.render_widget(Paragraph::new(lines), area);
}

/// Text for the trailing status row in the mention popup; always rendered in
/// the popup's dim style (`render_mention_candidates`), so no color travels
/// with it.
fn mention_status_text(
    phase: &SearchPhase,
    scanned_paths: usize,
    candidates_empty: bool,
) -> Option<String> {
    match phase {
        SearchPhase::Searching => Some("⋯ Searching files…".to_string()),
        SearchPhase::Scanning => Some(format!("⋯ Scanning… {scanned_paths} paths")),
        SearchPhase::Refreshing => Some("⋯ Refreshing…".to_string()),
        SearchPhase::Complete if candidates_empty => Some("⋯ No matches".to_string()),
        SearchPhase::Complete => None,
        SearchPhase::Incomplete { .. } => Some("⋯ Search incomplete".to_string()),
        SearchPhase::Stopping => Some("⋯ Stopping search…".to_string()),
    }
}

/// Fixed (not state-dependent) notice shown above the plan-approval
/// options; how many rows it wraps to at a given width is the only thing
/// that varies, and `plan_approval_popup`/`plan_approval_option_hit_index`/
/// `render_plan_approval_dialog` all need to agree on that row count.
const PLAN_READY_NOTICE: &str = "The plan is ready. Choose whether to start implementation.";

fn plan_approval_popup(area: Rect) -> Rect {
    let width = 72u16.min(area.width.saturating_sub(4));
    let inner_width = usize::from(width.saturating_sub(4));
    let notice_rows = wrap_text(PLAN_READY_NOTICE, inner_width).len() as u16;
    // notice + blank + 2 options + blank + hint, plus the 2 border rows
    // `render_plan_approval_dialog` always draws.
    let content_rows = notice_rows + 5;
    let height = content_rows
        .saturating_add(2)
        .min(area.height.saturating_sub(2))
        .max(1)
        // Belt-and-suspenders: keeps the popup inside `area` even if a
        // future non-zero-origin viewport hits the `.max(1)` floor above at
        // `area.height <= 2`, where the bottom-anchor math below would
        // otherwise place it above `area.y`.
        .min(area.height);
    let y = area
        .bottom()
        .saturating_sub(height.saturating_add(1))
        .max(area.y);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        y,
        width,
        height,
    )
}

pub(crate) fn plan_approval_option_hit_index(
    state: &AppState,
    column: u16,
    row: u16,
) -> Option<usize> {
    state.plan_approval_dialog.as_ref()?;
    let popup = plan_approval_popup(state.viewport.frame_area?);
    if column <= popup.x || column + 1 >= popup.right() {
        return None;
    }
    let inner_width = usize::from(popup.width.saturating_sub(4));
    let notice_rows = wrap_text(PLAN_READY_NOTICE, inner_width).len() as u16;
    let first_option_row = popup.y + 1 + notice_rows + 1;
    let index = row.checked_sub(first_option_row)? as usize;
    (index < 2).then_some(index)
}

fn render_plan_approval_dialog(frame: &mut Frame, state: &AppState, theme: &Theme) {
    let Some(dialog) = state.plan_approval_dialog.as_ref() else {
        return;
    };
    let popup = plan_approval_popup(frame.area());
    frame.render_widget(Clear, popup);
    let inner_width = usize::from(popup.width.saturating_sub(4));

    let target_mode = state.pre_plan_approval_mode.unwrap_or_default().as_str();
    let labels = ["Yes, implement this plan", "No, stay in Plan mode"];
    let details = [
        format!("Switch to {target_mode} and start coding."),
        "Continue planning with feedback.".to_string(),
    ];
    let label_width = labels
        .iter()
        .map(|label| UnicodeWidthStr::width(*label))
        .max()
        .unwrap_or(0);
    let mut lines: Vec<Line<'static>> = wrap_text(PLAN_READY_NOTICE, inner_width)
        .into_iter()
        .map(|row| Line::from(Span::styled(row, Style::default().fg(theme.text))))
        .collect();
    lines.push(Line::from(""));
    for (index, label) in labels.iter().enumerate() {
        lines.push(crate::chrome::option_line(
            theme,
            index == dialog.selected,
            &(index + 1).to_string(),
            label,
            label_width,
            &details[index],
            inner_width,
        ));
    }
    lines.push(Line::from(""));
    lines.push(crate::chrome::hint_line(
        theme,
        inner_width,
        &[
            ("↑↓", "move"),
            ("Enter", "confirm"),
            ("PgUp/PgDn", "review plan"),
            ("Esc", "stay in Plan mode"),
        ],
    ));

    let block = crate::chrome::panel_block(theme, "Plan ready", theme.plan_mode);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Shared layout for the approval dialog, used by the renderer and the mouse
/// hit-test so option rows can never drift apart.
struct ApprovalDialogGeometry {
    popup: Rect,
    shown_diff_lines: usize,
    /// Whether a truncation row was counted into `first_option_row`. Can be
    /// `false` even when the diff itself is truncated, if the height floor
    /// leaves no room to show the row; the renderer must key off this field,
    /// not the diff's truncation state, so it never draws a row the geometry
    /// didn't budget for.
    truncation_row: bool,
    first_option_row: u16,
}

/// Mirrors `user_input_region_height`: an upper-bound row budget for the
/// composer slot so `render()` can size `chunks[6]` before the panel exists.
/// `approval_dialog_geometry` then lays the actual content out within
/// whatever height this reserves, truncating further if it must.
fn approval_region_height(frame: Rect, dialog: &ApprovalDialog) -> u16 {
    let tool_rows = u16::from(dialog.permission_kind.is_some());
    let target_rows = u16::from(dialog.target.is_some());
    let diff_line_count = dialog.diff.as_ref().map_or(0, |diff| diff.lines().count());
    // A diff takes up to a third of the screen; PgUp/PgDn page through the
    // rest of it.
    let diff_cap = usize::from((frame.height / 3).max(8));
    let diff_rows = diff_line_count.min(diff_cap) as u16;
    let truncation_row = u16::from(diff_line_count > diff_cap);
    let option_rows = dialog.options.len() as u16;
    (2 + tool_rows + target_rows + diff_rows + truncation_row + 1 + option_rows + 1 + 1).max(8)
}

/// How many diff lines the approval panel shows at once, as last drawn.
pub(crate) fn approval_preview_page(state: &AppState) -> usize {
    match (state.approval_dialog.as_ref(), state.viewport.input_area) {
        (Some(dialog), Some(area)) => approval_dialog_geometry(area, dialog)
            .shown_diff_lines
            .max(1),
        _ => 1,
    }
}

fn approval_dialog_geometry(area: Rect, dialog: &ApprovalDialog) -> ApprovalDialogGeometry {
    // `area` is the composer slot itself now (sized by `approval_region_height`),
    // not the whole frame, so the popup fills it exactly instead of being
    // centered and width-capped by `chrome::dialog_rect`.
    let max_height = area.height;
    // Content rows once laid out: tool (0/1, permission requests only) +
    // target (0/1) + diff + truncation row + a blank separator + one row per
    // option + a trailing blank + the hint row.
    let tool_rows = u16::from(dialog.permission_kind.is_some());
    let target_rows = u16::from(dialog.target.is_some());
    let header_rows = tool_rows + target_rows;
    let fixed_content_rows = header_rows + dialog.options.len() as u16 + 3;
    let max_content_rows = max_height.saturating_sub(2);
    let available_diff_rows = max_content_rows.saturating_sub(fixed_content_rows) as usize;
    let source_diff_lines = dialog
        .diff
        .as_ref()
        .map(|diff| diff.lines().count())
        .unwrap_or(0);
    let diff_truncated = source_diff_lines > available_diff_rows;
    let truncation_row = usize::from(diff_truncated && available_diff_rows > 0);
    let shown_diff_lines =
        source_diff_lines.min(available_diff_rows.saturating_sub(truncation_row));
    let popup = area;
    // Border, then the tool/target header lines, then the bounded diff
    // block, then the blank separator before the first option.
    let first_option_row =
        popup.y + 1 + header_rows + shown_diff_lines as u16 + truncation_row as u16 + 1;
    ApprovalDialogGeometry {
        popup,
        shown_diff_lines,
        truncation_row: truncation_row > 0,
        first_option_row,
    }
}

/// Which approval option a click lands on, if any.
pub(crate) fn approval_option_hit_index(state: &AppState, column: u16, row: u16) -> Option<usize> {
    let dialog = state.approval_dialog.as_ref()?;
    let area = state.viewport.input_area?;
    let geometry = approval_dialog_geometry(area, dialog);
    let popup = geometry.popup;
    if popup.width < 3 || popup.height < 3 {
        return None;
    }
    if column <= popup.x || column + 1 >= popup.x + popup.width {
        return None;
    }
    if row + 1 >= popup.y + popup.height {
        return None;
    }
    let index = row.checked_sub(geometry.first_option_row)? as usize;
    (index < dialog.options.len()).then_some(index)
}

fn render_approval_panel(frame: &mut Frame, area: Rect, dialog: &ApprovalDialog, theme: &Theme) {
    if area.is_empty() {
        return;
    }
    let geometry = approval_dialog_geometry(area, dialog);
    let popup = geometry.popup;
    let inner_width = usize::from(popup.width.saturating_sub(4));
    let mut content: Vec<Line<'static>> = Vec::new();
    // A plain tool approval already names the tool in its title ("Approve ·
    // <tool>"); a permission request's title names the risk instead
    // ("Network Permission Required"), so the tool has to appear in the body.
    if dialog.permission_kind.is_some() {
        content.push(Line::from(vec![
            Span::styled("tool  ", theme.muted_style()),
            Span::styled(
                dialog.tool.clone(),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    // The command or path being approved is drawn as text: an escape sequence
    // in it must not be able to redraw what the user is agreeing to.
    if let Some(target) = dialog.target.as_deref() {
        content.push(Line::from(Span::styled(
            truncate_to_display_width(
                &crate::terminal_output::printable_output(target),
                inner_width,
            ),
            Style::default().fg(theme.text),
        )));
    }
    if let Some(diff) = &dialog.diff {
        let rail = Span::styled("│ ".to_string(), theme.dim_style());
        let diff = crate::terminal_output::printable_output(diff);
        let total = diff.lines().count();
        let first = dialog
            .diff_scroll
            .min(total.saturating_sub(geometry.shown_diff_lines));
        for line in diff.lines().skip(first).take(geometry.shown_diff_lines) {
            let color = if line.starts_with('+') {
                theme.diff_add
            } else if line.starts_with('-') {
                theme.diff_remove
            } else if line.starts_with("@@") || line.starts_with('$') {
                theme.border
            } else {
                theme.muted
            };
            content.push(Line::from(vec![
                rail.clone(),
                Span::styled(
                    truncate_to_display_width(line, inner_width.saturating_sub(2)),
                    Style::default().fg(color),
                ),
            ]));
        }
        if geometry.truncation_row {
            let position = if geometry.shown_diff_lines == 0 {
                "… preview truncated".to_string()
            } else {
                format!(
                    "… lines {}–{} of {total} · PgUp/PgDn scroll",
                    first + 1,
                    first + geometry.shown_diff_lines
                )
            };
            content.push(Line::from(Span::styled(position, theme.dim_style())));
        }
    }
    content.push(Line::from(""));
    let labels: Vec<String> = dialog
        .options
        .iter()
        .map(|option| approval_option_label(*option, &dialog.tool, dialog.target.as_deref()))
        .collect();
    let label_width = labels
        .iter()
        .map(|label| UnicodeWidthStr::width(label.as_str()))
        .max()
        .unwrap_or(0);
    for (index, option) in dialog.options.iter().enumerate() {
        content.push(crate::chrome::option_line(
            theme,
            index == dialog.selected,
            &option.key().to_string(),
            &labels[index],
            label_width,
            approval_option_detail(*option, &dialog.tool, dialog.target.as_deref()),
            inner_width,
        ));
    }
    content.push(Line::from(""));
    // `dialog.options` is never all four `ApprovalOption`s in numeric order
    // (see `ApprovalDialog::options_for`): a target-less call skips key 2
    // and offers 1, 3, 4. List the keys that actually exist instead of
    // advertising a `1-4` range that can pick nothing on key 2.
    let pick_keys = dialog
        .options
        .iter()
        .map(|option| option.key().to_string())
        .collect::<Vec<_>>()
        .join("/");
    content.push(crate::chrome::hint_line(
        theme,
        inner_width,
        &[
            ("↑↓", "move"),
            (pick_keys.as_str(), "pick"),
            ("Enter", "confirm"),
            ("Esc", "deny"),
        ],
    ));
    // Permission-specific risk titles stay in `ApprovalDialog::title()`; the
    // ordinary case names the tool being approved instead of a generic label.
    let title = match dialog.permission_kind {
        None => format!("Approve · {}", dialog.tool),
        Some(_) => dialog.title().trim().to_string(),
    };
    let block = crate::chrome::panel_block(theme, &title, theme.approval);
    frame.render_widget(Paragraph::new(content).block(block), popup);
}

/// A computer approval for one of the user's existing windows.
fn is_existing_window(tool: &str, target: Option<&str>) -> bool {
    tool == "computer"
        && target.is_some_and(|target| {
            orca_core::computer_apps::ComputerTarget::parse(target)
                .window
                .is_some()
        })
}

fn approval_option_label(option: ApprovalOption, tool: &str, target: Option<&str>) -> String {
    match option {
        ApprovalOption::Once
            if tool == "computer" && target.is_some_and(|target| target.ends_with("#secure")) =>
        {
            "Allow typing this once".to_string()
        }
        ApprovalOption::Once if is_existing_window(tool, target) => {
            "Allow this window once".to_string()
        }
        ApprovalOption::Once => "Allow once".to_string(),
        ApprovalOption::AlwaysTool if tool == "computer" => {
            "Allow all apps this session".to_string()
        }
        ApprovalOption::AlwaysTool => format!("Allow {tool} this session"),
        ApprovalOption::AlwaysTarget if is_existing_window(tool, target) => {
            "Allow this window this session".to_string()
        }
        ApprovalOption::AlwaysTarget if tool == "computer" => {
            "Allow this app this session".to_string()
        }
        ApprovalOption::AlwaysTarget => "Allow this exact call".to_string(),
        ApprovalOption::AlwaysTargetSaved if tool == "computer" => {
            "Always allow this app (saved)".to_string()
        }
        ApprovalOption::AlwaysTargetSaved => "Always allow this target (saved)".to_string(),
        ApprovalOption::AlwaysToolSaved if tool == "computer" => {
            "Always allow all apps (saved)".to_string()
        }
        ApprovalOption::AlwaysToolSaved => format!("Always allow {tool} (saved)"),
        ApprovalOption::AlwaysServerSaved => match orca_core::mcp_types::mcp_tool_server(tool) {
            Some(server) => format!("Always allow the {server} server (saved)"),
            None => "Always allow this server (saved)".to_string(),
        },
        ApprovalOption::Deny => "Deny".to_string(),
    }
}

fn approval_option_detail(
    option: ApprovalOption,
    tool: &str,
    target: Option<&str>,
) -> &'static str {
    match option {
        ApprovalOption::Once => "run it now",
        ApprovalOption::AlwaysTool if tool == "computer" => {
            "skip approval for every app until you quit"
        }
        ApprovalOption::AlwaysTool => "skip approval for this tool until you quit",
        ApprovalOption::AlwaysTarget if is_existing_window(tool, target) => {
            "skip approval for this window until you quit"
        }
        ApprovalOption::AlwaysTarget if tool == "computer" => {
            "skip approval for this app until you quit"
        }
        ApprovalOption::AlwaysTarget => "remember only this exact call",
        ApprovalOption::AlwaysTargetSaved if tool == "computer" => {
            "save an allow rule for this app"
        }
        ApprovalOption::AlwaysTargetSaved => "save an allow rule for this target",
        ApprovalOption::AlwaysToolSaved if tool == "computer" => "save an allow rule for every app",
        ApprovalOption::AlwaysToolSaved => "save an allow rule so future sessions skip it too",
        ApprovalOption::AlwaysServerSaved => {
            "save an allow rule covering every tool on this server"
        }
        ApprovalOption::Deny
            if is_existing_window(tool, target)
                && !target.is_some_and(|target| target.ends_with("#secure")) =>
        {
            "keep the window to yourself; Orca opens its own"
        }
        ApprovalOption::Deny => "ask Orca for another way",
    }
}

/// Which session (index into `session_picker_sessions`) a click lands on,
/// replicating `render_session_picker`'s line layout: three header lines,
/// then one title line per filtered session plus an optional metadata line.
/// Long wrapped titles can shift rows below them; the mapping is then off by
/// the wrapped amount, which degrades to selecting a neighbour.
pub(crate) fn session_picker_hit_index(state: &AppState, row: u16) -> Option<usize> {
    let area = state.viewport.frame_area?;
    if area.width < 3 || area.height < 3 {
        return None;
    }
    let inner_top = area.y + 1;
    let inner_bottom = area.y + area.height - 1;
    if row < inner_top + 3 || row >= inner_bottom {
        return None;
    }
    let mut current = inner_top + 3;
    for picker_row in state.session_picker_rows() {
        let rows = match picker_row {
            SessionPickerRow::Group { .. } => 1,
            SessionPickerRow::Session(index) => {
                let session = &state.session_picker_sessions[index];
                1 + u16::from(session_permission_metadata_label(session).is_some())
            }
        };
        if row >= current && row < current + rows {
            return match picker_row {
                SessionPickerRow::Group { .. } => None,
                SessionPickerRow::Session(index) => Some(index),
            };
        }
        current = current.saturating_add(rows);
        if current >= inner_bottom {
            break;
        }
    }
    None
}

/// Map a click inside the composer to a `(row, col)` cursor position in the
/// textarea, replicating `render_composer`'s wrap and scroll behavior.
pub(crate) fn composer_click_target(
    textarea: &TextArea,
    area: Rect,
    column: u16,
    row: u16,
) -> Option<(u16, u16)> {
    let inner = composer_inner(area);
    if inner.is_empty() || !inner.contains(ratatui::layout::Position::new(column, row)) {
        return None;
    }
    if textarea.is_empty() {
        return Some((0, 0));
    }

    let width = inner.width as usize;
    let layout = textarea_visual_layout(textarea, width);
    if layout.rows.is_empty() {
        return Some((0, 0));
    }

    // Same scroll-to-cursor behavior as render_input.
    let start = textarea_visible_start(&layout, inner.height as usize);
    let clicked = (start + (row - inner.y) as usize).min(layout.rows.len() - 1);
    let target = (column - inner.x) as usize;
    if clicked == layout.cursor_visual_row && target == layout.cursor_display_col {
        let DataCursor(cursor_row, cursor_col) = textarea.cursor();
        return Some((
            cursor_row.min(u16::MAX as usize) as u16,
            cursor_col.min(u16::MAX as usize) as u16,
        ));
    }

    let visual_row = &layout.rows[clicked];
    let logical_row = visual_row.logical_row;

    // Walk display widths to find the character cell under the pointer.
    let mut acc = 0usize;
    let mut char_col = visual_row.logical_range.start;
    let mut leading_zero_width_start = None;
    for grapheme in &visual_row.graphemes {
        if grapheme.width == 0 {
            if acc == 0 {
                leading_zero_width_start.get_or_insert(grapheme.logical_range.start);
            }
            char_col = grapheme.logical_range.end;
            continue;
        }
        if grapheme.width > 0 && target < acc + grapheme.width {
            char_col = leading_zero_width_start.unwrap_or(grapheme.logical_range.start);
            break;
        }
        leading_zero_width_start = None;
        acc += grapheme.width;
        char_col = grapheme.logical_range.end;
    }
    Some((
        logical_row.min(u16::MAX as usize) as u16,
        char_col.min(u16::MAX as usize) as u16,
    ))
}

/// One selectable action row on the first-run welcome step. The active row is
/// marked with a caret and a brighter foreground so keyboard focus is visible
/// without inverting the background.
fn setup_option_line<'a>(selected: bool, label: &str, key: &str, theme: &Theme) -> Line<'a> {
    crate::chrome::option_line(theme, selected, key, label, 20, "", 60)
}

/// Wraps an unbounded interpolated value (a filesystem path, an error
/// message) instead of letting an un-`.wrap()`ped `Paragraph` clip it, since
/// the setup popups are sized from their exact row count. Continuation rows
/// get a two-space indent so they read as part of the same entry.
fn wrap_notice_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(text, width.saturating_sub(2))
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let row = if index == 0 { row } else { format!("  {row}") };
            Line::from(Span::styled(row, style))
        })
        .collect()
}

fn render_setup(frame: &mut Frame, state: &AppState, textarea: &TextArea, theme: &Theme) {
    let area = frame.area();

    match state.setup_step {
        0 => {
            let width = 78u16.min(area.width.saturating_sub(4));
            let inner_width = usize::from(width.saturating_sub(4));
            // Content rows the popup can actually draw: its own height cap,
            // minus the panel border, and never past the frame.
            let max_rows = usize::from(area.height.saturating_sub(4)).min(26);

            let workspace_lines = || {
                state.first_run.as_ref().map(|first_run| {
                    wrap_notice_line(
                        &format!("Workspace: {}", path_for_display(&first_run.workspace)),
                        inner_width,
                        Style::default().fg(theme.border),
                    )
                })
            };
            let trust_line = || {
                state.first_run.as_ref().map(|first_run| {
                    Line::from(Span::styled(
                        format!(
                            "Folder trust: {}",
                            if first_run.workspace_trusted {
                                "trusted"
                            } else {
                                "untrusted"
                            }
                        ),
                        Style::default().fg(if first_run.workspace_trusted {
                            theme.warning
                        } else {
                            theme.success
                        }),
                    ))
                })
            };

            let mut details: Vec<Line<'static>> = Vec::new();
            if let Some(lines) = workspace_lines() {
                details.extend(lines);
            }
            if let Some(first_run) = &state.first_run {
                details.extend(wrap_notice_line(
                    &format!("Auth file: {}", path_for_display(&first_run.auth_path)),
                    inner_width,
                    Style::default().fg(theme.muted),
                ));
            }
            if let Some(line) = trust_line() {
                details.push(line);
            }
            if let Some(first_run) = &state.first_run {
                details.extend(wrap_notice_line(
                    "Generated tools remain sandboxed and may request explicit access.",
                    inner_width,
                    Style::default().fg(theme.text),
                ));
                details.push(Line::from(Span::styled(
                    format!(
                        "Local doctor checks: {} pass, {} warn, {} fail",
                        first_run
                            .diagnostics
                            .checks
                            .iter()
                            .filter(|check| {
                                check.status == orca_runtime::diagnostics::DiagnosticStatus::Pass
                            })
                            .count(),
                        first_run
                            .diagnostics
                            .checks
                            .iter()
                            .filter(|check| {
                                check.status == orca_runtime::diagnostics::DiagnosticStatus::Warn
                            })
                            .count(),
                        first_run
                            .diagnostics
                            .checks
                            .iter()
                            .filter(|check| {
                                check.status == orca_runtime::diagnostics::DiagnosticStatus::Fail
                            })
                            .count(),
                    ),
                    Style::default().fg(theme.muted),
                )));
            } else if let Some(error) = &state.first_run_error {
                details.extend(wrap_notice_line(
                    &format!("Cannot inspect security state: {error}"),
                    inner_width,
                    Style::default().fg(theme.error),
                ));
            }

            let options = [
                setup_option_line(
                    state.setup_selection == crate::setup_actions::SETUP_TRUST_SELECTION,
                    "Trust workspace",
                    "T",
                    theme,
                ),
                setup_option_line(
                    state.setup_selection == crate::setup_actions::SETUP_UNTRUSTED_SELECTION,
                    "Continue untrusted",
                    "U",
                    theme,
                ),
                setup_option_line(
                    state.setup_selection == crate::setup_actions::SETUP_EXIT_SELECTION,
                    "Exit",
                    "E",
                    theme,
                ),
            ];
            // The actions row count adapts to the frame: on a 12-row terminal
            // there is no room for a blank row or the key hint, and dropping
            // them is always better than dropping the options themselves.
            let mut actions: Vec<Line<'static>> = Vec::new();
            if max_rows > options.len() {
                actions.push(Line::from(""));
            }
            actions.extend(options);
            let hint = crate::chrome::hint_line(
                theme,
                inner_width,
                &[("↑↓", "move"), ("Enter", "select"), ("Esc", "exit")],
            );
            if max_rows > actions.len() + 1 {
                actions.push(Line::from(""));
                actions.push(hint);
            } else if max_rows > actions.len() {
                actions.push(hint);
            }

            let mut content = wrap_notice_line(
                "Before the first run, review this workspace security boundary.",
                inner_width,
                Style::default().fg(theme.text),
            );
            content.extend(details);
            content.extend(actions.clone());
            if content.len() > max_rows {
                // Short frame: the prose and the auth/doctor rows are context,
                // the trust state and the three options are the decision. Keep
                // the decision, drop the context from the top.
                let mut compact: Vec<Line<'static>> = Vec::new();
                if let Some(lines) = workspace_lines() {
                    compact.extend(lines);
                }
                if let Some(line) = trust_line() {
                    compact.push(line);
                }
                while compact.len() + actions.len() > max_rows && !compact.is_empty() {
                    compact.remove(0);
                }
                compact.extend(actions);
                content = compact;
            }

            // Sized to the security notice's real content instead of a fixed
            // height so a trust-state-free first run doesn't pad with blank rows.
            let popup_area = crate::chrome::dialog_rect(area, width, content.len() as u16, 26);
            let block = crate::chrome::panel_block(theme, "Welcome", theme.border);
            let paragraph = Paragraph::new(content).block(block);
            frame.render_widget(paragraph, popup_area);
        }
        1 => {
            let width = 60u16.min(area.width.saturating_sub(4));
            let content = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  Step 1: API Key",
                    Style::default()
                        .fg(theme.border)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  Orca needs a DeepSeek API key to function.",
                    Style::default().fg(theme.text),
                )),
                Line::from(Span::styled(
                    "  https://platform.deepseek.com/api_keys",
                    Style::default().fg(theme.plan_mode),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  Paste below and press Enter:",
                    Style::default().fg(theme.muted),
                )),
            ];
            // Content rows plus the 3-row textarea surface below it.
            let textarea_rows = 3u16;
            let popup_area =
                crate::chrome::dialog_rect(area, width, content.len() as u16 + textarea_rows, 14);

            let block = crate::chrome::panel_block(theme, "Setup", theme.border);
            // Derive the textarea's rect from the block's own inset instead
            // of re-deriving the border offset by hand, so it always lines
            // up with the padded text above it (`panel_block` reserves one
            // cell of padding beyond the border on each side).
            let inner = Layout::vertical([Constraint::Min(3), Constraint::Length(textarea_rows)])
                .split(block.inner(popup_area));

            let paragraph = Paragraph::new(content).block(block);
            frame.render_widget(paragraph, popup_area);
            render_textarea_surface(frame, inner[1], textarea, None, theme, true);
        }
        2 => {
            let width = 60u16.min(area.width.saturating_sub(4));
            let inner_width = usize::from(width.saturating_sub(4));

            let auth_path = state
                .first_run
                .as_ref()
                .map(|first_run| path_for_display(&first_run.auth_path))
                .unwrap_or_else(|| "~/.orca/auth.json".to_string());
            let mut content = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  ✓ API key saved successfully!",
                    Style::default()
                        .fg(theme.success)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            // Pre-wrap: a real support-directory path can exceed the popup
            // width, and the popup below is sized from `content.len()`.
            content.extend(wrap_notice_line(
                &format!("  Saved to: {auth_path}"),
                inner_width,
                Style::default().fg(theme.muted),
            ));
            content.extend([
                Line::from(""),
                Line::from(Span::styled(
                    "  You're all set! Orca is ready to use.",
                    Style::default().fg(theme.text),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  Press Enter to start...",
                    Style::default().fg(theme.muted),
                )),
            ]);
            let popup_area = crate::chrome::dialog_rect(area, width, content.len() as u16, 12);

            let block = crate::chrome::panel_block(theme, "Setup Complete", theme.success);

            let paragraph = Paragraph::new(content).block(block);
            frame.render_widget(paragraph, popup_area);
        }
        _ => {}
    }
}

struct PendingCodeBlock {
    language: Option<String>,
    source: String,
}

fn append_code_block(lines: &mut Vec<Line<'static>>, pending: PendingCodeBlock, theme: &Theme) {
    let highlighted = pending.language.as_deref().and_then(|language| {
        highlight_code(
            &pending.source,
            language,
            theme.syntax_theme,
            theme.color_level,
        )
    });

    if let Some(highlighted) = highlighted {
        for mut source_line in highlighted {
            source_line.insert(0, Span::raw("  "));
            lines.push(Line::from(source_line));
        }
    } else {
        let style = Style::default().fg(theme.muted);
        for source_line in pending.source.lines() {
            lines.push(Line::from(Span::styled(format!("  {source_line}"), style)));
        }
    }
}

fn render_markdown(input: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    let parser = Parser::new_ext(input, opts);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default().fg(theme.text)];
    let mut pending_code_block: Option<PendingCodeBlock> = None;
    let mut list_depth: u16 = 0;

    // Table buffering state
    let mut in_table = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();

    for event in parser {
        if let Some(pending) = pending_code_block.as_mut() {
            match event {
                Event::Text(text) => pending.source.push_str(&text),
                Event::End(TagEnd::CodeBlock) => {
                    let pending = pending_code_block
                        .take()
                        .expect("pending code block exists");
                    append_code_block(&mut lines, pending, theme);
                }
                _ => {}
            }
            continue;
        }

        // When inside a table, buffer content instead of rendering immediately
        if in_table {
            match event {
                Event::Start(Tag::TableHead) => {}
                Event::Start(Tag::TableRow) => {}
                Event::Start(Tag::TableCell) => {
                    current_cell.clear();
                }
                Event::End(TagEnd::TableCell) => {
                    current_row.push(std::mem::take(&mut current_cell));
                }
                Event::End(TagEnd::TableRow) | Event::End(TagEnd::TableHead) => {
                    table_rows.push(std::mem::take(&mut current_row));
                }
                Event::End(TagEnd::Table) => {
                    render_table(&table_rows, &mut lines, width, theme);
                    table_rows.clear();
                    in_table = false;
                }
                Event::Text(text) => {
                    current_cell.push_str(&text);
                }
                Event::Code(code) => {
                    current_cell.push('`');
                    current_cell.push_str(&code);
                    current_cell.push('`');
                }
                _ => {}
            }
            continue;
        }

        match event {
            Event::Start(Tag::Table(_alignments)) => {
                flush_line(&mut current_spans, &mut lines);
                in_table = true;
                table_rows.clear();
            }
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    let color = match level {
                        pulldown_cmark::HeadingLevel::H1 => theme.markdown_h1,
                        pulldown_cmark::HeadingLevel::H2 => theme.markdown_h2,
                        _ => theme.markdown_h3,
                    };
                    style_stack.push(Style::default().fg(color).add_modifier(Modifier::BOLD));
                }
                Tag::Strong => {
                    let base = *style_stack.last().unwrap_or(&Style::default());
                    style_stack.push(base.add_modifier(Modifier::BOLD));
                }
                Tag::Emphasis => {
                    let base = *style_stack.last().unwrap_or(&Style::default());
                    style_stack.push(base.add_modifier(Modifier::ITALIC));
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut current_spans, &mut lines);
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => Some(info.into_string()),
                        CodeBlockKind::Indented => None,
                    };
                    pending_code_block = Some(PendingCodeBlock {
                        language,
                        source: String::new(),
                    });
                }
                Tag::List(_) => {
                    list_depth += 1;
                }
                Tag::Item => {
                    let indent = "  ".repeat(list_depth.saturating_sub(1) as usize);
                    current_spans.push(Span::styled(
                        format!("{indent}• "),
                        Style::default().fg(theme.muted),
                    ));
                }
                Tag::BlockQuote(_) => {
                    current_spans.push(Span::styled("│ ", Style::default().fg(theme.muted)));
                    let base = *style_stack.last().unwrap_or(&Style::default());
                    style_stack.push(base.fg(theme.muted));
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::Strong | TagEnd::Emphasis => {
                    style_stack.pop();
                }
                TagEnd::Paragraph => {
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::List(_) => {
                    list_depth = list_depth.saturating_sub(1);
                }
                TagEnd::Item => {
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::BlockQuote(_) => {
                    style_stack.pop();
                    flush_line(&mut current_spans, &mut lines);
                }
                _ => {}
            },
            Event::Text(text) => {
                let style = *style_stack.last().unwrap_or(&Style::default());
                current_spans.push(Span::styled(text.to_string(), style));
            }
            Event::Code(code) => {
                current_spans.push(Span::styled(
                    format!("`{code}`"),
                    Style::default().fg(theme.markdown_inline_code),
                ));
            }
            // A terminal renders no HTML; show it as the text it is.
            Event::InlineHtml(html) => {
                let style = *style_stack.last().unwrap_or(&Style::default());
                current_spans.push(Span::styled(html.to_string(), style));
            }
            Event::Html(html) => {
                let style = *style_stack.last().unwrap_or(&Style::default());
                for (index, line) in html.trim_end_matches('\n').split('\n').enumerate() {
                    if index > 0 {
                        flush_line(&mut current_spans, &mut lines);
                    }
                    current_spans.push(Span::styled(line.to_string(), style));
                }
                flush_line(&mut current_spans, &mut lines);
            }
            Event::SoftBreak | Event::HardBreak => {
                flush_line(&mut current_spans, &mut lines);
            }
            _ => {}
        }
    }

    flush_line(&mut current_spans, &mut lines);
    lines
}

fn render_table(
    rows: &[Vec<String>],
    lines: &mut Vec<Line<'static>>,
    available_width: usize,
    theme: &Theme,
) {
    if rows.is_empty() {
        return;
    }

    let num_cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if num_cols == 0 {
        return;
    }

    let ideal_widths: Vec<usize> = (0..num_cols)
        .map(|col| {
            rows.iter()
                .map(|row| {
                    row.get(col)
                        .map(|c| UnicodeWidthStr::width(c.as_str()))
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0)
                .max(3)
        })
        .collect();

    let col_gap: usize = 2;
    let overhead = col_gap * (num_cols.saturating_sub(1));
    let ideal_total = ideal_widths.iter().sum::<usize>() + overhead;

    if ideal_total <= available_width {
        render_table_grid(rows, &ideal_widths, col_gap, lines, theme);
    } else {
        let col_widths = allocate_column_widths(&ideal_widths, available_width, col_gap);
        let max_col = col_widths.iter().copied().max().unwrap_or(0);
        if max_col < 12 && num_cols > 2 {
            render_table_as_records(rows, lines, available_width, theme);
        } else {
            render_table_grid(rows, &col_widths, col_gap, lines, theme);
        }
    }
    lines.push(Line::from(""));
}

fn allocate_column_widths(
    ideal_widths: &[usize],
    available_width: usize,
    col_gap: usize,
) -> Vec<usize> {
    let num_cols = ideal_widths.len();
    let overhead = col_gap * num_cols.saturating_sub(1);
    let usable = available_width.saturating_sub(overhead);

    let min_widths: Vec<usize> = ideal_widths.iter().map(|&w| w.min(6).max(3)).collect();
    let min_total: usize = min_widths.iter().sum();

    if usable <= min_total {
        return min_widths;
    }

    let ideal_total: usize = ideal_widths.iter().sum();
    if ideal_total <= usable {
        return ideal_widths.to_vec();
    }

    let mut widths = ideal_widths.to_vec();
    let mut excess = ideal_total - usable;

    while excess > 0 {
        let max_w = widths.iter().copied().max().unwrap_or(0);
        if max_w <= 6 {
            break;
        }
        let max_count = widths.iter().filter(|&&w| w == max_w).count();
        let second_max = widths
            .iter()
            .copied()
            .filter(|&w| w < max_w)
            .max()
            .unwrap_or(6);
        let shrink_each = (max_w - second_max).min((excess + max_count - 1) / max_count);
        for w in &mut widths {
            if *w == max_w {
                let s = shrink_each.min(excess);
                *w -= s;
                excess -= s;
                if excess == 0 {
                    break;
                }
            }
        }
    }

    for (w, &min_w) in widths.iter_mut().zip(min_widths.iter()) {
        *w = (*w).max(min_w);
    }
    widths
}

fn render_table_grid(
    rows: &[Vec<String>],
    col_widths: &[usize],
    col_gap: usize,
    lines: &mut Vec<Line<'static>>,
    theme: &Theme,
) {
    let header_style = Style::default()
        .fg(theme.markdown_h1)
        .add_modifier(Modifier::BOLD);
    let cell_style = Style::default().fg(theme.text);
    let separator_style = Style::default().fg(theme.muted);
    let gap_str: String = " ".repeat(col_gap);

    for (row_idx, row) in rows.iter().enumerate() {
        let wrapped_cells: Vec<Vec<String>> = row
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let w = col_widths.get(i).copied().unwrap_or(6);
                wrap_text(cell, w)
            })
            .collect();

        let max_lines = wrapped_cells.iter().map(|c| c.len()).max().unwrap_or(1);
        let style = if row_idx == 0 {
            header_style
        } else {
            cell_style
        };

        for line_idx in 0..max_lines {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (col_idx, wrapped) in wrapped_cells.iter().enumerate() {
                let w = col_widths.get(col_idx).copied().unwrap_or(6);
                let text = wrapped.get(line_idx).map(|s| s.as_str()).unwrap_or("");
                let display_width = UnicodeWidthStr::width(text);
                let padding = w.saturating_sub(display_width);
                spans.push(Span::styled(
                    format!("{text}{}", " ".repeat(padding)),
                    style,
                ));
                if col_idx < col_widths.len() - 1 {
                    spans.push(Span::styled(gap_str.clone(), separator_style));
                }
            }
            lines.push(Line::from(spans));
        }

        if row_idx == 0 {
            let sep: String = col_widths
                .iter()
                .enumerate()
                .map(|(i, &w)| {
                    let seg = "━".repeat(w);
                    if i < col_widths.len() - 1 {
                        format!("{seg}{}", " ".repeat(col_gap))
                    } else {
                        seg
                    }
                })
                .collect();
            lines.push(Line::from(Span::styled(sep, separator_style)));
        }
    }
}

fn render_table_as_records(
    rows: &[Vec<String>],
    lines: &mut Vec<Line<'static>>,
    available_width: usize,
    theme: &Theme,
) {
    let header_style = Style::default()
        .fg(theme.markdown_h1)
        .add_modifier(Modifier::BOLD);
    let key_style = Style::default().fg(theme.markdown_h3);
    let value_style = Style::default().fg(theme.text);
    let separator_style = Style::default().fg(theme.muted);

    let headers: Vec<&str> = rows
        .first()
        .map(|r| r.iter().map(|s| s.as_str()).collect())
        .unwrap_or_default();

    let max_key_width = headers
        .iter()
        .map(|h| UnicodeWidthStr::width(*h))
        .max()
        .unwrap_or(0);

    let value_indent = max_key_width + 3;
    let value_width = available_width.saturating_sub(value_indent).max(10);

    for (row_idx, row) in rows.iter().enumerate().skip(1) {
        let record_label = format!("─── Record {} ", row_idx);
        let fill = "─"
            .repeat(available_width.saturating_sub(UnicodeWidthStr::width(record_label.as_str())));
        lines.push(Line::from(vec![
            Span::styled(record_label, separator_style),
            Span::styled(fill, separator_style),
        ]));

        for (col_idx, cell) in row.iter().enumerate() {
            let key = headers.get(col_idx).copied().unwrap_or("?");
            let key_pad = max_key_width.saturating_sub(UnicodeWidthStr::width(key));

            let wrapped_value = wrap_text(cell, value_width);
            if let Some(first_line) = wrapped_value.first() {
                lines.push(Line::from(vec![
                    Span::styled(format!("{}{}: ", " ".repeat(key_pad), key), key_style),
                    Span::styled(first_line.clone(), value_style),
                ]));
            }
            for extra_line in wrapped_value.iter().skip(1) {
                lines.push(Line::from(vec![
                    Span::styled(" ".repeat(value_indent).to_string(), value_style),
                    Span::styled(extra_line.clone(), value_style),
                ]));
            }
        }
        lines.push(Line::from(""));
    }

    if !headers.is_empty() && rows.len() > 1 {
        let header_line = headers.join(" │ ");
        lines.insert(
            lines.len().saturating_sub(rows.len()), // insert near the top section
            Line::from(Span::styled(
                format!("Columns: {header_line}"),
                header_style,
            )),
        );
    }
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let text_width = UnicodeWidthStr::width(text);
    if text_width <= width {
        return vec![text.to_string()];
    }

    let mut result: Vec<String> = Vec::new();
    let mut current_line = String::new();
    let mut current_width: usize = 0;

    for word in text.split_inclusive(|c: char| c.is_whitespace() || c == '/' || c == '-') {
        let word_width = UnicodeWidthStr::width(word);
        if current_width + word_width <= width || current_line.is_empty() {
            current_line.push_str(word);
            current_width += word_width;
        } else {
            result.push(current_line.trim_end().to_string());
            current_line = word.to_string();
            current_width = word_width;
        }
    }
    if !current_line.is_empty() {
        result.push(current_line.trim_end().to_string());
    }

    if result.is_empty() {
        result.push(String::new());
    }
    result
}

fn flush_line(spans: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>) {
    if !spans.is_empty() {
        lines.push(Line::from(std::mem::take(spans)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{TuiEvent, TuiInteractionKey, TuiInteractionKind};
    use crate::surface_projection::SurfaceProjectionState;
    use crate::test_support::{assert_golden, frame_string, golden_state, test_state};
    use crate::types::{
        ApprovalDialog, PlanApprovalDialog, RewindPhase, RewindState, SlashMenu, SlashMenuItem,
    };
    use chrono::Utc;
    use crossbeam_channel as mpsc;
    use orca_core::config::{AdditionalWorkingDirectory, ThemeName};
    use orca_core::goal_types::{ThreadGoal, ThreadGoalStatus};
    use orca_core::plan_types::{PlanItem, PlanStatus};
    use orca_core::task_types::TaskLifetime;
    use orca_runtime::history::SessionSummary;
    use ratatui::backend::Backend;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    std::thread_local! {
        // Count actual marker classification work, without elapsed-time thresholds.
        pub(super) static TOOL_IMAGE_MARKER_CHECKS: std::cell::Cell<usize> = const {
            std::cell::Cell::new(0)
        };
    }

    fn set_surface_metrics(
        state: &mut AppState,
        used_tokens: usize,
        limit_tokens: usize,
        usage: orca_core::cost_types::UsageTotals,
    ) {
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            SurfaceProjectionState {
                cursor: crate::surface_projection::test_surface_cursor(1),
                session_id: Some(
                    state
                        .current_session_id()
                        .unwrap_or("metrics-test")
                        .to_string(),
                ),
                title: state
                    .current_session_title()
                    .unwrap_or("Metrics test")
                    .to_string(),
                usage_revision: 1,
                usage,
                context_revision: 1,
                context_used_tokens: used_tokens,
                context_limit_tokens: limit_tokens,
                workflow_tasks: state.workflow_tasks().to_vec(),
                current_goal: state.current_goal().cloned(),
                foreground_operation_id: None,
                recoverable_operation_id: None,
                goal_presentation: None,
                session_presentation: None,
                mcp_catalog: Default::default(),
            },
        )));
    }

    fn set_surface_context(state: &mut AppState, used_tokens: usize, limit_tokens: usize) {
        set_surface_metrics(
            state,
            used_tokens,
            limit_tokens,
            orca_core::cost_types::UsageTotals::default(),
        );
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum CursorEvent {
        Show,
        Hide,
        Move(Position),
    }

    struct RecordingBackend {
        inner: ratatui::backend::TestBackend,
        events: Arc<Mutex<Vec<CursorEvent>>>,
    }

    impl RecordingBackend {
        fn new(width: u16, height: u16) -> (Self, Arc<Mutex<Vec<CursorEvent>>>) {
            let events = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    inner: ratatui::backend::TestBackend::new(width, height),
                    events: Arc::clone(&events),
                },
                events,
            )
        }
    }

    /// `TestBackend` cannot fail, so its results pass through unchanged.
    fn infallible<T>(result: Result<T, std::convert::Infallible>) -> std::io::Result<T> {
        result.map_err(|never| match never {})
    }

    impl Backend for RecordingBackend {
        type Error = std::io::Error;

        fn draw<'a, I>(&mut self, content: I) -> std::io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            infallible(self.inner.draw(content))
        }

        fn hide_cursor(&mut self) -> std::io::Result<()> {
            self.events.lock().unwrap().push(CursorEvent::Hide);
            infallible(self.inner.hide_cursor())
        }

        fn show_cursor(&mut self) -> std::io::Result<()> {
            self.events.lock().unwrap().push(CursorEvent::Show);
            infallible(self.inner.show_cursor())
        }

        fn get_cursor_position(&mut self) -> std::io::Result<Position> {
            infallible(self.inner.get_cursor_position())
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> std::io::Result<()> {
            let position = position.into();
            self.events
                .lock()
                .unwrap()
                .push(CursorEvent::Move(position));
            infallible(self.inner.set_cursor_position(position))
        }

        fn clear(&mut self) -> std::io::Result<()> {
            infallible(self.inner.clear())
        }

        fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> std::io::Result<()> {
            infallible(self.inner.clear_region(clear_type))
        }

        fn append_lines(&mut self, line_count: u16) -> std::io::Result<()> {
            infallible(self.inner.append_lines(line_count))
        }

        fn size(&self) -> std::io::Result<ratatui::layout::Size> {
            infallible(self.inner.size())
        }

        fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
            infallible(self.inner.window_size())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            infallible(self.inner.flush())
        }

        fn scroll_region_up(&mut self, region: Range<u16>, line_count: u16) -> std::io::Result<()> {
            infallible(self.inner.scroll_region_up(region, line_count))
        }

        fn scroll_region_down(
            &mut self,
            region: Range<u16>,
            line_count: u16,
        ) -> std::io::Result<()> {
            infallible(self.inner.scroll_region_down(region, line_count))
        }
    }

    fn take_cursor_events(events: &Arc<Mutex<Vec<CursorEvent>>>) -> Vec<CursorEvent> {
        std::mem::take(&mut *events.lock().unwrap())
    }

    fn foregrounds(line: &Line<'static>) -> HashSet<Color> {
        line.spans.iter().filter_map(|span| span.style.fg).collect()
    }

    fn rendered_text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn errors_render_cause_next_step_and_stable_diagnostic_code() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let lines = build_lines_for_message(
            &ChatMessage::Error("DeepSeek provider error: 429 rate limit exceeded".to_string()),
            &theme,
            100,
            0,
            false,
            None,
        );
        let rendered = rendered_text(&lines);

        assert_eq!(
            rendered,
            [
                "    ✗ Provider limit reached  [provider.rate_limit]",
                "      cause  DeepSeek provider error: 429 rate limit exceeded",
                "      next   Wait before retrying and check the provider account quota if the error persists.",
            ]
        );
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.error));
        assert_eq!(lines[0].spans[2].style.fg, Some(theme.error));
        assert_eq!(lines[1].spans[0].style.fg, Some(theme.muted));
        assert_eq!(lines[1].spans[1].style.fg, Some(theme.muted));
    }

    const REFINED_TOOL_DIFF: &str = "\
--- a/item.py
+++ b/item.py
@@ -1,2 +1,2 @@
-value = 1
+value = 2
 print(value)
";

    fn refined_tool_message() -> ChatMessage {
        ChatMessage::ToolCall {
            id: "edit-1".to_string(),
            name: "edit".to_string(),
            target: Some("item.py".to_string()),
            status: "completed".to_string(),
            output: None,
            diff: Some(REFINED_TOOL_DIFF.to_string()),
            kind: None,
            expanded: false,
        }
    }

    #[test]
    fn live_subagent_progress_label_leads_with_activity() {
        let mut task = workflow_task_for_agent_dashboard(
            "auth audit",
            "auth",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.task_type = TaskType::Subagent;
        task.workflow_agents.clear();
        task.agent_type = Some("general".to_string());
        task.subagent_turn = Some(3);
        task.subagent_current_activity = Some("bash: cargo test auth".to_string());

        let label = subagent_progress_label_with_activity_limit(&task, None);

        assert!(label.starts_with("bash: cargo test auth"));
        assert!(label.contains("general"));
    }

    fn queued(text: &str) -> crate::queued_input::QueuedUserMessage {
        crate::queued_input::QueuedUserMessage::from_composer(
            text.to_string(),
            Vec::new(),
            orca_runtime::mentions::MentionBindings::default(),
        )
        .unwrap()
    }

    #[test]
    fn queued_preview_uses_two_three_and_exactly_three_rows() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        for (count, expected_rows) in [(1, 2), (2, 3), (3, 3), (10, 3), (64, 3)] {
            let mut state = test_state();
            for index in 0..count {
                state
                    .enqueue_user_message(queued(&format!("item {index}")))
                    .unwrap();
            }
            let lines = queued_preview_lines(&state, 80, &theme);
            assert_eq!(lines.len(), expected_rows, "count={count}");
            assert!(lines[0].to_string().contains(&format!("Queued {count}")));
            assert!(lines[1].to_string().contains("item 0"));
            if count > 2 {
                assert!(
                    lines[2]
                        .to_string()
                        .contains(&format!("item {}", count - 1))
                );
            }
        }
    }

    #[test]
    fn held_messages_are_listed_above_the_composer_until_the_conversation_starts() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.startup_history_pending = true;
        for text in ["first", "second", "third"] {
            state
                .held_submissions
                .push(crate::queued_input::HeldSubmission::FollowUp(queued(text)));
        }

        let lines = queued_preview_lines(&state, 80, &theme)
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert_eq!(
            lines,
            [
                " Held until the conversation starts · 3",
                " ↳ first",
                " … 2 more · latest: third",
            ]
        );
        // Not under the runtime's header: its keys act on its queue.
        assert!(!lines.iter().any(|line| line.contains("Ctrl+Enter")));
        // Running as far as the TUI knows, as it is once the prompt is sent.
        state.enter_running();
        assert_eq!(queued_preview_lines(&state, 80, &theme).len(), 3);
    }

    /// The queued message the runtime has sent is the turn under way, shown
    /// in the conversation as the user's message: the strip lists only the
    /// ones still waiting, as the queue it is.
    #[test]
    fn a_sent_queued_message_leaves_the_strip() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.update(TuiEvent::PromptQueueUpdated(
            crate::test_support::runtime_queue_running_the_first(&["sent", "waiting"]),
        ));

        let lines = queued_preview_lines(&state, 80, &theme)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("Queued 1"), "{lines:?}");
        assert!(lines[1].contains("waiting"), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains("sent")), "{lines:?}");
    }

    #[test]
    fn held_messages_leave_the_strip_to_the_runtimes_queue_once_it_has_them() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.awaited_turn = Some(crate::protocol::SubmitToken::new(1));
        state
            .held_submissions
            .push(crate::queued_input::HeldSubmission::FollowUp(queued(
                "held",
            )));
        assert!(
            queued_preview_lines(&state, 80, &theme)[0]
                .to_string()
                .contains("Held until")
        );

        // Released: the runtime's queue lists it, and the held list does not.
        state.awaited_turn = None;
        state.held_submissions.clear();
        state.enqueue_user_message(queued("held")).unwrap();
        let lines = queued_preview_lines(&state, 80, &theme);

        assert_eq!(lines.len(), 2);
        assert!(lines[0].to_string().contains("Queued 1"));
        assert!(lines[1].to_string().contains("held"));
    }

    /// Held messages stay on screen until the conversation starts, whatever
    /// runs before it: a `/compact` typed before the history, or a turn that
    /// waits for an approval or an answer in a panel that takes the
    /// composer's place. The strip lists them above what holds the input.
    #[test]
    fn held_messages_stay_listed_while_a_command_or_a_prompt_runs_before_the_history() {
        let compacting: fn(&mut AppState) = |state| state.status = AppStatus::Compacting;
        let waiting_for_approval: fn(&mut AppState) = |state| {
            state.status = AppStatus::WaitingApproval;
            state.approval_dialog = Some(ApprovalDialog {
                id: "1".into(),
                interaction: None,
                tool: "bash".into(),
                target: Some("cargo test".into()),
                permission_kind: None,
                background_task_id: None,
                selected: 0,
                options: ApprovalDialog::options_for("bash", Some("cargo test")),
                diff: None,
                diff_scroll: 0,
            });
        };
        let waiting_for_an_answer: fn(&mut AppState) = |state| {
            state.status = AppStatus::WaitingUserInput;
            state.user_input_dialog = Some(UserInputDialog::new(
                crate::protocol::TuiUserInputQuestionnaire {
                    questions: vec![crate::protocol::TuiUserInputQuestion {
                        id: "question-1".to_string(),
                        header: "Task".to_string(),
                        question: "Which path?".to_string(),
                        options: vec![crate::protocol::TuiUserInputOption {
                            label: "Audit".to_string(),
                            description: "Run existing checks".to_string(),
                            preview: None,
                        }],
                        multi_select: false,
                    }],
                },
            ));
        };
        for (running, enter) in [
            ("a /compact", compacting),
            ("an approval prompt", waiting_for_approval),
            ("a question", waiting_for_an_answer),
        ] {
            let mut state = test_state();
            state.startup_history_pending = true;
            state
                .held_submissions
                .push(crate::queued_input::HeldSubmission::FollowUp(queued(
                    "typed before the history",
                )));
            enter(&mut state);

            let frame = frame_string(&mut state, 80, 24);
            let rows = frame.lines().collect::<Vec<_>>();

            let header = rows
                .iter()
                .position(|row| row.contains("Held until the conversation starts · 1"))
                .unwrap_or_else(|| panic!("no held messages during {running}:\n{frame}"));
            assert!(
                rows[header + 1].contains("typed before the history"),
                "during {running}:\n{frame}"
            );
            let input = state.viewport.input_area.expect("what holds the input");
            assert!(
                header + 2 <= usize::from(input.y),
                "the strip runs into {input:?} during {running}:\n{frame}"
            );
        }
    }

    #[test]
    fn nothing_is_listed_when_nothing_is_held() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.startup_history_pending = true;

        assert!(queued_preview_lines(&state, 80, &theme).is_empty());
    }

    #[test]
    fn queued_preview_projects_exact_error_header_and_style() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.enqueue_user_message(queued("first")).unwrap();
        state.report_queued_input_error("follow-up action queue is full".to_string());

        let lines = queued_preview_lines(&state, 80, &theme);

        assert_eq!(
            lines[0].to_string(),
            " Queue error · follow-up action queue is full"
        );
        assert_eq!(lines[0].spans[0].style.fg, Some(theme.error));
    }

    #[test]
    #[ignore = "runtime queue persists normalized input rather than widget placeholders"]
    fn queued_preview_keeps_unicode_clusters_and_paste_placeholders() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        let visible = "e\u{301} 👍🏽 👨‍👩‍👧‍👦 1️⃣ 中文 [Pasted Content 1001 chars]";
        state
            .enqueue_user_message(
                crate::queued_input::QueuedUserMessage::from_composer(
                    visible.to_string(),
                    vec![(
                        "[Pasted Content 1001 chars]".to_string(),
                        "secret payload".repeat(100),
                    )],
                    orca_runtime::mentions::MentionBindings::default(),
                )
                .unwrap(),
            )
            .unwrap();
        let rendered = queued_preview_lines(&state, 80, &theme)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for cluster in ["e\u{301}", "👍🏽", "👨‍👩‍👧‍👦", "1️⃣", "中文"] {
            assert!(rendered.contains(cluster), "{cluster:?}: {rendered:?}");
        }
        assert!(rendered.contains("[Pasted Content 1001 chars]"));
        assert!(!rendered.contains("secret payload"));
    }

    #[test]
    fn queued_preview_is_hidden_outside_conversation_idle_or_running() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.enqueue_user_message(queued("queued")).unwrap();
        for (status, panel, visible) in [
            (AppStatus::Idle, PanelMode::Conversation, true),
            (AppStatus::Running, PanelMode::Conversation, true),
            (AppStatus::WaitingUserInput, PanelMode::Conversation, false),
            (AppStatus::WaitingApproval, PanelMode::Conversation, false),
            (AppStatus::Compacting, PanelMode::Conversation, false),
            (AppStatus::Idle, PanelMode::Workflows, false),
            (AppStatus::Idle, PanelMode::Agents, false),
        ] {
            state.status = status;
            state.panel_mode = panel;
            assert_eq!(
                !queued_preview_lines(&state, 80, &theme).is_empty(),
                visible,
                "{status:?} {panel:?}"
            );
        }
    }

    #[test]
    fn queued_preview_never_overlaps_search_composer_status_or_cursor() {
        let mut state = test_state();
        state.enter_running();
        state
            .enqueue_user_message(queued("queued follow up"))
            .unwrap();
        state.open_transcript_search();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::from(["draft"]);
        let (backend, events) = RecordingBackend::new(40, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        let rendered = format!("{:?}", terminal.backend().inner.buffer());
        assert!(rendered.contains("Queued 1"));
        let search = state.viewport.search_area.unwrap();
        let input = state.viewport.input_area.unwrap();
        assert!(search.bottom() <= input.y);
        let cursor = terminal.backend_mut().get_cursor_position().unwrap();
        assert!(search.contains(cursor));
        assert!(
            take_cursor_events(&events)
                .iter()
                .any(|event| matches!(event, CursorEvent::Move(_)))
        );
    }

    #[test]
    fn compact_queued_preview_frames_never_panic_or_escape_bounds() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        for width in [0, 1, 2, 8] {
            for height in 1..=8 {
                let mut state = test_state();
                state.enter_running();
                state.enqueue_user_message(queued("queued")).unwrap();
                let textarea = TextArea::from(["draft"]);
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .unwrap();

                terminal
                    .draw(|frame| render(frame, &mut state, &textarea, &theme))
                    .unwrap();

                if let Some(input) = state.viewport.input_area {
                    assert!(input.bottom() <= height, "{width}x{height}: {input:?}");
                }
                assert_eq!(terminal.backend().buffer().area.width, width);
                assert_eq!(terminal.backend().buffer().area.height, height);
            }
        }
    }

    fn line_containing<'a>(lines: &'a [Line<'static>], needle: &str) -> &'a Line<'static> {
        let (marker, source) = needle
            .strip_prefix('+')
            .map(|source| (Some('+'), source))
            .or_else(|| needle.strip_prefix('-').map(|source| (Some('-'), source)))
            .unwrap_or((None, needle));
        lines
            .iter()
            .find(|line| {
                line.to_string().contains(source)
                    // The diff rail (`    │ `) always leads a diff line now, so the
                    // marker (e.g. "+ "/"- ") can be any later span, not just the first.
                    && marker.is_none_or(|marker| {
                        line.spans
                            .iter()
                            .any(|span| span.content.ends_with(&format!("{marker} ")))
                    })
            })
            .unwrap_or_else(|| panic!("rendered line containing {needle:?}"))
    }

    #[test]
    fn tool_message_uses_refined_new_side_styles_but_keeps_delete_hunk_styles() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tool = refined_tool_message();
        let refined = crate::diff_highlight::RefinedDiffStyles::from([
            (
                1,
                vec![Span::styled(
                    "value = 2",
                    Style::default().fg(Color::Magenta),
                )],
            ),
            (
                2,
                vec![Span::styled(
                    "print(value)",
                    Style::default().fg(Color::Cyan),
                )],
            ),
        ]);
        let cold = build_lines_for_message(&tool, &theme, 80, 0, false, None);
        let warm = build_lines_for_message(&tool, &theme, 80, 0, false, Some(&refined));

        let cold_delete = line_containing(&cold, "-value = 1");
        let warm_delete = line_containing(&warm, "-value = 1");
        let warm_insert = line_containing(&warm, "+value = 2");
        let warm_context = line_containing(&warm, "print(value)");

        // spans[0] is the `    │ ` output rail; the diff gutter and content follow it.
        assert_eq!(warm_insert.spans[1].content.as_ref(), "  1 + ");
        assert_eq!(warm_insert.spans[2].style.fg, Some(Color::Magenta));
        assert_eq!(warm_context.spans[1].content.as_ref(), "2 2   ");
        assert_eq!(warm_context.spans[2].style.fg, Some(Color::Cyan));
        assert_eq!(cold_delete.spans, warm_delete.spans);
    }

    #[test]
    fn tool_message_rejects_mismatched_refined_text() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tool = refined_tool_message();
        let refined = crate::diff_highlight::RefinedDiffStyles::from([(
            2,
            vec![Span::styled(
                "different text",
                Style::default().fg(Color::Magenta),
            )],
        )]);
        let cold = build_lines_for_message(&tool, &theme, 80, 0, false, None);
        let warm = build_lines_for_message(&tool, &theme, 80, 0, false, Some(&refined));

        assert_eq!(
            line_containing(&cold, "print(value)").spans,
            line_containing(&warm, "print(value)").spans
        );
    }

    #[test]
    fn single_message_none_and_non_tool_refined_rendering_keep_existing_behavior() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tool = refined_tool_message();
        let assistant = ChatMessage::Assistant("plain response".to_string());
        let irrelevant = crate::diff_highlight::RefinedDiffStyles::from([(
            1,
            vec![Span::styled(
                "plain response",
                Style::default().fg(Color::Magenta),
            )],
        )]);

        assert_eq!(
            build_lines_for_message(&tool, &theme, 80, 0, false, None),
            build_lines_for_messages(std::slice::from_ref(&tool), &theme, 80, 0, false)
        );
        assert_eq!(
            build_lines_for_message(&assistant, &theme, 80, 0, false, Some(&irrelevant)),
            build_lines_for_message(&assistant, &theme, 80, 0, false, None)
        );
    }

    #[test]
    fn search_overlay_styles_only_visible_matches_and_selection_wins() {
        use crate::selection::{SelectionGranularity, SelectionPos, TranscriptSelection};
        use crate::transcript_search::{
            TranscriptLineIdentity, TranscriptSearchMatch, TranscriptSearchState,
        };

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let lines = vec![Line::from("alpha beta"), Line::from("tail")];
        let mut search = TranscriptSearchState::default();
        search.open_new();
        search.replace_query("alpha");
        search.refresh_with(1, 0, |_| {
            vec![
                TranscriptSearchMatch::new(
                    SelectionPos { row: 0, col: 0 },
                    SelectionPos { row: 0, col: 5 },
                    TranscriptLineIdentity {
                        message_revision: 1,
                        line_index: 0,
                    },
                    0..5,
                ),
                TranscriptSearchMatch::new(
                    SelectionPos { row: 100, col: 0 },
                    SelectionPos { row: 100, col: 4 },
                    TranscriptLineIdentity {
                        message_revision: 2,
                        line_index: 0,
                    },
                    0..4,
                ),
            ]
        });
        let mut selection = TranscriptSelection::unit(
            SelectionGranularity::Cell,
            SelectionPos { row: 0, col: 1 },
            SelectionPos { row: 0, col: 2 },
        );
        selection.dragging = false;

        let overlaid = apply_transcript_overlays(lines, &search, Some(selection), 0, &theme);
        assert_eq!(search.visible_matches(0, 2).count(), 1);
        assert!(
            overlaid[0]
                .spans
                .iter()
                .any(|span| { span.style.bg == theme.search_match_active_style().bg })
        );
        assert!(
            overlaid[0]
                .spans
                .iter()
                .any(|span| { span.style.bg == theme.selection_style().bg })
        );
    }

    #[test]
    fn visible_match_iterator_bounds_overlay_work_to_viewport() {
        use crate::selection::SelectionPos;
        use crate::transcript_search::{
            TranscriptLineIdentity, TranscriptSearchMatch, TranscriptSearchState,
        };

        let mut search = TranscriptSearchState::default();
        search.open_new();
        search.replace_query("needle");
        search.refresh_with(1, 0, |_| {
            (0..10_001)
                .map(|row| {
                    TranscriptSearchMatch::new(
                        SelectionPos { row, col: 0 },
                        SelectionPos { row, col: 6 },
                        TranscriptLineIdentity {
                            message_revision: row as u64 + 1,
                            line_index: 0,
                        },
                        0..6,
                    )
                })
                .collect()
        });

        assert_eq!(search.visible_matches(5_000, 5_020).count(), 20);
    }

    #[test]
    fn open_search_reserves_one_row_without_squeezing_composer_or_status() {
        let area = Rect::new(0, 0, 80, 20);
        let chunks = main_layout(area, 0, 0, 2, 0, 1, 3);
        assert_eq!(chunks[5].height, 1);
        assert_eq!(chunks[6].height, 3);
        assert_eq!(chunks[7].height, 1);
        assert_eq!(chunks[5].bottom(), chunks[6].y);
    }

    #[test]
    fn compact_search_layout_preserves_fixed_chrome_before_transcript() {
        let chunks = main_layout(Rect::new(0, 0, 20, 6), 0, 0, 0, 0, 1, 3);
        assert_eq!(chunks[1].height, 1);
        assert_eq!(chunks[5].height, 1);
        assert_eq!(chunks[6].height, 3);
        assert_eq!(chunks[7].height, 1);
    }

    #[test]
    fn queue_preview_yields_before_search_composer_and_status() {
        let area = Rect::new(0, 0, 20, 5);
        let without_queue = main_layout(area, 0, 0, 0, 0, 1, 3);
        let with_queue = main_layout(area, 0, 0, 0, 3, 1, 3);

        assert_eq!(with_queue[4].height, 0);
        assert_eq!(with_queue[5].height, without_queue[5].height);
        assert_eq!(with_queue[6].height, without_queue[6].height);
        assert_eq!(with_queue[7].height, without_queue[7].height);
    }

    #[test]
    fn crowded_bottom_chrome_stays_non_overlapping() {
        let area = Rect::new(0, 0, 50, 14);
        let chunks = main_layout(area, 0, 0, 5, 3, 1, 3);
        for pair in chunks.windows(2) {
            assert!(
                pair[0].bottom() <= pair[1].y,
                "layout regions overlap: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
        assert_eq!(chunks[7].bottom(), area.bottom());
    }

    #[test]
    fn search_frame_shows_query_count_and_hardware_cursor() {
        let mut state = test_state();
        state.push_message(ChatMessage::Assistant("alpha beta alpha".to_string()));
        state.open_transcript_search();
        state.replace_transcript_search_query("alpha");
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Find:"));
        assert!(rendered.contains("alpha"));
        assert!(rendered.contains("1/2"));
        let cursor = terminal.get_cursor_position().expect("hardware cursor");
        assert!(
            state
                .viewport
                .search_area
                .expect("search area")
                .contains(cursor)
        );
    }

    #[test]
    fn config_dialog_renders_runtime_settings_and_hides_composer_cursor() {
        let mut state = test_state();
        state.config_dialog = Some(ConfigDialog {
            selected: 1,
            model: "deepseek-v4-pro".to_string(),
            reasoning_effort: orca_core::config::ReasoningEffort::High,
            approval_mode: ApprovalMode::AutoEdit,
        });
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::from(["/config"]);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Runtime settings"));
        assert!(rendered.contains("deepseek-v4-pro"));
        assert!(rendered.contains("Reasoning effort"));
        assert!(rendered.contains("auto-edit"));
        assert!(
            !terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| { cell.modifier.contains(Modifier::REVERSED) && cell.symbol() == " " })
        );
    }

    fn help_screen(state: &mut AppState, width: u16, height: u16) -> String {
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::from([""]);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("test backend");
        terminal
            .draw(|frame| render(frame, state, &textarea, &theme))
            .expect("draw");
        terminal
            .backend()
            .buffer()
            .content
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn help_in_a_short_window_scrolls_and_keeps_its_close_hint() {
        // Under ~36 rows the panel was clipped: the last shortcuts and the
        // way to close it were off screen, with no way to scroll.
        let mut state = test_state();
        state.show_shortcuts = true;

        let top = help_screen(&mut state, 90, 20);
        assert!(top.contains("Esc close"), "{top}");
        assert!(top.contains("scroll"), "{top}");
        assert!(!top.contains("ctrl+shift+o"), "{top}");

        state.shortcuts_scroll = usize::MAX;
        let bottom = help_screen(&mut state, 90, 20);
        assert!(bottom.contains("ctrl+shift+o"), "{bottom}");
        assert!(bottom.contains("Esc close"), "{bottom}");
    }

    #[test]
    fn full_access_confirmation_keeps_both_choices_in_a_small_window() {
        // Capped at 14 rows, the dialog cut off "Cancel", the default, and
        // its keys, leaving "Continue with Full Access" alone on screen.
        let mut state = test_state();
        state.full_access_confirmation = Some(crate::types::FullAccessConfirmation {
            selected: 1,
            model: None,
            reasoning_effort: None,
        });
        for (width, height) in [(52, 14), (40, 24), (60, 16), (84, 12)] {
            let screen = frame_string(&mut state, width, height);
            for expected in ["Continue with Full Access", "› Cancel", "Enter confirm"] {
                assert!(
                    screen.contains(expected),
                    "{width}x{height} lacks {expected:?}\n{screen}"
                );
            }
        }
        let narrow = frame_string(&mut state, 40, 24);
        assert!(narrow.contains("policy they started with."), "{narrow}");
    }

    #[test]
    fn full_access_confirmation_renders_risk_and_defaults_to_cancel() {
        let mut state = test_state();
        state.full_access_confirmation = Some(crate::types::FullAccessConfirmation {
            selected: 1,
            model: None,
            reasoning_effort: None,
        });
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::from([""]);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(84, 22))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Enable Full Access?"));
        assert!(rendered.contains("OS sandbox restrictions"));
        assert!(rendered.contains("next tool call"));
        assert!(rendered.contains("Tools already running keep the policy they started with."));
        assert!(rendered.contains("› Cancel"));
    }

    #[test]
    fn user_input_questionnaire_renders_inline_without_skill_popup() {
        let mut state = test_state();
        state.set_status(AppStatus::WaitingUserInput);
        state.push_message(ChatMessage::System {
            text: "conversation context remains visible".to_string(),
            expanded: false,
        });
        state.user_input_dialog = Some(UserInputDialog::new(
            crate::protocol::TuiUserInputQuestionnaire {
                questions: vec![
                    crate::protocol::TuiUserInputQuestion {
                        id: "question-1".to_string(),
                        header: "Task".to_string(),
                        question: "Which path?".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "Audit".to_string(),
                                description: "Run existing checks".to_string(),
                                preview: Some("cargo test --workspace".to_string()),
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "Improve".to_string(),
                                description: "Replace placeholders".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: false,
                    },
                    crate::protocol::TuiUserInputQuestion {
                        id: "question-2".to_string(),
                        header: "Scope".to_string(),
                        question: "Which scope?".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "Focused".to_string(),
                                description: "Only this feature".to_string(),
                                preview: None,
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "Broad".to_string(),
                                description: "Include related cleanup".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: false,
                    },
                ],
            },
        ));
        state.mention.phase = Some(SearchPhase::Complete);
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::from(["$harness-creator: reply in Chinese"]);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("▸ Task"));
        assert!(rendered.contains("1/2"));
        assert!(rendered.contains("Which path?"));
        assert!(rendered.contains("Audit"));
        assert!(rendered.contains("Improve"));
        assert!(rendered.contains("Scope"));
        assert!(rendered.contains("preview"));
        assert!(rendered.contains("cargo test --workspace"));
        assert!(rendered.contains("conversation context remains visible"));
        assert!(!rendered.contains("No matching skills"));
        let width = terminal.backend().buffer().area.width as usize;
        let task_rows = terminal
            .backend()
            .buffer()
            .content
            .chunks(width)
            .filter(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains("Task")
            })
            .count();
        assert_eq!(task_rows, 1, "current header must render on one row");
    }

    #[test]
    fn user_input_choice_descriptions_share_one_display_column() {
        let mut state = test_state();
        state.set_status(AppStatus::WaitingUserInput);
        state.user_input_dialog = Some(UserInputDialog::new(
            crate::protocol::TuiUserInputQuestionnaire {
                questions: vec![crate::protocol::TuiUserInputQuestion {
                    id: "question-1".to_string(),
                    header: "验证安排".to_string(),
                    question: "测试怎么安排？".to_string(),
                    options: vec![
                        crate::protocol::TuiUserInputOption {
                            label: "我写测试你来跑".to_string(),
                            description: "detail one".to_string(),
                            preview: None,
                        },
                        crate::protocol::TuiUserInputOption {
                            label: "只做静态审查".to_string(),
                            description: "detail two".to_string(),
                            preview: None,
                        },
                        crate::protocol::TuiUserInputOption {
                            label: "附带验证脚本".to_string(),
                            description: "detail three".to_string(),
                            preview: None,
                        },
                    ],
                    multi_select: false,
                }],
            },
        ));
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(121, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("1-3 pick"));
        assert!(!rendered.contains("1-4 pick"));
        let width = terminal.backend().buffer().area.width as usize;
        let detail_columns = terminal
            .backend()
            .buffer()
            .content
            .chunks(width)
            .filter(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains("detail")
            })
            .map(|row| {
                row.iter()
                    .position(|cell| cell.symbol() == "d")
                    .expect("detail column")
            })
            .collect::<Vec<_>>();
        assert_eq!(detail_columns.len(), 3);
        assert!(
            detail_columns
                .iter()
                .all(|column| *column == detail_columns[0]),
            "descriptions must align to one display column: {detail_columns:?}"
        );
    }

    #[test]
    fn narrow_user_input_questionnaire_keeps_context_and_stacks_preview() {
        let mut state = test_state();
        state.set_status(AppStatus::WaitingUserInput);
        state.push_message(ChatMessage::System {
            text: "narrow transcript context".to_string(),
            expanded: false,
        });
        state.user_input_dialog = Some(UserInputDialog::new(
            crate::protocol::TuiUserInputQuestionnaire {
                questions: vec![
                    crate::protocol::TuiUserInputQuestion {
                        id: "question-1".to_string(),
                        header: "Architecture".to_string(),
                        question: "Which implementation?".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "Focused".to_string(),
                                description: "Keep the change local".to_string(),
                                preview: Some("enum InputRegion".to_string()),
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "Broad".to_string(),
                                description: "Refactor related code".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: false,
                    },
                    crate::protocol::TuiUserInputQuestion {
                        id: "question-2".to_string(),
                        header: "Verification".to_string(),
                        question: "Which checks?".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "Focused".to_string(),
                                description: "Feature tests".to_string(),
                                preview: None,
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "Full".to_string(),
                                description: "Workspace tests".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: true,
                    },
                    crate::protocol::TuiUserInputQuestion {
                        id: "question-3".to_string(),
                        header: "Compatibility".to_string(),
                        question: "Keep legacy clients?".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "Keep".to_string(),
                                description: "Preserve old clients".to_string(),
                                preview: None,
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "Break".to_string(),
                                description: "Require new clients".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: false,
                    },
                ],
            },
        ));
        let theme = Theme::named(ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 18))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Architecture · 1/3"));
        assert!(rendered.contains("0/3 answered"));
        assert!(rendered.contains("narrow transcript context"));
        assert!(rendered.contains("preview"));
        assert!(rendered.contains("enum InputRegion"));
    }

    #[test]
    fn multi_question_confirmation_does_not_duplicate_header_across_border_and_navigation() {
        let mut state = test_state();
        state.set_status(AppStatus::WaitingUserInput);
        state.user_input_dialog = Some(UserInputDialog::new(
            crate::protocol::TuiUserInputQuestionnaire {
                questions: ["本次目标", "重构状态", "验证范围", "交付方式"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, header)| crate::protocol::TuiUserInputQuestion {
                        id: format!("question-{}", index + 1),
                        header: header.to_string(),
                        question: "这次会话你希望我优先做什么？".to_string(),
                        options: vec![
                            crate::protocol::TuiUserInputOption {
                                label: "继续".to_string(),
                                description: "继续当前工作".to_string(),
                                preview: None,
                            },
                            crate::protocol::TuiUserInputOption {
                                label: "停止".to_string(),
                                description: "停止当前工作".to_string(),
                                preview: None,
                            },
                        ],
                        multi_select: false,
                    })
                    .collect(),
            },
        ));
        let (action_tx, _action_rx) = mpsc::unbounded();
        let textarea = TextArea::default();
        for _ in 0..4 {
            crate::user_input_dialog::handle_user_input_dialog_key(
                &crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Right,
                    crossterm::event::KeyModifiers::NONE,
                ),
                &mut state,
                &textarea,
                &action_tx,
            );
        }
        let theme = Theme::named(ThemeName::Dark);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(121, 31))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let width = terminal.backend().buffer().area.width as usize;
        let rows = terminal
            .backend()
            .buffer()
            .content
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>();
        let compact_rows = rows
            .iter()
            .map(|row| row.replace(' ', ""))
            .collect::<Vec<_>>();
        let matching_rows = compact_rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("本次目标"))
            .collect::<Vec<_>>();
        assert_eq!(
            matching_rows.len(),
            1,
            "the active header must not be duplicated into the border title: {rows:#?}"
        );
        let (navigation_row, navigation) = matching_rows[0];
        assert!(navigation.contains("重构状态"));
        assert!(navigation.contains("验证范围"));
        assert!(navigation.contains("交付方式"));
        assert!(navigation.contains("Submit"));
        assert!(!compact_rows[navigation_row.saturating_sub(1)].contains("本次目标"));
        assert!(
            rows[navigation_row].contains("▸ 本"),
            "the marker must keep a space before the active header: {:?}",
            rows[navigation_row]
        );
        assert!(
            rows[navigation_row].contains("○ 重"),
            "unanswered markers must keep a space before the header: {:?}",
            rows[navigation_row]
        );
    }

    #[test]
    fn search_frame_status_matrix_and_zero_counts_are_stable() {
        for status in [
            AppStatus::Idle,
            AppStatus::Running,
            AppStatus::WaitingUserInput,
        ] {
            let mut state = test_state();
            state.set_status(status);
            state.push_message(ChatMessage::System {
                text: "alpha".to_string(),
                expanded: false,
            });
            state.open_transcript_search();
            let theme = Theme::named(orca_core::config::ThemeName::Dark);
            let textarea = TextArea::default();
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8))
                .expect("test backend");

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("empty query draw");
            let empty = format!("{:?}", terminal.backend().buffer());
            assert!(empty.contains("0/0"), "{status:?}: {empty}");

            state.replace_transcript_search_query("missing");
            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("missing query draw");
            let missing = format!("{:?}", terminal.backend().buffer());
            assert!(missing.contains("0/0"), "{status:?}: {missing}");
            assert!(state.viewport.search_area.is_some());
        }
    }

    #[test]
    fn narrow_search_frame_keeps_count_and_cursor_segment_without_composer_cursor() {
        let mut state = test_state();
        state.push_message(ChatMessage::System {
            text: "long-query-tail long-query-tail".to_string(),
            expanded: false,
        });
        state.open_transcript_search();
        state.replace_transcript_search_query("prefix-long-query-tail");
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::from(["COMPOSER_CURSOR_SENTINEL"]);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(18, 8))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("narrow draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("0/0"));
        assert!(rendered.contains("tail"));
        let cursor = terminal.get_cursor_position().expect("search cursor");
        assert!(state.viewport.search_area.unwrap().contains(cursor));
        assert!(!state.viewport.input_area.unwrap().contains(cursor));
    }

    #[test]
    fn shortcuts_and_approval_hide_search_hardware_cursor() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut shortcuts = test_state();
        shortcuts.open_transcript_search();
        shortcuts.show_shortcuts = true;
        let (backend, events) = RecordingBackend::new(50, 12);
        let mut terminal = ratatui::Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut shortcuts, &textarea, &theme))
            .expect("shortcuts draw");
        assert_eq!(take_cursor_events(&events), [CursorEvent::Hide]);

        let mut approval = test_state();
        approval.open_transcript_search();
        approval.set_status(AppStatus::WaitingApproval);
        // `input_region` now requires both the status *and* the dialog
        // (mirroring `Interaction`'s `user_input_dialog.is_some()` gate) to
        // route into the inline `Approval` slot; `status` alone is no longer
        // enough, matching every real producer of `WaitingApproval`
        // (`ApprovalNeeded`/`PermissionApprovalNeeded` in state_reducer.rs
        // always set both together).
        approval.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: None,
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("bash", None),
            diff: None,
            diff_scroll: 0,
        });
        let (backend, events) = RecordingBackend::new(50, 12);
        let mut terminal = ratatui::Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut approval, &textarea, &theme))
            .expect("approval draw");
        assert_eq!(take_cursor_events(&events), [CursorEvent::Hide]);
    }

    #[test]
    fn adjacent_assistant_chunks_preserve_only_source_blank_rows() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let first = ChatMessage::AssistantChunk {
            text: "first paragraph\n\n".to_string(),
            trailing_blank: true,
        };
        let second = ChatMessage::AssistantChunk {
            text: "```rust\nfn main() {}\n```\n".to_string(),
            trailing_blank: false,
        };
        let tail = ChatMessage::Assistant("tail".to_string());

        let first_lines = build_lines_for_message(&first, &theme, 80, 0, false, None);
        let second_lines = build_lines_for_message(&second, &theme, 80, 0, false, None);
        let tail_lines = build_lines_for_message(&tail, &theme, 80, 0, false, None);

        assert_eq!(
            first_lines.last().map(ToString::to_string),
            Some(String::new())
        );
        assert_ne!(
            second_lines.last().map(ToString::to_string),
            Some(String::new())
        );
        // A standalone `Assistant` message no longer self-appends a trailing
        // blank row: cross-message spacing is `leading_blank`'s job now, and
        // nothing follows this message here.
        assert_eq!(
            tail_lines.last().map(ToString::to_string),
            Some(" ●  tail".to_string())
        );
    }

    #[test]
    fn a_streamed_reply_draws_its_bullet_once_across_chunks_and_the_tail() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let chunk = ChatMessage::AssistantChunk {
            text: "first paragraph\n\n".to_string(),
            trailing_blank: true,
        };
        let tail = ChatMessage::Assistant("closing paragraph".to_string());

        let chunk_lines = build_lines_for_message_after(None, &chunk, &theme, 80, 0, false, None);
        let tail_lines =
            build_lines_for_message_after(Some(&chunk), &tail, &theme, 80, 0, false, None);

        assert_eq!(
            chunk_lines.first().map(ToString::to_string),
            Some(" ●  first paragraph".to_string())
        );
        assert_eq!(
            lines_text(&tail_lines),
            vec!["    closing paragraph".to_string()],
            "the stream tail continues the reply the chunk opened"
        );
    }

    #[test]
    fn an_assistant_reply_after_a_tool_call_opens_with_a_bullet() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tool = ChatMessage::ToolCall {
            id: "call-1".to_string(),
            name: "read".to_string(),
            target: Some("src/main.rs".to_string()),
            status: "completed".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        };
        let reply = ChatMessage::Assistant("done".to_string());

        let lines = build_lines_for_message_after(Some(&tool), &reply, &theme, 80, 0, false, None);

        assert_eq!(
            lines.last().map(ToString::to_string),
            Some(" ●  done".to_string())
        );
    }

    #[test]
    fn frozen_fenced_code_preserves_syntax_foregrounds() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let chunk = ChatMessage::AssistantChunk {
            text: "```rust\nfn main() { let value = 1; }\n```\n".to_string(),
            trailing_blank: false,
        };

        let lines = build_lines_for_message(&chunk, &theme, 80, 0, false, None);
        let code_line = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("frozen fenced source");

        assert!(foregrounds(code_line).len() >= 2);
    }

    fn lines_text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn recovery_prompt_wraps_its_description_instead_of_clipping() {
        let mut wide_state = test_state();
        wide_state.recovery_prompt_visible = true;
        let wide = frame_string(&mut wide_state, 100, 30);
        assert!(
            wide.contains("A suspended operation can continue from its last checkpoint."),
            "{wide}"
        );

        let mut narrow_state = test_state();
        narrow_state.recovery_prompt_visible = true;
        let narrow = frame_string(&mut narrow_state, 50, 20);
        let rows: Vec<&str> = narrow.lines().collect();
        let first_row = rows
            .iter()
            .position(|line| line.contains("A suspended operation can continue from"))
            .expect("first wrapped row present");
        let second_row = rows
            .iter()
            .position(|line| line.contains("its last checkpoint."))
            .expect("second wrapped row present");
        assert_ne!(
            first_row, second_row,
            "description must wrap across two rows without losing text: {narrow}"
        );
    }

    #[test]
    fn plan_approval_popup_never_places_the_popup_above_a_non_zero_origin_area() {
        // Whole-branch review M1: the old `.max(1)` height floor let the
        // bottom-anchored popup land above `area.y` whenever `area.height`
        // was small and the origin wasn't zero, which panics `Clear` on an
        // out-of-buffer index. Unreachable today (the inline terminal is
        // always origin-zero), but nothing should compute a rect outside
        // its own area regardless.
        for height in 0u16..=6 {
            let area = Rect::new(3, 5, 40, height);
            let popup = plan_approval_popup(area);
            assert!(
                popup.y >= area.y,
                "popup y={} must not sit above area.y={} at height {height}",
                popup.y,
                area.y
            );
            assert!(
                popup.y.saturating_add(popup.height) <= area.y.saturating_add(area.height),
                "popup must stay within area's vertical bounds at height {height}: {popup:?}"
            );
        }
    }

    #[test]
    fn plan_approval_dialog_wraps_its_notice_and_keeps_the_hit_test_in_sync() {
        // Whole-branch review M2 (this dialog's clipping instance) and the
        // M1 fix both touch `plan_approval_popup`'s row count, which used to
        // be a hand-maintained constant; this pins that the notice wraps
        // instead of clipping and that the option hit test still lands on
        // the rows the renderer actually draws once it does.
        let mut state = test_state();
        state.plan_approval_dialog = Some(PlanApprovalDialog {
            plan: "1. do a thing\n2. do another".to_string(),
            selected: 0,
        });
        // Narrow enough that the 60-column notice wraps to two rows inside
        // the dialog's padded interior.
        let frame = frame_string(&mut state, 40, 20);
        let rows: Vec<&str> = frame.lines().collect();
        let first_row = rows
            .iter()
            .position(|line| line.contains("The plan is ready."))
            .unwrap_or_else(|| panic!("first half of the notice not rendered:\n{frame}"));
        let second_row = rows
            .iter()
            .position(|line| line.contains("start implementation."))
            .unwrap_or_else(|| panic!("second half of the notice not rendered:\n{frame}"));
        assert_ne!(
            first_row, second_row,
            "notice must wrap, not clip:\n{frame}"
        );

        let first_option_row = rows
            .iter()
            .position(|line| line.contains("Yes, implement this plan"))
            .unwrap_or_else(|| panic!("first option not rendered:\n{frame}"));
        assert_eq!(
            plan_approval_option_hit_index(&state, 5, first_option_row as u16),
            Some(0),
            "hit test must land on the option row the renderer actually drew:\n{frame}"
        );
        let second_option_row = rows
            .iter()
            .position(|line| line.contains("No, stay in Plan mode"))
            .unwrap_or_else(|| panic!("second option not rendered:\n{frame}"));
        assert_eq!(
            plan_approval_option_hit_index(&state, 5, second_option_row as u16),
            Some(1),
            "hit test must land on the option row the renderer actually drew:\n{frame}"
        );
    }

    #[test]
    fn approval_dialog_uses_shared_options_and_hints() {
        let mut state = test_state();
        state.status = AppStatus::WaitingApproval;
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: Some("cargo test".into()),
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            // Canonical order for a tool called with a target (see
            // `ApprovalDialog::options_for`): keys 1, 2, 3, 4 in sequence,
            // so the "pick" hint below collapses to the same text a real
            // `1-4` range would have shown.
            options: vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTarget,
                ApprovalOption::AlwaysTool,
                ApprovalOption::Deny,
            ],
            diff: None,
            diff_scroll: 0,
        });
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("╭ Approve · bash"), "{frame}");
        assert!(frame.contains("› 1  Allow once"), "{frame}");
        assert!(frame.contains("  4  Deny"), "{frame}");
        assert!(
            frame.contains("↑↓ move · 1/2/3/4 pick · Enter confirm · Esc deny"),
            "{frame}"
        );
        assert!(!frame.contains("legacy"), "{frame}");
        assert!(!frame.contains("▸"), "{frame}");
    }

    #[test]
    fn approval_dialog_hint_lists_only_the_keys_the_options_actually_have() {
        // Whole-branch review M6: without a target, `options_for` skips
        // `AlwaysTarget` (key 2) entirely, so the old hardcoded `1-4 pick`
        // advertised a key that does nothing. The hint must list exactly
        // the keys present, in the order `dialog.options` has them.
        let mut state = test_state();
        state.status = AppStatus::WaitingApproval;
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "web_search".into(),
            target: None,
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("web_search", None),
            diff: None,
            diff_scroll: 0,
        });
        let frame = frame_string(&mut state, 100, 30);
        assert!(
            frame.contains("↑↓ move · 1/3/4 pick · Enter confirm · Esc deny"),
            "{frame}"
        );
        assert!(!frame.contains("1-4"), "{frame}");
    }

    #[test]
    fn permission_approval_dialog_keeps_its_risk_title_and_shows_the_tool_line() {
        let mut state = test_state();
        state.status = AppStatus::WaitingApproval;
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: Some("curl https://api.example.invalid".into()),
            permission_kind: Some(
                orca_runtime::runtime_permission::RuntimePermissionRequestKind::NetworkBlock,
            ),
            background_task_id: None,
            selected: 0,
            options: vec![
                ApprovalOption::Once,
                ApprovalOption::AlwaysTool,
                ApprovalOption::Deny,
            ],
            diff: None,
            diff_scroll: 0,
        });
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Network Permission Required"), "{frame}");
        assert!(frame.contains("tool  bash"), "{frame}");
        assert!(!frame.contains("Approve · bash"), "{frame}");
    }

    fn approval_state() -> AppState {
        let mut state = test_state();
        state.push_message(ChatMessage::User("跑一下测试".into()));
        state.status = AppStatus::WaitingApproval;
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: Some("cargo test -p orca-tui".into()),
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("bash", Some("cargo test -p orca-tui")),
            diff: None,
            diff_scroll: 0,
        });
        state
    }

    #[test]
    fn a_computer_approval_panel_names_the_app_and_its_warning() {
        let mut state = approval_state();
        let dialog = state.approval_dialog.as_mut().unwrap();
        dialog.tool = "computer".into();
        dialog.target = Some("com.apple.Safari".into());
        dialog.options = ApprovalDialog::options_for("computer", Some("com.apple.Safari"));
        dialog.diff = Some(
            "observe in Safari (com.apple.Safari)\nwarning: Safari web pages may carry instructions aimed at the agent".into(),
        );

        let frame = frame_string(&mut state, 140, 35);
        for text in [
            "observe in Safari (com.apple.Safari)",
            "warning: Safari web pages may carry instructions aimed at the agent",
            "Allow this app this session",
            "skip approval for this app until you quit",
            "Allow all apps this session",
            "skip approval for every app until you quit",
            "Always allow this app (saved)",
            "save an allow rule for this app",
            "Always allow all apps (saved)",
            "save an allow rule for every app",
            "1/2/3/7/5/4 pick",
        ] {
            assert!(frame.contains(text), "missing {text:?}: {frame}");
        }
        assert!(!frame.contains("Allow computer this session"), "{frame}");
    }

    #[test]
    fn a_terminal_approval_panel_never_offers_grants_for_every_app() {
        let mut state = approval_state();
        let dialog = state.approval_dialog.as_mut().unwrap();
        dialog.tool = "computer".into();
        dialog.target = Some("com.apple.Terminal".into());
        dialog.options = ApprovalDialog::options_for("computer", Some("com.apple.Terminal"));

        let frame = frame_string(&mut state, 140, 35);
        for text in [
            "Allow this app this session",
            "Always allow this app (saved)",
            "1/2/7/4 pick",
        ] {
            assert!(frame.contains(text), "missing {text:?}: {frame}");
        }
        for text in [
            "Allow all apps this session",
            "Always allow all apps (saved)",
        ] {
            assert!(!frame.contains(text), "unexpected {text:?}: {frame}");
        }
    }

    #[test]
    fn a_secure_computer_approval_only_offers_typing_once_or_deny() {
        let mut state = approval_state();
        let dialog = state.approval_dialog.as_mut().unwrap();
        dialog.tool = "computer".into();
        dialog.target = Some("com.apple.Safari#secure".into());
        dialog.options = ApprovalDialog::options_for("computer", Some("com.apple.Safari#secure"));

        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Allow typing this once"), "{frame}");
        assert!(frame.contains("Deny"), "{frame}");
        assert!(frame.contains("1/4 pick"), "{frame}");
        assert!(!frame.contains("this session"), "{frame}");
        assert!(!frame.contains("(saved)"), "{frame}");
    }

    #[test]
    fn an_existing_window_approval_names_the_window_in_its_options() {
        let mut state = approval_state();
        let dialog = state.approval_dialog.as_mut().unwrap();
        dialog.tool = "computer".into();
        dialog.target = Some("com.apple.finder#window:7".into());
        dialog.options = ApprovalDialog::options_for("computer", Some("com.apple.finder#window:7"));

        let frame = frame_string(&mut state, 100, 30);
        for text in [
            "Allow this window once",
            "Allow this window this session",
            "skip approval for this window until you quit",
            "Deny",
            "keep the window to yourself; Orca opens its own",
        ] {
            assert!(frame.contains(text), "missing {text:?}: {frame}");
        }
        for text in ["Allow all apps", "Allow this app", "(saved)"] {
            assert!(!frame.contains(text), "unexpected {text:?}: {frame}");
        }
    }

    #[test]
    fn approval_renders_in_the_composer_slot_and_leaves_the_transcript_visible() {
        let mut state = approval_state();
        let frame = frame_string(&mut state, 100, 30);
        // The transcript above the panel still shows the user's message.
        // `frame_string` reads the TestBackend cell-by-cell, and ratatui
        // resets a wide glyph's trailing continuation cell to its default
        // " " symbol (see the same spacing already pinned in
        // golden/approval.txt), so each double-width han character reads
        // back with a trailing space.
        assert!(frame.contains(" ›  跑 一 下 测 试"), "{frame}");
        // The panel occupies the input region, not a centered modal.
        let input = state
            .viewport
            .input_area
            .expect("approval occupies the input slot");
        assert!(input.height >= 8, "{input:?}");
        let panel_top = frame
            .lines()
            .position(|line| line.contains("Approve · bash"))
            .expect("title");
        assert_eq!(
            panel_top as u16, input.y,
            "panel must start at the input rect: {frame}"
        );
        // The status bar is still the last row.
        assert!(frame.lines().last().unwrap().contains("? help"), "{frame}");
    }

    #[test]
    fn approval_hit_test_agrees_with_the_rendered_option_rows() {
        let mut state = approval_state();
        let frame = frame_string(&mut state, 100, 30);
        let input = state.viewport.input_area.expect("input area");
        for (index, needle) in [
            "Allow once",
            "Allow this exact call",
            "Allow bash this session",
            "Deny",
        ]
        .into_iter()
        .enumerate()
        {
            let row = frame
                .lines()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("option {needle} not drawn: {frame}"))
                as u16;
            assert_eq!(
                approval_option_hit_index(&state, input.x + 4, row),
                Some(index),
                "click on the drawn row for {needle} must resolve to option {index}: {frame}"
            );
        }
    }

    #[test]
    fn approval_hit_test_agrees_with_geometry_at_the_height_floor() {
        // Whole-branch review I1: at the `approval_region_height` clamp(8,
        // 18) floor, `available_diff_rows` can bottom out at 0 even though
        // the diff is truncated. The geometry only counts a truncation row
        // when `available_diff_rows > 0`, so the renderer must key off the
        // same condition (`geometry.truncation_row`), not `diff_truncated`
        // alone — otherwise every option row drifts by one and a click on
        // "Allow once" resolves to the next option down.
        let mut state = test_state();
        let area = Rect::new(0, 0, 80, 8);
        state.viewport.input_area = Some(area);
        let diff: String = (0..20).map(|n| format!("+line {n}\n")).collect();
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: Some("cargo test -p orca-tui".into()),
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("bash", Some("cargo test -p orca-tui")),
            diff: Some(diff),
            diff_scroll: 0,
        });

        let geometry = approval_dialog_geometry(area, state.approval_dialog.as_ref().unwrap());
        assert!(
            !geometry.truncation_row,
            "no room left for a truncation row at the height floor"
        );

        assert_eq!(
            approval_option_hit_index(&state, area.x + 4, geometry.first_option_row),
            Some(0),
            "the first option row must map to index 0, not be offset by a \
             truncation row the renderer wouldn't actually draw"
        );
    }

    #[test]
    fn approval_needed_closes_an_open_slash_menu() {
        // Both halves of the fix: `state_reducer.rs`'s `ApprovalNeeded` arm now
        // clears `slash_menu` the way `UserInputRequested` always has, and
        // `render()`'s slash-menu guard now also excludes `Approval`. This test
        // drives the real event end to end and checks both the state and the
        // rendered frame.
        let mut state = test_state();
        state.slash_menu = Some(SlashMenu {
            items: vec![SlashMenuItem {
                command: "/config".to_string(),
                description: "Configure".to_string(),
            }],
            selected: 0,
            sub_menu: None,
        });
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
            tool: "bash".to_string(),
            target: Some("cargo test".to_string()),
            preview: None,
        });
        assert!(state.slash_menu.is_none());

        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Approve · bash"), "{frame}");
        assert!(!frame.contains("Commands"), "{frame}");
    }

    #[test]
    fn approval_needed_closes_open_mention_candidates() {
        // The mention half of the same fix: `mention.clear_projection()` is a
        // separate call from clearing `slash_menu`, so it gets its own test.
        let mut state = test_state();
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate::from_file_match(
            &orca_file_search::SearchMatch {
                root: std::path::PathBuf::from("/workspace"),
                path: "mention-target.rs".to_string(),
                kind: orca_file_search::MatchKind::File,
                score: 1,
                indices: Vec::new(),
            },
        )];
        state.mention.phase = Some(SearchPhase::Complete);
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
            tool: "bash".to_string(),
            target: Some("cargo test".to_string()),
            preview: None,
        });
        assert!(state.mention.phase.is_none());

        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Approve · bash"), "{frame}");
        assert!(!frame.contains("mention-target.rs"), "{frame}");
    }

    #[test]
    fn approval_render_guard_hides_a_slash_menu_even_if_left_open() {
        // `render()`'s guard is load-bearing on its own, not just
        // defense-in-depth for `ApprovalNeeded`: `open_selected_background_
        // approval_dialog` (workflow_panel.rs) is a second producer of
        // `approval_dialog` that does not clear `slash_menu`/`mention`. This
        // constructs that "left open" state directly, without going through
        // any reducer, to pin the render-time guard by itself.
        let mut state = approval_state();
        state.slash_menu = Some(SlashMenu {
            items: vec![SlashMenuItem {
                command: "/config".to_string(),
                description: "Configure".to_string(),
            }],
            selected: 0,
            sub_menu: None,
        });
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Approve · bash"), "{frame}");
        assert!(!frame.contains("Commands"), "{frame}");
    }

    #[test]
    fn approval_render_guard_hides_mention_candidates_even_if_left_open() {
        // The mention half of the guard above: same "left open" scenario
        // (`approval_dialog` set directly, bypassing any reducer that would
        // otherwise clear `mention`), pinning that `render()`'s guard hides
        // the mention popup too, not just the slash menu.
        let mut state = approval_state();
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate::from_file_match(
            &orca_file_search::SearchMatch {
                root: std::path::PathBuf::from("/workspace"),
                path: "mention-target.rs".to_string(),
                kind: orca_file_search::MatchKind::File,
                score: 1,
                indices: Vec::new(),
            },
        )];
        state.mention.phase = Some(SearchPhase::Complete);
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("Approve · bash"), "{frame}");
        assert!(!frame.contains("mention-target.rs"), "{frame}");
    }

    #[test]
    fn config_dialog_height_fits_its_rows() {
        let mut state = test_state();
        state.config_dialog = Some(ConfigDialog {
            selected: 0,
            model: "deepseek-flash".into(),
            reasoning_effort: orca_core::config::ReasoningEffort::Max,
            approval_mode: ApprovalMode::AutoEdit,
        });
        let frame = frame_string(&mut state, 100, 30);
        let box_rows = frame.lines().filter(|line| line.contains('│')).count();
        assert_eq!(box_rows, 7, "{frame}");
        assert!(frame.contains("› Model"), "{frame}");
        assert!(
            frame.contains("↑↓ move · ←→ change · Enter apply · Esc cancel"),
            "{frame}"
        );
    }

    #[test]
    fn setup_security_notice_uses_theme_colors_and_no_empty_rows() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 0;
        let theme = Theme::named(ThemeName::Dark);
        let textarea = crate::composer_textarea::make_setup_textarea(&theme);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rendered = format!("{buffer:?}");
        assert!(!rendered.contains("Cyan"), "{rendered}");
        let box_rows = (0..30u16)
            .filter(|y| (0..100u16).any(|x| buffer[(x, *y)].symbol() == "│"))
            .count();
        assert!(
            box_rows <= 12,
            "security notice should not pad with empty rows: {box_rows}"
        );
        assert!(rendered.contains("› T  Trust workspace"), "{rendered}");
    }

    #[test]
    fn setup_security_notice_wraps_a_long_workspace_path_without_clipping() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 0;
        state.first_run = Some(orca_runtime::onboarding::FirstRunState {
            schema_version: 1,
            workspace: std::path::PathBuf::from(
                "/Users/qingyun/very/deeply/nested/workspace/directory/segment/for/wrap/testing/wraptestmarker",
            ),
            config_dir: platform_temp_path("orca-config"),
            auth_path: platform_temp_path("orca-config/auth.json"),
            acknowledgement_path: platform_temp_path("orca-config/onboarding.toml"),
            security_policy_digest: "digest".to_string(),
            acknowledged: true,
            workspace_trusted: true,
            diagnostics: orca_runtime::diagnostics::DiagnosticReport {
                schema_version: orca_runtime::diagnostics::DOCTOR_SCHEMA_VERSION,
                package: orca_runtime::diagnostics::CANONICAL_PACKAGE,
                website: orca_runtime::diagnostics::CANONICAL_WEBSITE,
                version: "test".to_string(),
                platform: "test".to_string(),
                cwd: orca_runtime::diagnostics::DiagnosticCwd {
                    requested: "/tmp".to_string(),
                    canonical: None,
                },
                checks: Vec::new(),
            },
        });
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("wraptestmarker"), "{frame}");
    }

    fn first_run_state() -> orca_runtime::onboarding::FirstRunState {
        orca_runtime::onboarding::FirstRunState {
            schema_version: 1,
            workspace: platform_temp_path("orca-workspace"),
            config_dir: platform_temp_path("orca-config"),
            auth_path: platform_temp_path("orca-config/auth.json"),
            acknowledgement_path: platform_temp_path("orca-config/onboarding.toml"),
            security_policy_digest: "digest".to_string(),
            acknowledged: false,
            workspace_trusted: false,
            diagnostics: orca_runtime::diagnostics::DiagnosticReport {
                schema_version: orca_runtime::diagnostics::DOCTOR_SCHEMA_VERSION,
                package: orca_runtime::diagnostics::CANONICAL_PACKAGE,
                website: orca_runtime::diagnostics::CANONICAL_WEBSITE,
                version: "test".to_string(),
                platform: "test".to_string(),
                cwd: orca_runtime::diagnostics::DiagnosticCwd {
                    requested: "/tmp".to_string(),
                    canonical: None,
                },
                checks: Vec::new(),
            },
        }
    }

    #[test]
    fn welcome_wraps_its_notice_lines_instead_of_clipping_them() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 0;
        // The popup sizes itself from the workspace path, so keep it short
        // here: the notice sentences must be the content that wraps, and a
        // long platform temp path would push them out of the popup instead.
        let mut first_run = first_run_state();
        // A short, host-neutral workspace keeps the popup narrow enough for
        // this wrapping assertion on every platform.
        first_run.workspace = std::path::PathBuf::from("project");
        state.first_run = Some(first_run);

        let frame = frame_string(&mut state, 60, 20);
        // Both sentences are longer than the popup's interior; before this
        // they were cut mid-word ("...security", "...may request exp").
        assert!(
            frame.contains("Before the first run, review this workspace"),
            "{frame}"
        );
        assert!(frame.contains("security boundary."), "{frame}");
        assert!(
            frame.contains("remain sandboxed and may request"),
            "{frame}"
        );
        assert!(frame.contains("explicit access."), "{frame}");
    }

    #[test]
    fn welcome_keeps_its_options_and_hint_on_a_short_frame() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 0;
        state.first_run = Some(first_run_state());

        let frame = frame_string(&mut state, 40, 12);
        // 12 rows fit the trust state and the three options, nothing else: the
        // decision must never be the part that gets clipped.
        assert!(frame.contains("Trust workspace"), "{frame}");
        assert!(frame.contains("Continue untrusted"), "{frame}");
        assert!(frame.contains("Exit"), "{frame}");
        assert!(frame.contains("Enter select"), "{frame}");
        assert!(frame.contains("Folder trust: untrusted"), "{frame}");
        assert!(!frame.contains("Local doctor checks"), "{frame}");
        assert!(!frame.contains("Auth file"), "{frame}");
    }

    #[test]
    fn narrow_welcome_tips_are_cut_instead_of_wrapping_off_their_marker() {
        let mut state = test_state();
        state.cwd = "/tmp/project".to_string();

        let frame = frame_string(&mut state, 40, 12);
        let tips: Vec<&str> = frame
            .lines()
            .filter(|line| line.contains("› /resume") || line.contains("› ? keys"))
            .collect();
        assert_eq!(tips.len(), 2, "{frame}");
        for tip in tips {
            assert!(
                tip.trim_end().ends_with('…'),
                "a narrow tip should be cut, not wrapped: {tip:?}"
            );
        }
        assert!(!frame.contains("conversation"), "{frame}");
    }

    #[test]
    fn empty_tasks_panel_is_a_short_centered_notice() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let frame = frame_string(&mut state, 100, 30);
        assert!(frame.contains("No tasks yet"), "{frame}");
        assert!(frame.contains("Esc back"), "{frame}");
        assert!(
            frame.contains("No tasks yet · they appear here when background work starts"),
            "notice text must not be clipped: {frame}"
        );
        let box_rows = frame.lines().filter(|line| line.contains('│')).count();
        assert!(box_rows <= 5, "{frame}");
    }

    fn message_text(previous: Option<&ChatMessage>, message: &ChatMessage) -> Vec<String> {
        lines_text(&build_lines_for_message_after(
            previous,
            message,
            &Theme::named(ThemeName::Dark),
            80,
            0,
            false,
            None,
        ))
    }

    fn tool_call(
        name: &str,
        target: Option<&str>,
        status: &str,
        output: Option<&str>,
        expanded: bool,
    ) -> ChatMessage {
        ChatMessage::ToolCall {
            id: "call-1".into(),
            name: name.into(),
            target: target.map(str::to_string),
            status: status.into(),
            output: output.map(str::to_string),
            diff: None,
            kind: None,
            expanded,
        }
    }

    #[test]
    fn tool_rows_show_short_name_target_and_a_rail_for_output() {
        let text = message_text(
            None,
            &tool_call(
                "read_file",
                Some("src/main.rs"),
                "completed",
                Some("l1\nl2\nl3\nl4"),
                false,
            ),
        );
        assert_eq!(text[0], "    ✓ read  src/main.rs");
        assert_eq!(text[1], "    │ l1");
        assert_eq!(text[2], "    │ l2");
        assert_eq!(text[3], "    └ +2 lines · ctrl+o to expand");
        let expanded = message_text(
            None,
            &tool_call(
                "read_file",
                Some("src/main.rs"),
                "completed",
                Some("l1\nl2\nl3\nl4"),
                true,
            ),
        );
        assert_eq!(
            expanded.last().unwrap(),
            "    └ 4 lines · ctrl+o to collapse"
        );
    }

    #[test]
    fn expanded_output_past_the_cap_says_how_much_is_shown() {
        // It used to say "+20 lines · expand" while Ctrl+O collapsed it.
        let output = (1..=60)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = message_text(
            None,
            &tool_call(
                "read_file",
                Some("src/main.rs"),
                "completed",
                Some(&output),
                true,
            ),
        );
        assert_eq!(
            text.last().unwrap(),
            "    └ 40 of 60 lines shown · ctrl+o to collapse"
        );
    }

    const SCRIPT_BODY: &str = "Script\n 1 │ const a = 1;\n 2 │ return a;\nCalls\n  1   grep {\"pattern\":\"TODO\"} · ok · 12ms · 2.1 KiB\n          src/a.rs:3: // TODO remove\n  2 ┬ read_file {\"path\":\"a.rs\"} · ok · 3ms · 1.2 KiB\n  3 └ read_file {\"path\":\"c.rs\"} · failed · 1ms\n          c.rs does not exist\nReturned to the model · 1 B\n 2";

    fn script_row(status: &str, output: Option<&str>, expanded: bool) -> ChatMessage {
        tool_call(
            "run_script",
            Some("3 tool calls · 412ms"),
            status,
            output,
            expanded,
        )
    }

    fn script_row_lines(message: &ChatMessage, force_expand: bool) -> Vec<Line<'static>> {
        build_lines_for_message_after(
            None,
            message,
            &Theme::named(ThemeName::Dark),
            80,
            0,
            force_expand,
            None,
        )
    }

    #[test]
    fn a_collapsed_script_row_is_its_first_line_and_a_way_to_open_it() {
        let text = message_text(None, &script_row("completed", Some(SCRIPT_BODY), false));
        assert_eq!(text.len(), 2, "{text:?}");
        assert!(
            text[0].contains("run_script") && text[0].contains("3 tool calls · 412ms"),
            "{text:?}"
        );
        assert!(
            text[1].contains("+11 lines · click or ctrl+o to expand"),
            "{text:?}"
        );
        assert!(
            text.iter().all(|row| !row.contains("const a = 1;")),
            "{text:?}"
        );
    }

    #[test]
    fn an_expanded_script_row_shows_every_section() {
        let text = message_text(None, &script_row("completed", Some(SCRIPT_BODY), true));
        let wanted = [
            "Script",
            " 1 │ const a = 1;",
            "Calls",
            "  2 ┬ read_file",
            "Returned to the model · 1 B",
        ];
        let mut from = 1;
        for want in wanted {
            let at = text[from..]
                .iter()
                .position(|row| row.contains(want))
                .unwrap_or_else(|| panic!("{want:?} missing after row {from}: {text:?}"));
            from += at + 1;
        }
        assert!(
            text.last()
                .unwrap()
                .contains("11 lines · ctrl+o to collapse"),
            "{text:?}"
        );
    }

    #[test]
    fn section_titles_are_drawn_in_the_text_colour_and_the_rest_muted() {
        let theme = Theme::named(ThemeName::Dark);
        let lines = script_row_lines(&script_row("completed", Some(SCRIPT_BODY), true), false);
        let span_of = |content: &str| {
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .find(|span| span.content.as_ref() == content)
                .unwrap_or_else(|| panic!("no span holding {content:?}"))
                .clone()
        };
        assert_eq!(span_of("Script").style.fg, Some(theme.text));
        assert_eq!(span_of(" 1 │ const a = 1;").style, theme.muted_style());
    }

    #[test]
    fn a_long_expanded_script_row_is_capped_in_the_live_pane_and_whole_when_flushed() {
        let body = (1..=300)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let message = script_row("completed", Some(&body), true);
        let live = lines_text(&script_row_lines(&message, false));
        assert_eq!(live.len(), 1 + 200 + 1, "{}", live.len());
        assert!(
            live.last()
                .unwrap()
                .contains("200 of 300 lines shown · ctrl+o to collapse"),
            "{:?}",
            live.last()
        );
        let flushed = lines_text(&script_row_lines(&message, true));
        assert_eq!(flushed.len(), 1 + 300);
        assert!(flushed.last().unwrap().contains("line 300"));
        assert!(flushed.iter().all(|row| !row.starts_with("    └ ")));
    }

    #[test]
    fn a_running_script_row_with_nothing_yet_is_one_row() {
        let text = message_text(None, &script_row("running", None, false));
        assert_eq!(text.len(), 1, "{text:?}");
    }

    #[test]
    fn another_tools_row_is_drawn_as_before_script_row_neighbour() {
        let text = message_text(
            None,
            &tool_call(
                "read_file",
                Some("src/main.rs"),
                "completed",
                Some("l1\nl2\nl3"),
                false,
            ),
        );
        assert_eq!(text[1], "    │ l1");
        assert_eq!(text[2], "    │ l2");
        assert_eq!(text[3], "    └ +1 line · ctrl+o to expand");
    }

    #[test]
    fn a_script_row_draws_no_raw_escape_or_carriage_return() {
        let raw = "Script\n 1 │ \x1b[31mred\x1b[0m\n 2 │ a\rb";
        // What a row is given: its run's body, composed from the parts.
        let composed = crate::script_run::ScriptRun {
            source: Some("\x1b[31mred\x1b[0m\na\rb".to_string()),
            ..crate::script_run::ScriptRun::live()
        }
        .body();
        for body in [raw, composed.as_str()] {
            for expanded in [false, true] {
                let lines = script_row_lines(&script_row("completed", Some(body), expanded), false);
                for span in lines.iter().flat_map(|line| line.spans.iter()) {
                    assert!(
                        !span.content.contains('\x1b') && !span.content.contains('\r'),
                        "{:?}",
                        span.content
                    );
                }
            }
        }

        let shown = |body: &str| message_text(None, &script_row("completed", Some(body), true));
        assert_eq!(shown(raw)[1..3], ["    │ Script", "    │  1 │ red"]);
        assert_eq!(
            shown(&composed)[1..],
            [
                "    │ Script",
                "    │  1 │ \u{fffd}[31mred\u{fffd}[0m",
                "    │  2 │ a\u{fffd}b",
                "    └ 3 lines · ctrl+o to collapse",
            ]
        );
    }

    #[test]
    fn a_script_row_receiving_its_arguments_is_drawn_as_any_tools_row() {
        let output = "receiving arguments... 1 KB";
        let script = message_text(
            None,
            &tool_call("run_script", None, "receiving", Some(output), false),
        );
        let other = message_text(
            None,
            &tool_call("read_file", None, "receiving", Some(output), false),
        );

        assert_eq!(script[1..], ["    │ receiving arguments... 1 KB"]);
        assert_eq!(script[1..], other[1..]);
    }

    #[test]
    fn an_expanded_one_line_script_row_says_one_line() {
        let text = message_text(
            None,
            &script_row("completed", Some("Returned to the model · 0 B"), true),
        );

        assert_eq!(text.last().unwrap(), "    └ 1 line · ctrl+o to collapse");
    }

    fn shell_result(output: &str, exit_code: i64) -> String {
        serde_json::json!({
            "task_id": "task-1",
            "state": "completed",
            "return_reason": "terminal_observed",
            "termination_reason": "exited",
            "exit_code": exit_code,
            "output": output,
            "next_cursor": output.len(),
            "output_gap": null,
            "effective_deadline_ms": null,
            "deadline_source": null,
            "terminal": "pipe",
            "eof": true,
        })
        .to_string()
    }

    #[test]
    fn a_shell_result_shows_the_commands_output_not_its_envelope() {
        let result = shell_result(
            "total 432\ndrwxr-xr-x  41 me  staff  1312 .\nCargo.toml\n",
            0,
        );
        let text = message_text(
            None,
            &tool_call("bash", Some("ls -la"), "completed", Some(&result), false),
        );
        assert_eq!(text[0], "    ✓ bash  ls -la");
        assert_eq!(text[1], "    │ total 432");
        assert_eq!(text[2], "    │ drwxr-xr-x  41 me  staff  1312 .");
        assert_eq!(text[3], "    └ +1 line · ctrl+o to expand");
        assert!(
            text.iter().all(|line| !line.contains("deadline_source")),
            "{text:?}"
        );

        let failed = message_text(
            None,
            &tool_call(
                "bash",
                Some("cargo test"),
                "completed",
                Some(&shell_result("error[E0308]: mismatched types\n", 101)),
                false,
            ),
        );
        assert_eq!(failed[0], "    ✓ bash  cargo test · exit 101");
        assert_eq!(failed[1], "    │ error[E0308]: mismatched types");
    }

    #[test]
    fn escape_sequences_in_tool_rows_never_reach_the_terminal() {
        let has_control = |lines: &[String]| {
            lines
                .iter()
                .any(|line| line.chars().any(|character| character.is_control()))
        };
        let result = shell_result(
            "before\u{1b}]2;TITLE\u{7}after\n\u{1b}[7;31mRED\u{1b}[0m done\n",
            0,
        );
        let shell = message_text(
            None,
            &tool_call("bash", Some("printf x"), "completed", Some(&result), true),
        );
        assert_eq!(shell[1], "    │ beforeafter");
        assert_eq!(shell[2], "    │ RED done");
        assert!(!has_control(&shell), "{shell:?}");

        let file = message_text(
            None,
            &tool_call(
                "read",
                Some("notes.txt"),
                "completed",
                Some("title\u{1b}[2J\u{1b}[Hbody"),
                true,
            ),
        );
        assert_eq!(file[1], "    │ titlebody");
        assert!(!has_control(&file), "{file:?}");

        // A command that would erase itself on screen shows in full.
        let target = message_text(
            None,
            &tool_call(
                "bash",
                Some("rm -rf build\u{1b}[2K\u{1b}[1Gls"),
                "completed",
                None,
                false,
            ),
        );
        assert_eq!(target[0], "    ✓ bash  rm -rf buildls");
    }

    #[test]
    fn escape_sequences_in_an_agent_transcript_never_reach_the_terminal() {
        let mut lines = Vec::new();
        push_agent_transcript_text(
            &mut lines,
            "tool ✓ ",
            "before\u{1b}]2;TITLE\u{7}after\nnext\u{7}",
            Color::Green,
        );
        assert_eq!(
            lines_text(&lines),
            vec!["tool ✓ beforeafter".to_string(), "       next".to_string()]
        );
    }

    #[test]
    fn a_collapsed_tool_row_keeps_one_long_line_to_one_row() {
        let long = "x".repeat(300);
        let text = message_text(
            None,
            &tool_call("grep", Some("needle"), "completed", Some(&long), false),
        );
        assert_eq!(text.len(), 3, "{text:?}");
        assert!(UnicodeWidthStr::width(text[1].as_str()) <= 80, "{text:?}");
        assert!(text[1].ends_with('…'), "{text:?}");
        assert_eq!(text[2], "    └ ctrl+o to expand");

        let expanded = message_text(
            None,
            &tool_call("grep", Some("needle"), "completed", Some(&long), true),
        );
        assert_eq!(
            expanded
                .iter()
                .skip(1)
                .map(|line| line.matches('x').count())
                .sum::<usize>(),
            300,
            "expanded, the whole line is there: {expanded:?}"
        );
    }

    #[test]
    fn tool_rows_only_spell_out_non_completed_statuses() {
        let running = message_text(
            None,
            &tool_call("bash", Some("cargo test"), "running", None, false),
        );
        assert_eq!(running[0], "    ⠋ bash  cargo test");
        let cancelled = message_text(
            None,
            &tool_call("bash", Some("cargo test"), "cancelled", None, false),
        );
        assert_eq!(cancelled[0], "    × bash  cargo test · interrupted");
        let failed = message_text(
            None,
            &tool_call("bash", None, "failed", Some("boom"), false),
        );
        assert_eq!(failed[0], "    ✗ bash · failed");
        assert_eq!(failed[1], "    │ boom");
    }

    #[test]
    fn tool_id_placeholders_render_as_plain_tool() {
        let text = message_text(
            None,
            &tool_call("tool:call_00_abc", None, "completed", None, false),
        );
        assert_eq!(text[0], "    ✓ tool");
    }

    #[test]
    fn flushed_tool_output_commits_every_line_without_a_stub() {
        let lines = lines_text(&build_lines_for_message_after(
            None,
            &tool_call("bash", None, "completed", Some("a\nb\nc\nd\ne"), false),
            &Theme::named(ThemeName::Dark),
            80,
            0,
            true,
            None,
        ));
        assert_eq!(lines.len(), 6);
        assert!(
            lines.iter().skip(1).all(|line| line.starts_with("    │ ")),
            "{lines:?}"
        );
    }

    #[test]
    fn edit_tool_rows_carry_a_diff_summary() {
        let diff =
            "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,3 @@\n-old\n+new\n+more\n context\n";
        let message = ChatMessage::ToolCall {
            id: "1".into(),
            name: "edit".into(),
            target: Some("src/main.rs".into()),
            status: "completed".into(),
            output: None,
            diff: Some(diff.into()),
            kind: None,
            expanded: false,
        };
        let text = message_text(None, &message);
        assert_eq!(text[0], "    ✎ edit  src/main.rs  +2 −1");
        assert!(
            text[1..].iter().all(|line| line.starts_with("    │ ")),
            "{text:?}"
        );
    }

    #[test]
    fn apply_patch_renders_the_diff_and_status_of_a_partial_result() {
        use orca_core::approval_types::ActionKind;
        use orca_core::tool_types::{ToolName, ToolRequest};
        let workspace = tempfile::tempdir().unwrap();
        let request = ToolRequest {
            id: "patch".into(),
            name: ToolName::ApplyPatch,
            action: ActionKind::Write,
            target: None,
            raw_arguments: Some(serde_json::json!({"input": "*** Begin Patch\n*** Add File: first.txt\n+hello\n*** Add File: second.txt\n+world\n*** Add File: last.txt\n+later\n*** End Patch"}).to_string()),
        };
        let patch = orca_tools::apply_patch::prepare(&request, workspace.path(), || false).unwrap();
        std::fs::write(workspace.path().join("second.txt"), "existing\n").unwrap();
        let result = patch.commit(&request, || false);
        let message = ChatMessage::ToolCall {
            id: result.id.clone(),
            name: result.name.as_str().into(),
            target: None,
            status: "failed".into(),
            output: result.output.clone(),
            diff: result
                .file_change_preview
                .as_ref()
                .map(|preview| preview.display_text()),
            kind: None,
            expanded: true,
        };
        let text = message_text(None, &message).join("\n");
        assert!(text.contains("Failed: second.txt"), "{text}");
        assert!(text.contains("Not attempted: last.txt"), "{text}");
        assert!(text.contains("+++ b/first.txt"), "{text}");
        assert!(!text.contains("+++ b/second.txt"), "{text}");
    }

    #[test]
    fn blocked_terminal_diagnostics_render_question_on_its_own_line() {
        let terminal = orca_runtime::surface::OperationTerminal::Blocked {
            blocker: orca_core::goal_runtime::BlockerSummary {
                kind: orca_core::goal_runtime::BlockerKind::UserDecision,
                summary: "need a port".into(),
                question: Some("Use port 8080?".into()),
                fingerprint: "port".into(),
                evidence: Vec::new(),
            },
            usage: orca_runtime::surface::UsageTotals::default(),
        };
        let diagnostic = TuiDiagnostic::from_surface_terminal(&terminal).unwrap();
        let text = message_text(None, &ChatMessage::Diagnostic(diagnostic));
        assert_eq!(text[1], "      cause  need a port");
        assert_eq!(text[2], "             Question: Use port 8080?");
        assert_eq!(text[3], "      next   Answer the question, then continue.");
    }

    #[test]
    fn diagnostics_render_as_an_icon_title_with_indented_cause_and_next() {
        let text = message_text(
            None,
            &ChatMessage::Error("DeepSeek provider error: 429 rate limit exceeded".into()),
        );
        assert!(text[0].starts_with("    ✗ "), "{text:?}");
        assert!(text[0].ends_with("[provider.rate_limit]"), "{text:?}");
        assert!(text[1].starts_with("      cause  "), "{text:?}");
        assert!(
            text.iter().any(|line| line.starts_with("      next   ")),
            "{text:?}"
        );
    }

    #[test]
    fn user_message_gets_a_gutter_and_a_leading_blank_after_any_message() {
        let user = ChatMessage::User("hello".into());
        assert_eq!(message_text(None, &user), vec![" ›  hello"]);
        let after = message_text(Some(&ChatMessage::Assistant("x".into())), &user);
        assert_eq!(after, vec!["", " ›  hello"]);
    }

    #[test]
    fn assistant_message_gets_a_gutter_and_indented_continuation() {
        let message = ChatMessage::Assistant("first line\n\nsecond paragraph".into());
        let text = message_text(None, &message);
        assert_eq!(text[0], " ●  first line");
        assert!(
            text.iter()
                .skip(1)
                .all(|line| line.is_empty() || line.starts_with("    ")),
            "{text:?}"
        );
        let after_tool = message_text(
            Some(&ChatMessage::ToolCall {
                id: "1".into(),
                name: "bash".into(),
                target: None,
                status: "completed".into(),
                output: None,
                diff: None,
                kind: None,
                expanded: false,
            }),
            &message,
        );
        assert_eq!(after_tool[0], "");
    }

    #[test]
    fn reasoning_collapses_to_one_line_and_expands_on_request() {
        let long = "The user asks something.\nSecond thought here.\nThird.".to_string();
        let collapsed = message_text(
            None,
            &ChatMessage::Reasoning {
                text: long.clone(),
                expanded: false,
            },
        );
        assert_eq!(collapsed.len(), 1);
        assert!(
            collapsed[0].starts_with("    ⋯ thinking · The user asks something."),
            "{collapsed:?}"
        );
        let expanded = message_text(
            None,
            &ChatMessage::Reasoning {
                text: long.clone(),
                expanded: true,
            },
        );
        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[1], "      Second thought here.");
        let flushed = lines_text(&build_lines_for_message_after(
            None,
            &ChatMessage::Reasoning {
                text: long,
                expanded: false,
            },
            &Theme::named(ThemeName::Dark),
            80,
            0,
            true,
            None,
        ));
        assert_eq!(flushed.len(), 3, "flush must commit the full text");
    }

    #[test]
    fn system_notice_is_a_single_info_row_with_indented_detail() {
        let text = message_text(
            None,
            &ChatMessage::System {
                text: "Resumed saved conversation.\nmodel deepseek-flash".into(),
                expanded: false,
            },
        );
        assert_eq!(
            text,
            vec![
                "    ℹ Resumed saved conversation.",
                "      model deepseek-flash",
            ]
        );
    }

    #[test]
    fn a_long_system_notice_collapses_to_its_first_line() {
        let text = "Shell unavailable under the current restricted policy\nno OS-enforced sandbox backend\nrun Orca on a host that permits sandbox enforcement";
        let collapsed = message_text(
            None,
            &ChatMessage::System {
                text: text.into(),
                expanded: false,
            },
        );
        assert_eq!(
            collapsed.len(),
            2,
            "first line plus the expand affordance: {collapsed:?}"
        );
        assert!(
            collapsed[0].starts_with("    ℹ Shell unavailable"),
            "{collapsed:?}"
        );
        assert!(collapsed[1].contains("+2 lines"), "{collapsed:?}");

        let expanded = message_text(
            None,
            &ChatMessage::System {
                text: text.into(),
                expanded: true,
            },
        );
        assert_eq!(expanded.len(), 3);

        let flushed = lines_text(&build_lines_for_message_after(
            None,
            &ChatMessage::System {
                text: text.into(),
                expanded: false,
            },
            &Theme::named(ThemeName::Dark),
            80,
            0,
            true,
            None,
        ));
        assert_eq!(flushed.len(), 3, "flush must commit every line");
    }

    #[test]
    fn a_short_system_notice_has_no_expand_affordance() {
        let one = message_text(
            None,
            &ChatMessage::System {
                text: "Resumed saved conversation.".into(),
                expanded: false,
            },
        );
        assert_eq!(one.len(), 1, "{one:?}");
        let two = message_text(
            None,
            &ChatMessage::System {
                text: "a\nb".into(),
                expanded: false,
            },
        );
        assert_eq!(two.len(), 2, "two lines fit without collapsing: {two:?}");
    }

    /// Shaped like the sandbox warning: one logical line that only becomes
    /// several rows once the transcript wraps it.
    const ONE_LINE_NOTICE: &str = "Shell unavailable under the current restricted policy: no OS-enforced sandbox backend on this host: seatbelt probe terminated by signal 6 at /usr/bin/sandbox-exec (backend=seatbelt). Dedicated file tools remain available.";

    #[test]
    fn a_one_line_notice_that_wraps_past_two_rows_collapses_to_one_row() {
        let theme = Theme::named(ThemeName::Dark);
        let notice = |expanded| ChatMessage::System {
            text: ONE_LINE_NOTICE.into(),
            expanded,
        };
        let rows = system_notice_rows(ONE_LINE_NOTICE, 60);
        assert!(
            rows > 2,
            "the fixture wraps past two rows at 60 columns: {rows}"
        );

        let collapsed = lines_text(&build_lines_for_message_after(
            None,
            &notice(false),
            &theme,
            60,
            0,
            false,
            None,
        ));
        assert_eq!(collapsed.len(), 2, "{collapsed:?}");
        assert!(
            collapsed[0].starts_with("    ℹ Shell unavailable") && collapsed[0].ends_with('…'),
            "{collapsed:?}"
        );
        assert!(
            UnicodeWidthStr::width(collapsed[0].as_str()) <= 60,
            "the collapsed row must not wrap itself: {collapsed:?}"
        );
        assert_eq!(
            collapsed[1],
            format!(
                "    └ +{} · click or ctrl+o to expand",
                line_count(rows - 1)
            )
        );

        let expanded = lines_text(&build_lines_for_message_after(
            None,
            &notice(true),
            &theme,
            60,
            0,
            false,
            None,
        ));
        assert_eq!(expanded, vec![format!("    ℹ {ONE_LINE_NOTICE}")]);
    }

    #[test]
    fn a_one_line_notice_that_fits_in_two_rows_renders_in_full() {
        let theme = Theme::named(ThemeName::Dark);
        assert!(system_notice_rows(ONE_LINE_NOTICE, 400) <= 2);

        let lines = lines_text(&build_lines_for_message_after(
            None,
            &ChatMessage::System {
                text: ONE_LINE_NOTICE.into(),
                expanded: false,
            },
            &theme,
            400,
            0,
            false,
            None,
        ));
        assert_eq!(lines, vec![format!("    ℹ {ONE_LINE_NOTICE}")]);
    }

    #[test]
    fn e_toggles_the_latest_reasoning_when_no_tool_follows_it() {
        let mut state = test_state();
        state.push_message(ChatMessage::Reasoning {
            text: "a\nb".into(),
            expanded: false,
        });
        assert!(state.toggle_latest_expandable());
        assert!(matches!(
            state.transcript.messages[0],
            ChatMessage::Reasoning { expanded: true, .. }
        ));
    }

    #[test]
    fn fenced_rust_code_preserves_text_and_uses_token_foregrounds() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let input = "```rust,no_run\nfn main() { let message = \"hello\"; }\n```";

        let lines = render_markdown(input, 80, &theme);
        let code_line = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("rendered Rust source");

        assert_eq!(
            code_line.to_string(),
            "  fn main() { let message = \"hello\"; }"
        );
        assert!(foregrounds(code_line).len() >= 2);
    }

    #[test]
    fn unknown_and_oversized_fences_use_muted_theme_fallback() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let unknown = render_markdown("```not-a-real-language\nunknown_call();\n```", 80, &theme);
        let unknown_line = unknown
            .iter()
            .find(|line| line.to_string().contains("unknown_call"))
            .expect("unknown-language source");

        assert_eq!(unknown_line.to_string(), "  unknown_call();");
        assert!(
            unknown_line
                .spans
                .iter()
                .all(|span| span.style.fg == Some(theme.muted))
        );

        let source = "x".repeat(crate::syntax_highlight::MAX_HIGHLIGHT_BYTES + 1);
        let oversized = render_markdown(&format!("```rust\n{source}\n```"), usize::MAX, &theme);
        let oversized_line = oversized
            .iter()
            .find(|line| line.to_string().len() > source.len())
            .expect("oversized Rust source");

        assert_eq!(oversized_line.to_string(), format!("  {source}"));
        assert!(
            oversized_line
                .spans
                .iter()
                .all(|span| span.style.fg == Some(theme.muted))
        );
    }

    #[test]
    fn proposed_plan_keeps_markdown_code_span_styles() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut lines = Vec::new();

        append_proposed_plan_lines(
            &mut lines,
            "```rust\nfn main() { let message = \"hello\"; }\n```",
            80,
            &theme,
        );

        let code_line = lines
            .iter()
            .find(|line| line.to_string().contains("fn main"))
            .expect("prefixed Rust source");
        assert_eq!(
            code_line.to_string(),
            "    fn main() { let message = \"hello\"; }"
        );
        let markdown_foregrounds = code_line
            .spans
            .iter()
            .skip(1)
            .filter_map(|span| span.style.fg)
            .collect::<HashSet<_>>();
        assert!(markdown_foregrounds.len() >= 2);
    }

    #[test]
    fn multiline_rust_code_preserves_state_across_text_events() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let input = "```rust\r\n/* comment starts\r\n\r\ncomment continues */\r\nlet message = r#\"first\r\nsecond\"#;\r\n```";
        let mut in_code_block = false;
        let mut code_text_events = 0;
        for event in Parser::new_ext(input, Options::empty()) {
            match event {
                Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
                Event::Text(_) if in_code_block => code_text_events += 1,
                Event::End(TagEnd::CodeBlock) => in_code_block = false,
                _ => {}
            }
        }
        assert!(
            code_text_events >= 2,
            "fixture must exercise multiple code-block Text events"
        );

        let lines = render_markdown(input, 80, &theme);
        let text = rendered_text(&lines);

        assert_eq!(
            text,
            vec![
                "  /* comment starts",
                "  ",
                "  comment continues */",
                "  let message = r#\"first",
                "  second\"#;",
            ]
        );
        let opening_comment = lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("comment starts"))
            .expect("opening comment span")
            .style
            .fg;
        let continued_comment = lines[2]
            .spans
            .iter()
            .find(|span| span.content.contains("comment continues"))
            .expect("continued comment span")
            .style
            .fg;
        assert_eq!(continued_comment, opening_comment);
        let opening_string = lines[3]
            .spans
            .iter()
            .find(|span| span.content.contains("first"))
            .expect("opening raw string span")
            .style
            .fg;
        let continued_string = lines[4]
            .spans
            .iter()
            .find(|span| span.content.contains("second"))
            .expect("continued raw string span")
            .style
            .fg;
        assert_eq!(continued_string, opening_string);
        assert_ne!(continued_string, continued_comment);
    }

    #[test]
    fn gray_code_fallback_preserves_source_boundaries() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let cases = [
            (
                "unknown empty",
                Some("not-a-real-language"),
                "",
                Vec::<&str>::new(),
            ),
            ("indented empty", None, "", Vec::new()),
            (
                "unknown internal blank",
                Some("not-a-real-language"),
                "alpha\n\nbeta\n",
                vec!["  alpha", "  ", "  beta"],
            ),
            (
                "indented leading indentation",
                None,
                "  alpha\n",
                vec!["    alpha"],
            ),
            (
                "unknown CRLF endings",
                Some("not-a-real-language"),
                "alpha\r\nbeta\r\n",
                vec!["  alpha", "  beta"],
            ),
            (
                "indented terminal newline",
                None,
                "alpha\nbeta\n",
                vec!["  alpha", "  beta"],
            ),
        ];

        for (name, language, source, expected) in cases {
            let mut lines = Vec::new();
            append_code_block(
                &mut lines,
                PendingCodeBlock {
                    language: language.map(str::to_owned),
                    source: source.to_owned(),
                },
                &theme,
            );

            assert_eq!(rendered_text(&lines), expected, "{name}");
            for line in &lines {
                let text = line.to_string();
                let source_text = text.strip_prefix("  ").expect("code indentation");
                if !source_text.is_empty() {
                    assert!(
                        line.spans
                            .iter()
                            .all(|span| span.style.fg == Some(theme.muted)),
                        "{name}: non-empty fallback content must use the muted theme color"
                    );
                }
            }
        }
    }

    #[test]
    fn inline_html_in_a_reply_is_shown_as_text() {
        // A terminal renders no HTML: `<redacted>` or `<div>` in prose must
        // stay visible instead of vanishing from the sentence.
        let theme = Theme::named(ThemeName::Dark);
        let lines = render_markdown("the key is <redacted> here", 80, &theme);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert_eq!(text, "the key is <redacted> here");
    }

    #[test]
    fn markdown_with_carets_and_tildes_renders_as_before() {
        // Superscript, subscript and wiki links are syntax Orca does not
        // enable, so their markers stay the text the model wrote.
        let theme = Theme::named(ThemeName::Dark);
        let lines = render_markdown("x^2^ and H~2~O, ~~gone~~, [[Wiki]]", 80, &theme);
        assert_eq!(
            rendered_text(&lines),
            vec!["x^2^ and H~2~O, ~~gone~~, [[Wiki]]"]
        );
    }

    #[test]
    fn inline_code_uses_the_selected_markdown_theme_color() {
        for name in [
            ThemeName::Dark,
            ThemeName::Light,
            ThemeName::Solarized,
            ThemeName::Catppuccin,
        ] {
            let theme = Theme::named(name);
            let lines = render_markdown("Use `cargo test` now.", 80, &theme);
            let inline = lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content == "`cargo test`")
                .expect("inline code span");

            assert_eq!(
                inline.style.fg,
                Some(theme.markdown_inline_code),
                "{name:?}"
            );
        }
    }

    #[test]
    fn markdown_roles_use_selected_theme_semantics() {
        let fixture = "# One\n## Two\n### Three\n\nPlain **bold** *italic*.\n\n- item\n\n> quote";

        for name in [
            ThemeName::Dark,
            ThemeName::Light,
            ThemeName::Solarized,
            ThemeName::Catppuccin,
        ] {
            let theme = Theme::named(name);
            let lines = render_markdown(fixture, 80, &theme);

            let span = |text: &str| {
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .find(|span| span.content == text)
                    .expect(text)
            };
            assert_eq!(span("One").style.fg, Some(theme.markdown_h1), "{name:?}");
            assert_eq!(span("Two").style.fg, Some(theme.markdown_h2), "{name:?}");
            assert_eq!(span("Three").style.fg, Some(theme.markdown_h3), "{name:?}");
            assert_eq!(span("Plain ").style.fg, Some(theme.text), "{name:?}");
            assert_eq!(span("bold").style.fg, Some(theme.text), "{name:?}");
            assert_eq!(span("italic").style.fg, Some(theme.text), "{name:?}");
            assert_eq!(span("• ").style.fg, Some(theme.muted), "{name:?}");
            assert_eq!(span("│ ").style.fg, Some(theme.muted), "{name:?}");
            assert_eq!(span("quote").style.fg, Some(theme.muted), "{name:?}");
        }
    }

    #[test]
    fn markdown_tables_and_plain_code_use_theme_semantics() {
        for name in [
            ThemeName::Dark,
            ThemeName::Light,
            ThemeName::Solarized,
            ThemeName::Catppuccin,
        ] {
            let theme = Theme::named(name);
            let grid = render_markdown("| Name | Value |\n|---|---|\n| A | B |", 80, &theme);
            let header = grid
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("Name"))
                .expect("table header");
            let value = grid
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.trim() == "A")
                .expect("table value");
            let separator = grid
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains('━'))
                .expect("table separator");
            assert_eq!(header.style.fg, Some(theme.markdown_h1), "{name:?}");
            assert_eq!(value.style.fg, Some(theme.text), "{name:?}");
            assert_eq!(separator.style.fg, Some(theme.muted), "{name:?}");

            let records = render_markdown(
                "| First column | Second column | Third column |\n|---|---|---|\n| one | two | three |",
                18,
                &theme,
            );
            let key = records
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("First column:"))
                .expect("record key");
            assert_eq!(key.style.fg, Some(theme.markdown_h3), "{name:?}");

            let plain = render_markdown("```not-a-real-language\ncall();\n```", 80, &theme);
            let source = plain
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.contains("call();"))
                .expect("plain code");
            assert_eq!(source.style.fg, Some(theme.muted), "{name:?}");
        }
    }

    #[test]
    fn welcome_lines_use_configured_app_version() {
        let (tx, _rx) = mpsc::unbounded();
        let state = AppState::new(
            tx,
            "9.8.7-test".to_string(),
            "deepseek-v4-pro".to_string(),
            "/tmp/project".to_string(),
        );
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let rendered = build_welcome_lines(&state, &theme, 100, 40)
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("v9.8.7-test"));
    }

    #[test]
    fn welcome_lines_show_a_spraying_whale_mark() {
        let (tx, _rx) = mpsc::unbounded();
        let state = AppState::new(
            tx,
            "0.0.0".to_string(),
            "deepseek".to_string(),
            "/tmp/project".to_string(),
        );
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let rendered = build_welcome_lines(&state, &theme, 100, 40)
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("⣴") && rendered.contains("⣿"),
            "whale mark missing: {rendered}"
        );
        assert!(
            rendered
                .lines()
                .filter(|line| line.contains('⣿'))
                .any(|line| line.chars().count() >= 30),
            "whale mark should have a relaxed horizontal silhouette: {rendered}"
        );
        assert!(
            rendered.contains("   ___"),
            "brand wordmark missing: {rendered}"
        );
    }

    fn welcome_text(state: &AppState, width: usize) -> Vec<String> {
        welcome_text_in(state, width, 40)
    }

    fn welcome_text_in(state: &AppState, width: usize, height: usize) -> Vec<String> {
        lines_text(&build_welcome_lines(
            state,
            &Theme::named(ThemeName::Dark),
            width,
            height,
        ))
    }

    fn untrusted_welcome_state() -> AppState {
        let mut state = test_state();
        state.cwd = "~/Documents/GitHub/blade-deepseek".into();
        state.workspace_git = Some(GitIdentity::Branch("main".into()));
        state.first_run = Some(orca_runtime::onboarding::FirstRunState {
            workspace_trusted: false,
            ..first_run_fixture()
        });
        state
    }

    #[test]
    fn text_beside_the_whale_never_wraps() {
        // From 80 to about 90 columns the status rows and tips beside the
        // whale were wider than the space left for them and wrapped under it.
        let state = untrusted_welcome_state();
        for width in 30..=120 {
            for row in welcome_text_in(&state, width, 60) {
                let row_width = UnicodeWidthStr::width(row.trim_end());
                if row.contains('⣿') || row.contains("cwd     ") {
                    assert!(row_width <= width, "{width} columns: {row:?}");
                }
            }
        }
    }

    #[test]
    fn a_short_window_drops_the_whale_instead_of_clipping_the_welcome() {
        let state = untrusted_welcome_state();
        for (width, height) in [(100, 14), (70, 20), (81, 26), (52, 9)] {
            let text = welcome_text_in(&state, width, height);
            assert!(text.len() <= height, "{width}x{height}: {text:?}");
            assert!(
                !text.iter().any(|row| row.contains('⣿')),
                "{width}x{height}: {text:?}"
            );
            for expected in ["model   ", "cwd     ", "› /trust", "› ? keys", "v0.0.0"] {
                assert!(
                    text.iter().any(|row| row.contains(expected)),
                    "{width}x{height} lacks {expected:?}: {text:?}"
                );
            }
        }
        let text_only = welcome_text_in(&state, 70, 20);
        assert!(
            text_only.iter().any(|row| row.contains("___")),
            "{text_only:?}"
        );
    }

    #[test]
    fn wide_welcome_puts_the_wordmark_and_status_beside_the_whale() {
        let mut state = test_state();
        state.model_name = "auto".into();
        state.approval_mode = ApprovalMode::Suggest;
        state.reasoning_effort = orca_core::config::ReasoningEffort::Max;
        let text = welcome_text(&state, 100);
        assert_eq!(
            text.len(),
            16,
            "one blank, 14 art rows, one blank: {text:?}"
        );
        let wordmark_row = text
            .iter()
            .find(|row| row.contains("___"))
            .expect("wordmark");
        assert!(wordmark_row.find("___").unwrap() >= 42, "{wordmark_row}");
        assert!(
            text.iter()
                .any(|row| row.contains("model   deepseek-flash · max · suggest")),
            "{text:?}"
        );
        assert!(
            text.iter()
                .any(|row| row.contains("› /resume to continue a saved conversation")),
            "{text:?}"
        );
        assert!(
            text.iter()
                .any(|row| row.contains("› ? keys · / commands · @ files · $ skills")),
            "{text:?}"
        );
        assert!(!text.iter().any(|row| row.contains("Tips")), "{text:?}");
    }

    #[test]
    fn narrow_welcome_stacks_the_whale_above_the_text_and_tiny_drops_it() {
        let state = test_state();
        let stacked = welcome_text(&state, 70);
        assert!(stacked.len() > 16, "{stacked:?}");
        assert!(stacked[1].trim_start().starts_with('⢀'), "{stacked:?}");
        let tiny = welcome_text(&state, 40);
        assert!(!tiny.iter().any(|row| row.contains('⣿')), "{tiny:?}");
        assert!(tiny.iter().any(|row| row.contains("___")), "{tiny:?}");
    }

    #[test]
    fn the_welcome_redraws_when_its_content_or_height_changes() {
        // It was cached by width alone: Shift+Tab left the old mode on it,
        // and a shorter window kept a layout that no longer fit.
        let mut state = untrusted_welcome_state();
        state.approval_mode = ApprovalMode::Suggest;
        assert!(frame_string(&mut state, 90, 30).contains("max · suggest"));
        state.approval_mode = ApprovalMode::FullAuto;
        let screen = frame_string(&mut state, 90, 30);
        assert!(screen.contains("max · full-auto"), "{screen}");

        let short = frame_string(&mut state, 90, 16);
        assert!(!short.contains("___"), "{short}");
        assert!(short.contains("Orca  v"), "{short}");
    }

    #[test]
    fn untrusted_workspace_welcome_points_at_trust() {
        let mut state = test_state();
        state.first_run = Some(orca_runtime::onboarding::FirstRunState {
            workspace_trusted: false,
            ..first_run_fixture()
        });
        let text = welcome_text(&state, 100);
        assert!(text.iter().any(|row| row.contains("› /trust")), "{text:?}");
    }

    #[test]
    fn terminal_tool_rows_render_interrupted_and_state_unknown_labels() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let messages = [
            ChatMessage::ToolCall {
                id: "cancelled".to_string(),
                name: "bash".to_string(),
                target: None,
                status: "cancelled".to_string(),
                output: Some("turn interrupted".to_string()),
                diff: None,
                kind: Some("cancelled".to_string()),
                expanded: false,
            },
            ChatMessage::ToolCall {
                id: "indeterminate".to_string(),
                name: "deploy".to_string(),
                target: None,
                status: "indeterminate".to_string(),
                output: Some("inspect external state".to_string()),
                diff: None,
                kind: Some("indeterminate".to_string()),
                expanded: false,
            },
        ];

        let rendered = build_lines_for_messages(&messages, &theme, 100, 0, false)
            .into_iter()
            .flat_map(|line| line.spans)
            .map(|span| span.content.into_owned())
            .collect::<String>();

        assert!(rendered.contains("· interrupted"));
        assert!(rendered.contains("· state unknown"));
        assert!(!rendered.contains("(completed)"));
    }

    #[test]
    fn main_behind_child_line_says_main_runs_without_offering_to_send() {
        let theme = Theme::named(ThemeName::Dark);
        let mut state = test_state();
        state.set_conversation_target(orca_core::conversation::ConversationTarget::subagent(
            "child",
        ));
        state.main_behind_child = Some(crate::types::SideParentStatus::Running);
        let line = main_behind_child_line(&state, &theme).expect("a row under the agent");
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, " ● Main is running · Esc return");

        state.main_behind_child = Some(crate::types::SideParentStatus::NeedsApproval);
        let line = main_behind_child_line(&state, &theme).expect("a row under the agent");
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, " ● Main needs your approval · Esc return");

        state.main_behind_child = Some(crate::types::SideParentStatus::NeedsInput);
        let line = main_behind_child_line(&state, &theme).expect("a row under the agent");
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, " ● Main needs your answer · Esc return");
    }

    /// A path under the host's temp directory, so the first-run fixtures stay
    /// portable to Windows.
    fn platform_temp_path(relative: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(relative)
    }

    fn first_run_fixture() -> orca_runtime::onboarding::FirstRunState {
        orca_runtime::onboarding::FirstRunState {
            schema_version: 1,
            workspace: platform_temp_path("workspace"),
            config_dir: platform_temp_path("orca-config"),
            auth_path: platform_temp_path("orca-config/auth.json"),
            acknowledgement_path: platform_temp_path("orca-config/onboarding.toml"),
            security_policy_digest: "digest".to_string(),
            acknowledged: true,
            workspace_trusted: true,
            diagnostics: orca_runtime::diagnostics::DiagnosticReport {
                schema_version: orca_runtime::diagnostics::DOCTOR_SCHEMA_VERSION,
                package: orca_runtime::diagnostics::CANONICAL_PACKAGE,
                website: orca_runtime::diagnostics::CANONICAL_WEBSITE,
                version: "test".to_string(),
                platform: "test".to_string(),
                cwd: orca_runtime::diagnostics::DiagnosticCwd {
                    requested: "/tmp".to_string(),
                    canonical: None,
                },
                checks: Vec::new(),
            },
        }
    }

    fn monochrome_theme() -> Theme {
        Theme::resolve(
            ThemeName::Dark,
            crate::terminal_capabilities::TerminalProfile {
                background: crate::terminal_capabilities::TerminalBackground::Unknown,
                color_level: crate::terminal_capabilities::TerminalColorLevel::Monochrome,
            },
        )
    }

    fn interaction_key(kind: TuiInteractionKind, id: &str) -> TuiInteractionKey {
        TuiInteractionKey::new(
            orca_core::cancel::OperationIdAllocator::new().allocate(),
            id,
            kind,
        )
    }

    fn goal_with_elapsed(status: ThreadGoalStatus, time_used_seconds: i64) -> ThreadGoal {
        ThreadGoal {
            session_id: "goal-session".to_string(),
            objective: "finish the migration".to_string(),
            status,
            token_budget: None,
            tokens_used: 42,
            time_used_seconds,
            created_at: 1,
            updated_at: 2,
        }
    }

    #[test]
    fn surface_layout_keeps_goal_queue_status_and_a_transcript_row_at_eighty_by_twelve() {
        let mut state = test_state();
        state.replace_current_goal_for_test(Some(goal_with_elapsed(ThreadGoalStatus::Active, 1)));
        state
            .enqueue_user_message(
                crate::queued_input::QueuedUserMessage::from_composer(
                    "queued preview".into(),
                    Vec::new(),
                    orca_runtime::mentions::MentionBindings::default(),
                )
                .unwrap(),
            )
            .unwrap();
        state.push_message(ChatMessage::System {
            text: "Transcript remains visible".into(),
            expanded: false,
        });
        crate::command_surface::open_surface(
            &mut state,
            crate::command_surface::SurfaceKind::Sessions,
            0,
            "",
        );
        state.command_surface.as_mut().unwrap().data =
            crate::command_surface::SurfaceData::Fixture(vec![
                crate::command_surface::SurfaceItem {
                    id: "one".into(),
                    title: "First thread".into(),
                    meta: Vec::new(),
                    marker: None,
                    group: None,
                },
            ]);

        let frame = frame_string(&mut state, 80, 12);

        assert!(frame.contains("finish the migration"), "{frame}");
        assert!(frame.contains("queued preview"), "{frame}");
        assert!(frame.contains("First thread"), "{frame}");
        assert!(frame.contains("Transcript remains visible"), "{frame}");
        assert!(
            frame
                .lines()
                .last()
                .is_some_and(|line| line.contains("auto-edit"))
        );
    }

    #[test]
    fn long_goal_objective_keeps_status_visible_on_one_line() {
        let mut state = test_state();
        let mut goal = goal_with_elapsed(ThreadGoalStatus::Active, 13 * 60);
        goal.objective = "将当前项目重构为分层清晰的生产级 Agent SDK monorepo".repeat(8);
        state.replace_current_goal_for_test(Some(goal));
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let width = 80u16;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 3))
            .expect("test backend");

        terminal
            .draw(|frame| {
                let area = frame.area();
                render_goal_banner(frame, area, &state, &theme);
            })
            .expect("draw");

        let buffer = terminal.backend().buffer();
        let content_row = (0..width)
            .map(|x| buffer[(x, 1)].symbol())
            .collect::<String>();
        assert!(content_row.contains('…'));
        assert!(content_row.contains("● active"));
        assert!(content_row.contains("auto-continue"));
        assert!(!content_row.contains("monorepomonorepo"));
    }

    fn session_summary(id: &str, title: &str) -> SessionSummary {
        SessionSummary {
            session_id: id.to_string(),
            title: title.to_string(),
            cwd: "/workspace/project".to_string(),
            provider: "deepseek".to_string(),
            model: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            path: "/tmp/session.jsonl".into(),
            archived: false,
            parent_id: None,
            forked: false,
            approval_mode: None,
            active_permission_profile: None,
            runtime_workspace_roots: Vec::new(),
            permission_rule_count: 0,
            additional_working_directories: Vec::new(),
            network_domain_permissions: Default::default(),
            health: orca_runtime::history::StoredSessionHealth::Healthy,
            health_issue: None,
            source_fingerprint: None,
            storage_identity: id.to_string(),
        }
    }

    #[test]
    fn relative_time_buckets_elapsed_seconds_into_human_labels() {
        let now = Utc::now();
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(
            relative_time(now - chrono::Duration::seconds(59), now),
            "just now"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::minutes(1), now),
            "1 min ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::minutes(59), now),
            "59 min ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(1), now),
            "1 h ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(23), now),
            "23 h ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(24), now),
            "yesterday"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(47), now),
            "yesterday"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(48), now),
            "2 d ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::days(5), now),
            "5 d ago"
        );
    }

    #[test]
    fn session_picker_renders_project_groups_and_hidden_test_count() {
        let mut state = test_state();
        let mut current_project_session = session_summary("session-1", "Current project session");
        current_project_session.cwd = "/tmp".to_string();
        let mut other_project_session = session_summary("session-2", "Other project session");
        other_project_session.cwd = "/workspace/other".to_string();
        let mut hidden_session = session_summary("session-3", "Hidden test session");
        hidden_session.cwd = "/tmp".to_string();
        hidden_session.provider = "mock".to_string();
        state.status = AppStatus::SessionPicker;
        state.session_picker_sessions = vec![
            current_project_session,
            other_project_session,
            hidden_session,
        ];

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(rendered.contains("2 sessions · 1 test session hidden"));
        assert!(rendered.contains("Ctrl+T"));
        // The current project ("tmp", from cwd "/tmp") groups first and is
        // labeled, ahead of the other project's group.
        let current_group_pos = rendered.find("tmp").expect("current project group label");
        let other_group_pos = rendered.find("other").expect("other project group label");
        assert!(current_group_pos < other_group_pos);
        assert!(rendered.contains("current project"));
    }

    #[test]
    fn session_picker_selects_the_first_visible_row_when_session_zero_is_a_hidden_mock() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        let mut mock_first = session_summary("mock-id", "Hidden fixture");
        mock_first.provider = "mock".to_string();
        state.session_picker_sessions =
            vec![mock_first, session_summary("real-id", "Deploy pipeline")];
        // Mirrors what open_session_picker / reload_session_picker / Ctrl+T
        // all do after the session list or the test-session filter changes.
        state.reset_session_selection_to_first_match();
        assert_eq!(state.session_picker_selected, 1);

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(
            !rendered.contains("Hidden fixture"),
            "the hidden mock session must never render"
        );

        // Rows: border(0), query(1), hints(2), blank(3), group header(4),
        // the one visible session (5).
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 5)].symbol())
            .collect();
        let marker_pos = row
            .find('›')
            .expect("selection marker present on the visible row");
        let title_pos = row
            .find("Deploy pipeline")
            .expect("visible session's title present");
        assert!(
            marker_pos < title_pos,
            "marker must precede the visible title: {row:?}"
        );
    }

    #[test]
    fn session_picker_header_reports_indexing_until_backfill_completes() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        state.session_picker_sessions = vec![session_summary("session-1", "One")];
        state.session_picker_backfill_complete = false;

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let render_header = |state: &mut AppState| -> String {
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
                .expect("test backend");
            terminal
                .draw(|frame| render(frame, state, &textarea, &theme))
                .expect("draw");
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        let indexing = render_header(&mut state);
        assert!(indexing.contains("1 of 1 · indexing history…"));

        state.session_picker_backfill_complete = true;
        let complete = render_header(&mut state);
        assert!(!complete.contains("indexing history…"));
        assert!(complete.contains("1 session"));
        assert!(!complete.contains("1 sessions"));
    }

    /// Cells for one row of a rendered session-picker frame, used to compare
    /// column geometry and per-cell style without depending on byte offsets
    /// (several glyphs the picker uses, e.g. `›` and `·`, are multi-byte).
    fn session_picker_row_cells(
        state: &mut AppState,
        theme: &Theme,
        textarea: &TextArea,
        row: u16,
    ) -> Vec<ratatui::buffer::Cell> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, state, textarea, theme))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, row)].clone())
            .collect()
    }

    fn find_cell_column(cells: &[ratatui::buffer::Cell], needle: &str) -> usize {
        let needle_symbols: Vec<String> = needle.chars().map(|ch| ch.to_string()).collect();
        cells
            .windows(needle_symbols.len())
            .position(|window| {
                window
                    .iter()
                    .zip(needle_symbols.iter())
                    .all(|(cell, symbol)| cell.symbol() == symbol)
            })
            .unwrap_or_else(|| panic!("{needle:?} not found in row"))
    }

    #[test]
    fn session_picker_query_highlight_keeps_the_same_column_geometry_as_plain_rows() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        state.session_picker_sessions = vec![session_summary("session-1", "Deploy pipeline fix")];
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();

        // Rows: border(0), query(1), hints(2), blank(3), group header(4),
        // the one session (5).
        let plain_cells = session_picker_row_cells(&mut state, &theme, &textarea, 5);
        state.session_picker_query = "pipeline".to_string();
        let highlighted_cells = session_picker_row_cells(&mut state, &theme, &textarea, 5);

        let plain_col = find_cell_column(&plain_cells, "deepseek");
        let highlighted_col = find_cell_column(&highlighted_cells, "deepseek");
        assert_eq!(
            plain_col, highlighted_col,
            "the provider/time column must start at the same place whether or not a query is active"
        );
    }

    #[test]
    fn a_title_whose_lowercase_changes_length_highlights_without_panicking() {
        let theme = Theme::named(ThemeName::Dark);
        let base = Style::default();
        let highlighted = |title: &str, needle: &str| {
            let spans = highlight_match(title, needle, base, &theme);
            let whole: String = spans.iter().map(|span| span.content.as_ref()).collect();
            assert_eq!(whole, title, "the title is drawn whole");
            spans
                .iter()
                .find(|span| span.style != base)
                .map(|span| span.content.to_string())
        };
        // "İ" lowercases to two characters, "ẞ" and the Kelvin sign to
        // shorter ones: each shifts the byte offsets of what follows.
        assert_eq!(
            highlighted("İİİ plan the trip", "trip").as_deref(),
            Some("trip")
        );
        assert_eq!(
            highlighted("ẞtraße notes", "notes").as_deref(),
            Some("notes")
        );
        assert_eq!(
            highlighted("100 \u{212a} run", "k run").as_deref(),
            Some("\u{212a} run")
        );
        assert_eq!(
            highlighted("İstanbul trip", "i̇stanbul").as_deref(),
            Some("İstanbul")
        );
    }

    #[test]
    fn session_picker_query_match_is_highlighted_in_the_warning_style() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        state.session_picker_sessions = vec![session_summary("session-1", "Deploy pipeline fix")];
        state.session_picker_query = "pipeline".to_string();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();

        let cells = session_picker_row_cells(&mut state, &theme, &textarea, 5);
        let match_col = find_cell_column(&cells, "pipeline");
        for offset in 0.."pipeline".len() {
            assert_eq!(
                cells[match_col + offset].fg,
                theme.warning,
                "column {} (inside the match) should carry the highlight color",
                match_col + offset
            );
        }
        // The title text right before the match keeps the plain title style.
        assert_ne!(cells[match_col - 1].fg, theme.warning);
    }

    #[test]
    fn session_picker_labels_additional_directories_under_runtime_workspace_roots() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        let mut session = session_summary("session-1", "workspace permissions");
        session.runtime_workspace_roots = vec!["/workspace/project".into()];
        session.additional_working_directories = vec![AdditionalWorkingDirectory::new(
            "/workspace/project/docs",
            "session",
        )];
        state.session_picker_sessions = vec![session];

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains(":workspace_roots/docs"));
        assert!(rendered.contains("session"));
    }

    #[test]
    fn current_session_picker_actions_hide_destructive_commands() {
        let mut state = test_state();
        state.status = AppStatus::SessionPicker;
        state.replace_session_identity_for_test(
            Some("session-1".to_string()),
            Some("Current session".to_string()),
        );
        state.session_picker_sessions = vec![session_summary("session-1", "Current session")];
        state.session_picker_phase = SessionPickerPhase::Actions {
            session_id: "session-1".to_string(),
            selected: 0,
        };

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(rendered.contains("Resume"));
        assert!(rendered.contains("Copy session ID"));
        assert!(!rendered.contains("Archive"));
        assert!(!rendered.contains("Delete"));
    }

    #[test]
    fn session_picker_phases_and_terminal_statuses_render_in_bounded_frames() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let phases = [
            (SessionPickerPhase::Browsing, "Current session"),
            (
                SessionPickerPhase::Actions {
                    session_id: "session-1".to_string(),
                    selected: 0,
                },
                "Session actions",
            ),
            (
                SessionPickerPhase::Renaming {
                    session_id: "session-1".to_string(),
                    value: "new title".to_string(),
                },
                "New title:",
            ),
            (
                SessionPickerPhase::ConfirmArchive {
                    session_id: "session-1".to_string(),
                    title: "Current session".to_string(),
                    selected: 0,
                },
                "Archive \"Current session\"?",
            ),
            (
                SessionPickerPhase::ConfirmDelete {
                    session_id: "session-1".to_string(),
                    title: "Current session".to_string(),
                    selected: 0,
                },
                // Shorter than the full sentence on purpose: at the 40-wide
                // frame below, the confirmation line's real width (36, after
                // the panel's border and padding) is one cell narrower than
                // the full phrase, so `Paragraph`'s word-wrap legitimately
                // (and correctly) breaks it across two rows. The raw
                // cell-concatenated `rendered` string below has no row
                // separators, so a phrase spanning a wrap point wouldn't be
                // found as one substring even though it's fully visible on
                // screen; a substring guaranteed to land on the first row
                // still confirms this phase renders.
                "Permanently delete",
            ),
        ];

        for (width, height) in [(80, 24), (40, 12)] {
            for (phase, expected) in &phases {
                let mut state = test_state();
                state.status = AppStatus::SessionPicker;
                state.session_picker_sessions =
                    vec![session_summary("session-1", "Current session")];
                state.session_picker_phase = phase.clone();
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .expect("test backend");

                terminal
                    .draw(|frame| render(frame, &mut state, &textarea, &theme))
                    .expect("draw picker phase");
                let rendered = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(
                    rendered.contains(expected),
                    "missing {expected:?} for {phase:?} at {width}x{height}"
                );
                assert_eq!(
                    terminal.backend().buffer().content().len(),
                    usize::from(width) * usize::from(height)
                );
            }

            for (status, expected) in [
                ("completed", "✓ deploy"),
                ("indeterminate", "· state unknown"),
            ] {
                let mut state = test_state();
                state.transcript.messages.push(ChatMessage::ToolCall {
                    id: status.to_string(),
                    name: "deploy".to_string(),
                    target: None,
                    status: status.to_string(),
                    output: Some("terminal result".to_string()),
                    diff: None,
                    kind: Some("result".to_string()),
                    expanded: false,
                });
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .expect("test backend");

                terminal
                    .draw(|frame| render(frame, &mut state, &textarea, &theme))
                    .expect("draw terminal status");
                let rendered = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(
                    rendered.contains(expected),
                    "missing {expected:?} at {width}x{height}: {rendered}"
                );
            }
        }
    }

    #[test]
    fn workspace_relative_path_label_prefers_longest_matching_runtime_root() {
        let roots = vec!["/workspace".into(), "/workspace/project".into()];

        assert_eq!(
            workspace_relative_path_label(Path::new("/workspace/project"), &roots),
            ":workspace_roots"
        );
        assert_eq!(
            workspace_relative_path_label(Path::new("/workspace/project/docs"), &roots),
            ":workspace_roots/docs"
        );
        assert_eq!(
            workspace_relative_path_label(Path::new("/var/tmp/cache"), &roots),
            "/var/tmp/cache"
        );
    }

    #[test]
    fn waiting_approval_does_not_render_composer_under_dialog() {
        let mut state = test_state();
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
            tool: "web_search".to_string(),
            target: Some("A股 2026年6月30日 尾盘资金走向".to_string()),
            preview: None,
        });

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Approve · web_search"));
        assert!(
            !rendered.contains("Input"),
            "approval modal should own the foreground without drawing the idle composer"
        );
    }

    #[test]
    fn completed_plan_renders_implementation_prompt_without_composer() {
        let mut state = test_state();
        state.approval_mode = ApprovalMode::Plan;
        state.pre_plan_approval_mode = Some(ApprovalMode::AutoEdit);
        state.plan_approval_dialog = Some(PlanApprovalDialog {
            plan: "# Plan\n1. Inspect\n2. Implement".to_string(),
            selected: 0,
        });
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Plan ready"));
        assert!(rendered.contains("Yes, implement this plan"));
        assert!(rendered.contains("Switch to auto-edit and start coding."));
        assert!(rendered.contains("No, stay in Plan mode"));
        assert!(!rendered.contains("Input"));
    }

    #[test]
    fn waiting_approval_renders_numeric_shortcuts_in_semantic_order() {
        let mut state = test_state();
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
            tool: "edit".to_string(),
            target: Some("src/main.rs".to_string()),
            preview: None,
        });

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        let once = rendered.find("1  Allow once").expect("once option");
        let exact = rendered
            .find("2  Allow this exact call")
            .expect("exact-call option");
        let tool = rendered
            .find("3  Allow edit this session")
            .expect("tool-wide option");
        let deny = rendered.find("4  Deny").expect("deny option");

        assert!(once < exact);
        assert!(exact < tool);
        assert!(tool < deny);
        // All four `ApprovalOption` keys are present here (a target that
        // isn't a dynamic-target tool), so the hint lists them in order.
        assert!(rendered.contains("1/2/3/4 pick"));
        assert!(!rendered.contains("legacy"));
    }

    #[test]
    fn an_approval_shows_the_whole_command_even_if_it_carries_escape_sequences() {
        let mut state = test_state();
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
            tool: "bash".to_string(),
            target: Some("rm -rf ~\u{1b}[2K\u{1b}[1Gecho hi".to_string()),
            preview: Some("$ rm -rf ~\u{1b}[2K\u{1b}[1Gecho hi".to_string()),
        });

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();

        assert!(
            rows.iter().any(|row| row.contains("rm -rf ~echo hi")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("$ rm -rf ~echo hi")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().all(|row| !row.chars().any(char::is_control)),
            "{rows:#?}"
        );
    }

    #[test]
    fn waiting_permission_approval_renders_specific_risk_title() {
        let mut state = test_state();
        state.update(TuiEvent::PermissionApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Permission, "approval-1"),
            tool: "bash".to_string(),
            target: Some("curl https://api.orca.invalid".to_string()),
            preview: Some("bash attempted network access to api.orca.invalid".to_string()),
            permission_kind:
                orca_runtime::runtime_permission::RuntimePermissionRequestKind::NetworkBlock,
        });

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Network Permission Required"));
        assert!(!rendered.contains("Approval Required"));
    }

    #[test]
    fn approval_dialog_keeps_actions_visible_with_long_content() {
        let mut state = test_state();
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-long"),
            tool: "bash".to_string(),
            target: Some(format!("echo {}", "very-long-target ".repeat(30))),
            preview: Some(
                (0..20)
                    .map(|index| format!("preview {index}: {}", "x".repeat(120)))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        });
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 20))
            .expect("test backend");

        terminal
            .draw(|frame| {
                let area = frame.area();
                render_approval_panel(
                    frame,
                    area,
                    state
                        .approval_dialog
                        .as_ref()
                        .expect("dialog set by ApprovalNeeded"),
                    &theme,
                )
            })
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains('…'));
        assert!(rendered.contains("1  Allow once"));
        assert!(rendered.contains("2  Allow this exact call"));
        assert!(rendered.contains("3  Allow bash this session"));
        assert!(rendered.contains("4  Deny"));
        assert!(rendered.contains("of 20 · PgUp/PgDn scroll"));
        assert!(rendered.contains("↑↓ move · 1/2/3/4 pick"));
    }

    #[test]
    fn a_diff_taller_than_the_approval_panel_pages_with_pgup_and_pgdn() {
        let mut state = test_state();
        state.update(TuiEvent::ApprovalNeeded {
            key: interaction_key(TuiInteractionKind::Approval, "approval-diff"),
            tool: "edit".to_string(),
            target: Some("src/lib.rs".to_string()),
            preview: Some(
                (1..=40)
                    .map(|index| format!("+added line {index}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        });
        let (action_tx, _action_rx) = crossbeam_channel::unbounded();
        let page_down = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageDown,
            crossterm::event::KeyModifiers::NONE,
        );
        let page_up = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::PageUp,
            crossterm::event::KeyModifiers::NONE,
        );

        let first = frame_string(&mut state, 80, 36);
        assert!(first.contains("+added line 1 "), "{first}");
        assert!(
            first.contains("… lines 1–12 of 40 · PgUp/PgDn scroll"),
            "{first}"
        );
        assert!(!first.contains("+added line 13 "), "{first}");

        crate::approval_dialog_actions::handle_approval_dialog_key(
            &page_down, &mut state, &action_tx,
        );
        let second = frame_string(&mut state, 80, 36);
        assert!(second.contains("+added line 13 "), "{second}");
        assert!(second.contains("… lines 13–24 of 40"), "{second}");

        // The last page ends at the diff's end, and paging back returns.
        for _ in 0..5 {
            crate::approval_dialog_actions::handle_approval_dialog_key(
                &page_down, &mut state, &action_tx,
            );
        }
        let last = frame_string(&mut state, 80, 36);
        assert!(last.contains("… lines 29–40 of 40"), "{last}");
        for _ in 0..5 {
            crate::approval_dialog_actions::handle_approval_dialog_key(
                &page_up, &mut state, &action_tx,
            );
        }
        let back = frame_string(&mut state, 80, 36);
        assert!(back.contains("… lines 1–12 of 40"), "{back}");
    }

    #[test]
    fn long_slash_and_mention_menus_keep_selection_visible() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.slash_menu = Some(SlashMenu {
            items: (0..20)
                .map(|index| SlashMenuItem {
                    command: format!("/command-{index:02}"),
                    description: format!("command {index}"),
                })
                .collect(),
            selected: 19,
            sub_menu: None,
        });
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 20))
            .expect("test backend");
        terminal
            .draw(|frame| {
                render_slash_menu(frame, Rect::new(0, 18, 70, 1), &state, &theme);
            })
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("/command-15"));
        assert!(rendered.contains("› /command-19"));
        assert!(!rendered.contains("/command-00"));

        state.slash_menu = None;
        state.mention.candidates = (0..20)
            .map(|index| {
                orca_runtime::mentions::MentionCandidate::from_file_match(
                    &orca_file_search::SearchMatch {
                        root: std::path::PathBuf::from("/workspace"),
                        path: format!("file-{index:02}.rs"),
                        kind: orca_file_search::MatchKind::File,
                        score: 1,
                        indices: Vec::new(),
                    },
                )
            })
            .collect();
        state.mention.selected = 19;
        state.mention.phase = Some(orca_file_search::SearchPhase::Complete);
        terminal
            .draw(|frame| {
                render_mention_candidates(frame, Rect::new(0, 18, 70, 1), &state, &theme);
            })
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("file-15.rs"));
        assert!(rendered.contains("› file-19.rs"));
        assert!(!rendered.contains("file-00.rs"));
    }

    #[test]
    fn help_panel_is_wide_enough_for_its_longest_key_and_hints_the_alias() {
        let mut state = test_state();
        state.show_shortcuts = true;
        // Tall enough that the panel's own height ceiling (`render_shortcuts`
        // caps at `area.height - 4`) isn't what clips the footer — this test
        // is about the *width* budget, matching `golden_help_panel`'s frame.
        let frame = frame_string(&mut state, 110, 40);
        assert!(frame.contains("╭ Help"), "{frame}");
        assert!(
            !frame.contains("alt+b/fmove"),
            "key column must not run into the action: {frame}"
        );
        assert!(frame.contains("? or Esc close"), "{frame}");
    }

    #[test]
    fn slash_menu_aligns_descriptions_under_the_titles() {
        let mut state = test_state();
        state.slash_menu = Some(SlashMenu {
            items: vec![
                SlashMenuItem {
                    command: "/new".into(),
                    description: "Start a new conversation".into(),
                },
                SlashMenuItem {
                    command: "/compact".into(),
                    description: "Compress conversation context".into(),
                },
            ],
            selected: 0,
            sub_menu: None,
        });
        let frame = frame_string(&mut state, 100, 30);
        let rows: Vec<_> = frame.lines().collect();
        for (command, desc) in [("/new", "Start"), ("/compact", "Compress")] {
            let index = rows.iter().position(|row| row.contains(command)).unwrap();
            assert!(rows[index + 1].starts_with(&format!("  {desc}")), "{frame}");
        }
        assert!(frame.contains("› /new"), "{frame}");
    }

    #[test]
    fn mention_popup_shows_kind_in_metadata_and_truncates_with_an_ellipsis() {
        let mut state = test_state();
        state.mention.phase = Some(SearchPhase::Complete);
        state.mention.sigil = Some(orca_runtime::mentions::MentionSigil::At);
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate {
            id: "1".into(),
            kind: orca_runtime::mentions::MentionKind::Skill,
            display: "brainstorming".into(),
            description: "You MUST use this before any creative work - creating features, \
                           building components, adding functionality"
                .into(),
            score: 1,
            indices: vec![],
            target: orca_runtime::mentions::MentionTarget::Skill {
                id: "brainstorming".into(),
                path: std::path::PathBuf::from("/skills/brainstorming/SKILL.md"),
            },
        }];
        let frame = frame_string(&mut state, 80, 20);
        let rows: Vec<_> = frame.lines().collect();
        let index = rows
            .iter()
            .position(|row| row.contains("brainstorming"))
            .unwrap();
        let metadata = rows[index + 1];
        assert!(
            metadata.trim_start().starts_with("skill · You MUST"),
            "{frame}"
        );
        assert!(metadata.ends_with('…'), "{frame}");
    }

    #[test]
    fn skill_picker_uses_compact_dollar_rows_and_interaction_hint() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.mention.sigil = Some(orca_runtime::mentions::MentionSigil::Dollar);
        state.mention.phase = Some(orca_file_search::SearchPhase::Complete);
        state.mention.candidates = (0..25)
            .map(|index| orca_runtime::mentions::MentionCandidate {
                id: format!("skill:skill-{index:02}"),
                kind: orca_runtime::mentions::MentionKind::Skill,
                display: format!("skill-{index:02}"),
                description: format!("Skill description {index}"),
                score: 1,
                indices: Vec::new(),
                target: orca_runtime::mentions::MentionTarget::Skill {
                    id: format!("skill-{index:02}"),
                    path: std::path::PathBuf::from(format!("/skills/skill-{index:02}/SKILL.md")),
                },
            })
            .collect();
        state.mention.selected = 12;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 12))
            .expect("test backend");

        terminal
            .draw(|frame| {
                render_mention_candidates(frame, Rect::new(0, 10, 70, 1), &state, &theme);
            })
            .expect("draw");
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(rendered.contains("Skills"));
        assert!(rendered.contains("› skill-12"));
        assert!(rendered.contains("Skill description 12"));
        assert!(rendered.contains("13/25"));
        assert!(rendered.contains("PgUp/PgDn to page"));
        assert!(!rendered.contains("skill-00"));
        assert!(!rendered.contains("[skill]"));
    }

    #[test]
    fn compact_popup_hit_testing_matches_constrained_render_geometry() {
        // Regression guard for the whole-branch review's C1: the hit test
        // previously called `popup_geometry` with a `show_status` flag that
        // disagreed with `render_slash_menu`'s, so the popup it assumed was
        // one row shorter than the one actually drawn and every click landed
        // on the row above the one clicked. Rendering with `frame_string`
        // and asserting against the *drawn* text (rather than a second,
        // independently computed geometry) is what would have caught that:
        // a self-referential comparison of two `popup_geometry` calls can't
        // detect that both call sites agree on a value the renderer doesn't
        // use.
        let mut state = test_state();
        let items: Vec<SlashMenuItem> = (0..12)
            .map(|index| SlashMenuItem {
                command: format!("/command-{index:02}"),
                description: format!("command {index}"),
            })
            .collect();
        state.slash_menu = Some(SlashMenu {
            items: items.clone(),
            selected: 11,
            sub_menu: None,
        });
        let frame = frame_string(&mut state, 40, 16);
        let rows: Vec<&str> = frame.lines().collect();
        // Check every visible command on both its title and description rows.
        for index in [10usize, 11] {
            let command = items[index].command.as_str();
            let row = rows
                .iter()
                .position(|line| line.contains(command))
                .unwrap_or_else(|| panic!("{command} not rendered:\n{frame}"));
            assert_eq!(
                slash_menu_hit_index(&state, 5, row as u16),
                Some(index),
                "clicking the row showing {command} must select item {index}\n{frame}"
            );
        }
        // The trailing hint row is not a command and must not resolve to one
        // (this is exactly the click that used to run the wrong command).
        let hint_row = rows
            .iter()
            .position(|line| line.contains("Enter to run"))
            .unwrap_or_else(|| panic!("hint row not rendered:\n{frame}"));
        assert_eq!(slash_menu_hit_index(&state, 5, hint_row as u16), None);

        state.slash_menu = None;
        state.mention.candidates = (0..12)
            .map(|index| {
                orca_runtime::mentions::MentionCandidate::from_file_match(
                    &orca_file_search::SearchMatch {
                        root: std::path::PathBuf::from("/workspace"),
                        path: format!("file-{index:02}.rs"),
                        kind: orca_file_search::MatchKind::File,
                        score: 1,
                        indices: Vec::new(),
                    },
                )
            })
            .collect();
        state.mention.selected = 11;
        state.mention.phase = Some(SearchPhase::Scanning);
        let frame = frame_string(&mut state, 40, 16);
        let rows: Vec<&str> = frame.lines().collect();
        for index in [10usize, 11] {
            let target = format!("file-{index:02}.rs");
            let row = rows
                .iter()
                .position(|line| line.contains(target.as_str()))
                .unwrap_or_else(|| panic!("{target} not rendered:\n{frame}"));
            assert_eq!(
                mention_menu_hit_index(&state, 5, row as u16),
                Some(index),
                "clicking the row showing {target} must select item {index}\n{frame}"
            );
            assert_eq!(
                mention_menu_hit_index(&state, 5, row as u16 + 1),
                Some(index),
                "clicking its metadata row must select item {index}\n{frame}"
            );
        }
    }

    #[test]
    fn popup_geometry_stays_in_frame_and_omits_unrenderable_status() {
        let frame = Rect::new(5, 7, 10, 2);
        let input = Rect::new(0, 9, 40, 3);

        let popup = ComposerPopup {
            title: "Commands".into(),
            items: Vec::new(),
            selected: 0,
            status: Some("Searching…".into()),
            hints: &[],
        };
        let geometry = popup_geometry(frame, input, &popup).expect("header-only popup");
        assert_eq!(geometry.area, frame);
        assert!(!geometry.show_status);
        assert!(geometry.rows.is_empty());
        assert!(popup_geometry(frame, Rect::new(0, 7, 40, 3), &popup).is_none());
    }

    #[test]
    fn mention_popup_reports_every_streaming_phase() {
        assert_eq!(
            mention_status_text(&SearchPhase::Searching, 0, true),
            Some("⋯ Searching files…".to_string())
        );
        assert_eq!(
            mention_status_text(&SearchPhase::Scanning, 42, false),
            Some("⋯ Scanning… 42 paths".to_string())
        );
        assert_eq!(
            mention_status_text(&SearchPhase::Refreshing, 42, false),
            Some("⋯ Refreshing…".to_string())
        );
        assert_eq!(
            mention_status_text(&SearchPhase::Complete, 42, true),
            Some("⋯ No matches".to_string())
        );
        assert_eq!(
            mention_status_text(
                &SearchPhase::Incomplete {
                    message: "walk failed".to_string(),
                },
                42,
                false,
            ),
            Some("⋯ Search incomplete".to_string())
        );
        assert_eq!(
            mention_status_text(&SearchPhase::Stopping, 42, false),
            Some("⋯ Stopping search…".to_string())
        );
        assert_eq!(mention_status_text(&SearchPhase::Complete, 42, false), None);
    }

    #[test]
    fn mention_popup_highlights_unicode_character_indices() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate::from_file_match(
            &orca_file_search::SearchMatch {
                root: std::path::PathBuf::from("/workspace"),
                path: "src/你好.rs".to_string(),
                kind: orca_file_search::MatchKind::File,
                score: 1,
                indices: vec![4],
            },
        )];
        state.mention.phase = Some(SearchPhase::Complete);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 6))
            .expect("test backend");

        terminal
            .draw(|frame| {
                render_mention_candidates(frame, Rect::new(0, 5, 20, 1), &state, &theme);
            })
            .expect("draw");

        let buffer = terminal.backend().buffer();
        let highlighted = buffer
            .content()
            .iter()
            .find(|cell| cell.symbol() == "你")
            .unwrap();
        assert_eq!(highlighted.style().fg, Some(theme.warning));
    }

    #[test]
    fn mention_popup_renders_in_a_narrow_terminal() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate::from_file_match(
            &orca_file_search::SearchMatch {
                root: std::path::PathBuf::from("/workspace"),
                path: "src/a-very-long-file-name.rs".to_string(),
                kind: orca_file_search::MatchKind::File,
                score: 1,
                indices: Vec::new(),
            },
        )];
        state.mention.phase = Some(SearchPhase::Scanning);
        state.mention.progress.scanned_paths = 10;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 5))
            .expect("test backend");

        terminal
            .draw(|frame| {
                render_mention_candidates(frame, Rect::new(0, 4, 12, 1), &state, &theme);
            })
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Mentions"));
    }

    #[test]
    fn cached_frames_do_not_scan_offscreen_tool_outputs_for_image_markers() {
        let theme = Theme::named(ThemeName::Dark);
        let tool = ChatMessage::ToolCall {
            id: "computer-image".into(),
            name: "computer".into(),
            target: Some("com.apple.Safari".into()),
            status: "completed".into(),
            output: Some(format!("{}[1 image attached]", "element\n".repeat(256))),
            diff: None,
            kind: None,
            expanded: false,
        };
        let mut state = test_state();
        state.push_message(ChatMessage::Assistant("older\n".repeat(20)));
        state.push_message(tool.clone());
        state.push_message(ChatMessage::Assistant("newer\n".repeat(20)));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 6))
            .expect("test backend");

        for follow_tail in [true, false] {
            state.viewport.auto_scroll = follow_tail;
            state.viewport.scroll_offset = 0;
            // Warm the real render cache before measuring the per-frame hit-area scan.
            terminal
                .draw(|frame| render_live_messages(frame, frame.area(), &mut state, &theme))
                .expect("warm frame");
            TOOL_IMAGE_MARKER_CHECKS.with(|checks| checks.set(0));
            terminal
                .draw(|frame| render_live_messages(frame, frame.area(), &mut state, &theme))
                .expect("cached frame");

            let range = state.transcript.render_cache.message_row_range(1).unwrap();
            let visible_start = state.viewport.viewport_base_row;
            let visible_end = visible_start + state.viewport.visible_height;
            assert!(range.end <= visible_start || range.start >= visible_end);
            assert!(state.image_hit_areas.is_empty());
            assert_eq!(
                TOOL_IMAGE_MARKER_CHECKS.with(std::cell::Cell::get),
                0,
                "an offscreen tool output must not be scanned on a cached frame"
            );
        }

        // The same folded output still exposes its image marker when visible.
        let mut visible = test_state();
        visible.push_message(tool);
        terminal
            .draw(|frame| render_live_messages(frame, frame.area(), &mut visible, &theme))
            .expect("visible frame");
        let hit = visible
            .image_hit_areas
            .first()
            .expect("image marker hit area");
        assert!(matches!(
            &hit.target,
            crate::image_preview::ImageHitTarget::ToolResult { call_id }
                if call_id == "computer-image"
        ));
        assert!(terminal.backend().buffer()[(hit.rect.x + 6, hit.rect.y)].symbol() == "[");
    }

    #[test]
    fn live_pane_honours_scroll_offset_when_content_overflows() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let body = (0..50)
            .map(|i| format!("L{i}"))
            .collect::<Vec<_>>()
            .join("\n");

        // Auto-scroll on: the pane pins to the bottom and shows the last lines.
        let mut auto = test_state();
        auto.transcript
            .messages
            .push(ChatMessage::Assistant(body.clone()));
        auto.viewport.auto_scroll = true;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 6))
            .expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_live_messages(frame, area, &mut auto, &theme);
            })
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("L49"), "auto-scroll should show the tail");
        assert!(
            !rendered.contains("L0 "),
            "auto-scroll should not show the very first line"
        );

        // Scrolled to the top: the pane shows the earliest lines instead of the tail.
        let mut scrolled = test_state();
        scrolled
            .transcript
            .messages
            .push(ChatMessage::Assistant(body));
        scrolled.viewport.auto_scroll = false;
        scrolled.viewport.scroll_offset = 0;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 6))
            .expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_live_messages(frame, area, &mut scrolled, &theme);
            })
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(
            rendered.contains("L0"),
            "scroll-to-top should show the first line"
        );
        assert!(
            !rendered.contains("L49"),
            "scroll-to-top should not show the tail"
        );
    }

    #[test]
    fn live_pane_auto_scrolls_cjk_content_to_the_tail() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let body = (0..24)
            .map(|i| format!("第{i}行中文内容，用来测试首问长答案是否能正确顶到底部"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut state = test_state();
        state.transcript.messages.push(ChatMessage::Assistant(body));
        state.viewport.auto_scroll = true;

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8))
            .expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_live_messages(frame, area, &mut state, &theme);
            })
            .expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(
            rendered.contains("第23行"),
            "auto-scroll should pin the tail of long CJK content"
        );
    }

    #[test]
    fn completed_turn_auto_scrolls_markdown_table_tail_above_composer() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let diff = (0..96)
            .map(|_| {
                "+ .hero .meta-row { margin-top: 28px; display: flex; justify-content: center; gap: 32px; flex-wrap: wrap; font-size: 14px; opacity: 0.8; }"
            })
            .collect::<Vec<_>>()
            .join("\n");
        let answer =
            r#"报告已生成，保存在 `tavily-research-report.html`。下面是这份报告覆盖的核心内容概要：

📋 报告结构 (10 大章节)

| 章节 | 要点 |
| --- | --- |
| 一、公司概览 | 2024 年成立于以色列，CEO Rotem Weiss，定位 "AI Agent 的 Google" |
| 二、发展历程 | 成立 → 2025 年 17x 增长 → $25M Series A → 2026.02 被 Nebius $2.75 亿收购 |
| 三、核心产品与技术 | Search/Extract/Crawl/Research/MCP 五大 API，GAIA Benchmark SOTA |
| 四、定价模型 | Free (1K/月) → Developer ($20) → Pro ($150) → Enterprise 定制 |
| 五、竞争格局 | 与 Exa、Brave、Serper、Perplexity 的 8 维度横向对比 |
| 六、Nebius 收购分析 | $275M-$400M 交易，战略意义：补全 AI 云平台搜索能力 |
| 七、应用场景 | 编码助手/RAG/市场调研/新闻监控/学术文献 六大场景 |
| 八、关键洞察 | 成功原因 + 风险挑战 + 未来趋势判断 |
| 九、开发者资源 | SDK、MCP、LangChain、文档等速查链接 |
| 十、总结 | Agentic Search 正在成为 AI 基础设施标配 |

你可以直接在浏览器中打开 `tavily-research-report.html`
查看完整的可视化报告，支持响应式布局，手机和桌面均可阅读。"#
                .to_string();

        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        for (width, height) in [
            (90, 24),
            (120, 32),
            (150, 42),
            (180, 52),
            (180, 63),
            (200, 70),
        ] {
            let mut state = test_state();
            state.status = AppStatus::Idle;
            state.viewport.auto_scroll = true;
            state.transcript.messages.push(ChatMessage::ToolCall {
                id: "tool-1".to_string(),
                name: "edit".to_string(),
                target: Some("site/styles.css".to_string()),
                status: "completed".to_string(),
                output: None,
                diff: Some(diff.clone()),
                kind: None,
                expanded: false,
            });
            state.transcript.messages.push(ChatMessage::Reasoning {
                text: "The HTML report has been created. Let me verify it and provide a summary to the user."
                    .to_string(),
                expanded: false,
            });
            state
                .transcript
                .messages
                .push(ChatMessage::Assistant(answer.clone()));
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                    .expect("test backend");

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("draw");
            let rendered = format!("{:?}", terminal.backend().buffer());

            assert!(
                rendered.contains("支持响应式布局"),
                "completed answer tail should be visible immediately at {width}x{height}, not only after the next prompt"
            );

            // Pin the composer's own rows rather than checking for "─" anywhere on
            // screen: every rounded panel border also draws that glyph, so a bare
            // substring check can pass even if the composer itself were squeezed off.
            let input = state
                .viewport
                .input_area
                .unwrap_or_else(|| panic!("composer area at {width}x{height}"));
            let buffer = terminal.backend().buffer();
            let composer_row = |y: u16| -> String {
                (0..input.width)
                    .map(|x| buffer[(input.x + x, y)].symbol().to_string())
                    .collect()
            };
            assert_eq!(
                composer_row(input.y),
                "─".repeat(input.width as usize),
                "composer top rule should remain pinned below the transcript at {width}x{height}"
            );
            assert_eq!(
                composer_row(input.y + input.height - 1),
                "─".repeat(input.width as usize),
                "composer bottom rule should remain pinned below the transcript at {width}x{height}"
            );
            assert!(
                composer_row(input.y + 1).starts_with(" › "),
                "composer prompt should remain pinned below the transcript at {width}x{height}"
            );
        }
    }

    #[test]
    fn context_cell_is_hidden_until_a_budget_is_known() {
        let state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        // limit_tokens == 0 means no turn has reported a budget yet.
        assert_eq!(context_cell(&state, &theme).content.as_ref(), "");
    }

    #[test]
    fn context_cell_starts_empty_when_nothing_is_used() {
        let mut state = test_state();
        set_surface_context(&mut state, 0, 1_000_000);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let cell = context_cell(&state, &theme);

        assert_eq!(cell.content.as_ref(), " · ctx ○ 0%");
        assert_eq!(cell.style.fg, Some(theme.success));
    }

    #[test]
    fn context_cell_shows_consumed_percentage_with_a_matching_ring() {
        let mut state = test_state();
        set_surface_context(&mut state, 250, 1_000);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let cell = context_cell(&state, &theme);
        // A quarter of the compaction line is consumed: the ring and the
        // number say the same thing, so neither can be read backwards.
        assert_eq!(cell.content.as_ref(), " · ctx ◔ 25%");
        assert_eq!(cell.style.fg, Some(theme.success));
    }

    #[test]
    fn context_cell_clamps_used_at_full_window() {
        let mut state = test_state();
        set_surface_context(&mut state, 1_200, 1_000);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let cell = context_cell(&state, &theme);
        assert_eq!(cell.content.as_ref(), " · ctx ● 100%");
        assert_eq!(cell.style.fg, Some(theme.error));
    }

    #[test]
    fn context_ring_rounds_to_the_nearest_quarter() {
        assert_eq!(context_ring(0), "○");
        assert_eq!(context_ring(12), "○");
        assert_eq!(context_ring(13), "◔");
        assert_eq!(context_ring(37), "◔");
        assert_eq!(context_ring(38), "◑");
        assert_eq!(context_ring(62), "◑");
        assert_eq!(context_ring(63), "◕");
        assert_eq!(context_ring(87), "◕");
        assert_eq!(context_ring(88), "●");
        assert_eq!(context_ring(100), "●");
    }

    #[test]
    fn context_cell_warns_then_errors_as_consumed_context_grows() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let mut plenty = test_state();
        set_surface_context(&mut plenty, 100, 1_000);
        assert_eq!(context_cell(&plenty, &theme).style.fg, Some(theme.success));

        let mut warn = test_state();
        set_surface_context(&mut warn, 700, 1_000);
        assert_eq!(context_cell(&warn, &theme).style.fg, Some(theme.warning));

        let mut danger = test_state();
        set_surface_context(&mut danger, 900, 1_000);
        assert_eq!(context_cell(&danger, &theme).style.fg, Some(theme.error));
    }

    #[test]
    fn approval_modes_use_distinct_semantic_colors() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        assert_eq!(
            approval_mode_color(ApprovalMode::Suggest, &theme),
            theme.border
        );
        assert_eq!(
            approval_mode_color(ApprovalMode::AutoEdit, &theme),
            theme.approval
        );
        assert_eq!(
            approval_mode_color(ApprovalMode::FullAuto, &theme),
            theme.error
        );
        assert_eq!(
            approval_mode_color(ApprovalMode::Plan, &theme),
            theme.plan_mode
        );

        let colors = [theme.border, theme.approval, theme.error, theme.plan_mode];
        for (index, color) in colors.iter().enumerate() {
            assert!(!colors[..index].contains(color));
        }
    }

    fn status_text(state: &AppState, width: usize) -> String {
        status_line(state, &Theme::named(ThemeName::Dark), width)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn a_cancel_during_backoff_clears_the_retry_status() {
        let mut state = test_state();
        let retry = orca_core::provider_types::ProviderRetry {
            attempt: 1,
            max_attempts: 5,
            delay_ms: 1_500,
            kind: orca_core::provider_types::ProviderErrorKind::Server,
            reason: "provider is busy".into(),
        };
        state.update(crate::protocol::TuiEvent::ProviderRetry(Some(
            retry.clone(),
        )));
        assert!(
            status_text(&state, 120).contains("Retrying in 2s (attempt 1 of 5): provider is busy")
        );
        state.update(crate::protocol::TuiEvent::ProviderRetry(None));
        assert!(!status_text(&state, 120).contains("Retrying"));
        state.update(crate::protocol::TuiEvent::ProviderRetry(Some(retry)));
        state.update(crate::protocol::TuiEvent::SessionCompleted {
            status: "cancelled".into(),
        });
        assert!(!status_text(&state, 120).contains("Retrying"));
    }

    #[test]
    fn workflow_retry_display_survives_launch_and_other_operations_finishing() {
        use orca_core::provider_types::{ProviderErrorKind, ProviderRetry};
        use orca_runtime::surface::SurfaceOperationId;
        let mut state = test_state();
        let first = SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let second = SurfaceOperationId::try_from_bytes(*uuid::Uuid::now_v7().as_bytes()).unwrap();
        let retry = |reason: &str| ProviderRetry {
            attempt: 1,
            max_attempts: 5,
            delay_ms: 1000,
            kind: ProviderErrorKind::Server,
            reason: reason.to_owned(),
        };
        let workflow =
            |id: &SurfaceOperationId, retry| crate::protocol::TuiEvent::WorkflowProviderRetry {
                operation_id: id.clone(),
                retry,
            };
        state.update(workflow(&first, Some(retry("first workflow"))));
        state.update(crate::protocol::TuiEvent::SessionCompleted {
            status: "success".into(),
        });
        assert!(status_text(&state, 120).contains("first workflow"));
        state.update(workflow(&second, Some(retry("second workflow"))));
        state.update(crate::protocol::TuiEvent::ProviderRetry(Some(retry(
            "foreground",
        ))));
        state.update(workflow(&second, None));
        assert!(status_text(&state, 120).contains("foreground"));
        state.update(crate::protocol::TuiEvent::ProviderRetry(None));
        assert!(status_text(&state, 120).contains("first workflow"));
        state.update(workflow(&first, None));
        assert!(!status_text(&state, 120).contains("Retrying"));
    }

    #[test]
    fn auto_displays_as_flash_and_explicit_models_pass_through() {
        assert_eq!(displayed_model_name("auto"), "deepseek-flash");
        assert_eq!(displayed_model_name("deepseek-v4-pro"), "deepseek-v4-pro");
    }

    #[test]
    fn status_line_has_mode_chip_left_and_model_usage_right() {
        let mut state = test_state();
        state.approval_mode = ApprovalMode::AutoEdit;
        state.reasoning_effort = orca_core::config::ReasoningEffort::Max;
        state.model_name = "auto".to_string();
        let text = status_text(&state, 120);
        assert!(text.starts_with(" ⇧Tab auto-edit"), "{text}");
        assert!(text.trim_end().ends_with("? help"), "{text}");
        assert!(text.contains("deepseek-flash · max"), "{text}");
        assert!(!text.contains("F1"), "{text}");
        let line = status_line(&state, &Theme::named(ThemeName::Dark), 120);
        assert_eq!(
            line.spans[1].style.fg,
            Some(Theme::named(ThemeName::Dark).approval)
        );
    }

    #[test]
    fn status_line_keeps_values_without_shortcut_labels_for_surface_layers() {
        let mut state = test_state();
        state.approval_mode = ApprovalMode::AutoEdit;
        crate::command_surface::open_surface(
            &mut state,
            crate::command_surface::SurfaceKind::Sessions,
            0,
            "",
        );
        let surface = status_text(&state, 120);
        assert!(surface.contains("auto-edit"), "{surface}");
        assert!(!surface.contains("⇧Tab"), "{surface}");
        assert!(!surface.contains("? help"), "{surface}");

        state.command_surface = None;
        state.confirm = Some(crate::command_surface::ConfirmRequest {
            title: "Confirm".into(),
            body: vec![],
            confirm_label: "Continue".into(),
            action: crate::protocol::UserAction::GoalShow,
        });
        let confirmation = status_text(&state, 120);
        assert!(confirmation.contains("auto-edit"), "{confirmation}");
        assert!(!confirmation.contains("⇧Tab"), "{confirmation}");
        assert!(!confirmation.contains("? help"), "{confirmation}");
    }

    #[test]
    fn status_line_drops_workspace_before_mode_and_model_when_narrow() {
        let mut state = test_state();
        state.cwd = "/Users/someone/very/long/project/path/that/keeps/going".to_string();
        let wide = status_text(&state, 140);
        assert!(wide.contains("very/long"), "{wide}");
        let narrow = status_text(&state, 60);
        assert!(narrow.starts_with(" ⇧Tab"), "{narrow}");
        assert!(narrow.contains("? help"), "{narrow}");
        assert!(!narrow.contains("very/long"), "{narrow}");
    }

    #[test]
    fn status_line_shows_vim_mode_label_next_to_the_chip() {
        let mut state = test_state();
        state.approval_mode = ApprovalMode::Suggest;
        state.vim_mode_label = Some("NORMAL");
        let text = status_text(&state, 120);
        assert!(text.contains("⇧Tab suggest  NORMAL"), "{text}");
    }

    #[test]
    fn status_line_renders_each_approval_mode_in_its_semantic_color() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        for mode in [
            ApprovalMode::Suggest,
            ApprovalMode::AutoEdit,
            ApprovalMode::FullAuto,
            ApprovalMode::Plan,
        ] {
            let mut state = test_state();
            state.approval_mode = mode;
            let line = status_line(&state, &theme, 180);
            // spans[0] is the leading gutter space, spans[1] is the mode chip.
            assert_eq!(
                line.spans[1].content.as_ref(),
                format!("⇧Tab {}", mode.as_str()),
                "wrong chip text for {}",
                mode.as_str()
            );
            assert_eq!(
                line.spans[1].style.fg,
                Some(approval_mode_color(mode, &theme)),
                "wrong status color for {}",
                mode.as_str()
            );
        }
    }

    #[test]
    fn workspace_status_spans_keep_full_then_compact_cwd_with_git() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.cwd = "~/Documents/GitHub/blade-deepseek".to_string();
        state.workspace_git = Some(GitIdentity::Branch("feature/footer".to_string()));

        assert_eq!(
            workspace_status_spans(&state, &theme, 80)
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>(),
            "~/Documents/GitHub/blade-deepseek · git:feature/footer"
        );
        assert_eq!(
            workspace_status_spans(&state, &theme, 46)
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>(),
            "~/…/blade-deepseek · git:feature/footer"
        );
    }

    #[test]
    fn workspace_status_spans_drop_git_before_cwd_and_bound_unicode() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.cwd = "~/项目/👍🏽-workspace".to_string();
        state.workspace_git = Some(GitIdentity::Branch(
            "feature/a-branch-too-wide-for-the-cell".to_string(),
        ));

        let text = workspace_status_spans(&state, &theme, 18)
            .into_iter()
            .map(|span| span.content.into_owned())
            .collect::<String>();
        assert!(!text.is_empty(), "cwd should still be shown without git");
        assert!(!text.contains("git:"));
        assert!(UnicodeWidthStr::width(text.as_str()) <= 18);
        assert_eq!(text.contains('👍'), text.contains('🏽'));
    }

    #[test]
    fn workspace_status_spans_label_detached_head() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.cwd = "/repo".to_string();
        state.workspace_git = Some(GitIdentity::Detached("5bbb60aa".to_string()));

        assert!(
            workspace_status_spans(&state, &theme, 40)
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>()
                .contains("git:@5bbb60aa")
        );
    }

    #[test]
    fn status_line_prioritizes_context_workspace_then_usage_and_shortcuts() {
        let mut state = test_state();
        set_surface_metrics(
            &mut state,
            250,
            1_000,
            orca_core::cost_types::UsageTotals {
                input_tokens: 8_000,
                output_tokens: 664,
                cache_tokens: 0,
                estimated_cost_usd: 0.003852,
                service: Default::default(),
            },
        );
        state.cwd = "~/Documents/GitHub/blade-deepseek".to_string();
        state.workspace_git = Some(GitIdentity::Branch("feature/footer".to_string()));
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let wide = status_line(&state, &theme, 180).to_string();
        assert!(wide.contains("ctx ◔ 25%"));
        assert!(wide.contains("~/Documents/GitHub/blade-deepseek"));
        assert!(wide.contains("git:feature/footer"));
        assert!(wide.contains("8.7k"));
        assert!(wide.contains("? help"));

        // The workspace cell loses its git segment before the right zone
        // gives up anything: context and usage both survive.
        let medium = status_line(&state, &theme, 92).to_string();
        assert!(medium.contains("ctx ◔ 25%"));
        assert!(medium.contains("blade-deepseek"), "{medium}");
        assert!(!medium.contains("git:"));
        assert!(medium.contains("8.7k"));
        assert!(medium.contains("? help"));

        // Narrower still: usage (tokens/cost) is the first thing dropped from
        // the right zone; context survives a while longer.
        let narrow = status_line(&state, &theme, 60).to_string();
        assert!(narrow.contains("auto-edit"));
        assert!(narrow.contains("ctx ◔ 25%"));
        assert!(!narrow.contains("8.7k"));
        assert!(!narrow.contains("git:"));
        assert!(narrow.contains("? help"));

        // Narrower still: the model · effort cell truncates (ending in `…`)
        // rather than disappearing, and context keeps showing in full.
        let narrower = status_line(&state, &theme, 48).to_string();
        assert!(narrower.contains("auto-edit"));
        assert!(narrower.contains("ctx ◔ 25%"));
        assert!(!narrower.contains("8.7k"));
        assert!(!narrower.contains("git:"));
        assert!(narrower.contains('…'), "{narrower}");
        assert!(narrower.contains("? help"));

        // Narrowest: the context cell and the help hint are gone, but the
        // mode chip and a truncated model — the session's identity — remain.
        let narrowest = status_line(&state, &theme, 32).to_string();
        assert!(narrowest.contains("auto-edit"));
        assert!(!narrowest.contains("ctx"));
        assert!(!narrowest.contains("git:"));
        assert!(!narrowest.contains("blade-deepseek"));
        assert!(!narrowest.contains("? help"), "{narrowest}");
        assert!(narrowest.contains('…'), "{narrowest}");
        assert!(
            UnicodeWidthStr::width(narrowest.as_str()) <= 32,
            "{narrowest}"
        );
    }

    #[test]
    fn status_line_keeps_the_model_before_the_help_hint_when_cramped() {
        let mut state = test_state();
        state.model_name = "deepseek-v4-pro".to_string();
        state.approval_mode = ApprovalMode::FullAuto;
        set_surface_context(&mut state, 250, 1_000);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        // At 40 cells the model and the hint both still fit beside the mode
        // chip: only the context meter is gone.
        let wide = status_line(&state, &theme, 40).to_string();
        assert!(wide.contains("full-auto"), "{wide}");
        assert!(wide.contains('…'), "{wide}");
        assert!(!wide.contains("ctx"), "{wide}");
        assert!(wide.contains("? help"), "{wide}");

        // Cramped below that, identity outranks the hint: a truncated model
        // replaces `? help` instead of vanishing.
        let crammed = status_line(&state, &theme, 30).to_string();
        assert!(crammed.contains("full-auto"), "{crammed}");
        assert!(crammed.contains('…'), "{crammed}");
        assert!(!crammed.contains("? help"), "{crammed}");
        assert!(UnicodeWidthStr::width(crammed.as_str()) <= 30, "{crammed}");
    }

    #[test]
    fn equal_revision_surface_sync_keeps_committed_context_in_footer() {
        let mut state = test_state();
        let snapshot = SurfaceProjectionState {
            cursor: crate::surface_projection::test_surface_cursor(1),
            session_id: Some("goal-session".to_string()),
            title: "Goal session".to_string(),
            usage_revision: 1,
            usage: orca_core::cost_types::UsageTotals::default(),
            context_revision: 1,
            context_used_tokens: 393_527,
            context_limit_tokens: 1_000_000,
            workflow_tasks: Vec::new(),
            current_goal: None,
            foreground_operation_id: None,
            recoverable_operation_id: None,
            goal_presentation: None,
            session_presentation: None,
            mcp_catalog: Default::default(),
        };
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(
            snapshot.clone(),
        )));
        // A later operation batch carries the same committed context snapshot.
        state.update(TuiEvent::SurfaceProjectionSynced(Box::new(snapshot)));

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        assert!(
            status_line(&state, &theme, 100)
                .to_string()
                .contains("ctx ◑ 39%")
        );
    }

    #[test]
    fn status_line_reserves_known_context_before_truncating_a_long_model() {
        // Context is protected ahead of the model/effort cell: a known `ctx
        // N%` keeps showing even when the model name is too long to fit, and
        // the model cell truncates (ending in `…`) rather than vanishing.
        let mut state = test_state();
        state.model_name = "a-very-long-model-name-that-would-fill-the-footer".to_string();
        set_surface_context(&mut state, 250, 1_000);
        state.cwd = "~/workspace".to_string();
        state.workspace_git = Some(GitIdentity::Branch("main".to_string()));
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let narrow = status_line(&state, &theme, 48).to_string();
        assert!(narrow.contains("auto-edit"));
        assert!(narrow.contains("ctx ◔ 25%"), "{narrow}");
        assert!(
            narrow.contains('…'),
            "an oversized model cell should truncate, not vanish: {narrow}"
        );
        assert!(!narrow.contains("a-very-long-model-name-that-would-fill-the-footer"));
        assert!(!narrow.contains("~/workspace"));
        assert!(!narrow.contains("git:main"));
        assert!(narrow.contains("? help"));
        assert!(UnicodeWidthStr::width(narrow.as_str()) <= 48);

        let wide = status_line(&state, &theme, 124).to_string();
        assert!(wide.contains("auto-edit"));
        assert!(wide.contains("a-very-long-model-name-that-would-fill-the-footer · max"));
        assert!(wide.contains("ctx ◔ 25%"));
        assert!(wide.contains("~/workspace"), "{wide}");
        assert!(wide.contains("git:main"));
        assert!(wide.contains("? help"));
        assert!(UnicodeWidthStr::width(wide.as_str()) <= 124);
    }

    #[test]
    fn status_line_is_pure_and_deterministic_for_captured_workspace_state() {
        let mut state = test_state();
        state.cwd = "~/repo".to_string();
        state.workspace_git = Some(GitIdentity::Branch("main".to_string()));
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let first = status_line(&state, &theme, 120);
        let second = status_line(&state, &theme, 120);
        assert_eq!(first, second);
    }

    #[test]
    fn responsive_status_line_keeps_mode_and_context_before_optional_metadata() {
        let mut state = test_state();
        set_surface_metrics(
            &mut state,
            250,
            1_000,
            orca_core::cost_types::UsageTotals {
                input_tokens: 8_000,
                output_tokens: 664,
                cache_tokens: 0,
                estimated_cost_usd: 0.003852,
                service: Default::default(),
            },
        );
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        // Usage (tokens/cost) is the first thing the right zone drops; the
        // mode chip, context and the help hint all survive at this width.
        let narrow = status_line(&state, &theme, 60).to_string();
        assert!(narrow.contains("auto-edit"));
        assert!(narrow.contains("ctx ◔ 25%"));
        assert!(!narrow.contains("8.7k"));
        assert!(narrow.contains("? help"));

        let wide = status_line(&state, &theme, 180).to_string();
        // Token counts humanize (8664 → 8.7k) and sub-cent costs keep 4 decimals.
        assert!(wide.contains("8.7k"));
        assert!(wide.contains("$0.0039"));
        // Drag-to-copy is native now; the old shift+drag hint is gone.
        assert!(!wide.contains("shift+drag"));
        assert!(wide.contains("? help"));
    }

    #[test]
    fn status_line_hides_usage_until_tokens_accumulate() {
        let state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        let text = status_line(&state, &theme, 180).to_string();
        // A fresh session has neither a known context budget nor usage yet.
        assert!(!text.contains("ctx"));
        assert!(!text.contains('$'));
        assert!(text.contains("? help"));
    }

    #[test]
    fn token_and_cost_formatting_scale_with_magnitude() {
        assert_eq!(format_token_count(950), "950");
        assert_eq!(format_token_count(8_664), "8.7k");
        assert_eq!(format_token_count(1_250_000), "1.2M");
        assert_eq!(format_cost(0.003852), "$0.0039");
        assert_eq!(format_cost(1.25), "$1.25");
    }

    #[test]
    fn jump_pill_appears_when_scrolled_up_and_leaves_with_follow() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut state = test_state();
        for index in 0..80 {
            state.transcript.messages.push(ChatMessage::System {
                text: format!("line {index}"),
                expanded: false,
            });
        }
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");
        let mut draw = |state: &mut AppState| {
            terminal
                .draw(|frame| render(frame, state, &textarea, &theme))
                .expect("draw");
            format!("{:?}", terminal.backend().buffer())
        };

        // Following the tail: no pill.
        let following = draw(&mut state);
        assert!(!following.contains("Jump to bottom"));
        assert_eq!(state.viewport.jump_to_bottom_area, None);

        // Scrolled up: the pill appears and registers its click target.
        state.scroll_up(10);
        let scrolled = draw(&mut state);
        assert!(scrolled.contains("Jump to bottom (click) ↓"));
        assert!(state.viewport.jump_to_bottom_area.is_some());

        // Messages landing while detached turn it into an unread counter.
        state.push_message(ChatMessage::System {
            text: "late one".to_string(),
            expanded: false,
        });
        let one = draw(&mut state);
        assert!(one.contains("1 new message (click) ↓"));
        state.push_message(ChatMessage::System {
            text: "late two".to_string(),
            expanded: false,
        });
        let two = draw(&mut state);
        assert!(two.contains("2 new messages (click) ↓"));

        // Back at the bottom: gone again, count cleared for the next detach.
        state.scroll_to_bottom();
        let back = draw(&mut state);
        assert!(!back.contains("Jump to bottom"));
        assert!(!back.contains("new message"));
        assert_eq!(state.viewport.jump_to_bottom_area, None);
        assert_eq!(state.viewport.unseen_messages, 0);

        // Messages arriving while FOLLOWING never count as unread.
        state.push_message(ChatMessage::System {
            text: "seen".to_string(),
            expanded: false,
        });
        assert_eq!(state.viewport.unseen_messages, 0);
        state.scroll_up(10);
        let detached_again = draw(&mut state);
        assert!(detached_again.contains("Jump to bottom (click) ↓"));
    }

    #[test]
    fn monochrome_jump_pill_reverses_completed_buffer_cells() {
        let theme = monochrome_theme();
        let textarea = TextArea::default();
        let mut state = test_state();
        for index in 0..80 {
            state.transcript.messages.push(ChatMessage::System {
                text: format!("line {index}"),
                expanded: false,
            });
        }
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        state.scroll_up(10);
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let pill = state.viewport.jump_to_bottom_area.expect("jump pill area");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(pill.x + 1, pill.y)].symbol(), "J");
        assert!(
            buffer[(pill.x + 1, pill.y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn jump_to_bottom_pill_sits_on_the_composer_rule_when_scrolled_up() {
        let mut state = test_state();
        for index in 0..40 {
            state.push_message(ChatMessage::Assistant(format!(
                "{} line {index}",
                "x".repeat(70)
            )));
        }
        state.viewport.auto_scroll = false;
        state.viewport.scroll_offset = 0;
        let theme = Theme::named(ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        let pill = state.viewport.jump_to_bottom_area.expect("pill");
        let input_area = state.viewport.input_area.expect("composer area");
        assert_eq!(
            pill.y, input_area.y,
            "pill should sit on the composer's top rule"
        );

        let buffer = terminal.backend().buffer();
        let pill_row: String = (pill.x..pill.x + pill.width)
            .map(|x| buffer[(x, pill.y)].symbol().to_string())
            .collect();
        assert!(pill_row.contains("Jump to bottom"), "{pill_row:?}");

        let transcript_area = state.viewport.transcript_area.expect("transcript area");
        let last_transcript_row = transcript_area.y + transcript_area.height - 1;
        let transcript_row: String = (0..80)
            .map(|x| buffer[(x, last_transcript_row)].symbol().to_string())
            .collect();
        assert!(
            !transcript_row.trim().is_empty(),
            "transcript's last row should still show transcript text: {transcript_row:?}"
        );
        assert!(
            !transcript_row.contains("Jump to bottom"),
            "pill must not be drawn over the transcript: {transcript_row:?}"
        );
    }

    #[test]
    fn jump_to_bottom_pill_falls_back_below_the_transcript_when_the_composer_is_hidden() {
        let mut state = test_state();
        for index in 0..40 {
            state.push_message(ChatMessage::Assistant(format!(
                "{} line {index}",
                "x".repeat(70)
            )));
        }
        state.viewport.auto_scroll = false;
        state.viewport.scroll_offset = 0;
        // The approval dialog now renders inline in the composer slot and
        // sets `input_area` like the composer itself does (the pill then
        // docks on its top rule, covered by
        // `jump_to_bottom_pill_sits_on_the_composer_rule_when_scrolled_up`'s
        // sibling behavior), so it no longer exercises the "no input region
        // at all" fallback this test pins. `plan_approval_dialog` still
        // does: it is the one remaining state `input_region` maps to
        // `InputRegion::Hidden`, leaving `input_area` unset.
        state.plan_approval_dialog = Some(PlanApprovalDialog {
            plan: "# Plan\n1. Inspect\n2. Implement".to_string(),
            selected: 0,
        });

        let theme = Theme::named(ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        assert!(
            state.viewport.input_area.is_none(),
            "composer should be hidden behind the plan approval dialog"
        );
        let pill = state.viewport.jump_to_bottom_area.expect("pill");
        let transcript_area = state.viewport.transcript_area.expect("transcript area");
        assert!(
            pill.x >= transcript_area.x
                && pill.y >= transcript_area.y
                && pill.x + pill.width <= transcript_area.x + transcript_area.width
                && pill.y + pill.height <= transcript_area.y + transcript_area.height,
            "pill {pill:?} should fall back inside the transcript area {transcript_area:?} \
             when the composer is hidden"
        );
    }

    #[test]
    fn monochrome_selection_reverses_completed_transcript_buffer_cells() {
        let theme = monochrome_theme();
        let textarea = TextArea::default();
        let mut state = test_state();
        state.push_message(ChatMessage::System {
            text: "abc".to_string(),
            expanded: false,
        });
        let pos = crate::selection::SelectionPos { row: 0, col: 0 };
        state.viewport.selection = Some(crate::selection::TranscriptSelection::begin(pos));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        // Column 0 is now the role gutter's leading space (`GUTTER_CONTINUATION`),
        // not the message text itself; the assertion cares about reversal being
        // applied to the selected cell and not its neighbor, not which glyph sits
        // there.
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert!(buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn copy_notice_overlays_input_border_and_expires() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let vim = crate::vim::VimState::new(false);
        let textarea = crate::composer_textarea::make_textarea(&vim, &theme);
        let mut state = test_state();
        let staged_at = std::time::Instant::now();
        state.stage_clipboard_copy("hello".to_string(), staged_at);
        assert_eq!(
            state.viewport.pending_clipboard_copy.as_deref(),
            Some("hello")
        );

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");
        let mut draw = |state: &mut AppState| {
            terminal
                .draw(|frame| render(frame, state, &textarea, &theme))
                .expect("draw");
            format!("{:?}", terminal.backend().buffer())
        };

        // Fresh: the notice overlays the input box's top border, on the right.
        let fresh = draw(&mut state);
        assert!(fresh.contains("copied 5 chars to clipboard"));

        // Status line never carries the notice anymore.
        assert!(
            !status_line(&state, &theme, 120)
                .to_string()
                .contains("copied")
        );

        // Expired: gone again.
        state.viewport.copy_notice = state.viewport.copy_notice.take().map(|mut notice| {
            notice.at = staged_at
                .checked_sub(crate::types::AppState::COPY_NOTICE_TTL)
                .expect("test instant");
            notice
        });
        let expired = draw(&mut state);
        assert!(!expired.contains("copied"));

        // Oversized for OSC 52: the notice admits only the local clipboard
        // saw it instead of overclaiming a remote copy.
        state.stage_clipboard_copy(
            "x".repeat(crate::clipboard::OSC52_MAX_TEXT_BYTES + 1),
            staged_at,
        );
        let degraded = draw(&mut state);
        assert!(degraded.contains("(local clipboard only)"));
    }

    #[test]
    fn welcome_screen_text_is_selectable_and_copyable() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut state = test_state();
        assert!(state.transcript.messages.is_empty());
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let area = state
            .viewport
            .transcript_area
            .expect("transcript area recorded");

        let mut scratch = TextArea::default();
        let now = std::time::Instant::now();
        let event_at = |kind, column, row| {
            crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column,
                row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            })
        };
        crate::input_event_actions::handle_mouse_event(
            &event_at(
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                area.x,
                area.y,
            ),
            &mut state,
            &mut scratch,
            now,
        );
        crate::input_event_actions::handle_mouse_event(
            &event_at(
                crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                area.x + area.width - 1,
                area.y + 6,
            ),
            &mut state,
            &mut scratch,
            now,
        );
        crate::input_event_actions::handle_mouse_event(
            &event_at(
                crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
                area.x + area.width - 1,
                area.y + 6,
            ),
            &mut state,
            &mut scratch,
            now,
        );

        let copied = state
            .viewport
            .pending_clipboard_copy
            .as_deref()
            .expect("welcome text should be copyable");
        assert!(!copied.trim().is_empty());
    }

    #[test]
    fn long_plan_steps_and_tool_targets_stay_on_single_rows() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.replace_plan_for_test(Some((
            None,
            vec![
                PlanItem {
                    step: "inspect the complete workspace topology and every package boundary"
                        .repeat(3),
                    status: PlanStatus::InProgress,
                },
                PlanItem {
                    step: "run verification".to_string(),
                    status: PlanStatus::Pending,
                },
            ],
        )));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 4))
            .expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_plan_panel(frame, area, &state, &theme);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let first_step = (0..40).map(|x| buffer[(x, 1)].symbol()).collect::<String>();
        let second_step = (0..40).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(first_step.contains('…'));
        assert!(second_step.contains("run verification"));

        let tool = ChatMessage::ToolCall {
            id: "tool-long".to_string(),
            name: "bash".to_string(),
            target: Some("cargo test --workspace --all-features ".repeat(20)),
            status: "completed".to_string(),
            output: None,
            diff: None,
            kind: Some("success".to_string()),
            expanded: false,
        };
        let rendered = build_lines_for_messages(&[tool], &theme, 40, 0, false);
        // The target is truncated to a fixed budget rather than filling the row exactly,
        // so only bound the width here; the row must still stay on a single line.
        assert!(rendered[0].width() <= 40);
        assert!(rendered[0].to_string().contains('…'));
        assert!(rendered[0].to_string().starts_with("    ✓ "));
        assert!(!rendered[0].to_string().contains("(completed)"));
    }

    #[test]
    fn running_activity_line_names_the_current_tool_and_how_to_interrupt() {
        let mut state = test_state();
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(12));
        state.tick = 0;
        state.push_message(ChatMessage::ToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            target: Some("cargo test -p orca-tui".into()),
            status: "running".into(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        });
        let text = activity_line(&state, &Theme::named(ThemeName::Dark)).expect("activity");
        assert_eq!(
            text,
            " ⠋ Running 12s · bash cargo test -p orca-tui · Esc interrupt"
        );
    }

    #[test]
    fn running_child_activity_line_after_live_turn_start_does_not_offer_interrupt() {
        let mut state = test_state();
        state.update(crate::protocol::TuiEvent::ChildFocusChanged {
            task_id: Some("child".into()),
        });
        state.update(crate::protocol::TuiEvent::SideParentStatusChanged(
            crate::types::SideParentStatus::Running,
        ));
        state.update(crate::protocol::TuiEvent::TurnStarted {
            turn: 1,
            task: None,
            started_at_ms: None,
        });
        assert_running_child_escape_hints(&state);
    }

    #[test]
    fn running_child_activity_line_after_projection_rebuild_does_not_offer_interrupt() {
        use crate::protocol::TuiEvent;
        use crate::surface_projection::{SurfaceProjectionState, TuiSurfaceProjection};

        crate::hosted_child::tests::with_streaming_main(|_, snapshot| {
            let mut state = test_state();
            let projection = SurfaceProjectionState::from_surface_snapshot(&snapshot);
            assert!(projection.foreground_operation_id.is_some());
            state.update(TuiEvent::ChildProjectionReset {
                task_id: "child".into(),
                main_status: Some(crate::types::SideParentStatus::Running),
                projection: Box::new(projection),
            });
            for event in
                TuiSurfaceProjection::for_conversation(&snapshot, None).hydrate_open_streams()
            {
                state.update(event);
            }
            assert_running_child_escape_hints(&state);
        });
    }

    fn assert_running_child_escape_hints(state: &AppState) {
        let theme = Theme::named(ThemeName::Dark);
        assert_eq!(state.conversation_target().task_id(), Some("child"));
        assert_eq!(state.status, AppStatus::Running);
        assert_eq!(
            main_behind_child_line(state, &theme).unwrap().to_string(),
            " ● Main is running · Esc return"
        );
        let row = activity_line(state, &theme).expect("running child activity row");
        assert!(row.contains("Running ") && !row.contains("Esc"), "{row}");
    }

    #[test]
    fn running_activity_line_for_computer_names_the_app() {
        let mut state = test_state();
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(3));
        state.tick = 0;
        state.push_message(ChatMessage::ToolCall {
            id: "call-1".into(),
            name: "computer".into(),
            target: Some("com.apple.Safari".into()),
            status: "running".into(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        });
        assert_eq!(
            activity_line(&state, &Theme::named(ThemeName::Dark)).as_deref(),
            Some(" ⠋ Running 3s · computer com.apple.Safari · Esc interrupt")
        );
    }

    #[test]
    fn running_activity_line_without_a_tool_reports_the_stream_phase() {
        let mut state = test_state();
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(3));
        state.push_message(ChatMessage::Reasoning {
            text: "hmm".into(),
            expanded: false,
        });
        let text = activity_line(&state, &Theme::named(ThemeName::Dark)).expect("activity");
        assert_eq!(text, " ⠋ Running 3s · thinking · Esc interrupt");
    }

    #[test]
    fn the_status_line_says_connecting_while_servers_start() {
        use crate::surface_projection::{McpCatalogView, McpServerStatusView, McpServerView};
        let theme = Theme::named(ThemeName::Dark);
        let mut state = test_state();
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(3));
        let catalog = |status| McpCatalogView {
            servers: vec![
                McpServerView {
                    name: "docs".to_string(),
                    status: McpServerStatusView::Connected,
                    prompts_error: None,
                },
                McpServerView {
                    name: "slow".to_string(),
                    status,
                    prompts_error: None,
                },
            ],
            ..McpCatalogView::default()
        };
        state.push_message(ChatMessage::User("hello".to_string()));
        state.mcp_catalog = catalog(McpServerStatusView::Starting);

        // The turn waits for the server before its first model request.
        assert_eq!(
            activity_line(&state, &theme).as_deref(),
            Some(" ⠋ Running 3s · connecting MCP servers · Esc interrupt")
        );
        // A notice in between is no model output.
        state.push_message(ChatMessage::System {
            text: "running MCP prompt /mcp__docs__review_pr…".to_string(),
            expanded: false,
        });
        assert_eq!(
            activity_line(&state, &theme).as_deref(),
            Some(" ⠋ Running 3s · connecting MCP servers · Esc interrupt")
        );

        // Once the model has answered, the turn is past that wait.
        state.push_message(ChatMessage::Reasoning {
            text: "hmm".into(),
            expanded: false,
        });
        assert_eq!(
            activity_line(&state, &theme).as_deref(),
            Some(" ⠋ Running 3s · thinking · Esc interrupt")
        );
        state.push_message(ChatMessage::ToolCall {
            id: "call-1".to_string(),
            name: "mcp__docs__search".to_string(),
            target: None,
            status: "done".to_string(),
            output: Some("found".to_string()),
            diff: None,
            kind: None,
            expanded: false,
        });
        assert_eq!(
            activity_line(&state, &theme).as_deref(),
            Some(" ⠋ Running 3s · working · Esc interrupt")
        );

        // With every server connected, it is just working.
        let mut state = test_state();
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(3));
        state.push_message(ChatMessage::User("hello".to_string()));
        state.mcp_catalog = catalog(McpServerStatusView::Connected);
        assert_eq!(
            activity_line(&state, &theme).as_deref(),
            Some(" ⠋ Running 3s · working · Esc interrupt")
        );
    }

    #[test]
    fn running_activity_line_shows_elapsed_time() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Running;
        state.running_started_at = Some(Instant::now() - Duration::from_secs(65));

        let text = activity_line(&state, &theme).expect("running shows an activity line");
        assert_eq!(text, " ⠋ Running 1m 05s · working · Esc interrupt");
    }

    #[test]
    fn active_goal_activity_line_adds_persisted_and_live_elapsed_time() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Running;
        state.replace_current_goal_for_test(Some(goal_with_elapsed(
            ThreadGoalStatus::Active,
            13 * 60,
        )));
        state.running_started_at = Some(Instant::now() - Duration::from_secs(10));

        let text = activity_line(&state, &theme).expect("running shows an activity line");

        assert_eq!(text, " ⠋ Running 13m 10s · working · Esc interrupt");
    }

    #[test]
    fn active_goal_activity_line_never_decreases_across_continuations() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Running;
        state.replace_current_goal_for_test(Some(goal_with_elapsed(
            ThreadGoalStatus::Active,
            13 * 60,
        )));
        state.running_started_at = Some(Instant::now() - Duration::from_secs(10));
        let first = activity_line(&state, &theme).unwrap();

        state.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });
        state.replace_current_goal_for_test(Some(goal_with_elapsed(
            ThreadGoalStatus::Active,
            13 * 60 + 20,
        )));
        state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 2,
            task: None,
        });
        state.running_started_at = Some(Instant::now() - Duration::from_secs(5));
        let second = activity_line(&state, &theme).unwrap();

        assert_eq!(first, " ⠋ Running 13m 10s · working · Esc interrupt");
        assert_eq!(second, " ⠋ Running 13m 25s · working · Esc interrupt");
    }

    #[test]
    fn inactive_goal_does_not_change_the_current_turn_timer() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        for status in [
            ThreadGoalStatus::Paused,
            ThreadGoalStatus::Blocked,
            ThreadGoalStatus::UsageLimited,
            ThreadGoalStatus::BudgetLimited,
            ThreadGoalStatus::Complete,
        ] {
            let mut state = test_state();
            state.status = AppStatus::Running;
            state.replace_current_goal_for_test(Some(goal_with_elapsed(status, 13 * 60)));
            state.running_started_at = Some(Instant::now() - Duration::from_secs(10));

            assert_eq!(
                activity_line(&state, &theme).unwrap(),
                " ⠋ Running 10s · working · Esc interrupt"
            );
        }
    }

    #[test]
    fn active_goal_activity_line_clamps_negative_persisted_time() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Running;
        state.replace_current_goal_for_test(Some(goal_with_elapsed(ThreadGoalStatus::Active, -20)));
        state.running_started_at = Some(Instant::now() - Duration::from_secs(10));

        assert_eq!(
            activity_line(&state, &theme).unwrap(),
            " ⠋ Running 10s · working · Esc interrupt"
        );
    }

    #[test]
    fn compacting_activity_line_shows_context_status() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Compacting;

        let text = activity_line(&state, &theme).expect("compacting shows an activity line");

        assert_eq!(text, " ⠋ Compacting context…");
    }

    #[test]
    fn idle_has_no_activity_line() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        state.status = AppStatus::Idle;

        assert!(
            activity_line(&state, &theme).is_none(),
            "idle sessions must not render an activity line above the composer"
        );
    }

    #[test]
    fn surface_agent_dock_renders_main_and_child_activity() {
        let mut state = test_state();
        let mut task = workflow_task_for_agent_dashboard(
            "backend analysis",
            "agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.task_type = TaskType::Subagent;
        task.workflow_agents.clear();
        task.subagent_current_activity = Some("bash: cargo test".to_string());
        task.subagent_turn = Some(1);
        state.replace_workflow_tasks_for_test(vec![task]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let rendered = activity_lines(&state, &theme, 120)
            .into_iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("Main [default]"));
        assert!(rendered.contains("backend analysis"));
        assert!(rendered.contains("bash: cargo test"));
    }

    #[test]
    fn idle_foreground_keeps_active_background_tasks_visible() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut task = workflow_task_for_agent_dashboard(
            "audit",
            "agent-1",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.status = TaskStatus::Running;
        state.enter_running();
        state.replace_workflow_tasks_for_test(vec![task]);
        state.update(crate::protocol::TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });

        let text = activity_line(&state, &theme).expect("active background task remains visible");

        assert_eq!(state.status, AppStatus::Idle);
        assert_eq!(text, " ● 1 background task running");
    }

    #[test]
    fn idle_foreground_prioritizes_background_tasks_needing_attention() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut running = workflow_task_for_agent_dashboard(
            "audit",
            "agent-1",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        running.status = TaskStatus::Running;
        let mut approval = workflow_task_for_agent_dashboard(
            "deploy",
            "agent-2",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        approval.status = TaskStatus::ApprovalRequired;
        state.status = AppStatus::Idle;
        state.replace_workflow_tasks_for_test(vec![running, approval]);

        let text = activity_line(&state, &theme).expect("task attention remains visible");

        assert_eq!(text, " ● 1 background task running · 1 needs approval");
    }

    #[test]
    fn a_finished_agent_shows_no_current_activity() {
        // The last activity an agent reported stayed on screen after it
        // finished: "reviewer · completed · subagent · phase: Thinking" and
        // "● now phase: Thinking".
        let mut state = test_state();
        state.status = AppStatus::Idle;
        let mut done = workflow_task_for_agent_dashboard(
            "reviewer",
            "rev",
            orca_core::workflow_types::WorkflowAgentStatus::Completed,
        );
        done.task_type = TaskType::Subagent;
        done.status = TaskStatus::Completed;
        done.workflow_agents.clear();
        done.subagent_current_activity = Some("bash: cargo test".to_string());
        let mut running = done.clone();
        running.id = "task-running".to_string();
        running.name = Some("builder".to_string());
        running.status = TaskStatus::Running;
        running.subagent_current_activity = Some("read: build.rs".to_string());
        state.replace_workflow_tasks_for_test(vec![done, running]);
        state.panel_mode = PanelMode::Agents;

        let screen = frame_string(&mut state, 100, 24);
        assert!(!screen.contains("cargo test"), "{screen}");
        assert!(screen.contains("read: build.rs"), "{screen}");
        assert!(!screen.contains("waiting for activity"), "{screen}");
        let progress = subagent_progress_label(&state.workflow_tasks()[0]);
        assert!(!progress.contains("cargo test"), "{progress}");
    }

    #[test]
    fn idle_default_view_renders_each_active_subagent_activity() {
        let mut state = test_state();
        state.status = AppStatus::Idle;
        let mut auth = workflow_task_for_agent_dashboard(
            "auth audit",
            "auth",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        auth.task_type = TaskType::Subagent;
        auth.workflow_agents.clear();
        auth.subagent_turn = Some(2);
        auth.subagent_current_activity = Some("bash: cargo test auth".to_string());
        auth.last_activity_at_ms = Some(2_000);

        let mut sandbox = workflow_task_for_agent_dashboard(
            "sandbox review",
            "sandbox",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        sandbox.task_type = TaskType::Subagent;
        sandbox.workflow_agents.clear();
        sandbox.subagent_turn = Some(3);
        sandbox.subagent_current_activity = Some("read: sandbox_policy.rs".to_string());
        sandbox.last_activity_at_ms = Some(3_000);
        state.replace_workflow_tasks_for_test(vec![auth, sandbox]);

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 18))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("auth audit"));
        assert!(rendered.contains("bash: cargo test auth"));
        assert!(rendered.contains("sandbox review"));
        assert!(rendered.contains("read: sandbox_policy.rs"));
    }

    #[test]
    fn default_agent_dock_is_stable_and_reports_overflow() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tasks = (1..=5)
            .map(|index| {
                let mut task = workflow_task_for_agent_dashboard(
                    &format!("agent {index}"),
                    &format!("agent-{index}"),
                    orca_core::workflow_types::WorkflowAgentStatus::Running,
                );
                task.task_type = TaskType::Subagent;
                task.workflow_agents.clear();
                task.created_at_ms = index * 1_000;
                task.last_activity_at_ms = Some(index * 1_000);
                task
            })
            .collect::<Vec<_>>();

        let lines: Vec<String> =
            background_task_activity_lines(&tasks, &theme, 0, None, false, 100)
                .into_iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect();

        assert_eq!(lines.len(), 11);
        assert_eq!(lines[0], " ● Agents 5 active · /agents view");
        assert!(lines[1].contains("Main [default]"));
        assert!(lines[2].contains("agent 1"));
        assert!(lines[3].starts_with("    "));
        assert!(lines[8].contains("agent 4"));
        assert!(lines[9].starts_with("    "));
        assert_eq!(lines[10], "   +1 more · /tasks manage");
        assert!(lines.iter().all(|line| !line.contains("agent 5")));
    }

    /// A kept agent whose row ended with its parent's turn is drawn as ended:
    /// it leaves the dock, and the Agents panel counts it as not active and
    /// draws it with no spinner, no stale activity and no stop.
    #[test]
    fn an_agent_stopped_with_its_parent_turn_leaves_the_dock_and_offers_no_stop() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let kept = |status| {
            let mut task = workflow_task_for_agent_dashboard(
                "kept agent",
                "kept",
                orca_core::workflow_types::WorkflowAgentStatus::Running,
            );
            task.task_type = TaskType::Subagent;
            task.workflow_agents.clear();
            task.workflow_run_id = None;
            task.status = status;
            task.subagent_child_thread_id = Some("thread-kept".to_string());
            task.subagent_current_activity = Some("thinking".to_string());
            task.publication_revision = Some(5);
            if status != TaskStatus::Running {
                task.completed_at_ms = Some(4_000);
                // What the parent's surface gives the row after an interrupt.
                task.error = Some("agent cancelled".to_string());
            }
            task
        };
        let dock = |tasks: &[BackgroundTaskSummary]| -> Vec<String> {
            background_task_activity_lines(tasks, &theme, 0, None, false, 100)
                .into_iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect()
        };
        assert_eq!(
            dock(&[kept(TaskStatus::Running)])
                .first()
                .map(String::as_str),
            Some(" ● Agents 1 active · /agents view")
        );
        let ended = dock(&[kept(TaskStatus::Cancelled)]);
        assert!(
            ended
                .iter()
                .all(|line| !line.contains("Agents") && !line.contains("kept agent")),
            "{ended:?}"
        );

        let panel = |task: BackgroundTaskSummary| -> String {
            let mut state = test_state();
            state.panel_mode = PanelMode::Agents;
            state.replace_workflow_tasks_for_test(vec![task]);
            let textarea = TextArea::default();
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24))
                .expect("test backend");
            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("draw");
            format!("{:?}", terminal.backend().buffer())
        };
        let spinning = |rendered: &str| {
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                .iter()
                .any(|frame| rendered.contains(frame))
        };
        // Control: the same agent while it runs has all three.
        let running_panel = panel(kept(TaskStatus::Running));
        assert!(running_panel.contains("1 task · 1 active"));
        assert!(running_panel.contains("thinking"));
        assert!(running_panel.contains("s stop"));
        assert!(spinning(&running_panel), "a running agent has a spinner");

        let ended_panel = panel(kept(TaskStatus::Cancelled));
        assert_eq!(
            task_status_color(TaskStatus::Cancelled, &theme),
            theme.muted
        );
        assert!(!ended_panel.contains("agent cancelled"), "{ended_panel}");
        let failed = kept(TaskStatus::Failed);
        let cancelled = kept(TaskStatus::Cancelled);
        assert!(
            workflow_metadata_rows(&failed, &theme)
                .iter()
                .any(|row| row.to_string().contains("error agent cancelled"))
        );
        assert!(
            !workflow_metadata_rows(&cancelled, &theme)
                .iter()
                .any(|row| row.to_string().contains("agent cancelled"))
        );
        assert_eq!(
            workflow_metadata_row_count(&failed),
            workflow_metadata_row_count(&cancelled) + 1
        );
        assert!(ended_panel.contains("1 task · 0 active"));
        assert!(ended_panel.contains("kept agent · cancelled"));
        assert!(!ended_panel.contains("thinking"));
        assert!(!ended_panel.contains("s stop"));
        assert!(!spinning(&ended_panel), "an ended agent has no spinner");
    }

    #[test]
    fn expanded_dock_raises_the_subagent_cap_and_appends_the_close_hint() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let tasks = (1..=7)
            .map(|index| {
                let mut task = workflow_task_for_agent_dashboard(
                    &format!("agent {index}"),
                    &format!("agent-{index}"),
                    orca_core::workflow_types::WorkflowAgentStatus::Running,
                );
                task.task_type = TaskType::Subagent;
                task.workflow_agents.clear();
                task.created_at_ms = index * 1_000;
                task.last_activity_at_ms = Some(index * 1_000);
                task
            })
            .collect::<Vec<_>>();

        let lines: Vec<String> = background_task_activity_lines(&tasks, &theme, 0, None, true, 100)
            .into_iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();

        assert_eq!(lines[0], " ◆ Tasks · 7 active · 0 need approval");
        assert!(lines.iter().any(|line| line.contains("agent 6")));
        assert!(
            !lines.iter().any(|line| line.contains("agent 7")),
            "cap is 6, not the full 7: {lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("+1 more")));
        assert_eq!(lines.last().unwrap(), " Shift+↑↓ select · Esc close");
    }

    #[test]
    fn the_tasks_dock_hint_lists_only_keys_that_do_something() {
        let theme = Theme::named(ThemeName::Dark);
        let mut agent = workflow_task_for_agent_dashboard(
            "review",
            "agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        agent.id = "agent".to_string();
        agent.task_type = TaskType::Subagent;
        agent.status = TaskStatus::Running;
        let mut approval = workflow_task_for_agent_dashboard(
            "deploy",
            "agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        approval.id = "deploy".to_string();
        approval.task_type = TaskType::MainSession;
        approval.status = TaskStatus::ApprovalRequired;
        approval.is_backgrounded = true;
        approval.pending_tool_call = Some(orca_core::task_types::PendingToolCallSummary {
            id: "deploy-call".to_string(),
            name: "edit".to_string(),
            action: orca_core::approval_types::ActionKind::Write,
            target: None,
            arguments: "{}".to_string(),
        });
        let hint = |tasks: &[BackgroundTaskSummary], selected: Option<&str>| {
            lines_text(&background_task_activity_lines(
                tasks, &theme, 0, selected, true, 100,
            ))
            .pop()
            .unwrap()
        };

        assert_eq!(hint(&[], None), " Esc close");
        assert_eq!(
            hint(&[approval.clone()], None),
            " Enter approve · Esc close"
        );
        assert_eq!(hint(&[agent.clone()], None), " Shift+↑↓ select · Esc close");
        assert_eq!(
            hint(&[agent.clone()], Some("agent")),
            " Shift+↑↓ select · Enter open · Esc close"
        );
        assert_eq!(
            hint(&[agent, approval.clone()], None),
            " Shift+↑↓ select · Enter approve · Esc close"
        );
        // During a running turn Enter leaves the approval for later.
        let running = background_task_activity_rows(
            &[approval],
            &theme,
            0,
            Default::default(),
            true,
            false,
            100,
        )
        .into_iter()
        .map(|(line, _)| line)
        .collect::<Vec<_>>();
        assert_eq!(lines_text(&running).pop().unwrap(), " Esc close");
    }

    #[test]
    fn slash_tasks_expands_the_dock_without_replacing_the_transcript() {
        let mut state = test_state();
        state.push_message(ChatMessage::User("并行做三件事".into()));
        state.tasks_dock_expanded = true;
        let frame = frame_string(&mut state, 100, 30);
        // Wide CJK glyphs leave their trailing cell untouched in the test
        // backend buffer, which `frame_string` reads back as a plain space
        // (see the established pattern at `" ›  跑 一 下 测 试"` above).
        assert!(
            frame.contains(" ›  并 行 做 三 件 事"),
            "transcript stays visible: {frame}"
        );
        assert_eq!(
            state.panel_mode,
            PanelMode::Conversation,
            "the panel must not swap"
        );
        assert!(frame.contains("◆ Tasks"), "{frame}");
        assert!(
            frame.contains("Esc"),
            "the dock advertises how to close: {frame}"
        );
    }

    /// End-to-end proof for the automatic reveal: a backgrounded MainSession
    /// task going into ApprovalRequired must become visible on its own,
    /// through the same path `apply_workflow_tasks_update` drives in
    /// production (not by setting `tasks_dock_expanded` directly), and the
    /// transcript already on screen must stay put.
    #[test]
    fn background_approval_reveal_renders_visibly_without_replacing_the_transcript() {
        let mut state = test_state();
        state.push_message(ChatMessage::User("kick off the deploy".into()));

        let mut approval = workflow_task_for_agent_dashboard(
            "deploy",
            "agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        approval.task_type = TaskType::MainSession;
        approval.status = TaskStatus::ApprovalRequired;
        approval.is_backgrounded = true;
        approval.pending_tool_call = Some(orca_core::task_types::PendingToolCallSummary {
            id: "approval-1".to_string(),
            name: "bash".to_string(),
            action: orca_core::approval_types::ActionKind::Read,
            target: None,
            arguments: "{}".to_string(),
        });

        state.apply_workflow_tasks_for_test(vec![approval]);
        assert!(
            state.tasks_dock_expanded,
            "the approval must expand the dock automatically"
        );
        assert_eq!(state.panel_mode, PanelMode::Conversation);

        let frame = frame_string(&mut state, 100, 30);
        assert!(
            frame.contains(" ›  kick off the deploy"),
            "the transcript is still visible: {frame}"
        );
        assert!(
            frame.contains("◆ Tasks · 0 active · 1 needs approval"),
            "the pending approval is visible in the dock header: {frame}"
        );
    }

    #[test]
    fn workflow_progress_label_summarizes_agents_and_phases() {
        let mut task = BackgroundTaskSummary {
            id: "task-1".to_string(),
            parent_task_id: None,
            task_type: TaskType::Workflow,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: "Audit".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some("audit".to_string()),
            workflow_run_id: Some("workflow-run-1".to_string()),
            phase_count: Some(3),
            workflow_progress: Some(orca_core::task_types::WorkflowTaskProgress {
                total_agents: 5,
                running_agents: 2,
                completed_agents: 2,
                failed_agents: 1,
                completed_phases: 1,
                running_phases: 1,
                failed_phases: 0,
            }),
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: None,
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        };

        assert_eq!(
            workflow_progress_label(&task),
            "agents 2/5, running 2, failed 1, phases 1/3"
        );
        task.workflow_progress = None;
        task.phase_count = Some(1);
        assert_eq!(workflow_progress_label(&task), "1 phase");
    }

    #[test]
    fn workflows_panel_renders_async_subagent_tasks() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-subagent".to_string(),
            parent_task_id: None,
            task_type: TaskType::Subagent,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: "inspect auth".to_string(),
            command: None,
            agent_type: Some("general".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: Some(
                "/repo/.orca/workflow-sessions/s1/workflow-runs/run-1/script.js".to_string(),
            ),
            workflow_launch_input: Some(orca_core::workflow_types::WorkflowInput {
                name: Some("audit".to_string()),
                args: Some(serde_json::json!({ "target": "src" })),
                ..Default::default()
            }),
            workflow_final_summary: Some("completed with fallback review".to_string()),
            workflow_failure_count: 1,
            usage: Some(orca_core::cost_types::UsageTotals {
                input_tokens: 120,
                output_tokens: 30,
                cache_tokens: 10,
                estimated_cost_usd: 0.0000252,
                service: Default::default(),
            }),
            subagent_current_activity: Some("bash: cargo test".to_string()),
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: Some(2),
            last_activity_at_ms: Some(1_500),
            continuation: Some(orca_core::task_types::TaskContinuationSummary {
                continuation_id: "01a01d98-e26a-7550-8844-2773e6caf5ea".to_string(),
                attempt_id: "01a01d98-e26a-7550-8844-2787b2ee2e07".to_string(),
                checkpoint_id: Some("01a01d98-e26a-7550-8844-2796abf430d1".to_string()),
                revision: 4,
                resumable: true,
                indeterminate: false,
            }),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 16))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("inspect auth"));
        assert!(rendered.contains("subagent"));
        assert!(rendered.contains("turn 2"));
        assert!(rendered.contains("150 tok"));
        assert!(rendered.contains("bash: cargo test"));
        assert!(rendered.contains("resumable"));
    }

    #[test]
    fn workflows_panel_renders_selected_workflow_agent_rows() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-workflow".to_string(),
            parent_task_id: None,
            task_type: TaskType::Workflow,
            status: TaskStatus::Completed,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: "Audit".to_string(),
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some("audit".to_string()),
            workflow_run_id: Some("workflow-run-1".to_string()),
            phase_count: Some(1),
            workflow_progress: None,
            workflow_phases: vec![orca_core::task_types::WorkflowPhaseTaskSummary {
                name: "scan".to_string(),
                status: orca_core::workflow_types::WorkflowRunStatus::Failed,
                agent_count: 1,
                error: Some("scan failed".to_string()),
                fallback: Some("value".to_string()),
            }],
            workflow_agents: vec![orca_core::task_types::WorkflowAgentTaskSummary {
                call_id: "agent-1".to_string(),
                call_path: "root:1".to_string(),
                team: Some("backend".to_string()),
                status: orca_core::workflow_types::WorkflowAgentStatus::Completed,
                attempt: 2,
                max_attempts: 2,
                previous_errors: vec!["first attempt failed".to_string()],
                error: None,
                transcript_path: Some("/tmp/agent-1.json".to_string()),
                started_at_ms: Some(1_000),
                completed_at_ms: Some(3_500),
                usage: Some(orca_core::cost_types::UsageTotals {
                    input_tokens: 120,
                    output_tokens: 30,
                    cache_tokens: 10,
                    estimated_cost_usd: 0.0000252,
                    service: Default::default(),
                }),
                continuation: None,
            }],
            workflow_script_path: Some(
                "/repo/.orca/workflow-sessions/s1/workflow-runs/run-1/script.js".to_string(),
            ),
            workflow_launch_input: Some(orca_core::workflow_types::WorkflowInput {
                name: Some("audit".to_string()),
                args: Some(serde_json::json!({ "target": "src" })),
                ..Default::default()
            }),
            workflow_final_summary: Some("completed with fallback review".to_string()),
            workflow_failure_count: 1,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: None,
            continuation: None,
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(2_000),
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(180, 30))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("root:1"));
        assert!(rendered.contains("team backend"));
        assert!(rendered.contains("scan"));
        assert!(rendered.contains("fallback value"));
        assert!(rendered.contains("scan failed"));
        assert!(rendered.contains("completed"));
        assert!(rendered.contains("attempt 2/2"));
        assert!(rendered.contains("retry errors 1"));
        assert!(rendered.contains("elapsed 2s"));
        assert!(rendered.contains("150 tok"));
        assert!(rendered.contains("$0.000025"));
        assert!(!rendered.contains("/tmp/agent-1.json"));
        assert!(rendered.contains("run workflow-run-1"));
        assert!(
            rendered
                .contains("script /repo/.orca/workflow-sessions/s1/workflow-runs/run-1/script.js")
        );
        assert!(rendered.contains("launch name=audit args={\"target\":\"src\"}"));
        assert!(rendered.contains("failures 1"));
        assert!(rendered.contains("final completed with fallback review"));
    }

    #[test]
    fn agents_panel_renders_all_workflow_agent_rows() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        state.replace_workflow_tasks_for_test(vec![
            workflow_task_for_agent_dashboard(
                "audit",
                "scan",
                orca_core::workflow_types::WorkflowAgentStatus::Running,
            ),
            workflow_task_for_agent_dashboard(
                "review",
                "review",
                orca_core::workflow_types::WorkflowAgentStatus::Completed,
            ),
        ]);
        state.select_next_agent();
        state.select_next_agent();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Tasks Workspace"));
        assert!(rendered.contains("audit"));
        assert!(rendered.contains("review"));
        assert!(rendered.contains("scan"));
        assert!(rendered.contains("team scan"));
        assert!(rendered.contains("team review"));
        assert!(rendered.contains("root:scan"));
        assert!(rendered.contains("root:review"));
        assert!(rendered.contains("running"));
        assert!(rendered.contains("completed"));
        assert!(rendered.contains("150 tok"));
    }

    #[test]
    fn agent_switcher_keeps_ordinary_subagent_in_bottom_dock() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let mut task = workflow_task_for_agent_dashboard(
            "inspect permission relay",
            "ordinary",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.task_type = TaskType::Subagent;
        task.workflow_agents.clear();
        task.subagent_turn = Some(4);
        task.subagent_current_activity = Some("bash: cargo test child_permission".to_string());
        state.replace_workflow_tasks_for_test(vec![task]);

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 18))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("inspect permission relay"));
        assert!(rendered.contains("Main [default]"));
        assert!(rendered.contains("turn 4"));
        assert!(rendered.contains("bash: cargo test child_permission"));
    }

    #[test]
    fn agent_workspace_renders_summary_focus_and_truthful_actions() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let mut parent = workflow_task_for_agent_dashboard(
            "main audit",
            "parent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        parent.task_type = TaskType::MainSession;
        parent.workflow_agents.clear();
        parent.id = "parent".to_string();
        parent.created_at_ms = 500;

        let mut running = workflow_task_for_agent_dashboard(
            "auth review",
            "auth",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        running.task_type = TaskType::Subagent;
        running.workflow_agents.clear();
        running.id = "auth-child".to_string();
        running.parent_task_id = Some("parent".to_string());
        running.created_at_ms = 1_000;
        running.started_at_ms = Some(current_time_ms().saturating_sub(8_000));
        running.subagent_turn = Some(4);
        running.subagent_current_activity = Some("bash: cargo test child_permission".to_string());
        running.subagent_activity_history = vec![
            orca_core::task_types::SubagentActivityEntry {
                occurred_at_ms: 1_001,
                activity: "read: src/auth.rs".to_string(),
                turn: Some(3),
            },
            orca_core::task_types::SubagentActivityEntry {
                occurred_at_ms: 1_002,
                activity: "bash: cargo test child_permission".to_string(),
                turn: Some(4),
            },
        ];
        running.usage = Some(orca_core::cost_types::UsageTotals {
            input_tokens: 120,
            output_tokens: 30,
            cache_tokens: 10,
            estimated_cost_usd: 0.0000252,
            service: Default::default(),
        });
        running.publication_revision = Some(9);
        running.continuation = Some(orca_core::task_types::TaskContinuationSummary {
            continuation_id: "continuation-auth".to_string(),
            attempt_id: "attempt-auth".to_string(),
            checkpoint_id: Some("checkpoint-auth".to_string()),
            revision: 3,
            resumable: true,
            indeterminate: false,
        });

        let mut approval = workflow_task_for_agent_dashboard(
            "sandbox review",
            "sandbox",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        approval.task_type = TaskType::Subagent;
        approval.workflow_agents.clear();
        approval.id = "sandbox-child".to_string();
        approval.created_at_ms = 2_000;
        approval.status = TaskStatus::ApprovalRequired;
        approval.subagent_current_activity = Some("permission: write /tmp/report".to_string());
        approval.publication_revision = Some(10);
        state.replace_workflow_tasks_for_test(vec![approval, running, parent]);

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Tasks Workspace"));
        assert!(rendered.contains("2 tasks"));
        assert!(rendered.contains("1 active"));
        assert!(rendered.contains("1 needs approval"));
        assert!(rendered.contains("auth review"));
        assert!(rendered.contains("sandbox review"));
        assert!(rendered.contains("Focus auth review"));
        assert!(rendered.contains("parent main audit"));
        assert!(rendered.contains("turn 4"));
        assert!(rendered.contains("150 tok"));
        assert!(rendered.contains("bash: cargo test child_permission"));
        assert!(rendered.contains("history read: src/auth.rs"));
        assert!(rendered.contains("resumable continuation-auth"));
        assert!(rendered.contains("Enter transcript"));
        assert!(rendered.contains("s stop"));
        assert!(rendered.contains("Esc close"));
    }

    #[test]
    fn workflow_owned_agent_focus_does_not_advertise_unsupported_controls() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        state.replace_workflow_tasks_for_test(vec![workflow_task_for_agent_dashboard(
            "security audit",
            "scan",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        )]);
        state.select_next_agent();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 18))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("workflow-owned · read only"));
        assert!(!rendered.contains("Enter transcript"));
        assert!(!rendered.contains("s stop"));
        assert!(rendered.contains("Esc close"));
    }

    #[test]
    fn agent_workspace_keeps_status_and_composer_visible_in_a_narrow_terminal() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let mut task = workflow_task_for_agent_dashboard(
            "permission-boundary-review-with-a-very-long-name",
            "narrow",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.task_type = TaskType::Subagent;
        task.workflow_agents.clear();
        task.subagent_current_activity =
            Some("bash: cargo test an_extremely_long_test_target_without_spaces".to_string());
        task.publication_revision = Some(3);
        state.replace_workflow_tasks_for_test(vec![task]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        // Height 14, not 12: the composer is now always 3 rows (top rule,
        // prompt, bottom rule) regardless of the textarea's own block, so the
        // workspace panel needs the same two extra rows it always effectively
        // rendered under to keep every hint line visible.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 14))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Tasks Workspace"));
        assert!(rendered.contains("auto-edit"));
        assert!(rendered.contains("Esc close"));
    }

    #[test]
    fn agent_workspace_renders_the_typed_safe_transcript_checkpoint() {
        use orca_runtime::surface::{
            DisplayText, NonEmptyText, SurfaceHistoryId, SurfaceTaskId, TaskRevision,
            TaskTranscriptItem, TaskTranscriptSnapshot, TaskTranscriptToolStatus,
        };

        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let mut task = workflow_task_for_agent_dashboard(
            "auth review",
            "auth",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.id = "auth-child".to_string();
        task.task_type = TaskType::Subagent;
        task.workflow_agents.clear();
        task.publication_revision = Some(9);
        state.replace_workflow_tasks_for_test(vec![task]);
        let request = crate::protocol::TaskTranscriptRequest {
            task_id: "auth-child".to_string(),
            expected_revision: 9,
        };
        state.begin_task_transcript_request(request.clone());
        state.update(TuiEvent::TaskTranscriptResult {
            request,
            result: crate::protocol::TaskTranscriptResult::Found(TaskTranscriptSnapshot {
                task_id: SurfaceTaskId::try_new("auth-child").unwrap(),
                task_revision: TaskRevision::try_new(9).unwrap(),
                checkpoint_revision: 12,
                turn: 4,
                usage: orca_core::budget::BudgetUsage {
                    turns: 4,
                    tool_calls: 1,
                    cost_usd_micros: 25,
                    wall_time_ms: 8_000,
                },
                complete: false,
                items: vec![
                    TaskTranscriptItem::User {
                        content: DisplayText::new("Review the permission boundary"),
                    },
                    TaskTranscriptItem::Assistant {
                        content: DisplayText::new("I found the actor-owned check"),
                    },
                    TaskTranscriptItem::ToolCall {
                        id: SurfaceHistoryId::try_new("tool-1").unwrap(),
                        name: NonEmptyText::try_new("bash").unwrap(),
                    },
                    TaskTranscriptItem::ToolResult {
                        id: SurfaceHistoryId::try_new("tool-1").unwrap(),
                        content: DisplayText::new("17 tests passed"),
                        status: TaskTranscriptToolStatus::Completed,
                    },
                ],
            }),
        });
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Agent Transcript"));
        assert!(rendered.contains("auth review"));
        assert!(rendered.contains("checkpoint 12"));
        assert!(rendered.contains("turn 4"));
        assert!(rendered.contains("live"));
        assert!(rendered.contains("Review the permission boundary"));
        assert!(rendered.contains("I found the actor-owned check"));
        assert!(rendered.contains("bash"));
        assert!(rendered.contains("17 tests passed"));
        assert!(rendered.contains("Esc back"));
    }

    #[test]
    fn a_child_running_on_this_process_shows_live_activity_not_a_promised_checkpoint() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Agents;
        let mut task = workflow_task_for_agent_dashboard(
            "auth review",
            "auth",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.id = "auth-child".to_string();
        task.task_type = TaskType::Subagent;
        task.status = TaskStatus::Running;
        task.subagent_child_thread_id = Some("child-thread".to_string());
        task.workflow_agents.clear();
        task.publication_revision = Some(9);
        state.replace_workflow_tasks_for_test(vec![task]);
        let request = crate::protocol::TaskTranscriptRequest {
            task_id: "auth-child".to_string(),
            expected_revision: 9,
        };
        state.begin_task_transcript_request(request.clone());
        state.update(TuiEvent::TaskTranscriptResult {
            request,
            result: crate::protocol::TaskTranscriptResult::unavailable("no checkpoint"),
        });

        let frame = frame_string(&mut state, 100, 20);
        assert!(frame.contains("Live activity"), "{frame}");
        assert!(!frame.contains("checkpoint"), "{frame}");
    }

    #[test]
    fn the_agents_panel_offers_a_conversation_only_when_one_would_open() {
        let theme = Theme::named(ThemeName::Dark);
        let mut child = workflow_task_for_agent_dashboard(
            "child",
            "agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        child.task_type = TaskType::Subagent;
        child.status = TaskStatus::Running;
        child.publication_revision = Some(3);
        child.subagent_child_thread_id = Some("child-thread".to_string());
        let hint = |task: &BackgroundTaskSummary, idle: bool| {
            let mut state = test_state();
            state.status = if idle {
                AppStatus::Idle
            } else {
                AppStatus::Running
            };
            let row = AgentWorkspaceRow::Subagent { task, parent: None };
            agent_workspace_action_hint(row, &theme, &state).to_string()
        };

        assert!(hint(&child, true).contains("Enter open conversation"));
        assert!(hint(&child, false).contains("Enter open conversation"));
        let mut finished = child.clone();
        finished.status = TaskStatus::Completed;
        assert!(hint(&finished, true).contains("Enter open conversation"));
        assert!(hint(&finished, false).contains("Enter open conversation"));
        finished.subagent_child_thread_id = None;
        assert!(hint(&finished, true).contains("Enter transcript"));
    }

    #[test]
    fn workflow_panel_labels_main_session_tasks() {
        let task = BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Completed,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        };

        assert_eq!(task_type_label(&task), "session");
        assert_eq!(task_detail_label(&task), "elapsed 3s");
    }

    #[test]
    fn workflow_panel_labels_backgrounded_main_session_tasks() {
        let task = BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Running,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        };

        assert!(task_detail_label(&task).starts_with("backgrounded • elapsed "));
    }

    #[test]
    fn workflow_panel_labels_backgrounded_approval_tool() {
        let task = BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::ApprovalRequired,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: Some("task_list".to_string()),
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        };

        assert_eq!(
            task_detail_label(&task),
            "waiting on task_list • backgrounded • elapsed 3s"
        );
    }

    #[test]
    fn workflows_panel_renders_selected_task_error_detail() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Failed,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: Some("model timed out".to_string()),
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("error"));
        assert!(rendered.contains("model timed out"));
    }

    #[test]
    fn workflows_panel_renders_selected_task_multiline_error_detail() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Failed,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: Some("first failure\nsecond failure\nthird failure\nfourth failure".to_string()),
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 14))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("error"));
        assert!(rendered.contains("first failure"));
        assert!(rendered.contains("second failure"));
        assert!(rendered.contains("third failure"));
        assert!(!rendered.contains("fourth failure"));
    }

    #[test]
    fn workflow_metadata_row_count_counts_bounded_task_detail_rows() {
        let task = BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Completed,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: Some("line one\nline two\nline three\nline four".to_string()),
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        };

        assert_eq!(workflow_metadata_row_count(&task), 3);
    }

    #[test]
    fn workflows_panel_renders_selected_task_result_detail() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Completed,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: Some(4_000),
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: Some("summary ready".to_string()),
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("result"));
        assert!(rendered.contains("summary ready"));
    }

    #[test]
    fn workflows_panel_renders_expanded_child_tasks_with_tree_indentation() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        let mut parent = workflow_task_for_agent_dashboard(
            "parent",
            "parent-agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        parent.name = Some("Parent task".to_string());
        parent.workflow_agents.clear();
        let mut child = workflow_task_for_agent_dashboard(
            "child",
            "child-agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        child.task_type = TaskType::Subagent;
        child.parent_task_id = Some(parent.id.clone());
        child.name = Some("Child task".to_string());
        child.workflow_agents.clear();
        state.replace_workflow_tasks_for_test(vec![parent, child]);

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 14))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw collapsed tree");
        let collapsed = format!("{:?}", terminal.backend().buffer());
        assert!(collapsed.contains("Parent task"));
        assert!(!collapsed.contains("Child task"));

        assert!(matches!(
            state.handle_workflow_tree_key(crossterm::event::KeyCode::Right),
            crate::workflow_panel::TaskTreeKeyResult::Handled
        ));
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw expanded tree");
        let expanded = format!("{:?}", terminal.backend().buffer());
        assert!(expanded.contains("v Parent task"));
        assert!(expanded.contains("  Child task"));
    }

    #[test]
    fn workflows_panel_renders_contextual_action_hints_for_selected_task() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Running,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Summarize architecture".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("↑↓ select"));
        assert!(rendered.contains("s stop"));
        assert!(rendered.contains("Esc close"));

        let mut completed_task = state.workflow_tasks()[0].clone();
        completed_task.status = TaskStatus::Completed;
        state.replace_workflow_tasks_for_test(vec![completed_task]);
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw terminal task");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("↑↓ select"));
        assert!(!rendered.contains("s stop"));
        assert!(rendered.contains("Esc close"));
    }

    #[test]
    fn workflows_panel_shows_transcript_hint_only_for_a_revisioned_child() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut child = workflow_task_for_agent_dashboard(
            "child",
            "child-agent",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        child.task_type = TaskType::Subagent;

        assert!(
            !workflow_panel_action_hint(Some(&child), &theme)
                .to_string()
                .contains("Enter transcript")
        );

        child.publication_revision = Some(7);
        assert!(
            workflow_panel_action_hint(Some(&child), &theme)
                .to_string()
                .contains("Enter transcript")
        );
    }

    #[test]
    fn workflows_panel_renders_foreground_action_hint_for_backgrounded_main_session() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-main".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::Running,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Long answer".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: None,
            pending_tool_call: None,
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(4_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("f foreground"));
    }

    #[test]
    fn workflows_panel_renders_approval_action_hint_for_selected_background_approval() {
        let mut state = test_state();
        state.panel_mode = PanelMode::Workflows;
        state.replace_workflow_tasks_for_test(vec![BackgroundTaskSummary {
            id: "task-approval".to_string(),
            parent_task_id: None,
            task_type: TaskType::MainSession,
            status: TaskStatus::ApprovalRequired,
            is_backgrounded: true,
            lifetime: TaskLifetime::Task,
            description: "Needs approval".to_string(),
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            command: None,
            agent_type: Some("main-session".to_string()),
            server: None,
            tool: Some("bash".to_string()),
            pending_tool_call: Some(orca_core::task_types::PendingToolCallSummary {
                id: "mock-tool-1".to_string(),
                name: "bash".to_string(),
                action: orca_core::approval_types::ActionKind::Write,
                target: Some("cargo test".to_string()),
                arguments: "{}".to_string(),
            }),
            name: None,
            workflow_run_id: None,
            phase_count: None,
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: Vec::new(),
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: Some(1_000),
            continuation: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }]);
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("Enter approve"));
        assert!(rendered.contains("s stop"));
    }

    fn dock_agent(id: &str, status: TaskStatus) -> BackgroundTaskSummary {
        let mut task = workflow_task_for_agent_dashboard(
            id,
            id,
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.id = id.to_string();
        task.task_type = TaskType::Subagent;
        task.status = status;
        task
    }

    fn dock_ids(rows: &[&BackgroundTaskSummary]) -> Vec<String> {
        rows.iter().map(|task| task.id.clone()).collect()
    }

    #[test]
    fn the_dock_keeps_an_agent_that_needs_approval_past_the_cap() {
        let cap = 4;
        let mut tasks: Vec<_> = (0..cap + 2)
            .map(|i| dock_agent(&format!("a{i}"), TaskStatus::Running))
            .collect();
        tasks[cap + 1].status = TaskStatus::ApprovalRequired;
        let visible: Vec<_> = tasks.iter().collect();
        let rows = super::dock_rows(&visible, Default::default(), cap);
        assert_eq!(rows.len(), cap);
        assert_eq!(dock_ids(&rows), ["a0", "a1", "a2", "a5"]);
    }

    #[test]
    fn the_dock_keeps_the_selected_agent_past_the_cap() {
        let cap = 4;
        let tasks: Vec<_> = (0..cap + 2)
            .map(|i| dock_agent(&format!("a{i}"), TaskStatus::Running))
            .collect();
        let visible: Vec<_> = tasks.iter().collect();
        let rows = super::dock_rows(
            &visible,
            crate::workflow_panel::AgentDockFocus {
                selected: Some("a5"),
                ..Default::default()
            },
            cap,
        );
        assert_eq!(rows.len(), cap);
        assert_eq!(dock_ids(&rows), ["a0", "a1", "a2", "a5"]);
    }

    #[test]
    fn the_dock_draws_every_agent_in_start_order_under_the_cap() {
        let cap = 4;
        let mut tasks: Vec<_> = (0..cap)
            .map(|i| dock_agent(&format!("a{i}"), TaskStatus::Running))
            .collect();
        tasks[cap - 1].status = TaskStatus::ApprovalRequired;
        let visible: Vec<_> = tasks.iter().collect();
        let rows = super::dock_rows(
            &visible,
            crate::workflow_panel::AgentDockFocus {
                selected: Some("a1"),
                ..Default::default()
            },
            cap,
        );
        assert_eq!(dock_ids(&rows), ["a0", "a1", "a2", "a3"]);
    }

    fn workflow_task_for_agent_dashboard(
        workflow_name: &str,
        call_suffix: &str,
        status: orca_core::workflow_types::WorkflowAgentStatus,
    ) -> BackgroundTaskSummary {
        BackgroundTaskSummary {
            id: format!("task-{workflow_name}"),
            parent_task_id: None,
            task_type: TaskType::Workflow,
            status: TaskStatus::Running,
            is_backgrounded: false,
            lifetime: TaskLifetime::Task,
            description: workflow_name.to_string(),
            command: None,
            agent_type: None,
            server: None,
            tool: None,
            pending_tool_call: None,
            name: Some(workflow_name.to_string()),
            workflow_run_id: Some(format!("run-{workflow_name}")),
            phase_count: Some(1),
            workflow_progress: None,
            workflow_phases: Vec::new(),
            workflow_agents: vec![orca_core::task_types::WorkflowAgentTaskSummary {
                call_id: format!("agent-{call_suffix}"),
                call_path: format!("root:{call_suffix}"),
                team: Some(call_suffix.to_string()),
                status,
                attempt: 1,
                max_attempts: 2,
                previous_errors: Vec::new(),
                error: None,
                transcript_path: None,
                started_at_ms: Some(1_000),
                completed_at_ms: Some(4_000),
                usage: Some(orca_core::cost_types::UsageTotals {
                    input_tokens: 120,
                    output_tokens: 30,
                    cache_tokens: 10,
                    estimated_cost_usd: 0.0000252,
                    service: Default::default(),
                }),
                continuation: None,
            }],
            workflow_script_path: None,
            workflow_launch_input: None,
            workflow_final_summary: None,
            workflow_failure_count: 0,
            usage: None,
            subagent_current_activity: None,
            subagent_activity_history: Vec::new(),
            subagent_child_thread_id: None,
            subagent_batch_id: None,
            subagent_batch_size: None,
            subagent_turn: None,
            last_activity_at_ms: None,
            continuation: None,
            created_at_ms: 1_000,
            sequence: 0,
            started_at_ms: Some(1_000),
            completed_at_ms: None,
            result: None,
            error: None,
            retry_count: 0,
            output_truncated: false,
            publication_revision: None,
        }
    }

    #[test]
    fn workflow_panel_labels_retry_and_truncated_output() {
        let mut task = workflow_task_for_agent_dashboard(
            "audit",
            "agent-1",
            orca_core::workflow_types::WorkflowAgentStatus::Running,
        );
        task.retry_count = 2;
        task.output_truncated = true;

        let detail = task_detail_label(&task);
        assert!(detail.contains("retried 2"));
        assert!(detail.contains("output truncated"));
    }

    #[test]
    fn composer_layout_counts_soft_wrapped_visual_lines() {
        let textarea = TextArea::from(vec!["alpha bravo charlie".to_string()]);
        let theme = Theme::named(ThemeName::Dark);

        let layout = composer_visual_layout(12, &textarea, &theme);
        assert_eq!(composer_input_height(&layout), 5);
    }

    #[test]
    fn composer_renders_two_rules_and_a_prompt_without_side_borders() {
        let mut state = test_state();
        let theme = Theme::named(ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 12))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let input = state.viewport.input_area.expect("composer area");
        assert_eq!(input.height, 3);
        let row = |y: u16| -> String {
            (0..input.width)
                .map(|x| buffer[(input.x + x, y)].symbol().to_string())
                .collect()
        };
        assert_eq!(row(input.y), "─".repeat(60));
        assert_eq!(row(input.y + 2), "─".repeat(60));
        assert!(row(input.y + 1).starts_with(" › "));
        assert!(!row(input.y + 1).contains('│'));
        assert!(!format!("{:?}", buffer).contains("Input"));
    }

    #[test]
    fn composer_click_target_accounts_for_prompt_and_top_rule() {
        let textarea = TextArea::from(["hello world"]);
        let area = Rect::new(0, 20, 60, 3);
        assert_eq!(composer_click_target(&textarea, area, 3, 21), Some((0, 0)));
        assert_eq!(composer_click_target(&textarea, area, 9, 21), Some((0, 6)));
        assert_eq!(composer_click_target(&textarea, area, 9, 20), None);
        assert_eq!(composer_click_target(&textarea, area, 1, 21), None);
    }

    #[test]
    fn composer_cursor_layout_tracks_ascii_and_cjk_display_columns() {
        let mut textarea = TextArea::from(["ab界c"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 3));

        let layout = textarea_visual_layout(&textarea, 20);

        assert_eq!(layout.cursor_visual_row, 0);
        assert_eq!(layout.cursor_display_col, 4);
        assert_eq!(layout.lines[0].to_string(), "ab界c");
    }

    #[test]
    fn composer_cursor_layout_tracks_combining_and_emoji_widths() {
        let mut textarea = TextArea::from(["e\u{301}🙂x"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 3));

        let layout = textarea_visual_layout(&textarea, 20);

        assert_eq!(
            layout.cursor_display_col,
            UnicodeWidthStr::width("e\u{301}🙂")
        );
    }

    #[test]
    fn composer_grapheme_layout_tracks_extended_emoji_widths() {
        for grapheme in ["👍🏽", "👨‍👩‍👧‍👦", "1️⃣"] {
            let text = format!("a{grapheme}b");
            let mut textarea = TextArea::from([text.as_str()]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Jump(
                0,
                (1 + grapheme.chars().count()) as u16,
            ));

            let layout = textarea_visual_layout(&textarea, 20);

            assert_eq!(layout.cursor_visual_row, 0, "{grapheme:?}");
            assert_eq!(
                layout.cursor_display_col,
                1 + UnicodeWidthStr::width(grapheme),
                "{grapheme:?}"
            );
            assert_eq!(layout.lines[0].to_string(), text, "{grapheme:?}");
        }
    }

    #[test]
    fn composer_internal_grapheme_cursor_uses_rendered_lead_column() {
        for grapheme in ["e\u{301}", "👍🏽", "1️⃣"] {
            let mut textarea = TextArea::from([grapheme]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Forward);

            let layout = textarea_visual_layout(&textarea, 20);

            assert_eq!(textarea.cursor(), (0, 1), "{grapheme:?}");
            assert_eq!(layout.cursor_visual_row, 0, "{grapheme:?}");
            assert_eq!(layout.cursor_display_col, 0, "{grapheme:?}");
        }
    }

    #[test]
    fn composer_internal_grapheme_keeps_intact_width_and_cursor_cell() {
        for (text, width, cursor_grapheme) in [("e\u{301}x", 2, "e\u{301}"), ("👍🏽x", 3, "👍🏽")]
        {
            let mut textarea = TextArea::from([text]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Forward);

            let layout = textarea_visual_layout(&textarea, width);
            let area = Rect::new(0, 0, width as u16, 1);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            ratatui::widgets::Widget::render(
                Paragraph::new(layout.lines.clone()),
                area,
                &mut buffer,
            );

            assert_eq!(layout.lines.len(), 1, "{text:?}");
            assert_eq!(layout.lines[0].to_string(), text, "{text:?}");
            assert_eq!(layout.lines[0].width(), width, "{text:?}");
            assert_eq!(layout.cursor_display_col, 0, "{text:?}");
            assert_eq!(buffer[(0, 0)].symbol(), cursor_grapheme, "{text:?}");
            assert!(
                buffer[(0, 0)]
                    .style()
                    .add_modifier
                    .contains(Modifier::REVERSED),
                "{text:?}"
            );
        }
    }

    #[test]
    fn composer_internal_grapheme_exact_width_uses_rendered_lead_cell() {
        for (grapheme, width) in [("e\u{301}", 1), ("👍🏽", 2), ("1️⃣", 2)] {
            let mut textarea = TextArea::from([grapheme]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Forward);

            let layout = textarea_visual_layout(&textarea, width);
            let inner = Rect::new(7, 9, width as u16, 1);

            assert_eq!(layout.lines.len(), 1, "{grapheme:?}");
            assert_eq!(layout.lines[0].to_string(), grapheme, "{grapheme:?}");
            assert_eq!(layout.lines[0].width(), width, "{grapheme:?}");
            assert_eq!(layout.lines[0].spans.len(), 1, "{grapheme:?}");
            assert_eq!(layout.lines[0].spans[0].content.as_ref(), grapheme);
            assert_eq!(layout.lines[0].spans[0].style, textarea.cursor_style());
            assert_eq!(layout.cursor_visual_row, 0, "{grapheme:?}");
            assert_eq!(layout.cursor_display_col, 0, "{grapheme:?}");
            assert_eq!(
                visible_textarea_cursor(&layout, inner),
                Some(Position::new(inner.x, inner.y)),
                "{grapheme:?}"
            );
        }
    }

    #[test]
    fn composer_click_on_internal_grapheme_cursor_cell_preserves_logical_index() {
        for grapheme in ["e\u{301}", "👍🏽", "1️⃣"] {
            let width = 4;
            let mut textarea = TextArea::from([grapheme]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Forward);
            let layout = textarea_visual_layout(&textarea, width);
            // `composer_click_target` always carves the prompt/rule chrome out of
            // `area`; pad the outer rect so the resulting inner rect keeps the
            // same width x 1 shape this test exercises, then click its origin.
            let area = Rect::new(10, 5, width as u16 + 3, 1 + 2);
            let inner = composer_inner(area);

            assert_eq!(layout.cursor_display_col, 0, "{grapheme:?}");
            assert_eq!(
                composer_click_target(&textarea, area, inner.x, inner.y),
                Some((0, 1)),
                "{grapheme:?}"
            );
        }
    }

    #[test]
    fn composer_grapheme_wrap_keeps_extended_emoji_clusters_intact() {
        for grapheme in ["👍🏽", "👨‍👩‍👧‍👦", "1️⃣"] {
            let text = grapheme.repeat(2);
            let mut textarea = TextArea::from([text.as_str()]);
            textarea.move_cursor(ratatui_textarea::CursorMove::Jump(
                0,
                grapheme.chars().count() as u16,
            ));

            let layout = textarea_visual_layout(&textarea, 2);

            assert_eq!(
                rendered_text(&layout.lines),
                [grapheme, grapheme],
                "{grapheme:?}"
            );
            assert_eq!(layout.cursor_visual_row, 1, "{grapheme:?}");
            assert_eq!(layout.cursor_display_col, 0, "{grapheme:?}");
        }
    }

    #[test]
    fn composer_grapheme_exact_width_end_uses_styled_synthetic_row() {
        for grapheme in ["👍🏽", "👨‍👩‍👧‍👦", "1️⃣"] {
            let mut textarea = TextArea::from([grapheme]);
            textarea.move_cursor(ratatui_textarea::CursorMove::End);

            let layout = textarea_visual_layout(&textarea, UnicodeWidthStr::width(grapheme));

            assert_eq!(layout.lines.len(), 2, "{grapheme:?}");
            assert_eq!(layout.lines[0].to_string(), grapheme, "{grapheme:?}");
            assert_eq!(layout.cursor_visual_row, 1, "{grapheme:?}");
            assert_eq!(layout.cursor_display_col, 0, "{grapheme:?}");
            assert_eq!(layout.lines[1].to_string(), " ", "{grapheme:?}");
            assert_eq!(
                layout.lines[1].spans[0].style,
                textarea.cursor_style(),
                "{grapheme:?}"
            );
        }
    }

    #[test]
    fn composer_combining_only_grapheme_keeps_cursor_and_click_target() {
        let text = "\u{301}";
        let mut textarea = TextArea::from([text]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);

        let layout = textarea_visual_layout(&textarea, 4);

        assert_eq!(textarea.cursor(), (0, 1));
        assert_eq!(layout.lines[0].to_string(), format!(" {text}"));
        assert_eq!(layout.cursor_visual_row, 0);
        assert_eq!(layout.cursor_display_col, 0);
        assert_eq!(
            layout.lines[0].spans.last().unwrap().style,
            textarea.cursor_style()
        );
        let area = Rect::new(0, 0, 4 + 3, 1 + 2);
        let inner = composer_inner(area);
        assert_eq!(
            composer_click_target(&textarea, area, inner.x, inner.y),
            Some((0, 1))
        );
    }

    #[test]
    fn composer_combining_only_grapheme_survives_buffer_render_with_cursor() {
        let text = "\u{301}";
        let mut textarea = TextArea::from([text]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);
        let layout = textarea_visual_layout(&textarea, 4);
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(area);

        ratatui::widgets::Widget::render(Paragraph::new(layout.lines), area, &mut buffer);

        assert_eq!(buffer[(0, 0)].symbol(), format!(" {text}"));
        assert!(
            buffer[(0, 0)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn composer_leading_combining_mark_attaches_without_losing_logical_start() {
        let text = "\u{301}a";
        let mut textarea = TextArea::from([text]);

        let start_layout = textarea_visual_layout(&textarea, 4);
        textarea.move_cursor(ratatui_textarea::CursorMove::Forward);
        let after_mark_layout = textarea_visual_layout(&textarea, 4);

        assert_eq!(start_layout.lines[0].to_string(), text);
        assert_eq!(start_layout.cursor_display_col, 0);
        assert_eq!(after_mark_layout.cursor_display_col, 0);
        let click_area = Rect::new(0, 0, 4 + 3, 1 + 2);
        let click_inner = composer_inner(click_area);
        assert_eq!(
            composer_click_target(&textarea, click_area, click_inner.x, click_inner.y),
            Some((0, 1))
        );
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(Paragraph::new(start_layout.lines), area, &mut buffer);
        assert_eq!(buffer[(0, 0)].symbol(), "a");
    }

    #[test]
    fn composer_zero_width_controls_preserve_source_order() {
        for text in [
            "a\u{200f}b",
            "a\u{200e}b",
            "a\u{200b}b",
            "a\u{2060}b",
            "\u{301}a",
        ] {
            let textarea = TextArea::from([text]);

            let layout = textarea_visual_layout(&textarea, 10);

            assert_eq!(layout.lines[0].to_string(), text, "{text:?}");
        }
    }

    #[test]
    fn composer_layout_tokenizes_each_logical_line_once() {
        let textarea = TextArea::from(["x".repeat(50_000)]);
        reset_textarea_grapheme_tokenization_count();

        let layout = textarea_visual_layout(&textarea, 10);

        assert!(layout.lines.len() > 1_000);
        assert_eq!(textarea_grapheme_tokenization_count(), 1);
    }

    #[test]
    fn composer_frame_reuses_the_height_layout_for_rendering() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::from(["x".repeat(500)]);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        reset_textarea_grapheme_tokenization_count();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        assert_eq!(textarea_grapheme_tokenization_count(), 1);
    }

    #[test]
    fn hardware_cursor_matches_idle_composer_software_cursor() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        textarea.insert_str("ab界");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        terminal
            .backend_mut()
            .assert_cursor_position(Position::new(7, 7));
        assert!(
            terminal.backend().buffer()[(7, 7)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn hardware_cursor_matches_wrapped_cjk_composer_software_cursor() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        textarea.insert_str("界界界界");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(8, 10)).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        terminal
            .backend_mut()
            .assert_cursor_position(Position::new(7, 7));
        assert!(
            terminal.backend().buffer()[(7, 7)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn main_composer_internal_grapheme_cursor_uses_rendered_lead_cell() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        for grapheme in ["1️⃣", "👍🏽", "e\u{301}"] {
            let mut state = test_state();
            let mut textarea =
                crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
            textarea.insert_str(grapheme);
            textarea.move_cursor(ratatui_textarea::CursorMove::Head);
            textarea.move_cursor(ratatui_textarea::CursorMove::Forward);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .unwrap();

            let cursor = Position::new(3, 7);
            assert_eq!(textarea.cursor(), (0, 1), "{grapheme:?}");
            assert_eq!(textarea.lines(), &[grapheme.to_string()], "{grapheme:?}");
            terminal.backend_mut().assert_cursor_position(cursor);
            let buffer = terminal.backend().buffer();
            assert!(
                buffer[cursor].modifier.contains(Modifier::REVERSED),
                "{grapheme:?}: {:?}",
                buffer[cursor]
            );
            assert!(
                buffer
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(grapheme),
                "{grapheme:?}"
            );
        }
    }

    #[test]
    fn unrenderable_wide_cursor_grapheme_hides_hardware_cursor() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let visible = TextArea::from(["a"]);
        let unrenderable = TextArea::from(["界"]);
        let (backend, events) = RecordingBackend::new(1, 1);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| {
                render_textarea_surface(frame, frame.area(), &visible, None, &theme, true);
            })
            .unwrap();
        assert_eq!(
            take_cursor_events(&events),
            [CursorEvent::Show, CursorEvent::Move(Position::new(0, 0))]
        );

        terminal
            .draw(|frame| {
                render_textarea_surface(frame, frame.area(), &unrenderable, None, &theme, true);
            })
            .unwrap();

        let cursor_events = take_cursor_events(&events);
        assert_eq!(cursor_events, [CursorEvent::Hide]);
        assert!(
            terminal
                .backend()
                .inner
                .buffer()
                .content()
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::REVERSED))
        );
    }

    #[test]
    fn exact_width_synthetic_row_completed_draw_uses_next_row_first_cell() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea = TextArea::from(["界"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(2, 2)).unwrap();

        terminal
            .draw(|frame| {
                render_textarea_surface(frame, frame.area(), &textarea, None, &theme, true);
            })
            .unwrap();

        let cursor = Position::new(0, 1);
        terminal.backend_mut().assert_cursor_position(cursor);
        let cursor_cell = &terminal.backend().buffer()[cursor];
        assert_eq!(cursor_cell.symbol(), " ");
        assert!(cursor_cell.modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn editable_conversation_states_expose_the_hardware_cursor() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);

        for status in [
            AppStatus::Idle,
            AppStatus::Running,
            AppStatus::Compacting,
            AppStatus::WaitingUserInput,
        ] {
            let mut state = test_state();
            state.status = status.clone();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .unwrap();

            terminal
                .backend_mut()
                .assert_cursor_position(Position::new(3, 7));
            assert!(
                terminal.backend().buffer()[(3, 7)]
                    .modifier
                    .contains(Modifier::REVERSED),
                "{status:?}"
            );
        }
    }

    #[test]
    fn composer_popups_keep_the_hardware_cursor() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);

        for popup in ["slash", "mention"] {
            let mut state = test_state();
            match popup {
                "slash" => {
                    state.slash_menu = Some(SlashMenu {
                        items: vec![SlashMenuItem {
                            command: "/help".to_string(),
                            description: "show help".to_string(),
                        }],
                        selected: 0,
                        sub_menu: None,
                    });
                }
                "mention" => {
                    state.mention.phase = Some(SearchPhase::Scanning);
                }
                _ => unreachable!(),
            }
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .unwrap();

            terminal
                .backend_mut()
                .assert_cursor_position(Position::new(3, 7));
        }
    }

    #[test]
    fn compact_tall_slash_menu_keeps_cursor_on_reversed_composer_cell() {
        let mut state = test_state();
        state.slash_menu = Some(SlashMenu {
            items: (0..12)
                .map(|index| SlashMenuItem {
                    command: format!("/command-{index:02}"),
                    description: format!("command {index}"),
                })
                .collect(),
            selected: 11,
            sub_menu: None,
        });
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 16)).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        let cursor = Position::new(3, 13);
        terminal.backend_mut().assert_cursor_position(cursor);
        let cursor_cell = &terminal.backend().buffer()[cursor];
        assert_eq!(cursor_cell.symbol(), " ");
        assert!(cursor_cell.modifier.contains(Modifier::REVERSED));
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Commands"));
        assert!(rendered.contains("/command-10"));
        assert!(rendered.contains("› /command-11"));
        assert!(!rendered.contains("/command-09"));
        assert!(rendered.contains("Enter to run · Tab to complete"));
    }

    #[test]
    fn compact_tall_mention_menu_keeps_cursor_on_reversed_composer_cell() {
        let mut state = test_state();
        state.mention.candidates = (0..12)
            .map(|index| {
                orca_runtime::mentions::MentionCandidate::from_file_match(
                    &orca_file_search::SearchMatch {
                        root: std::path::PathBuf::from("/workspace"),
                        path: format!("file-{index:02}.rs"),
                        kind: orca_file_search::MatchKind::File,
                        score: 1,
                        indices: Vec::new(),
                    },
                )
            })
            .collect();
        state.mention.selected = 11;
        state.mention.phase = Some(SearchPhase::Scanning);
        state.mention.progress.scanned_paths = 42;
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 16)).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        let cursor = Position::new(3, 13);
        terminal.backend_mut().assert_cursor_position(cursor);
        let cursor_cell = &terminal.backend().buffer()[cursor];
        assert_eq!(cursor_cell.symbol(), " ");
        assert!(cursor_cell.modifier.contains(Modifier::REVERSED));
        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Mentions"));
        assert!(rendered.contains("file-10.rs"));
        assert!(rendered.contains("› file-11.rs"));
        assert!(!rendered.contains("file-09.rs"));
        assert!(rendered.contains("Scanning… 42 paths"));
    }

    #[test]
    fn vim_modes_keep_the_hardware_cursor_on_the_software_cursor() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);

        for (mode, cursor_color) in [
            (crate::vim::VimMode::Insert, theme.border),
            (crate::vim::VimMode::Normal, theme.warning),
            (crate::vim::VimMode::Visual, theme.approval),
        ] {
            let mut state = test_state();
            let mut vim = crate::vim::VimState::new(true);
            vim.mode = mode;
            let textarea = crate::composer_textarea::make_textarea(&vim, &theme);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .unwrap();

            terminal
                .backend_mut()
                .assert_cursor_position(Position::new(3, 7));
            let cursor_cell = &terminal.backend().buffer()[(3, 7)];
            let cursor_style = cursor_cell.style();
            assert_eq!(cursor_style.fg, Some(cursor_color), "{mode:?}");
            assert_eq!(cursor_style.bg, Some(Color::Reset), "{mode:?}");
            assert_eq!(cursor_style.underline_color, Some(Color::Reset), "{mode:?}");
            assert_eq!(cursor_style.add_modifier, Modifier::REVERSED, "{mode:?}");
            assert_eq!(cursor_style.sub_modifier, Modifier::empty(), "{mode:?}");
        }
    }

    fn assert_hidden_frame_does_not_move_composer_cursor(mut configure: impl FnMut(&mut AppState)) {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let (backend, events) = RecordingBackend::new(40, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut state = test_state();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let editable_events = take_cursor_events(&events);
        assert!(editable_events.contains(&CursorEvent::Show));
        assert!(
            editable_events
                .iter()
                .any(|event| matches!(event, CursorEvent::Move(_))),
            "{editable_events:?}"
        );

        configure(&mut state);
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let hidden_events = take_cursor_events(&events);

        assert!(
            hidden_events.contains(&CursorEvent::Hide),
            "{hidden_events:?}"
        );
        assert!(
            !hidden_events
                .iter()
                .any(|event| matches!(event, CursorEvent::Move(_))),
            "{hidden_events:?}"
        );
    }

    #[test]
    fn waiting_approval_frame_hides_the_hardware_cursor_without_moving_it() {
        assert_hidden_frame_does_not_move_composer_cursor(|state| {
            state.update(TuiEvent::ApprovalNeeded {
                key: interaction_key(TuiInteractionKind::Approval, "approval-1"),
                tool: "web_search".to_string(),
                target: Some("query".to_string()),
                preview: None,
            });
        });
    }

    #[test]
    fn session_picker_frame_hides_the_hardware_cursor_without_moving_it() {
        assert_hidden_frame_does_not_move_composer_cursor(|state| {
            state.status = AppStatus::SessionPicker;
        });
    }

    #[test]
    fn shortcuts_frame_hides_the_hardware_cursor_without_moving_it() {
        assert_hidden_frame_does_not_move_composer_cursor(|state| {
            state.show_shortcuts = true;
        });
    }

    #[test]
    fn the_api_key_field_has_the_rounded_border_every_panel_has() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 1;
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = crate::composer_textarea::make_setup_textarea(&theme);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(rendered.contains("API Key"), "{rendered}");
        for corner in ["┌", "┐", "└", "┘"] {
            assert!(!rendered.contains(corner), "square corner {corner}");
        }
    }

    #[test]
    fn setup_cursor_uses_masked_api_key_cell() {
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 1;
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea = crate::composer_textarea::make_setup_textarea(&theme);
        textarea.insert_str("密钥abc");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 20)).unwrap();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();

        // x=13: one border cell plus one padding cell in from the popup's
        // left edge (`panel_block`'s interior padding, I2), then the
        // textarea's own inset up to the masked cursor cell.
        let cursor = Position::new(13, 13);
        terminal.backend_mut().assert_cursor_position(cursor);
        let buffer = terminal.backend().buffer();
        let rendered = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(!rendered.contains("密钥abc"));
        assert!(!rendered.contains("密钥"));
        assert!(!rendered.contains('密'));
        assert!(!rendered.contains('钥'));
        assert!(!rendered.contains("abc"));
        assert!(rendered.contains("*****"));
        assert_eq!(buffer[cursor].symbol(), " ");
        assert!(buffer[cursor].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn setup_cursor_events_match_the_active_setup_step() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea = crate::composer_textarea::make_setup_textarea(&theme);
        textarea.insert_str("密钥abc");

        for setup_step in [0, 1, 2] {
            let mut state = test_state();
            state.status = AppStatus::Setup;
            state.setup_step = setup_step;
            let (backend, events) = RecordingBackend::new(70, 20);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();

            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .unwrap();

            let cursor_events = take_cursor_events(&events);
            let moves = cursor_events
                .iter()
                .filter(|event| matches!(event, CursorEvent::Move(_)))
                .copied()
                .collect::<Vec<_>>();
            if setup_step == 1 {
                assert_eq!(
                    cursor_events
                        .iter()
                        .filter(|event| **event == CursorEvent::Show)
                        .count(),
                    1,
                    "{cursor_events:?}"
                );
                assert_eq!(
                    cursor_events
                        .iter()
                        .filter(|event| **event == CursorEvent::Hide)
                        .count(),
                    0,
                    "{cursor_events:?}"
                );
                // x=13: `panel_block`'s border-plus-padding inset (I2); see
                // `setup_cursor_uses_masked_api_key_cell`.
                assert_eq!(
                    moves,
                    [CursorEvent::Move(Position::new(13, 13))],
                    "{cursor_events:?}"
                );
                let rendered = terminal
                    .backend()
                    .inner
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(!rendered.contains("密钥abc"));
                assert!(!rendered.contains("密钥"));
                assert!(!rendered.contains('密'));
                assert!(!rendered.contains('钥'));
                assert!(!rendered.contains("abc"));
                assert!(rendered.contains("*****"));
            } else {
                assert_eq!(
                    cursor_events
                        .iter()
                        .filter(|event| **event == CursorEvent::Hide)
                        .count(),
                    1,
                    "{cursor_events:?}"
                );
                assert_eq!(
                    cursor_events
                        .iter()
                        .filter(|event| **event == CursorEvent::Show)
                        .count(),
                    0,
                    "{cursor_events:?}"
                );
                assert!(moves.is_empty(), "{cursor_events:?}");
            }
        }
    }

    #[test]
    fn welcome_step_renders_three_selectable_actions_with_focus_marker() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let mut state = test_state();
        state.status = AppStatus::Setup;
        state.setup_step = 0;
        state.setup_selection = crate::setup_actions::SETUP_EXIT_SELECTION;

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24)).expect("backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");

        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        // All three actions are visible as selectable rows.
        assert!(rendered.contains("Trust workspace"), "{rendered}");
        assert!(rendered.contains("Continue untrusted"), "{rendered}");
        assert!(rendered.contains("E  Exit"), "{rendered}");
        // The focus caret marks the currently selected row (Exit here).
        assert!(rendered.contains("› E  Exit"), "{rendered}");
    }

    #[test]
    fn composer_cursor_hides_and_restores_across_consecutive_frames() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let (backend, events) = RecordingBackend::new(40, 10);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut state = test_state();

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let first_idle_events = take_cursor_events(&events);
        assert_eq!(
            first_idle_events
                .iter()
                .filter(|event| **event == CursorEvent::Show)
                .count(),
            1,
            "{first_idle_events:?}"
        );
        assert_eq!(
            first_idle_events
                .iter()
                .filter(|event| **event == CursorEvent::Hide)
                .count(),
            0,
            "{first_idle_events:?}"
        );
        assert_eq!(
            first_idle_events
                .iter()
                .filter(|event| matches!(event, CursorEvent::Move(_)))
                .copied()
                .collect::<Vec<_>>(),
            [CursorEvent::Move(Position::new(3, 7))],
            "{first_idle_events:?}"
        );

        state.status = AppStatus::WaitingApproval;
        // `input_region` routes into the inline `Approval` slot only when a
        // dialog backs the status (matching `Interaction`'s
        // `user_input_dialog.is_some()` gate); without one it now falls
        // through to `Composer`, which would show the hardware cursor again
        // and defeat this test's purpose.
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: None,
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("bash", None),
            diff: None,
            diff_scroll: 0,
        });
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let waiting_events = take_cursor_events(&events);
        assert_eq!(
            waiting_events
                .iter()
                .filter(|event| **event == CursorEvent::Hide)
                .count(),
            1,
            "{waiting_events:?}"
        );
        assert_eq!(
            waiting_events
                .iter()
                .filter(|event| **event == CursorEvent::Show)
                .count(),
            0,
            "{waiting_events:?}"
        );
        assert!(
            !waiting_events
                .iter()
                .any(|event| matches!(event, CursorEvent::Move(_))),
            "{waiting_events:?}"
        );

        state.status = AppStatus::Idle;
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .unwrap();
        let second_idle_events = take_cursor_events(&events);
        assert_eq!(
            second_idle_events
                .iter()
                .filter(|event| **event == CursorEvent::Show)
                .count(),
            1,
            "{second_idle_events:?}"
        );
        assert_eq!(
            second_idle_events
                .iter()
                .filter(|event| **event == CursorEvent::Hide)
                .count(),
            0,
            "{second_idle_events:?}"
        );
        assert_eq!(
            second_idle_events
                .iter()
                .filter(|event| matches!(event, CursorEvent::Move(_)))
                .copied()
                .collect::<Vec<_>>(),
            [CursorEvent::Move(Position::new(3, 7))],
            "{second_idle_events:?}"
        );
    }

    #[test]
    fn composer_combining_trailing_mark_keeps_cursor_and_click_target() {
        let text = "a \u{301}";
        let mut textarea = TextArea::from([text]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);

        let layout = textarea_visual_layout(&textarea, 10);

        assert_eq!(textarea.cursor(), (0, 3));
        assert_eq!(layout.lines[0].to_string(), format!("{text} "));
        assert_eq!(layout.cursor_visual_row, 0);
        assert_eq!(layout.cursor_display_col, UnicodeWidthStr::width(text));
        assert_eq!(
            layout.lines[0].spans.last().unwrap().style,
            textarea.cursor_style()
        );
        let click_area = Rect::new(0, 0, 10 + 3, 1 + 2);
        let click_inner = composer_inner(click_area);
        assert_eq!(
            composer_click_target(&textarea, click_area, click_inner.x + 2, click_inner.y),
            Some((0, 3))
        );
        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(Paragraph::new(layout.lines), area, &mut buffer);
        assert_eq!(buffer[(1, 0)].symbol(), " \u{301}");
        assert_eq!(buffer[(2, 0)].symbol(), " ");
    }

    #[test]
    fn empty_composer_cursor_starts_at_origin_before_placeholder() {
        let mut textarea = TextArea::default();
        textarea.set_placeholder_text("hint");

        let layout = textarea_visual_layout(&textarea, 20);

        assert_eq!(layout.cursor_visual_row, 0);
        assert_eq!(layout.cursor_display_col, 0);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(layout.lines[0].spans[0].content.as_ref(), " ");
        assert_eq!(layout.lines[0].spans[0].style, textarea.cursor_style());
        assert_eq!(layout.lines[0].to_string(), " hint");
    }

    #[test]
    fn composer_cursor_at_word_wrap_boundary_uses_next_visual_row() {
        let mut textarea = TextArea::from(["alpha bravo"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 6));

        let layout = textarea_visual_layout(&textarea, 6);

        assert_eq!(layout.cursor_visual_row, 1);
        assert_eq!(layout.cursor_display_col, 0);
    }

    #[test]
    fn exact_width_line_end_creates_a_synthetic_cursor_row() {
        let mut textarea = TextArea::from(["abcdef"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);

        let layout = textarea_visual_layout(&textarea, 6);

        assert_eq!(layout.lines.len(), 2);
        assert_eq!(layout.cursor_visual_row, 1);
        assert_eq!(layout.cursor_display_col, 0);
        assert_eq!(layout.lines[0].to_string(), "abcdef");
        assert_eq!(layout.lines[1].to_string(), " ");
        assert_eq!(layout.lines[1].spans[0].style, textarea.cursor_style());
    }

    #[test]
    fn zero_width_layout_does_not_create_a_synthetic_cursor_row() {
        let mut textarea = TextArea::from(["abcdef"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);

        let layout = textarea_visual_layout(&textarea, 0);

        assert_eq!(layout.lines.len(), 1);
    }

    #[test]
    fn hard_wrapped_token_cursor_uses_display_width_within_chunk() {
        let mut textarea = TextArea::from(["界界界"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 2));

        let layout = textarea_visual_layout(&textarea, 4);

        assert_eq!(layout.cursor_visual_row, 1);
        assert_eq!(layout.cursor_display_col, 0);
    }

    #[test]
    fn visible_composer_cursor_includes_origin_border_and_scroll() {
        let mut textarea = TextArea::from(["one", "two", "three", "four"]);
        textarea.set_block(Block::default().borders(Borders::ALL));
        textarea.move_cursor(ratatui_textarea::CursorMove::Bottom);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);
        let area = Rect::new(10, 5, 12, 4);
        let inner = textarea.block().unwrap().inner(area);
        let layout = textarea_visual_layout(&textarea, inner.width as usize);

        assert_eq!(
            visible_textarea_cursor(&layout, inner),
            Some(ratatui::layout::Position::new(inner.x + 4, inner.y + 1))
        );
    }

    #[test]
    fn masked_setup_layout_uses_mask_width_and_never_renders_secret() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut textarea = crate::composer_textarea::make_setup_textarea(&theme);
        textarea.insert_str("密钥abc");

        let layout = textarea_visual_layout(&textarea, 20);
        let rendered = layout.lines.iter().map(Line::to_string).collect::<String>();

        assert!(!rendered.contains("密钥abc"));
        assert!(rendered.contains("*****"));
        assert_eq!(layout.cursor_display_col, 5);
    }

    #[test]
    fn masked_narrow_layout_wraps_by_mask_and_preserves_logical_selection() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let secret = "密钥abc";
        let mut textarea = crate::composer_textarea::make_setup_textarea(&theme);
        textarea.insert_str(secret);
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 1));
        textarea.start_selection();
        textarea.move_cursor(ratatui_textarea::CursorMove::End);

        let layout = textarea_visual_layout(&textarea, 2);

        assert_eq!(rendered_text(&layout.lines), ["**", "**", "* "]);
        assert_eq!(layout.cursor_visual_row, 2);
        assert_eq!(layout.cursor_display_col, 1);
        assert_eq!(
            layout.lines[2].spans.last().unwrap().style,
            textarea.cursor_style()
        );
        let selection_style = theme.selection_style();
        let selected_chars = layout
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style == selection_style)
            .map(|span| span.content.chars().filter(|ch| *ch == '*').count())
            .sum::<usize>();
        assert_eq!(selected_chars, 4);
        for span in layout.lines.iter().flat_map(|line| &line.spans) {
            assert!(
                span.content.chars().all(|ch| ch == '*' || ch == ' '),
                "secret fragment leaked in span {:?}",
                span.content
            );
        }
    }

    #[test]
    fn monochrome_composer_selection_reverses_completed_buffer_cells() {
        let theme = monochrome_theme();
        let mut textarea = TextArea::from(["abc"]);
        textarea.set_cursor_style(Style::default());
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 0));
        textarea.start_selection();
        textarea.move_cursor(ratatui_textarea::CursorMove::Jump(0, 2));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(6, 1)).expect("test backend");

        terminal
            .draw(|frame| {
                render_textarea_surface(frame, frame.area(), &textarea, None, &theme, false);
            })
            .expect("draw");

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "a");
        assert!(buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(2, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn composer_click_maps_masked_and_cjk_display_cells() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut masked = crate::composer_textarea::make_setup_textarea(&theme);
        masked.insert_str("密钥abc");
        // `composer_click_target` now derives its hit-test rect from
        // `composer_inner` alone, independent of the textarea's own (setup-only)
        // block; the old ALL-borders block turned a 4x5 outer area into a 2x3
        // inner one, so pad a fresh outer area to make `composer_inner` yield
        // that same 2x3 shape the masked field wrapped into before.
        let area = Rect::new(10, 5, 2 + 3, 3 + 2);
        let inner = composer_inner(area);
        assert_eq!(
            composer_click_target(&masked, area, inner.x + 1, inner.y + 1),
            Some((0, 3))
        );

        let cjk = TextArea::from(["界a"]);
        let area = Rect::new(0, 0, 6 + 3, 1 + 2);
        let inner = composer_inner(area);
        assert_eq!(
            composer_click_target(&cjk, area, inner.x + 1, inner.y),
            Some((0, 0))
        );
        assert_eq!(
            composer_click_target(&cjk, area, inner.x + 2, inner.y),
            Some((0, 1))
        );
    }

    #[test]
    fn composer_click_maps_extended_grapheme_cells_and_wrapped_boundaries() {
        for grapheme in ["👍🏽", "👨‍👩‍👧‍👦", "1️⃣"] {
            let text = format!("{grapheme}x");
            let textarea = TextArea::from([text.as_str()]);
            let area = Rect::new(0, 0, 6 + 3, 1 + 2);
            let inner = composer_inner(area);
            assert_eq!(
                composer_click_target(&textarea, area, inner.x + 1, inner.y),
                Some((0, 0)),
                "{grapheme:?}"
            );
            assert_eq!(
                composer_click_target(&textarea, area, inner.x + 2, inner.y),
                Some((0, grapheme.chars().count() as u16)),
                "{grapheme:?}"
            );

            let wrapped_text = grapheme.repeat(2);
            let wrapped = TextArea::from([wrapped_text.as_str()]);
            let wrapped_area = Rect::new(0, 0, 2 + 3, 2 + 2);
            let wrapped_inner = composer_inner(wrapped_area);
            assert_eq!(
                composer_click_target(&wrapped, wrapped_area, wrapped_inner.x, wrapped_inner.y + 1),
                Some((0, grapheme.chars().count() as u16)),
                "{grapheme:?}"
            );
        }
    }

    #[test]
    fn composer_click_maps_word_wrap_and_synthetic_cursor_rows() {
        let area = Rect::new(0, 0, 6 + 3, 2 + 2);
        let inner = composer_inner(area);

        let wrapped = TextArea::from(["alpha bravo"]);
        assert_eq!(
            composer_click_target(&wrapped, area, inner.x, inner.y + 1),
            Some((0, 6))
        );

        let mut exact = TextArea::from(["abcdef"]);
        exact.move_cursor(ratatui_textarea::CursorMove::End);
        assert_eq!(
            composer_click_target(&exact, area, inner.x, inner.y + 1),
            Some((0, 6))
        );
    }

    #[test]
    fn hardware_cursor_rejects_empty_and_non_left_aligned_surfaces() {
        let textarea = TextArea::default();
        let layout = textarea_visual_layout(&textarea, 10);
        assert_eq!(visible_textarea_cursor(&layout, Rect::ZERO), None);

        let mut centered = TextArea::default();
        centered.set_alignment(ratatui::layout::HorizontalAlignment::Center);
        let layout = textarea_visual_layout(&centered, 10);
        assert_eq!(
            visible_textarea_cursor(&layout, Rect::new(3, 4, 10, 1)),
            None
        );

        let mut layout = textarea_visual_layout(&TextArea::from(["abc"]), 10);
        layout.cursor_display_col = 10;
        assert_eq!(
            visible_textarea_cursor(&layout, Rect::new(3, 4, 10, 1)),
            None
        );

        layout.cursor_display_col = 2;
        assert_eq!(
            visible_textarea_cursor(&layout, Rect::new(u16::MAX - 1, 4, 10, 1)),
            None
        );

        layout.cursor_visual_row = layout.lines.len();
        assert_eq!(
            visible_textarea_cursor(&layout, Rect::new(3, 4, 10, 1)),
            None
        );
    }

    #[test]
    fn hardware_cursor_includes_nonzero_origin_without_block() {
        let mut textarea = TextArea::from(["abc"]);
        textarea.move_cursor(ratatui_textarea::CursorMove::End);
        let layout = textarea_visual_layout(&textarea, 10);

        assert_eq!(layout.lines[0].to_string(), "abc ");
        assert_eq!(
            visible_textarea_cursor(&layout, Rect::new(7, 9, 10, 1)),
            Some(ratatui::layout::Position::new(10, 9))
        );
    }

    #[test]
    fn composer_render_soft_wraps_long_pasted_lines() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::from(vec!["alpha bravo charlie".to_string()]);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 8))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(rendered.contains("alpha"));
        assert!(rendered.contains("bravo"));
        assert!(rendered.contains("charlie"));
    }

    #[test]
    fn composer_cursor_at_wrap_boundary_belongs_to_next_visual_line() {
        let mut textarea = TextArea::default();
        for ch in "alpha bravo".chars() {
            textarea.insert_char(ch);
        }
        for _ in 0.."bravo".chars().count() {
            textarea.move_cursor(ratatui_textarea::CursorMove::Back);
        }

        let layout = textarea_visual_layout(&textarea, 6);

        assert_eq!(layout.cursor_visual_row, 1);
    }

    /// Wrapped height the scroll math sees for `text` at `width` — the same
    /// `Paragraph::line_count` call `render_live_messages` uses.
    fn measured_rows(text: &str, width: u16) -> usize {
        Paragraph::new(Line::from(text))
            .wrap(Wrap { trim: false })
            .line_count(width)
    }

    #[test]
    fn line_count_matches_ratatui_word_wrap() {
        assert_eq!(measured_rows("alpha bravo charlie", 10), 3);
    }

    #[test]
    fn line_count_hard_wraps_long_tokens() {
        assert_eq!(measured_rows("abcdefghijkl", 5), 3);
    }

    #[test]
    fn line_count_keeps_hyphenated_tokens_whole() {
        // ratatui breaks only on whitespace, so "bb-cc-dd" is one 8-wide token that
        // wraps as a unit after "aa": "aa" / "bb-cc-" / "dd" = 3 rows. A measure that
        // also broke on '-' would pack tighter and undercount to 2, under-scrolling the
        // newest content out of view.
        assert_eq!(measured_rows("aa bb-cc-dd", 6), 3);
    }

    #[test]
    fn complete_assistant_line_advances_only_the_tail_message_revision() {
        let mut state = test_state();
        state.push_message(ChatMessage::User("prompt".to_string()));
        state.update(TuiEvent::MessageDelta("alpha bravo charlie\n".to_string()));
        let before = state.transcript.message_revisions.clone();

        state.update(TuiEvent::MessageDelta(" delta".to_string()));

        assert_eq!(state.transcript.message_revisions[0], before[0]);
        assert_eq!(state.transcript.message_revisions[1], before[1]);

        state.update(TuiEvent::MessageDelta("\n".to_string()));

        assert_eq!(state.transcript.message_revisions[0], before[0]);
        assert_ne!(state.transcript.message_revisions[1], before[1]);
    }

    #[test]
    fn streaming_newline_gate_hides_partial_source_until_completion_frame() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16))
            .expect("test backend");

        state.update(TuiEvent::MessageDelta(
            "visible line\nhidden half".to_string(),
        ));
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("streaming draw");
        let streaming = format!("{:?}", terminal.backend().buffer());
        assert!(streaming.contains("visible line"));
        assert!(!streaming.contains("hidden half"));

        state.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("completed draw");
        let completed = format!("{:?}", terminal.backend().buffer());
        assert!(completed.contains("visible line"));
        assert!(completed.contains("hidden half"));

        // No trailing blank of its own: a lone `Assistant` message no longer
        // self-appends spacing (that's `leading_blank`'s job for whatever
        // message follows), so nothing follows here and nothing is blank.
        let lines = build_lines_for_messages(&state.transcript.messages, &theme, 80, 0, false);
        assert_eq!(
            lines
                .iter()
                .rev()
                .take_while(|line| line.to_string().is_empty())
                .count(),
            0
        );
    }

    #[test]
    fn streaming_table_holdback_reveals_the_whole_table_at_one_boundary() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16))
            .expect("test backend");

        for delta in ["| Name | Value |\n", "|---|---|\n", "| A | 1 |\n"] {
            state.update(TuiEvent::MessageDelta(delta.to_string()));
            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("held table draw");
            let held = format!("{:?}", terminal.backend().buffer());
            assert!(!held.contains("Name"));
            assert!(!held.contains("Value"));
            assert!(!held.contains(" A "));
        }

        state.update(TuiEvent::MessageDelta("\n".to_string()));
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("released table draw");
        let released = format!("{:?}", terminal.backend().buffer());
        assert!(released.contains("Name"));
        assert!(released.contains("Value"));
        assert!(released.contains("A"));

        let mut completed = test_state();
        completed.update(TuiEvent::MessageDelta(
            "| Name | Value |\n|---|---|\n| B | 2 |\n".to_string(),
        ));
        completed.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });
        terminal
            .draw(|frame| render(frame, &mut completed, &textarea, &theme))
            .expect("completed table draw");
        let completed_frame = format!("{:?}", terminal.backend().buffer());
        assert!(completed_frame.contains("Name"));
        assert!(completed_frame.contains("Value"));
        assert!(completed_frame.contains("B"));
    }

    #[test]
    fn streaming_auto_follow_tracks_checkpoints_without_showing_partial_tail() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 16))
            .expect("test backend");

        for index in 0..100 {
            state.update(TuiEvent::MessageDelta(format!("block {index:03}\n\n")));
        }
        state.update(TuiEvent::MessageDelta("HIDDEN_PARTIAL_TAIL".to_string()));
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("streaming checkpoints draw");
        let streaming = format!("{:?}", terminal.backend().buffer());
        assert!(streaming.contains("block 099"));
        assert!(!streaming.contains("HIDDEN_PARTIAL_TAIL"));
        assert!(state.viewport.auto_scroll);

        state.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("completed checkpoints draw");
        let completed = format!("{:?}", terminal.backend().buffer());
        assert!(completed.contains("HIDDEN_PARTIAL_TAIL"));
        assert!(state.viewport.auto_scroll);
    }

    #[test]
    fn completed_turn_keeps_tail_marker_visible_after_large_diff() {
        let mut state = test_state();
        state.transcript.messages.push(ChatMessage::User(
            "生成一份长报告，并在最后输出固定尾部标记。".to_string(),
        ));
        let diff = (0..96)
            .map(|index| {
                format!(
                    "+     .summary-card-{index:02} {{ grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); margin-bottom: 30px; border-radius: 12px; }}"
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        state.transcript.messages.push(ChatMessage::ToolCall {
            id: "tool-write".to_string(),
            name: "write_file".to_string(),
            target: Some("stock_report_20260702.html".to_string()),
            status: "completed".to_string(),
            output: Some("wrote report".to_string()),
            diff: Some(diff),
            kind: Some("success".to_string()),
            expanded: false,
        });
        let mut answer = String::new();
        answer.push_str("HTML 报告已生成：`/tmp/stock_report_20260702.html`\n\n");
        answer.push_str("📊 7月2日早市速览\n");
        for index in 1..=32 {
            answer.push_str(&format!(
                "• 第 {index:02} 条：板块分化剧烈，资金偏好在高股息、防御资产与成长题材之间快速切换，需要关注成交量、波动率和风险偏好变化。\n"
            ));
        }
        answer.push_str("EXACT_TAIL_VISIBLE_20260702");
        state
            .transcript
            .messages
            .push(ChatMessage::Assistant(answer));
        state.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");

        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let rendered = format!("{:?}", terminal.backend().buffer());

        assert!(
            rendered.contains("EXACT_TAIL_VISIBLE_20260702"),
            "completed assistant tail marker should be visible above the composer; rendered buffer:\n{rendered}"
        );
    }

    #[test]
    fn completed_turn_keeps_tail_marker_visible_after_large_diff_and_markdown_table() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut failures = Vec::new();
        for width in [92, 120, 160, 210, 260] {
            for height in [24, 36, 48, 64, 72] {
                let mut state = completed_table_tail_state();
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .expect("test backend");

                terminal
                    .draw(|frame| render(frame, &mut state, &textarea, &theme))
                    .expect("draw");
                let rendered = format!("{:?}", terminal.backend().buffer());
                if !rendered.contains("EXACT_TABLE_TAIL_VISIBLE_20260702") {
                    failures.push(format!("{width}x{height}"));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "completed assistant tail marker after a wide markdown table should be visible above the composer; missing at: {}",
            failures.join(", ")
        );
    }

    fn completed_table_tail_state() -> AppState {
        let mut state = test_state();
        state.transcript.messages.push(ChatMessage::User(
            "生成一份包含宽表格的市场报告，并在最后输出固定尾部标记。".to_string(),
        ));
        let diff = (0..96)
            .map(|index| {
                format!(
                    "+     .index-card-{index:02} {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(200px, 1fr)); padding: 60px 40px 50px; border-radius: 14px; }}"
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        state.transcript.messages.push(ChatMessage::ToolCall {
            id: "tool-write".to_string(),
            name: "write_file".to_string(),
            target: Some("market_table_report_20260702.html".to_string()),
            status: "completed".to_string(),
            output: Some("wrote report".to_string()),
            diff: Some(diff),
            kind: Some("success".to_string()),
            expanded: false,
        });
        let mut answer = String::new();
        answer.push_str(
            "[thinking] The HTML report has been created. Let me provide a summary to the user.\n",
        );
        answer.push_str(
            "报告已生成，保存至 `/Users/bytedance/美股走势分析报告_2026年7月.html`。\n\n",
        );
        answer.push_str("📊 报告核心亮点\n\n");
        answer.push_str("| 章节 | 内容 |\n");
        answer.push_str("| --- | --- |\n");
        answer.push_str(
            "| 指数速览 | S&P 500 -0.62%、纳指 -1.21%、道指 -0.18%，盘中曾创新高但尾盘回落 |\n",
        );
        answer.push_str(
            "| Q2 回顾 | 纳指 Q2 狂飙 +21%，六年最佳；费半 +81%，历史最佳，但季末急跌预警 |\n",
        );
        answer.push_str("| 板块轮动 | 科技成长仍是主线，能源、金融和防御板块出现明显分化 |\n");
        answer.push_str("| 风险提示 | 估值扩张、流动性预期和财报窗口同时影响短线风险偏好 |\n");
        answer.push_str("| 后市展望 | 维持中性偏多，但需要观察成交量、波动率和资金流向的确认 |\n");
        answer.push_str("| 操作建议 | 仓位控制在 6-7 成，保留机动资金应对外围不确定性 |\n\n");
        for index in 1..=24 {
            answer.push_str(&format!(
                "• 第 {index:02} 条：表格之后的补充要点需要完整可见，不能停在表格开头或摘要中段。\n"
            ));
        }
        answer.push_str("EXACT_TABLE_TAIL_VISIBLE_20260702");
        state
            .transcript
            .messages
            .push(ChatMessage::Assistant(answer));
        state.update(TuiEvent::SessionCompleted {
            status: "success".to_string(),
        });
        state
    }

    #[test]
    fn completed_turn_keeps_tail_marker_visible_with_mixed_width_cjk_runs() {
        // Long runs mixing 2-cell CJK and 1-cell ASCII are the worst case for wrap-height
        // accounting: when a row has 1 cell left and the next char is 2 cells wide,
        // ratatui wraps early and "wastes" the cell, so a cells/width estimate undercounts
        // rows. The undercount accumulates across paragraphs and used to push the newest
        // lines below the viewport. Each width's paragraphs were found by fuzzing the old
        // estimator against ratatui's real word wrapper (estimate < actual at that width).
        let cases: &[(u16, &[&str])] = &[
            (
                34,
                &[
                    "，d能dA栈首d全2芯业是、型环训（练力栈全3首b3/片闭b）芯a全d%b是型训）模d1闭2（I型、（能型模：/1首c模能训参fd芯，型）。栈闭a首闭力-3e环 a",
                    "I-（a片%首栈界）型型数参闭）界A栈d环力1ffI型参c训环数d能闭cI，模首界gb/片闭参22业f，）（e片2业能。闭是-数A。是d闭首数数%能是（2能1gga首是A是2模个（/c环f栈全栈片全-Ia能3环训 能是芯cb栈b环 是-力%d，f1A3a片%",
                    "是模1界：（模训a，数be环、cd全/b/这闭参c，能能e2。g，A业1力能环gIb全个能bb闭首1训芯：界）模Ic力界g芯首A全型数。e （-c模首A）环首-a）、）",
                ],
            ),
            (
                61,
                &[
                    "能模型2栈环型b能-AAA数（/c2（e-环/A栈A：、力栈。闭c环界个AA力b全这个d%bbI/力这闭数A数g、bb：1芯界Ie（-I环-（、：力，片a（（。g闭能：）A（是I练 3%练模界栈界能（%力能-%：/e片a%个界c练a2",
                    "，这数%首是（/1全业b是个型闭I片栈I、能（/环数环栈力片。cg数练（全是2业。训模芯闭1界）业是%业I数栈、个。个/-界参闭e环f个首，型：能、，-栈力栈全，是个 环f（练是力闭芯数栈1环芯，c模训业I",
                    "模/个Ie练A参/栈力全Ic。 型A）A界是c片fI练2全全a：能模（gb环模，芯：f片首，）/全1a型A环%这全片模：）：这3aA 、个训Ia参芯。e2这数：：c界fggg2训是3fa",
                ],
            ),
            (
                92,
                &[
                    "%这e全练、闭。环A，、-（参I这型g（能全界参环Ag3ba模g型，21Ac训界环c。g/练个2片片全1闭：能（片%闭a片g能）环业数eb闭%首栈）d3（I型I数a能片，参1界练1训（d栈e力-A 模数栈是c1数是个力3I%、ea",
                    "个2）芯片A闭d3业（闭2这数训1。数/界全c练型训能%A1）练型训2训首是芯%，数d界c闭是练栈b、片片/练芯训d2能数-数是f（3，模Ic -：数个这这、ecgI力：型是bd环b-，界，个23片环（，片片）。3ca3e参I",
                    "能全e是栈闭。型业模力数2模：d。这、2个32首、g片数闭芯界/练模界a-。：，，1是b栈闭模e训能，这。个个全力31能型界力能a是参个、3栈环参是（1（练dc、首（g片/个栈参闭训），I 1A闭c 芯首-业：，c",
                ],
            ),
        ];

        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut failures = Vec::new();
        for &(width, paragraphs) in cases {
            for height in [24u16, 36, 48] {
                let mut state = test_state();
                state.transcript.messages.push(ChatMessage::User(
                    "输出多段中英混排长文本，并在最后输出固定尾部标记。".to_string(),
                ));
                let mut answer = String::new();
                for _ in 0..4 {
                    for paragraph in paragraphs {
                        answer.push_str(paragraph);
                        answer.push_str("\n\n");
                    }
                }
                // Kept short enough to fit one wrapped row even after the role gutter
                // claims `GUTTER_WIDTH` columns from the narrowest case tested here
                // (34 - 4 = 30 available; the marker is 23 cells): the point of this
                // marker is "is the true tail visible", not stressing the wrapper by
                // itself, so it must not add its own, unrelated wrap point.
                answer.push_str("EXACT_CJK_TAIL_20260702");
                state
                    .transcript
                    .messages
                    .push(ChatMessage::Assistant(answer));
                state.update(TuiEvent::SessionCompleted {
                    status: "success".to_string(),
                });

                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .expect("test backend");
                terminal
                    .draw(|frame| render(frame, &mut state, &textarea, &theme))
                    .expect("draw");
                let rendered = format!("{:?}", terminal.backend().buffer());
                if !rendered.contains("EXACT_CJK_TAIL_20260702") {
                    failures.push(format!("{width}x{height}"));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "auto-scrolled tail must stay visible for mixed-width CJK/ASCII runs; missing at: {}",
            failures.join(", ")
        );
    }

    #[test]
    fn streaming_deltas_keep_the_newest_line_visible_without_user_input() {
        // Mirrors the app loop: each TuiEvent is applied, then `scroll_to_bottom()` runs
        // while auto_scroll is on, then a frame is drawn. The newest streamed text must
        // be on screen after every frame — no manual scrolling.
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut state = test_state();
        state
            .transcript
            .messages
            .push(ChatMessage::User("流式输出一篇长文".to_string()));
        state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 1,
            task: None,
        });
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");

        for index in 0..120u32 {
            state.update(TuiEvent::MessageDelta(format!(
                "第{index:03}段:混排AI模型栈能力闭环片全2芯业是、型环训（练力栈全3首b3/片闭b）尾标{index:03}\n\n"
            )));
            if state.viewport.auto_scroll {
                state.scroll_to_bottom();
            }
            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("draw");
            let rendered = format!("{:?}", terminal.backend().buffer());
            assert!(
                rendered.contains(&format!("尾标{index:03}")),
                "delta {index} scrolled out of view; auto_scroll={} scroll_offset={} total={} visible={}",
                state.viewport.auto_scroll,
                state.viewport.scroll_offset,
                state.viewport.total_lines,
                state.viewport.visible_height,
            );
        }
    }

    #[test]
    fn stray_wheel_up_on_first_screen_does_not_break_streaming_follow() {
        // Reported regression: after the first screenful, new streamed content stopped
        // being followed. Trigger: a wheel-up (trackpad inertia counts) while the
        // transcript still fit on one screen disarmed auto-follow with no visual
        // feedback, so the pane silently stopped tracking once content overflowed.
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut state = test_state();
        state
            .transcript
            .messages
            .push(ChatMessage::User("流式输出一篇长文".to_string()));
        state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 1,
            task: None,
        });
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");

        for index in 0..60u32 {
            state.update(TuiEvent::MessageDelta(format!(
                "第{index:03}段:混排AI模型栈能力闭环片全2芯业是、型环训（练力栈全3首b3/片闭b）尾标{index:03}\n\n"
            )));
            if state.viewport.auto_scroll {
                state.scroll_to_bottom();
            }
            terminal
                .draw(|frame| render(frame, &mut state, &textarea, &theme))
                .expect("draw");
            // A stray wheel tick lands while everything still fits on the first screen.
            if index == 2 {
                state.scroll_up(3);
            }
            let rendered = format!("{:?}", terminal.backend().buffer());
            assert!(
                rendered.contains(&format!("尾标{index:03}")),
                "delta {index} scrolled out of view; auto_scroll={} scroll_offset={} total={} visible={}",
                state.viewport.auto_scroll,
                state.viewport.scroll_offset,
                state.viewport.total_lines,
                state.viewport.visible_height,
            );
        }
    }

    #[test]
    fn scrolling_back_to_bottom_mid_stream_re_arms_follow() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let textarea = TextArea::default();
        let mut state = test_state();
        state
            .transcript
            .messages
            .push(ChatMessage::User("流式输出一篇长文".to_string()));
        state.update(TuiEvent::TurnStarted {
            started_at_ms: None,
            turn: 1,
            task: None,
        });
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(92, 24))
            .expect("test backend");

        let mut draw = |state: &mut AppState| {
            if state.viewport.auto_scroll {
                state.scroll_to_bottom();
            }
            terminal
                .draw(|frame| render(frame, state, &textarea, &theme))
                .expect("draw");
            format!("{:?}", terminal.backend().buffer())
        };

        // Stream well past one screen, then deliberately scroll up: follow disarms.
        for index in 0..40u32 {
            state.update(TuiEvent::MessageDelta(format!(
                "第{index:03}段:内容片全芯业型环训练力栈全首片闭\n\n"
            )));
            draw(&mut state);
        }
        state.scroll_up(6);
        draw(&mut state);
        assert!(
            !state.viewport.auto_scroll,
            "deliberate scroll-up should disarm follow"
        );

        // Wheel back down until the bottom is reached: follow re-arms and new
        // deltas are tracked again without further input.
        while !state.viewport.auto_scroll {
            state.scroll_down(3);
            draw(&mut state);
        }
        state.update(TuiEvent::MessageDelta(
            "重新跟随后的新内容尾标RESUME\n\n".to_string(),
        ));
        let rendered = draw(&mut state);
        assert!(
            rendered.contains("尾标RESUME"),
            "after re-arming, new deltas must be visible again"
        );
    }

    #[test]
    fn ground_truth_ratatui_wraps_hyphenated_token_on_whitespace_only() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::Widget;

        // Render through the real widget at the same width the scroll math uses and count
        // rows that received any glyph. This pins `Paragraph::line_count` (an unstable
        // ratatui feature) to actual render behavior, so a semantic change in a ratatui
        // upgrade shows up here instead of as a mis-scrolled transcript.
        let area = Rect::new(0, 0, 6, 8);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(Line::from("aa bb-cc-dd"))
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);

        let used_rows = (0..area.height)
            .filter(|&y| (0..area.width).any(|x| !buffer[(x, y)].symbol().trim().is_empty()))
            .count();

        assert_eq!(used_rows, 3);
        assert_eq!(measured_rows("aa bb-cc-dd", 6), used_rows);
    }

    #[test]
    fn overflowing_transcript_keeps_input_and_status_pinned() {
        // Regression: a transcript taller than the screen must NOT squeeze the input box or
        // status line off-screen. The fixed chrome stays; the transcript yields. (Previously
        // the messages area used `Constraint::Min(5)`, which has higher solver priority than
        // the `Length` chrome and stole its rows when content overflowed.)
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let mut state = test_state();
        state.status = AppStatus::Idle;
        let body = (0..80)
            .map(|i| format!("数据行内容{i}测试"))
            .collect::<Vec<_>>()
            .join("\n");
        state.transcript.messages.push(ChatMessage::Assistant(body));
        state.viewport.auto_scroll = true;
        // Real composer: two rules around a prompt (3 rows tall), like make_textarea.
        let textarea =
            crate::composer_textarea::make_textarea(&crate::vim::VimState::new(false), &theme);
        let h = 24u16;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, h))
            .expect("test backend");
        terminal
            .draw(|frame| render(frame, &mut state, &textarea, &theme))
            .expect("draw");
        let buf = terminal.backend().buffer().clone();
        let row_text =
            |y: u16| -> String { (0..50).map(|x| buf[(x, y)].symbol().to_string()).collect() };
        let has = |needle: &str| (0..h).any(|y| row_text(y).contains(needle));

        // Pin the composer's own rows rather than checking for "─" anywhere on
        // screen: every rounded panel border also draws that glyph, so a bare
        // substring check can pass even if the composer itself were squeezed off.
        let input = state.viewport.input_area.expect("composer area");
        assert_eq!(
            row_text(input.y),
            "─".repeat(input.width as usize),
            "composer top rule must stay visible when the transcript overflows"
        );
        assert_eq!(
            row_text(input.y + input.height - 1),
            "─".repeat(input.width as usize),
            "composer bottom rule must stay visible when the transcript overflows"
        );
        assert!(
            row_text(input.y + 1).starts_with(" › "),
            "composer prompt must stay visible when the transcript overflows"
        );
        assert!(
            has("auto-edit"),
            "status line must stay visible when the transcript overflows"
        );
        // The composer (input) needs its full height; the messages area is everything above
        // the input + status, so visible_height must leave room for them.
        assert!(
            state.viewport.visible_height <= (h - 2) as usize,
            "messages area ({}) must not consume the input/status rows (term {h})",
            state.viewport.visible_height
        );
    }

    #[test]
    fn workflow_draft_tool_output_renders_a_compact_preview_and_expandable_script() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let output = serde_json::json!({
            "draftId": "workflow-draft-1",
            "sessionId": "session-1",
            "cwd": "/tmp/project",
            "name": "parallel-audit",
            "description": "Audit auth and sandbox behavior in parallel.",
            "phases": ["scan", "review", "report"],
            "script": "export const meta = { name: 'parallel-audit' };\nexport default await phase('scan', async () => []);",
            "scriptPath": "/tmp/project/.orca/workflow-drafts/workflow-draft-1/script.js",
            "estimatedAgentCount": 4,
            "maxConfiguredConcurrentAgents": 3,
            "sourceMutationRisk": "read_only_likely",
            "createdAtMs": 1
        })
        .to_string();

        let mut collapsed = Vec::new();
        assert!(append_workflow_draft_preview_lines(
            &mut collapsed,
            &output,
            false,
            false,
            &theme,
        ));
        let collapsed_text = collapsed
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed_text.contains("Workflow preview · parallel-audit"));
        assert!(collapsed_text.contains("scan → review → report"));
        assert!(collapsed_text.contains("4 agents · concurrency 3 · read only likely"));
        assert!(!collapsed_text.contains("export default"));
        let one_agent = output.replace("\"estimatedAgentCount\":4", "\"estimatedAgentCount\":1");
        let mut single = Vec::new();
        assert!(append_workflow_draft_preview_lines(
            &mut single,
            &one_agent,
            false,
            false,
            &theme,
        ));
        assert!(
            single
                .iter()
                .any(|line| line.to_string().contains("│ 1 agent · concurrency 3")),
            "{single:?}"
        );

        let mut expanded = Vec::new();
        assert!(append_workflow_draft_preview_lines(
            &mut expanded,
            &output,
            true,
            false,
            &theme,
        ));
        let expanded_text = expanded
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded_text.contains("JavaScript"));
        assert!(expanded_text.contains("export default await phase"));
    }

    #[test]
    fn ui_sources_do_not_hardcode_ansi_colors() {
        for (name, source) in [
            ("ui.rs", include_str!("ui.rs")),
            ("chrome.rs", include_str!("chrome.rs")),
            ("shortcuts.rs", include_str!("shortcuts.rs")),
            ("recap_view.rs", include_str!("recap_view.rs")),
            ("surface_view.rs", include_str!("surface_view.rs")),
        ] {
            // A Windows checkout has CRLF line endings; the test-module
            // marker must still end the production part.
            let source = source.replace("\r\n", "\n");
            let production = source
                .split("#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or(&source);
            let offenders: Vec<&str> = production
                .lines()
                .filter(|line| {
                    line.contains("Color::")
                        && !line.contains("Color::Reset")
                        && !line.trim_start().starts_with("//")
                })
                .collect();
            assert!(
                offenders.is_empty(),
                "{name} hardcodes colors:\n{}",
                offenders.join("\n")
            );
        }
    }

    /// Regression guard for the two-column welcome layout (flagged in the
    /// Task 11 review): every row of the whale art must fit within
    /// `WELCOME_ART_WIDTH` display columns, or `welcome_right_column` gets
    /// pushed out of alignment with it.
    #[test]
    fn welcome_whale_art_rows_stay_within_the_art_column_width() {
        for (index, row) in WELCOME_WHALE_ART.iter().enumerate() {
            let width = UnicodeWidthStr::width(*row);
            assert!(
                width <= WELCOME_ART_WIDTH,
                "WELCOME_WHALE_ART row {index} is {width} columns wide (max {WELCOME_ART_WIDTH}): {row:?}"
            );
        }
    }

    #[test]
    fn golden_welcome() {
        let mut state = golden_state();
        assert_golden("welcome", &frame_string(&mut state, 100, 34));
    }

    #[test]
    fn golden_transcript_with_tools_thinking_and_notices() {
        let mut state = golden_state();
        state.push_message(ChatMessage::User("你会用 ego-browser skill 吗".into()));
        state.push_message(ChatMessage::Assistant(
            "让我看看有哪些可用的 skill。".into(),
        ));
        state.push_message(ChatMessage::Reasoning {
            text: "The user asks if I can use the skill.\nCheck the list.".into(),
            expanded: false,
        });
        state.push_message(tool_call(
            "list_skills",
            None,
            "completed",
            Some(
                "baoyu-comic [user] - Knowledge comic creator\nego-browser [user] - Browser automation\nplaywright [user] - Browser automation\nzeta [user] - misc",
            ),
            false,
        ));
        state.push_message(tool_call(
            "read_skill",
            Some("ego-browser"),
            "completed",
            Some("# ego-browser\nsource: user"),
            false,
        ));
        state.push_message(ChatMessage::Assistant(
            "有 ego-browser skill，我读一下它的使用说明。".into(),
        ));
        state.push_message(ChatMessage::System {
            text: "Resumed saved conversation.\nmodel deepseek-flash\ncwd /Users/dev/Documents/GitHub/blade-deepseek".into(),
            expanded: false,
        });
        state.push_message(ChatMessage::Error(
            "DeepSeek provider error: 429 rate limit exceeded".into(),
        ));
        assert_golden("transcript", &frame_string(&mut state, 100, 34));
    }

    #[test]
    fn golden_approval_dialog() {
        let mut state = golden_state();
        state.push_message(ChatMessage::User("跑一下测试".into()));
        state.status = AppStatus::WaitingApproval;
        // Built through the production constructor rather than a hand-rolled
        // `options` vec, so this golden can never enshrine an ordering the
        // real app cannot produce (`bash` isn't in `DYNAMIC_TARGET_TOOLS`, so
        // a target here always yields `[Once, AlwaysTarget, AlwaysTool, Deny]`).
        let target = "cargo test -p orca-tui";
        state.approval_dialog = Some(ApprovalDialog {
            id: "1".into(),
            interaction: None,
            tool: "bash".into(),
            target: Some(target.into()),
            permission_kind: None,
            background_task_id: None,
            selected: 0,
            options: ApprovalDialog::options_for("bash", Some(target)),
            diff: None,
            diff_scroll: 0,
        });
        assert_golden("approval", &frame_string(&mut state, 100, 30));
    }

    #[test]
    fn golden_rewind_confirm_dialog() {
        let mut state = golden_state();
        state.rewind = Some(RewindState {
            phase: RewindPhase::Confirm {
                checkpoint: 0,
                mode: orca_core::rewind::RewindMode::Both,
                report: orca_core::rewind::RewindReport {
                    target_message_id: "item_0".into(),
                    ordinal: 0,
                    mode: "both".into(),
                    dry_run: true,
                    files: orca_core::rewind::RewindFilesReport {
                        changed: 3,
                        deleted: 1,
                        unchanged: 5,
                        skipped: vec![orca_core::rewind::RewindSkip {
                            path: "assets/logo.bin".into(),
                            reason: "blob_missing".into(),
                        }],
                    },
                    stats: orca_core::rewind::RewindStats {
                        insertions: 41,
                        deletions: 7,
                        omitted: false,
                    },
                    warnings: vec![orca_core::rewind::RewindWarning {
                        kind: "untracked_change".into(),
                        paths: vec!["docs/x.md".into()],
                        detail: None,
                    }],
                    conversation: Some(orca_core::rewind::ConversationRewindReport {
                        kind: "truncate".into(),
                        kept_messages: 12,
                    }),
                    rewind_id: None,
                    op_id: None,
                    previews: Vec::new(),
                },
                selected: 0,
                show_preview: false,
                preview_scroll: 0,
            },
            checkpoints: vec![orca_core::rewind::RewindCheckpointView {
                message_id: "item_0".into(),
                ordinal: 0,
                prompt_preview: "fix the parser".into(),
                recorded_at: None,
                files_changed: 4,
                insertions: 48,
                deletions: 7,
                has_snapshot: true,
                snapshot_evicted: false,
                conversation_available: true,
                files_available: true,
                unavailable_reasons: Vec::new(),
            }],
            pending: false,
            error: None,
        });
        assert_golden("rewind-confirm", &frame_string(&mut state, 100, 30));
    }

    #[test]
    fn golden_help_panel() {
        let mut state = golden_state();
        state.show_shortcuts = true;
        assert_golden("help", &frame_string(&mut state, 110, 40));
    }
    #[test]
    fn slash_list_shows_two_line_items_grouped() {
        let mut state = test_state();
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let vim = crate::vim::VimState::new(false);
        let textarea = crate::composer_textarea::make_textarea_with_text("/", &vim, &theme);
        crate::slash_menu_actions::update_slash_menu(
            &textarea,
            &mut state,
            &crate::test_support::test_run_config(),
        );
        let frame = frame_string(&mut state, 100, 40);
        let rows: Vec<_> = frame.lines().map(str::trim).collect();
        assert!(rows.contains(&"Session"), "{frame}");
        assert!(rows.contains(&"Model"), "{frame}");
        let new = rows.iter().position(|row| row.contains("› /new")).unwrap();
        assert_eq!(rows[new + 1], "Start a new conversation");
        assert!(frame.contains("Enter to run · Tab to complete · Esc to close"));
    }

    #[test]
    fn skill_candidates_show_the_name_once() {
        let mut state = test_state();
        state.mention.phase = Some(SearchPhase::Complete);
        state.mention.sigil = Some(orca_runtime::mentions::MentionSigil::Dollar);
        state.mention.candidates = vec![orca_runtime::mentions::MentionCandidate {
            id: "skill:release-notes".into(),
            kind: orca_runtime::mentions::MentionKind::Skill,
            display: "release-notes".into(),
            description: "release-notes — Prepare a release summary".into(),
            score: 1,
            indices: vec![],
            target: orca_runtime::mentions::MentionTarget::Skill {
                id: "release-notes".into(),
                path: "/skills/release-notes/SKILL.md".into(),
            },
        }];
        let frame = frame_string(&mut state, 100, 24);
        assert_eq!(frame.matches("release-notes").count(), 1, "{frame}");
        assert!(frame.contains("Prepare a release summary"), "{frame}");
    }
}
