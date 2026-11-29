use crate::command_surface::{
    CommandSurface, SurfaceData, SurfaceKind, SurfaceOutcome, SurfaceView,
};
use crate::types::AppState;

pub(crate) enum SurfaceCommand {
    Primary,
    Shortcut(char),
    SubmitForm,
}

pub(crate) fn shortcuts(_kind: SurfaceKind) -> &'static [(char, &'static str)] {
    &[]
}

pub(crate) fn view(_state: &AppState, surface: &CommandSurface, width: u16) -> SurfaceView {
    let mut view = match &surface.data {
        SurfaceData::Pending => SurfaceView {
            title: surface.kind.title().into(),
            tabs: Vec::new(),
            search_placeholder: "Search".into(),
            items: Vec::new(),
            empty_text: "There are no items to show.".into(),
            detail: Vec::new(),
            hints: Vec::new(),
        },
        #[cfg(test)]
        SurfaceData::Fixture(items) => fixture::view(surface, items),
    };
    view.hints.extend(
        shortcuts(surface.kind)
            .iter()
            .map(|(key, verb)| format!("Ctrl+{} to {verb}", key.to_ascii_uppercase())),
    );
    if width < crate::surface_view::DETAIL_MIN_WIDTH
        && !view.detail.is_empty()
        && surface.query.is_empty()
    {
        view.hints.push(
            if surface.detail_open {
                "Space to return"
            } else {
                "Space to preview"
            }
            .into(),
        );
    }
    view.hints.push("Esc to close".into());
    view
}

pub(crate) fn on_command(
    _state: &mut AppState,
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
        SurfaceData::Pending => SurfaceOutcome::Stay,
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
            SurfaceCommand::Primary => matching(surface, items)
                .nth(surface.selected)
                .map_or(SurfaceOutcome::Stay, |item| {
                    SurfaceOutcome::Dispatch(UserAction::Submit(item.id.clone()))
                }),
            _ => SurfaceOutcome::Stay,
        }
    }
}
