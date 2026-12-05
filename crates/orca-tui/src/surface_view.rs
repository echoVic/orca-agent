use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::chrome;
use crate::command_surface::{
    ChoiceLayout, CommandSurface, ConfirmRequest, FormFieldKind, ItemMarker, SurfaceForm,
    SurfaceItem, SurfaceKind, SurfaceView,
};
use crate::display_text::{truncate_to_display_width, wrap_to_display_width};
use crate::theme::Theme;

pub(crate) const DETAIL_MIN_WIDTH: u16 = 100;
const HEADER_ROWS: u16 = 3;

#[derive(Clone, Copy)]
pub(crate) enum ListRow {
    Group { item: usize, row: u16 },
    Item { item: usize, row: u16, height: u16 },
}

impl ListRow {
    pub(crate) fn bottom(self) -> u16 {
        match self {
            Self::Group { row, .. } => row + 1,
            Self::Item { row, height, .. } => row + height,
        }
    }
}

pub(crate) struct SurfaceGeometry {
    pub(crate) area: Rect,
    content: Rect,
    list: Rect,
    detail: Rect,
    notice: Rect,
    hints: Rect,
    rows: Vec<ListRow>,
    pub(crate) first_item: usize,
    tabs: Vec<(Rect, usize)>,
    detail_rows: usize,
    item_ids: Vec<String>,
}

impl SurfaceGeometry {
    pub(crate) fn visible_items(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row, ListRow::Item { .. }))
            .count()
    }

    pub(crate) fn detail_page(&self) -> u16 {
        self.detail.height.max(1)
    }

    pub(crate) fn detail_max_scroll(&self) -> u16 {
        self.detail_rows
            .saturating_sub(usize::from(self.detail.height))
            .min(usize::from(u16::MAX)) as u16
    }

    pub(crate) fn external_detail_contains(&self, position: Position) -> bool {
        !self.area.contains(position) && self.detail.contains(position)
    }

    pub(crate) fn has_detail(&self) -> bool {
        !self.detail.is_empty()
    }
}

fn full_list_height(items: &[SurfaceItem], compact: bool) -> usize {
    if compact {
        return items.len();
    }
    let mut group = None;
    let mut height = items.len().saturating_mul(3).saturating_sub(1);
    for item in items {
        if item.group.as_deref() != group {
            group = item.group.as_deref();
            height = height.saturating_add(usize::from(group.is_some()));
        }
    }
    height
}

fn list_rows(
    items: &[SurfaceItem],
    start: usize,
    height: u16,
    limit: usize,
    compact: bool,
) -> Vec<ListRow> {
    let mut layout = Vec::new();
    let mut row = 0u16;
    let mut group = None;
    let (item_height, spacing) = if compact { (1, 0) } else { (2, 1) };
    for (index, item) in items.iter().enumerate().skip(start).take(limit) {
        let remaining = height.saturating_sub(row);
        if remaining < item_height {
            break;
        }
        if item.group.as_deref() != group {
            group = item.group.as_deref();
            if group.is_some() && remaining > item_height {
                layout.push(ListRow::Group { item: index, row });
                row += 1;
            }
        }
        layout.push(ListRow::Item {
            item: index,
            row,
            height: item_height,
        });
        row = row.saturating_add(item_height + spacing);
    }
    layout
}

pub(crate) fn list_window(
    items: &[SurfaceItem],
    selected: usize,
    scroll: usize,
    height: u16,
    limit: usize,
    compact: bool,
) -> (usize, Vec<ListRow>) {
    let selected = selected.min(items.len().saturating_sub(1));
    let height_rows = usize::from(height);
    let capacity = (if compact {
        height_rows
    } else {
        (height_rows + 1) / 3
    })
    .min(limit);
    let mut start = scroll
        .min(selected)
        .max(selected.saturating_sub(capacity.saturating_sub(1)));
    loop {
        let rows = list_rows(items, start, height, limit, compact);
        if start >= selected
            || matches!(rows.last(), Some(ListRow::Item { item, .. }) if *item >= selected)
        {
            return (start, rows);
        }
        start += 1;
    }
}

fn hint_texts(view: &SurfaceView) -> Vec<&str> {
    view.hints.iter().map(String::as_str).collect()
}

