use crate::app::{App, Overlay, ViewTab};
use crate::colab::{
    format_balance_1dp, format_balance_clean, format_colab_capsule, format_rate_1dp,
    ColabCapsuleKind, ColabState,
};
use crate::gpu::format_gpu_capsule_candidates;
use crate::model::*;
use crate::ui_events::render_events_tab;
use crate::ui_modals::{
    render_account_switch_modal, render_colab_stop_modal, render_command_modal, render_help_modal,
    render_host_login_switch_modal, render_text_overlay,
};
use crate::ui_overview::render_overview_pane;
use crate::ui_quota::render_quota_tab;
use crate::ui_work::{render_work_card_overlay, render_work_tab};
use crate::width::{display_width, truncate, wrap_text};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;
use std::collections::HashSet;

pub(crate) const NARROW_BREAKPOINT: u16 = 110;
pub(crate) const COMPACT_BREAKPOINT: u16 = 70;

// Strict semantic palette: 4 status colors + adaptive grayscale (Color::Reset / Color::DarkGray).
// Works cleanly on both dark and light terminals without hard-coded RGB backgrounds.
pub(crate) const STATUS_PENDING: Color = Color::Yellow;
pub(crate) const STATUS_RUNNING: Color = Color::Green;
pub(crate) const STATUS_QUEUED: Color = Color::Cyan;
pub(crate) const STATUS_FAILED: Color = Color::Red;

pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    app.last_terminal_width = area.width;
    if area.width < 20 || area.height < 8 {
        frame.render_widget(Paragraph::new("窗口过小"), area);
        return;
    }

    let alerts = app.snapshot.effective_alerts();
    let alert_h: u16 = compute_alert_strip_height(&alerts, app.tab, area.width);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(alert_h),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(area);

    render_top_bar(frame, app, chunks[0]);
    if alert_h > 0 {
        render_alert_strip(frame, &alerts, app.tab, chunks[1]);
    }

    let body_area = chunks[2];
    match app.tab {
        ViewTab::Work => render_work_tab(frame, app, body_area),
        ViewTab::Overview => render_overview_pane(frame, app, body_area),
        ViewTab::Quota => render_quota_tab(frame, app, body_area),
        ViewTab::Events => render_events_tab(frame, app, body_area),
    }

    render_bottom_bar(frame, app, chunks[3]);

    match &app.overlay {
        Overlay::None => {}
        Overlay::FullResult { .. } => render_text_overlay(frame, app, body_area, true),
        Overlay::DiffStat { .. } => render_text_overlay(frame, app, body_area, false),
        Overlay::WorkCard { .. } => render_work_card_overlay(frame, app, body_area),
        Overlay::ConfirmAccountSwitch {
            id,
            email,
            current_active,
            is_already_active,
            running_count,
        } => {
            let current_host = app.snapshot.agy_accounts.host_login_display();
            render_account_switch_modal(
                frame,
                area,
                id,
                email,
                current_active.as_deref(),
                &current_host,
                *is_already_active,
                *running_count,
            );
        }
        Overlay::ConfirmHostLoginSwitch {
            id,
            email,
            bare_running_count,
            current_host,
            force_suggested,
        } => {
            let agy = &app.snapshot.agy_accounts;
            let delegate_desc = if agy.auto_switch.enabled {
                "auto".to_string()
            } else if let Some(active) = agy.active.as_deref().filter(|s| !s.is_empty()) {
                format!("固定 {active}")
            } else {
                "未设".to_string()
            };
            render_host_login_switch_modal(
                frame,
                area,
                id,
                email,
                *bare_running_count,
                current_host,
                *force_suggested,
                &delegate_desc,
            );
        }
        Overlay::ConfirmColabStop {
            session_name,
            gpu,
            rate_per_hr_x100,
            balance_x100,
            active_assignments,
            run_name,
            step,
            idle_reason,
        } => render_colab_stop_modal(
            frame,
            area,
            session_name.as_deref(),
            gpu,
            *rate_per_hr_x100,
            *balance_x100,
            *active_assignments,
            run_name.as_deref(),
            *step,
            idle_reason.as_deref(),
        ),
        Overlay::CommandModal {
            action_label,
            command,
            note,
        } => render_command_modal(frame, area, action_label, command, note),
        Overlay::Help => render_help_modal(frame, area),
    }
}

fn format_alert_message_for_tab(alert: &ActiveAlertItem, tab: ViewTab) -> String {
    let cur_tab_num: u8 = match tab {
        ViewTab::Overview => 1,
        ViewTab::Work => 2,
        ViewTab::Quota => 3,
        ViewTab::Events => 4,
    };
    if alert.target_tab != cur_tab_num {
        return alert.message.clone();
    }
    let needle = format!("→ 按 {cur_tab_num}");
    let stripped = if let Some(pos) = alert.message.find(&needle) {
        alert.message[..pos].trim_end()
    } else {
        alert.message.as_str()
    };
    if tab == ViewTab::Work && alert.target_id.is_some() {
        format!("{stripped}（按 2 定位）")
    } else {
        stripped.to_string()
    }
}

