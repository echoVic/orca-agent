pub(crate) mod goals_workflows;
pub(crate) mod help;
pub(crate) mod mcp;
pub(crate) mod model_mode;
pub(crate) mod rewind;
pub(crate) mod schedule;
pub(crate) mod sessions;
pub(crate) mod skills;
pub(crate) mod usage_status;

use crate::command_surface::{
    CommandSurface, SurfaceData, SurfaceKind, SurfaceOutcome, SurfaceView,
};
use crate::types::AppState;

pub(crate) enum SurfaceCommand {
    Primary,
    Shortcut(char),
    SubmitForm,
}

pub(crate) fn shortcuts(kind: SurfaceKind) -> &'static [(char, &'static str)] {
    match kind {
        SurfaceKind::ModelMode => model_mode::SHORTCUTS,
        SurfaceKind::UsageStatus => usage_status::SHORTCUTS,
        SurfaceKind::Skills => skills::SHORTCUTS,
        SurfaceKind::Mcp => mcp::SHORTCUTS,
        SurfaceKind::Sessions => sessions::SHORTCUTS,
        SurfaceKind::GoalsWorkflows => goals_workflows::SHORTCUTS,
        SurfaceKind::Rewind => rewind::SHORTCUTS,
        SurfaceKind::Help => help::SHORTCUTS,
        SurfaceKind::Schedule => schedule::SHORTCUTS,
    }
}

pub(crate) fn view(state: &AppState, surface: &CommandSurface, width: u16) -> SurfaceView {
    view_with_theme(state, surface, width, None)
}

pub(crate) fn view_with_theme(
    state: &AppState,
    surface: &CommandSurface,
    width: u16,
    theme: Option<&crate::theme::Theme>,
) -> SurfaceView {
    let mut view = match &surface.data {
        SurfaceData::ModelMode(data) => model_mode::view(surface, data),
        SurfaceData::UsageStatus(data) => usage_status::view(state, surface, data),
        SurfaceData::Skills(data) => skills::view(surface, data),
        SurfaceData::Mcp(data) => mcp::view(state, surface, data),
        SurfaceData::Sessions(data) => sessions::view(state, surface, data),
        SurfaceData::GoalsWorkflows(data) => goals_workflows::view(state, surface, data),
        SurfaceData::Help => help::view(state, surface),
        SurfaceData::Schedule => schedule::view(state, surface),
        SurfaceData::Rewind(data) => rewind::view(
            state,
            surface,
            data,
            &theme
                .copied()
                .unwrap_or_else(|| crate::theme::Theme::named(orca_core::config::ThemeName::Dark)),
        ),
        #[cfg(test)]
        SurfaceData::Fixture(items) => fixture::view(surface, items),
    };
    #[cfg(test)]
    let fixture = matches!(surface.data, SurfaceData::Fixture(_));
    #[cfg(not(test))]
    let fixture = false;
    let selected = surface.form.is_some() || view.items.get(surface.selected).is_some();
    if !selected {
        view.hints.retain(|hint| {
            hint == "Tab to switch tabs"
                || surface.kind == SurfaceKind::Schedule && hint == "Enter to continue"
                || surface.kind == SurfaceKind::Sessions
                    && ["Ctrl+A to ", "Ctrl+T to ", "Ctrl+G to "]
                        .iter()
                        .any(|prefix| hint.starts_with(prefix))
        });
    }
    if selected
        && !fixture
        && !matches!(
            surface.kind,
            SurfaceKind::Mcp
                | SurfaceKind::Sessions
                | SurfaceKind::GoalsWorkflows
                | SurfaceKind::Schedule
        )
    {
        view.hints.extend(
            shortcuts(surface.kind)
                .iter()
                .map(|(key, verb)| format!("Ctrl+{} to {verb}", key.to_ascii_uppercase())),
        );
    }
    if (surface.query.is_empty() || surface.kind == SurfaceKind::Schedule)
        && crate::surface_view::can_open_narrow_detail(
            width,
            state.external_surface_detail(),
            &view,
            surface,
        )
    {
        view.hints.push(
            if surface.detail_open {
                "Space to return"
            } else if !surface.query.is_empty() {
                "Alt+Space to preview"
            } else {
                "Space to preview"
            }
            .into(),
        );
    }
    view.hints.push("Esc to close".into());
    if state.available_console_layout() != crate::console::ConsoleLayout::Off
        && matches!(
            state.blocking_layer(),
            None | Some(crate::types::BlockingLayer::CommandSurface)
        )
    {
        let hint = if state.console.is_some() {
            "Ctrl+O to shrink"
        } else {
            "Ctrl+O to expand"
        };
        if state.console.is_some() || crate::chrome::final_hint_fits(width, &view.hints, hint) {
            view.hints.push(hint.into());
        }
    }
    view
}

