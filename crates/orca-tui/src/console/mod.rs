pub(crate) mod actions;
pub(crate) mod catalog_loading;
pub(crate) mod details;
pub(crate) mod overview;
pub(crate) mod preview;
pub(crate) mod review;
pub(crate) mod threads;
pub(crate) mod view;

use ratatui::layout::Rect;

use crate::types::AppState;

/// The console requires at least 100 columns and 24 rows.
pub(crate) const CONSOLE_TOO_SMALL: &str = "The console needs at least 100 columns and 24 rows.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleLayout {
    Three { threads: u16, details: u16 },
    Two { threads: u16 },
    Off,
}

impl ConsoleLayout {
    pub(crate) fn for_size(width: u16, height: u16) -> Self {
        let columns = u32::from(width);
        let threads = (columns * 22 / 100).clamp(28, 36) as u16;
        if width >= 140 && height >= 30 {
            let details = (columns * 30 / 100).clamp(40, 56) as u16;
            Self::Three { threads, details }
        } else if width >= 100 && height >= 24 {
            Self::Two { threads }
        } else {
            Self::Off
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ConsoleFocus {
    Threads,
    #[default]
    Center,
    Details,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DetailsTab {
    #[default]
    Overview,
    Review,
    Plan,
    Usage,
}

impl DetailsTab {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Review => "Review",
            Self::Plan => "Plan",
            Self::Usage => "Usage",
        }
    }
}

#[derive(Default)]
pub(crate) struct ConsoleState {
    pub focus: ConsoleFocus,
    pub details_tab: DetailsTab,
    pub overview: overview::OverviewState,
    pub review: review::Review,
    pub plan_scroll: details::DetailsScroll,
    pub usage_scroll: details::DetailsScroll,
    pub threads: threads::ThreadsState,
    pub preview: preview::PreviewState,
    pub threads_area: Option<Rect>,
    pub details_area: Option<Rect>,
    pub child_header_area: Option<Rect>,
    #[cfg(test)]
    pub(crate) clock: Option<chrono::DateTime<chrono::Utc>>,
}

impl AppState {
    pub(crate) fn available_console_layout(&self) -> ConsoleLayout {
        self.viewport.frame_area.map_or(ConsoleLayout::Off, |area| {
            ConsoleLayout::for_size(area.width, area.height)
        })
    }

    pub(crate) fn console_layout(&self) -> ConsoleLayout {
        if self.console.is_some() {
            self.available_console_layout()
        } else {
            ConsoleLayout::Off
        }
    }

    pub(crate) fn details_overlay_visible(&self) -> bool {
        matches!(self.console_layout(), ConsoleLayout::Two { .. })
            && self
                .console
                .as_ref()
                .is_some_and(|console| console.focus == ConsoleFocus::Details)
            && self.blocking_layer().is_none()
    }

    pub(crate) fn clear_painted_hit_targets(&mut self) {
        // Recomputed below when the widgets are actually shown; cleared here so
        // panel/status switches never leave stale mouse hit targets behind.
        self.viewport.jump_to_bottom_area = None;
        self.viewport.transcript_area = None;
        self.viewport.input_area = None;
        self.viewport.stack_area = None;
        self.viewport.option_row_area = None;
        self.surface_geometry = None;
        if let Some(surface) = &mut self.command_surface {
            surface.painted_width = 0;
        }
        self.painted_surface_area = None;
        self.confirm_visible = false;
        self.viewport.search_area = None;
        self.viewport.recap_strip_area = None;
        self.agent_hit_areas.clear();
        if let Some(console) = &mut self.console {
            console.threads_area = None;
            console.details_area = None;
            console.child_header_area = None;
            console.threads.hits.clear();
            console.overview.clear_hits();
            console.preview.area = None;
        }
    }

    pub(crate) fn effective_transcript_width(&self) -> Option<u16> {
        let width = self.viewport.frame_area?.width;
        Some(match self.console_layout() {
            ConsoleLayout::Three { threads, details } => width - threads - details,
            ConsoleLayout::Two { threads } => width - threads,
            ConsoleLayout::Off => width,
        })
    }

    pub(crate) fn external_surface_detail(&self) -> bool {
        matches!(self.console_layout(), ConsoleLayout::Three { .. })
    }

    pub(crate) fn narrow_surface_detail(&self, kind: crate::command_surface::SurfaceKind) -> bool {
        self.effective_transcript_width().is_some_and(|width| {
            crate::surface_view::narrow_detail_placement(
                width,
                self.external_surface_detail(),
                kind,
            )
        })
    }

    pub(crate) fn set_frame_area(&mut self, area: ratatui::layout::Rect) {
        let kind = self.command_surface.as_ref().map(|surface| surface.kind);
        let was_narrow = kind.is_some_and(|kind| self.narrow_surface_detail(kind));
        let previous_width = self.effective_transcript_width();
        self.viewport.frame_area = Some(area);
        if !was_narrow
            && kind.is_some_and(|kind| self.narrow_surface_detail(kind))
            && let Some(surface) = &mut self.command_surface
        {
            surface.detail_open = false;
            surface.detail_scroll = 0;
        }
        self.clear_selection_if_width_changed(previous_width);
    }

    fn clear_selection_if_width_changed(&mut self, previous_width: Option<u16>) {
        if self.effective_transcript_width() != previous_width {
            self.invalidate_selection();
        }
    }

    pub(crate) fn toggle_console(&mut self) -> Result<(), &'static str> {
        if self.console.is_none() && self.available_console_layout() == ConsoleLayout::Off {
            return Err(CONSOLE_TOO_SMALL);
        }
        let previous_width = self.effective_transcript_width();
        if self.console.take().is_none() {
            self.console = Some(ConsoleState::default());
            review::refresh(self);
        }
        self.clear_selection_if_width_changed(previous_width);
        self.clear_painted_hit_targets();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ConsoleLayout::{self, Off, Three, Two};

    #[test]
    fn console_layout_thresholds() {
        for (width, height, expected) in [
            (
                140,
                30,
                Three {
                    threads: 30,
                    details: 42,
                },
            ),
            (
                200,
                50,
                Three {
                    threads: 36,
                    details: 56,
                },
            ),
            (139, 30, Two { threads: 30 }),
            (160, 29, Two { threads: 35 }),
            (100, 24, Two { threads: 28 }),
            (99, 40, Off),
            (160, 23, Off),
            (
                u16::MAX,
                50,
                Three {
                    threads: 36,
                    details: 56,
                },
            ),
        ] {
            assert_eq!(ConsoleLayout::for_size(width, height), expected);
        }
    }
}