fn compute_alert_strip_height(alerts: &[ActiveAlertItem], tab: ViewTab, width: u16) -> u16 {
    if alerts.is_empty() {
        return 0;
    }
    if width < NARROW_BREAKPOINT {
        return 1;
    }
    if alerts.len() <= 1 {
        return 1;
    }
    let prefix = format!(" ▲ 告警({})  ", alerts.len());
    let first = format!(
        "[{}] {}",
        alerts[0].label,
        format_alert_message_for_tab(&alerts[0], tab)
    );
    let second = format!(
        "[{}] {}",
        alerts[1].label,
        format_alert_message_for_tab(&alerts[1], tab)
    );
    let extra = if alerts.len() > 2 {
        format!("  + 另有 {} 条", alerts.len() - 2)
    } else {
        String::new()
    };
    let single_w = display_width(&prefix)
        + display_width(&first)
        + 5 // "  │  "
        + display_width(&second)
        + display_width(&extra);
    if single_w <= width as usize {
        1
    } else {
        2
    }
}

fn render_alert_strip(frame: &mut Frame, alerts: &[ActiveAlertItem], tab: ViewTab, area: Rect) {
    if alerts.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    let w = area.width as usize;
    let has_p0 = alerts.iter().any(|a| a.level == AlertLevel::P0);
    let banner_color = if has_p0 { STATUS_FAILED } else { STATUS_PENDING };
    let badge_style = Style::default()
        .fg(banner_color)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);

    let prefix_txt = format!(" ▲ 告警({}) ", alerts.len());
    let prefix_w = display_width(&prefix_txt);

    let format_item = |a: &ActiveAlertItem| -> (String, Color) {
        let c = if a.level == AlertLevel::P0 {
            STATUS_FAILED
        } else {
            STATUS_PENDING
        };
        let msg = format_alert_message_for_tab(a, tab);
        (format!("[{}] {msg}", a.label), c)
    };

    if area.height == 1 {
        let mut spans = vec![Span::styled(prefix_txt, badge_style), Span::raw(" ")];
        let mut used = prefix_w + 1;
        if alerts.len() == 1 {
            let (txt, c) = format_item(&alerts[0]);
            spans.push(Span::styled(
                truncate(&txt, w.saturating_sub(used)),
                Style::default().fg(c).add_modifier(Modifier::BOLD),
            ));
        } else if area.width < NARROW_BREAKPOINT {
            let extra = format!(" +另有{}条", alerts.len() - 1);
            let extra_w = display_width(&extra);
            let (txt, c) = format_item(&alerts[0]);
            let avail = w.saturating_sub(used + extra_w);
            spans.push(Span::styled(
                truncate(&txt, avail),
                Style::default().fg(c).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(extra, muted()));
        } else {
            let (t1, c1) = format_item(&alerts[0]);
            let (t2, c2) = format_item(&alerts[1]);
            let extra = if alerts.len() > 2 {
                format!("  + 另有 {} 条", alerts.len() - 2)
            } else {
                String::new()
            };
            let sep = "  │  ";
            let need = display_width(&t1)
                + display_width(sep)
                + display_width(&t2)
                + display_width(&extra);
            if used + need <= w {
                spans.push(Span::styled(
                    t1,
                    Style::default().fg(c1).add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(sep, muted()));
                spans.push(Span::styled(
                    t2,
                    Style::default().fg(c2).add_modifier(Modifier::BOLD),
                ));
                if !extra.is_empty() {
                    spans.push(Span::styled(extra, muted()));
                }
            } else {
                let tail = format!("  + 另有 {} 条", alerts.len() - 1);
                let tail_w = display_width(&tail);
                spans.push(Span::styled(
                    truncate(&t1, w.saturating_sub(used + tail_w)),
                    Style::default().fg(c1).add_modifier(Modifier::BOLD),
                ));
                used += display_width(&t1).min(w.saturating_sub(used + tail_w));
                if used + tail_w <= w {
                    spans.push(Span::styled(tail, muted()));
                }
            }
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    // 2-line wide alert strip: item 1 on line 1, item 2 (+ overflow count) on line 2.
    let (t1, c1) = format_item(&alerts[0]);
    let line1 = Line::from(vec![
        Span::styled(prefix_txt, badge_style),
        Span::raw(" "),
        Span::styled(
            truncate(&t1, w.saturating_sub(prefix_w + 1)),
            Style::default().fg(c1).add_modifier(Modifier::BOLD),
        ),
    ]);
    let (t2, c2) = format_item(&alerts[1]);
    let extra = if alerts.len() > 2 {
        format!("  + 另有 {} 条", alerts.len() - 2)
    } else {
        String::new()
    };
    let indent = " ".repeat(prefix_w + 1);
    let avail2 = w.saturating_sub(prefix_w + 1 + display_width(&extra));
    let mut spans2 = vec![
        Span::raw(indent),
        Span::styled(
            truncate(&t2, avail2),
            Style::default().fg(c2).add_modifier(Modifier::BOLD),
        ),
    ];
    if !extra.is_empty() {
        spans2.push(Span::styled(extra, muted()));
    }
    let line2 = Line::from(spans2);
    frame.render_widget(Paragraph::new(vec![line1, line2]), area);
}

pub(crate) fn muted() -> Style {
    Style::default().fg(Color::DarkGray)
}

pub(crate) fn primary() -> Style {
    Style::default().fg(Color::Reset)
}

pub(crate) fn bold_primary() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::BOLD)
}

pub(crate) fn rounded_block<'a>(title: Line<'a>, focused: bool) -> Block<'a> {
    let border_style = if focused { primary() } else { muted() };
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
}