pub(crate) fn has_selected_detail(view: &SurfaceView, surface: &CommandSurface) -> bool {
    view.items.get(surface.selected).is_some() && !view.detail.is_empty()
}

pub(crate) fn narrow_detail_placement(width: u16, external: bool, kind: SurfaceKind) -> bool {
    !external && (width < DETAIL_MIN_WIDTH || kind == SurfaceKind::Schedule)
}

pub(crate) fn can_open_narrow_detail(
    width: u16,
    external: bool,
    view: &SurfaceView,
    surface: &CommandSurface,
) -> bool {
    narrow_detail_placement(width, external, surface.kind)
        && surface.form.is_none()
        && has_selected_detail(view, surface)
}

pub(crate) fn preview_replaces_list(
    width: u16,
    external: bool,
    view: &SurfaceView,
    surface: &CommandSurface,
) -> bool {
    surface.detail_open
        && (surface.query.is_empty()
            || matches!(surface.kind, SurfaceKind::Mcp | SurfaceKind::Schedule))
        && can_open_narrow_detail(width, external, view, surface)
}

fn minimum_body_rows(
    width: u16,
    external: bool,
    view: &SurfaceView,
    surface: &CommandSurface,
) -> u16 {
    if surface.form.is_some() {
        1 + u16::from(view.form_error.is_some())
    } else if surface.kind == SurfaceKind::Schedule
        || view.items.is_empty()
        || preview_replaces_list(width, external, view, surface)
    {
        1
    } else {
        2
    }
}

fn scheduled_task_detail(view: &SurfaceView, surface: &CommandSurface) -> bool {
    surface.kind == SurfaceKind::Schedule
        && view
            .items
            .get(surface.selected)
            .is_some_and(|item| item.id.starts_with('s'))
}

fn scheduled_detail_lines(view: &SurfaceView, width: u16) -> Vec<String> {
    crate::ui::schedule_preview_lines(
        &view
            .detail
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        usize::from(width),
    )
}

fn detail_row_count(view: &SurfaceView, surface: &CommandSurface, width: u16) -> usize {
    if !has_selected_detail(view, surface) {
        0
    } else if surface.kind == SurfaceKind::Rewind {
        view.detail.len()
    } else if scheduled_task_detail(view, surface) {
        scheduled_detail_lines(view, width).len()
    } else {
        view.detail
            .iter()
            .map(|line| wrap_to_display_width(&line.to_string(), usize::from(width)).len())
            .sum()
    }
}

fn notice_lines(surface: &CommandSurface, width: u16) -> Vec<String> {
    let Some(notice) = surface.notice.as_deref() else {
        return Vec::new();
    };
    let width = usize::from(width);
    let size = crate::console::CONSOLE_TOO_SMALL;
    if notice.width() > width
        && let Some(operation) = notice.strip_suffix(size)
        && let Some(operation) = operation.strip_suffix(chrome::HINT_SEPARATOR)
    {
        return [format!("{operation} ·"), size.to_owned()]
            .into_iter()
            .map(|line| truncate_to_display_width(&line, width))
            .collect();
    }
    vec![truncate_to_display_width(notice, width)]
}

pub(crate) fn surface_height(
    frame_height: u16,
    view: &SurfaceView,
    surface: &CommandSurface,
    width: u16,
) -> u16 {
    let hints = chrome::wrap_hint_sentences(width, &hint_texts(view)).len();
    let list_height = full_list_height(&view.items, surface.kind == SurfaceKind::Schedule).max(1);
    let narrow = narrow_detail_placement(width, false, surface.kind);
    let detail_width = if scheduled_task_detail(view, surface) {
        width
    } else if narrow {
        width.saturating_sub(4)
    } else {
        width.saturating_sub(width * 55 / 100)
    };
    let detail_rows = detail_row_count(view, surface, detail_width);
    let body_height = if let Some(form) = &surface.form {
        let item_options = form.fields.first().is_some_and(|field| {
            matches!(
                field.kind,
                FormFieldKind::Choice {
                    layout: ChoiceLayout::Items,
                    ..
                }
            )
        });
        form.fields.len()
            + usize::from(view.form_error.is_some())
            + usize::from(!form.title.is_empty())
            + if item_options {
                view.items
                    .len()
                    .saturating_mul(2)
                    .saturating_sub(usize::from(!view.items.is_empty()))
            } else {
                0
            }
    } else if preview_replaces_list(width, false, view, surface) {
        detail_rows
    } else if !narrow {
        list_height.max(detail_rows)
    } else {
        list_height
    };
    let desired =
        usize::from(HEADER_ROWS) + body_height + notice_lines(surface, width).len() + hints;
    let minimum = HEADER_ROWS + minimum_body_rows(width, false, view, surface);
    let maximum = ((u32::from(frame_height) * 3 / 5) as u16)
        .max(minimum)
        .min(frame_height.saturating_sub(2));
    desired.min(usize::from(maximum)) as u16
}