pub(crate) fn on_command(
    state: &mut AppState,
    surface: &mut CommandSurface,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    if let SurfaceCommand::Shortcut(key) = command
        && !shortcuts(surface.kind)
            .iter()
            .any(|(binding, _)| *binding == key)
    {
        return SurfaceOutcome::Stay;
    }
    match &surface.data {
        SurfaceData::ModelMode(_) => model_mode::on_command(state, surface, command),
        SurfaceData::UsageStatus(data) => usage_status::on_command(state, surface, data, command),
        SurfaceData::Skills(data) => skills::on_command(state, surface, data, command),
        SurfaceData::Mcp(_) => mcp::on_command(state, surface, command),
        SurfaceData::Sessions(_) => sessions::on_command(state, surface, command),
        SurfaceData::GoalsWorkflows(_) => goals_workflows::on_command(state, surface, command),
        SurfaceData::Rewind(_) => rewind::on_command(state, surface, command),
        SurfaceData::Help => SurfaceOutcome::Stay,
        SurfaceData::Schedule => schedule::on_command(state, surface, command),
        #[cfg(test)]
        SurfaceData::Fixture(items) => fixture::on_command(surface, items, command),
    }
}

#[cfg(test)]
mod fixture {
    use ratatui::text::Line;

    use super::*;
    use crate::command_surface::SurfaceItem;
    use crate::protocol::UserAction;
    use crate::transcript_search::SearchQuery;

    fn matching<'a>(
        surface: &CommandSurface,
        items: &'a [SurfaceItem],
    ) -> impl Iterator<Item = &'a SurfaceItem> {
        let query = SearchQuery::new(&surface.query);
        items
            .iter()
            .filter(move |item| query.is_empty() || !query.find_ranges(&item.title).is_empty())
    }

    pub(super) fn view(surface: &CommandSurface, items: &[SurfaceItem]) -> SurfaceView {
        let items: Vec<_> = matching(surface, items).cloned().collect();
        let detail = items
            .get(surface.selected)
            .map(|item| Line::from(format!("Preview for {}", item.id)));
        SurfaceView {
            title: surface.kind.title().into(),
            title_note: None,
            form_error: None,
            tabs: vec!["Workspace".into(), "All".into()],
            search_placeholder: "Search sessions".into(),
            items,
            empty_text: "No matching sessions.".into(),
            detail: detail.into_iter().collect(),
            hints: vec!["Enter to select".into()],
        }
    }

    pub(super) fn on_command(
        surface: &CommandSurface,
        items: &[SurfaceItem],
        command: SurfaceCommand,
    ) -> SurfaceOutcome {
        match command {
            SurfaceCommand::Primary => matching(surface, items).nth(surface.selected).map_or(
                SurfaceOutcome::Stay,
                |item| {
                    SurfaceOutcome::Dispatch(UserAction::Submit(
                        item.id.clone(),
                        Default::default(),
                    ))
                },
            ),
            _ => SurfaceOutcome::Stay,
        }
    }
}
