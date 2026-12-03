#[cfg(test)]
use std::cell::Cell;
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    mem,
    time::{Duration, Instant},
};

use ratatui::layout::HorizontalAlignment;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::text::{Line, Span, StyledGrapheme};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::chrome::{GUTTER_CONTINUATION, GUTTER_WIDTH};
use crate::selection::{SelectionPos, TranscriptSelection, slice_row_by_columns};
use crate::terminal_capabilities::TerminalColorLevel;
use crate::theme::Theme;
use crate::transcript_search::{SearchQuery, TranscriptLineIdentity, TranscriptSearchMatch};
use crate::transcript_state::ChatMessage;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Clone, Copy, Debug)]
struct StyleRun {
    start: usize,
    style: Style,
}

#[derive(Clone, Debug)]
struct CompactWrappedLine {
    text: String,
    row_boundaries: Vec<usize>,
    /// Whitespace the word-wrapper dropped at each row boundary
    /// (`wrap_gaps[i]` sits between row `i` and row `i + 1`). Rendering never
    /// shows it, but clipboard extraction re-inserts it so soft-wrapped prose
    /// copies as "foo bar", not "foobar".
    wrap_gaps: Vec<String>,
    /// Blank columns drawn before every row after the first, so a wrapped
    /// line hangs under its first content column instead of restarting at
    /// the left edge (see `hanging_indent`). Presentation only: `text` never
    /// holds these blanks, so copy, search and selection read the logical
    /// line as written and only shift their screen columns by it.
    continuation_indent: u16,
    style_runs: Vec<StyleRun>,
    alignment: Option<HorizontalAlignment>,
}

impl CompactWrappedLine {
    fn new(alignment: Option<HorizontalAlignment>) -> Self {
        Self {
            text: String::new(),
            row_boundaries: vec![0],
            wrap_gaps: Vec::new(),
            continuation_indent: 0,
            style_runs: Vec::new(),
            alignment,
        }
    }

    fn note_gap(&mut self, symbol: &str) {
        if let Some(last) = self.wrap_gaps.last_mut() {
            last.push_str(symbol);
        }
    }

    fn push_row(&mut self, graphemes: Vec<StyledGrapheme<'_>>) {
        for grapheme in graphemes {
            if self
                .style_runs
                .last()
                .is_none_or(|run| run.style != grapheme.style)
            {
                self.style_runs.push(StyleRun {
                    start: self.text.len(),
                    style: grapheme.style,
                });
            }
            self.text.push_str(grapheme.symbol);
        }
        self.row_boundaries.push(self.text.len());
        self.wrap_gaps.push(String::new());
    }

    fn row_count(&self) -> usize {
        self.row_boundaries.len().saturating_sub(1)
    }

    /// Screen columns before `row`'s text: none on the first row, the hang
    /// on every later one.
    fn row_indent(&self, row: usize) -> usize {
        if row == 0 {
            0
        } else {
            usize::from(self.continuation_indent)
        }
    }

    fn materialize_rows(&self, start: usize, end: usize) -> Vec<Line<'static>> {
        let start = start.min(self.row_count());
        let end = end.min(self.row_count()).max(start);
        (start..end)
            .map(|row| {
                let row_start = self.row_boundaries[row];
                let row_end = self.row_boundaries[row + 1];
                let mut spans = Vec::new();
                if row_start < row_end {
                    let mut run_index = self
                        .style_runs
                        .partition_point(|run| run.start <= row_start)
                        .saturating_sub(1);
                    while let Some(run) = self.style_runs.get(run_index) {
                        let next_start = self
                            .style_runs
                            .get(run_index + 1)
                            .map(|next| next.start)
                            .unwrap_or(self.text.len());
                        let segment_start = row_start.max(run.start);
                        let segment_end = row_end.min(next_start);
                        if segment_start < segment_end {
                            spans.push(Span::styled(
                                self.text[segment_start..segment_end].to_owned(),
                                run.style,
                            ));
                        }
                        if next_start >= row_end {
                            break;
                        }
                        run_index += 1;
                    }
                }
                let indent = self.row_indent(row);
                if indent > 0 {
                    spans.insert(0, Span::raw(" ".repeat(indent)));
                }
                let mut line = Line::from(spans);
                line.alignment = self.alignment;
                line
            })
            .collect()
    }
}

/// `line` wrapped as ratatui's `Paragraph` with `Wrap { trim: false }` would,
/// with no hang — the form the tests compare against ratatui. The one
/// difference: trailing whitespace alone on a row takes one row, not two.
#[cfg(test)]
fn wrap_line_ratatui_compatible(line: &Line<'_>, width: u16) -> CompactWrappedLine {
    wrap_line(line, width, 0)
}

/// A transcript line wrapped with its later rows hung under its first
/// content column.
fn wrap_line_hanging(line: &Line<'_>, width: u16) -> CompactWrappedLine {
    wrap_line(line, width, hanging_indent(line, width))
}

pub(crate) fn wrap_styled_line(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    if line.width() <= usize::from(width) {
        return vec![line];
    }
    let wrapped = wrap_line(&line, width, 0);
    wrapped.materialize_rows(0, wrapped.row_count())
}

/// Rows `line` takes once the transcript wraps it at `width`, for a renderer
/// that must choose a message's layout before the cache wraps it.
pub(crate) fn wrapped_row_count(line: &Line<'_>, width: usize) -> usize {
    let width = u16::try_from(width).unwrap_or(u16::MAX);
    wrap_line_hanging(line, width).row_count()
}

fn wrap_line(line: &Line<'_>, width: u16, continuation_indent: u16) -> CompactWrappedLine {
    let mut wrapped = CompactWrappedLine::new(line.alignment);
    if width == 0 {
        return wrapped;
    }
    wrapped.continuation_indent = continuation_indent.min(width - 1);
    let continuation_width = width - wrapped.continuation_indent;
    // Room on the row being filled: the full width for the first row, less
    // the hang for every row after it. With no hang this is plain ratatui.
    let mut row_width = width;

    // This mirrors ratatui 0.29's WordWrapper with trim=false. Paragraph's
    // scroll offset is u16, so exceptionally tall logical lines get a compact
    // row index and only visible rows are materialized as ratatui Lines.
    let mut pending_line: Vec<StyledGrapheme<'_>> = Vec::new();
    let mut pending_word: Vec<StyledGrapheme<'_>> = Vec::new();
    let mut pending_whitespace: VecDeque<StyledGrapheme<'_>> = VecDeque::new();
    let mut line_width = 0u16;
    let mut word_width = 0u16;
    let mut whitespace_width = 0u16;
    let mut non_whitespace_previous = false;
    let mut previous_symbol = "";

    let mut graphemes = line.styled_graphemes(Style::default());
    // What was still pending when a hung line's first row ended, fed through
    // the loop again: it was measured against the wider first row.
    let mut replay: VecDeque<StyledGrapheme<'_>> = VecDeque::new();
    while let Some(grapheme) = replay.pop_front().or_else(|| graphemes.next()) {
        let is_whitespace = grapheme_is_whitespace(&grapheme);
        let symbol_width = grapheme.symbol.width() as u16;
        if symbol_width > row_width {
            continue;
        }

        // ratatui breaks only at blanks; text written without them breaks
        // between its wide characters too.
        let word_found = non_whitespace_previous
            && (is_whitespace || breaks_between(previous_symbol, grapheme.symbol));
        let untrimmed_overflow = pending_line.is_empty()
            && word_width
                .saturating_add(whitespace_width)
                .saturating_add(symbol_width)
                > row_width;

        if word_found || untrimmed_overflow {
            pending_line.extend(pending_whitespace.drain(..));
            line_width = line_width.saturating_add(whitespace_width);
            pending_line.append(&mut pending_word);
            line_width = line_width.saturating_add(word_width);
            whitespace_width = 0;
            word_width = 0;
        }

        let line_full = line_width >= row_width;
        // Counting the incoming symbol keeps a wide one from landing in the
        // last free column and overflowing the row; for a one-column symbol
        // this is ratatui's `>= row_width`.
        let pending_word_overflow = symbol_width > 0
            && line_width
                .saturating_add(whitespace_width)
                .saturating_add(word_width)
                .saturating_add(symbol_width)
                > row_width;

        if line_full || pending_word_overflow {
            let mut remaining_width = row_width.saturating_sub(line_width);
            wrapped.push_row(mem::take(&mut pending_line));
            line_width = 0;
            let narrowed = row_width != continuation_width;
            row_width = continuation_width;

            while let Some(grapheme) = pending_whitespace.front() {
                let grapheme_width = grapheme.symbol.width() as u16;
                if grapheme_width > remaining_width {
                    break;
                }
                whitespace_width = whitespace_width.saturating_sub(grapheme_width);
                remaining_width = remaining_width.saturating_sub(grapheme_width);
                if let Some(dropped) = pending_whitespace.pop_front() {
                    wrapped.note_gap(dropped.symbol);
                }
            }

            if is_whitespace && pending_whitespace.is_empty() {
                wrapped.note_gap(grapheme.symbol);
                non_whitespace_previous = false;
                continue;
            }
            if narrowed {
                // A word begun on the first row can be wider than the rows the
                // hang narrows; lay the pending tail out again at their width
                // so it splits there instead of overflowing a row.
                replay.extend(pending_whitespace.drain(..));
                replay.extend(pending_word.drain(..));
                replay.push_back(grapheme);
                whitespace_width = 0;
                word_width = 0;
                non_whitespace_previous = false;
                continue;
            }
        }

        previous_symbol = grapheme.symbol;
        if is_whitespace {
            whitespace_width = whitespace_width.saturating_add(symbol_width);
            pending_whitespace.push_back(grapheme);
        } else {
            word_width = word_width.saturating_add(symbol_width);
            pending_word.push(grapheme);
        }
        non_whitespace_previous = !is_whitespace;
    }

    // ratatui pushes an empty row here before the trailing whitespace's own
    // row, which trimming needs and `trim: false` does not: it gave a line of
    // spaces two rows.
    pending_line.extend(pending_whitespace);
    pending_line.append(&mut pending_word);
    if !pending_line.is_empty() {
        wrapped.push_row(pending_line);
    }
    if wrapped.row_count() == 0 {
        wrapped.push_row(Vec::new());
    }

    wrapped
}

/// Punctuation a line never starts with, and punctuation a line never ends
/// with (kinsoku), in their full- and half-width forms.
const CLOSING_PUNCTUATION: &str = "，。、；：！？）」』】》〉〕｝］”’…,.;:!?)]}";
const OPENING_PUNCTUATION: &str = "（「『【《〈〔｛［“‘([{";

/// Whether a row may end between two adjacent non-blank graphemes. Blanks
/// aside, only a wide character opens a break: CJK is written without
/// blanks and breaks between any two characters, and an emoji breaks from
/// what surrounds it. Closing punctuation stays with the character before
/// it, opening punctuation with the one after it.
fn breaks_between(previous: &str, current: &str) -> bool {
    (previous.width() > 1 || current.width() > 1)
        && !current
            .chars()
            .next()
            .is_some_and(|ch| CLOSING_PUNCTUATION.contains(ch))
        && !previous
            .chars()
            .next_back()
            .is_some_and(|ch| OPENING_PUNCTUATION.contains(ch))
}

fn grapheme_is_whitespace(grapheme: &StyledGrapheme<'_>) -> bool {
    symbol_is_whitespace(grapheme.symbol)
}

fn symbol_is_whitespace(symbol: &str) -> bool {
    const NBSP: &str = "\u{00a0}";
    const ZWSP: &str = "\u{200b}";

    symbol == ZWSP || (symbol.chars().all(char::is_whitespace) && symbol != NBSP)
}

/// Columns a wrapped line's later rows hang at, so they line up under its
/// first content column instead of restarting at the left edge: its leading
/// whitespace plus up to two marker prefixes, each followed by whitespace —
/// a transcript gutter glyph (`●`, `ℹ`, `│`, `✓`…) and then a list bullet or
/// ordered-list number (`•`, `-`, `12.`). Zero for centred or right-aligned
/// lines, and when the hang would take more than half the width, where
/// squeezing the text into a sliver reads worse than not hanging it.
fn hanging_indent(line: &Line<'_>, width: u16) -> u16 {
    if matches!(
        line.alignment,
        Some(HorizontalAlignment::Center | HorizontalAlignment::Right)
    ) {
        return 0;
    }
    // Only the prefix matters, and a prefix of 64 graphemes is already past
    // the half-width cap on any real terminal.
    let symbols = line
        .styled_graphemes(Style::default())
        .map(|grapheme| grapheme.symbol)
        .take(64)
        .collect::<Vec<_>>();
    let is_space = |index: usize| {
        symbols
            .get(index)
            .is_some_and(|symbol| symbol_is_whitespace(symbol))
    };
    let mut index = 0;
    let mut markers = 0;
    loop {
        while is_space(index) {
            index += 1;
        }
        if markers == 2 {
            break;
        }
        let digits = symbols
            .get(index..)
            .unwrap_or_default()
            .iter()
            .take_while(|symbol| symbol.len() == 1 && symbol.as_bytes()[0].is_ascii_digit())
            .count();
        let marker_end = if digits > 0 {
            symbols
                .get(index + digits)
                .is_some_and(|symbol| *symbol == "." || *symbol == ")")
                .then_some(index + digits + 1)
        } else {
            symbols
                .get(index)
                .is_some_and(|symbol| is_marker_symbol(symbol))
                .then_some(index + 1)
        };
        match marker_end {
            Some(end) if is_space(end) => {
                index = end;
                markers += 1;
            }
            _ => break,
        }
    }
    let columns = symbols[..index]
        .iter()
        .map(|symbol| symbol.width())
        .sum::<usize>();
    let columns = u16::try_from(columns).unwrap_or(u16::MAX);
    if columns.saturating_mul(2) > width {
        0
    } else {
        columns
    }
}

