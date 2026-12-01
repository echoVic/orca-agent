use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, SurfaceData, SurfaceItem, SurfaceKind, SurfaceView, open_surface,
};
use crate::shortcuts::{ShortcutScope, shortcut_hints};
use crate::types::{AppState, AppStatus};

pub(super) const SHORTCUTS: &[(char, &str)] = &[];

pub(crate) fn open(state: &mut AppState) {
    if state.blocking_layer().is_none() {
        open_surface(state, SurfaceKind::Help, 0, "", SurfaceData::Help);
    }
}

fn active_shortcut_scopes(state: &AppState) -> &'static [(ShortcutScope, &'static str)] {
    use ShortcutScope::*;
    const GLOBAL: (ShortcutScope, &str) = (Global, "Global");
    const EDITOR: (ShortcutScope, &str) = (Editor, "Editor");
    match state.status {
        AppStatus::Idle | AppStatus::WaitingUserInput => &[GLOBAL, EDITOR, (Idle, "Composer")],
        AppStatus::Running | AppStatus::Compacting => &[GLOBAL, EDITOR, (Running, "Running")],
        AppStatus::WaitingApproval => &[GLOBAL, (Approval, "Approval")],
        AppStatus::Setup => &[GLOBAL],
    }
}

pub(super) fn view(state: &AppState, surface: &CommandSurface) -> SurfaceView {
    let query = surface.query.to_lowercase();
    let matches = |title: &str, action: &str| {
        title.to_lowercase().contains(&query) || action.to_lowercase().contains(&query)
    };
    let row = |id, title: &str, action: &str, group: &str| SurfaceItem {
        id,
        title: title.into(),
        meta: vec![MetaField {
            text: action.into(),
            priority: 5,
        }],
        marker: None,
        group: Some(group.into()),
    };
    let (items, search_placeholder, empty_text) = if surface.tab == 0 {
        let items = active_shortcut_scopes(state)
            .iter()
            .flat_map(|&(scope, group)| {
                shortcut_hints()
                    .filter(move |hint| hint.scope == scope && matches(hint.keys, hint.action))
                    .map(move |hint| {
                        row(
                            format!("{group}:{}", hint.keys),
                            hint.keys,
                            hint.action,
                            group,
                        )
                    })
            })
            .collect();
        (items, "Search shortcuts", "No shortcuts match your search.")
    } else {
        let stop = crate::commands::stop_available(state).then_some(&crate::commands::STOP_COMMAND);
        let mut items = crate::commands::all_commands()
            .iter()
            .chain(stop)
            .filter(|(name, description)| matches(name, description))
            .map(|(name, description)| {
                row(
                    (*name).into(),
                    name,
                    description,
                    crate::commands::command_group(name),
                )
            })
            .collect::<Vec<_>>();
        items.sort_by(|left, right| left.group.cmp(&right.group));
        (items, "Search commands", "No commands match your search.")
    };
    SurfaceView {
        title: "Help".into(),
        title_note: None,
        form_error: None,
        tabs: vec!["keys".into(), "commands".into()],
        search_placeholder: search_placeholder.into(),
        items,
        empty_text: empty_text.into(),
        detail: vec![],
        hints: vec!["Tab to switch tabs".into()],
    }
}