/// Build the unified 4-tab strip (`1 总览 / 2 工作 / 3 额度 / 4 事件`) used across all
/// 4 pages so the top bar never jumps or changes structure when switching views.
fn build_top_bar_tabs(app: &App, pulse: &SnapshotPulse, width: u16) -> Vec<Span<'static>> {
    let wide = width >= NARROW_BREAKPOINT;
    let active_style = Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD);
    let work_active = pulse.work_active_pool;

    let overview_label = {
        let base = if wide { "1 总览" } else { "1总览" };
        if pulse.p0_alert || pulse.owner_open > 0 {
            format!(" {base}(!) ")
        } else {
            format!(" {base} ")
        }
    };
    let overview_style = if app.tab == ViewTab::Overview {
        active_style
    } else if pulse.p0_alert {
        Style::default()
            .fg(STATUS_FAILED)
            .add_modifier(Modifier::BOLD)
    } else if pulse.owner_open > 0 {
        Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::BOLD)
    } else {
        muted()
    };

    let work_label = {
        let base = if wide { "2 工作" } else { "2工作" };
        if pulse.owner_open > 0 && work_active > 0 {
            if wide {
                format!(" {base}(等你{}·推进{}) ", pulse.owner_open, work_active)
            } else {
                format!(" {base}(等{}·{}) ", pulse.owner_open, work_active)
            }
        } else if pulse.owner_open > 0 {
            format!(" {base}(等你{}) ", pulse.owner_open)
        } else if work_active > 0 {
            format!(" {base}({}) ", work_active)
        } else if pulse.running_runs > 0 {
            format!(" {base}(跑{}) ", pulse.running_runs)
        } else if pulse.controller_pending > 0 {
            format!(" {base}(待{}) ", pulse.controller_pending)
        } else {
            format!(" {base} ")
        }
    };
    let work_style = if app.tab == ViewTab::Work {
        active_style
    } else if pulse.owner_open > 0 || pulse.pending_has_urgent {
        Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::BOLD)
    } else {
        muted()
    };

    let quota_label = {
        let base = if wide { "3 额度" } else { "3额度" };
        if pulse.quota_alert {
            format!(" {base}(!) ")
        } else {
            format!(" {base} ")
        }
    };
    let has_auth_alert = app
        .snapshot
        .effective_alerts()
        .iter()
        .any(|a| matches!(a.kind.as_str(), "auth_failed" | "colab_auth_failed"));
    let quota_style = if app.tab == ViewTab::Quota {
        active_style
    } else if has_auth_alert {
        Style::default()
            .fg(STATUS_FAILED)
            .add_modifier(Modifier::BOLD)
    } else if pulse.quota_alert {
        Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::BOLD)
    } else {
        muted()
    };

    let events_label = if wide { " 4 事件 " } else { " 4事件 " };
    let events_style = if app.tab == ViewTab::Events {
        active_style
    } else {
        muted()
    };

    let mut spans = Vec::with_capacity(9);
    if wide {
        spans.push(Span::styled(" delegate ", active_style));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(overview_label, overview_style));
    spans.push(Span::styled(work_label, work_style));
    spans.push(Span::styled(quota_label, quota_style));
    spans.push(Span::styled(events_label, events_style));
    let ultra_compact = width < 92;
    if let Some(ref scope) = app.repo_scope {
        let max_scope_w = if ultra_compact { 10 } else { 14 };
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("[{}]", truncate(scope, max_scope_w)),
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ));
    } else if !ultra_compact && app.available_work_repos().len() > 1 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled("[全部]", muted()));
    }
    spans
}

/// Active account short weekly summary (`★nov… 周41%` or `★auto`) for the fixed top bar.
/// Shows full/longer id (up to 16 cols) only when explicitly revealed via `i`.
fn top_bar_active_account_summary(
    state: &AgyAccountsState,
    revealed_accounts: &HashSet<String>,
) -> Option<(String, Style)> {
    if state.auto_switch.enabled {
        let gem_cur = state
            .auto_switch
            .pool_current
            .iter()
            .find(|(k, _)| k == "gemini")
            .map(|(_, v)| v.as_str());
        let acct = gem_cur
            .and_then(|id| state.accounts.iter().find(|a| a.id == id))
            .or_else(|| state.accounts.iter().find(|a| a.active));
        let weekly_pct = acct
            .and_then(|a| a.quota.as_ref())
            .filter(|q| q.ok && !q.identity_mismatch)
            .and_then(|q| {
                q.entries
                    .iter()
                    .find(|e| e.window == "weekly" && e.pool.to_ascii_lowercase().contains("gemini"))
                    .or_else(|| q.entries.iter().find(|e| e.window == "weekly"))
            })
            .map(|e| (e.remaining_pct_x100 + 50) / 100);
        let txt = match weekly_pct {
            Some(pct) => format!("★auto 周{pct}%"),
            None => "★auto".to_string(),
        };
        return Some((txt, Style::default().fg(STATUS_RUNNING)));
    }
    let active = state.accounts.iter().find(|a| a.active)?;
    let short = if revealed_accounts.contains(&active.id) {
        truncate(&active.id, 16)
    } else {
        mask_account_name(&active.id)
    };
    let weekly_pct = active
        .quota
        .as_ref()
        .filter(|q| q.ok && !q.identity_mismatch)
        .and_then(|q| {
            q.entries
                .iter()
                .find(|e| e.window == "weekly" && e.pool.to_ascii_lowercase().contains("gemini"))
                .or_else(|| q.entries.iter().find(|e| e.window == "weekly"))
        })
        .map(|e| (e.remaining_pct_x100 + 50) / 100);
    let txt = match weekly_pct {
        Some(pct) => format!("★{short} 周{pct}%"),
        None => format!("★{short}"),
    };
    let style = match weekly_pct {
        Some(p) if p < 15 => Style::default()
            .fg(STATUS_FAILED)
            .add_modifier(Modifier::BOLD),
        Some(p) if p < 45 => Style::default().fg(STATUS_PENDING),
        _ => muted(),
    };
    Some((txt, style))
}

