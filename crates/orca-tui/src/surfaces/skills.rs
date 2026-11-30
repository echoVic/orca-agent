use std::collections::BTreeMap;
use std::path::Path;

use orca_core::config::RunConfig;
use orca_runtime::mentions::{MentionTarget, apply_mention_selection_at_cursor};
use orca_tools::skills::{Skill, SkillSource, discover_metadata_from_env, read_skill_preview};
use ratatui::text::Line;

use super::SurfaceCommand;
use crate::chrome::MetaField;
use crate::command_surface::{
    CommandSurface, SurfaceData, SurfaceItem, SurfaceKind, SurfaceOutcome, SurfaceView,
    open_surface,
};
use crate::types::AppState;

pub(super) const SHORTCUTS: &[(char, &str)] = &[];

pub(crate) struct SkillsSurfaceState {
    skills: Vec<Skill>,
}

pub(crate) fn open(state: &mut AppState, config: &RunConfig) {
    let roots =
        crate::workspace_config::mention_search_roots(config, Path::new(&state.workspace_path));
    let mut by_id = BTreeMap::<String, Skill>::new();
    let mut notice = None;
    for root in roots {
        match discover_metadata_from_env(&root) {
            Ok(skills) => {
                for skill in skills {
                    let entry = by_id.entry(skill.id.clone());
                    if let std::collections::btree_map::Entry::Occupied(mut entry) = entry {
                        if entry.get().source == SkillSource::User
                            && skill.source == SkillSource::Project
                        {
                            entry.insert(skill);
                        }
                    } else {
                        entry.or_insert(skill);
                    }
                }
            }
            Err(error) => notice = Some(error),
        }
    }
    open_surface(
        state,
        SurfaceKind::Skills,
        0,
        "",
        SurfaceData::Skills(SkillsSurfaceState {
            skills: by_id.into_values().collect(),
        }),
    );
    let surface = state.command_surface.as_mut().unwrap();
    surface.notice = notice;
}

fn matching<'a>(data: &'a SkillsSurfaceState, query: &str) -> impl Iterator<Item = &'a Skill> {
    let query = query.to_lowercase();
    data.skills.iter().filter(move |skill| {
        query.is_empty()
            || skill.id.to_lowercase().contains(&query)
            || skill.description.to_lowercase().contains(&query)
    })
}

pub(super) fn view(surface: &CommandSurface, data: &SkillsSurfaceState) -> SurfaceView {
    let rows = matching(data, &surface.query).collect::<Vec<_>>();
    let items = rows
        .iter()
        .map(|skill| {
            let mut meta = Vec::new();
            if !skill.description.is_empty() {
                meta.push(MetaField {
                    text: skill.description.clone(),
                    priority: 5,
                });
            }
            meta.push(MetaField {
                text: skill.source.as_str().into(),
                priority: 3,
            });
            SurfaceItem {
                id: skill.id.clone(),
                title: skill.id.clone(),
                meta,
                marker: None,
                group: None,
            }
        })
        .collect();
    let detail =
        rows.get(surface.selected)
            .map_or_else(Vec::new, |skill| match read_skill_preview(skill) {
                Ok(body) => body
                    .lines()
                    .map(|line| Line::from(line.to_owned()))
                    .collect(),
                Err(message) => vec![Line::from(message)],
            });
    SurfaceView {
        title: "Skills".into(),
        title_note: None,
        form_error: None,
        tabs: vec![],
        search_placeholder: "Search skills".into(),
        items,
        empty_text: "No skills match.".into(),
        detail,
        hints: vec!["Enter to use".into()],
    }
}

pub(super) fn on_command(
    state: &mut AppState,
    surface: &CommandSurface,
    data: &SkillsSurfaceState,
    command: SurfaceCommand,
) -> SurfaceOutcome {
    if !matches!(command, SurfaceCommand::Primary) {
        return SurfaceOutcome::Stay;
    }
    matching(data, &surface.query)
        .nth(surface.selected)
        .map_or(SurfaceOutcome::Stay, |skill| {
            let prefix = "$";
            let Some(edit) = apply_mention_selection_at_cursor(prefix, prefix.len(), &skill.id)
            else {
                return SurfaceOutcome::Stay;
            };
            state.atomic_skill_tokens.apply_selection(
                prefix,
                &edit,
                MentionTarget::Skill {
                    id: skill.id.clone(),
                    path: skill.path.clone(),
                },
            );
            SurfaceOutcome::CloseAndPrefill(edit.text)
        })
}