pub(crate) fn surface_geometry(
    area: Rect,
    detail_area: Option<Rect>,
    view: &SurfaceView,
    surface: &CommandSurface,
) -> SurfaceGeometry {
    let header_rows = (HEADER_ROWS - u16::from(surface.painted_page)).min(area.height);
    let footer_budget = area.height.saturating_sub(
        header_rows + minimum_body_rows(area.width, detail_area.is_some(), view, surface),
    );
    let notice_count = (notice_lines(surface, area.width).len() as u16).min(footer_budget);
    let hint_count = chrome::wrap_hint_sentences(area.width, &hint_texts(view))
        .len()
        .min(usize::from(footer_budget.saturating_sub(notice_count))) as u16;
    let hints = Rect::new(area.x, area.bottom() - hint_count, area.width, hint_count);
    let notice = Rect::new(area.x, hints.y - notice_count, area.width, notice_count);
    let content = Rect::new(
        area.x,
        area.y + header_rows,
        area.width,
        notice.y.saturating_sub(area.y + header_rows),
    );
    let (list, detail) = if surface.form.is_some() {
        (Rect::default(), detail_area.unwrap_or_default())
    } else if let Some(detail) = detail_area {
        (
            content,
            if has_selected_detail(view, surface) {
                detail
            } else {
                Rect::default()
            },
        )
    } else if preview_replaces_list(area.width, detail_area.is_some(), view, surface) {
        (Rect::default(), content)
    } else if !narrow_detail_placement(area.width, false, surface.kind)
        && has_selected_detail(view, surface)
    {
        let split = (u32::from(content.width) * 55 / 100) as u16;
        (
            Rect::new(
                content.x,
                content.y,
                split.saturating_sub(1),
                content.height,
            ),
            Rect::new(
                content.x + split,
                content.y,
                content.width - split,
                content.height,
            ),
        )
    } else {
        (content, Rect::default())
    };
    let (first_item, rows) = if list.is_empty() {
        (surface.scroll, Vec::new())
    } else {
        list_window(
            &view.items,
            surface.selected,
            surface.scroll,
            list.height,
            usize::MAX,
            surface.kind == SurfaceKind::Schedule,
        )
    };
    SurfaceGeometry {
        area,
        content,
        list,
        detail,
        notice,
        hints,
        rows,
        first_item,
        tabs: Vec::new(),
        detail_rows: 0,
        item_ids: view.items.iter().map(|item| item.id.clone()).collect(),
    }
}

pub(crate) fn surface_hit_index(
    geometry: &SurfaceGeometry,
    column: u16,
    row: u16,
) -> Option<usize> {
    if !geometry.list.contains(Position::new(column, row)) {
        return None;
    }
    let row = row - geometry.list.y;
    geometry.rows.iter().find_map(|entry| match *entry {
        ListRow::Item {
            item, row: start, ..
        } if (start..entry.bottom()).contains(&row) => Some(item),
        _ => None,
    })
}

