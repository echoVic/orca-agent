use ratatui::text::Line;

use crate::chrome::MetaField;
use crate::protocol::UserAction;
use crate::types::AppState;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, reason = "commands adopt the surface in later tasks")]
pub(crate) enum SurfaceKind {
    Sessions,
    ModelMode,
    Mcp,
    Skills,
    UsageStatus,
    Rewind,
    GoalsWorkflows,
    Help,
    Schedule,
}

impl SurfaceKind {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 9] = [
        Self::Sessions,
        Self::ModelMode,
        Self::Mcp,
        Self::Skills,
        Self::UsageStatus,
        Self::Rewind,
        Self::GoalsWorkflows,
        Self::Help,
        Self::Schedule,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::ModelMode => "Model & mode",
            Self::Mcp => "MCP",
            Self::Skills => "Skills",
            Self::UsageStatus => "Usage & status",
            Self::Rewind => "Rewind",
            Self::GoalsWorkflows => "Goals & workflows",
            Self::Help => "Help",
            Self::Schedule => "Schedule",
        }
    }
}

pub(crate) struct CommandSurface {
    pub kind: SurfaceKind,
    pub tab: usize,
    pub query: String,
    pub query_cursor: usize,
    pub selected: usize,
    pub scroll: usize,
    pub detail_open: bool,
    pub detail_scroll: u16,
    pub painted_width: u16,
    pub painted_page: bool,
    pub form: Option<SurfaceForm>,
    pub notice: Option<String>,
    pub data: SurfaceData,
}

impl CommandSurface {
    pub(crate) fn input_width(&self, state: &AppState) -> u16 {
        if self.painted_width != 0 {
            self.painted_width
        } else {
            state.effective_transcript_width().unwrap_or(0)
        }
    }

    pub(crate) fn reset_selection(&mut self) {
        self.selected = 0;
        self.scroll = 0;
        self.detail_scroll = 0;
    }

    pub(crate) fn clear_query(&mut self) {
        self.query.clear();
        self.query_cursor = 0;
        self.reset_selection();
    }

    pub(crate) fn insert_query(&mut self, text: &str) {
        if !text.is_empty() {
            self.query.insert_str(self.query_cursor, text);
            self.query_cursor += text.len();
            self.reset_selection();
        }
    }
}

pub(crate) enum SurfaceData {
    Help,
    Schedule,
    GoalsWorkflows(crate::surfaces::goals_workflows::GoalsWorkflowsState),
    Rewind(crate::surfaces::rewind::RewindSurfaceState),
    UsageStatus(crate::surfaces::usage_status::UsageStatusState),
    Skills(crate::surfaces::skills::SkillsSurfaceState),
    Mcp(crate::surfaces::mcp::McpSurfaceState),
    ModelMode(crate::surfaces::model_mode::ModelModeState),
    Sessions(crate::surfaces::sessions::SessionsSurfaceState),
    #[cfg(test)]
    Fixture(Vec<SurfaceItem>),
}

#[derive(Clone)]
pub(crate) struct SurfaceItem {
    #[allow(dead_code, reason = "used when commands act on a selected item")]
    pub id: String,
    pub title: String,
    pub meta: Vec<MetaField>,
    pub marker: Option<ItemMarker>,
    pub group: Option<String>,
}

#[derive(Clone, Copy)]
#[allow(dead_code, reason = "commands supply their own status markers")]
pub(crate) enum ItemMarker {
    Ok,
    Warning,
    Off,
    Running,
}

pub(crate) struct SurfaceView {
    pub title: String,
    pub title_note: Option<String>,
    pub form_error: Option<String>,
    pub tabs: Vec<String>,
    pub search_placeholder: String,
    pub items: Vec<SurfaceItem>,
    pub empty_text: String,
    pub detail: Vec<Line<'static>>,
    pub hints: Vec<String>,
}

pub(crate) struct SurfaceForm {
    pub title: String,
    pub fields: Vec<FormField>,
    pub focus: usize,
}

pub(crate) struct FormField {
    pub label: String,
    pub kind: FormFieldKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChoiceLayout {
    Value,
    Inline,
    Items,
}

#[allow(dead_code, reason = "commands supply their own forms")]
pub(crate) enum FormFieldKind {
    Text {
        value: String,
        placeholder: String,
        masked: bool,
    },
    Choice {
        options: Vec<String>,
        selected: usize,
        layout: ChoiceLayout,
    },
    Toggle {
        on: bool,
    },
}

#[allow(dead_code, reason = "commands supply their own actions")]
pub(crate) enum SurfaceOutcome {
    Stay,
    Close,
    CloseAndPrefill(String),
    Dispatch(UserAction),
    CloseAndDispatch(UserAction),
    Confirm(ConfirmRequest),
    Notice(String),
}

pub(crate) struct ConfirmRequest {
    pub title: String,
    pub body: Vec<String>,
    pub confirm_label: String,
    pub action: ConfirmAction,
}

#[allow(dead_code, reason = "commands call this as they adopt the surface")]
pub(crate) fn open_surface(
    state: &mut AppState,
    kind: SurfaceKind,
    tab: usize,
    initial_query: &str,
    data: SurfaceData,
) {
    let query = single_line(initial_query);
    state.command_surface = Some(CommandSurface {
        kind,
        tab,
        query_cursor: query.len(),
        query,
        selected: 0,
        scroll: 0,
        detail_open: false,
        detail_scroll: 0,
        painted_width: 0,
        painted_page: false,
        form: None,
        notice: None,
        data,
    });
    state.surface_geometry = None;
    state.invalidate_selection();
    if let Some(console) = &mut state.console {
        console.focus = crate::console::ConsoleFocus::Center;
    }
}

pub(crate) fn single_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) enum ConfirmAction {
    GitPush(crate::console::review::PushConfirmation),
    Dispatch(Box<UserAction>),
    RemoveMcp {
        dir: std::path::PathBuf,
        name: String,
    },
}

impl From<UserAction> for ConfirmAction {
    fn from(action: UserAction) -> Self {
        Self::Dispatch(Box::new(action))
    }
}