/// Append right-side status counts one by one, stopping before overflowing `max_w` so no item or
/// separator (` ·`) is ever clipped mid-way.
fn append_fitting_counts(
    spans: &mut Vec<Span<'static>>,
    max_w: usize,
    items: Vec<(String, Style)>,
    sep: &str,
    filter_badge: Option<Span<'static>>,
) {
    let mut used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
    let badge_reserve = filter_badge
        .as_ref()
        .map(|b| display_width(&b.content) + 1)
        .unwrap_or(0);
    let budget = max_w.saturating_sub(badge_reserve);
    let sep_w = display_width(sep);
    let mut added_any = false;

    for (text, style) in items {
        let lead = if added_any { sep } else { "  " };
        let lead_w = if added_any { sep_w } else { 2 };
        let item_w = display_width(&text);
        if used + lead_w + item_w > budget {
            break;
        }
        if added_any {
            spans.push(Span::styled(lead.to_string(), muted()));
        } else {
            spans.push(Span::raw(lead.to_string()));
        }
        spans.push(Span::styled(text, style));
        used += lead_w + item_w;
        added_any = true;
    }

    if let Some(fb) = filter_badge {
        let fb_w = display_width(&fb.content);
        if used + 1 + fb_w <= max_w {
            spans.push(Span::raw(" "));
            spans.push(fb);
        }
    }
}