pub(crate) fn render_command_surface(
    frame: &mut Frame,
    area: Rect,
    detail_area: Option<Rect>,
    view: &SurfaceView,
    surface: &CommandSurface,
    theme: &Theme,
    focused: bool,
) -> SurfaceGeometry {
    let mut geometry = surface_geometry(area, detail_area, view, surface);
    let tabs: Vec<_> = view.tabs.iter().map(String::as_str).collect();
    geometry.tabs = tab_hit_areas(area, view, u16::from(!surface.painted_page));
    geometry.detail_rows = detail_row_count(view, surface, geometry.detail.width);
    for (row, line) in [
        chrome::rule_line(theme, area.width, focused),
        match &view.title_note {
            Some(note) if tabs.is_empty() => {
                chrome::surface_title_with_note(theme, &view.title, note, area.width)
            }
            Some(note) => chrome::surface_tabs_with_note(
                theme,
                &view.title,
                &tabs,
                surface.tab,
                note,
                area.width,
            ),
            None => chrome::surface_title_line(theme, &view.title, &tabs, surface.tab, area.width),
        },
        if view.search_placeholder.is_empty() {
            Line::default()
        } else {
            chrome::search_line(
                theme,
                &surface.query,
                &view.search_placeholder,
                surface.query_cursor,
                focused && surface.form.is_none(),
                area.width,
            )
        },
    ]
    .into_iter()
    .skip(usize::from(surface.painted_page))
    .enumerate()
    .take(usize::from(area.height))
    {
        frame.render_widget(line, Rect::new(area.x, area.y + row as u16, area.width, 1));
    }
    if let Some(form) = &surface.form {
        render_form(
            frame,
            detail_area.unwrap_or(geometry.content),
            form,
            &view.items,
            view.form_error.as_deref(),
            theme,
            detail_area.is_some(),
        );
    } else {
        if !geometry.list.is_empty() && view.items.is_empty() {
            frame.render_widget(
                Paragraph::new(view.empty_text.as_str())
                    .style(theme.muted_style())
                    .wrap(Wrap { trim: true }),
                geometry.list,
            );
        }
        for row in &geometry.rows {
            let list = geometry.list;
            match *row {
                ListRow::Group { item, row } => {
                    let title = view.items[item].group.as_deref().unwrap_or_default();
                    frame.render_widget(
                        chrome::group_line(theme, title),
                        Rect::new(list.x, list.y + row, list.width, 1),
                    );
                }
                ListRow::Item { item, row, height } => {
                    let lines = surface_item_lines(
                        theme,
                        &view.items[item],
                        item == surface.selected,
                        list.width,
                    );
                    frame.render_widget(
                        Paragraph::new(Vec::from(lines)),
                        Rect::new(list.x, list.y + row, list.width, height),
                    );
                }
            }
        }
        if !geometry.detail.is_empty() && surface.kind == SurfaceKind::Rewind {
            frame.render_widget(
                Paragraph::new(view.detail.clone()).scroll((surface.detail_scroll, 0)),
                geometry.detail,
            );
        } else if !geometry.detail.is_empty() && scheduled_task_detail(view, surface) {
            let lines: Vec<_> = scheduled_detail_lines(view, geometry.detail.width)
                .into_iter()
                .map(Line::from)
                .collect();
            frame.render_widget(
                Paragraph::new(lines).scroll((surface.detail_scroll, 0)),
                geometry.detail,
            );
        } else if !geometry.detail.is_empty() {
            let mut detail_lines: Vec<_> = view
                .detail
                .iter()
                .flat_map(|line| {
                    wrap_to_display_width(&line.to_string(), usize::from(geometry.detail.width))
                })
                .map(Line::from)
                .collect();
            if detail_lines.len() > usize::from(geometry.detail.height)
                && let Some(last) = detail_lines.last_mut()
            {
                *last = Line::from(truncate_to_display_width(
                    &format!("{}…", last),
                    usize::from(geometry.detail.width),
                ));
            }
            frame.render_widget(
                Paragraph::new(detail_lines)
                    .scroll((surface.detail_scroll, 0))
                    .wrap(Wrap { trim: true }),
                geometry.detail,
            );
        }
    }
    if !geometry.notice.is_empty() {
        let lines = notice_lines(surface, area.width)
            .into_iter()
            .map(|text| Line::styled(text, theme.muted_style()))
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), geometry.notice);
    }
    frame.render_widget(
        Paragraph::new(chrome::hint_sentences(theme, area.width, &hint_texts(view))),
        geometry.hints,
    );
    geometry
}

