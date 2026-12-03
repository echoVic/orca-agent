use chrono::{DateTime, Utc};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

use super::DetailsTab;
use crate::chrome;
use crate::surface_projection::TurnUsage;
use crate::surfaces::usage_status::{count, money, remaining_context};
use crate::theme::Theme;
use crate::transcript_state::ChatMessage;
use crate::types::AppState;

#[derive(Default)]
pub(crate) struct DetailsScroll {
    offset: usize,
    maximum: usize,
    page_height: usize,
}

impl DetailsScroll {
    pub(crate) fn fit(&mut self, rows: usize, height: u16) -> usize {
        self.page_height = usize::from(height);
        self.maximum = rows.saturating_sub(self.page_height);
        self.offset = self.offset.min(self.maximum);
        self.offset
    }

    pub(crate) fn scroll(&mut self, step: isize) {
        self.offset = self.offset.saturating_add_signed(step).min(self.maximum);
    }

    pub(crate) fn page(&mut self, upward: bool) {
        self.scroll(if upward {
            -(self.page_height as isize)
        } else {
            self.page_height as isize
        });
    }
}

pub(crate) fn render_details(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    theme: &Theme,
    now: DateTime<Utc>,
    tab: DetailsTab,
) {
    let lines = match tab {
        DetailsTab::Overview | DetailsTab::Review => {
            unreachable!("Overview and Review have their own rendering")
        }
        DetailsTab::Plan => plan_tab(state, theme, area.width),
        DetailsTab::Usage => usage_tab(state, theme, now, area.width),
    };
    let console = state.console.as_mut().expect("console is open");
    let scroll = match tab {
        DetailsTab::Overview | DetailsTab::Review => {
            unreachable!("Overview and Review have their own scrolling")
        }
        DetailsTab::Plan => &mut console.plan_scroll,
        DetailsTab::Usage => &mut console.usage_scroll,
    };
    let row_count = lines
        .iter()
        .map(|line| crate::transcript_view::wrapped_row_count(line, usize::from(area.width)))
        .sum::<usize>();
    let offset = scroll.fit(row_count, area.height);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((offset as u16, 0)),
        area,
    );
}

pub(crate) fn latest_plan(
    state: &AppState,
) -> Option<(Option<&str>, &[orca_core::plan_types::PlanItem], bool)> {
    state
        .current_plan()
        .map(|(explanation, plan)| {
            (
                explanation.as_deref(),
                plan.as_slice(),
                state.plan_update_failed(),
            )
        })
        .or_else(|| {
            state
                .transcript
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    ChatMessage::PlanUpdate { explanation, plan } => {
                        Some((explanation.as_deref(), plan.as_slice(), false))
                    }
                    _ => None,
                })
        })
}

fn plan_tab(state: &AppState, theme: &Theme, width: u16) -> Vec<Line<'static>> {
    if let Some((explanation, plan, failed)) = latest_plan(state) {
        crate::ui::plan_lines(explanation, plan, failed, theme, width)
    } else {
        vec![Line::styled(
            "No plan yet. Orca shows one when the model writes a plan.",
            theme.muted_style(),
        )]
    }
}

fn usage_tab(
    state: &AppState,
    theme: &Theme,
    now: DateTime<Utc>,
    width: u16,
) -> Vec<Line<'static>> {
    #[cfg(test)]
    let offset = chrono::FixedOffset::east_opt(8 * 3600);
    #[cfg(not(test))]
    let offset = None;
    let usage = state.usage();
    let token_cost = money((usage.estimated_cost_usd - usage.service.cost_usd).max(0.0));
    let cost = money(usage.estimated_cost_usd);
    let fees = money(usage.service.cost_usd);
    let fees_units = usage.service.billed_units();
    let fees_label = if fees_units.is_empty() {
        format!("Tool fees {fees}")
    } else {
        format!("Tool fees {fees} · {fees_units}")
    };
    let cached = cache_percent(usage.cache_tokens, usage.input_tokens);
    let tokens = format!(
        "{} input · {} output · {} uncached",
        count(usage.input_tokens),
        count(usage.output_tokens),
        count(usage.input_tokens.saturating_sub(usage.cache_tokens))
    );
    let mut lines = vec![
        Line::styled(
            format!("Estimated cost {cost} · Token spend {token_cost}"),
            theme.accent_style(),
        ),
        Line::styled(fees_label, theme.muted_style()),
        Line::styled(tokens, theme.muted_style()),
        Line::styled(format!("Cache hit rate {cached:.1}%"), theme.muted_style()),
        Line::styled(remaining_context(state), theme.muted_style()),
        Line::default(),
        Line::styled(
            crate::surfaces::model_mode::peak_label(now, offset),
            theme.muted_style(),
        ),
        Line::default(),
    ];
    let turns = state.surface_metrics.turns();
    if turns.is_empty() {
        lines.push(Line::styled(
            "No completed turns since Orca started.",
            theme.muted_style(),
        ));
    } else {
        lines.extend(turn_lines(turns.iter().rev(), theme, width));
    }
    lines
}

pub(crate) fn cache_percent(cached: u64, input: u64) -> f64 {
    if input == 0 {
        0.0
    } else {
        100.0 * cached.min(input) as f64 / input as f64
    }
}

fn turn_lines<'a>(
    turns: impl Iterator<Item = &'a TurnUsage> + Clone,
    theme: &Theme,
    width: u16,
) -> Vec<Line<'static>> {
    let max_cost = turns.clone().map(|turn| turn.cost_usd).fold(0.0, f64::max);
    let tokens = |turn: &TurnUsage| turn.input_tokens.saturating_add(turn.output_tokens) as f64;
    let max_tokens = turns.clone().map(tokens).fold(0.0, f64::max);
    turns
        .map(|turn| {
            let fraction = if max_cost > 0.0 {
                turn.cost_usd / max_cost
            } else {
                tokens(turn) / max_tokens.max(1.0)
            };
            let cost = format!("${:.4}", turn.cost_usd);
            let subtitle = format!(
                " {cost} · {:.0}% cached",
                cache_percent(turn.cache_tokens, turn.input_tokens)
            );
            let index = format!("#{} ", turn.index);
            let bar_width = width
                .saturating_sub((index.chars().count() + subtitle.chars().count()) as u16)
                .min(12);
            let price_style = if turn.peak {
                ratatui::style::Style::default().fg(theme.warning)
            } else {
                theme.muted_style()
            };
            Line::from(vec![
                Span::styled(index, theme.muted_style()),
                chrome::usage_bar(theme, fraction, bar_width),
                Span::styled(subtitle, price_style),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface_projection::TurnUsage;

    #[test]
    fn usage_tab_scales_bars_to_the_largest_turn() {
        let theme = Theme::named(orca_core::config::ThemeName::Dark);
        let turns = [
            TurnUsage {
                index: 1,
                cost_usd: 0.0123,
                input_tokens: 100,
                output_tokens: 12,
                cache_tokens: 91,
                peak: false,
            },
            TurnUsage {
                index: 2,
                cost_usd: 0.0246,
                input_tokens: 250,
                output_tokens: 20,
                cache_tokens: 0,
                peak: true,
            },
        ];
        let rows = turn_lines(turns.iter().rev(), &theme, 47);
        let lines: Vec<_> = rows.iter().map(ToString::to_string).collect();
        assert!(lines[0].starts_with("#2 ") && lines[0].contains("$0.0246 · 0% cached"));
        assert!(lines[1].starts_with("#1 ") && lines[1].contains("$0.0123 · 91% cached"));
        assert_eq!(
            lines[0].matches('█').count(),
            2 * lines[1].matches('█').count()
        );
    }
}