/// Whether a prefix grapheme reads as a glyph rather than the start of a
/// word. The Letterlike Symbols block counts as glyphs although Unicode
/// files most of it as letters: `ℹ` opens every system notice.
fn is_marker_symbol(symbol: &str) -> bool {
    symbol
        .chars()
        .all(|ch| !ch.is_alphanumeric() || ('\u{2100}'..='\u{214f}').contains(&ch))
}

pub(crate) fn viewport_paragraph(lines: Vec<Line<'static>>) -> Paragraph<'static> {
    Paragraph::new(lines)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThemeIdentity {
    border: Color,
    text: Color,
    muted: Color,
    user: Color,
    success: Color,
    warning: Color,
    error: Color,
    approval: Color,
    diff_add: Color,
    diff_remove: Color,
    markdown_h1: Color,
    markdown_h2: Color,
    markdown_h3: Color,
    markdown_inline_code: Color,
    color_level: TerminalColorLevel,
}

impl From<&Theme> for ThemeIdentity {
    fn from(theme: &Theme) -> Self {
        Self {
            border: theme.border,
            text: theme.text,
            muted: theme.muted,
            user: theme.user,
            success: theme.success,
            warning: theme.warning,
            error: theme.error,
            approval: theme.approval,
            diff_add: theme.diff_add,
            diff_remove: theme.diff_remove,
            markdown_h1: theme.markdown_h1,
            markdown_h2: theme.markdown_h2,
            markdown_h3: theme.markdown_h3,
            markdown_inline_code: theme.markdown_inline_code,
            color_level: theme.color_level,
        }
    }
}

#[derive(Clone, Debug)]
struct CachedMessage {
    search_generation: u64,
    searchable: bool,
    revision: u64,
    width: usize,
    theme: ThemeIdentity,
    syntax_theme_revision: u64,
    force_expand: bool,
    spinner_phase: Option<u8>,
    wrapped_lines: Vec<CompactWrappedLine>,
    line_cumulative_heights: Vec<usize>,
    visual_height: usize,
}

struct SearchableLogicalLine {
    text: String,
    boundaries: Vec<(usize, SelectionPos)>,
}

#[derive(Clone, Debug)]
struct CachedSearchEntry {
    generation: u64,
    matches: Vec<TranscriptSearchMatch>,
}

#[derive(Debug, Default)]
struct TranscriptSearchIndex {
    query: Option<SearchQuery>,
    entries: Vec<Option<CachedSearchEntry>>,
}

#[derive(Clone, Copy, Debug)]
struct ReflowWindow {
    first_retained_message: usize,
    requested_scroll: usize,
    visible_height: usize,
}

#[derive(Clone, Copy, Debug)]
struct ReflowAnchor {
    message_index: usize,
    row_within_message: usize,
}

#[derive(Debug)]
struct ReflowSchedule {
    generation: u64,
    pending_indices: BTreeSet<usize>,
    anchor: Option<ReflowAnchor>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TranscriptPrepareOutcome {
    pub(crate) adjusted_scroll: Option<usize>,
}

impl CachedMessage {
    fn matches(
        &self,
        revision: u64,
        width: usize,
        theme: ThemeIdentity,
        syntax_theme_revision: u64,
        force_expand: bool,
        spinner_phase: Option<u8>,
    ) -> bool {
        self.revision == revision
            && self.width == width
            && self.theme == theme
            && self.syntax_theme_revision == syntax_theme_revision
            && self.force_expand == force_expand
            && self.spinner_phase == spinner_phase
    }

    fn patch_spinner(
        &mut self,
        revision: u64,
        width: usize,
        theme: ThemeIdentity,
        syntax_theme_revision: u64,
        force_expand: bool,
        spinner_phase: Option<u8>,
    ) -> bool {
        let Some(spinner_phase) = spinner_phase else {
            return false;
        };
        if self.revision != revision
            || self.width != width
            || self.theme != theme
            || self.syntax_theme_revision != syntax_theme_revision
            || self.force_expand != force_expand
            || self.spinner_phase.is_none()
            || self.spinner_phase == Some(spinner_phase)
        {
            return false;
        }

        let Some(content) = self.wrapped_lines.first_mut().map(|line| &mut line.text) else {
            return false;
        };
        // Tool-call rows open with `GUTTER_CONTINUATION` (see `append_message_lines`'s
        // `ToolCall` arm) immediately followed by the spinner glyph, so the glyph always
        // starts at byte offset `GUTTER_WIDTH`.
        let Some(old_icon) = content
            .get(GUTTER_WIDTH..)
            .and_then(|rest| rest.chars().next())
        else {
            return false;
        };
        let icon_end = GUTTER_WIDTH + old_icon.len_utf8();
        if content.get(..GUTTER_WIDTH) != Some(GUTTER_CONTINUATION)
            || !SPINNER_FRAMES.contains(&content.get(GUTTER_WIDTH..icon_end).unwrap_or_default())
        {
            return false;
        }
        content.replace_range(
            GUTTER_WIDTH..icon_end,
            SPINNER_FRAMES[spinner_phase as usize % SPINNER_FRAMES.len()],
        );
        self.spinner_phase = Some(spinner_phase);
        true
    }
}

#[derive(Debug, Default)]
pub(crate) struct TranscriptRenderCache {
    entries: Vec<Option<CachedMessage>>,
    cumulative_heights: Vec<usize>,
    dirty_indices: BTreeSet<usize>,
    spinner_indices: BTreeSet<usize>,
    prepared_width: Option<usize>,
    prepared_theme: Option<ThemeIdentity>,
    prepared_syntax_theme_revision: Option<u64>,
    prepared_force_expand: Option<bool>,
    prepared_spinner_phase: Option<u8>,
    content_generation: u64,
    next_search_generation: u64,
    search_index: RefCell<TranscriptSearchIndex>,
    reflow_generation: u64,
    reflow_schedule: Option<ReflowSchedule>,
    #[cfg(test)]
    last_prepare_visited: usize,
    #[cfg(test)]
    last_search_lines_visited: Cell<usize>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TranscriptRenderContext<'a> {
    width: usize,
    theme: &'a Theme,
    syntax_theme_revision: u64,
    tick: u64,
    force_expand: bool,
    reflow_window: Option<ReflowWindow>,
    reflow_entry_budget: Option<usize>,
}

impl<'a> TranscriptRenderContext<'a> {
    pub(crate) fn new(theme: &'a Theme, width: usize, tick: u64, force_expand: bool) -> Self {
        Self {
            width,
            theme,
            syntax_theme_revision: theme.syntax_theme_revision,
            tick,
            force_expand,
            reflow_window: None,
            reflow_entry_budget: None,
        }
    }

    pub(crate) fn with_reflow_window(
        mut self,
        first_retained_message: usize,
        requested_scroll: usize,
        visible_height: usize,
    ) -> Self {
        self.reflow_window = Some(ReflowWindow {
            first_retained_message,
            requested_scroll,
            visible_height,
        });
        self
    }

    #[cfg(test)]
    fn with_reflow_entry_budget(mut self, entry_budget: usize) -> Self {
        self.reflow_entry_budget = Some(entry_budget);
        self
    }

    #[cfg(test)]
    fn with_syntax_theme_revision(mut self, syntax_theme_revision: u64) -> Self {
        self.syntax_theme_revision = syntax_theme_revision;
        self
    }
}

#[derive(Debug, Default)]
pub(crate) struct TranscriptViewport {
    pub lines: Vec<Line<'static>>,
    pub total_height: usize,
    pub scroll_offset: usize,
    /// Absolute visual row (cache space) of the first rendered line; anchors
    /// screen coordinates to content space for mouse selection.
    pub base_row: usize,
    #[cfg(test)]
    pub first_message: usize,
    #[cfg(test)]
    pub last_message: usize,
    #[cfg(test)]
    pub rendered_message_count: usize,
}

impl TranscriptRenderCache {
    pub(crate) fn message_row_range(&self, message_index: usize) -> Option<std::ops::Range<usize>> {
        let start = *self.cumulative_heights.get(message_index)?;
        let end = *self
            .cumulative_heights
            .get(message_index.saturating_add(1))?;
        Some(start..end)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn populated_len(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_some()).count()
    }

    #[cfg(test)]
    fn oversized_storage_segments(&self, message_index: usize, line_index: usize) -> usize {
        self.entries
            .get(message_index)
            .and_then(Option::as_ref)
            .and_then(|entry| entry.wrapped_lines.get(line_index))
            .map(|line| line.style_runs.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn last_prepare_visited(&self) -> usize {
        self.last_prepare_visited
    }

    #[cfg(test)]
    pub(crate) fn last_search_lines_visited(&self) -> usize {
        self.last_search_lines_visited.get()
    }

    pub fn clear(&mut self) {
        let next_generation = next_generation(self.content_generation);
        *self = Self {
            content_generation: next_generation,
            ..Self::default()
        };
    }

    pub(crate) fn content_generation(&self) -> u64 {
        self.content_generation
    }

    fn bump_content_generation(&mut self) {
        self.content_generation = next_generation(self.content_generation);
    }

    pub(crate) fn search(
        &self,
        first_retained_message: usize,
        query: &SearchQuery,
    ) -> Vec<TranscriptSearchMatch> {
        #[cfg(test)]
        self.last_search_lines_visited.set(0);
        if query.is_empty() {
            return Vec::new();
        }
        let mut search_index = self.search_index.borrow_mut();
        if search_index.query.as_ref() != Some(query) {
            search_index.query = Some(query.clone());
            search_index.entries.clear();
        }
        search_index
            .entries
            .resize_with(self.entries.len(), || None);

        let mut matches = Vec::new();
        for message_index in first_retained_message.min(self.entries.len())..self.entries.len() {
            let Some(cached) = self.entries[message_index]
                .as_ref()
                .filter(|entry| entry.searchable)
            else {
                search_index.entries[message_index] = None;
                continue;
            };
            let needs_scan = search_index.entries[message_index]
                .as_ref()
                .is_none_or(|entry| entry.generation != cached.search_generation);
            if needs_scan {
                let mut entry_matches = Vec::new();
                for (line_index, wrapped) in cached.wrapped_lines.iter().enumerate() {
                    #[cfg(test)]
                    self.last_search_lines_visited
                        .set(self.last_search_lines_visited.get() + 1);
                    let line_start = cached
                        .line_cumulative_heights
                        .get(line_index)
                        .copied()
                        .unwrap_or_default();
                    let searchable = searchable_logical_line(
                        wrapped,
                        line_start,
                        line_index == 0 && cached.spinner_phase.is_some(),
                    );
                    for byte_range in query.find_ranges(&searchable.text) {
                        let Ok(start_index) = searchable
                            .boundaries
                            .binary_search_by_key(&byte_range.start, |(byte, _)| *byte)
                        else {
                            continue;
                        };
                        let Ok(end_index) = searchable
                            .boundaries
                            .binary_search_by_key(&byte_range.end, |(byte, _)| *byte)
                        else {
                            continue;
                        };
                        entry_matches.push(TranscriptSearchMatch::new(
                            searchable.boundaries[start_index].1,
                            searchable.boundaries[end_index].1,
                            TranscriptLineIdentity {
                                message_revision: cached.revision,
                                line_index,
                            },
                            byte_range,
                        ));
                    }
                }
                search_index.entries[message_index] = Some(CachedSearchEntry {
                    generation: cached.search_generation,
                    matches: entry_matches,
                });
            }

            let message_start = self
                .cumulative_heights
                .get(message_index)
                .copied()
                .unwrap_or_default();
            if let Some(entry) = search_index.entries[message_index].as_ref() {
                for found in &entry.matches {
                    let mut found = found.clone();
                    found.start.row = found.start.row.saturating_add(message_start);
                    found.end.row = found.end.row.saturating_add(message_start);
                    matches.push(found);
                }
            }
        }
        matches
    }

    pub(crate) fn reveal_offset(
        &self,
        first_retained_message: usize,
        current_offset: usize,
        visible_height: usize,
        found: &TranscriptSearchMatch,
    ) -> usize {
        let live_start = first_retained_message.min(self.entries.len());
        let base_height = self
            .cumulative_heights
            .get(live_start)
            .copied()
            .unwrap_or_default();
        let absolute_total = self.cumulative_heights.last().copied().unwrap_or_default();
        let total_height = absolute_total.saturating_sub(base_height);
        let max_scroll = total_height.saturating_sub(visible_height);
        let current = current_offset.min(max_scroll);
        if visible_height == 0 {
            return current;
        }

        let visible_start = base_height.saturating_add(current);
        let visible_end = visible_start.saturating_add(visible_height);
        let match_start = found.start.row;
        let match_end = found.last_covered_row();
        let target = if match_start < visible_start {
            match_start.saturating_sub(base_height)
        } else if match_end >= visible_end {
            match_end
                .saturating_add(1)
                .saturating_sub(visible_height)
                .saturating_sub(base_height)
        } else {
            current
        };
        target.min(max_scroll)
    }

    pub fn reconcile_len(&mut self, len: usize) {
        if self.entries.len() == len {
            return;
        }
        if len < self.entries.len() {
            self.entries.truncate(len);
            self.dirty_indices.retain(|index| *index < len);
            self.spinner_indices.retain(|index| *index < len);
            self.reset_reflow_after_structural_change();
            self.rebuild_cumulative_heights();
            return;
        }
        if self.cumulative_heights.is_empty() {
            self.cumulative_heights.push(0);
        }
        while self.entries.len() < len {
            let index = self.entries.len();
            self.entries.push(None);
            self.dirty_indices.insert(index);
            self.cumulative_heights
                .push(self.cumulative_heights.last().copied().unwrap_or_default());
        }
    }

    pub fn truncate(&mut self, len: usize) {
        let changed = len < self.entries.len();
        self.entries.truncate(len);
        self.dirty_indices.retain(|index| *index < len);
        self.spinner_indices.retain(|index| *index < len);
        if changed {
            self.reset_reflow_after_structural_change();
        }
        self.rebuild_cumulative_heights();
        if changed {
            self.bump_content_generation();
        }
    }

    pub fn retain(&mut self, keep: &[bool]) {
        let original_len = self.entries.len();
        let old_entries = mem::take(&mut self.entries);
        let old_dirty = mem::take(&mut self.dirty_indices);
        let old_spinners = mem::take(&mut self.spinner_indices);
        self.entries.reserve(old_entries.len().min(keep.len()));

        let mut predecessor_dropped = false;
        for (old_index, entry) in old_entries.into_iter().enumerate() {
            if !keep.get(old_index).copied().unwrap_or(false) {
                predecessor_dropped = true;
                continue;
            }
            let new_index = self.entries.len();
            // A message's leading blank row and (for `AssistantChunk`) its
            // role glyph are decided from whichever message immediately
            // precedes it (see `leading_blank`/`first_of_turn` in `ui.rs`).
            // If that predecessor was just dropped, this survivor's cached
            // lines can be stale even though nothing about the message
            // itself changed — `revision`/`width`/`theme` all still match,
            // so `prepare_entry`'s cache check alone would keep the stale
            // render. Treat it like an unbuilt entry so it is rebuilt
            // against its new (current) predecessor.
            let entry = if mem::take(&mut predecessor_dropped) {
                None
            } else {
                entry
            };
            if old_dirty.contains(&old_index) || entry.is_none() {
                self.dirty_indices.insert(new_index);
            }
            if old_spinners.contains(&old_index) {
                self.spinner_indices.insert(new_index);
            }
            self.entries.push(entry);
        }
        if self.entries.len() != original_len {
            self.reset_reflow_after_structural_change();
        }
        self.rebuild_cumulative_heights();
        if self.entries.len() != original_len {
            self.bump_content_generation();
        }
    }

    pub fn invalidate(&mut self, index: usize) {
        if index < self.entries.len() {
            self.dirty_indices.insert(index);
        }
    }

    pub fn prepare<F>(
        &mut self,
        messages: &[ChatMessage],
        revisions: &[u64],
        context: TranscriptRenderContext<'_>,
        mut build_message: F,
    ) -> TranscriptPrepareOutcome
    where
        F: FnMut(usize, &ChatMessage, &Theme, usize, u64, bool) -> Vec<Line<'static>>,
    {
        let TranscriptRenderContext {
            width,
            theme,
            syntax_theme_revision,
            tick,
            force_expand,
            reflow_window,
            reflow_entry_budget,
        } = context;
        let width = width.max(1);
        let theme_identity = ThemeIdentity::from(theme);
        self.reconcile_len(messages.len());
        let layout_changed = self.prepared_width != Some(width)
            || self.prepared_theme != Some(theme_identity)
            || self.prepared_syntax_theme_revision != Some(syntax_theme_revision)
            || self.prepared_force_expand != Some(force_expand);
        if layout_changed {
            let can_schedule = self.prepared_width.is_some()
                && self.entries.iter().any(Option::is_some)
                && reflow_window.is_some();
            if can_schedule {
                self.reflow_generation = next_generation(self.reflow_generation);
                self.reflow_schedule = Some(ReflowSchedule {
                    generation: self.reflow_generation,
                    pending_indices: (0..messages.len()).collect(),
                    anchor: reflow_window.and_then(|window| self.reflow_anchor(window)),
                });
            } else {
                self.dirty_indices.extend(0..messages.len());
                self.reflow_schedule = None;
            }
            self.prepared_width = Some(width);
            self.prepared_theme = Some(theme_identity);
            self.prepared_syntax_theme_revision = Some(syntax_theme_revision);
            self.prepared_force_expand = Some(force_expand);
        }
        let spinner_phase = ((tick / 2) % 10) as u8;
        if self.prepared_spinner_phase != Some(spinner_phase) {
            self.dirty_indices
                .extend(self.spinner_indices.iter().copied());
            self.prepared_spinner_phase = Some(spinner_phase);
        }
        let mut immediate_indices = mem::take(&mut self.dirty_indices);
        if let (Some(schedule), Some(window)) = (&self.reflow_schedule, reflow_window) {
            debug_assert_eq!(schedule.generation, self.reflow_generation);
            let visible = self.visible_message_range(window);
            immediate_indices.extend(
                schedule
                    .pending_indices
                    .range(visible.0..visible.1)
                    .copied(),
            );
        }
        let mut first_height_change: Option<usize> = None;
        let mut rebuilt_any = false;
        #[cfg(test)]
        {
            self.last_prepare_visited = 0;
        }

        for index in immediate_indices {
            let (height_changed, rebuilt) = self.prepare_entry(
                index,
                messages,
                revisions,
                theme,
                width,
                syntax_theme_revision,
                tick,
                force_expand,
                theme_identity,
                &mut build_message,
            );
            if height_changed {
                first_height_change = Some(
                    first_height_change
                        .map(|earliest| earliest.min(index))
                        .unwrap_or(index),
                );
            }
            rebuilt_any |= rebuilt;
            if let Some(schedule) = &mut self.reflow_schedule {
                schedule.pending_indices.remove(&index);
            }
        }

        const DEFAULT_REFLOW_ENTRY_BUDGET: usize = 64;
        let reflow_started = Instant::now();
        let reflow_entry_budget = reflow_entry_budget.unwrap_or(DEFAULT_REFLOW_ENTRY_BUDGET);
        let mut budgeted_entries = 0usize;
        loop {
            if budgeted_entries >= reflow_entry_budget
                || (budgeted_entries > 0 && reflow_started.elapsed() >= Duration::from_millis(5))
            {
                break;
            }
            let Some(index) = self
                .reflow_schedule
                .as_ref()
                .and_then(|schedule| schedule.pending_indices.first().copied())
            else {
                break;
            };
            let (height_changed, rebuilt) = self.prepare_entry(
                index,
                messages,
                revisions,
                theme,
                width,
                syntax_theme_revision,
                tick,
                force_expand,
                theme_identity,
                &mut build_message,
            );
            if height_changed {
                first_height_change = Some(
                    first_height_change
                        .map(|earliest| earliest.min(index))
                        .unwrap_or(index),
                );
            }
            rebuilt_any |= rebuilt;
            budgeted_entries += 1;
            if let Some(schedule) = &mut self.reflow_schedule {
                schedule.pending_indices.remove(&index);
            }
        }

        if self.cumulative_heights.len() != self.entries.len() + 1 {
            first_height_change = Some(0);
        }
        if let Some(index) = first_height_change {
            self.rebuild_cumulative_heights_from(index);
        }
        if rebuilt_any {
            self.bump_content_generation();
        }
        let adjusted_scroll = self
            .reflow_schedule
            .as_ref()
            .and_then(|schedule| schedule.anchor)
            .and_then(|anchor| reflow_window.map(|window| self.scroll_for_anchor(window, anchor)));
        if self
            .reflow_schedule
            .as_ref()
            .is_some_and(|schedule| schedule.pending_indices.is_empty())
        {
            self.reflow_schedule = None;
        }
        TranscriptPrepareOutcome { adjusted_scroll }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_entry<F>(
        &mut self,
        index: usize,
        messages: &[ChatMessage],
        revisions: &[u64],
        theme: &Theme,
        width: usize,
        syntax_theme_revision: u64,
        tick: u64,
        force_expand: bool,
        theme_identity: ThemeIdentity,
        build_message: &mut F,
    ) -> (bool, bool)
    where
        F: FnMut(usize, &ChatMessage, &Theme, usize, u64, bool) -> Vec<Line<'static>>,
    {
        let Some(message) = messages.get(index) else {
            return (false, false);
        };
        #[cfg(test)]
        {
            self.last_prepare_visited += 1;
        }
        let revision = revisions.get(index).copied().unwrap_or_default();
        let spinner_phase = message_spinner_phase(message, tick);
        if self.entries[index].as_mut().is_some_and(|cached| {
            cached.patch_spinner(
                revision,
                width,
                theme_identity,
                syntax_theme_revision,
                force_expand,
                spinner_phase,
            )
        }) {
            return (false, false);
        }
        if self.entries[index].as_ref().is_some_and(|cached| {
            cached.matches(
                revision,
                width,
                theme_identity,
                syntax_theme_revision,
                force_expand,
                spinner_phase,
            )
        }) {
            return (false, false);
        }

        let lines = build_message(index, message, theme, width, tick, force_expand);
        let ratatui_width = width.min(u16::MAX as usize) as u16;
        let wrapped_lines = lines
            .iter()
            .map(|line| wrap_line_hanging(line, ratatui_width))
            .collect::<Vec<_>>();
        let mut line_cumulative_heights: Vec<usize> = Vec::with_capacity(wrapped_lines.len() + 1);
        line_cumulative_heights.push(0);
        for line in &wrapped_lines {
            let next = line_cumulative_heights
                .last()
                .copied()
                .unwrap_or_default()
                .saturating_add(line.row_count());
            line_cumulative_heights.push(next);
        }
        let visual_height = line_cumulative_heights.last().copied().unwrap_or_default();
        if spinner_phase.is_some() {
            self.spinner_indices.insert(index);
        } else {
            self.spinner_indices.remove(&index);
        }
        let height_changed = self.entries[index]
            .as_ref()
            .is_none_or(|cached| cached.visual_height != visual_height);
        self.next_search_generation = next_generation(self.next_search_generation);
        self.entries[index] = Some(CachedMessage {
            search_generation: self.next_search_generation,
            searchable: !matches!(message, ChatMessage::Delivery(_)),
            revision,
            width,
            theme: theme_identity,
            syntax_theme_revision,
            force_expand,
            spinner_phase,
            wrapped_lines,
            line_cumulative_heights,
            visual_height,
        });
        (height_changed, true)
    }

    fn visible_message_range(&self, window: ReflowWindow) -> (usize, usize) {
        let message_count = self.entries.len();
        let live_start = window.first_retained_message.min(message_count);
        if live_start == message_count || window.visible_height == 0 {
            return (live_start, live_start);
        }
        let base_height = self
            .cumulative_heights
            .get(live_start)
            .copied()
            .unwrap_or_default();
        let absolute_total = self.cumulative_heights.last().copied().unwrap_or_default();
        let total_height = absolute_total.saturating_sub(base_height);
        let scroll_offset = window
            .requested_scroll
            .min(total_height.saturating_sub(window.visible_height));
        let absolute_scroll = base_height.saturating_add(scroll_offset);
        let absolute_end = absolute_scroll
            .saturating_add(window.visible_height)
            .min(absolute_total);
        let first_visible = self.cumulative_heights[..message_count]
            .partition_point(|height| *height <= absolute_scroll)
            .saturating_sub(1)
            .max(live_start)
            .min(message_count - 1);
        let last_visible = self.cumulative_heights[..message_count]
            .partition_point(|height| *height < absolute_end)
            .max(first_visible + 1)
            .min(message_count);
        (first_visible, last_visible)
    }

    fn reflow_anchor(&self, window: ReflowWindow) -> Option<ReflowAnchor> {
        if window.requested_scroll == usize::MAX {
            return None;
        }
        let (message_index, _) = self.visible_message_range(window);
        let cached = self.entries.get(message_index)?.as_ref()?;
        let live_start = window.first_retained_message.min(self.entries.len());
        let base_height = self
            .cumulative_heights
            .get(live_start)
            .copied()
            .unwrap_or_default();
        let absolute_total = self.cumulative_heights.last().copied().unwrap_or_default();
        let total_height = absolute_total.saturating_sub(base_height);
        let scroll_offset = window
            .requested_scroll
            .min(total_height.saturating_sub(window.visible_height));
        let absolute_scroll = base_height.saturating_add(scroll_offset);
        Some(ReflowAnchor {
            message_index,
            row_within_message: absolute_scroll
                .saturating_sub(self.cumulative_heights[message_index])
                .min(cached.visual_height.saturating_sub(1)),
        })
    }

    fn scroll_for_anchor(&self, window: ReflowWindow, anchor: ReflowAnchor) -> usize {
        let live_start = window.first_retained_message.min(self.entries.len());
        let base_height = self
            .cumulative_heights
            .get(live_start)
            .copied()
            .unwrap_or_default();
        let message_start = self
            .cumulative_heights
            .get(anchor.message_index)
            .copied()
            .unwrap_or(base_height);
        let row_within = self
            .entries
            .get(anchor.message_index)
            .and_then(Option::as_ref)
            .map(|cached| {
                anchor
                    .row_within_message
                    .min(cached.visual_height.saturating_sub(1))
            })
            .unwrap_or_default();
        message_start
            .saturating_add(row_within)
            .saturating_sub(base_height)
    }

    #[cfg(test)]
    fn reflow_pending_for_test(&self) -> bool {
        self.reflow_schedule
            .as_ref()
            .is_some_and(|schedule| !schedule.pending_indices.is_empty())
    }

    fn reset_reflow_after_structural_change(&mut self) {
        if let Some(schedule) = &mut self.reflow_schedule {
            schedule.pending_indices = (0..self.entries.len()).collect();
            schedule.anchor = None;
        }
    }

    pub fn viewport(
        &self,
        first_retained_message: usize,
        requested_scroll: usize,
        visible_height: usize,
    ) -> TranscriptViewport {
        let message_count = self.entries.len();
        let live_start = first_retained_message.min(message_count);
        let base_height = self
            .cumulative_heights
            .get(live_start)
            .copied()
            .unwrap_or_default();
        let absolute_total = self.cumulative_heights.last().copied().unwrap_or_default();
        let total_height = absolute_total.saturating_sub(base_height);
        let max_scroll = total_height.saturating_sub(visible_height);
        let scroll_offset = requested_scroll.min(max_scroll);
        if live_start == message_count || visible_height == 0 {
            return TranscriptViewport {
                total_height,
                scroll_offset,
                base_row: base_height.saturating_add(scroll_offset),
                #[cfg(test)]
                first_message: live_start,
                #[cfg(test)]
                last_message: live_start,
                ..TranscriptViewport::default()
            };
        }

        let absolute_scroll = base_height.saturating_add(scroll_offset);
        let absolute_end = absolute_scroll
            .saturating_add(visible_height)
            .min(absolute_total);
        let first_visible = self.cumulative_heights[..message_count]
            .partition_point(|height| *height <= absolute_scroll)
            .saturating_sub(1)
            .max(live_start)
            .min(message_count - 1);
        let last_visible = self.cumulative_heights[..message_count]
            .partition_point(|height| *height < absolute_end)
            .max(first_visible + 1)
            .min(message_count);

        let first_message = first_visible;
        let last_message = last_visible;
        let mut lines = Vec::new();
        for message_index in first_message..last_message {
            let Some(cached) = self.entries[message_index].as_ref() else {
                continue;
            };
            if cached.wrapped_lines.is_empty() {
                continue;
            }

            let message_start = self
                .cumulative_heights
                .get(message_index)
                .copied()
                .unwrap_or_default();
            let relative_start = absolute_scroll
                .saturating_sub(message_start)
                .min(cached.visual_height);
            let relative_end = absolute_end
                .saturating_sub(message_start)
                .min(cached.visual_height);
            if relative_start >= relative_end {
                continue;
            }

            let line_count = cached.wrapped_lines.len();
            let first_line = cached.line_cumulative_heights[..line_count]
                .partition_point(|height| *height <= relative_start)
                .saturating_sub(1)
                .min(line_count - 1);
            let last_line = cached.line_cumulative_heights[..line_count]
                .partition_point(|height| *height < relative_end)
                .max(first_line + 1)
                .min(line_count);

            for line_index in first_line..last_line {
                let line_start = cached.line_cumulative_heights[line_index];
                let line_end = cached.line_cumulative_heights[line_index + 1];
                let line_height = line_end.saturating_sub(line_start);
                let visual_start = relative_start.saturating_sub(line_start).min(line_height);
                let visual_end = relative_end.saturating_sub(line_start).min(line_height);
                if visual_start >= visual_end {
                    continue;
                }

                let visual_line = &cached.wrapped_lines[line_index];
                let visual_start = visual_start.min(visual_line.row_count());
                let visual_end = visual_end.min(visual_line.row_count());
                lines.extend(visual_line.materialize_rows(visual_start, visual_end));
            }
        }

        TranscriptViewport {
            lines,
            total_height,
            scroll_offset,
            base_row: absolute_scroll,
            #[cfg(test)]
            first_message,
            #[cfg(test)]
            last_message,
            #[cfg(test)]
            rendered_message_count: last_message.saturating_sub(first_message),
        }
    }

    /// Resolve an absolute visual row to its message, wrapped line, and row
    /// index within that line. `None` past the end of the transcript.
    fn locate_row(&self, row: usize) -> Option<(usize, usize, usize)> {
        let message_count = self.entries.len();
        let total_rows = self.cumulative_heights.last().copied().unwrap_or_default();
        if message_count == 0 || row >= total_rows {
            return None;
        }
        let message_index = self.cumulative_heights[..message_count]
            .partition_point(|height| *height <= row)
            .saturating_sub(1);
        let cached = self.entries.get(message_index).and_then(Option::as_ref)?;
        let relative = row - self.cumulative_heights[message_index];
        let line_count = cached.wrapped_lines.len();
        if line_count == 0 || relative >= cached.visual_height {
            return None;
        }
        let line_index = cached.line_cumulative_heights[..line_count]
            .partition_point(|height| *height <= relative)
            .saturating_sub(1);
        let row_within = relative - cached.line_cumulative_heights[line_index];
        if row_within >= cached.wrapped_lines[line_index].row_count() {
            return None;
        }
        Some((message_index, line_index, row_within))
    }

    /// Text of absolute row `row` as the transcript holds it (a continuation
    /// row's hang excluded), or `None` past the last row.
    pub(crate) fn row_text_at(&self, row: usize) -> Option<&str> {
        let (message_index, line_index, row_within) = self.locate_row(row)?;
        Some(self.row_text(message_index, line_index, row_within))
    }

    fn row_text(&self, message_index: usize, line_index: usize, row_within: usize) -> &str {
        let Some(cached) = self.entries.get(message_index).and_then(Option::as_ref) else {
            return "";
        };
        let Some(wrapped) = cached.wrapped_lines.get(line_index) else {
            return "";
        };
        &wrapped.text[wrapped.row_boundaries[row_within]..wrapped.row_boundaries[row_within + 1]]
    }

    /// Inclusive cell bounds of the same-class run (word) under `pos`. The
    /// run expands across soft-wrap boundaries within the logical line: a
    /// non-empty wrap gap (whitespace the wrapper dropped) separates words,
    /// while an empty gap means a hard-split word (URL) that continues on the
    /// next row. `None` when the click lands past the end of the row or
    /// transcript.
    pub fn word_bounds_at(&self, pos: SelectionPos) -> Option<(SelectionPos, SelectionPos)> {
        use unicode_width::UnicodeWidthChar;

        #[derive(Clone, Copy, PartialEq)]
        enum CharClass {
            Whitespace,
            Word,
            Punctuation,
        }
        fn classify(ch: char) -> CharClass {
            if ch.is_whitespace() {
                CharClass::Whitespace
            } else if ch.is_alphanumeric() || ch == '_' {
                CharClass::Word
            } else {
                CharClass::Punctuation
            }
        }

        let (message_index, line_index, clicked_row_within) = self.locate_row(pos.row)?;
        let cached = self.entries.get(message_index).and_then(Option::as_ref)?;
        let wrapped = cached.wrapped_lines.get(line_index)?;
        let line_first_abs_row = pos.row - clicked_row_within;

        // Cells across the whole logical line, in reading order. `None`
        // position marks whitespace the wrapper dropped at a soft wrap — it
        // separates runs like any other whitespace but cannot be selected.
        let mut cells: Vec<(Option<SelectionPos>, CharClass)> = Vec::new();
        let mut clicked: Option<usize> = None;
        for row_within in 0..wrapped.row_count() {
            let text = self.row_text(message_index, line_index, row_within);
            let mut col = wrapped.row_indent(row_within);
            for ch in text.chars() {
                let width = ch.width().unwrap_or(0);
                if row_within == clicked_row_within
                    && col <= pos.col
                    && pos.col < col + width.max(1)
                {
                    clicked = Some(cells.len());
                }
                cells.push((
                    Some(SelectionPos {
                        row: line_first_abs_row + row_within,
                        col,
                    }),
                    classify(ch),
                ));
                col += width;
            }
            let separates = wrapped
                .wrap_gaps
                .get(row_within)
                .is_some_and(|gap| !gap.is_empty());
            if separates {
                cells.push((None, CharClass::Whitespace));
            }
        }

        let clicked = clicked?;
        let class = cells[clicked].1;
        let mut first = clicked;
        while first > 0 && cells[first - 1].1 == class {
            first -= 1;
        }
        let mut last = clicked;
        while last + 1 < cells.len() && cells[last + 1].1 == class {
            last += 1;
        }
        // Virtual gap cells have no position; shrink to the real ends.
        while first < last && cells[first].0.is_none() {
            first += 1;
        }
        while last > first && cells[last].0.is_none() {
            last -= 1;
        }
        Some((cells[first].0?, cells[last].0?))
    }

    /// Inclusive cell bounds of the whole logical (unwrapped) line under
    /// `pos`: from column 0 of its first visual row to the last character's
    /// leading column on its last visual row.
    pub fn line_bounds_at(&self, pos: SelectionPos) -> Option<(SelectionPos, SelectionPos)> {
        use unicode_width::UnicodeWidthChar;

        let (message_index, line_index, row_within) = self.locate_row(pos.row)?;
        let cached = self.entries.get(message_index).and_then(Option::as_ref)?;
        let wrapped = cached.wrapped_lines.get(line_index)?;
        let first_abs_row = pos.row - row_within;
        let last_row_within = wrapped.row_count().saturating_sub(1);
        let last_text = self.row_text(message_index, line_index, last_row_within);
        let mut col = wrapped.row_indent(last_row_within);
        let mut last_leading_col = col;
        for ch in last_text.chars() {
            last_leading_col = col;
            col += ch.width().unwrap_or(0);
        }
        Some((
            SelectionPos {
                row: first_abs_row,
                col: 0,
            },
            SelectionPos {
                row: first_abs_row + last_row_within,
                col: last_leading_col,
            },
        ))
    }

    /// Extract the selected text for clipboard copy.
    ///
    /// Rows that belong to the same logical (wrapped) line are joined with the
    /// whitespace the word-wrapper dropped at that boundary (`wrap_gaps`), so
    /// soft-wrapped prose reads naturally while a hard-split long word (URL)
    /// stays unbroken. Hard line breaks emit `\n` with trailing whitespace
    /// trimmed, matching what terminals do on copy.
    pub fn extract_text(&self, selection: &TranscriptSelection) -> String {
        let (start, end) = selection.normalized();
        let message_count = self.entries.len();
        let total_rows = self.cumulative_heights.last().copied().unwrap_or_default();
        if message_count == 0 || total_rows == 0 || start.row >= total_rows {
            return String::new();
        }

        let mut out = String::new();
        let mut current_line = String::new();
        let mut previous: Option<(usize, usize, usize)> = None;
        for row in start.row..=end.row.min(total_rows - 1) {
            let Some((message_index, line_index, row_within)) = self.locate_row(row) else {
                continue;
            };

            if let Some((prev_message, prev_line, prev_row)) = previous {
                let soft_wrap = prev_message == message_index
                    && prev_line == line_index
                    && prev_row + 1 == row_within;
                if soft_wrap {
                    let gap = self.entries[message_index]
                        .as_ref()
                        .and_then(|cached| cached.wrapped_lines.get(line_index))
                        .and_then(|wrapped| wrapped.wrap_gaps.get(prev_row));
                    if let Some(gap) = gap {
                        current_line.push_str(gap);
                    }
                } else {
                    let settled = current_line.trim_end().len();
                    current_line.truncate(settled);
                    out.push_str(&current_line);
                    out.push('\n');
                    current_line.clear();
                }
            }

            let (col_start, col_end) = selection.cols_on_row(row).unwrap_or((0, None));
            // Selection columns are screen columns; a continuation row's hang
            // sits before its text and is not part of it.
            let indent = self.entries[message_index]
                .as_ref()
                .and_then(|cached| cached.wrapped_lines.get(line_index))
                .map_or(0, |wrapped| wrapped.row_indent(row_within));
            current_line.push_str(slice_row_by_columns(
                self.row_text(message_index, line_index, row_within),
                col_start.saturating_sub(indent),
                col_end.map(|end| end.saturating_sub(indent)),
            ));
            previous = Some((message_index, line_index, row_within));
        }
        let settled = current_line.trim_end().len();
        current_line.truncate(settled);
        out.push_str(&current_line);
        out
    }

    fn rebuild_cumulative_heights(&mut self) {
        self.cumulative_heights.clear();
        self.cumulative_heights.reserve(self.entries.len() + 1);
        self.cumulative_heights.push(0);
        for entry in &self.entries {
            let height = entry
                .as_ref()
                .map(|cached| cached.visual_height)
                .unwrap_or_default();
            let next = self
                .cumulative_heights
                .last()
                .copied()
                .unwrap_or_default()
                .saturating_add(height);
            self.cumulative_heights.push(next);
        }
    }

    fn rebuild_cumulative_heights_from(&mut self, start: usize) {
        let start = start.min(self.entries.len());
        if self.cumulative_heights.len() < start + 1 {
            self.rebuild_cumulative_heights();
            return;
        }
        self.cumulative_heights.truncate(start + 1);
        for entry in &self.entries[start..] {
            let height = entry
                .as_ref()
                .map(|cached| cached.visual_height)
                .unwrap_or_default();
            let next = self
                .cumulative_heights
                .last()
                .copied()
                .unwrap_or_default()
                .saturating_add(height);
            self.cumulative_heights.push(next);
        }
    }
}

fn message_spinner_phase(message: &ChatMessage, tick: u64) -> Option<u8> {
    match message {
        ChatMessage::ToolCall { status, .. }
            if matches!(status.as_str(), "running" | "receiving") =>
        {
            Some(((tick / 2) % 10) as u8)
        }
        _ => None,
    }
}

fn next_generation(current: u64) -> u64 {
    current.wrapping_add(1).max(1)
}

fn searchable_logical_line(
    wrapped: &CompactWrappedLine,
    absolute_first_row: usize,
    exclude_spinner: bool,
) -> SearchableLogicalLine {
    use unicode_width::UnicodeWidthChar;

    let mut text = String::new();
    let mut boundaries = Vec::new();
    for row_within in 0..wrapped.row_count() {
        let row_start = wrapped.row_boundaries[row_within];
        let row_end = wrapped.row_boundaries[row_within + 1];
        let row = &wrapped.text[row_start..row_end];
        let absolute_row = absolute_first_row.saturating_add(row_within);
        let mut col = wrapped.row_indent(row_within);
        for (character_index, character) in row.chars().enumerate() {
            let spinner = exclude_spinner
                && row_within == 0
                && character_index == GUTTER_WIDTH
                && SPINNER_FRAMES
                    .iter()
                    .any(|frame| frame.starts_with(character));
            if spinner {
                col = col.saturating_add(character.width().unwrap_or(0));
                continue;
            }
            boundaries.push((
                text.len(),
                SelectionPos {
                    row: absolute_row,
                    col,
                },
            ));
            text.push(character);
            col = col.saturating_add(character.width().unwrap_or(0));
        }
        if let Some(gap) = wrapped.wrap_gaps.get(row_within) {
            let next_row = absolute_row.saturating_add(1);
            let mut gap_col = 0usize;
            for character in gap.chars() {
                boundaries.push((
                    text.len(),
                    SelectionPos {
                        row: next_row,
                        col: gap_col,
                    },
                ));
                text.push(character);
                gap_col = gap_col.saturating_add(character.width().unwrap_or(0));
            }
        }
    }
    let end = if let Some(last_row) = wrapped.row_count().checked_sub(1) {
        let row_start = wrapped.row_boundaries[last_row];
        let row_end = wrapped.row_boundaries[last_row + 1];
        let row = &wrapped.text[row_start..row_end];
        SelectionPos {
            row: absolute_first_row.saturating_add(last_row),
            col: wrapped.row_indent(last_row) + UnicodeWidthStr::width(row),
        }
    } else {
        SelectionPos {
            row: absolute_first_row,
            col: 0,
        }
    };
    boundaries.push((text.len(), end));
    SearchableLogicalLine { text, boundaries }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use ratatui::buffer::Buffer;
    use ratatui::layout::{HorizontalAlignment, Rect};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Paragraph, Widget, Wrap};
    use unicode_width::UnicodeWidthStr;

    use super::{
        SPINNER_FRAMES, TranscriptRenderCache, TranscriptRenderContext, viewport_paragraph,
        wrap_line_ratatui_compatible,
    };
    use crate::protocol::TuiEvent;
    use crate::selection::{SelectionGranularity, SelectionPos, TranscriptSelection};
    use crate::theme::Theme;
    use crate::transcript_search::{
        SearchQuery, TranscriptLineIdentity, TranscriptSearchMatch, TranscriptSearchState,
    };
    use crate::transcript_state::ChatMessage;
    use crate::types::AppState;
    use crate::ui::{build_lines_for_message_after, build_lines_for_messages};

    fn theme() -> Theme {
        Theme::named(orca_core::config::ThemeName::Dark)
    }

    fn render_lines(lines: Vec<Line<'static>>, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);
        buffer
    }

    fn wrapped_rows(text: &str, width: u16) -> Vec<String> {
        let wrapped = super::wrap_line(&Line::from(text.to_string()), width, 0);
        wrapped
            .materialize_rows(0, wrapped.row_count())
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    const MIXED: &str = "Rust 的所有权是一套编译期的内存管理规则：每个值都有唯一的所有者，\
        值在所有者离开作用域时自动被释放，因此无需垃圾回收也无需手动 free。";

    #[test]
    fn a_cjk_run_after_a_word_starts_on_that_words_row() {
        let rows = wrapped_rows(MIXED, 30);
        assert!(rows[0].starts_with("Rust 的所有权"), "{rows:?}");
        // Every row but the last is filled to within a wide character.
        for row in &rows[..rows.len() - 1] {
            assert!(row.width() >= 28, "{rows:?}");
        }
    }

    #[test]
    fn wide_characters_never_overflow_a_row_or_go_missing() {
        let texts = [
            MIXED,
            "已完成 TUI 视觉统一并接入鲸鱼欢迎页 👨‍👩‍👧‍👦；仍有 1 个 PR 待合并",
            "中文中文中文中文中文中文",
        ];
        for text in texts {
            let kept = |value: &str| {
                value
                    .chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect::<String>()
            };
            for width in 2..=48 {
                let rows = wrapped_rows(text, width);
                for row in &rows {
                    assert!(
                        row.width() <= usize::from(width),
                        "{width}: {row:?} in {rows:?}"
                    );
                }
                assert_eq!(kept(&rows.concat()), kept(text), "{width}: {rows:?}");
            }
        }
    }

    #[test]
    fn closing_punctuation_stays_with_the_character_before_it() {
        // From six columns up, the widest pair here ("free。") fits a row.
        for width in 6..=48 {
            let rows = wrapped_rows(MIXED, width);
            for row in &rows[1..] {
                assert!(
                    !row.starts_with(['，', '。', '：', '；', '！', '？', '、', '）', '」']),
                    "{width}: {rows:?}"
                );
            }
        }
    }

    // Wide characters are left out on purpose: the transcript breaks between
    // them where ratatui breaks only at blanks (see the tests above).
    #[test]
    fn compact_wrapper_matches_ratatui_cells_for_unicode_whitespace_and_styles() {
        let line = Line::from(vec![
            Span::styled("alpha  ", Style::default().fg(Color::Red)),
            Span::styled(
                "ab\u{00a0}wide\u{200b}word ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("tail-tail-tail", Style::default().fg(Color::Blue)),
        ])
        .alignment(HorizontalAlignment::Center);
        let width = 9;
        let paragraph = Paragraph::new(line.clone()).wrap(Wrap { trim: false });
        let height = paragraph.line_count(width) as u16;
        let expected = render_lines(vec![line.clone()], width, height);

        let compact = wrap_line_ratatui_compatible(&line, width);
        assert_eq!(compact.row_count(), height as usize);
        let actual = render_lines(
            compact.materialize_rows(0, compact.row_count()),
            width,
            height,
        );

        assert_eq!(actual, expected);
    }

    #[test]
    fn a_blank_line_of_spaces_takes_one_row() {
        // A code block's blank line is its indent alone; ratatui's
        // `trim: false` wrapper gives such a line an extra empty row, so every
        // blank line in a code block showed twice.
        for text in [" ", "      ", "\t"] {
            assert_eq!(wrapped_rows(text, 20).len(), 1, "{text:?}");
        }
        assert_eq!(wrapped_rows("ab  ", 2), vec!["ab", " "]);
    }

    #[test]
    fn whitespace_heavy_tail_matches_original_paragraph_without_double_wrapping() {
        let source_lines = vec![Line::from(" ".repeat(2_050)), Line::from("tail")];
        let width = 1;
        let visible_height = 10usize;
        let source = Paragraph::new(source_lines.clone()).wrap(Wrap { trim: false });
        let total_height = source.line_count(width);
        let mut expected = Buffer::empty(Rect::new(0, 0, width, visible_height as u16));
        source
            .scroll(((total_height - visible_height) as u16, 0))
            .render(expected.area, &mut expected);

        let messages = vec![ChatMessage::System {
            text: "whitespace".to_string(),
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, width as usize, 0, false),
            |_, _, _, _, _, _| source_lines.clone(),
        );
        let viewport = cache.viewport(0, usize::MAX, visible_height);
        let mut actual = Buffer::empty(expected.area);
        viewport_paragraph(viewport.lines).render(actual.area, &mut actual);

        assert_eq!(actual, expected);
    }

    /// Build a cache whose message `i` renders exactly `lines_per_message[i]`.
    fn extraction_cache(
        lines_per_message: &[Vec<Line<'static>>],
        width: usize,
    ) -> TranscriptRenderCache {
        let messages: Vec<ChatMessage> = (0..lines_per_message.len())
            .map(|index| ChatMessage::System {
                text: index.to_string(),
                expanded: false,
            })
            .collect();
        let revisions: Vec<u64> = (1..=messages.len() as u64).collect();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, width, 0, false),
            |_, message, _, _, _, _| {
                let ChatMessage::System { text: index, .. } = message else {
                    unreachable!()
                };
                lines_per_message[index.parse::<usize>().unwrap()].clone()
            },
        );
        cache
    }

    fn selection(anchor: (usize, usize), head: (usize, usize)) -> TranscriptSelection {
        let anchor = SelectionPos {
            row: anchor.0,
            col: anchor.1,
        };
        let head = SelectionPos {
            row: head.0,
            col: head.1,
        };
        TranscriptSelection {
            anchor,
            head,
            dragging: false,
            granularity: SelectionGranularity::Cell,
            origin: (anchor, head),
        }
    }

    fn unit_text(cache: &TranscriptRenderCache, bounds: (SelectionPos, SelectionPos)) -> String {
        cache.extract_text(&TranscriptSelection::unit(
            SelectionGranularity::Word,
            bounds.0,
            bounds.1,
        ))
    }

    #[test]
    fn extract_restores_the_space_dropped_at_a_soft_wrap() {
        let cache = extraction_cache(&[vec![Line::from("foo bar baz")]], 5);
        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            "foo bar baz"
        );
    }

    #[test]
    fn extract_does_not_invent_a_gap_inside_a_hard_split_long_word() {
        let cache = extraction_cache(&[vec![Line::from("abcdefghij")]], 4);
        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            "abcdefghij"
        );
    }

    #[test]
    fn extract_emits_newlines_at_hard_line_and_message_boundaries() {
        let cache = extraction_cache(
            &[
                vec![Line::from("alpha")],
                vec![Line::from("beta"), Line::from("gamma")],
            ],
            20,
        );
        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            "alpha\nbeta\ngamma"
        );
    }

    #[test]
    fn extract_respects_column_ranges_on_a_single_row() {
        let cache = extraction_cache(&[vec![Line::from("hello world")]], 20);
        assert_eq!(cache.extract_text(&selection((0, 6), (0, 10))), "world");
        // Backwards drag selects the same range.
        assert_eq!(cache.extract_text(&selection((0, 10), (0, 6))), "world");
    }

    #[test]
    fn extract_counts_display_columns_for_wide_characters() {
        // 你=cols 0-1, 好=2-3, 世=4-5, 界=6-7.
        let cache = extraction_cache(&[vec![Line::from("你好世界")]], 20);
        assert_eq!(cache.extract_text(&selection((0, 2), (0, 4))), "好世");
    }

    #[test]
    fn extract_selects_one_cell_for_same_point_and_nothing_out_of_range() {
        let cache = extraction_cache(&[vec![Line::from("alpha")]], 20);
        // Same-cell endpoints still cover one character ('h' at col 3)...
        assert_eq!(cache.extract_text(&selection((0, 3), (0, 3))), "h");
        // ...but rows past the transcript extract nothing.
        assert_eq!(cache.extract_text(&selection((7, 0), (9, 5))), "");
    }

    #[test]
    fn viewport_base_row_tracks_scroll_position() {
        let cache = extraction_cache(
            &[vec![
                Line::from("one"),
                Line::from("two"),
                Line::from("three"),
                Line::from("four"),
            ]],
            20,
        );
        assert_eq!(cache.viewport(0, 0, 2).base_row, 0);
        assert_eq!(cache.viewport(0, 2, 2).base_row, 2);
        assert_eq!(cache.viewport(0, usize::MAX, 2).base_row, 2);
    }

    #[test]
    fn word_selection_expands_over_same_class_runs() {
        let cache = extraction_cache(&[vec![Line::from("hello world(x)")]], 40);
        // Click inside "world" (cols 6-10).
        let bounds = cache
            .word_bounds_at(SelectionPos { row: 0, col: 8 })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "world");
        // Click on the parenthesis selects just the punctuation run.
        let bounds = cache
            .word_bounds_at(SelectionPos { row: 0, col: 11 })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "(");
        // CJK characters are alphanumeric and select as a run.
        let cache = extraction_cache(&[vec![Line::from("你好 世界")]], 40);
        let bounds = cache
            .word_bounds_at(SelectionPos { row: 0, col: 1 })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "你好");
    }

    #[test]
    fn word_selection_crosses_hard_split_rows_but_not_soft_wrap_gaps() {
        // Width 6 splits the long token across rows with EMPTY gaps: the
        // word continues across the boundary.
        let cache = extraction_cache(&[vec![Line::from("https_example")]], 6);
        let bounds = cache
            .word_bounds_at(SelectionPos { row: 1, col: 2 })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "https_example");

        // "foo bar" at width 4 wraps with a DROPPED SPACE between the rows:
        // the gap separates the words even though the rows are adjacent.
        let cache = extraction_cache(&[vec![Line::from("foo bar")]], 4);
        let bounds = cache
            .word_bounds_at(SelectionPos { row: 1, col: 1 })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "bar");
    }

    #[test]
    fn line_bounds_cover_the_whole_logical_line_across_wrapped_rows() {
        let cache = extraction_cache(
            &[vec![Line::from("alpha beta gamma"), Line::from("tail")]],
            6,
        );
        // Click anywhere inside the wrapped first logical line.
        let bounds = cache
            .line_bounds_at(SelectionPos { row: 1, col: 0 })
            .unwrap();
        assert_eq!(bounds.0, SelectionPos { row: 0, col: 0 });
        assert_eq!(unit_text(&cache, bounds), "alpha beta gamma");
        // The second logical line is its own unit.
        let bounds = cache
            .line_bounds_at(SelectionPos {
                row: bounds.1.row + 1,
                col: 2,
            })
            .unwrap();
        assert_eq!(unit_text(&cache, bounds), "tail");
    }

    #[test]
    fn word_selection_past_the_row_end_is_none() {
        let cache = extraction_cache(&[vec![Line::from("hi")]], 40);
        assert!(
            cache
                .word_bounds_at(SelectionPos { row: 0, col: 10 })
                .is_none()
        );
        assert!(
            cache
                .word_bounds_at(SelectionPos { row: 5, col: 0 })
                .is_none()
        );
    }

    #[derive(Clone, Copy)]
    struct RenderCounters<'a> {
        message_builds: &'a Cell<usize>,
        markdown_parses: &'a Cell<usize>,
    }

    impl<'a> RenderCounters<'a> {
        fn new(message_builds: &'a Cell<usize>, markdown_parses: &'a Cell<usize>) -> Self {
            Self {
                message_builds,
                markdown_parses,
            }
        }
    }

    fn prepare_with_counters(
        cache: &mut TranscriptRenderCache,
        messages: &[ChatMessage],
        revisions: &[u64],
        width: usize,
        syntax_theme_revision: u64,
        tick: u64,
        counters: RenderCounters<'_>,
    ) {
        let theme = theme();
        prepare_with_theme_and_counters(
            cache,
            messages,
            revisions,
            width,
            &theme,
            syntax_theme_revision,
            tick,
            counters,
        );
    }

    fn prepare_with_theme_and_counters(
        cache: &mut TranscriptRenderCache,
        messages: &[ChatMessage],
        revisions: &[u64],
        width: usize,
        theme: &Theme,
        syntax_theme_revision: u64,
        tick: u64,
        counters: RenderCounters<'_>,
    ) {
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(theme, width, tick, false)
                .with_syntax_theme_revision(syntax_theme_revision),
            |_, message, theme, width, tick, force_expand| {
                counters
                    .message_builds
                    .set(counters.message_builds.get() + 1);
                if matches!(message, ChatMessage::Assistant(_)) {
                    counters
                        .markdown_parses
                        .set(counters.markdown_parses.get() + 1);
                }
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
    }

    fn prepare_exact(
        cache: &mut TranscriptRenderCache,
        messages: &[ChatMessage],
        revisions: &[u64],
        width: usize,
        tick: u64,
    ) {
        let theme = theme();
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, width, tick, false),
            |_, message, theme, width, tick, force_expand| {
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
    }

    /// Like `prepare_exact`, but builds each message together with whichever
    /// message immediately precedes it in `messages` — the way `render()`'s
    /// real `cache.prepare` closure does in `ui.rs` (see `previous =
    /// index.checked_sub(1).and_then(|i| messages.get(i))`). `prepare_exact`
    /// builds each message alone, so it can't exercise predecessor-dependent
    /// rendering (`leading_blank`, `first_of_turn`) the way this does.
    fn prepare_with_predecessors(
        cache: &mut TranscriptRenderCache,
        messages: &[ChatMessage],
        revisions: &[u64],
        width: usize,
    ) {
        let theme = theme();
        cache.prepare(
            messages,
            revisions,
            TranscriptRenderContext::new(&theme, width, 0, false),
            |index, message, theme, width, tick, force_expand| {
                let previous = index.checked_sub(1).and_then(|i| messages.get(i));
                build_lines_for_message_after(
                    previous,
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    None,
                )
            },
        );
    }

    #[test]
    fn content_generation_changes_only_when_searchable_cache_content_changes() {
        let messages = vec![ChatMessage::Assistant("alpha".to_string())];
        let mut revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        assert_eq!(cache.content_generation(), 0);

        prepare_exact(&mut cache, &messages, &revisions, 40, 0);
        let built = cache.content_generation();
        assert_ne!(built, 0);

        prepare_exact(&mut cache, &messages, &revisions, 40, 0);
        let _ = cache.viewport(0, 0, 10);
        assert_eq!(cache.content_generation(), built);

        revisions[0] += 1;
        cache.invalidate(0);
        prepare_exact(&mut cache, &messages, &revisions, 40, 0);
        assert_ne!(cache.content_generation(), built);
    }

    #[test]
    fn spinner_only_patch_does_not_change_search_generation() {
        let messages = vec![ChatMessage::ToolCall {
            id: "running".to_string(),
            name: "read".to_string(),
            target: None,
            status: "running".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        prepare_exact(&mut cache, &messages, &revisions, 40, 0);
        let generation = cache.content_generation();

        prepare_exact(&mut cache, &messages, &revisions, 40, 2);

        assert_eq!(cache.content_generation(), generation);
    }

    #[test]
    fn structural_cache_mutations_bump_generation_only_when_effective() {
        let messages = vec![
            ChatMessage::System {
                text: "one".to_string(),
                expanded: false,
            },
            ChatMessage::System {
                text: "two".to_string(),
                expanded: false,
            },
        ];
        let revisions = vec![1, 2];
        let mut cache = TranscriptRenderCache::default();
        prepare_exact(&mut cache, &messages, &revisions, 40, 0);

        let initial = cache.content_generation();
        cache.retain(&[true, true]);
        assert_eq!(cache.content_generation(), initial);

        cache.retain(&[false, true]);
        let retained = cache.content_generation();
        assert_ne!(retained, initial);

        cache.truncate(0);
        let truncated = cache.content_generation();
        assert_ne!(truncated, retained);

        cache.clear();
        assert_ne!(cache.content_generation(), truncated);
    }

    #[test]
    fn retain_drops_stale_spacing_between_consecutive_tool_calls_after_a_turn_collapses() {
        // Whole-branch review I1: a turn that interleaved streamed text with
        // tool calls (`User, chunk, ToolCall, chunk, ToolCall`) collapses to
        // `User, ToolCall, ToolCall` once the turn completes
        // (`reconcile_assistant_response`). The second tool call's cached
        // `leading_blank` was computed against the chunk that used to sit
        // right before it; if `retain` doesn't invalidate that cache entry,
        // the stale blank row survives even though the tool call's own
        // revision never changed.
        let tool_call = |id: &str, target: &str| ChatMessage::ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            target: Some(target.to_string()),
            status: "completed".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        };
        let chunk = |text: &str| ChatMessage::AssistantChunk {
            text: text.to_string(),
            trailing_blank: false,
        };
        let messages = vec![
            ChatMessage::User("do it".to_string()),
            chunk("on it"),
            tool_call("call-1", "a.rs"),
            chunk("next"),
            tool_call("call-2", "b.rs"),
        ];
        let revisions = vec![1, 1, 1, 1, 1];
        let mut cache = TranscriptRenderCache::default();
        prepare_with_predecessors(&mut cache, &messages, &revisions, 60);

        let retained_messages = vec![
            messages[0].clone(),
            messages[2].clone(),
            messages[4].clone(),
        ];
        let retained_revisions = vec![1, 1, 1];
        cache.retain(&[true, false, true, false, true]);
        prepare_with_predecessors(&mut cache, &retained_messages, &retained_revisions, 60);

        let viewport = cache.viewport(0, 0, 20);
        let rows: Vec<String> = viewport
            .lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let first_tool_row = rows
            .iter()
            .position(|row| row.contains("a.rs"))
            .unwrap_or_else(|| panic!("first tool row not rendered: {rows:#?}"));
        let second_tool_row = rows
            .iter()
            .position(|row| row.contains("b.rs"))
            .unwrap_or_else(|| panic!("second tool row not rendered: {rows:#?}"));
        assert_eq!(
            second_tool_row,
            first_tool_row + 1,
            "consecutive tool calls must form one group with no blank row between them: {rows:#?}"
        );
    }

    #[test]
    fn retain_recomputes_first_of_turn_after_a_removed_tool_call_between_chunks() {
        // Whole-branch review I1's second symptom: the `receiving`-tool
        // cleanup path can remove a tool call sitting between two streamed
        // chunks. The chunk that follows it should then flip `first_of_turn`
        // to `false` and drop its role bullet, since it now directly
        // continues the previous chunk's stream instead of resuming after an
        // interruption.
        let messages = vec![
            ChatMessage::AssistantChunk {
                text: "alpha".to_string(),
                trailing_blank: false,
            },
            ChatMessage::ToolCall {
                id: "call-1".to_string(),
                name: "read".to_string(),
                target: Some("a.rs".to_string()),
                status: "receiving".to_string(),
                output: None,
                diff: None,
                kind: None,
                expanded: false,
            },
            ChatMessage::AssistantChunk {
                text: "beta".to_string(),
                trailing_blank: false,
            },
        ];
        let revisions = vec![1, 1, 1];
        let mut cache = TranscriptRenderCache::default();
        prepare_with_predecessors(&mut cache, &messages, &revisions, 60);

        let retained_messages = vec![messages[0].clone(), messages[2].clone()];
        let retained_revisions = vec![1, 1];
        cache.retain(&[true, false, true]);
        prepare_with_predecessors(&mut cache, &retained_messages, &retained_revisions, 60);

        let viewport = cache.viewport(0, 0, 20);
        let bullets = viewport
            .lines
            .iter()
            .filter(|line| {
                line.spans
                    .iter()
                    .any(|span| span.content.as_ref().contains('●'))
            })
            .count();
        assert_eq!(
            bullets, 1,
            "the second chunk must not render its own role bullet once it directly \
             follows the first: {:#?}",
            viewport.lines
        );
    }

    fn prepared_search_cache(
        lines_per_message: &[Vec<Line<'static>>],
        width: usize,
    ) -> TranscriptRenderCache {
        let messages = (0..lines_per_message.len())
            .map(|index| ChatMessage::System {
                text: index.to_string(),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=messages.len() as u64).collect::<Vec<_>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, width, 0, false),
            |_, message, _, _, _, _| {
                let ChatMessage::System { text: index, .. } = message else {
                    unreachable!();
                };
                lines_per_message[index.parse::<usize>().unwrap()].clone()
            },
        );
        cache
    }

    #[test]
    fn search_maps_span_and_soft_wrap_matches_to_absolute_rows() {
        let messages = vec![ChatMessage::System {
            text: "fixture".to_string(),
            expanded: false,
        }];
        let revisions = vec![7];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 6, 0, false),
            |_, _, _, _, _, _| {
                vec![Line::from(vec![
                    Span::styled("alpha ", Style::default().fg(Color::Red)),
                    Span::styled("beta", Style::default().fg(Color::Blue)),
                ])]
            },
        );

        let matches = cache.search(0, &SearchQuery::new("alpha beta"));
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, SelectionPos { row: 0, col: 0 });
        assert_eq!(matches[0].end, SelectionPos { row: 1, col: 4 });
        assert_eq!(matches[0].line_identity.message_revision, 7);
    }

    #[test]
    fn hanging_indent_lines_continuation_rows_up_under_the_first_content_column() {
        use super::hanging_indent;
        let at = |text: &str| hanging_indent(&Line::from(text.to_string()), 80);
        assert_eq!(at(" ●  reply text"), 4, "assistant gutter");
        assert_eq!(at("    continuation paragraph"), 4, "gutter continuation");
        assert_eq!(at("    ℹ notice text"), 6, "notice marker");
        assert_eq!(at("    • list item"), 6, "bullet under the gutter");
        assert_eq!(at(" ●  • first item"), 6, "gutter glyph, then a bullet");
        assert_eq!(at("    12. ordered item"), 8, "ordered-list number");
        assert_eq!(
            at("    │     indented output"),
            10,
            "rail, then the output's own indent"
        );
        assert_eq!(
            at("    └ +12 lines"),
            6,
            "a marker must be followed by whitespace"
        );
        assert_eq!(
            at("    // comment"),
            4,
            "punctuation glued to text is not a marker"
        );
        assert_eq!(at("plain text"), 0);
    }

    #[test]
    fn hanging_indent_is_dropped_where_it_would_squeeze_the_text() {
        use super::hanging_indent;
        let line = Line::from("          ten spaces then text".to_string());
        assert_eq!(hanging_indent(&line, 20), 10);
        assert_eq!(hanging_indent(&line, 19), 0);
        let centred = Line::from(" ●  centred".to_string()).alignment(HorizontalAlignment::Center);
        assert_eq!(hanging_indent(&centred, 80), 0);
    }

    #[test]
    fn a_wrapped_gutter_line_hangs_its_continuation_rows_under_the_text() {
        let cache = prepared_search_cache(&[vec![Line::from(" ●  alpha beta gamma delta")]], 14);

        let rows = cache
            .viewport(0, 0, 10)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(rows, [" ●  alpha beta", "    gamma", "    delta"]);
    }

    #[test]
    fn a_long_word_carried_onto_a_narrower_hung_row_is_split_not_clipped() {
        // The word starts on the full-width first row, so by the time it wraps
        // it can be wider than a hung row. It must split there instead of
        // overflowing the row and losing its last cells off the right edge.
        let word = "x".repeat(40);
        let cache = prepared_search_cache(&[vec![Line::from(format!("    │ {word}"))]], 20);

        let rows = cache
            .viewport(0, 0, 10)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        for row in &rows {
            assert!(UnicodeWidthStr::width(row.as_str()) <= 20, "{rows:?}");
        }
        let shown = rows
            .iter()
            .map(|row| row.matches('x').count())
            .sum::<usize>();
        assert_eq!(shown, 40, "every cell of the word is on screen: {rows:?}");
    }

    #[test]
    fn text_after_a_split_long_word_keeps_its_cells_its_copy_and_its_search() {
        let source = format!("    │ {}中文 tail words here", "x".repeat(33));
        let cache = prepared_search_cache(&[vec![Line::from(source.clone())]], 20);

        let rows = cache
            .viewport(0, 0, 20)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        for row in &rows {
            assert!(UnicodeWidthStr::width(row.as_str()) <= 20, "{rows:?}");
        }
        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            source,
            "copying rejoins the rows into the source exactly: {rows:?}"
        );
        assert_eq!(cache.search(0, &SearchQuery::new("中文 tail")).len(), 1);
        assert_eq!(cache.search(0, &SearchQuery::new("words here")).len(), 1);
    }

    #[test]
    fn the_hang_is_presentation_so_copy_search_and_selection_see_the_text() {
        let cache = prepared_search_cache(&[vec![Line::from(" ●  alpha beta gamma delta")]], 14);
        let pos = |row, col| SelectionPos { row, col };

        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            " ●  alpha beta gamma delta",
            "copying the wrapped line rejoins it without the hang's blanks"
        );
        assert_eq!(cache.extract_text(&selection((1, 0), (1, 8))), "gamma");

        let across_the_wrap = cache.search(0, &SearchQuery::new("beta gam"));
        assert_eq!(across_the_wrap.len(), 1);
        assert_eq!(
            (across_the_wrap[0].start, across_the_wrap[0].end),
            (pos(0, 10), pos(1, 7))
        );
        let last_word = cache.search(0, &SearchQuery::new("delta"));
        assert_eq!(
            (last_word[0].start, last_word[0].end),
            (pos(2, 4), pos(2, 9))
        );

        assert_eq!(
            cache.word_bounds_at(pos(1, 6)),
            Some((pos(1, 4), pos(1, 8)))
        );
        assert_eq!(
            cache.word_bounds_at(pos(1, 1)),
            None,
            "the hang holds no text"
        );
        assert_eq!(
            cache.line_bounds_at(pos(1, 6)),
            Some((pos(0, 0), pos(2, 8)))
        );
    }

    #[test]
    fn search_does_not_cross_hard_lines_or_message_boundaries() {
        let cache = prepared_search_cache(
            &[
                vec![Line::from("alpha"), Line::from("beta")],
                vec![Line::from("gamma")],
            ],
            80,
        );
        assert!(cache.search(0, &SearchQuery::new("alpha beta")).is_empty());
        assert!(cache.search(0, &SearchQuery::new("beta gamma")).is_empty());
    }

    #[test]
    fn search_maps_cjk_combining_and_emoji_to_display_columns() {
        let cache = prepared_search_cache(&[vec![Line::from("A中e\u{301}👍🏽Z")]], 80);
        let cjk = cache.search(0, &SearchQuery::new("中"));
        assert_eq!((cjk[0].start.col, cjk[0].end.col), (1, 3));
        let combining = cache.search(0, &SearchQuery::new("e\u{301}"));
        assert_eq!((combining[0].start.col, combining[0].end.col), (3, 4));
        let emoji = cache.search(0, &SearchQuery::new("👍🏽"));
        assert!(emoji[0].end.col > emoji[0].start.col);
    }

    #[test]
    fn search_skips_unprepared_and_flushed_entries_and_keeps_repeated_matches() {
        let mut unprepared = TranscriptRenderCache::default();
        unprepared.reconcile_len(1);
        assert!(unprepared.search(0, &SearchQuery::new("x")).is_empty());

        let repeated = prepared_search_cache(&[vec![Line::from("x x x")]], 80);
        assert_eq!(repeated.search(0, &SearchQuery::new("x")).len(), 3);

        let flushed = prepared_search_cache(
            &[
                vec![Line::from("old target")],
                vec![Line::from("live target")],
            ],
            80,
        );
        let found = flushed.search(1, &SearchQuery::new("target"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line_identity.message_revision, 2);
    }

    #[test]
    fn search_coordinates_remain_usize_above_u16_max() {
        let lines = (0..70_000)
            .map(|index| Line::from(format!("line {index}")))
            .collect::<Vec<_>>();
        let cache = prepared_search_cache(&[lines], 80);
        let found = cache.search(0, &SearchQuery::new("line 69999"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].start.row, 69_999);
    }

    #[test]
    fn search_excludes_spinner_glyph_but_keeps_stable_tool_text() {
        let messages = vec![ChatMessage::ToolCall {
            id: "running".to_string(),
            name: "read".to_string(),
            target: Some("src/lib.rs".to_string()),
            status: "running".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        prepare_exact(&mut cache, &messages, &revisions, 80, 0);

        assert!(
            cache
                .search(0, &SearchQuery::new(SPINNER_FRAMES[0]))
                .is_empty()
        );
        assert_eq!(cache.search(0, &SearchQuery::new("read")).len(), 1);
        assert_eq!(cache.search(0, &SearchQuery::new("src/lib.rs")).len(), 1);
    }

    #[test]
    fn reveal_offset_keeps_visible_match_and_uses_nearest_edge() {
        let cache = prepared_search_cache(
            &(0..30)
                .map(|index| vec![Line::from(format!("line {index}"))])
                .collect::<Vec<_>>(),
            80,
        );
        let found = |row, revision| {
            TranscriptSearchMatch::new(
                SelectionPos { row, col: 0 },
                SelectionPos { row, col: 4 },
                TranscriptLineIdentity {
                    message_revision: revision,
                    line_index: 0,
                },
                0..4,
            )
        };

        assert_eq!(cache.reveal_offset(0, 10, 5, &found(12, 13)), 10);
        assert_eq!(cache.reveal_offset(0, 10, 5, &found(3, 4)), 3);
        assert_eq!(cache.reveal_offset(0, 10, 5, &found(20, 21)), 16);
    }

    #[test]
    fn scroll_only_second_frame_builds_and_parses_zero_messages() {
        let messages = vec![
            ChatMessage::Assistant("# Cached\n\nMarkdown body".to_string()),
            ChatMessage::User("next prompt".to_string()),
            ChatMessage::Assistant("final answer".to_string()),
        ];
        let revisions = vec![1, 2, 3];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        let _ = cache.viewport(0, 0, 4);
        assert_eq!(builds.get(), 3);
        assert_eq!(parses.get(), 2);

        builds.set(0);
        parses.set(0);
        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        let _ = cache.viewport(0, 2, 4);

        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);
        assert_eq!(cache.last_prepare_visited(), 0);
    }

    #[test]
    fn assistant_delta_rebuilds_only_the_final_message() {
        let mut messages = vec![
            ChatMessage::User("question".to_string()),
            ChatMessage::Assistant("first".to_string()),
            ChatMessage::Assistant("stream".to_string()),
        ];
        let mut revisions = vec![1, 2, 3];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            32,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        builds.set(0);
        parses.set(0);

        let ChatMessage::Assistant(text) = &mut messages[2] else {
            unreachable!();
        };
        text.push_str("ing delta");
        revisions[2] = 4;
        cache.invalidate(2);
        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            32,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );

        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 1);
    }

    #[test]
    fn markdown_theme_color_change_rebuilds_wrapped_lines_once() {
        let messages = vec![ChatMessage::Assistant(
            "# Heading\n\nUse `cargo test`.".to_string(),
        )];
        let revisions = vec![1];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &theme,
            theme.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        builds.set(0);
        parses.set(0);

        let mut changed = theme;
        changed.markdown_inline_code = Color::Rgb(1, 2, 3);
        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &changed,
            changed.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 1);

        builds.set(0);
        parses.set(0);
        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &changed,
            changed.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);
        assert_eq!(cache.last_prepare_visited(), 0);
    }

    #[test]
    fn color_level_identity_rebuilds_wrapped_lines_once() {
        use crate::terminal_capabilities::TerminalColorLevel;

        let messages = vec![ChatMessage::Assistant("cached body".to_string())];
        let revisions = vec![1];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &theme,
            theme.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        builds.set(0);
        parses.set(0);

        let mut changed = theme;
        changed.color_level = TerminalColorLevel::Ansi256;
        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &changed,
            changed.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 1);

        builds.set(0);
        parses.set(0);
        prepare_with_theme_and_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            &changed,
            changed.syntax_theme_revision,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);
        assert_eq!(cache.last_prepare_visited(), 0);
    }

    #[test]
    fn syntax_theme_revision_rebuilds_highlighted_wrapped_lines_once() {
        let messages = vec![ChatMessage::Assistant(
            "```rust\nfn highlighted() {}\n```".to_string(),
        )];
        let revisions = vec![1];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        builds.set(0);
        parses.set(0);

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            2,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 1);

        builds.set(0);
        parses.set(0);
        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            2,
            0,
            RenderCounters::new(&builds, &parses),
        );
        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);
        assert_eq!(cache.last_prepare_visited(), 0);
    }

    #[test]
    fn spinner_frames_preserve_patch_byte_length_and_display_width() {
        let expected_byte_length = SPINNER_FRAMES[0].len();

        for frame in SPINNER_FRAMES {
            assert_eq!(frame.len(), expected_byte_length);
            assert_eq!(frame.width(), 1);
        }
    }

    #[test]
    fn spinner_patch_requires_matching_syntax_theme_revision() {
        let messages = vec![ChatMessage::ToolCall {
            id: "running".to_string(),
            name: "read".to_string(),
            target: None,
            status: "running".to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        }];
        let revisions = vec![1];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        builds.set(0);
        parses.set(0);

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            2,
            2,
            RenderCounters::new(&builds, &parses),
        );

        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 0);
    }

    #[test]
    fn builder_receives_initial_and_selectively_invalidated_message_indices() {
        let messages = vec![
            ChatMessage::System {
                text: "zero".to_string(),
                expanded: false,
            },
            ChatMessage::System {
                text: "one".to_string(),
                expanded: false,
            },
            ChatMessage::System {
                text: "two".to_string(),
                expanded: false,
            },
        ];
        let mut revisions = vec![1, 2, 3];
        let built_indices = RefCell::new(Vec::new());
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 40, 0, false).with_syntax_theme_revision(1),
            |index, message, _, _, _, _| {
                built_indices.borrow_mut().push(index);
                vec![Line::from(format!("{message:?}"))]
            },
        );
        assert_eq!(*built_indices.borrow(), vec![0, 1, 2]);
        assert_eq!(cache.last_prepare_visited(), messages.len());

        built_indices.borrow_mut().clear();
        revisions[1] += 1;
        cache.invalidate(1);
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 40, 0, false).with_syntax_theme_revision(1),
            |index, message, _, _, _, _| {
                built_indices.borrow_mut().push(index);
                vec![Line::from(format!("{message:?}"))]
            },
        );

        assert_eq!(*built_indices.borrow(), vec![1]);
        assert_eq!(cache.last_prepare_visited(), 1);
    }

    #[test]
    fn ten_thousand_messages_search_once_then_steady_scroll_and_navigation_scan_zero() {
        let messages = (0..10_000)
            .map(|index| ChatMessage::System {
                text: format!("message {index} needle"),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=10_000).collect::<Vec<u64>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );

        let mut search = TranscriptSearchState::default();
        search.open_new();
        search.replace_query("needle");
        search.refresh_with(cache.content_generation(), 0, |query| {
            cache.search(0, query)
        });
        assert_eq!(search.match_count(), 10_000);
        assert_eq!(cache.last_search_lines_visited(), 10_000);

        search.refresh_with(cache.content_generation(), 0, |_| unreachable!());
        let _ = cache.viewport(0, 5_000, 20);
        search.refresh_with(cache.content_generation(), 5_000, |_| unreachable!());
        search.next();
        search.previous();
        assert_eq!(search.scan_count_for_test(), 1);
    }

    #[test]
    fn transcript_search_ignores_unchanged_render_frames_and_rescans_only_changed_entries() {
        let messages = (0..5_000)
            .map(|index| ChatMessage::System {
                text: format!("message {index} needle"),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let mut revisions = (1..=5_000).collect::<Vec<u64>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );

        let mut search = TranscriptSearchState::default();
        search.open_new();
        search.replace_query("needle");
        search.refresh_with(cache.content_generation(), 0, |query| {
            cache.search(0, query)
        });
        assert_eq!(cache.last_search_lines_visited(), 5_000);

        for _ in 0..100 {
            search.refresh_with(cache.content_generation(), 0, |_| unreachable!());
        }
        assert_eq!(search.scan_count_for_test(), 1);

        revisions[4_999] += 1;
        cache.invalidate(4_999);
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );
        search.refresh_with(cache.content_generation(), 0, |query| {
            cache.search(0, query)
        });

        assert_eq!(cache.last_search_lines_visited(), 1);
        assert_eq!(search.scan_count_for_test(), 2);
        assert_eq!(search.match_count(), 5_000);
    }

    #[test]
    fn thousand_streaming_blocks_rebuild_only_the_active_tail() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            tx,
            "test".to_string(),
            "mock".to_string(),
            "/tmp".to_string(),
        );
        for index in 0..1_000 {
            state.update(TuiEvent::MessageDelta(format!("block {index}\n\n")));
        }

        assert_eq!(state.transcript.messages.len(), 1_000);
        assert!(
            state
                .transcript
                .messages
                .iter()
                .all(|message| matches!(message, ChatMessage::AssistantChunk { .. }))
        );
        let frozen_revisions = state.transcript.message_revisions.clone();
        let theme = theme();
        let built_indices = RefCell::new(Vec::new());
        let rebuilt_text_bytes = Cell::new(0);
        state.transcript.render_cache.prepare(
            &state.transcript.messages,
            &state.transcript.message_revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false).with_syntax_theme_revision(1),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                if let ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. } =
                    message
                {
                    rebuilt_text_bytes.set(rebuilt_text_bytes.get() + text.len());
                }
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
        assert_eq!(state.transcript.render_cache.last_prepare_visited(), 1_000);

        built_indices.borrow_mut().clear();
        rebuilt_text_bytes.set(0);
        state.update(TuiEvent::MessageDelta("live tail\n".to_string()));
        state.transcript.render_cache.prepare(
            &state.transcript.messages,
            &state.transcript.message_revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false).with_syntax_theme_revision(1),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                if let ChatMessage::Assistant(text) | ChatMessage::AssistantChunk { text, .. } =
                    message
                {
                    rebuilt_text_bytes.set(rebuilt_text_bytes.get() + text.len());
                }
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );

        assert_eq!(*built_indices.borrow(), vec![1_000]);
        assert_eq!(state.transcript.render_cache.last_prepare_visited(), 1);
        assert_eq!(rebuilt_text_bytes.get(), "live tail\n".len());
        assert_eq!(
            &state.transcript.message_revisions[..1_000],
            frozen_revisions.as_slice()
        );

        built_indices.borrow_mut().clear();
        state.transcript.render_cache.prepare(
            &state.transcript.messages,
            &state.transcript.message_revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false).with_syntax_theme_revision(1),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
        assert!(built_indices.borrow().is_empty());
        assert_eq!(state.transcript.render_cache.last_prepare_visited(), 0);

        let _ = state.transcript.render_cache.viewport(0, 500, 20);
        state.transcript.render_cache.prepare(
            &state.transcript.messages,
            &state.transcript.message_revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false).with_syntax_theme_revision(1),
            |index, message, theme, width, tick, force_expand| {
                built_indices.borrow_mut().push(index);
                build_lines_for_messages(
                    std::slice::from_ref(message),
                    theme,
                    width,
                    tick,
                    force_expand,
                )
            },
        );
        assert!(built_indices.borrow().is_empty());
        assert_eq!(state.transcript.render_cache.last_prepare_visited(), 0);

        for (width, theme, syntax_revision, force_expand) in [
            (79, theme, 1, false),
            (
                79,
                Theme::named(orca_core::config::ThemeName::Light),
                1,
                false,
            ),
            (
                79,
                Theme::named(orca_core::config::ThemeName::Light),
                2,
                false,
            ),
            (
                79,
                Theme::named(orca_core::config::ThemeName::Light),
                2,
                true,
            ),
        ] {
            built_indices.borrow_mut().clear();
            state.transcript.render_cache.prepare(
                &state.transcript.messages,
                &state.transcript.message_revisions,
                TranscriptRenderContext::new(&theme, width, 0, force_expand)
                    .with_syntax_theme_revision(syntax_revision),
                |index, message, theme, width, tick, force_expand| {
                    built_indices.borrow_mut().push(index);
                    build_lines_for_messages(
                        std::slice::from_ref(message),
                        theme,
                        width,
                        tick,
                        force_expand,
                    )
                },
            );
            assert_eq!(built_indices.borrow().len(), 1_001);
            assert_eq!(state.transcript.render_cache.last_prepare_visited(), 1_001);
        }
    }

    #[test]
    fn assistant_chunk_selection_preserves_checkpoint_spacing_and_code() {
        let messages = vec![
            ChatMessage::AssistantChunk {
                text: "first paragraph\n\n".to_string(),
                trailing_blank: true,
            },
            ChatMessage::AssistantChunk {
                text: "```rust\nfn main() {}\n```\n".to_string(),
                trailing_blank: false,
            },
            ChatMessage::Assistant("tail".to_string()),
        ];
        let revisions = vec![1, 2, 3];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |index, message, theme, width, tick, force_expand| {
                // Unlike the single-message-slice pattern used elsewhere in this
                // file's cache-mechanics tests, this test renders `AssistantChunk`
                // sequences, whose first line (the `●` gutter vs. continuation
                // indent) depends on genuine adjacency, so the real previous
                // sibling must be threaded through instead of isolating `message`.
                let previous = index.checked_sub(1).and_then(|i| messages.get(i));
                build_lines_for_message_after(
                    previous,
                    message,
                    theme,
                    width,
                    tick,
                    force_expand,
                    None,
                )
            },
        );

        // One `●` opens the reply; the fenced code line and "tail" both
        // continue it (indent only). "tail" is the stream's still-growing end,
        // held as `Assistant` while the finished blocks before it froze into
        // chunks, so it is the same answer rather than a new one — no `●` of
        // its own, and no blank separator, since `leading_blank` doesn't insert
        // one after a plain `AssistantChunk`.
        assert_eq!(
            cache.extract_text(&selection((0, 0), (99, 99))),
            " ●  first paragraph\n\n      fn main() {}\n    tail"
        );
    }

    #[test]
    fn tick_patches_running_or_receiving_spinners_without_rebuilding_messages() {
        let tool = |id: &str, status: &str| ChatMessage::ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            target: None,
            status: status.to_string(),
            output: None,
            diff: None,
            kind: None,
            expanded: false,
        };
        let messages = vec![
            ChatMessage::Assistant("stable markdown".to_string()),
            tool("running", "running"),
            tool("receiving", "receiving"),
            tool("completed", "completed"),
        ];
        let revisions = vec![1, 2, 3, 4];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        let before = cache.entries[1].as_ref().unwrap().wrapped_lines[0]
            .text
            .clone();
        builds.set(0);
        parses.set(0);
        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            40,
            1,
            2,
            RenderCounters::new(&builds, &parses),
        );
        let after = cache.entries[1].as_ref().unwrap().wrapped_lines[0]
            .text
            .clone();

        assert_eq!(builds.get(), 0);
        assert_eq!(parses.get(), 0);
        assert_ne!(before, after);
    }

    #[test]
    fn thousands_of_messages_render_a_bounded_viewport_window() {
        let messages = (0..5_000)
            .map(|index| ChatMessage::System {
                text: format!("message {index}"),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=messages.len() as u64).collect::<Vec<_>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone()), Line::from("")],
                _ => unreachable!(),
            },
        );
        let viewport = cache.viewport(0, 7_000, 20);

        assert_eq!(cache.len(), 5_000);
        assert!(viewport.rendered_message_count <= 12);
        assert!(viewport.last_message <= viewport.first_message + 12);
    }

    #[test]
    fn offsets_above_u16_max_remain_representable_and_navigable() {
        let messages = (0..40_000)
            .map(|index| ChatMessage::System {
                text: format!("message {index}"),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=messages.len() as u64).collect::<Vec<_>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone()), Line::from("")],
                _ => unreachable!(),
            },
        );
        let viewport = cache.viewport(0, 70_000, 20);

        assert_eq!(viewport.total_height, 80_000);
        assert_eq!(viewport.scroll_offset, 70_000);
        assert!(viewport.first_message > u16::MAX as usize / 2);
    }

    #[test]
    fn retained_prefix_rebases_total_height_and_visible_message_indices() {
        let messages = (0..100)
            .map(|index| ChatMessage::System {
                text: format!("message {index}"),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=messages.len() as u64).collect::<Vec<_>>();
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );
        let viewport = cache.viewport(50, 0, 10);

        assert_eq!(viewport.total_height, 50);
        assert_eq!(viewport.first_message, 50);
        assert_eq!(viewport.last_message, 60);
        assert_eq!(viewport.lines[0].spans[0].content, "message 50");
        assert_eq!(viewport.lines[9].spans[0].content, "message 59");
    }

    #[test]
    fn tall_message_discards_complete_logical_lines_before_materializing_rows() {
        let messages = vec![
            ChatMessage::System {
                text: "tall".to_string(),
                expanded: false,
            },
            ChatMessage::System {
                text: "tail".to_string(),
                expanded: false,
            },
        ];
        let revisions = vec![1, 2];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } if text == "tall" => (0..70_000)
                    .map(|index| Line::from(format!("line {index}")))
                    .collect(),
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );
        let viewport = cache.viewport(0, 69_980, 20);

        assert_eq!(viewport.scroll_offset, 69_980);
        assert!(viewport.lines.len() <= 21);
        assert_eq!(viewport.lines[0].spans[0].content, "line 69980");
    }

    #[test]
    fn tall_message_bounds_logical_lines_at_the_top_of_the_viewport() {
        let messages = vec![ChatMessage::System {
            text: "tall".to_string(),
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, _, _, _, _, _| {
                (0..70_000)
                    .map(|index| Line::from(format!("line {index}")))
                    .collect()
            },
        );
        let viewport = cache.viewport(0, 0, 20);

        assert!(viewport.lines.len() <= 20);
        assert_eq!(viewport.lines[0].spans[0].content, "line 0");
        assert_eq!(viewport.lines[19].spans[0].content, "line 19");
    }

    #[test]
    fn trimming_stops_after_the_first_partially_visible_wrapped_line() {
        let messages = vec![
            ChatMessage::System {
                text: "wrapped".to_string(),
                expanded: false,
            },
            ChatMessage::System {
                text: "later".to_string(),
                expanded: false,
            },
        ];
        let revisions = vec![1, 2];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 5, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } if text == "wrapped" => {
                    vec![Line::from("abcdefghijklmnopqrstuvwxy")]
                }
                ChatMessage::System { .. } => vec![Line::from("b"), Line::from("c")],
                _ => unreachable!(),
            },
        );
        let viewport = cache.viewport(0, 3, 4);

        assert_eq!(viewport.lines.len(), 4);
        assert_eq!(viewport.lines[0].spans[0].content, "pqrst");
        assert_eq!(viewport.lines[1].spans[0].content, "uvwxy");
        assert_eq!(viewport.lines[2].spans[0].content, "b");
        assert_eq!(viewport.lines[3].spans[0].content, "c");
    }

    #[test]
    fn one_logical_line_above_u16_rows_rebases_to_the_requested_row() {
        let body = format!("{}Z{}", "a".repeat(69_980), "b".repeat(19));
        let messages = vec![ChatMessage::System {
            text: "huge".to_string(),
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 1, 0, false),
            |_, _, _, _, _, _| vec![Line::from(body.clone())],
        );
        let viewport = cache.viewport(0, 69_980, 20);

        assert_eq!(viewport.total_height, 70_000);
        assert_eq!(viewport.scroll_offset, 69_980);
        assert_eq!(viewport.lines[0].spans[0].content, "Z");
    }

    #[test]
    fn oversized_logical_line_bounds_materialized_content_at_the_top() {
        let body = "a".repeat(70_000);
        let messages = vec![ChatMessage::System {
            text: "huge".to_string(),
            expanded: false,
        }];
        let revisions = vec![1];
        let mut cache = TranscriptRenderCache::default();
        let theme = theme();

        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 1, 0, false),
            |_, _, _, _, _, _| vec![Line::from(body.clone())],
        );
        let viewport = cache.viewport(0, 0, 20);
        let materialized_width = viewport
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.width())
            .sum::<usize>();

        assert_eq!(viewport.lines.len(), 20);
        assert_eq!(materialized_width, 20);
        assert!(
            cache.oversized_storage_segments(0, 0) <= 2,
            "the cache must not retain one Line/Span/String allocation per visual row"
        );
    }

    #[test]
    fn terminal_width_change_recomputes_layout_and_clamps_scroll() {
        let messages = vec![ChatMessage::Assistant(
            "a deliberately long markdown paragraph that wraps differently".repeat(8),
        )];
        let revisions = vec![1];
        let builds = Cell::new(0);
        let parses = Cell::new(0);
        let mut cache = TranscriptRenderCache::default();

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            80,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        let wide_height = cache.viewport(0, usize::MAX, 5).total_height;
        builds.set(0);
        parses.set(0);

        prepare_with_counters(
            &mut cache,
            &messages,
            &revisions,
            20,
            1,
            0,
            RenderCounters::new(&builds, &parses),
        );
        let narrow = cache.viewport(0, usize::MAX, 5);

        assert_eq!(builds.get(), 1);
        assert_eq!(parses.get(), 1);
        assert!(narrow.total_height > wide_height);
        assert_eq!(narrow.scroll_offset, narrow.total_height.saturating_sub(5));
    }

    #[test]
    fn transcript_reflow_is_budgeted_and_converges() {
        let messages = (0..5_000)
            .map(|index| ChatMessage::System {
                text: format!(
                    "message {index}: {}",
                    "content that changes wrapped height ".repeat(3)
                ),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=5_000).collect::<Vec<u64>>();
        let theme = theme();
        let mut cache = TranscriptRenderCache::default();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );

        let visible_height = 12;
        let mut requested_scroll = cache.cumulative_heights[2_500];
        let anchor_message = cache
            .viewport(0, requested_scroll, visible_height)
            .first_message;
        let mut calls = 0;
        loop {
            let visible_before = cache
                .viewport(0, requested_scroll, visible_height)
                .rendered_message_count;
            let adjusted = cache.prepare(
                &messages,
                &revisions,
                TranscriptRenderContext::new(&theme, 20, 0, false)
                    .with_reflow_window(0, requested_scroll, visible_height)
                    .with_reflow_entry_budget(32),
                |_, message, _, _, _, _| match message {
                    ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                    _ => unreachable!(),
                },
            );
            requested_scroll = adjusted.adjusted_scroll.unwrap_or(requested_scroll);
            assert!(
                cache.last_prepare_visited() <= visible_before + 32,
                "visited {} entries with {visible_before} visible",
                cache.last_prepare_visited()
            );
            assert_eq!(
                cache
                    .viewport(0, requested_scroll, visible_height)
                    .first_message,
                anchor_message
            );
            calls += 1;
            if !cache.reflow_pending_for_test() {
                break;
            }
            assert!(calls < 200, "budgeted reflow did not converge");
        }

        let mut unlimited = TranscriptRenderCache::default();
        unlimited.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 20, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );
        assert_eq!(
            cache.viewport(0, 0, usize::MAX).total_height,
            unlimited.viewport(0, 0, usize::MAX).total_height
        );
    }

    #[test]
    fn transcript_reflow_has_a_default_entry_budget() {
        let messages = (0..5_000)
            .map(|index| ChatMessage::System {
                text: format!(
                    "message {index}: {}",
                    "content that changes wrapped height ".repeat(3)
                ),
                expanded: false,
            })
            .collect::<Vec<_>>();
        let revisions = (1..=5_000).collect::<Vec<u64>>();
        let theme = theme();
        let mut cache = TranscriptRenderCache::default();
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 80, 0, false),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );

        let visible_height = 12;
        let requested_scroll = cache.cumulative_heights[2_500];
        let visible_before = cache
            .viewport(0, requested_scroll, visible_height)
            .rendered_message_count;
        cache.prepare(
            &messages,
            &revisions,
            TranscriptRenderContext::new(&theme, 20, 0, false).with_reflow_window(
                0,
                requested_scroll,
                visible_height,
            ),
            |_, message, _, _, _, _| match message {
                ChatMessage::System { text, .. } => vec![Line::from(text.clone())],
                _ => unreachable!(),
            },
        );

        assert!(
            cache.last_prepare_visited() <= visible_before + 64,
            "default reflow visited {} entries with {visible_before} visible",
            cache.last_prepare_visited()
        );
        assert!(cache.reflow_pending_for_test());
    }

    /// Every row the transcript draws for messages full of emoji sequences,
    /// flags, CJK and ambiguous-width characters fits the width. Messages
    /// come out of `build_lines_for_messages` unwrapped; the rows on screen
    /// are the ones the transcript's own wrapper makes from them.
    #[test]
    fn messages_with_emoji_sequences_and_cjk_stay_within_the_width() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let text = "构建完成 👩‍💻 🇨🇳 ™ ½ — 修改了 `foo_bar.rs`，共 12 处：👍🏽 ✔️ ⚠️ ".repeat(3);
        let (mut lines, mut rows) = (0, 0);
        for width in [20, 41, 80] {
            for message in [
                ChatMessage::Assistant(text.clone()),
                ChatMessage::User(text.clone()),
            ] {
                for line in build_lines_for_messages(
                    std::slice::from_ref(&message),
                    &theme,
                    width,
                    0,
                    false,
                ) {
                    lines += 1;
                    let wrapped = super::wrap_line_hanging(&line, width as u16);
                    for row in wrapped.materialize_rows(0, wrapped.row_count()) {
                        rows += 1;
                        assert!(row.width() <= width, "width {width}: {row:?}");
                    }
                }
            }
        }
        // The text is far wider than every width, so it must have wrapped.
        assert!(rows > lines, "{rows} rows from {lines} lines");
    }
}