fn tab_hit_areas(area: Rect, view: &SurfaceView, title_row: u16) -> Vec<(Rect, usize)> {
    let tabs_width: usize = view
        .tabs
        .iter()
        .map(|tab| UnicodeWidthStr::width(tab.as_str()) + 2)
        .sum();
    if view.tabs.is_empty()
        || UnicodeWidthStr::width(view.title.as_str()) + tabs_width > usize::from(area.width)
    {
        return Vec::new();
    }
    let mut x = area.x + UnicodeWidthStr::width(view.title.as_str()) as u16 + 2;
    view.tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let width = UnicodeWidthStr::width(tab.as_str()) as u16;
            let rect = Rect::new(x, area.y + title_row, width, 1);
            x += width + 2;
            (rect, index)
        })
        .collect()
}

pub(crate) fn surface_tab_hit(geometry: &SurfaceGeometry, column: u16, row: u16) -> Option<usize> {
    geometry
        .tabs
        .iter()
        .find_map(|(area, tab)| area.contains(Position::new(column, row)).then_some(*tab))
}

pub(crate) fn surface_item_id(geometry: &SurfaceGeometry, index: usize) -> Option<&str> {
    geometry.item_ids.get(index).map(String::as_str)
}

pub(crate) fn surface_item_lines(
    theme: &Theme,
    item: &SurfaceItem,
    selected: bool,
    width: u16,
) -> [Line<'static>; 2] {
    let marker = item.marker.map(|marker| {
        let style = match marker {
            ItemMarker::Ok => Style::default().fg(theme.success),
            ItemMarker::Warning => Style::default().fg(theme.warning),
            ItemMarker::Off => theme.muted_style(),
            ItemMarker::Running => theme.accent_style(),
        };
        chrome::surface_item_marker(style)
    });
    chrome::item_lines(theme, selected, marker, &item.title, &item.meta, width)
}