fn top_bar_colab_capsule(app: &App) -> Option<(ColabCapsuleKind, String, Style)> {
    let colab = app.colab.as_ref()?;
    if app.colab_stopping {
        return Some((
            ColabCapsuleKind::IdleAlert,
            "Colab 停机中…".to_string(),
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let (kind, text) = format_colab_capsule(colab);
    let style = match kind {
        ColabCapsuleKind::Idle => muted(),
        ColabCapsuleKind::Running => Style::default()
            .fg(STATUS_RUNNING)
            .add_modifier(Modifier::BOLD),
        ColabCapsuleKind::IdleAlert => Style::default()
            .fg(STATUS_FAILED)
            .add_modifier(Modifier::BOLD),
    };
    Some((kind, text, style))
}

/// Fit an active healthy Colab capsule into `max_w` display columns without triggering
/// `append_fitting_counts`'s early break. Progressively truncates `runName`, drops tail fields,
/// and falls back to compact `Colab ⚡ <gpu> · <rate> CU/h` / `Colab ⚡ <gpu>` when tight.
fn fit_colab_running_capsule(colab: &ColabState, full: &str, max_w: usize) -> Option<String> {
    if display_width(full) <= max_w {
        return Some(full.to_string());
    }
    let stale_suffix = if colab.stale { " (旧)" } else { "" };
    if colab.is_multi_account() {
        let cap = colab
            .effective_capacity()
            .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
        let bal_clean = colab
            .balance_x100
            .map(format_balance_clean)
            .unwrap_or_else(|| "--".to_string());
        let bal_compact = colab
            .balance_x100
            .map(format_balance_compact)
            .unwrap_or_else(|| "--".to_string());
        for cand in [
            format!(
                "Colab {}/{cap} · {bal_clean} CU{stale_suffix}",
                colab.active_assignments
            ),
            format!(
                "Colab {}/{cap} · {bal_compact}{stale_suffix}",
                colab.active_assignments
            ),
            format!("Colab {}/{cap}", colab.active_assignments),
        ] {
            if display_width(&cand) <= max_w {
                return Some(cand);
            }
        }
        return None;
    }
    let gpu = colab.primary_gpu();
    let rate = format_rate_1dp(colab.rate_per_hr_x100);
    let bal = colab
        .balance_x100
        .map(format_balance_1dp)
        .unwrap_or_else(|| "--".to_string());
    let core = format!("Colab ⚡ {gpu} · {rate} CU/h · 剩 {bal} CU");

    if let Some(s) = colab.primary_stop_session() {
        let rn = s.run_name.as_deref().map(str::trim).filter(|r| !r.is_empty());
        match (rn, s.step) {
            (Some(rn), Some(step)) => {
                let step_part = format!(" step {step}{stale_suffix}");
                let overhead =
                    display_width(&core) + display_width(" · ") + display_width(&step_part);
                if max_w >= overhead + 4 {
                    let rn_short = truncate(rn, max_w - overhead);
                    let cand = format!("{core} · {rn_short}{step_part}");
                    if display_width(&cand) <= max_w {
                        return Some(cand);
                    }
                }
                let step_only = format!("{core} · step {step}{stale_suffix}");
                if display_width(&step_only) <= max_w {
                    return Some(step_only);
                }
            }
            (Some(rn), None) => {
                let overhead =
                    display_width(&core) + display_width(" · ") + display_width(stale_suffix);
                if max_w >= overhead + 4 {
                    let rn_short = truncate(rn, max_w - overhead);
                    let cand = format!("{core} · {rn_short}{stale_suffix}");
                    if display_width(&cand) <= max_w {
                        return Some(cand);
                    }
                }
            }
            (None, Some(step)) => {
                let step_only = format!("{core} · step {step}{stale_suffix}");
                if display_width(&step_only) <= max_w {
                    return Some(step_only);
                }
            }
            (None, None) => {}
        }
    }

    let core_with_stale = format!("{core}{stale_suffix}");
    if display_width(&core_with_stale) <= max_w {
        return Some(core_with_stale);
    }
    let compact = format!("Colab ⚡ {gpu} · {rate} CU/h{stale_suffix}");
    if display_width(&compact) <= max_w {
        return Some(compact);
    }
    let minimal = format!("Colab ⚡ {gpu}");
    if display_width(&minimal) <= max_w {
        return Some(minimal);
    }
    None
}

fn format_balance_compact(x100: i64) -> String {
    if x100 >= 99_950 {
        let tenths_k = (x100 + 5_000) / 10_000;
        format!("{}.{}k", tenths_k / 10, tenths_k % 10)
    } else {
        format_balance_1dp(x100)
    }
}

/// Fit an idle Colab capsule into `max_w` display columns by progressively compacting
/// `Colab 2499.8 CU · 空闲` -> `Colab 2.5k · 空闲` -> `Colab 2.5k`.
fn fit_colab_idle_capsule(colab: &ColabState, full: &str, max_w: usize) -> Option<String> {
    if display_width(full) <= max_w {
        return Some(full.to_string());
    }
    let compact_bal = colab
        .balance_x100
        .map(format_balance_compact)
        .unwrap_or_else(|| "--".to_string());
    if colab.is_multi_account() {
        let cap = colab
            .effective_capacity()
            .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
        let clean_bal = colab
            .balance_x100
            .map(format_balance_clean)
            .unwrap_or_else(|| "--".to_string());
        let stale_suffix = if colab.stale { "(旧)" } else { "" };
        for cand in [
            format!("Colab 0/{cap} · {clean_bal} CU{stale_suffix}"),
            format!("Colab 0/{cap} · {compact_bal}{stale_suffix}"),
            format!("Colab 0/{cap}"),
        ] {
            if display_width(&cand) <= max_w {
                return Some(cand);
            }
        }
        return None;
    }
    let idle_short = if colab.stale {
        format!("Colab {compact_bal} · 空闲(旧)")
    } else {
        format!("Colab {compact_bal} · 空闲")
    };
    if display_width(&idle_short) <= max_w {
        return Some(idle_short);
    }
    let minimal = if colab.stale {
        format!("Colab {compact_bal}(旧)")
    } else {
        format!("Colab {compact_bal}")
    };
    if display_width(&minimal) <= max_w {
        return Some(minimal);
    }
    if colab.stale {
        let bare = format!("Colab {compact_bal}");
        if display_width(&bare) <= max_w {
            return Some(bare);
        }
    }
    None
}

fn top_bar_gpu_capsule(app: &App, max_w: usize) -> Option<(String, Style)> {
    let gpu = app.gpu.as_ref()?;
    if gpu.devices.is_empty() || max_w < 8 {
        return None;
    }
    let text = format_gpu_capsule_candidates(gpu)
        .into_iter()
        .find(|cand| display_width(cand) <= max_w)?;
    let style = if gpu.is_busy() {
        Style::default()
            .fg(STATUS_RUNNING)
            .add_modifier(Modifier::BOLD)
    } else if gpu.stale {
        muted()
    } else {
        Style::default().fg(STATUS_QUEUED)
    };
    Some((text, style))
}

fn counts_prefix_width(items: &[(String, Style)], sep_w: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    2 + items
        .iter()
        .map(|(t, _)| display_width(t))
        .sum::<usize>()
        + sep_w * items.len().saturating_sub(1)
}

fn render_top_bar(frame: &mut Frame, app: &App, area: Rect) {
    let pulse = app.scoped_pulse();
    let mut spans = build_top_bar_tabs(app, &pulse, area.width);
    let ultra_compact = area.width < 92;
    let colab_capsule = top_bar_colab_capsule(app);

    let filter_badge = if !app.filter.is_empty() {
        let max_f = if area.width < NARROW_BREAKPOINT { 8 } else { 16 };
        Some(Span::styled(
            format!(" 滤:{} ", truncate(&app.filter, max_f)),
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ))
    } else {
        None
    };
    let tabs_used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
    let badge_reserve = filter_badge
        .as_ref()
        .map(|b| display_width(&b.content) + 1)
        .unwrap_or(0);
    let avail_budget = (area.width as usize)
        .saturating_sub(badge_reserve)
        .saturating_sub(tabs_used);
    let sep = if ultra_compact { " " } else { " · " };
    let sep_w = display_width(sep);

    let mut counts: Vec<(String, Style)> = Vec::new();
    if ultra_compact {
        counts.push((
            format!(
                "等{}·待{}·跑{}",
                pulse.owner_open, pulse.controller_pending, pulse.running_runs
            ),
            if pulse.owner_open > 0 || pulse.controller_pending > 0 {
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD)
            } else if pulse.running_runs > 0 {
                Style::default().fg(STATUS_RUNNING)
            } else {
                muted()
            },
        ));
        if let Some((kind, text, style)) = colab_capsule {
            match kind {
                ColabCapsuleKind::IdleAlert => {
                    let max_cap = avail_budget.saturating_sub(2);
                    if max_cap >= 6 {
                        counts.insert(0, (truncate(&text, max_cap), style));
                    }
                }
                ColabCapsuleKind::Running => {
                    let prefix_w = 2 + display_width(&counts[0].0);
                    let rem = avail_budget.saturating_sub(prefix_w + sep_w);
                    if let Some(ref colab) = app.colab {
                        if let Some(fitted) = fit_colab_running_capsule(colab, &text, rem) {
                            counts.push((fitted, style));
                        }
                    }
                }
                ColabCapsuleKind::Idle => {
                    let prefix_w = 2 + display_width(&counts[0].0);
                    let rem = avail_budget.saturating_sub(prefix_w + sep_w);
                    if let Some(ref colab) = app.colab {
                        if let Some(fitted) = fit_colab_idle_capsule(colab, &text, rem) {
                            counts.push((fitted, style));
                        }
                    }
                }
            }
        }
    } else {
        // Ordered left-to-right by priority so rightmost items trim first under narrow widths:
        // (Colab空转告警) -> 等你 -> 待主控 -> 在跑 -> (Colab运行中) -> 排队 -> 本波 -> ★账号周% -> (Colab空闲) -> 今日合入
        counts.push((
            format!("等你 {}", pulse.owner_open),
            if pulse.owner_open > 0 {
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ));
        counts.push((
            format!("待主控 {}", pulse.controller_pending),
            if pulse.controller_pending > 0 {
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ));
        counts.push((
            format!("在跑 {}", pulse.running_runs),
            if pulse.running_runs > 0 {
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ));
        let running_insert_idx = counts.len();
        counts.push((
            format!("排队 {}", pulse.queued_runs),
            if pulse.queued_runs > 0 {
                Style::default()
                    .fg(STATUS_QUEUED)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ));
        let after_queue_idx = counts.len();
        let wave_idx = if app.repo_scope.is_none() {
            if let Some(ref clock) = app.snapshot.eta.wave.wave_p50_clock {
                let idx = counts.len();
                counts.push((format!("本波 {clock}"), Style::default().fg(STATUS_QUEUED)));
                Some(idx)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(acct_item) =
            top_bar_active_account_summary(&app.snapshot.agy_accounts, &app.revealed_accounts)
        {
            counts.push(acct_item);
        }
        let before_merged_idx = counts.len();
        counts.push((
            format!("今日合入 {}", pulse.merged_today),
            if pulse.merged_today > 0 {
                Style::default().fg(STATUS_RUNNING)
            } else {
                muted()
            },
        ));
        if let Some((kind, text, style)) = colab_capsule {
            match kind {
                ColabCapsuleKind::IdleAlert => {
                    let max_cap = avail_budget.saturating_sub(2);
                    if max_cap >= 6 {
                        counts.insert(0, (truncate(&text, max_cap), style));
                    }
                }
                ColabCapsuleKind::Running => {
                    let prefix_w = counts_prefix_width(&counts[..running_insert_idx], sep_w);
                    let rem = avail_budget.saturating_sub(prefix_w + sep_w);
                    if let Some(ref colab) = app.colab {
                        if let Some(fitted) = fit_colab_running_capsule(colab, &text, rem) {
                            counts.insert(running_insert_idx, (fitted, style));
                        }
                    }
                }
                ColabCapsuleKind::Idle => {
                    if let Some(ref colab) = app.colab {
                        let rem_before_merged = avail_budget.saturating_sub(
                            counts_prefix_width(&counts[..before_merged_idx], sep_w) + sep_w,
                        );
                        if let Some(fitted) =
                            fit_colab_idle_capsule(colab, &text, rem_before_merged)
                        {
                            counts.insert(before_merged_idx, (fitted, style));
                        } else {
                            // If `本波` crowded out Colab at 110–120 cols, try placing Colab ahead
                            // of `本波` (right after `★账号`) so both account & Colab survive.
                            let mut placed = false;
                            if let Some(w_idx) = wave_idx {
                                let wave_item = counts.remove(w_idx);
                                let new_before_merged = before_merged_idx - 1;
                                let rem_no_wave = avail_budget.saturating_sub(
                                    counts_prefix_width(&counts[..new_before_merged], sep_w)
                                        + sep_w,
                                );
                                if let Some(fitted) =
                                    fit_colab_idle_capsule(colab, &text, rem_no_wave)
                                {
                                    counts.insert(new_before_merged, (fitted, style));
                                    counts.insert(new_before_merged + 1, wave_item);
                                    placed = true;
                                } else {
                                    counts.insert(w_idx, wave_item);
                                }
                            }
                            if !placed {
                                let rem_after_queue = avail_budget.saturating_sub(
                                    counts_prefix_width(&counts[..after_queue_idx], sep_w) + sep_w,
                                );
                                if let Some(fitted) =
                                    fit_colab_idle_capsule(colab, &text, rem_after_queue)
                                {
                                    counts.insert(after_queue_idx, (fitted, style));
                                }
                            }
                        }
                    }
                }
            }
        }
        // Optional ultra-compact GPU capsule on wide screens (>= 135 cols) when slack width remains.
        // Appended strictly after Colab so Colab is never crowded out, and zero change when `app.gpu` is None.
        if area.width >= 135 && app.gpu.is_some() {
            let used_w = counts_prefix_width(&counts, sep_w);
            let rem = avail_budget.saturating_sub(used_w + sep_w);
            if let Some(gpu_item) = top_bar_gpu_capsule(app, rem) {
                counts.push(gpu_item);
            }
        }
    }

    append_fitting_counts(&mut spans, area.width as usize, counts, sep, filter_badge);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(crate) fn short_repo_display(path: &std::path::Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}


pub(crate) fn section_header(title: &str) -> Line<'static> {
    Line::from(Span::styled(format!("▸ {title}"), bold_primary()))
}

pub(crate) fn push_wrapped(out: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for line in wrap_text(text, width.max(4)) {
        out.push(Line::from(Span::styled(line, style)));
    }
}

pub(crate) fn push_indented_wrapped(
    out: &mut Vec<Line<'static>>,
    indent: &str,
    text: &str,
    width: usize,
    style: Style,
) {
    let iw = display_width(indent);
    for line in wrap_text(text, width.saturating_sub(iw).max(4)) {
        out.push(Line::from(Span::styled(format!("{indent}{line}"), style)));
    }
}

fn render_bottom_bar(frame: &mut Frame, app: &App, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    // Line 1: Lane mini meter + host load + refresh time
    let lane = &app.snapshot.lane;
    let l_run = lane.local_running();
    let l_q = lane.local_queued();
    let (l_filled, l_total) = lane_meter_cells(l_run, lane.max_heavy);
    let l_full = lane.max_heavy.is_some_and(|lim| lim > 0 && l_run >= lim);
    let meter_fill_color = if l_full { STATUS_PENDING } else { STATUS_RUNNING };

    let mut left_spans = vec![
        Span::styled(" Lane ", bold_primary()),
        Span::styled(
            "█".repeat(l_filled),
            Style::default().fg(meter_fill_color),
        ),
        Span::styled("░".repeat(l_total.saturating_sub(l_filled)), muted()),
        Span::raw(" "),
    ];
    let local_num = match lane.max_heavy {
        Some(lim) => format!("{l_run}/{lim}"),
        None => format!("运{l_run}"),
    };
    left_spans.push(Span::styled(local_num, primary()));
    if l_q > 0 {
        left_spans.push(Span::styled(
            format!(" +{l_q}排"),
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let leases_strip = lane.leases_summary();
    let pool_text = if area.width >= 100 {
        if leases_strip.is_some() {
            lane.pool_summary(false)
                .or_else(|| lane.concurrency_summary.clone())
        } else {
            lane.concurrency_summary
                .clone()
                .or_else(|| lane.pool_summary(false))
        }
    } else {
        lane.compact_concurrency()
            .or_else(|| lane.concurrency_summary.clone())
    };
    if let Some(summary) = pool_text {
        left_spans.push(Span::styled(" · ", muted()));
        left_spans.push(Span::styled(summary, muted()));
    }
    if let Some(strip) = leases_strip {
        if area.width >= 115 {
            left_spans.push(Span::styled(" · ", muted()));
            left_spans.push(Span::styled(strip, primary()));
        }
    }

    if !lane.remote.is_empty() {
        let r_run = lane.remote_running();
        let r_q = lane.remote_queued();
        let (r_filled, r_total) = lane_meter_cells(r_run, lane.remote_max_heavy);
        left_spans.push(Span::styled(" · 远端 ", muted()));
        left_spans.push(Span::styled(
            "█".repeat(r_filled),
            Style::default().fg(STATUS_RUNNING),
        ));
        left_spans.push(Span::styled("░".repeat(r_total.saturating_sub(r_filled)), muted()));
        let r_num = match lane.remote_max_heavy {
            Some(lim) => format!(" {r_run}/{lim}"),
            None => format!(" 运{r_run}"),
        };
        left_spans.push(Span::styled(r_num, primary()));
        if r_q > 0 {
            left_spans.push(Span::styled(
                format!(" +{r_q}排"),
                Style::default().fg(STATUS_QUEUED),
            ));
        }
    }

    let load_part = app
        .snapshot
        .host_load
        .as_ref()
        .map(HostLoad::format_short)
        .unwrap_or_else(|| "负载 -".to_string());
    let right_text = format!("{load_part} · {} ", app.snapshot.refreshed_at);

    let w = area.width as usize;
    let lw: usize = left_spans.iter().map(|s| display_width(&s.content)).sum();
    let rw = display_width(&right_text);
    if lw + rw < w {
        left_spans.push(Span::raw(" ".repeat(w - lw - rw)));
        left_spans.push(Span::styled(right_text, muted()));
    } else if lw + 2 < w {
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            truncate(&right_text, w.saturating_sub(lw + 1)),
            muted(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(left_spans)), rows[0]);

    // Line 2: filter prompt, toast, or quiet keybind strip
    let line2 = if app.filter_mode {
        Line::from(vec![
            Span::styled(
                " /过滤 ",
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::REVERSED | Modifier::BOLD),
            ),
            Span::styled(format!(" {}█ ", app.filter), bold_primary()),
            Span::styled("Enter 确认 · Esc 清除", muted()),
        ])
    } else if let Some((msg, _)) = &app.toast {
        Line::from(Span::styled(
            format!(" ✓ {}", truncate(msg, w.saturating_sub(3))),
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        // Bottom bar lists only keys that actually act on the current page.
        let keys: String = match app.tab {
            ViewTab::Work => {
                if area.width >= NARROW_BREAKPOINT {
                    if app.selected_run().is_some() {
                        " 1-4 切页  jk 选  ← 回工作  Enter 全文  d diff  a/c/s/p 命令  y 复制  L/. 切仓  u 在跑  / 过滤  ? 帮助  q 退出".to_string()
                    } else {
                        " 1-4 切页  jk 选  →/Enter 展开/详情  ← 收起  L/. 切仓  u 在跑  o 等你  x 已否  / 过滤  y 复制  ? 帮助  q 退出".to_string()
                    }
                } else if area.width >= COMPACT_BREAKPOINT {
                    " 1-4切页 jk选 →/Enter展 ←收 d diff L/.仓 u在跑 o等你 x已否 /滤 ?助 q退".to_string()
                } else {
                    " ↑↓选 Enter展 i卡 L/.仓 u跑 o等 x否 1-4页 q退".to_string()
                }
            }
            ViewTab::Overview => {
                if area.width >= NARROW_BREAKPOINT {
                    " 1-4/[] 切页  jk 选择  Tab 切区  Enter 跳详情/看结论  L/. 切仓  Space 折叠  Q 刷额度  r 刷新  ? 帮助  q 退出".to_string()
                } else {
                    " 1-4切页 jk滚 Tab切区 Enter下钻 L/.仓 Q刷额度 r刷 ?助 q退".to_string()
                }
            }
            ViewTab::Quota => {
                let (unacked_cnt, acked_cnt) = app.selected_quota_shift_counts();
                if area.width >= 136 {
                    let mut s = " 1-4 切页  jk 选  a 委派auto  u 委派固定  m 切主控  i 全称  Space 模型  Q 刷额度".to_string();
                    if unacked_cnt > 0 {
                        s.push_str("  c 确认费率");
                    }
                    if acked_cnt > 0 || app.quota_acked_shifts_expanded {
                        if app.quota_acked_shifts_expanded {
                            s.push_str("  e 收起已确认");
                        } else {
                            s.push_str("  e 展开已确认");
                        }
                    }
                    s.push_str("  L/. 切仓  y 复制  Tab 切栏  ? 帮助  q 退出");
                    s
                } else if area.width >= NARROW_BREAKPOINT {
                    let mut s = " 1-4切页 jk选 a 委派auto u 委派固定 m 切主控 i 全称 Space模型 Q刷额度".to_string();
                    if unacked_cnt > 0 {
                        s.push_str(" c 确认费率");
                    }
                    if acked_cnt > 0 || app.quota_acked_shifts_expanded {
                        s.push_str(" e已确认");
                    }
                    s.push_str(" L/.仓 y复制 ?帮助 q退出");
                    s
                } else {
                    let mut s = " 1-4页 jk选 a委派auto u委派固定 m切主控 i全称 Q刷额度".to_string();
                    if unacked_cnt > 0 {
                        s.push_str(" c确认费率");
                    }
                    if acked_cnt > 0 || app.quota_acked_shifts_expanded {
                        s.push_str(" e已确认");
                    }
                    s.push_str(" ?助 q退");
                    s
                }
            }
            ViewTab::Events => {
                if area.width >= NARROW_BREAKPOINT {
                    " 1-4 切页  jk 选  f 跟随  l 显隐槽位  L/. 切仓  t/Enter 跳运行  Tab 切栏  / 过滤  r 刷新  ? 帮助  q 退出".to_string()
                } else {
                    " 1-4切页 jk选 f跟随 l槽位 L/.仓 t/Enter运行 Tab栏 /滤 ?助 q退".to_string()
                }
            }
        };
        let mut keys = keys;
        if app
            .colab
            .as_ref()
            .is_some_and(|c| c.active_assignments > 0)
        {
            if area.width >= NARROW_BREAKPOINT {
                keys.push_str("  X 停Colab");
            } else {
                keys.push_str(" X停Colab");
            }
        }
        Line::from(Span::styled(truncate(&keys, w), muted()))
    };
    frame.render_widget(Paragraph::new(line2), rows[1]);
}


pub(crate) fn run_glyph_color(run: &RunItem) -> (&'static str, Option<Color>) {
    if run.question && !run.applied {
        return ("?", Some(STATUS_PENDING));
    }
    match run.group {
        GroupKind::Running => {
            if let Some(rev) = &run.review {
                if rev.status == "reviewing" {
                    return ("◎", Some(STATUS_QUEUED));
                }
                if rev.status == "reworking" {
                    return ("↻", Some(STATUS_PENDING));
                }
            }
            if run.stall_warning.is_some() {
                return ("!", Some(STATUS_PENDING));
            }
            if let Some(act) = &run.activity {
                return match act.kind.as_str() {
                    "quota" => ("!", Some(STATUS_PENDING)),
                    "error" => ("✕", Some(STATUS_FAILED)),
                    "waiting" => ("◔", Some(STATUS_QUEUED)),
                    _ => ("●", Some(STATUS_RUNNING)),
                };
            }
            ("●", Some(STATUS_RUNNING))
        }
        GroupKind::Queued => ("◔", Some(STATUS_QUEUED)),
        GroupKind::Collected => ("✓", None),
        GroupKind::MergedUncleaned => ("○", None),
        GroupKind::Stopped => ("·", None),
        GroupKind::Pending => {
            if run
                .review
                .as_ref()
                .and_then(|r| r.verdict.as_deref())
                == Some("NEEDS_CONTROLLER")
            {
                return ("!", Some(STATUS_FAILED));
            }
            match run.state.as_str() {
                "rejected" | "failed" | "launch_failed" | "timeout" | "stalled" | "malformed"
                | "crashed" | "killed" => ("✕", Some(STATUS_FAILED)),
                _ => ("◆", Some(STATUS_PENDING)),
            }
        }
    }
}


pub(crate) fn format_tokens_short(n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let f = n as f64;
    if f >= 1_000_000_000.0 {
        format!("{:.2}B", f / 1_000_000_000.0)
    } else if f >= 1_000_000.0 {
        format!("{:.1}M", f / 1_000_000.0)
    } else if f >= 1_000.0 {
        format!("{:.1}K", f / 1_000.0)
    } else {
        format!("{n}")
    }
}