pub(crate) fn render_form(
    frame: &mut Frame,
    area: Rect,
    form: &SurfaceForm,
    items: &[SurfaceItem],
    error: Option<&str>,
    theme: &Theme,
    wrap_choices: bool,
) {
    let mut lines = Vec::new();
    let required = 1 + u16::from(error.is_some());
    if !form.title.is_empty() && area.height > required {
        lines.push(chrome::surface_title_line(
            theme,
            &form.title,
            &[],
            0,
            area.width,
        ));
    }
    let capacity =
        usize::from(area.height).saturating_sub(lines.len() + usize::from(error.is_some()));
    let start = form.focus.saturating_sub(capacity.saturating_sub(1));
    for (index, field) in form.fields.iter().enumerate().skip(start).take(capacity) {
        if index == 0
            && !items.is_empty()
            && let FormFieldKind::Choice {
                selected,
                layout: ChoiceLayout::Items,
                ..
            } = field.kind
        {
            let reserved = if form.focus == 0 {
                form.fields
                    .len()
                    .saturating_sub(1)
                    .min(capacity.saturating_sub(2))
            } else {
                form.fields.len().saturating_sub(1)
            };
            let visible = capacity.saturating_sub(reserved) / 2;
            if visible > 0 {
                let first = selected.saturating_add(1).saturating_sub(visible);
                for (row, item) in items.iter().enumerate().skip(first).take(visible) {
                    let mut item_lines = surface_item_lines(
                        theme,
                        item,
                        row == selected && form.focus == 0,
                        area.width,
                    );
                    if matches!(item.marker, Some(ItemMarker::Off)) {
                        for line in &mut item_lines {
                            line.style = theme.muted_style();
                        }
                    }
                    lines.extend(item_lines);
                }
                continue;
            }
        }
        if wrap_choices
            && let FormFieldKind::Choice {
                options,
                selected,
                layout: ChoiceLayout::Inline,
            } = &field.kind
            && field.label.width()
                + 4
                + options
                    .iter()
                    .map(|option| option.width() + 4)
                    .sum::<usize>()
                    .saturating_sub(2)
                > usize::from(area.width)
        {
            lines.push(
                chrome::item_lines(
                    theme,
                    index == form.focus,
                    None,
                    &field.label,
                    &[],
                    area.width,
                )[0]
                .clone(),
            );
            for (choice, option) in options.iter().enumerate() {
                let mark = if choice == *selected { '●' } else { '○' };
                lines.push(
                    chrome::item_lines(
                        theme,
                        false,
                        None,
                        &format!("  {mark} {option}"),
                        &[],
                        area.width,
                    )[0]
                    .clone(),
                );
            }
            if index == form.focus
                && let Some(error) = error
            {
                lines.push(Line::styled(
                    truncate_to_display_width(error, usize::from(area.width)),
                    theme.muted_style(),
                ));
            }
            continue;
        }
        let inline_value;
        let value = match &field.kind {
            FormFieldKind::Text {
                value, placeholder, ..
            } if value.is_empty() => placeholder.as_str(),
            FormFieldKind::Text { masked: true, .. } => "••••••••",
            FormFieldKind::Text { value, .. } if field.label == "Arguments" => {
                inline_value = crate::surfaces::mcp::display_argument_input(value);
                inline_value.as_str()
            }
            FormFieldKind::Text { value, .. } => value
                .split_once('\n')
                .map_or(value.as_str(), |(first, _)| first),
            FormFieldKind::Choice {
                options,
                selected,
                layout: ChoiceLayout::Inline,
            } => {
                inline_value = options
                    .iter()
                    .enumerate()
                    .map(|(index, option)| {
                        format!("{} {option}", if index == *selected { '●' } else { '○' })
                    })
                    .collect::<Vec<_>>()
                    .join("  ");
                inline_value.as_str()
            }
            FormFieldKind::Choice {
                options, selected, ..
            } => options.get(*selected).map_or("", String::as_str),
            FormFieldKind::Toggle { on } => {
                if *on {
                    "On"
                } else {
                    "Off"
                }
            }
        };
        let [line, _] = chrome::item_lines(
            theme,
            index == form.focus,
            None,
            &format!("{}  {value}", field.label),
            &[],
            area.width,
        );
        lines.push(line);
        if index == form.focus
            && let Some(error) = error
        {
            lines.push(Line::styled(
                truncate_to_display_width(error, usize::from(area.width)),
                theme.muted_style(),
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

pub(crate) fn render_confirm(
    frame: &mut Frame,
    confirm: &ConfirmRequest,
    scroll: usize,
    theme: &Theme,
) -> bool {
    let frame_area = frame.area();
    let width = frame_area.width.saturating_sub(4).clamp(1, 72);
    let inner_width = width.saturating_sub(4);
    let mut lines: Vec<_> = confirm
        .body
        .first()
        .map(|target| {
            Line::styled(
                truncate_to_display_width(target, usize::from(inner_width)),
                Style::default().fg(theme.text),
            )
        })
        .into_iter()
        .collect();
    let mut body_lines: Vec<_> = confirm
        .body
        .iter()
        .skip(1)
        .flat_map(|line| wrap_to_display_width(line, usize::from(inner_width)))
        .map(|line| Line::styled(line, Style::default().fg(theme.text)))
        .collect();
    let hints = chrome::hint_sentences(theme, inner_width, &["Enter to confirm", "Esc to cancel"]);
    let label_rows = usize::from(!confirm.confirm_label.is_empty());
    let available_height = usize::from(frame_area.height.saturating_sub(2));
    let body_budget = available_height.saturating_sub(2 + lines.len() + label_rows + hints.len());
    if body_lines.len() > body_budget {
        let offset = scroll.min(body_lines.len() - body_budget);
        body_lines.drain(..offset);
        body_lines.truncate(body_budget);
        if let Some(last) = body_lines.last_mut() {
            let text = last.to_string();
            *last = Line::styled(
                truncate_to_display_width(&format!("{text}…"), usize::from(inner_width)),
                Style::default().fg(theme.text),
            );
        }
    }
    lines.extend(body_lines);
    if !confirm.confirm_label.is_empty() {
        lines.push(
            chrome::item_lines(theme, true, None, &confirm.confirm_label, &[], inner_width)[0]
                .clone(),
        );
    }
    let hints_fit = !hints.is_empty()
        && hints
            .iter()
            .all(|line| line.width() <= usize::from(inner_width));
    lines.extend(hints);
    let area = chrome::dialog_rect(
        frame_area,
        width,
        lines.len().min(usize::from(u16::MAX)) as u16,
        frame_area.height,
    );
    frame.render_widget(Clear, area);
    let block = chrome::panel_block(theme, &confirm.title, theme.border);
    let inner = block.inner(area);
    let armed =
        usize::from(inner.height) >= lines.len() && inner_width > 2 && label_rows == 1 && hints_fit;
    frame.render_widget(Paragraph::new(lines).block(block), area);
    armed
}
