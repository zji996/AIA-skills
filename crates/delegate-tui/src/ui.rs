use crate::app::{
    App, FocusPane, Overlay, ViewTab, WorkFilterMode, WorkFoldKind, WorkRow,
};
use crate::colab::{
    format_balance_1dp, format_balance_2dp, format_balance_clean, format_colab_capsule,
    format_duration_short, format_elapsed_since, format_idle_reason_detail, format_rate_1dp,
    format_rate_2dp, format_relative_iso, ColabCapsuleKind, ColabIdleAlert, ColabIdleReason,
    ColabState,
};
use crate::data::read_work_brief_markdown;
use crate::gpu::{format_gpu_capsule_candidates, GpuState};
use crate::markdown::render_markdown;
use crate::model::*;
use crate::ui_overview::render_overview_pane;
use crate::ui_quota::render_quota_tab;
use crate::width::{display_width, pad_left, pad_right, truncate, wrap_text};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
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

fn render_merge_fold_entry(m: &MergeRunItem, selected: bool, width: usize) -> Line<'static> {
    let (badge, color) = if m.applied {
        ("已合回", Some(STATUS_RUNNING))
    } else if !m.merge_accept_ok && !m.merge_accept_skipped {
        ("验✗", Some(STATUS_FAILED))
    } else {
        ("待合回", Some(STATUS_PENDING))
    };
    let text = format!(
        "[{}] {} · {} ({}合/{}跳)",
        badge, m.repo_label, m.name, m.merged_count, m.skipped_count
    );
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color.map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD)).unwrap_or_else(bold_primary);
        let clipped = truncate(&text, width.saturating_sub(2));
        let pad = width.saturating_sub(2 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let style = color.map(|c| Style::default().fg(c)).unwrap_or_else(primary);
        Line::from(Span::styled(truncate(&format!("   {text}"), width), style))
    }
}

fn render_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    if let Some(m) = app.selected_merge_row().cloned() {
        render_merge_detail_item(frame, app, &m, area, focused);
        return;
    }
    if let Some(q) = app.selected_dag_queue().cloned() {
        render_dag_queue_detail_pane(frame, app, &q, area, focused);
        return;
    }
    let Some((repo_idx, run_idx)) = app.preview_run_indices() else {
        let block = rounded_block(Line::from(Span::styled(" 审查卡详情 ", muted())), focused);
        frame.render_widget(block, area);
        return;
    };
    let run = app.snapshot.repos[repo_idx].runs[run_idx].clone();
    let card_l1 = app.get_or_load_run_card(repo_idx, run_idx).cloned();

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let lines = build_detail_lines(app, &run, card_l1.as_ref(), inner_w);
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }

    let scroll_hint = if total > inner_h {
        format!(" {}/{} ", app.detail_scroll + 1, total)
    } else {
        String::new()
    };
    let round_tag = if run.chain_round > 1 {
        format!(" · 第{}轮", run.chain_round)
    } else {
        String::new()
    };
    let card_tag = if card_l1.is_some()
        || (run.card_l0.is_some() && run.group != GroupKind::Running)
    {
        " [L1 审查卡 · 按 d 看 Diff]"
    } else {
        ""
    };
    let max_title_w = inner_w.saturating_sub(display_width(&scroll_hint) + 4);
    let title_core = truncate(
        &format!("{}{round_tag}{card_tag}", run.display_name),
        max_title_w,
    );

    let title = Line::from(Span::styled(
        format!(" {title_core} "),
        if focused { bold_primary() } else { muted() },
    ));
    let mut block = rounded_block(title, focused);
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_detail_lines(
    app: &App,
    run: &RunItem,
    card_l1: Option<&RunCardL1>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let (_, status_color) = run_glyph_color(run);

    // 1. Metadata header
    let badge_style = match status_color {
        Some(c) => Style::default()
            .fg(c)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };
    let mut head_spans = vec![Span::styled(format!(" {} ", run.state_badge()), badge_style)];
    let mut head_prefix_w = display_width(&run.state_badge()) + 2;
    if let Some(stage) = run.stage_tag() {
        let st_col = run_stage_color(stage);
        let tag = stage.bracketed();
        head_prefix_w += 1 + display_width(tag);
        head_spans.push(Span::raw(" "));
        head_spans.push(Span::styled(
            tag,
            Style::default().fg(st_col).add_modifier(Modifier::BOLD),
        ));
    }
    head_spans.push(Span::raw(" "));
    head_spans.push(Span::styled(
        truncate(&run.run, width.saturating_sub(head_prefix_w + 2)),
        bold_primary(),
    ));
    if run.applied {
        head_spans.push(Span::styled(
            format!(" ({})", run.applied_by.as_deref().unwrap_or("已合入")),
            muted(),
        ));
    }
    let linked_wid = app.snapshot.work_id_for_run(run);
    out.push(Line::from(head_spans));
    if let Some(ref wid) = linked_wid {
        let w_title = app
            .snapshot
            .work_item_by_id(wid)
            .map(|w| format!(" {}", w.display_title()))
            .unwrap_or_default();
        push_wrapped(
            &mut out,
            &format!("工作项: [{wid}]{w_title}"),
            width,
            Style::default().fg(STATUS_QUEUED),
        );
    }
    if !run.applied {
        if let Some(eta) = &run.eta {
            if eta.stage != "done" && !eta.detail_text.is_empty() {
                let eta_style = if eta.stopped_clock {
                    let severe = eta.blocker_kind.as_deref().is_some_and(|k| {
                        matches!(
                            k,
                            "premerge_conflict"
                                | "premerge_failed"
                                | "mainline_blocked"
                                | "stall_warning"
                        )
                    });
                    Style::default()
                        .fg(if severe { STATUS_FAILED } else { STATUS_PENDING })
                        .add_modifier(Modifier::BOLD)
                } else if eta.anomaly {
                    Style::default().fg(STATUS_PENDING)
                } else {
                    Style::default().fg(STATUS_QUEUED)
                };
                push_wrapped(&mut out, &eta.detail_text, width, eta_style);
            }
        }
    }

    let tier_part = run
        .tier
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" · {t}"))
        .unwrap_or_default();
    let mode_part = if run.mode.is_empty() || run.tier.as_deref() == Some(run.mode.as_str()) {
        String::new()
    } else {
        format!(" · {}", run.mode)
    };
    let model_display = match run.thinking.as_deref().and_then(thinking_short_zh) {
        Some(level) => format!("{}·{level}", run.model),
        None => run.model.clone(),
    };
    push_wrapped(
        &mut out,
        &format!("{}  ·  {}{tier_part}{mode_part}", run.repo_label, model_display),
        width,
        muted(),
    );

    let mut timing_parts = Vec::new();
    if let Some(fin_ago) = run.finished_ago_seconds {
        timing_parts.push(format!("{}完成", format_relative_time(Some(fin_ago))));
    } else if let Some(age) = run.age_seconds {
        timing_parts.push(format!("{}发起", format_relative_time(Some(age))));
    }
    if run.elapsed_seconds.is_some() {
        timing_parts.push(format!("用时 {}", format_duration_zh(run.elapsed_seconds)));
    }
    if let Some(idle) = run.idle_seconds {
        timing_parts.push(format!("静默 {}", format_duration_zh(Some(idle))));
    }
    if let Some(q) = run.queued_seconds.filter(|&s| s > 0) {
        timing_parts.push(format!("排队 {}", format_duration_zh(Some(q))));
    }
    if let Some(turns) = run.turns {
        timing_parts.push(format!("{turns} 轮"));
    }
    // `chain_round` is already shown in the detail pane title (`第N轮`).
    if run.appended_total > 0 {
        timing_parts.push(format!(
            "已追加 {} 条，待投递 {} 条",
            run.appended_total, run.appended_pending
        ));
    } else if run.pending_reply {
        timing_parts.push("有待续追问".to_string());
    }
    if !timing_parts.is_empty() {
        push_wrapped(&mut out, &timing_parts.join(" · "), width, muted());
    }
    if let Some(ref cl) = run.claim_label {
        push_wrapped(
            &mut out,
            cl,
            width,
            Style::default().fg(STATUS_RUNNING),
        );
    } else if let Some(ref dl) = run.defer_label {
        push_wrapped(&mut out, dl, width, muted());
    }
    if run.interrupted_by_now {
        push_wrapped(
            &mut out,
            "中断: 本轮被 delegate reply --now 打断",
            width,
            Style::default().fg(STATUS_PENDING),
        );
    } else if run.reply_now {
        push_wrapped(
            &mut out,
            "续做来源: 由 delegate reply --now 打断上一轮后在同会话发起",
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // Three-gate horizontal bar (验收 │ 审查 │ 预合并)
    let accept_part = match &run.accept {
        AcceptStatus::Passed { .. } => {
            if let Some(c) = card_l1.filter(|c| c.accept_layers_total > 0) {
                format!("验收 ✓ ({}/{}步)", c.accept_layers_passed, c.accept_layers_total)
            } else {
                "验收 ✓".to_string()
            }
        }
        AcceptStatus::Failed { exit_code, .. } => match exit_code {
            Some(code) => format!("验收 ✗(exit={code})"),
            None => "验收 ✗".to_string(),
        },
        AcceptStatus::NotExecuted { .. } => "验收 未执行".to_string(),
        AcceptStatus::None => "验收 -".to_string(),
    };
    let review_part = run
        .review
        .as_ref()
        .map(ReviewInfo::detail_label)
        .filter(|s| !s.is_empty())
        .map(|s| format!("审查 {s}"))
        .unwrap_or_else(|| "审查 -".to_string());
    let premerge_part = run
        .premerge
        .as_ref()
        .map(PremergeInfo::full_label)
        .filter(|s| !s.is_empty())
        .map(|s| format!("预合并 {s}"))
        .unwrap_or_else(|| "预合并 -".to_string());
    push_wrapped(
        &mut out,
        &format!("门禁: {accept_part}  │  {review_part}  │  {premerge_part}"),
        width,
        primary(),
    );

    // L1 Review Card risks & reviewer focus (loaded on demand from `<runsDir>/<run>/card.json`,
    // with graceful fallback to L0 `status["card"]`).
    if let Some(card) = card_l1 {
        out.push(Line::raw(""));
        let test_delta = if card.tests_added > 0 || card.tests_modified > 0 || card.tests_deleted > 0
        {
            format!(
                " · 测试 +{}/~{}/-{}",
                card.tests_added, card.tests_modified, card.tests_deleted
            )
        } else {
            String::new()
        };
        let risk_hdr = if card.risks.is_empty() {
            format!("审查卡风险与焦点 (L1{test_delta})")
        } else {
            format!(
                "审查卡风险与焦点 (L1 · 命中 {} 项风险{test_delta})",
                card.risks.len()
            )
        };
        out.push(section_header(&risk_hdr));
        if card.risks.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                "✓ 0 风险项（规则与审查员均未检出高风险改动）",
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        } else {
            for r in &card.risks {
                let sev_low = r.severity.to_ascii_lowercase();
                let sev_zh = match sev_low.as_str() {
                    "critical" => "严重",
                    "high" => "高",
                    "medium" => "中",
                    "low" => "低",
                    other if !other.is_empty() => other,
                    _ => "风险",
                };
                let sev_color = match sev_low.as_str() {
                    "critical" | "high" => STATUS_FAILED,
                    "medium" => STATUS_PENDING,
                    _ => STATUS_QUEUED,
                };
                let loc = match r.line {
                    Some(l) if !r.path.is_empty() => format!("{}:{l}", r.path),
                    _ => r.path.clone(),
                };
                let delta = if r.added > 0 || r.deleted > 0 {
                    format!(" (+{}/-{})", r.added, r.deleted)
                } else {
                    String::new()
                };
                let cat = if r.category.is_empty() {
                    sev_zh.to_string()
                } else {
                    format!("{sev_zh} · {}", r.category)
                };
                push_indented_wrapped(
                    &mut out,
                    "  ",
                    &format!("[{cat}] {loc}{delta}"),
                    width,
                    Style::default()
                        .fg(sev_color)
                        .add_modifier(Modifier::BOLD),
                );
                if !r.reason.is_empty() {
                    push_indented_wrapped(&mut out, "    └ ", &r.reason, width, muted());
                }
            }
        }
        if !card.review_summary.is_empty() {
            let round_prefix = if card.review_round > 0 {
                format!("Reviewer 第{}轮结论: ", card.review_round)
            } else {
                "Reviewer 结论: ".to_string()
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{round_prefix}{}", card.review_summary),
                width,
                primary(),
            );
        }
    } else if let Some(l0) = &run.card_l0 {
        out.push(Line::raw(""));
        out.push(section_header("审查卡摘要 (L0)"));
        if l0.risk_count == 0 {
            push_indented_wrapped(
                &mut out,
                "  ",
                "✓ 0 风险项",
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        } else {
            let sev_part = l0
                .max_severity
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!("（最高 {s}）"))
                .unwrap_or_default();
            let sum_part = if l0.summary.is_empty() {
                String::new()
            } else {
                format!(" · {}", l0.summary)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("命中 {} 项风险{sev_part}{sum_part}", l0.risk_count),
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
    }

    // Liveness activity ("正在做什么") & stall warning
    if let Some(act) = &run.activity {
        if !act.label.is_empty() {
            let act_color = match act.kind.as_str() {
                "running_command" | "thinking" => STATUS_RUNNING,
                "waiting" => STATUS_QUEUED,
                "quota" => STATUS_PENDING,
                "error" => STATUS_FAILED,
                _ => STATUS_RUNNING,
            };
            push_wrapped(
                &mut out,
                &format!("正在做什么: {}", act.label),
                width,
                Style::default().fg(act_color).add_modifier(Modifier::BOLD),
            );
        }
    }
    if let Some(sw) = &run.stall_warning {
        let det = sw.detail.as_deref().unwrap_or(&sw.kind);
        push_wrapped(
            &mut out,
            &format!("⚠ 卡住提醒 ({}): {det}", sw.kind),
            width,
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
        );
        if let Some(sc) = &sw.self_check {
            push_wrapped(&mut out, &format!("  自检: {sc}"), width, muted());
        }
    }
    if let Some(sw) = &run.agy_account_switch {
        push_wrapped(
            &mut out,
            &sw.format_line(false),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }
    if let Some(sw) = &run.review_agy_account_switch {
        push_wrapped(
            &mut out,
            &sw.format_line(true),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // Remote execution details & output tail (no ssh required)
    if let Some(re) = &run.remote_exec {
        let queue_zh = match re.queue.as_deref() {
            Some("remote-light") => "轻队列",
            Some("remote-heavy") => "重队列",
            _ => "远端",
        };
        let header_line = if re.active {
            let st_zh = if re.running { "运行中" } else { "排队中" };
            let dur_s = re
                .elapsed_seconds
                .map(|s| format!(" · 已跑 {}", format_duration_zh(Some(s))))
                .unwrap_or_default();
            format!("远端执行: @{} · {queue_zh} · {st_zh}{dur_s}", re.host)
        } else {
            format!("远端机器: @{}", re.host)
        };
        let re_style = if re.active && re.running {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else if re.active {
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::BOLD)
        } else {
            muted()
        };
        push_wrapped(&mut out, &header_line, width, re_style);
        if let Some(cmd) = &re.cmd {
            push_indented_wrapped(&mut out, "  命令: ", cmd, width, primary());
        }
        if !re.output_tail.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header(&format!(
                "远端输出尾部 (最近 {} 行)",
                re.output_tail.len()
            )));
            for line in &re.output_tail {
                push_indented_wrapped(&mut out, "  ", line, width, muted());
            }
        }
    }

    // Reply / rework / append rounds (aligned with `delegate card` each-round original pointers)
    if run.chain_rounds.len() > 1 {
        let total_rounds = run.chain_rounds.len().max(run.chain_round);
        let multi_run = run
            .chain_rounds
            .iter()
            .map(|r| r.run.as_str())
            .filter(|id| !id.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            > 1;
        out.push(Line::raw(""));
        out.push(section_header(&format!(
            "会话轮次与各轮原文 (共 {total_rounds} 轮)"
        )));
        for r in &run.chain_rounds {
            let kind_zh = match r.kind.as_str() {
                "rework" => "返工",
                "append" => "追加",
                "reply" => "续复",
                _ => "初稿",
            };
            let st_zh = if r.question {
                "提问"
            } else {
                match r.state.as_str() {
                    "running" => "运行中",
                    "scouting" => "探路中",
                    "waiting" => "等待中",
                    "starting" => "启动中",
                    "delivered" => "已交付",
                    "answered" => "已答复",
                    "rejected" => "未通过",
                    "stopped" if r.interrupted_by_now => "已停止（被 --now 打断）",
                    "stopped" => "已停止",
                    "failed" => "失败",
                    "archived" => "已归档",
                    _ => "",
                }
            };
            let mut tags = Vec::new();
            if multi_run && !r.run.is_empty() {
                tags.push(r.run.clone());
            }
            tags.push(kind_zh.to_string());
            if !st_zh.is_empty() {
                tags.push(st_zh.to_string());
            }
            let tag_str = if r.current {
                format!("{}，当前", tags.join(" · "))
            } else {
                tags.join(" · ")
            };
            let dur = r
                .elapsed_seconds
                .map(|s| format!(" · {}", format_duration_zh(Some(s))))
                .unwrap_or_default();
            let header = format!("第 {} 轮（{tag_str}）{dur}", r.round);
            let style = if r.current { primary() } else { muted() };
            push_indented_wrapped(&mut out, "  - ", &header, width, style);
            if let Some(ref p) = r.path {
                let fname = std::path::Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(p.as_str());
                let stats = match (r.total_lines, r.total_chars) {
                    (Some(l), Some(c)) => format!(" ({l} 行 / {c} 字)"),
                    (None, Some(c)) => format!(" ({c} 字)"),
                    _ => String::new(),
                };
                push_indented_wrapped(&mut out, "    └ ", &format!("{fname}{stats}"), width, muted());
            }
        }
    }

    // Queue info
    if run.queue_reason.is_some()
        || run.queue_ahead.is_some()
        || run.measure_waiting_ahead.is_some()
    {
        let mut q_parts = Vec::new();
        if let Some(reason) = &run.queue_reason {
            q_parts.push(reason.clone());
        }
        if let Some(ahead) = run.queue_ahead.or(run.measure_waiting_ahead) {
            q_parts.push(format!("前方 {ahead} 个"));
        }
        push_wrapped(
            &mut out,
            &format!("排队: {}", q_parts.join(" · ")),
            width,
            Style::default().fg(STATUS_QUEUED),
        );
    }

    // Acceptance (only expand when there is command/failure detail beyond the `门禁:` bar)
    match &run.accept {
        AcceptStatus::Passed { command } if !command.is_empty() => {
            push_wrapped(
                &mut out,
                &format!("验收 ✓ {command}"),
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        }
        AcceptStatus::Passed { .. } => {}
        AcceptStatus::Failed { command, exit_code } => {
            let code_s = exit_code.map(|c| format!(" exit={c}")).unwrap_or_default();
            push_wrapped(
                &mut out,
                &format!("验收 ✗ 未通过{code_s} ({command})"),
                width,
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            );
        }
        AcceptStatus::NotExecuted { command, infra } => {
            let reason = if *infra { "基础设施/排队" } else { "未执行" };
            push_wrapped(
                &mut out,
                &format!("验收 ! {reason} ({command})"),
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
        AcceptStatus::None => {}
    }

    // Review status (only expand when actionable or carrying extra detail beyond `门禁:`)
    if let Some(rev) = &run.review {
        let label = rev.detail_label();
        let has_extra = rev.upgraded_by.is_some()
            || !rev.controller_paths.is_empty()
            || rev.sign_hash.is_some()
            || (rev.needs_attention && rev.verdict.as_deref() != Some("PASS"));
        let is_plain_pass = rev.verdict.as_deref() == Some("PASS")
            && rev.status != "reviewing"
            && rev.status != "reworking"
            && !has_extra;
        if !label.is_empty() && !is_plain_pass {
            let (rev_color, bold) = if rev.status == "reviewing" {
                (STATUS_QUEUED, true)
            } else if rev.status == "reworking" || rev.verdict.as_deref() == Some("REWORK") {
                (STATUS_PENDING, true)
            } else if rev.verdict.as_deref() == Some("PASS") {
                (STATUS_RUNNING, false)
            } else if rev.verdict.as_deref() == Some("NEEDS_CONTROLLER") {
                (STATUS_FAILED, true)
            } else {
                (STATUS_PENDING, false)
            };
            let mut style = Style::default().fg(rev_color);
            if bold {
                style = style.add_modifier(Modifier::BOLD);
            }
            let attn = if rev.needs_attention && rev.verdict.as_deref() != Some("PASS") {
                " · ⚠ 需主控关注"
            } else {
                ""
            };
            push_wrapped(&mut out, &format!("审查: {label}{attn}"), width, style);
            if let Some(up) = &rev.upgraded_by {
                push_wrapped(&mut out, &format!("  升级原因: {up}"), width, muted());
            }
            if !rev.controller_paths.is_empty() {
                push_wrapped(
                    &mut out,
                    &format!("  controllerReviewPaths: {}", rev.controller_paths.join("、")),
                    width,
                    Style::default().fg(STATUS_PENDING),
                );
            }
            if let Some(hash) = &rev.sign_hash {
                let sign_note = if rev.sign_valid {
                    "已签字有效"
                } else if rev.sign_invalidated {
                    "签字已失效"
                } else {
                    "待签字"
                };
                push_wrapped(
                    &mut out,
                    &format!("  签字哈希 ({sign_note}): {hash}"),
                    width,
                    muted(),
                );
            }
        }
    }

    // Premerge / fast-forward status (only expand on stale/conflict/failed; ready/running is already in `门禁:`)
    if !run.applied {
        if let Some(pm) = &run.premerge {
            let lbl = pm.full_label();
            if !lbl.is_empty() && matches!(pm.status.as_str(), "stale" | "conflict" | "failed") {
                let (pm_color, bold) = match pm.status.as_str() {
                    "ready" => (STATUS_RUNNING, false),
                    "running" | "pending" => (STATUS_QUEUED, true),
                    "stale" => (STATUS_PENDING, true),
                    "conflict" | "failed" => (STATUS_FAILED, true),
                    _ => (STATUS_PENDING, false),
                };
                let mut style = Style::default().fg(pm_color);
                if bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                push_wrapped(&mut out, &format!("预合并: {lbl}"), width, style);
                if matches!(pm.status.as_str(), "conflict" | "failed") {
                    if let Some(log) = &pm.log {
                        push_wrapped(&mut out, &format!("  日志: {log}"), width, muted());
                    }
                }
            }
        }
    }

    // Alerts (only when present)
    if !run.protect_violation.is_empty() {
        push_wrapped(
            &mut out,
            &format!("! 受保护路径改动: {}", run.protect_violation.join(", ")),
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if run.source_write_violation {
        push_wrapped(
            &mut out,
            "! 源仓库写入违规",
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if !run.prompt_protected_paths.is_empty() {
        push_wrapped(
            &mut out,
            &format!(
                "受保护路径提示: {}",
                run.prompt_protected_paths.join(", ")
            ),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }
    if !run.conflict_markers.is_empty() {
        push_wrapped(
            &mut out,
            &format!("! 冲突标记未解: {}", run.conflict_markers.join(", ")),
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if let Some(err) = &run.error {
        push_wrapped(
            &mut out,
            &format!("错误: {err}"),
            width,
            Style::default().fg(STATUS_FAILED),
        );
    } else if let Some(terr) = &run.transient_error {
        push_wrapped(
            &mut out,
            &format!("上游中断 (续做 {} 次): {terr}", run.resumes),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // 2. 结论摘要 (Markdown rendered cleanly)
    if let Some((excerpt, truncated, total_chars)) = app.selected_result_excerpt() {
        if !excerpt.trim().is_empty() {
            out.push(Line::raw(""));
            out.push(section_header("结论摘要"));
            out.extend(render_markdown(&excerpt, "  ", width));
            if truncated {
                out.push(Line::from(Span::styled(
                    format!("  … 共 {total_chars} 字"),
                    muted(),
                )));
            }
        }
    } else if let Some(err) = app.selected_result_error() {
        out.push(Line::raw(""));
        out.push(section_header("结论摘要"));
        push_indented_wrapped(&mut out, "  ", err, width, muted());
    } else if run.has_result {
        out.push(Line::raw(""));
        out.push(section_header("结论摘要"));
        out.push(Line::from(Span::styled("  加载中…", muted())));
    }

    // 3. 最近命令 (only when present; accept command is already shown in the 验收 line above)
    if let Some(last) = &run.last_command {
        out.push(Line::raw(""));
        out.push(section_header("最近命令"));
        // Idle duration is already shown in the timing metadata line above.
        push_indented_wrapped(&mut out, "  ", last, width, primary());
    }

    // 4. 改动文件（按目录汇总 + 小条形图，仅在有改动时展示）
    let (files, added, deleted) = run.display_changes();
    if files > 0 || !run.dir_changes.is_empty() {
        out.push(Line::raw(""));
        let summary = if added > 0 || deleted > 0 {
            format!("改动分布 ({files} 文件 +{added}/-{deleted})")
        } else {
            format!("改动分布 ({files} 文件)")
        };
        out.push(section_header(&summary));
        let max_dir_lines = run
            .dir_changes
            .iter()
            .map(|d| d.added.saturating_add(d.deleted))
            .max()
            .unwrap_or(0);
        let bar_slots: usize = if width >= 48 { 8 } else { 5 };
        let stats_w: usize = 20 + bar_slots;
        let dir_w = width.saturating_sub(stats_w + 3).max(8);

        for d in &run.dir_changes {
            let dir_col = pad_right(&d.path, dir_w);
            let files_part = if d.files > 0 {
                format!("{:>2}f ", d.files)
            } else {
                "    ".to_string()
            };
            let delta_part = if d.added > 0 || d.deleted > 0 {
                pad_left(&format!("+{}/-{}", d.added, d.deleted), 12)
            } else {
                " ".repeat(12)
            };

            let mut row_spans = vec![
                Span::raw("  "),
                Span::styled(dir_col, primary()),
                Span::raw(" "),
                Span::styled(files_part, muted()),
                Span::styled(delta_part, muted()),
                Span::raw(" "),
            ];

            let (a_c, d_c, n_c) = if max_dir_lines > 0 {
                let tot = d.added.saturating_add(d.deleted);
                let filled = (((tot as f64 / max_dir_lines as f64) * bar_slots as f64).ceil()
                    as usize)
                    .clamp(usize::from(tot > 0), bar_slots);
                if d.deleted == 0 {
                    (filled, 0, 0)
                } else if d.added == 0 {
                    (0, filled, 0)
                } else if filled == 1 {
                    if d.added >= d.deleted {
                        (1, 0, 0)
                    } else {
                        (0, 1, 0)
                    }
                } else {
                    let mut dc = ((d.deleted as f64 / tot as f64) * filled as f64).round() as usize;
                    dc = dc.clamp(1, filled - 1);
                    (filled - dc, dc, 0)
                }
            } else {
                diff_bar_segments(0, 0, d.files as u64, bar_slots)
            };
            let empty_c = bar_slots.saturating_sub(a_c + d_c + n_c);
            if a_c > 0 {
                row_spans.push(Span::styled(
                    "▪".repeat(a_c),
                    Style::default().fg(STATUS_RUNNING),
                ));
            }
            if d_c > 0 {
                row_spans.push(Span::styled(
                    "▪".repeat(d_c),
                    Style::default().fg(STATUS_FAILED),
                ));
            }
            if n_c > 0 {
                row_spans.push(Span::styled("▪".repeat(n_c), muted()));
            }
            if empty_c > 0 {
                row_spans.push(Span::styled("·".repeat(empty_c), muted()));
            }
            out.push(Line::from(row_spans));
        }
        if run.dirs_more > 0 {
            out.push(Line::from(Span::styled(
                format!("  … 另有 {} 个目录", run.dirs_more),
                muted(),
            )));
        }
    }

    // Pending notes (only when present)
    if !run.notes.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header(&format!("待办 ({})", run.pending_notes)));
        for note in &run.notes {
            let mark = if note.done { "[✓]" } else { "[ ]" };
            let style = if note.done {
                muted()
            } else {
                Style::default().fg(STATUS_PENDING)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{mark} #{}: {}", note.index, note.text),
                width,
                style,
            );
        }
    }

    // 5. 下一步 (only when present)
    if run.next_step.is_some() || run.recovery.is_some() {
        out.push(Line::raw(""));
        out.push(section_header("下一步"));
        if let Some(next) = &run.next_step {
            push_indented_wrapped(
                &mut out,
                "  ",
                next,
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
        if let Some(rec) = &run.recovery {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("恢复: {rec}"),
                width,
                Style::default().fg(STATUS_FAILED),
            );
        }
    }

    out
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

fn render_text_overlay(frame: &mut Frame, app: &mut App, area: Rect, is_result: bool) {
    let modal = area;
    frame.render_widget(Clear, modal);

    let (title, content, scroll_ref) = match &mut app.overlay {
        Overlay::FullResult {
            title,
            content,
            scroll,
            ..
        } => (format!(" 完整结论 · {title} "), content.as_str(), scroll),
        Overlay::DiffStat {
            title,
            content,
            scroll,
            ..
        } => (format!(" Diff 统计 · {title} "), content.as_str(), scroll),
        _ => return,
    };

    let inner_w = modal.width.saturating_sub(2) as usize;
    let inner_h = modal.height.saturating_sub(2) as usize;
    let rendered: Vec<Line<'static>> = if is_result {
        render_markdown(content, "", inner_w.max(8))
    } else {
        wrap_text(content, inner_w.max(8))
            .into_iter()
            .map(|l| colorize_diff_stat_line(&l))
            .collect()
    };
    let total = rendered.len();
    let max_scroll = total.saturating_sub(inner_h);
    if *scroll_ref > max_scroll {
        *scroll_ref = max_scroll;
    }
    let scroll = *scroll_ref;

    let footer = if is_result {
        format!(
            " {}/{} · jk 滚动 · PgUp/Dn 翻页 · P 分页器 · y 复制 · Esc 关闭 ",
            (scroll + 1).min(total.max(1)),
            total.max(1)
        )
    } else {
        format!(
            " {}/{} · jk 滚动 · y 复制 · Esc 关闭 ",
            (scroll + 1).min(total.max(1)),
            total.max(1)
        )
    };

    let block = rounded_block(
        Line::from(Span::styled(truncate(&title, inner_w), bold_primary())),
        true,
    )
    .title_bottom(Line::from(Span::styled(truncate(&footer, inner_w), muted())));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    let lines: Vec<Line> = rendered
        .into_iter()
        .skip(scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn colorize_diff_stat_line(line: &str) -> Line<'static> {
    if let Some((left, right)) = line.split_once('|') {
        let mut spans = vec![
            Span::styled(left.to_string(), primary()),
            Span::styled("|", muted()),
        ];
        let mut plus = String::new();
        let mut minus = String::new();
        let mut prefix = String::new();
        for ch in right.chars() {
            match ch {
                '+' => plus.push(ch),
                '-' => minus.push(ch),
                _ if plus.is_empty() && minus.is_empty() => prefix.push(ch),
                _ => minus.push(ch),
            }
        }
        spans.push(Span::styled(prefix, muted()));
        if !plus.is_empty() {
            spans.push(Span::styled(plus, Style::default().fg(STATUS_RUNNING)));
        }
        if !minus.is_empty() {
            spans.push(Span::styled(minus, Style::default().fg(STATUS_FAILED)));
        }
        Line::from(spans)
    } else if line.contains("insertion") || line.contains("deletion") || line.contains("changed") {
        Line::from(Span::styled(line.to_string(), bold_primary()))
    } else {
        Line::from(Span::styled(line.to_string(), primary()))
    }
}

fn render_command_modal(
    frame: &mut Frame,
    area: Rect,
    action_label: &str,
    command: &str,
    note: &str,
) {
    let w = area.width.saturating_sub(6).clamp(36, 92);
    let h = if note.is_empty() { 7u16 } else { 9u16 }.min(area.height.saturating_sub(2));
    let modal = centered_rect(area, w, h);
    frame.render_widget(Clear, modal);

    let block = rounded_block(
        Line::from(Span::styled(
            format!(" {action_label} "),
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
        )),
        true,
    )
    .title_bottom(Line::from(Span::styled(
        " y/Enter 复制 · o 退出打印 · Esc 关闭 ",
        muted(),
    )));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    let iw = inner.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    for l in wrap_text(&format!("$ {command}"), iw) {
        lines.push(Line::from(Span::styled(l, bold_primary())));
    }
    if !note.is_empty() {
        lines.push(Line::raw(""));
        for l in wrap_text(note, iw) {
            lines.push(Line::from(Span::styled(
                l,
                Style::default().fg(STATUS_PENDING),
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help_modal(frame: &mut Frame, area: Rect) {
    let w = area.width.saturating_sub(6).clamp(44, 80);
    let h = 22u16.min(area.height.saturating_sub(2));
    let modal = centered_rect(area, w, h);
    frame.render_widget(Clear, modal);

    let block = rounded_block(
        Line::from(Span::styled(" 快捷键（4 标签统一键位） ", bold_primary())),
        true,
    )
    .title_bottom(Line::from(Span::styled(" Esc/q 关闭 ", muted())));
    let inner = block.inner(area.intersection(modal));
    frame.render_widget(block, modal);

    let rows = [
        ("1–4 / [ ]", "切换 4 个标签页（总览 / 工作 / 额度 / 事件）"),
        ("L / .", "全局仓库作用域：循环切仓 / 当前目录仓↔全部（总览/工作页 l 同 L）"),
        ("↑↓ / j k / g G", "移动选择 / 滚动焦点区 / 跳顶跳底"),
        ("Tab / Shift+Tab", "切换焦点栏（总览在 4 张交互卡间循环）"),
        ("→ / ← / Space", "展开 / 收起工作项运行子行或折叠组（额度页展模型）"),
        ("Enter", "工作项展开运行 / 运行子行看全文 / 总览下钻（绝不写盘）"),
        ("/ / Esc", "过滤 / 清除过滤与作用域或关闭浮层"),
        ("y / r / Q", "复制推荐命令 / 刷新快照 / 刷新额度"),
        ("u / o / x", "工作页筛选：仅看在跑 / 仅看等你 / 仅看已否"),
        ("d / t / w / i", "运行子行 Diff / 跳运行子行 / 回父工作项 / 窄屏工作卡"),
        ("a / c / s / p", "运行子行：apply / clean / stop / reply（候选行 p 挑草稿）"),
        ("a / u / m / c", "额度页：委派auto / 委派固定 / 切主控登录 / 确认费率变化"),
        ("i / e (额度页)", "显隐账号全称 / 展收已确认费率变化"),
        ("f / l", "事件页：开关跟随最新 / 显隐槽位事件"),
        ("R / X", "刷新 Colab（非工作页）/ 停止活跃 Colab（带二次确认）"),
        ("? / q / Ctrl-C", "帮助 / 关闭浮层或退出"),
    ];
    let iw = inner.width as usize;
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, desc)| {
            Line::from(vec![
                Span::styled(pad_right(k, 17), bold_primary()),
                Span::raw(" "),
                Span::styled(truncate(desc, iw.saturating_sub(18)), muted()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn centered_rect(area: Rect, w: u16, h: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w.min(area.width), h.min(area.height))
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

fn render_dag_queue_row(q: &DagQueueItem, selected: bool, width: usize) -> Line<'static> {
    let (glyph, color) = match q.status.as_str() {
        "pending" | "dispatching" => ("▸", Some(STATUS_QUEUED)),
        "dispatched" => ("✓", Some(STATUS_RUNNING)),
        "paused" => ("!", Some(STATUS_FAILED)),
        _ => ("·", None),
    };
    let after = q.after.join(",");
    let extra = if let Some(reason) = &q.pause_reason {
        format!(" · {reason}")
    } else if let Some(rid) = &q.run_id {
        format!(" -> {rid}")
    } else {
        format!(" · after: {after}")
    };
    let text = format!("{} {} [{}{}]", q.status_badge(), q.name, q.repo, extra);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = match color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let body = truncate(&text, width.saturating_sub(4));
        let used = 4 + display_width(&body);
        let pad = width.saturating_sub(used);
        return Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!(" {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(body, rev),
            Span::styled(" ".repeat(pad), rev),
        ]);
    }
    let st = match color {
        Some(c) => Style::default().fg(c),
        None => muted(),
    };
    Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("{glyph} "), st.add_modifier(Modifier::BOLD)),
        Span::styled(truncate(&text, width.saturating_sub(4)), st),
    ])
}

fn render_dag_queue_detail_pane(
    frame: &mut Frame,
    app: &mut App,
    q: &DagQueueItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_color = match q.status.as_str() {
        "pending" | "dispatching" => STATUS_QUEUED,
        "dispatched" => STATUS_RUNNING,
        "paused" => STATUS_FAILED,
        _ => Color::DarkGray,
    };
    out.push(Line::from(vec![
        Span::styled(
            format!(" {} ", q.status_badge()),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(q.name.clone(), bold_primary()),
    ]));
    let created_display = format_iso_local_short(&q.created_at, &app.snapshot.today_ymd)
        .unwrap_or_else(|| q.created_at.clone());
    push_wrapped(
        &mut out,
        &format!("仓库: {} · 状态: {} · 创建于 {}", q.repo, q.status, created_display),
        inner_w,
        muted(),
    );
    out.push(Line::raw(""));
    out.push(section_header("上游依赖"));
    for dep in &q.after {
        push_indented_wrapped(&mut out, "  - ", dep, inner_w, primary());
    }
    if let Some(rid) = &q.run_id {
        out.push(Line::raw(""));
        out.push(section_header("已派发任务"));
        push_indented_wrapped(&mut out, "  ", rid, inner_w, Style::default().fg(STATUS_RUNNING));
    }
    if let Some(reason) = &q.pause_reason {
        out.push(Line::raw(""));
        out.push(section_header("暂停原因"));
        push_indented_wrapped(
            &mut out,
            "  ",
            reason,
            inner_w,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    out.push(Line::raw(""));
    out.push(section_header("提示词文件"));
    push_indented_wrapped(&mut out, "  ", &q.prompt_file, inner_w, muted());

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" 续派: {} ", truncate(&q.name, inner_w.saturating_sub(10))),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn event_kind_color(kind: &str) -> Option<Color> {
    match kind {
        "delivered" | "applied" | "queue_dispatched" | "merge_done" | "radar_done"
        | "premerge_ready" => Some(STATUS_RUNNING),
        "question" | "stall_warning" | "loop_review" | "review_verdict" | "rework_sent"
        | "merge_item" => Some(STATUS_PENDING),
        "rejected" | "failed" | "queue_paused" | "needs_attention" | "premerge_conflict"
        | "premerge_failed" => Some(STATUS_FAILED),
        "started" | "queued" | "lane_acquired" | "review_started" | "merge_started" => {
            Some(STATUS_QUEUED)
        }
        _ => None,
    }
}

fn short_event_time(at: &str, today_ymd: &str) -> String {
    if let Some(loc) = format_iso_local_short(at, today_ymd) {
        return loc;
    }
    if at.len() >= 16 {
        at[11..16].to_string()
    } else {
        at.to_string()
    }
}

fn render_events_tab(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.width >= NARROW_BREAKPOINT {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(area);
        render_events_list_pane(frame, app, body[0]);
        render_event_detail_pane(frame, app, body[1]);
    } else {
        let body = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(area);
        render_events_list_pane(frame, app, body[0]);
        render_event_detail_pane(frame, app, body[1]);
    }
}

fn render_events_list_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::List && matches!(app.overlay, Overlay::None);
    let scope_tag = app
        .repo_scope
        .as_deref()
        .map(|sc| format!(" · 仓:{}", truncate(sc, 14)))
        .unwrap_or_default();
    let follow_tag = if app.events_follow { " · 跟随最新" } else { " · 暂停跟随" };
    let lane_tag = if app.hidden_lane_events > 0 {
        format!(" · 已隐{}槽位", app.hidden_lane_events)
    } else if app.show_lane_events {
        " · 含槽位".to_string()
    } else {
        String::new()
    };
    let filter_tag = if app.filter.is_empty() { "" } else { " · 过滤" };
    let title = Line::from(Span::styled(
        truncate(
            &format!(
                " 事件时间线 (显示 {} 条{}{}{}{}) ",
                app.filtered_events.len(),
                scope_tag,
                lane_tag,
                follow_tag,
                filter_tag
            ),
            area.width.saturating_sub(2) as usize,
        ),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if app.filtered_events.is_empty() {
        let msg = if let Some(ref sc) = app.repo_scope {
            if app.filter.is_empty() {
                format!("仓库「{sc}」下暂无事件记录（按 L/. 切换或 Esc 恢复全部）")
            } else {
                format!(
                    "仓库「{sc}」下无匹配“{}”的事件（Esc 清除过滤，l 显示槽位事件）",
                    app.filter
                )
            }
        } else if app.filter.is_empty() {
            "暂无事件记录".to_string()
        } else {
            format!(
                "无匹配“{}”的事件（Esc 清除过滤，l 显示槽位事件）",
                app.filter
            )
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", truncate(&msg, inner.width.saturating_sub(1) as usize)),
                muted(),
            ))),
            inner,
        );
        return;
    }

    let inner_w = inner.width as usize;
    let show_earlier_hint = inner.height >= 3
        && (app.snapshot.events_has_more
            || app.snapshot.events_earliest_seq.is_some_and(|s| s > 1));
    let view_h = (inner.height as usize).saturating_sub(usize::from(show_earlier_hint));
    if let Some(sel) = app.selected_event {
        if sel < app.events_scroll {
            app.events_scroll = sel;
        } else if view_h > 0 && sel >= app.events_scroll + view_h {
            app.events_scroll = sel + 1 - view_h;
        }
    }
    let max_scroll = app.filtered_events.len().saturating_sub(view_h);
    if app.events_scroll > max_scroll {
        app.events_scroll = max_scroll;
    }

    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);
    for (pos, &ev_idx) in app
        .filtered_events
        .iter()
        .enumerate()
        .skip(app.events_scroll)
        .take(view_h)
    {
        let ev = &app.snapshot.events[ev_idx];
        let selected = app.selected_event == Some(pos);
        let color = event_kind_color(&ev.kind);
        let ev_time = short_event_time(&ev.at, &app.snapshot.today_ymd);
        let prefix = format!(
            "#{:<4} {} {} ",
            ev.seq,
            ev_time,
            pad_right(ev.kind_badge(), 4)
        );
        let repo_part = if app.repo_scope.is_some() || ev.repo.is_empty() {
            String::new()
        } else {
            format!("[{}] ", ev.repo)
        };
        let rest_avail = inner_w.saturating_sub(2 + display_width(&prefix));
        let rest = truncate(&format!("{repo_part}{}", ev.summary), rest_avail);

        if selected {
            let rev = Style::default().add_modifier(Modifier::REVERSED);
            let accent = match color {
                Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
                None => bold_primary(),
            };
            let used = 2 + display_width(&prefix) + display_width(&rest);
            let pad = inner_w.saturating_sub(used);
            lines.push(Line::from(vec![
                Span::styled("▎", accent),
                Span::styled(" ", rev),
                Span::styled(prefix, rev.add_modifier(Modifier::BOLD)),
                Span::styled(rest, rev),
                Span::styled(" ".repeat(pad), rev),
            ]));
        } else {
            let badge_style = match color {
                Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
                None => muted(),
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("#{:<4} ", ev.seq), muted()),
                Span::styled(format!("{ev_time} "), muted()),
                Span::styled(format!("{} ", pad_right(ev.kind_badge(), 4)), badge_style),
                Span::styled(rest, primary()),
            ]));
        }
    }
    if show_earlier_hint {
        while lines.len() < view_h {
            lines.push(Line::raw(""));
        }
        let earliest = app
            .snapshot
            .events_earliest_seq
            .or_else(|| app.snapshot.events.first().map(|e| e.seq))
            .unwrap_or(1);
        let hint_seq = earliest.saturating_sub(200);
        let hint = format!(" 更早的事件：delegate events --since {hint_seq}");
        lines.push(Line::from(Span::styled(truncate(&hint, inner_w), muted())));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_event_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    let Some(ev) = app.selected_event_item().cloned() else {
        let block = rounded_block(Line::from(Span::styled(" 事件详情 ", muted())), focused);
        frame.render_widget(block, area);
        return;
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_style = match event_kind_color(&ev.kind) {
        Some(c) => Style::default()
            .fg(c)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };
    out.push(Line::from(vec![
        Span::styled(format!(" {} ", ev.kind_badge()), badge_style),
        Span::raw(" "),
        Span::styled(ev.kind.clone(), bold_primary()),
    ]));
    let local_at = format_iso_local_hms(&ev.at, &app.snapshot.today_ymd)
        .or_else(|| format_iso_local_short(&ev.at, &app.snapshot.today_ymd))
        .unwrap_or_else(|| ev.at.clone());
    push_wrapped(&mut out, &format!("时间: {local_at}（本地时间）"), inner_w, muted());
    if !ev.repo.is_empty() {
        push_wrapped(&mut out, &format!("仓库: {}", ev.repo), inner_w, muted());
    }
    if !ev.run.is_empty() {
        let run_hint = if app.snapshot.find_run_by_id(&ev.run).is_some() {
            format!("运行: {}（按 t/Enter 跳到「2 工作」）", ev.run)
        } else {
            format!("运行: {}（已清理 · delegate show {}）", ev.run, ev.run)
        };
        push_wrapped(&mut out, &run_hint, inner_w, primary());
    }
    if !ev.summary.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("事件摘要"));
        push_indented_wrapped(&mut out, "  ", &ev.summary, inner_w, primary());
    }
    if !ev.run.is_empty() {
        let chain_events: Vec<&EventItem> = app
            .snapshot
            .events
            .iter()
            .filter(|e| e.run == ev.run && !matches!(e.kind.as_str(), "lane_acquired" | "lane_released"))
            .collect();
        if !chain_events.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header(&format!("同一任务近期事件链 ({} 条)", chain_events.len())));
            for ce in chain_events.iter().rev().take(8).rev() {
                let t = short_event_time(&ce.at, &app.snapshot.today_ymd);
                let mark = if ce.seq == ev.seq { "▸" } else { "•" };
                let line_txt = format!("{mark} {t} #{} {} {}", ce.seq, ce.kind_badge(), ce.summary);
                let st = if ce.seq == ev.seq { bold_primary() } else { muted() };
                push_indented_wrapped(&mut out, "  ", &line_txt, inner_w, st);
            }
        }
    }
    out.push(Line::raw(""));
    out.push(section_header("原始载荷 (Payload)"));
    for line in ev.payload_pretty.lines() {
        push_indented_wrapped(&mut out, "  ", line, inner_w, muted());
    }

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" 事件 #{} · {} ", ev.seq, ev.kind_badge()),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_merge_detail_item(
    frame: &mut Frame,
    app: &mut App,
    m: &MergeRunItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_color = if m.applied {
        Color::DarkGray
    } else if m.merged_count > 0 && m.merge_accept_ok {
        STATUS_RUNNING
    } else {
        STATUS_FAILED
    };
    let badge_text = if m.applied {
        "已合回"
    } else if m.merged_count > 0 && m.merge_accept_ok {
        "待主控 apply"
    } else {
        "需检查"
    };
    // Merge run ID is shown in the detail pane title; body starts with status badge + repo/baseline.
    let base_short = &m.base_head[..m.base_head.len().min(7)];
    let head_short = &m.head[..m.head.len().min(7)];
    out.push(Line::from(vec![
        Span::styled(
            format!(" {badge_text} "),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{} · {base_short} → {head_short}", m.repo_label),
            bold_primary(),
        ),
    ]));
    push_wrapped(
        &mut out,
        &format!(
            "合入 {} / 跳过 {} / 可自主合入 {}",
            m.merged_count, m.skipped_count, m.auto_merge_count
        ),
        inner_w,
        muted(),
    );
    let ma_label = if m.merge_accept_skipped {
        "未执行".to_string()
    } else if m.merge_accept_ok {
        format!("PASS ({})", m.merge_accept_cmd)
    } else {
        format!("FAIL ({})", m.merge_accept_cmd)
    };
    push_wrapped(&mut out, &format!("总验收 mergeAccept: {ma_label}"), inner_w, primary());
    if !m.report_path.is_empty() {
        push_wrapped(&mut out, &format!("报告: {}", m.report_path), inner_w, muted());
    }

    out.push(Line::raw(""));
    out.push(section_header("逐项明细"));
    for it in &m.items {
        let is_merged = it.status == "MERGED";
        let st_style = if is_merged {
            Style::default().fg(STATUS_RUNNING).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(STATUS_FAILED).add_modifier(Modifier::BOLD)
        };
        let short_commit = &it.commit[..it.commit.len().min(7)];
        let auto_str = if is_merged {
            if it.auto_merge {
                " [可自主合入]"
            } else {
                " [待主控点头]"
            }
        } else {
            ""
        };
        let acc_str = match it.accept_ok {
            Some(true) => " 验✓",
            Some(false) => " 验✗",
            None => "",
        };
        let header = if is_merged {
            format!("{} {} {}{acc_str}{auto_str}", it.run, short_commit, it.title)
        } else {
            format!("{} {}", it.run, it.reason)
        };
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{:<7} ", it.status), st_style),
            Span::styled(truncate(&header, inner_w.saturating_sub(10)), primary()),
        ]));
    }

    out.push(Line::raw(""));
    // Keybind `a` is already shown in the Merges bottom bar.
    out.push(section_header("下一步"));
    push_indented_wrapped(
        &mut out,
        "  ",
        &format!("delegate apply --keep-commits {}", m.merge_run),
        inner_w,
        Style::default().fg(STATUS_QUEUED),
    );

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" {} ", truncate(&m.merge_run, inner_w.saturating_sub(4))),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_candidate_detail_item(
    frame: &mut Frame,
    app: &mut App,
    c: &RadarCandidateItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let (badge, badge_color) = if c.brief_ready {
        ("可直接写成任务说明", STATUS_RUNNING)
    } else {
        ("需主控细化", STATUS_PENDING)
    };
    // Candidate ID is shown in the detail pane title; body starts with readiness badge + title.
    out.push(Line::from(vec![
        Span::styled(
            format!(" {badge} "),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(c.title.clone(), bold_primary()),
    ]));
    push_wrapped(
        &mut out,
        &format!(
            "仓库: {} · 粗估成本: {} · 首次发现: {}",
            c.repo_label, c.cost, c.first_seen_at
        ),
        inner_w,
        muted(),
    );
    if !c.brief_note.is_empty() {
        push_wrapped(&mut out, &format!("说明: {}", c.brief_note), inner_w, muted());
    }
    if !c.picked_at.is_empty() {
        push_wrapped(&mut out, &format!("已于 {} 生成任务草稿", c.picked_at), inner_w, muted());
    }

    out.push(Line::raw(""));
    out.push(section_header("证据锚点"));
    for ev in &c.evidence {
        push_indented_wrapped(&mut out, "  - ", ev, inner_w, Style::default().fg(STATUS_QUEUED));
    }

    out.push(Line::raw(""));
    out.push(section_header("建议做法"));
    for line in c.suggestion.lines() {
        push_indented_wrapped(&mut out, "  ", line, inner_w, primary());
    }

    out.push(Line::raw(""));
    // `radar pick` only creates a brief draft and does not dispatch automatically.
    // Keybind `p` is already shown in the Candidates bottom bar.
    out.push(section_header("生成任务草稿"));
    push_indented_wrapped(
        &mut out,
        "  ",
        &format!("delegate radar pick {}", c.id),
        inner_w,
        Style::default().fg(STATUS_RUNNING),
    );
    if !c.board_path.is_empty() {
        push_wrapped(&mut out, &format!("候选板: {}", c.board_path), inner_w, muted());
    }

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" {} ", c.id),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

// ---------------------------------------------------------------------------
// `2 工作` View: 54:46 Dual-Pane (Left Dependency Tree + Right Live Work Card)
// ---------------------------------------------------------------------------

pub(crate) fn run_stage_color(stage: RunStage) -> Color {
    match stage {
        RunStage::Scout => STATUS_QUEUED,
        RunStage::Code => STATUS_RUNNING,
        RunStage::Accept => STATUS_QUEUED,
        RunStage::Review => STATUS_QUEUED,
        RunStage::Rework => STATUS_PENDING,
        RunStage::ReadyMerge => STATUS_PENDING,
    }
}

fn work_bucket_color(bucket: WorkBucket) -> Option<Color> {
    match bucket {
        WorkBucket::Owner => Some(STATUS_FAILED),
        WorkBucket::NeedsAction => Some(STATUS_PENDING),
        WorkBucket::InProgress => Some(STATUS_RUNNING),
        WorkBucket::Ready => Some(STATUS_QUEUED),
        WorkBucket::Waiting
        | WorkBucket::TimedWait
        | WorkBucket::Deferred
        | WorkBucket::Done
        | WorkBucket::Dropped => None,
    }
}

pub(crate) fn work_item_glyph_color(w: &WorkItem) -> (&'static str, Option<Color>) {
    if w.state == "done" {
        return if w.closed_kind == "dropped" {
            ("✕", Some(STATUS_FAILED))
        } else {
            ("✓", None)
        };
    }
    if let Some(ow) = &w.owner {
        return match ow.kind {
            OwnerKind::Act => ("★", Some(STATUS_FAILED)),
            OwnerKind::Nod => ("◆", Some(STATUS_PENDING)),
            OwnerKind::Card => ("◈", Some(STATUS_PENDING)),
            OwnerKind::Direction => ("◇", Some(STATUS_QUEUED)),
        };
    }
    match w.state.as_str() {
        "attention" => ("!", Some(STATUS_PENDING)),
        "verify" => ("◎", Some(STATUS_PENDING)),
        "active" => ("●", Some(STATUS_RUNNING)),
        "ready" => ("▸", Some(STATUS_QUEUED)),
        "blocked" => ("◌", Some(STATUS_QUEUED)),
        "deferred" => ("·", None),
        _ => ("·", None),
    }
}

pub(crate) fn table_row_state_glyph_color(state: &str) -> (&'static str, Option<Color>) {
    match state {
        "attention" => ("!", Some(STATUS_PENDING)),
        "verify" => ("◎", Some(STATUS_PENDING)),
        "active" => ("●", Some(STATUS_RUNNING)),
        "ready" => ("▸", Some(STATUS_QUEUED)),
        "blocked" => ("◌", Some(STATUS_QUEUED)),
        "deferred" => ("·", None),
        "done" => ("✓", None),
        _ => ("·", None),
    }
}

fn render_work_tab(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.width >= NARROW_BREAKPOINT {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
            .split(area);
        render_work_tree_pane(frame, app, body[0], true);
        render_work_detail_pane(frame, app, body[1]);
    } else {
        render_work_tree_pane(frame, app, area, false);
    }
}

fn render_work_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    if app.selected_run_indices().is_some()
        || app.selected_merge_row().is_some()
        || app.selected_dag_queue().is_some()
    {
        render_detail_pane(frame, app, area);
        return;
    }
    if let Some(cand) = app.selected_work_candidate().cloned() {
        render_candidate_detail_item(frame, app, &cand, area, focused);
        return;
    }
    if let Some((tbl, row)) = app
        .selected_external_table_row()
        .map(|(t, r)| (t.clone(), r.clone()))
    {
        render_external_table_row_detail(frame, app, &tbl, &row, area, focused);
        return;
    }
    if let Some(tbl) = app.selected_external_table_header().cloned() {
        render_external_table_header_detail(frame, app, &tbl, area, focused);
        return;
    }
    if let Some((tbl, count, expanded)) = app
        .selected_external_table_folded_rows()
        .map(|(t, c, e)| (t.clone(), c, e))
    {
        render_external_table_folded_detail(frame, &tbl, count, expanded, area, focused);
        return;
    }
    if let Some(&WorkRow::FoldToggle {
        kind,
        count,
        expanded,
    }) = app.selected_work_row.and_then(|i| app.work_rows.get(i))
    {
        render_fold_toggle_detail(frame, app, kind, count, expanded, area, focused);
        return;
    }
    let Some(item) = app.selected_work_item().cloned() else {
        let block = rounded_block(Line::from(Span::styled(" 工作卡 / 审查卡 ", muted())), focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " 选择左侧工作项或运行子行查看详情",
                muted(),
            ))),
            inner,
        );
        return;
    };

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let lines = build_work_card_lines(app, &item, inner_w);
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let scroll_hint = if total > inner_h {
        format!(" {}/{} ", app.detail_scroll + 1, total)
    } else {
        String::new()
    };
    let repo_part = if item.repo_label.is_empty() {
        String::new()
    } else {
        format!(" [{}]", item.repo_label)
    };
    let title_str = format!(" 工作卡 · {}{repo_part} ", item.id);
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_fold_toggle_detail(
    frame: &mut Frame,
    app: &App,
    kind: WorkFoldKind,
    count: usize,
    expanded: bool,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let group_name = match kind {
        WorkFoldKind::Deferred => "暂缓",
        WorkFoldKind::Candidates => "侦察候选",
        WorkFoldKind::Done => "已完成",
        WorkFoldKind::Dropped => "已否/已放弃",
        WorkFoldKind::Unregistered => "未登记运行",
        WorkFoldKind::UnregisteredHistory => "历史已收敛",
        WorkFoldKind::DagQueue => "续派队列",
        WorkFoldKind::DagQueueHistory => "历史已派",
        WorkFoldKind::Merges => "合入批次",
        WorkFoldKind::ExternalTables => "外挂表",
    };
    let title_str = format!(" 分组摘要 · {group_name} ({count} 条) ");
    let block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let state_label = if expanded { "已展开" } else { "已折叠" };
    let state_style = if expanded {
        Style::default().fg(STATUS_RUNNING).add_modifier(Modifier::BOLD)
    } else {
        muted()
    };
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(state_label, state_style),
        Span::styled(format!("  ·  共 {count} 条"), primary()),
    ]));

    let counts = app.snapshot.work_counts();
    match kind {
        WorkFoldKind::Deferred => {
            if let Some(cl) = app.snapshot.eta.work.earliest_deferred_clock.as_deref() {
                lines.push(Line::from(vec![
                    Span::styled(" 最早唤醒：", muted()),
                    Span::styled(cl.to_string(), Style::default().fg(STATUS_QUEUED)),
                ]));
            }
            let deferred_items: Vec<&WorkItem> = app
                .snapshot
                .work
                .iter()
                .filter(|w| !w.ephemeral && w.state == "deferred")
                .collect();
            if !deferred_items.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 暂缓清单预览", bold_primary())));
                for w in deferred_items.iter().take(6) {
                    let live = app.snapshot.work_live_status(w);
                    let wake = live.strip_prefix("暂缓至 ").unwrap_or(&live);
                    let row = format!("  · {}  {}  {}", w.id, wake, w.display_title());
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
                if deferred_items.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!("  … 另有 {} 条", deferred_items.len() - 6),
                        muted(),
                    )));
                }
            }
        }
        WorkFoldKind::Candidates => {
            let ready = app.snapshot.candidates.iter().filter(|c| c.picked_at.is_empty() && c.brief_ready).count();
            let refine = app.snapshot.candidates.iter().filter(|c| c.picked_at.is_empty() && !c.brief_ready).count();
            lines.push(Line::from(vec![
                Span::styled(" 概况：", muted()),
                Span::styled(format!("可直派 {ready} 条"), Style::default().fg(STATUS_RUNNING)),
                Span::styled(format!(" · 需细化 {refine} 条"), Style::default().fg(STATUS_PENDING)),
            ]));
            if !app.snapshot.candidates.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 候选预览", bold_primary())));
                for c in app.snapshot.candidates.iter().take(5) {
                    let row = format!("  · {} [{}] {}", c.id, c.repo_label, c.title);
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
            }
        }
        WorkFoldKind::Done => {
            lines.push(Line::from(vec![
                Span::styled(" 今日完成：", muted()),
                Span::styled(format!("{} 条", counts.done_today), primary()),
            ]));
        }
        WorkFoldKind::Dropped => {
            lines.push(Line::from(Span::styled(
                " 包含已否定或已放弃的历史工作项。",
                muted(),
            )));
        }
        WorkFoldKind::Unregistered => {
            lines.push(Line::from(Span::styled(
                " 未关联工作项的独立运行（活跃与待主控置顶，历史已收敛默认折叠）。",
                muted(),
            )));
        }
        WorkFoldKind::UnregisteredHistory => {
            lines.push(Line::from(Span::styled(
                " 已合入、已采图、已收取或已续作收敛的未登记历史运行。",
                muted(),
            )));
        }
        WorkFoldKind::DagQueue => {
            lines.push(Line::from(Span::styled(
                " 等待前置完成后自动派发的续派队列项。",
                muted(),
            )));
        }
        WorkFoldKind::DagQueueHistory => {
            lines.push(Line::from(Span::styled(
                " 已自动派发的续派历史记录（默认隐藏超 24 小时记录，--all 可查看全部）。",
                muted(),
            )));
        }
        WorkFoldKind::Merges => {
            lines.push(Line::from(Span::styled(
                " 批量合入记录与冲突检查状态。",
                muted(),
            )));
        }
        WorkFoldKind::ExternalTables => {
            let visible_tables: Vec<&ExternalTableItem> = app
                .snapshot
                .tables
                .iter()
                .filter(|t| {
                    t.status != "missing"
                        && (!t.is_empty_quiet() || app.show_all)
                        && app.matches_repo_scope(&t.repo_label)
                })
                .collect();
            let active_alerts: usize = visible_tables.iter().map(|t| t.active_alerts().len()).sum();
            let stale_cnt = visible_tables.iter().filter(|t| t.stale).count();
            let broken_cnt = visible_tables.iter().filter(|t| t.error.is_some()).count();
            lines.push(Line::from(vec![
                Span::styled(" 概况：", muted()),
                Span::styled(
                    format!("活跃告警 {active_alerts}"),
                    if active_alerts > 0 {
                        Style::default().fg(STATUS_FAILED).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(STATUS_RUNNING)
                    },
                ),
                Span::styled(format!(" · 过旧 {stale_cnt} · 异常 {broken_cnt}"), muted()),
            ]));
            if !visible_tables.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 外挂表预览", bold_primary())));
                for t in visible_tables.iter().take(6) {
                    let status_note = if let Some(ref err) = t.error {
                        format!("⚠ {err}")
                    } else if t.stale {
                        "⚠ 快照过旧".to_string()
                    } else if !t.summary.is_empty() {
                        t.summary.clone()
                    } else {
                        format!("{} 行", t.rows.len())
                    };
                    let row = format!("  · [{}] {} — {}", t.id, t.title, status_note);
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
            }
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(" 操作提示", bold_primary())));
    if expanded {
        lines.push(Line::from(vec![
            Span::styled("  j / ↓  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("进入首项查看详情", primary()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  Space  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("折叠此分组（Enter 同效）", primary()),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled("  Space  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("展开此分组（Enter / → 同效）", primary()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  j / ↓  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("移动到下一项", primary()),
        ]));
    }

    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn format_table_age_compact(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m > 0 && h < 6 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else {
        format!("{}d", s / 86_400)
    }
}

fn render_external_table_header_detail(
    frame: &mut Frame,
    app: &mut App,
    tbl: &ExternalTableItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let repo_part = if tbl.repo_label.is_empty() {
        String::new()
    } else {
        format!(" [{}]", tbl.repo_label)
    };
    let title_str = format!(" 外挂表 · {} ({}){repo_part} ", tbl.title, tbl.id);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let (status_label, status_color) = if tbl.error.is_some() {
        ("快照异常", STATUS_FAILED)
    } else if tbl.stale {
        ("快照过旧", STATUS_PENDING)
    } else if !tbl.active_high_alerts().is_empty() {
        ("高优告警", STATUS_FAILED)
    } else if !tbl.active_alerts().is_empty() {
        ("有告警", STATUS_PENDING)
    } else {
        ("正常", STATUS_RUNNING)
    };
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(
            status_label,
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  ·  行 {} 条（活跃 {} / 折叠 {}）",
                tbl.rows.len(),
                tbl.rows.iter().filter(|r| !r.is_folded_by_default()).count(),
                tbl.rows.iter().filter(|r| r.is_folded_by_default()).count()
            ),
            muted(),
        ),
    ]));

    if let Some(ref ts) = tbl.updated_at {
        let stale_note = if tbl.stale {
            let age_part = tbl
                .age_seconds
                .map(|a| format!(" {}", format_table_age_compact(a)))
                .unwrap_or_default();
            format!("（⚠ 快照过旧{age_part} · 告警已自动静默）")
        } else {
            String::new()
        };
        let ts_line = format!(" 更新时间：{ts}{stale_note}");
        let ts_style = if tbl.stale {
            Style::default().fg(STATUS_PENDING)
        } else {
            primary()
        };
        lines.push(Line::from(Span::styled(truncate(&ts_line, inner_w), ts_style)));
    } else {
        lines.push(Line::from(Span::styled(" 更新时间：未知", muted())));
    }

    if let Some(ref err) = tbl.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            " ⚠ 快照解析错误",
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        )));
        for l in render_markdown(err, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !tbl.summary.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 摘要", bold_primary())));
        for l in render_markdown(&tbl.summary, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !tbl.alerts.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!(" 告警 ({})", tbl.alerts.len()),
            Style::default()
                .fg(if !tbl.active_high_alerts().is_empty() {
                    STATUS_FAILED
                } else {
                    STATUS_PENDING
                })
                .add_modifier(Modifier::BOLD),
        )));
        for al in &tbl.alerts {
            let sev_tag = if al.severity == "high" { "HIGH" } else { "NORM" };
            let mut flags = Vec::new();
            if tbl.stale {
                flags.push("过旧静默");
            }
            if al.snoozed {
                flags.push("已暂缓");
            }
            if al.claimed {
                flags.push("已认领");
            }
            let flag_part = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join("/"))
            };
            let wid_part = al
                .work_id
                .as_deref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            let head_col = if !al.is_active() || tbl.stale {
                Color::DarkGray
            } else if al.severity == "high" {
                STATUS_FAILED
            } else {
                STATUS_PENDING
            };
            let head = format!("[{sev_tag}]{flag_part}{wid_part} {}", al.message);
            for wline in wrap_text(&head, inner_w.saturating_sub(2).max(8)) {
                lines.push(Line::from(Span::styled(
                    format!("  {wline}"),
                    Style::default().fg(head_col).add_modifier(Modifier::BOLD),
                )));
            }
            if !al.next.is_empty() {
                let nxt = format!("下一步：{}", al.next);
                for wline in wrap_text(&nxt, inner_w.saturating_sub(4).max(8)) {
                    lines.push(Line::from(Span::styled(
                        format!("    {wline}"),
                        Style::default().fg(STATUS_QUEUED),
                    )));
                }
            }
            if let Some(ref dp) = al.detail_path {
                let raw = format!("原文：{dp}");
                for wline in wrap_text(&raw, inner_w.saturating_sub(4).max(8)) {
                    lines.push(Line::from(Span::styled(format!("    {wline}"), muted())));
                }
            }
        }
    } else if tbl.error.is_none() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            " 告警：0 条",
            Style::default().fg(STATUS_RUNNING),
        )));
    }

    if tbl.stale || tbl.error.is_some() {
        if let Some(ref cmd) = tbl.refresh_cmd {
            lines.push(Line::raw(""));
            let hint = format!(" 刷新命令：delegate table refresh {}  ({cmd})", tbl.id);
            lines.push(Line::from(Span::styled(
                truncate(&hint, inner_w),
                Style::default().fg(STATUS_QUEUED),
            )));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        truncate(" 提示：Space 展收行项 · j/↓ 查看行详情 · y 复制命令", inner_w),
        muted(),
    )));

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if total > inner_h && inner_h > 0 {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {}/{} ", app.detail_scroll + 1, total),
            muted(),
        )));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_external_table_row_detail(
    frame: &mut Frame,
    app: &mut App,
    tbl: &ExternalTableItem,
    row: &ExternalTableRow,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let title_str = format!(" 外挂表行 · {} · {} ", tbl.title, row.id);

    let (glyph, col) = table_row_state_glyph_color(&row.state);
    let badge_style = col
        .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
        .unwrap_or_else(muted);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut header_spans = vec![
        Span::raw(" "),
        Span::styled(format!("{glyph} [{}]", row.state_badge()), badge_style),
        Span::styled(format!("  {}", row.id), bold_primary()),
    ];
    if let Some(ref wid) = row.work_id {
        header_spans.push(Span::styled(
            format!("  · 关联 {wid}"),
            Style::default().fg(STATUS_QUEUED),
        ));
    }
    if !tbl.repo_label.is_empty() {
        header_spans.push(Span::styled(format!("  [{}]", tbl.repo_label), muted()));
    }
    lines.push(Line::from(header_spans));

    if !row.title.is_empty() {
        for wline in wrap_text(&row.title, inner_w.saturating_sub(1).max(8)) {
            lines.push(Line::from(Span::styled(format!(" {wline}"), bold_primary())));
        }
    }

    if !row.focus.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 焦点", bold_primary())));
        for l in render_markdown(&row.focus, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !row.next.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled(" 下一步", bold_primary()),
            Span::styled("（按 y 复制）", muted()),
        ]));
        for wline in wrap_text(&row.next, inner_w.saturating_sub(2).max(8)) {
            lines.push(Line::from(Span::styled(
                format!("  {wline}"),
                Style::default().fg(STATUS_QUEUED),
            )));
        }
    }

    if let Some(ref detail) = row.detail {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 详情", bold_primary())));
        lines.extend(render_markdown(detail, "  ", inner_w.max(8)));
    }

    if let Some(ref dp) = row.detail_path {
        lines.push(Line::raw(""));
        let raw_line = format!("原文：{dp}");
        for wline in wrap_text(&raw_line, inner_w.saturating_sub(1).max(8)) {
            lines.push(Line::from(Span::styled(format!(" {wline}"), muted())));
        }
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if total > inner_h && inner_h > 0 {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {}/{} ", app.detail_scroll + 1, total),
            muted(),
        )));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_external_table_folded_detail(
    frame: &mut Frame,
    tbl: &ExternalTableItem,
    count: usize,
    expanded: bool,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let title_str = format!(" 已折叠行 · {} ({count} 条) ", tbl.title);
    let block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(
            if expanded { "已展开" } else { "已折叠" },
            if expanded {
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ),
        Span::styled(format!("  ·  共 {count} 条（等待/暂缓/完成）"), primary()),
    ]));
    lines.push(Line::raw(""));
    for r in tbl.rows.iter().filter(|r| r.is_folded_by_default()).take(8) {
        let row = format!("  · [{}] {}  {}", r.state_badge(), r.id, r.title);
        lines.push(Line::from(Span::styled(truncate(&row, inner_w), muted())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        truncate(
            if expanded {
                " 按 Space 折叠等待/暂缓/完成行项"
            } else {
                " 按 Space 展开等待/暂缓/完成行项"
            },
            inner_w,
        ),
        Style::default().fg(STATUS_QUEUED),
    )));
    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_work_tree_pane(frame: &mut Frame, app: &mut App, area: Rect, dual_pane: bool) {
    let focused = (!dual_pane || app.focus == FocusPane::List) && matches!(app.overlay, Overlay::None);
    let compact = !dual_pane && area.width < COMPACT_BREAKPOINT;
    let c = app.filtered_work_counts();
    let pulse = app.scoped_pulse();
    let active_pool = c.active_pool();
    let timed_or_def = c.timed + c.deferred;
    let stale_suffix = if c.stale > 0 {
        format!(" · 老化 {}", c.stale)
    } else {
        String::new()
    };
    let work_eta_suffix = if !compact {
        let we = &app.snapshot.eta.work;
        let clock = if active_pool > 0 && app.repo_scope.is_none() {
            we.earliest_finish_p50_clock
                .as_deref()
                .map(|cl| format!(" · 活跃链预计 {cl}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if timed_or_def > 0 {
            format!(" · 定时/暂缓 {timed_or_def}{clock}")
        } else {
            clock
        }
    } else {
        String::new()
    };
    let mode_tag = match app.work_filter_mode {
        WorkFilterMode::All => {
            if app.filter.is_empty() {
                if compact {
                    format!(" 工作表 (推进 {active_pool}{stale_suffix}) ")
                } else {
                    format!(
                        " 工作表 (推进 {active_pool}{stale_suffix} · 今日完成 {} / 共 {}{work_eta_suffix}) ",
                        c.done_today, c.done_total
                    )
                }
            } else {
                format!(" 工作表 · 滤:{} ", truncate(&app.filter, 16))
            }
        }
        WorkFilterMode::OwnerOnly => format!(" 工作表 · 等你 ({}) ", c.owner),
        WorkFilterMode::RunningOnly => {
            format!(
                " 工作表 · 仅看在跑 (在跑 {} · 排队 {}) ",
                pulse.running_runs, pulse.queued_runs
            )
        }
        WorkFilterMode::DroppedOnly => format!(" 工作表 · 已否 ({}) ", c.dropped_total),
    };

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let multi_repo = app.available_work_repos().len() > 1;
    let show_inline_repo = app.repo_scope.is_none() && multi_repo;
    let build_title_line = || -> Line<'static> {
        let title_style = if focused { bold_primary() } else { muted() };
        if let Some(ref lane) = app.repo_scope {
            let pill = format!(" 泳道:{} ", truncate(lane, 14));
            let pill_w = display_width(&pill);
            let rem = inner_w.saturating_sub(pill_w + 1).max(6);
            Line::from(vec![
                Span::styled(
                    pill,
                    Style::default()
                        .fg(STATUS_QUEUED)
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ),
                Span::styled(truncate(&mode_tag, rem), title_style),
            ])
        } else if !compact && multi_repo {
            let hint = " 泳道:全部(l) ";
            let hint_w = display_width(hint);
            if display_width(&mode_tag) + hint_w <= inner_w {
                Line::from(vec![
                    Span::styled(mode_tag.clone(), title_style),
                    Span::styled(hint, muted()),
                ])
            } else {
                Line::from(Span::styled(
                    truncate(&mode_tag, inner_w.max(8)),
                    title_style,
                ))
            }
        } else {
            Line::from(Span::styled(
                truncate(&mode_tag, inner_w.max(8)),
                title_style,
            ))
        }
    };

    if app.work_rows.is_empty() {
        let block = rounded_block(build_title_line(), focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let msg = if app.loading {
            "加载中…".to_string()
        } else if let Some(ref lane) = app.repo_scope {
            format!("泳道「{lane}」下暂无匹配工作项（按 L/. 切换或 Esc 恢复全部）")
        } else if app.work_filter_mode == WorkFilterMode::RunningOnly {
            "当前没有正在运行的工作项或运行（按 u 或 Esc 恢复全部）".to_string()
        } else if app.work_filter_mode == WorkFilterMode::DroppedOnly {
            "暂无已否/已放弃的工作项".to_string()
        } else if app.work_filter_mode == WorkFilterMode::OwnerOnly {
            "暂无所有者事项（用 delegate work add --owner-kind 新建）".to_string()
        } else if !app.filter.is_empty() {
            format!("无匹配“{}”的工作项或运行", app.filter)
        } else {
            "当前无开放工作项（用 delegate work add 新建）".to_string()
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", truncate(&msg, inner_w.saturating_sub(1))),
                muted(),
            ))),
            inner,
        );
        return;
    }

    let has_any_open = active_pool > 0 || c.timed > 0 || c.deferred > 0;
    let empty_open_banner = !has_any_open
        && app.work_filter_mode == WorkFilterMode::All
        && app.filter.is_empty()
        && c.done_total > 0;

    let show_col_header = !compact && inner_h >= 4;
    let header_h: usize = usize::from(show_col_header) + usize::from(empty_open_banner);
    let view_h = inner_h.saturating_sub(header_h);

    let mut row_spans_meta: Vec<(usize, usize)> = Vec::with_capacity(app.work_rows.len());
    let mut total_lines = 0usize;
    for row in &app.work_rows {
        let h = match row {
            WorkRow::Item { .. } if compact => 2,
            _ => 1,
        };
        row_spans_meta.push((total_lines, h));
        total_lines += h;
    }

    if let Some(sel) = app.selected_work_row {
        if let Some(&(sel_start, sel_h)) = row_spans_meta.get(sel) {
            if sel_start < app.work_scroll_line {
                app.work_scroll_line = sel_start.saturating_sub(1);
            } else if view_h > 0 && sel_start + sel_h > app.work_scroll_line + view_h {
                app.work_scroll_line = (sel_start + sel_h).saturating_sub(view_h);
            }
        }
    }
    let max_scroll = total_lines.saturating_sub(view_h);
    if app.work_scroll_line > max_scroll {
        app.work_scroll_line = max_scroll;
    }

    let scroll_hint = if total_lines > view_h {
        let first_v = (app.work_scroll_line + 1).min(total_lines);
        let last_v = (app.work_scroll_line + view_h).min(total_lines);
        format!(" {first_v}-{last_v}/{total_lines} ")
    } else {
        String::new()
    };

    let mut block = rounded_block(build_title_line(), focused);
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::with_capacity(inner_h);
    let max_id_w = app
        .work_rows
        .iter()
        .filter_map(|r| match r {
            WorkRow::Item { work_idx, .. } => {
                Some(display_width(&app.snapshot.work[*work_idx].id))
            }
            _ => None,
        })
        .max()
        .unwrap_or(4);
    let cols = WorkColWidths::compute(inner_w, max_id_w, app.repo_scope.is_some());
    if show_col_header {
        lines.push(render_work_col_header(cols, inner_w));
    }
    if empty_open_banner {
        let banner = format!(
            " 当前无开放工作项（已完成 {} 项，按 Space 展开）",
            c.done_total
        );
        lines.push(Line::from(Span::styled(truncate(&banner, inner_w), muted())));
    }

    let win_start = app.work_scroll_line;
    let win_end = win_start + view_h;

    for (row_idx, row) in app.work_rows.iter().enumerate() {
        let (r_start, r_h) = row_spans_meta[row_idx];
        if r_start + r_h <= win_start || r_start >= win_end {
            continue;
        }
        let selected = app.selected_work_row == Some(row_idx);
        let rendered_row: Vec<Line<'static>> = match row {
            WorkRow::GroupHeader {
                bucket,
                own_count,
                attached_downstream,
            } => vec![render_work_group_header(
                *bucket,
                *own_count,
                *attached_downstream,
                inner_w,
            )],
            WorkRow::FoldToggle {
                kind,
                count,
                expanded,
            } => vec![render_work_fold_row(
                *kind,
                *count,
                *expanded,
                selected,
                app.snapshot.eta.work.earliest_deferred_clock.as_deref(),
                c.done_today,
                inner_w,
            )],
            WorkRow::Candidate { cand_idx } => vec![render_work_candidate_row(
                &app.snapshot.candidates[*cand_idx],
                selected,
                inner_w,
            )],
            WorkRow::DagQueueEntry { idx } => vec![render_dag_queue_row(
                &app.snapshot.dag_queue[*idx],
                selected,
                inner_w,
            )],
            WorkRow::MergeEntry { idx } => vec![render_merge_fold_entry(
                &app.snapshot.merges[*idx],
                selected,
                inner_w,
            )],
            WorkRow::ExternalTableHeader {
                table_idx,
                expanded,
                row_count,
            } => vec![render_external_table_header_row(
                &app.snapshot.tables[*table_idx],
                *expanded,
                *row_count,
                selected,
                show_inline_repo,
                inner_w,
            )],
            WorkRow::ExternalTableRow { table_idx, row_idx } => {
                let tbl = &app.snapshot.tables[*table_idx];
                vec![render_external_table_item_row(
                    &tbl.rows[*row_idx],
                    selected,
                    inner_w,
                )]
            }
            WorkRow::ExternalTableFoldedRows {
                count, expanded, ..
            } => vec![render_external_table_folded_row(*count, *expanded, selected, inner_w)],
            WorkRow::Item {
                work_idx,
                depth,
                branch_guides,
                is_last_sibling,
                extra_deps,
                run_count,
                runs_expanded,
            } => {
                let item = &app.snapshot.work[*work_idx];
                let live = app.snapshot.work_live_status(item);
                let stale_info = app.snapshot.work_item_stale_info(item);
                let tokens_total = app.snapshot.work_tokens_total(item);
                let stage_tag = app.snapshot.work_stage_tag(item);
                if compact {
                    render_work_item_compact(
                        item,
                        &live,
                        stage_tag,
                        stale_info,
                        tokens_total,
                        *depth,
                        *extra_deps,
                        *run_count,
                        *runs_expanded,
                        selected,
                        app.repo_scope.is_none(),
                        inner_w,
                    )
                } else {
                    vec![render_work_item_wide(
                        item,
                        &live,
                        stage_tag,
                        stale_info,
                        tokens_total,
                        *depth,
                        branch_guides,
                        *is_last_sibling,
                        *extra_deps,
                        *run_count,
                        *runs_expanded,
                        selected,
                        cols,
                        show_inline_repo,
                        inner_w,
                    )]
                }
            }
            WorkRow::RunSub {
                repo_idx,
                run_idx,
                round_idx,
                parent_depth,
                branch_guides,
                is_last,
                ..
            } => {
                let run = &app.snapshot.repos[*repo_idx].runs[*run_idx];
                vec![render_work_run_sub_row(
                    run,
                    *round_idx,
                    *parent_depth,
                    branch_guides,
                    *is_last,
                    selected,
                    &app.snapshot.today_ymd,
                    cols.tokens_w,
                    show_inline_repo,
                    inner_w,
                )]
            }
        };

        for (offset, ln) in rendered_row.into_iter().enumerate() {
            let line_pos = r_start + offset;
            if line_pos >= win_start && line_pos < win_end {
                lines.push(ln);
            }
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_work_candidate_row(
    c: &RadarCandidateItem,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let (glyph, color) = if !c.picked_at.is_empty() {
        ("✓", None)
    } else if c.brief_ready {
        ("◆", Some(STATUS_RUNNING))
    } else {
        ("◇", Some(STATUS_PENDING))
    };
    let tag = if !c.picked_at.is_empty() {
        "已挑"
    } else if c.brief_ready {
        "可直派"
    } else {
        "需细化"
    };
    let text = format!("{} [{}] [{}] {}", c.id, c.repo_label, tag, c.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color
            .map(|col| Style::default().fg(col).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let clipped = truncate(&text, width.saturating_sub(4));
        let pad = width.saturating_sub(4 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!(" {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let st = color
            .map(|col| Style::default().fg(col).add_modifier(Modifier::BOLD))
            .unwrap_or_else(muted);
        Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{glyph} "), st),
            Span::styled(truncate(&text, width.saturating_sub(4)), primary()),
        ])
    }
}

#[derive(Clone, Copy)]
struct WorkColWidths {
    id_w: usize,
    repo_w: usize,
    title_w: usize,
    state_w: usize,
    status_w: usize,
    tokens_w: usize,
}

impl WorkColWidths {
    fn compute(width: usize, max_id_w: usize, hide_repo_col: bool) -> Self {
        let id_w = if width >= 86 {
            max_id_w.clamp(4, 12)
        } else {
            max_id_w.clamp(4, 8)
        };
        let repo_w = if hide_repo_col {
            0
        } else if width >= 96 {
            10
        } else if width >= 82 {
            8
        } else {
            0
        };
        let state_w = 6;
        let tokens_w = if width >= 62 { 6 } else { 0 };
        let status_w = if width >= 116 {
            30
        } else if width >= 94 {
            24
        } else if width >= 78 {
            18
        } else if width >= 58 {
            16
        } else {
            14
        };
        let repo_extra = if repo_w > 0 { repo_w + 1 } else { 0 };
        let tok_extra = if tokens_w > 0 { tokens_w + 1 } else { 0 };
        let fixed = 6 + id_w + 1 + repo_extra + 1 + state_w + 1 + status_w + tok_extra;
        let title_w = width.saturating_sub(fixed).max(8);
        Self {
            id_w,
            repo_w,
            title_w,
            state_w,
            status_w,
            tokens_w,
        }
    }
}

fn render_work_col_header(cols: WorkColWidths, width: usize) -> Line<'static> {
    let mut s = format!("      {} ", pad_right("ID", cols.id_w));
    if cols.repo_w > 0 {
        s.push_str(&pad_right("仓库", cols.repo_w));
        s.push(' ');
    }
    let status_header = if cols.status_w >= 19 {
        "此刻在干什么 / 预估"
    } else if cols.status_w >= 12 {
        "此刻在干什么"
    } else {
        "当前动态"
    };
    s.push_str(&format!(
        "{} {} {}",
        pad_right("标题", cols.title_w),
        pad_right("状态", cols.state_w),
        pad_right(status_header, cols.status_w),
    ));
    if cols.tokens_w > 0 {
        s.push(' ');
        s.push_str(&pad_left("用量", cols.tokens_w));
    }
    Line::from(Span::styled(truncate(&s, width), muted()))
}

fn render_work_group_header(
    bucket: WorkBucket,
    own_count: usize,
    attached_downstream: usize,
    width: usize,
) -> Line<'static> {
    if bucket == WorkBucket::Owner {
        let badge = format!(" ◆ 待你拍板 {own_count} 条 ");
        let badge_w = display_width(&badge);
        let badge_style = Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let rule_style = Style::default().fg(STATUS_PENDING);
        if width <= badge_w + 1 {
            return Line::from(Span::styled(truncate(&badge, width), badge_style));
        }
        let mut spans = vec![Span::raw(" "), Span::styled(badge, badge_style)];
        let mut used = 1 + badge_w;
        let hint = " Enter 查详情 ";
        let hint_w = display_width(hint);
        if used + hint_w + 3 <= width {
            spans.push(Span::styled(hint, muted()));
            used += hint_w;
        } else if used + 1 < width {
            spans.push(Span::raw(" "));
            used += 1;
        }
        let rem = width.saturating_sub(used);
        if rem > 0 {
            spans.push(Span::styled("─".repeat(rem), rule_style));
        }
        return Line::from(spans);
    }

    let style = match work_bucket_color(bucket) {
        Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
        None => muted().add_modifier(Modifier::BOLD),
    };
    let mut details = vec![format!("{own_count}")];
    if attached_downstream > 0 {
        details.push(format!("阻下游 {attached_downstream}"));
    }
    if bucket == WorkBucket::TimedWait {
        details.push("不计入当前推进 ETA".to_string());
    }
    let label = format!(" ▾ {} ({})", bucket.label(), details.join(" · "));
    Line::from(Span::styled(truncate(&label, width), style))
}

fn render_work_fold_row(
    kind: WorkFoldKind,
    count: usize,
    expanded: bool,
    selected: bool,
    earliest_deferred: Option<&str>,
    done_today: usize,
    width: usize,
) -> Line<'static> {
    let arrow = if expanded { "▾" } else { "▸" };
    let label = match kind {
        WorkFoldKind::Deferred => match (expanded, earliest_deferred) {
            (true, Some(cl)) => format!("{arrow} 暂缓 {count} 条（最早 {cl}）"),
            (true, None) => format!("{arrow} 暂缓 {count} 条"),
            (false, Some(cl)) => format!("{arrow} 暂缓 {count} 条（最早 {cl} · Space 展开）"),
            (false, None) => format!("{arrow} 暂缓 {count} 条（Space 展开）"),
        },
        WorkFoldKind::Candidates => {
            if expanded {
                format!("{arrow} 侦察候选 {count} 条（p 挑草稿）")
            } else {
                format!("{arrow} 侦察候选 {count} 条（Space 展开 · p 挑草稿）")
            }
        }
        WorkFoldKind::Done => {
            if done_today > 0 {
                format!("{arrow} 已完成 {count} 条（今日 {done_today} 条）")
            } else {
                format!("{arrow} 已完成 {count} 条")
            }
        }
        WorkFoldKind::Dropped => format!("{arrow} 已否/已放弃 {count} 条"),
        WorkFoldKind::Unregistered => format!("{arrow} 未登记 {count} 条（未挂工作项的运行）"),
        WorkFoldKind::UnregisteredHistory => {
            if expanded {
                format!("  {arrow} 历史已收敛 {count} 条")
            } else {
                format!("  {arrow} 历史已收敛 {count} 条（Space 展开）")
            }
        }
        WorkFoldKind::DagQueue => format!("{arrow} 续派队列 {count} 条"),
        WorkFoldKind::DagQueueHistory => {
            if expanded {
                format!("{arrow} 历史已派 {count} 条")
            } else {
                format!("{arrow} 历史已派 {count} 条（Space 展开）")
            }
        }
        WorkFoldKind::Merges => format!("{arrow} 合入批次 {count} 条"),
        WorkFoldKind::ExternalTables => {
            if expanded {
                format!("{arrow} 外挂表 {count} 张")
            } else {
                format!("{arrow} 外挂表 {count} 张（Space 展开）")
            }
        }
    };
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let hint = if width >= COMPACT_BREAKPOINT as usize {
            if expanded { "Space 折叠 " } else { "Space 展开 " }
        } else if expanded {
            "折叠 "
        } else {
            "展开 "
        };
        let hint_w = display_width(hint);
        let avail = width.saturating_sub(2 + hint_w + 1);
        let clipped = truncate(&label, avail);
        let gap = width.saturating_sub(2 + display_width(&clipped) + hint_w);
        return Line::from(vec![
            Span::styled("▎", bold_primary()),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(gap), rev),
            Span::styled(hint, rev),
        ]);
    }
    let style = match kind {
        WorkFoldKind::Candidates
        | WorkFoldKind::DagQueue
        | WorkFoldKind::Merges
        | WorkFoldKind::ExternalTables => Style::default().fg(STATUS_QUEUED),
        WorkFoldKind::Unregistered => Style::default().fg(STATUS_PENDING),
        _ => muted(),
    };
    Line::from(Span::styled(truncate(&format!(" {label}"), width), style))
}

fn render_external_table_header_row(
    tbl: &ExternalTableItem,
    expanded: bool,
    row_count: usize,
    selected: bool,
    show_repo: bool,
    width: usize,
) -> Line<'static> {
    let arrow = if row_count == 0 {
        "·"
    } else if expanded {
        "▾"
    } else {
        "▸"
    };
    let active_high = tbl.active_high_alerts().len();
    let active_all = tbl.active_alerts().len();
    let repo_part = if show_repo && !tbl.repo_label.is_empty() {
        format!(" [{}]", tbl.repo_label)
    } else {
        String::new()
    };
    let (status_tag, accent) = if tbl.error.is_some() {
        ("⚠ 快照异常".to_string(), Some(STATUS_FAILED))
    } else if tbl.stale {
        let age = tbl
            .age_seconds
            .map(|a| format!(" {}", format_table_age_compact(a)))
            .unwrap_or_default();
        (format!("⚠ 过旧{age}"), Some(STATUS_PENDING))
    } else if active_high > 0 {
        (format!("▲ 告警 {active_all}"), Some(STATUS_FAILED))
    } else if active_all > 0 {
        (format!("! 告警 {active_all}"), Some(STATUS_PENDING))
    } else {
        (String::new(), Some(STATUS_QUEUED))
    };
    let mut tail_parts: Vec<String> = Vec::new();
    if !status_tag.is_empty() {
        tail_parts.push(status_tag);
    }
    if !tbl.summary.is_empty() {
        tail_parts.push(tbl.summary.clone());
    } else if row_count > 0 && tbl.error.is_none() {
        tail_parts.push(format!("{row_count} 行"));
    }
    let tail = if tail_parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", tail_parts.join(" · "))
    };
    let body = format!("{arrow} [{}] {}{repo_part}{tail}", tbl.id, tbl.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent_style = accent
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let clipped = truncate(&body, width.saturating_sub(3));
        let pad = width.saturating_sub(3 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent_style),
            Span::styled("  ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let lead_style = accent
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let head = format!("  {arrow} [{}] {}{repo_part}", tbl.id, tbl.title);
        let head_clipped = truncate(&head, width);
        let head_w = display_width(&head_clipped);
        let rem = width.saturating_sub(head_w);
        if rem > 1 && !tail.is_empty() {
            let tail_style = if tbl.error.is_some() || active_high > 0 {
                Style::default().fg(STATUS_FAILED)
            } else if tbl.stale || active_all > 0 {
                Style::default().fg(STATUS_PENDING)
            } else {
                muted()
            };
            Line::from(vec![
                Span::styled(head_clipped, lead_style),
                Span::styled(truncate(&tail, rem), tail_style),
            ])
        } else {
            Line::from(Span::styled(head_clipped, lead_style))
        }
    }
}

fn render_external_table_item_row(
    row: &ExternalTableRow,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let (glyph, color) = table_row_state_glyph_color(&row.state);
    let badge = pad_right(row.state_badge(), 6);
    let focus_part = if row.focus.is_empty() {
        String::new()
    } else {
        format!(" · {}", row.focus)
    };
    let text = format!("{badge} {} {}{focus_part}", row.id, row.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let avail = width.saturating_sub(6);
        let clipped = truncate(&text, avail);
        let pad = width.saturating_sub(6 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!("   {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let st = color
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(muted);
        let badge_w = display_width(&badge);
        let prefix_w = 4 + 2 + badge_w + 1; // "    " + "{glyph} " + "{badge}" + " "
        let rest_raw = format!("{} {}{focus_part}", row.id, row.title);
        let rest_style = if row.is_folded_by_default() {
            muted()
        } else {
            primary()
        };
        if width <= prefix_w {
            let flat = format!("    {glyph} {text}");
            Line::from(Span::styled(truncate(&flat, width), st))
        } else {
            Line::from(vec![
                Span::raw("    "),
                Span::styled(format!("{glyph} {badge} "), st),
                Span::styled(truncate(&rest_raw, width.saturating_sub(prefix_w)), rest_style),
            ])
        }
    }
}

fn render_external_table_folded_row(
    count: usize,
    expanded: bool,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let arrow = if expanded { "▾" } else { "▸" };
    let label = if expanded {
        format!("{arrow} 已折叠 {count} 条（等待/暂缓/完成）")
    } else {
        format!("{arrow} 已折叠 {count} 条（等待/暂缓/完成 · Space 展开）")
    };
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let avail = width.saturating_sub(5);
        let clipped = truncate(&label, avail);
        let pad = width.saturating_sub(5 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", bold_primary()),
            Span::styled("    ", rev),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        Line::from(Span::styled(
            truncate(&format!("    {label}"), width),
            muted(),
        ))
    }
}

pub(crate) fn format_tree_prefix_wide(depth: usize, branch_guides: &[bool], is_last_sibling: bool) -> String {
    if depth == 0 {
        return String::new();
    }
    let capped = depth.min(4);
    let mut s = String::new();
    for level in 0..capped.saturating_sub(1) {
        let has_more = branch_guides.get(level).copied().unwrap_or(false);
        if has_more {
            s.push_str("│  ");
        } else {
            s.push_str("   ");
        }
    }
    if is_last_sibling {
        s.push_str("└─ ");
    } else {
        s.push_str("├─ ");
    }
    s
}

fn format_tree_prefix_compact(depth: usize) -> String {
    if depth == 0 {
        return String::new();
    }
    let capped = depth.min(4);
    format!("{}↳ ", " ".repeat(capped.saturating_sub(1)))
}

fn work_item_eta_tag(item: &WorkItem, compact: bool) -> Option<(String, Color)> {
    if item.state == "done" {
        return None;
    }
    let eta = item.eta.as_ref()?;
    let raw = if compact {
        eta.compact_badge.trim()
    } else if !eta.focus_badge.trim().is_empty() {
        eta.focus_badge.trim()
    } else {
        eta.compact_badge.trim()
    };
    if raw.is_empty() || raw == "-" || raw == "完成" {
        return None;
    }
    let badge = if compact {
        truncate(raw, 6)
    } else {
        raw.to_string()
    };
    let color = if eta.stopped_clock {
        let severe = eta.blocker_kind.as_deref().is_some_and(|k| {
            matches!(
                k,
                "premerge_conflict" | "premerge_failed" | "mainline_blocked" | "stall_warning"
            )
        });
        if severe {
            STATUS_FAILED
        } else {
            STATUS_PENDING
        }
    } else {
        STATUS_QUEUED
    };
    Some((format!(" {badge}"), color))
}

/// Combine `live_status` and `eta_tag` cleanly without repeating upstream targets
/// (e.g. `等 W119 关闭` + `等W119(~04:40)` -> `等 W119 关闭` + ` (~04:40)`;
/// `等 阶段 2 · T3.1 合入` + `等 阶段 2 · T3.1（交付 ~03:47，合入 ~03:55）` -> single sentence).
pub(crate) fn merge_work_live_and_eta(
    item: &WorkItem,
    live_status: &str,
    compact: bool,
) -> (String, Option<(String, Color)>) {
    let Some((raw_tag, color)) = work_item_eta_tag(item, compact) else {
        return (live_status.to_string(), None);
    };
    let badge = raw_tag.trim();
    if live_status.contains(badge) {
        return (live_status.to_string(), None);
    }
    if (live_status.starts_with("暂缓至 ") || live_status.starts_with("等到 "))
        && badge.starts_with('等')
    {
        return (live_status.to_string(), None);
    }
    // Upstream run wait badge already includes full name + delivery/apply times: replace verbose wait status.
    if item.state == "blocked"
        && live_status.starts_with("等 ")
        && badge.starts_with("等 ")
    {
        return (badge.to_string(), None);
    }
    // Deduplicate `等 W119 关闭` + `等W119(~04:40)` into `等 W119 关闭` + ` (~04:40)`.
    if let Some(after_wait) = badge.strip_prefix('等') {
        if let Some(paren_pos) = after_wait.find('(') {
            let target = after_wait[..paren_pos].trim();
            let clock_part = &after_wait[paren_pos..];
            if !target.is_empty() && live_status.contains(target) {
                return (live_status.to_string(), Some((format!(" {clock_part}"), color)));
            }
        }
    }
    if item.state == "ready" && badge.starts_with("预计耗时") && !live_status.is_empty() {
        return (live_status.to_string(), Some((format!(" · {badge}"), color)));
    }
    (live_status.to_string(), Some((raw_tag, color)))
}

fn work_item_tail_tags(
    item: &WorkItem,
    eta_tag: Option<(String, Color)>,
    stale_info: Option<(u64, bool)>,
    live_status: &str,
) -> Vec<(String, Color)> {
    let mut tags = Vec::new();
    if let Some(t) = eta_tag {
        tags.push(t);
    }
    if let Some((hours, is_2x)) = stale_info {
        let color = if is_2x { STATUS_FAILED } else { STATUS_PENDING };
        tags.push((format!(" 停 {hours}h"), color));
    }
    if item.is_missing_brief() && !live_status.contains("缺说明") {
        tags.push((" 缺说明".to_string(), STATUS_PENDING));
    }
    if item.is_missing_owner_advice() {
        tags.push((" 缺建议".to_string(), STATUS_PENDING));
    }
    tags
}

/// When the row tail already displays `停 Nh`, drop a trailing ` {N}[smhd]` age from
/// `可派发 {age}` / `就绪 {age}` / `待闭环 {age}` / `缺说明 {age}` so the same duration is never shown twice on one row.
fn dedup_stale_live_status(live_status: &str, has_stale_tag: bool) -> &str {
    if !has_stale_tag {
        return live_status;
    }
    if let Some((head, tail)) = live_status.rsplit_once(' ') {
        let is_age_token = tail.len() >= 2
            && matches!(tail.as_bytes().last(), Some(b's' | b'm' | b'h' | b'd'))
            && tail[..tail.len() - 1].bytes().all(|b| b.is_ascii_digit());
        if is_age_token
            && (head.ends_with("可派发")
                || head.ends_with("就绪")
                || head.ends_with("待闭环")
                || head.ends_with("缺说明"))
        {
            return head;
        }
    }
    live_status
}

/// Shorten verbose `verify` focus strings (`已合入待结项 ...` / `待闭环 ...` / `待验(...)`)
/// under narrow dual-pane status columns so they never collapse to a single-char `已…`.
fn compact_verify_live_status(live_status: &str, avail: usize) -> String {
    if display_width(live_status) <= avail {
        return live_status.to_string();
    }
    if let Some(rest) = live_status.strip_prefix("已合入待结项") {
        if let Some(after) = rest.strip_prefix(" · ") {
            let tighter = format!("已合入·{after}");
            if display_width(&tighter) <= avail {
                return tighter;
            }
            if avail >= display_width("已合入") {
                return "已合入".to_string();
            }
            if after.starts_with("待验") && avail >= display_width("待验") {
                return "待验".to_string();
            }
        } else {
            let tighter = format!("已合入{rest}");
            if display_width(&tighter) <= avail {
                return tighter;
            }
            if avail >= display_width("已合入") {
                return "已合入".to_string();
            }
        }
        if avail >= display_width("已合") {
            return "已合".to_string();
        }
    } else if let Some(after) = live_status.strip_prefix("待闭环 ") {
        if !after.is_empty() && display_width(after) <= avail {
            return after.to_string();
        }
    } else if live_status.starts_with("待验(") && avail < 8 && avail >= display_width("待验") {
        return "待验".to_string();
    }
    live_status.to_string()
}

fn compact_inline_repo_tag(raw_repo: &str, avail_w: usize) -> Option<String> {
    if avail_w < 14 {
        return None;
    }
    let key = App::repo_lane_key(raw_repo);
    if key.is_empty() {
        return None;
    }
    let max_key = if avail_w >= 26 {
        10
    } else if avail_w >= 20 {
        8
    } else {
        6
    };
    let tag = format!("[{}] ", truncate(&key, max_key));
    let tag_w = display_width(&tag);
    if avail_w > tag_w + 5 {
        Some(tag)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn render_work_item_wide(
    item: &WorkItem,
    live_status: &str,
    stage_tag: Option<RunStage>,
    stale_info: Option<(u64, bool)>,
    tokens_total: Option<u64>,
    depth: usize,
    branch_guides: &[bool],
    is_last_sibling: bool,
    extra_deps: usize,
    run_count: usize,
    runs_expanded: bool,
    selected: bool,
    cols: WorkColWidths,
    show_inline_repo: bool,
    width: usize,
) -> Line<'static> {
    let (glyph, status_color) = work_item_glyph_color(item);
    let tree_prefix = format_tree_prefix_wide(depth, branch_guides, is_last_sibling);
    let tree_w = display_width(&tree_prefix);
    let expand_str = if run_count == 0 {
        "  "
    } else if runs_expanded {
        "▾ "
    } else {
        "▸ "
    };

    let id_col = pad_right(&item.id, cols.id_w);
    let repo_col = pad_right(&item.repo_label, cols.repo_w);

    // Indent sits before ID and borrows width from the title column so state & live status stay aligned
    let title_w = cols.title_w.saturating_sub(tree_w).max(6);
    let inline_repo_tag = if show_inline_repo && cols.repo_w == 0 {
        compact_inline_repo_tag(&item.repo_label, title_w)
    } else {
        None
    };
    let title_inner_w = match &inline_repo_tag {
        Some(tag) => title_w.saturating_sub(display_width(tag)),
        None => title_w,
    };
    let title_col = pad_right(item.display_title(), title_inner_w);
    let state_label = stage_tag
        .map(RunStage::bracketed)
        .unwrap_or_else(|| item.state_badge());
    let state_col = pad_right(state_label, cols.state_w);

    let extra_tag = if extra_deps > 0 {
        format!(" +{extra_deps}")
    } else {
        String::new()
    };
    let (merged_live, eta_tag) = merge_work_live_and_eta(item, live_status, false);
    let tail_tags = work_item_tail_tags(item, eta_tag, stale_info, &merged_live);
    let live_status = dedup_stale_live_status(&merged_live, stale_info.is_some());
    let tail_w: usize = tail_tags.iter().map(|(t, _)| display_width(t)).sum();
    let extra_w = display_width(&extra_tag);
    let status_avail = cols.status_w.saturating_sub(extra_w + tail_w);
    // State column already displays `暂缓` / `待闭环`; shorten redundant prefixes so narrow
    // dual-pane status columns keep readable labels without truncating to `已…`.
    let display_live = if item.state == "deferred" {
        if let Some(after) = live_status.strip_prefix("暂缓至 ") {
            let with_zhi = format!("至 {after}");
            if display_width(&with_zhi) <= status_avail {
                with_zhi
            } else {
                after.to_string()
            }
        } else {
            live_status.to_string()
        }
    } else if item.state == "verify" && display_width(live_status) > status_avail {
        compact_verify_live_status(live_status, status_avail)
    } else {
        live_status.to_string()
    };
    let status_core = truncate(&display_live, status_avail);
    let tail_plain: String = tail_tags.iter().map(|(t, _)| t.as_str()).collect();
    let status_full = format!("{status_core}{extra_tag}{tail_plain}");
    let status_pad = cols.status_w.saturating_sub(display_width(&status_full));
    let tok_text = tokens_total
        .filter(|&t| t > 0)
        .map(format_tokens_short)
        .unwrap_or_else(|| "-".to_string());
    let tok_col = pad_left(&truncate(&tok_text, cols.tokens_w), cols.tokens_w);

    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let rev_bold = rev.add_modifier(Modifier::BOLD);
        let accent = match status_color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let mut spans = vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
        ];
        if !tree_prefix.is_empty() {
            spans.push(Span::styled(tree_prefix, rev));
        }
        spans.push(Span::styled(expand_str, rev));
        spans.push(Span::styled(format!("{glyph} "), rev_bold));
        spans.push(Span::styled(id_col, rev_bold));
        spans.push(Span::styled(" ", rev));
        if cols.repo_w > 0 {
            spans.push(Span::styled(repo_col, rev));
            spans.push(Span::styled(" ", rev));
        }
        if let Some(tag) = inline_repo_tag {
            spans.push(Span::styled(tag, rev));
        }
        spans.push(Span::styled(title_col, rev_bold));
        spans.push(Span::styled(" ", rev));
        spans.push(Span::styled(state_col, rev_bold));
        spans.push(Span::styled(" ", rev));
        spans.push(Span::styled(status_full, rev));
        if cols.tokens_w > 0 {
            if status_pad > 0 {
                spans.push(Span::styled(" ".repeat(status_pad), rev));
            }
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(tok_col, rev));
        }

        let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), rev));
        }
        return Line::from(spans);
    }

    let state_style = if let Some(stage) = stage_tag {
        Style::default()
            .fg(run_stage_color(stage))
            .add_modifier(Modifier::BOLD)
    } else {
        match status_color {
            Some(c) => Style::default().fg(c),
            None => muted(),
        }
    };
    let title_style = if item.state == "done" {
        muted()
    } else if item.owner.is_some() {
        bold_primary()
    } else {
        primary()
    };
    let status_style = if (item.owner.is_some() && item.state != "done")
        || (item.is_missing_brief() && status_core.contains("缺说明"))
    {
        Style::default().fg(STATUS_PENDING)
    } else if matches!(item.state.as_str(), "active" | "attention" | "verify") {
        state_style
    } else {
        muted()
    };

    let mut spans = vec![Span::raw("  ")];
    if !tree_prefix.is_empty() {
        spans.push(Span::styled(tree_prefix, muted()));
    }
    spans.push(Span::styled(
        expand_str,
        if run_count > 0 { primary() } else { muted() },
    ));
    spans.push(Span::styled(
        format!("{glyph} "),
        state_style.add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(id_col, bold_primary()));
    spans.push(Span::raw(" "));
    if cols.repo_w > 0 {
        spans.push(Span::styled(repo_col, muted()));
        spans.push(Span::raw(" "));
    }
    if let Some(tag) = inline_repo_tag {
        spans.push(Span::styled(tag, muted()));
    }
    spans.push(Span::styled(title_col, title_style));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(state_col, state_style));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(status_core, status_style));
    if !extra_tag.is_empty() {
        spans.push(Span::styled(
            extra_tag,
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::BOLD),
        ));
    }
    for (tag, col) in tail_tags {
        spans.push(Span::styled(tag, Style::default().fg(col)));
    }
    if cols.tokens_w > 0 {
        if status_pad > 0 {
            spans.push(Span::raw(" ".repeat(status_pad)));
        }
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            tok_col,
            if tokens_total.is_some_and(|t| t > 0) {
                primary()
            } else {
                muted()
            },
        ));
    }
    Line::from(spans)
}

struct RunNameLayout {
    name: String,
    meta_part: String,
    cmd_part: String,
    badges: Vec<(String, Color)>,
    pad: usize,
}

fn layout_run_name_and_tags(
    name_base: &str,
    cmd_snippet: Option<&str>,
    meta_tags: &[String],
    status_badges: &[(String, Color)],
    avail: usize,
) -> RunNameLayout {
    if avail == 0 {
        return RunNameLayout {
            name: String::new(),
            meta_part: String::new(),
            cmd_part: String::new(),
            badges: Vec::new(),
            pad: 0,
        };
    }

    let min_name = avail.min(8);
    let mut rem = avail;

    // 1. Reserve protect / accept badges first (outside any command brackets) so
    //    `保?` / `保!` / `源!` / `验✓` / `验✗` are never glued inside `[cmd...]` or clipped away.
    let mut kept_badges: Vec<(String, Color)> = Vec::new();
    for (badge, col) in status_badges {
        let piece = format!(" {badge}");
        let pw = display_width(&piece);
        if rem >= min_name + pw {
            rem -= pw;
            kept_badges.push((piece, *col));
        }
    }

    // 2. Non-command metadata tags (`@host`, review, premerge) in their own `[...]` block.
    let mut meta_part = String::new();
    if !meta_tags.is_empty() {
        let candidate = format!(" [{}]", meta_tags.join(" "));
        let mw = display_width(&candidate);
        if rem >= min_name + mw {
            rem -= mw;
            meta_part = candidate;
        }
    }

    // 3. Running command snippet in its own `[cmd]` bracket, completely separate from badges.
    let mut cmd_part = String::new();
    if let Some(cmd) = cmd_snippet.filter(|s| !s.is_empty()) {
        let full = format!(" [{cmd}]");
        let cw = display_width(&full);
        if rem >= min_name + cw {
            rem -= cw;
            cmd_part = full;
        } else if rem >= min_name + 8 {
            let inner_budget = rem - min_name - 3;
            let clipped = truncate(cmd, inner_budget);
            let piece = format!(" [{clipped}]");
            let pw = display_width(&piece);
            if rem >= min_name + pw {
                rem -= pw;
                cmd_part = piece;
            }
        }
    }

    let name = truncate(name_base, rem);
    let used = display_width(&name)
        + display_width(&meta_part)
        + display_width(&cmd_part)
        + kept_badges
            .iter()
            .map(|(b, _)| display_width(b))
            .sum::<usize>();
    let pad = avail.saturating_sub(used);

    RunNameLayout {
        name,
        meta_part,
        cmd_part,
        badges: kept_badges,
        pad,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_work_run_sub_row(
    run: &RunItem,
    round_idx: Option<usize>,
    parent_depth: usize,
    branch_guides: &[bool],
    is_last: bool,
    selected: bool,
    today_ymd: &str,
    tokens_w: usize,
    show_inline_repo: bool,
    width: usize,
) -> Line<'static> {
    let round_info = round_idx.and_then(|i| run.chain_rounds.get(i));
    let is_historical_round = round_info.is_some_and(|cr| !cr.current);

    let (glyph, status_color, stage_status, start_clock, dur_text, tok_opt) =
        if let Some(cr) = round_info.filter(|_| is_historical_round) {
            let (g, col) = if cr.question {
                ("·", None)
            } else if cr.applied {
                ("✓", Some(STATUS_RUNNING))
            } else {
                match cr.state.as_str() {
                    "rejected" | "failed" => ("✕", Some(STATUS_FAILED)),
                    "applied" => ("✓", Some(STATUS_RUNNING)),
                    "delivered" | "answered" => ("✓", None),
                    "stopped" => ("■", None),
                    _ => ("·", None),
                }
            };
            let role = match cr.kind.as_str() {
                "reply" => format!("复{}", cr.round),
                "rework" => format!("返{}", cr.round),
                "append" => format!("追{}", cr.round),
                _ => run.role_short().to_string(),
            };
            let st_zh = if cr.question {
                "曾提问"
            } else if cr.applied {
                "已合入"
            } else {
                match cr.state.as_str() {
                    "rejected" => "未通过",
                    "applied" => "已合入",
                    "delivered" => "已交付",
                    "answered" => "已答复",
                    "stopped" => "已停止",
                    "failed" => "失败",
                    "archived" => "已归档",
                    _ => "历史",
                }
            };
            let start = format_run_start_clock(cr.started_at.as_deref(), &cr.run, today_ymd, true);
            let dur = format_duration(cr.elapsed_seconds);
            (
                g,
                col,
                format!("{role}·{st_zh}"),
                start,
                dur,
                cr.tokens_total,
            )
        } else {
            let (g, col) = run_glyph_color(run);
            let role = match round_info.map(|cr| cr.kind.as_str()) {
                Some("reply") => format!("复{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                Some("rework") => format!("返{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                Some("append") => format!("追{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                _ => run.role_short().to_string(),
            };
            let badge = run.state_badge();
            let start = if let Some(cr) = round_info {
                format_run_start_clock(
                    cr.started_at.as_deref().or(run.started_at.as_deref()),
                    if cr.run.is_empty() { &run.run } else { &cr.run },
                    today_ymd,
                    true,
                )
            } else {
                format_run_start_clock(run.started_at.as_deref(), &run.run, today_ymd, true)
            };
            let dur = if run.group == GroupKind::Queued {
                if let Some(ahead) = run.queue_ahead.or(run.measure_waiting_ahead) {
                    format!("前{ahead}位")
                } else {
                    format_duration(run.queued_seconds.or(run.age_seconds))
                }
            } else if run.group == GroupKind::Running {
                format_duration(run.elapsed_seconds.or(run.age_seconds))
            } else {
                format_duration(run.elapsed_seconds)
            };
            let tok = if let Some(cr) = round_info {
                cr.tokens_total.or(run.tokens_total)
            } else {
                run.effective_tokens_total()
            };
            (
                g,
                col,
                format!("{role}·{badge}"),
                start,
                dur,
                tok,
            )
        };

    // Build run name with concise round / review / protect / accept tags when space allows.
    // Stage column already displays `复N`/`返N`/`追N`/`写`; keep name suffix ultra-short (`#N`).
    let name_base = if let Some(cr) = round_info {
        format!("{} #{}", run.display_name, cr.round)
    } else {
        run.display_name.clone()
    };

    let mut meta_tags = Vec::new();
    let mut cmd_snippet: Option<String> = None;
    let mut status_badges: Vec<(String, Color)> = Vec::new();
    if !is_historical_round {
        if let Some(re) = run.remote_exec.as_ref().filter(|r| r.active) {
            meta_tags.push(format!("@{}", re.host));
        }
        if let Some(rev) = &run.review {
            let snip = rev.row_snippet();
            if !snip.is_empty() && !stage_status.contains(&snip) {
                meta_tags.push(snip);
            }
        }
        if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
            if let Some(act) = run.activity.as_ref() {
                if act.kind == "running_command" {
                    if let Some(cmd) = &act.cmd {
                        let short = shorten_running_cmd(cmd);
                        if !short.is_empty() {
                            cmd_snippet = Some(short);
                        }
                    }
                }
            }
        } else if !run.applied {
            if let Some(pm) = &run.premerge {
                let snip = pm.row_snippet();
                if !snip.is_empty() {
                    meta_tags.push(snip);
                }
            }
        }
        if run.source_write_violation {
            status_badges.push(("源!".to_string(), STATUS_FAILED));
        } else if !run.protect_violation.is_empty() {
            status_badges.push(("保!".to_string(), STATUS_FAILED));
        } else if !run.prompt_protected_paths.is_empty() && !run.applied {
            status_badges.push(("保?".to_string(), STATUS_PENDING));
        }
        match run.accept {
            AcceptStatus::Passed { .. } => status_badges.push(("验✓".to_string(), STATUS_RUNNING)),
            AcceptStatus::Failed { .. } => status_badges.push(("验✗".to_string(), STATUS_FAILED)),
            _ => {}
        }
    }

    // Tree indent for run sub-row
    let mut tree_prefix = String::from("  ");
    let capped = parent_depth.min(3);
    for level in 0..capped {
        if branch_guides.get(level).copied().unwrap_or(false) {
            tree_prefix.push_str("│ ");
        } else {
            tree_prefix.push_str("  ");
        }
    }
    tree_prefix.push_str(if is_last { "└─ " } else { "├─ " });

    let stage_w = if width >= 54 { 10 } else { 8 };
    let show_unreg_repo = show_inline_repo && parent_depth == 0;
    let start_w = if width >= 58 && !(show_unreg_repo && width < 72) {
        5
    } else {
        0
    };
    let dur_w = if width >= 50 { 5 } else { 0 };
    let tok_w = tokens_w;

    let run_stage = if is_historical_round {
        None
    } else {
        run.stage_tag()
    };

    let left_w = 2 + display_width(&tree_prefix) + 2;
    let right_w = (1 + stage_w)
        + if start_w > 0 { 1 + start_w } else { 0 }
        + if dur_w > 0 { 1 + dur_w } else { 0 }
        + if tok_w > 0 { 1 + tok_w } else { 0 };
    let raw_name_w = width.saturating_sub(left_w + right_w).max(6);
    let inline_repo_tag = if show_unreg_repo {
        let dname = run.display_repo_name();
        compact_inline_repo_tag(&dname, raw_name_w)
    } else {
        None
    };
    let repo_tag_w = inline_repo_tag
        .as_deref()
        .map(display_width)
        .unwrap_or(0);
    let est_meta_w = if meta_tags.is_empty() {
        0
    } else {
        display_width(&format!(" [{}]", meta_tags.join(" ")))
    };
    let est_cmd_w = cmd_snippet
        .as_deref()
        .map(|c| display_width(&format!(" [{c}]")))
        .unwrap_or(0);
    let est_badges_w: usize = status_badges
        .iter()
        .map(|(b, _)| 1 + display_width(b))
        .sum();
    let est_tags_w = est_meta_w + est_cmd_w + est_badges_w;
    let show_stage_pill = run_stage.is_some()
        && (raw_name_w >= 32 + repo_tag_w
            || raw_name_w >= display_width(&name_base) + est_tags_w + repo_tag_w + 7);
    let name_w = if show_stage_pill {
        raw_name_w.saturating_sub(7).max(6)
    } else {
        raw_name_w
    };
    let name_inner_w = name_w.saturating_sub(repo_tag_w).max(6);

    let name_layout = layout_run_name_and_tags(
        &name_base,
        cmd_snippet.as_deref(),
        &meta_tags,
        &status_badges,
        name_inner_w,
    );
    let stage_col = pad_right(&truncate(&stage_status, stage_w), stage_w);
    let start_col = pad_left(&truncate(&start_clock, start_w), start_w);
    let dur_col = pad_left(&truncate(&dur_text, dur_w), dur_w);
    let tok_raw = tok_opt
        .filter(|&t| t > 0)
        .map(format_tokens_short)
        .unwrap_or_else(|| "-".to_string());
    let tok_col = pad_left(&truncate(&tok_raw, tok_w), tok_w);

    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let rev_bold = rev.add_modifier(Modifier::BOLD);
        let accent = match status_color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let mut spans = vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(tree_prefix, rev),
            Span::styled(format!("{glyph} "), rev_bold),
        ];
        if show_stage_pill {
            if let Some(st) = run_stage {
                spans.push(Span::styled(format!("{} ", st.bracketed()), rev_bold));
            }
        }
        if let Some(tag) = inline_repo_tag {
            spans.push(Span::styled(tag, rev));
        }
        spans.push(Span::styled(name_layout.name, rev_bold));
        if !name_layout.meta_part.is_empty() {
            spans.push(Span::styled(name_layout.meta_part, rev));
        }
        if !name_layout.cmd_part.is_empty() {
            spans.push(Span::styled(name_layout.cmd_part, rev));
        }
        for (badge, _) in name_layout.badges {
            spans.push(Span::styled(badge, rev_bold));
        }
        if name_layout.pad > 0 {
            spans.push(Span::styled(" ".repeat(name_layout.pad), rev));
        }
        spans.push(Span::styled(" ", rev));
        spans.push(Span::styled(stage_col, rev));
        if start_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(start_col, rev));
        }
        if dur_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(dur_col, rev));
        }
        if tok_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(tok_col, rev));
        }
        let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), rev));
        }
        return Line::from(spans);
    }

    let state_style = match status_color {
        Some(c) => Style::default().fg(c),
        None => muted(),
    };
    let name_style = if is_historical_round
        || matches!(
            run.group,
            GroupKind::Collected | GroupKind::MergedUncleaned | GroupKind::Stopped
        ) {
        muted()
    } else {
        primary()
    };

    let mut spans = vec![
        Span::raw("  "),
        Span::styled(tree_prefix, muted()),
        Span::styled(format!("{glyph} "), state_style.add_modifier(Modifier::BOLD)),
    ];
    if show_stage_pill {
        if let Some(st) = run_stage {
            spans.push(Span::styled(
                format!("{} ", st.bracketed()),
                Style::default()
                    .fg(run_stage_color(st))
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    if let Some(tag) = inline_repo_tag {
        spans.push(Span::styled(tag, muted()));
    }
    spans.push(Span::styled(name_layout.name, name_style));
    if !name_layout.meta_part.is_empty() {
        spans.push(Span::styled(name_layout.meta_part, muted()));
    }
    if !name_layout.cmd_part.is_empty() {
        spans.push(Span::styled(name_layout.cmd_part, muted()));
    }
    for (badge, col) in name_layout.badges {
        spans.push(Span::styled(badge, Style::default().fg(col)));
    }
    if name_layout.pad > 0 {
        spans.push(Span::raw(" ".repeat(name_layout.pad)));
    }
    spans.push(Span::raw(" "));
    spans.push(Span::styled(stage_col, state_style));
    if start_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(start_col, muted()));
    }
    if dur_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(dur_col, muted()));
    }
    if tok_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            tok_col,
            if tok_opt.is_some_and(|t| t > 0) {
                primary()
            } else {
                muted()
            },
        ));
    }
    Line::from(spans)
}

/// Compact 2-line layout for narrow / phone screens (< 70 cols):
/// Line 1: [sel] [↳] [▾/▸] [glyph] ID [repo] ... [tok] [state] [+N]
/// Line 2:     title · live_status [停 Nh] [缺说明]
#[allow(clippy::too_many_arguments)]
fn render_work_item_compact(
    item: &WorkItem,
    live_status: &str,
    stage_tag: Option<RunStage>,
    stale_info: Option<(u64, bool)>,
    tokens_total: Option<u64>,
    depth: usize,
    extra_deps: usize,
    run_count: usize,
    runs_expanded: bool,
    selected: bool,
    show_repo_tag: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let (glyph, status_color) = work_item_glyph_color(item);
    let tree_prefix = format_tree_prefix_compact(depth);
    let expand_prefix = if run_count == 0 {
        ""
    } else if runs_expanded {
        "▾"
    } else {
        "▸"
    };
    let tok_part = tokens_total
        .filter(|&t| t > 0)
        .map(|t| format!("{} ", format_tokens_short(t)))
        .unwrap_or_default();
    let badge_text = stage_tag
        .map(RunStage::bracketed)
        .unwrap_or_else(|| item.state_badge());
    let state_text = if extra_deps > 0 {
        format!("{tok_part}{badge_text} +{extra_deps}")
    } else {
        format!("{tok_part}{badge_text}")
    };
    let state_w = display_width(&state_text);

    // Line 1: ID + repo on left, state badge (+N) right-aligned
    let left_lead = format!("{tree_prefix}{expand_prefix}{glyph} {}", item.id);
    let repo_avail = width.saturating_sub(2 + display_width(&left_lead) + state_w + 3);
    let repo_part = if show_repo_tag && repo_avail >= 4 {
        format!(" [{}]", truncate(&item.repo_label, repo_avail.saturating_sub(2)))
    } else {
        String::new()
    };
    let left_full = format!("{left_lead}{repo_part}");
    let left_clipped = truncate(&left_full, width.saturating_sub(2 + state_w + 1));
    let gap1 = width.saturating_sub(2 + display_width(&left_clipped) + state_w);

    // Line 2: title · live_status [tail_tags]
    let (merged_live, eta_tag) = merge_work_live_and_eta(item, live_status, true);
    let tail_tags = work_item_tail_tags(item, eta_tag, stale_info, &merged_live);
    let live_status = dedup_stale_live_status(&merged_live, stale_info.is_some());
    let tail_w: usize = tail_tags.iter().map(|(t, _)| display_width(t)).sum();
    let indent2 = format!("  {}", " ".repeat(display_width(&tree_prefix)));
    let avail2 = width.saturating_sub(display_width(&indent2) + 2 + tail_w);
    let title = item.display_title();
    let title_w = display_width(title);
    let status_w = display_width(live_status);
    let (title_part, status_part) = if live_status.is_empty() {
        (truncate(title, avail2), String::new())
    } else if title_w + 3 + status_w <= avail2 {
        (title.to_string(), live_status.to_string())
    } else {
        let s_budget = status_w.min((avail2 * 46) / 100).max(8);
        let t_budget = avail2.saturating_sub(s_budget + 3).max(6);
        (truncate(title, t_budget), truncate(live_status, s_budget))
    };

    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let rev_bold = rev.add_modifier(Modifier::BOLD);
        let accent = match status_color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let line1 = Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(left_clipped, rev_bold),
            Span::styled(" ".repeat(gap1), rev),
            Span::styled(state_text, rev_bold),
        ]);
        let tail_plain: String = tail_tags.iter().map(|(t, _)| t.as_str()).collect();
        let line2_body = if status_part.is_empty() {
            format!("{title_part}{tail_plain}")
        } else {
            format!("{title_part} · {status_part}{tail_plain}")
        };
        let line2_prefix = format!(" {indent2}");
        let used2 = 1 + display_width(&line2_prefix) + display_width(&line2_body);
        let pad2 = width.saturating_sub(used2);
        let line2 = Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(line2_prefix, rev),
            Span::styled(line2_body, rev),
            Span::styled(" ".repeat(pad2), rev),
        ]);
        return vec![line1, line2];
    }

    let state_style = match status_color {
        Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
        None => muted(),
    };
    let line1 = Line::from(vec![
        Span::raw("  "),
        Span::styled(tree_prefix, muted()),
        Span::styled(expand_prefix, primary()),
        Span::styled(format!("{glyph} "), state_style),
        Span::styled(item.id.clone(), bold_primary()),
        Span::styled(repo_part, muted()),
        Span::raw(" ".repeat(gap1)),
        Span::styled(state_text, state_style),
    ]);

    let title_style = if item.state == "done" {
        muted()
    } else {
        primary()
    };
    let status_style = if (item.owner.is_some() && item.state != "done")
        || (item.is_missing_brief() && status_part.contains("缺说明"))
    {
        Style::default().fg(STATUS_PENDING)
    } else {
        muted()
    };
    let mut l2_spans = vec![
        Span::raw(format!("  {indent2}")),
        Span::styled(title_part, title_style),
    ];
    if !status_part.is_empty() {
        l2_spans.push(Span::styled(" · ", muted()));
        l2_spans.push(Span::styled(status_part, status_style));
    }
    for (tag, col) in tail_tags {
        l2_spans.push(Span::styled(tag, Style::default().fg(col)));
    }
    vec![line1, Line::from(l2_spans)]
}

fn render_work_card_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    let (work_id, scroll_val) = match &app.overlay {
        Overlay::WorkCard { work_id, scroll } => (work_id.clone(), *scroll),
        _ => return,
    };

    frame.render_widget(Clear, area);
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let Some(item) = app.snapshot.work_item_by_id(&work_id).cloned() else {
        let block = rounded_block(
            Line::from(Span::styled(format!(" 工作卡 · {work_id} "), bold_primary())),
            true,
        )
        .title_bottom(Line::from(Span::styled(" Esc 返回 ", muted())));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(" 工作项已不存在", muted()))),
            inner,
        );
        return;
    };

    let lines = build_work_card_lines(app, &item, inner_w.max(12));
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    let clamped = scroll_val.min(max_scroll);
    if let Overlay::WorkCard { scroll, .. } = &mut app.overlay {
        *scroll = clamped;
    }

    let has_run = app.snapshot.find_run_for_work(&item).is_some();
    let jump_hint = if has_run { " · t跳run" } else { "" };
    let footer = if area.width >= COMPACT_BREAKPOINT {
        format!(
            " {}/{} · jk 滚动{jump_hint} · y 复制 · Esc/Enter 返回 ",
            (clamped + 1).min(total.max(1)),
            total.max(1)
        )
    } else {
        format!(
            " {}/{} jk滚{jump_hint} y复 Esc返 ",
            (clamped + 1).min(total.max(1)),
            total.max(1)
        )
    };
    let title = format!(" 工作卡 · {} ", item.id);
    let block = rounded_block(
        Line::from(Span::styled(truncate(&title, inner_w), bold_primary())),
        true,
    )
    .title_bottom(Line::from(Span::styled(truncate(&footer, inner_w), muted())));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines.into_iter().skip(clamped).take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_work_card_lines(app: &App, item: &WorkItem, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let (_, status_color) = work_item_glyph_color(item);
    let badge_style = match status_color {
        Some(c) => Style::default()
            .fg(c)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };

    // Work item ID is already in the card overlay title (`工作卡 · <ID>`).
    let mut card_head = vec![Span::styled(format!(" {} ", item.state_badge()), badge_style)];
    if let Some(stage) = app.snapshot.work_stage_tag(item) {
        let st_col = run_stage_color(stage);
        card_head.push(Span::raw(" "));
        card_head.push(Span::styled(
            format!(" 阶段:{} ", stage.label()),
            Style::default()
                .fg(st_col)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ));
    }
    card_head.push(Span::raw(" "));
    card_head.push(Span::styled(format!("[{}]", item.repo_label), muted()));
    out.push(Line::from(card_head));
    push_wrapped(&mut out, item.display_title(), width, bold_primary());

    let mut meta_parts = vec![format!("状态: {}", item.state)];
    if !item.state_since.is_empty() {
        let since_local = format_iso_local_short(&item.state_since, &app.snapshot.today_ymd)
            .unwrap_or_else(|| item.state_since[..item.state_since.len().min(19)].to_string());
        meta_parts.push(format!("自 {since_local}"));
    }
    if !item.repo.is_empty() {
        meta_parts.push(format!("仓库: {}", item.repo));
    }
    push_wrapped(&mut out, &meta_parts.join(" · "), width, muted());
    if item.state != "done" {
        if let Some(eta) = &item.eta {
            if !eta.short_text.is_empty() && eta.short_text != "-" {
                let eta_style = if eta.stopped_clock {
                    Style::default()
                        .fg(STATUS_PENDING)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(STATUS_QUEUED)
                };
                push_wrapped(&mut out, &format!("预估: {}", eta.short_text), width, eta_style);
            }
        }
    }

    // Owner decision card fields
    if let Some(ow) = &item.owner {
        out.push(Line::raw(""));
        out.push(section_header(&format!("所有者事项（{}）", ow.kind.label())));
        if !ow.ask.is_empty() && ow.ask != item.title {
            push_indented_wrapped(&mut out, "  ", &format!("要你回答：{}", ow.ask), width, primary());
        }
        if !ow.recommendation.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("主控建议：{}", ow.recommendation),
                width,
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            );
        }
        if !ow.if_undecided.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("不定会怎样：{}", ow.if_undecided),
                width,
                primary(),
            );
        }
        if !ow.cost.is_empty() {
            push_indented_wrapped(&mut out, "  ", &format!("成本：{}", ow.cost), width, muted());
        }
        let mut waiters: Vec<&WorkItem> = app
            .snapshot
            .work
            .iter()
            .filter(|w| {
                w.owner.is_none()
                    && w.state != "done"
                    && w.wait_on.iter().any(|c| {
                        c.strip_prefix("owner:").is_some_and(|raw| {
                            let norm = crate::app::normalize_wid_for_match(raw);
                            norm == item.id || raw.trim().eq_ignore_ascii_case(&item.id)
                        })
                    })
            })
            .collect();
        waiters.sort_by(|a, b| a.id.cmp(&b.id));
        if !waiters.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header("在等它的工作"));
            for w in waiters {
                let mut parts = vec![format!("[{}] {}", w.id, w.title)];
                if !w.done_when.trim().is_empty() {
                    parts.push(format!("完成条件：{}", w.done_when.trim()));
                }
                if !w.brief.trim().is_empty() {
                    parts.push(format!("说明：{}", w.brief.trim()));
                }
                push_indented_wrapped(&mut out, "  - ", &parts.join(" · "), width, primary());
            }
        }
    }

    // Done condition
    if !item.done_when.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("完成条件"));
        push_indented_wrapped(&mut out, "  ", &item.done_when, width, primary());
    }

    // Brief / Owner markdown card
    if !item.brief.is_empty() {
        out.push(Line::raw(""));
        let hdr = if item.owner.is_some() {
            "卡片正文"
        } else {
            "任务说明"
        };
        out.push(section_header(hdr));
        push_indented_wrapped(&mut out, "  ", &item.brief, width, muted());
        if item.owner.is_some() {
            if let Some(res) = read_work_brief_markdown(item) {
                out.push(Line::raw(""));
                match res {
                    Ok(md) if !md.trim().is_empty() => {
                        out.extend(render_markdown(&md, "  ", width));
                    }
                    Ok(_) => {
                        push_indented_wrapped(&mut out, "  ", "（卡片文件为空）", width, muted());
                    }
                    Err(err) => {
                        push_indented_wrapped(
                            &mut out,
                            "  ",
                            &format!("（{err}）"),
                            width,
                            Style::default().fg(STATUS_PENDING),
                        );
                    }
                }
            }
        }
    }

    // Prerequisites with evaluated status
    if !item.wait_on.is_empty() || !item.wait_on_status.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("前置条件"));
        if !item.wait_on_status.is_empty() {
            for ws in &item.wait_on_status {
                let (mark, style) = if ws.satisfied {
                    ("✓", Style::default().fg(STATUS_RUNNING))
                } else {
                    ("⏳", Style::default().fg(STATUS_PENDING))
                };
                let ptr = if ws.pointer.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", ws.pointer)
                };
                push_indented_wrapped(
                    &mut out,
                    "  ",
                    &format!("{mark} {} — {}{ptr}", ws.condition, ws.detail),
                    width,
                    style,
                );
            }
        } else {
            for raw in &item.wait_on {
                push_indented_wrapped(
                    &mut out,
                    "  ",
                    &format!("⏳ {raw}"),
                    width,
                    Style::default().fg(STATUS_PENDING),
                );
            }
        }
    }

    // Auto-dispatch
    if !item.auto_dispatch_prompt.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("自动派发"));
        let st = if item.auto_dispatch_run.is_empty() {
            "待触发".to_string()
        } else {
            format!("已派 {}", item.auto_dispatch_run)
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &format!("{st} · {}", item.auto_dispatch_prompt),
            width,
            muted(),
        );
    }

    // Linked runs (jump key `t` is shown in the overlay bottom border when a live run exists)
    if !item.runs.is_empty() {
        let hdr = format!("关联运行（{}）", item.runs.len());
        out.push(Line::raw(""));
        out.push(section_header(&hdr));
        for rid in &item.runs {
            if let Some((_, _, r)) = app.snapshot.find_run_by_id(rid) {
                let summary = live_run_one_liner(r);
                let style = if matches!(r.group, GroupKind::Running | GroupKind::Queued) {
                    Style::default().fg(STATUS_RUNNING)
                } else if r.group == GroupKind::Pending {
                    Style::default().fg(STATUS_PENDING)
                } else {
                    muted()
                };
                push_indented_wrapped(
                    &mut out,
                    "  - ",
                    &format!("{rid} · {summary}"),
                    width,
                    style,
                );
            } else {
                push_indented_wrapped(
                    &mut out,
                    "  - ",
                    &format!("{rid}（已清理 · delegate show {rid}）"),
                    width,
                    muted(),
                );
            }
        }
    }

    // Artifacts
    if !item.artifacts.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("待接线产物"));
        for art in &item.artifacts {
            let note = if art.note.is_empty() {
                String::new()
            } else {
                format!(" — {}", art.note)
            };
            push_indented_wrapped(&mut out, "  - ", &format!("{}{note}", art.path), width, primary());
        }
    }

    // Followups
    if !item.followups.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header(&format!(
            "细分待办（未完成 {} / 共 {}）",
            item.pending_followups(),
            item.followups.len()
        )));
        for f in &item.followups {
            let mark = if f.done { "[✓]" } else { "[ ]" };
            let style = if f.done {
                muted()
            } else {
                Style::default().fg(STATUS_PENDING)
            };
            let anc = if f.anchor.is_empty() {
                String::new()
            } else {
                format!(" — {}", f.anchor)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{mark} [{}] {}{anc}", f.kind, f.text),
                width,
                style,
            );
        }
    }

    // Claim / Defer / Close / Drop evidence
    if item.claimed || !item.claim_note.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("主控处理中"));
        let text = if !item.claim_label.is_empty() {
            if item.claim_until.is_empty() {
                item.claim_label.clone()
            } else {
                format!("{}（提醒至 {}）", item.claim_label, item.claim_until)
            }
        } else if item.claim_until.is_empty() {
            item.claim_note.clone()
        } else {
            format!("{}（提醒至 {}）", item.claim_note, item.claim_until)
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &text,
            width,
            Style::default().fg(STATUS_RUNNING),
        );
    }
    if item.state == "deferred" || !item.defer_reason.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("暂缓"));
        let until = if item.defer_until.is_empty() {
            "已到期"
        } else {
            item.defer_until.as_str()
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &format!("{}（至 {until}）", item.defer_reason),
            width,
            muted(),
        );
    }
    if item.state == "done" {
        out.push(Line::raw(""));
        if item.closed_kind == "dropped" {
            out.push(section_header("已否/放弃理由"));
            push_indented_wrapped(
                &mut out,
                "  ",
                &item.close_reason,
                width,
                Style::default().fg(STATUS_FAILED),
            );
        } else {
            out.push(section_header("关闭证据"));
            push_indented_wrapped(
                &mut out,
                "  ",
                &item.close_evidence,
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        }
    }

    // Next step command
    let next_cmd = if item.next.is_empty() {
        format!("delegate work show {}", item.id)
    } else if item.next.starts_with("delegate ") {
        item.next.clone()
    } else {
        format!("delegate {}", item.next)
    };
    out.push(Line::raw(""));
    // Copy key `y` is already shown in the overlay bottom border.
    out.push(section_header("下一步"));
    push_indented_wrapped(
        &mut out,
        "  ",
        &next_cmd,
        width,
        Style::default().fg(STATUS_QUEUED),
    );

    out
}

// ---------------------------------------------------------------------------
// Overview Dashboard (`0总览`): Quota Gauges, 24h Sparklines, BarChart, 7d Trends
//
// Design notes (not shown in UI):
// - Quota data is collected via `agy -p /usage` and cached locally; refreshed every
//   10 minutes while the TUI is open.
// - All quota figures and depletion estimates are advisory only; the TUI never
//   auto-switches accounts.
// - Real quota takes precedence over manual `note` snapshots when both exist.
// ---------------------------------------------------------------------------

pub(crate) fn quota_bar_color(pct_x100: u32) -> Color {
    if pct_x100 < 2000 {
        STATUS_FAILED
    } else if pct_x100 < 5000 {
        STATUS_PENDING
    } else {
        STATUS_RUNNING
    }
}

pub(crate) fn format_quota_updated(age_secs: u64) -> String {
    if age_secs < 45 {
        "刚刚更新".to_string()
    } else if age_secs < 3600 {
        format!("{} 分钟前更新", (age_secs / 60).max(1))
    } else if age_secs < 86400 {
        format!("{} 小时前更新", age_secs / 3600)
    } else {
        format!("{} 天前更新", age_secs / 86400)
    }
}

pub(crate) fn format_reset_countdown_zh(secs: Option<u64>) -> String {
    match secs {
        None => String::new(),
        Some(0) => "已重置".to_string(),
        Some(s) if s < 60 => format!("{s} 秒后重置"),
        Some(s) if s < 3600 => format!("{} 分钟后重置", s / 60),
        Some(s) if s < 48 * 3600 => {
            let h = s / 3600;
            let m = (s % 3600) / 60;
            if m == 0 {
                format!("{h} 小时后重置")
            } else {
                format!("{h} 小时 {m} 分钟后重置")
            }
        }
        Some(s) => {
            let d = s / 86400;
            let h = (s % 86400) / 3600;
            if h == 0 {
                format!("{d} 天后重置")
            } else {
                format!("{d} 天 {h} 小时后重置")
            }
        }
    }
}

pub(crate) fn format_minutes_zh(mins: u64) -> String {
    if mins == 0 {
        "不到 1 分钟".to_string()
    } else if mins < 60 {
        format!("{mins} 分钟")
    } else if mins < 24 * 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("{h} 小时")
        } else {
            format!("{h} 小时 {m} 分钟")
        }
    } else {
        let d = mins / (24 * 60);
        let h = (mins % (24 * 60)) / 60;
        if h == 0 {
            format!("{d} 天")
        } else {
            format!("{d} 天 {h} 小时")
        }
    }
}

pub(crate) fn short_pool_name(pool: &str) -> String {
    let low = pool.to_ascii_lowercase();
    if low.contains("gemini") {
        "Gemini".to_string()
    } else if low.contains("claude") && low.contains("gpt") {
        "Claude/GPT".to_string()
    } else if low.contains("claude") {
        "Claude".to_string()
    } else if low.contains("gpt") {
        "GPT".to_string()
    } else {
        truncate(pool, 12)
    }
}

pub(crate) fn window_display_name(e: &QuotaPoolEntry) -> String {
    match e.window.as_str() {
        "weekly" => "本周".to_string(),
        "fiveHour" => "5 小时".to_string(),
        _ => truncate(&e.window_label, 8),
    }
}

pub(crate) fn format_pct_clean(pct_x100: u32) -> String {
    if pct_x100.is_multiple_of(100) {
        format!("{}%", pct_x100 / 100)
    } else if pct_x100.is_multiple_of(10) {
        format!("{:.1}%", pct_x100 as f64 / 100.0)
    } else {
        format!("{:.2}%", pct_x100 as f64 / 100.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowEstimateOutcome {
    Insufficient,
    Idle,
    WontRunOut,
    RunsOutIn {
        fast_m: u64,
        mid_m: u64,
        slow_m: Option<u64>,
        reset_secs: Option<u64>,
        alert: bool,
    },
}

fn find_reset_seconds(
    acct: &AgyAccountItem,
    window_key: &str,
    est_pool: Option<&str>,
) -> Option<u64> {
    let q = acct.quota.as_ref().filter(|q| q.ok)?;
    if let Some(pool) = est_pool {
        if let Some(secs) = q
            .entries
            .iter()
            .find(|e| e.window == window_key && e.pool == pool)
            .and_then(|e| e.reset_in_seconds)
        {
            return Some(secs);
        }
    }
    q.entries
        .iter()
        .filter(|e| e.window == window_key)
        .filter_map(|e| e.reset_in_seconds)
        .max()
}

fn account_has_multiple_pools(acct: &AgyAccountItem) -> bool {
    let Some(q) = acct.quota.as_ref().filter(|q| q.ok) else {
        return false;
    };
    let mut first: Option<String> = None;
    for e in &q.entries {
        let p = short_pool_name(&e.pool);
        match &first {
            None => first = Some(p),
            Some(f) if f != &p => return true,
            _ => {}
        }
    }
    false
}

fn round_eta_minutes(mins: u64) -> u64 {
    if mins == 0 {
        return 0;
    }
    if mins < 60 {
        (((mins + 2) / 5) * 5).max(5)
    } else if mins < 6 * 60 {
        ((mins + 7) / 15) * 15
    } else if mins < 48 * 60 {
        ((mins + 30) / 60) * 60
    } else {
        ((mins + 720) / 1440).max(2) * 1440
    }
}

fn format_hours_half(mins: u64) -> Option<String> {
    if !(60..48 * 60).contains(&mins) || !mins.is_multiple_of(30) {
        return None;
    }
    let h = mins / 60;
    if mins.is_multiple_of(60) {
        Some(format!("{h}"))
    } else {
        Some(format!("{h}.5"))
    }
}

fn format_duration_mins_compact(mins: u64) -> String {
    if mins < 60 {
        format!("{mins}m")
    } else if mins < 48 * 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    } else {
        let d = (mins + 720) / 1440;
        format!("{d}d")
    }
}

pub(crate) fn format_eta_compact(
    fast_m: u64,
    mid_m: u64,
    slow_m: Option<u64>,
    reset_secs: Option<u64>,
) -> String {
    let reset_mins = reset_secs.map(|s| (s / 60).max(1)).unwrap_or(u64::MAX);
    if mid_m == 0 || reset_mins <= 1 {
        return "即将用完".to_string();
    }
    let max_m = reset_mins.saturating_sub(1).max(1);
    let slow_eff = slow_m.unwrap_or(reset_mins);
    let is_wide = (slow_eff.saturating_sub(fast_m)) as f64 / (mid_m as f64) > 0.25;
    if is_wide {
        let fast_r = round_eta_minutes(fast_m).max(5).min(max_m).max(1);
        let slow_r_opt = slow_m.map(round_eta_minutes).filter(|&sr| sr < reset_mins);
        if let Some(slow_r) = slow_r_opt {
            if slow_r > fast_r {
                if fast_r < 60 && slow_r < 60 {
                    return format!("~{fast_r}-{slow_r}m");
                }
                if let (Some(fh), Some(sh)) = (format_hours_half(fast_r), format_hours_half(slow_r)) {
                    return format!("~{fh}-{sh}h");
                }
                if fast_r >= 48 * 60 && slow_r >= 48 * 60 && fast_r.is_multiple_of(1440) && slow_r.is_multiple_of(1440) {
                    return format!("~{}-{}d", fast_r / 1440, slow_r / 1440);
                }
            }
        }
        return format!("~{}", format_duration_mins_compact(fast_r));
    }
    let mid_r = round_eta_minutes(mid_m).min(max_m).max(1);
    format!("~{}", format_duration_mins_compact(mid_r))
}

pub(crate) fn format_eta_zh_phrase(
    fast_m: u64,
    mid_m: u64,
    slow_m: Option<u64>,
    reset_secs: Option<u64>,
) -> String {
    let reset_mins = reset_secs.map(|s| (s / 60).max(1)).unwrap_or(u64::MAX);
    if mid_m == 0 || reset_mins <= 1 {
        return "即将用完".to_string();
    }
    let max_m = reset_mins.saturating_sub(1).max(1);
    let slow_eff = slow_m.unwrap_or(reset_mins);
    let is_wide = (slow_eff.saturating_sub(fast_m)) as f64 / (mid_m as f64) > 0.25;
    if is_wide {
        let fast_r = round_eta_minutes(fast_m).max(5).min(max_m).max(1);
        let slow_r_opt = slow_m.map(round_eta_minutes).filter(|&sr| sr < reset_mins);
        match slow_r_opt {
            None => {
                if let Some(fh) = format_hours_half(fast_r) {
                    format!("约 {fh} 小时后到重置前之间用完")
                } else {
                    format!("约 {}后到重置前之间用完", format_minutes_zh(fast_r))
                }
            }
            Some(slow_r) if slow_r <= fast_r => {
                format!("约 {}后用完", format_minutes_zh(fast_r))
            }
            Some(slow_r) => {
                if fast_r < 60 && slow_r < 60 {
                    format!("约 {fast_r}–{slow_r} 分钟后用完")
                } else if let (Some(fh), Some(sh)) =
                    (format_hours_half(fast_r), format_hours_half(slow_r))
                {
                    format!("约 {fh}–{sh} 小时后用完")
                } else if fast_r >= 48 * 60 && slow_r >= 48 * 60 && fast_r.is_multiple_of(1440) && slow_r.is_multiple_of(1440) {
                    format!("约 {}–{} 天后用完", fast_r / 1440, slow_r / 1440)
                } else {
                    format!(
                        "约 {}–{}后用完",
                        format_minutes_zh(fast_r),
                        format_minutes_zh(slow_r)
                    )
                }
            }
        }
    } else {
        let mid_r = round_eta_minutes(mid_m).min(max_m).max(1);
        format!("约 {}后用完", format_minutes_zh(mid_r))
    }
}

fn pace_prefix(est: &QuotaWindowEstimate) -> String {
    let base = match est.basis.as_str() {
        "30m" => "按近 30 分钟额度变化",
        "1h" => "按近 1 小时额度变化",
        "24h" => "按近 24 小时额度变化",
        "window" => "按本周期额度变化",
        "passive" => "已触发额度耗尽",
        _ => "按当前额度变化",
    };
    if est.running_count > 0 && est.basis != "passive" {
        format!("{base}（在跑 {}）", est.running_count)
    } else {
        base.to_string()
    }
}

pub(crate) fn evaluate_window_outcome(
    acct: &AgyAccountItem,
    window_key: &str,
    est: &QuotaWindowEstimate,
) -> Option<WindowEstimateOutcome> {
    match est.status {
        QuotaEtaStatus::Insufficient => Some(WindowEstimateOutcome::Insufficient),
        QuotaEtaStatus::Idle => Some(WindowEstimateOutcome::Idle),
        QuotaEtaStatus::Safe => Some(WindowEstimateOutcome::WontRunOut),
        QuotaEtaStatus::Depletes => {
            let mid_m = est.mid_minutes?;
            let fast_m = est.fast_minutes.unwrap_or(mid_m).min(mid_m);
            let reset_secs = est
                .reset_in_seconds
                .filter(|&s| s > 0)
                .or_else(|| find_reset_seconds(acct, window_key, est.pool.as_deref()));
            if let Some(rs) = reset_secs {
                if mid_m.saturating_mul(60) >= rs {
                    return Some(WindowEstimateOutcome::WontRunOut);
                }
            }
            Some(WindowEstimateOutcome::RunsOutIn {
                fast_m,
                mid_m,
                slow_m: est.slow_minutes,
                reset_secs,
                alert: est.alert,
            })
        }
    }
}

fn format_single_window_conclusion(
    est: &QuotaWindowEstimate,
    outcome: WindowEstimateOutcome,
    win_label: &str,
    multi_pool: bool,
) -> (String, bool) {
    let subject = if multi_pool {
        match est.pool.as_deref() {
            Some(p) if !p.is_empty() => format!("{} {win_label}", short_pool_name(p)),
            _ => win_label.to_string(),
        }
    } else {
        win_label.to_string()
    };
    match outcome {
        WindowEstimateOutcome::Insufficient => {
            let text = match est.reason.as_str() {
                "too_early" => {
                    let elapsed = est
                        .elapsed_minutes
                        .map(format_minutes_zh)
                        .unwrap_or_else(|| "不久".to_string());
                    if let Some(pct_x100) = est.remaining_pct_x100 {
                        format!(
                            "{subject}刚重置 {elapsed}（剩 {}），数据不足暂不外推",
                            format_pct_clean(pct_x100)
                        )
                    } else {
                        format!("{subject}刚重置 {elapsed}，数据不足暂不外推")
                    }
                }
                "not_started" => format!("{subject}额度尚未使用（剩 100%），暂不外推"),
                "stale" => format!("{subject}额度缓存已过期，暂不外推"),
                "reset_passed" => format!("{subject}额度已过重置时间，待下次刷新"),
                _ => format!("{subject}额度数据不足，暂不外推"),
            };
            (text, false)
        }
        WindowEstimateOutcome::Idle => (format!("当前无在跑任务，{subject}额度保持不变"), false),
        WindowEstimateOutcome::WontRunOut => {
            let pace = pace_prefix(est);
            (format!("{pace}，{subject}额度在重置前用不完"), false)
        }
        WindowEstimateOutcome::RunsOutIn {
            fast_m,
            mid_m,
            slow_m,
            reset_secs,
            alert,
        } => {
            let pace = pace_prefix(est);
            let eta = format_eta_zh_phrase(fast_m, mid_m, slow_m, reset_secs);
            let reset_tail = reset_secs
                .filter(|&s| s > 0)
                .map(|s| format!("（{}）", format_reset_countdown_zh(Some(s))))
                .unwrap_or_default();
            (format!("{pace}，{subject}额度{eta}{reset_tail}"), alert)
        }
    }
}

/// Build plain-language depletion conclusion line(s) for an account.
/// Uses `/usage` same-cycle slope estimates only (no local token calibration).
/// Returns `(text, is_warning)` where `is_warning` is true when an active alert triggers.
pub(crate) fn format_quota_estimate_lines(
    acct: &AgyAccountItem,
    single_sentence: bool,
) -> Vec<(String, bool)> {
    let Some(est) = &acct.quota_estimate else {
        return Vec::new();
    };
    let multi_pool = account_has_multiple_pools(acct);
    let fh = est
        .five_hour
        .as_ref()
        .and_then(|e| evaluate_window_outcome(acct, "fiveHour", e).map(|o| (e, o)));
    let wk = est
        .weekly
        .as_ref()
        .and_then(|e| evaluate_window_outcome(acct, "weekly", e).map(|o| (e, o)));

    match (fh, wk) {
        (Some((_, WindowEstimateOutcome::Idle)), Some((_, WindowEstimateOutcome::Idle))) => {
            vec![("当前无在跑任务，5 小时与本周额度保持不变".to_string(), false)]
        }
        (
            Some((fe, WindowEstimateOutcome::WontRunOut)),
            Some((we, WindowEstimateOutcome::WontRunOut)),
        ) => {
            if fe.basis == we.basis && fe.running_count == we.running_count || single_sentence {
                let pace = pace_prefix(fe);
                vec![(format!("{pace}，5 小时与本周额度在重置前用不完"), false)]
            } else {
                vec![
                    format_single_window_conclusion(fe, WindowEstimateOutcome::WontRunOut, "5 小时", multi_pool),
                    format_single_window_conclusion(we, WindowEstimateOutcome::WontRunOut, "本周", multi_pool),
                ]
            }
        }
        (
            Some((fe, fo @ WindowEstimateOutcome::RunsOutIn { alert: fa, mid_m: fm, .. })),
            Some((we, wo @ WindowEstimateOutcome::RunsOutIn { alert: wa, mid_m: wm, .. })),
        ) => {
            let line_fh = format_single_window_conclusion(fe, fo, "5 小时", multi_pool);
            let line_wk = format_single_window_conclusion(we, wo, "本周", multi_pool);
            if single_sentence {
                if (fa && !wa) || (fa == wa && fm <= wm) {
                    vec![line_fh]
                } else {
                    vec![line_wk]
                }
            } else {
                vec![line_fh, line_wk]
            }
        }
        (Some((fe, fo @ WindowEstimateOutcome::RunsOutIn { .. })), Some((we, wo))) => {
            let line_fh = format_single_window_conclusion(fe, fo, "5 小时", multi_pool);
            if single_sentence {
                vec![line_fh]
            } else {
                vec![
                    line_fh,
                    format_single_window_conclusion(we, wo, "本周", multi_pool),
                ]
            }
        }
        (Some((fe, fo)), Some((we, wo @ WindowEstimateOutcome::RunsOutIn { .. }))) => {
            let line_wk = format_single_window_conclusion(we, wo, "本周", multi_pool);
            if single_sentence {
                vec![line_wk]
            } else {
                vec![
                    format_single_window_conclusion(fe, fo, "5 小时", multi_pool),
                    line_wk,
                ]
            }
        }
        (Some((fe, fo)), Some((we, wo))) => {
            let line_fh = format_single_window_conclusion(fe, fo, "5 小时", multi_pool);
            if single_sentence {
                vec![line_fh]
            } else {
                vec![
                    line_fh,
                    format_single_window_conclusion(we, wo, "本周", multi_pool),
                ]
            }
        }
        (Some((fe, fo)), None) => {
            vec![format_single_window_conclusion(fe, fo, "5 小时", multi_pool)]
        }
        (None, Some((we, wo))) => {
            vec![format_single_window_conclusion(we, wo, "本周", multi_pool)]
        }
        (None, None) => Vec::new(),
    }
}

pub(crate) fn format_sparkline_axis(axis_w: usize) -> String {
    let left = "24 小时前";
    let mid = "12 小时前";
    let right = "现在";
    let lw = display_width(left);
    let mw = display_width(mid);
    let rw = display_width(right);
    if axis_w >= lw + mw + rw + 6 {
        let gap1 = (axis_w / 2).saturating_sub(lw + mw / 2);
        let gap2 = axis_w.saturating_sub(lw + gap1 + mw + rw);
        format!("{left}{}{mid}{}{right}", " ".repeat(gap1), " ".repeat(gap2))
    } else {
        "24 小时前 .. 现在".to_string()
    }
}

pub(crate) fn inline_spark_text(values: &[u64], buckets: usize) -> String {
    if values.is_empty() || buckets == 0 {
        return "-".to_string();
    }
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let step = (values.len() / buckets).max(1);
    let mut sampled = Vec::with_capacity(buckets);
    for chunk in values.chunks(step) {
        sampled.push(chunk.iter().copied().sum::<u64>());
    }
    let max_v = sampled.iter().copied().max().unwrap_or(0);
    if max_v == 0 {
        return "▁".repeat(sampled.len());
    }
    sampled
        .into_iter()
        .map(|v| {
            let idx = ((v as f64 / max_v as f64) * 7.0).round() as usize;
            BLOCKS[idx.min(7)]
        })
        .collect()
}

pub(crate) fn render_quota_bar_spans(ratio: f64, bar_w: usize, color: Color) -> Vec<Span<'static>> {
    if bar_w == 0 {
        return Vec::new();
    }
    const PARTIALS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (ratio.clamp(0.0, 1.0) * (bar_w as f64 * 8.0)).round() as usize;
    let full = (eighths / 8).min(bar_w);
    let rem = if full < bar_w { eighths % 8 } else { 0 };
    let empty = bar_w.saturating_sub(full + usize::from(rem > 0));

    let fill_style = Style::default().fg(color);
    let mut filled = "█".repeat(full);
    if rem > 0 {
        filled.push(PARTIALS[rem]);
    }
    let mut spans = Vec::with_capacity(2);
    if !filled.is_empty() {
        spans.push(Span::styled(filled, fill_style));
    }
    if empty > 0 {
        spans.push(Span::styled("░".repeat(empty), muted()));
    }
    spans
}

pub(crate) fn render_quota_gauge_row(frame: &mut Frame, area: Rect, label: &str, entry: &QuotaPoolEntry) {
    if area.width < 16 || area.height == 0 {
        return;
    }
    let total_w = area.width as usize;
    let label_w: usize = if total_w >= 56 {
        22
    } else if total_w >= 48 {
        21
    } else {
        16
    };
    let avail = total_w.saturating_sub(label_w);
    let ratio = (entry.remaining_pct_x100 as f64 / 10_000.0).clamp(0.0, 1.0);
    let pct_txt = format!("剩余 {}", format_pct_clean(entry.remaining_pct_x100));
    let reset_txt = format_reset_countdown_zh(entry.reset_in_seconds);
    let gauge_lbl = if reset_txt.is_empty() {
        pct_txt
    } else {
        format!("{pct_txt} · {reset_txt}")
    };

    let text_w = display_width(&gauge_lbl);
    let max_bar_w = avail.saturating_sub(text_w + 1);
    // Keep bars aligned across rows in the same panel when there is room for typical text (~32 cols).
    let preferred_bar_w = if avail >= 37 {
        avail.saturating_sub(33).clamp(4, 16)
    } else {
        max_bar_w.min(12)
    };
    let bar_w = preferred_bar_w.min(max_bar_w);

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(5);
    let label_str = pad_right(label, label_w);
    let needs_sep = !label_str.ends_with(' ');
    spans.push(Span::styled(label_str, primary()));
    if bar_w > 0 {
        if needs_sep {
            spans.push(Span::raw(" "));
        }
        spans.extend(render_quota_bar_spans(
            ratio,
            bar_w,
            quota_bar_color(entry.remaining_pct_x100),
        ));
        spans.push(Span::raw(" "));
        let sep_w = usize::from(needs_sep);
        let text_budget = avail.saturating_sub(bar_w + 1 + sep_w);
        spans.push(Span::styled(truncate(&gauge_lbl, text_budget), bold_primary()));
    } else {
        if needs_sep {
            spans.push(Span::raw(" "));
        }
        let text_budget = avail.saturating_sub(usize::from(needs_sep));
        spans.push(Span::styled(
            truncate(&gauge_lbl, text_budget),
            Style::default().fg(quota_bar_color(entry.remaining_pct_x100)),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(crate) fn build_horiz_bar(ratio: f64, width: usize) -> (String, String) {
    if width == 0 {
        return (String::new(), String::new());
    }
    let clamped = ratio.clamp(0.0, 1.0);
    let eighths = (clamped * (width as f64) * 8.0).round() as usize;
    let full = (eighths / 8).min(width);
    let rem = if full < width { eighths % 8 } else { 0 };
    let partial = match rem {
        1 => "▏",
        2 => "▎",
        3 => "▍",
        4 => "▌",
        5 => "▋",
        6 => "▊",
        7 => "▉",
        _ => "",
    };
    let mut filled = "█".repeat(full);
    if !partial.is_empty() {
        filled.push_str(partial);
    }
    let empty_n = width.saturating_sub(full + usize::from(!partial.is_empty()));
    let empty = "░".repeat(empty_n);
    (filled, empty)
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

#[allow(dead_code)]
pub(crate) fn format_usage_window_line(label: &str, w: &AccountUsageWindow, include_total: bool) -> String {
    let mut text = if w.total == 0 {
        format!("{label}: 0")
    } else if include_total {
        format!(
            "{label}: {}（输入 {} / 输出 {} / 缓存 {} · 作者 {} / 审查 {}）",
            format_tokens_short(w.total),
            format_tokens_short(w.input),
            format_tokens_short(w.output),
            format_tokens_short(w.cache_read),
            format_tokens_short(w.author_total),
            format_tokens_short(w.reviewer_total),
        )
    } else {
        // Totals for 5h/7d are already displayed in the Accounts list columns; show breakdown only.
        format!(
            "{label}: 输入 {} / 输出 {} / 缓存 {} · 作者 {} / 审查 {}",
            format_tokens_short(w.input),
            format_tokens_short(w.output),
            format_tokens_short(w.cache_read),
            format_tokens_short(w.author_total),
            format_tokens_short(w.reviewer_total),
        )
    };
    if w.uncounted_running > 0 {
        text.push_str(&format!(" · 运行中未计 {}", w.uncounted_running));
    }
    text
}

pub(crate) fn format_iso_compact(iso: &str, today_ymd: &str) -> String {
    let t = iso.trim();
    if t.is_empty() {
        return "-".to_string();
    }
    if let Some(loc) = format_iso_local_short(t, today_ymd) {
        return loc;
    }
    if t.len() >= 16 && t.as_bytes()[10] == b'T' {
        return format!("{} {}", &t[5..10], &t[11..16]);
    }
    truncate(t, 16)
}

pub(crate) fn format_running_agy_proc(p: &RunningAgyProc) -> String {
    let name = p
        .run_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| p.run.as_deref().filter(|s| !s.is_empty()).map(strip_run_id_timestamp));
    let repo_prefix = p
        .repo
        .as_deref()
        .map(App::repo_lane_key)
        .filter(|s| !s.is_empty())
        .map(|r| format!("[{r}] "))
        .unwrap_or_default();
    if let Some(n) = name {
        let role_tag = match (p.role.as_deref(), p.round.as_deref()) {
            (Some("reviewer"), Some(rd)) if !rd.is_empty() => format!("（审稿 {rd}）"),
            (Some("reviewer") | Some("review"), _) => "（审稿）".to_string(),
            (Some("scout"), _) => "（侦察）".to_string(),
            (Some("author"), _) => {
                if p.tier.as_deref() == Some("review") {
                    "（审稿）".to_string()
                } else if p.tier.as_deref() == Some("scout")
                    || p.mode.as_deref() == Some("read-only")
                {
                    "（侦察）".to_string()
                } else {
                    "（作者）".to_string()
                }
            }
            _ => String::new(),
        };
        return format!("{} · {repo_prefix}{n}{role_tag}", p.pid);
    }
    // Non-delegate agy process: extract agent name (e.g. `--agent aia-lead`) or short tag, never dump cmdline.
    let tokens: Vec<&str> = p.cmdline.split_whitespace().collect();
    for (i, tok) in tokens.iter().enumerate() {
        if *tok == "--agent" {
            if let Some(name) = tokens.get(i + 1).filter(|s| !s.is_empty()) {
                return format!("{} · {name}", p.pid);
            }
        } else if let Some(name) = tok.strip_prefix("--agent=") {
            if !name.is_empty() {
                return format!("{} · {name}", p.pid);
            }
        }
    }
    if tokens.windows(2).any(|w| w[0] == "-p" && w[1] == "/usage") {
        return format!("{} · agy /usage", p.pid);
    }
    format!("{} · agy", p.pid)
}


#[allow(clippy::too_many_arguments)]
fn render_account_switch_modal(
    frame: &mut Frame,
    area: Rect,
    target_id: &str,
    target_email: &str,
    current_active: Option<&str>,
    current_host: &str,
    is_already_active: bool,
    running_count: usize,
) {
    let w = area.width.saturating_sub(6).clamp(44, 78);
    let iw = w.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = Vec::new();
    let target_desc = if target_id == "auto" {
        "auto（多号并发负载均衡）".to_string()
    } else if target_email.is_empty() {
        format!("固定 {target_id}")
    } else {
        format!("固定 {target_id} ({target_email})")
    };
    let cur_delegate = match current_active {
        Some("auto") => "auto".to_string(),
        Some(id) if !id.is_empty() => format!("固定 {id}"),
        _ => "无".to_string(),
    };
    lines.push(Line::from(vec![
        Span::styled("目标委派: ", muted()),
        Span::styled(truncate(&target_desc, iw.saturating_sub(10)), bold_primary()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("当前委派: ", muted()),
        Span::styled(cur_delegate, primary()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("当前主控: ", muted()),
        Span::styled(
            truncate(&format!("{current_host}（~/.gemini，本次不改动）"), iw.saturating_sub(10)),
            Style::default().fg(STATUS_QUEUED),
        ),
    ]));
    lines.push(Line::raw(""));

    let note = if target_id == "auto" {
        if is_already_active {
            format!("仅修改委派选号（不影响当前主控登录 {current_host}）：当前已处于 auto 多号并发负载均衡。")
        } else {
            format!("仅修改委派选号（不影响当前主控登录 {current_host}）：确认后后台委派切换为 auto 多号并发负载均衡。")
        }
    } else if is_already_active {
        format!("仅修改委派选号（不影响当前主控登录 {current_host}）：当前委派已固定在该账号。")
    } else {
        format!("仅修改委派选号（不影响当前主控登录 {current_host}）：确认后后台新派任务将固定使用 {target_id}。")
    };
    for l in wrap_text(&note, iw) {
        lines.push(Line::from(Span::styled(l, primary())));
    }
    if running_count > 0 {
        lines.push(Line::raw(""));
        let note_running = format!(
            "当前有 {running_count} 个在跑 agy 进程：在跑的进程与已开始的会话继续用原账号，新 run 用新委派选号。"
        );
        for l in wrap_text(&note_running, iw) {
            lines.push(Line::from(Span::styled(
                l,
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            )));
        }
    }

    let h = ((lines.len() + 2) as u16).min(area.height.saturating_sub(2));
    let modal = centered_rect(area, w, h);
    frame.render_widget(Clear, modal);

    let title_style = Style::default()
        .fg(STATUS_PENDING)
        .add_modifier(Modifier::BOLD);
    let block = rounded_block(
        Line::from(Span::styled(" 确认切换委派账号（不影响主控） ", title_style)),
        true,
    )
    .title_bottom(Line::from(Span::styled(
        " Enter/y 确认切换 · Esc/n 取消 ",
        muted(),
    )));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    frame.render_widget(Paragraph::new(lines), inner);
}

#[allow(clippy::too_many_arguments)]
fn render_host_login_switch_modal(
    frame: &mut Frame,
    area: Rect,
    target_id: &str,
    target_email: &str,
    bare_running_count: usize,
    current_host: &str,
    force_suggested: bool,
    delegate_desc: &str,
) {
    let w = area.width.saturating_sub(6).clamp(46, 84);
    let iw = w.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = Vec::new();
    let target_desc = if target_email.is_empty() {
        target_id.to_string()
    } else {
        format!("{target_id} ({target_email})")
    };
    let scope_note = format!(
        "仅切换本机交互式 agy 主控账号（~/.gemini），不改动委派池（当前委派：{delegate_desc}）"
    );
    for l in wrap_text(&scope_note, iw) {
        lines.push(Line::from(Span::styled(l, primary())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::styled("当前主控: ", muted()),
        Span::styled(truncate(current_host, iw.saturating_sub(10)), primary()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("目标主控: ", muted()),
        Span::styled(
            truncate(&target_desc, iw.saturating_sub(10)),
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::raw(""));

    let bottom_hint = if bare_running_count > 0 {
        let head = format!("当前有 {bare_running_count} 个本机主控 agy 进程在跑：");
        for l in wrap_text(&head, iw) {
            lines.push(Line::from(Span::styled(
                l,
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        let rec_style = Style::default()
            .fg(STATUS_RUNNING)
            .add_modifier(Modifier::BOLD);
        for seg in [
            "• Enter / y（推荐，安全）：写入待切换预约，当前主控不受影响，".to_string(),
            format!("  下次启动 agy 自动切换至 {target_id}；"),
        ] {
            for l in wrap_text(&seg, iw) {
                lines.push(Line::from(Span::styled(l, rec_style)));
            }
        }
        for seg in [
            "• f（强制 --force）：立即写入 ~/.gemini",
            "  （正在跑的裸 agy 刷新令牌时可能写回原号）。",
        ] {
            for l in wrap_text(seg, iw) {
                lines.push(Line::from(Span::styled(
                    l,
                    Style::default().fg(STATUS_PENDING),
                )));
            }
        }
        " Enter/y 预约下次启动生效 · f 立即强制切换(--force) · Esc/n 取消 "
    } else if force_suggested {
        let warn = "⚠ 当前 ~/.gemini 凭据未纳入号池，普通切换会被拒绝以防覆盖；请先导入槽位，或按 f 强制切换（--force）。";
        for l in wrap_text(warn, iw) {
            lines.push(Line::from(Span::styled(
                l,
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        " Enter/y 立即切换 · f 强制(--force) · Esc/n 取消 "
    } else {
        let ok_note = "确认后先将原主控凭据存回对应槽位，再将目标账号写入 ~/.gemini。";
        for l in wrap_text(ok_note, iw) {
            lines.push(Line::from(Span::styled(l, muted())));
        }
        " Enter/y 立即切换 · Esc/n 取消 "
    };

    let h = ((lines.len() + 2) as u16).min(area.height.saturating_sub(2));
    let modal = centered_rect(area, w, h);
    frame.render_widget(Clear, modal);

    let title_style = Style::default()
        .fg(STATUS_QUEUED)
        .add_modifier(Modifier::BOLD);
    let block = rounded_block(
        Line::from(Span::styled(" 确认切换主控登录（~/.gemini） ", title_style)),
        true,
    )
    .title_bottom(Line::from(Span::styled(bottom_hint, muted())));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    frame.render_widget(Paragraph::new(lines), inner);
}

#[allow(clippy::too_many_arguments)]
fn render_colab_stop_modal(
    frame: &mut Frame,
    area: Rect,
    session_name: Option<&str>,
    gpu: &str,
    rate_per_hr_x100: u64,
    balance_x100: Option<i64>,
    active_assignments: usize,
    run_name: Option<&str>,
    step: Option<u64>,
    idle_reason: Option<&str>,
) {
    let w = area.width.saturating_sub(6).clamp(44, 78);
    let extra_rows = usize::from(run_name.is_some() || step.is_some())
        + usize::from(idle_reason.is_some());
    let h = ((10 + extra_rows) as u16).min(area.height.saturating_sub(2));
    let modal = centered_rect(area, w, h);
    frame.render_widget(Clear, modal);

    let title_style = Style::default()
        .fg(if idle_reason.is_some() {
            STATUS_FAILED
        } else {
            STATUS_PENDING
        })
        .add_modifier(Modifier::BOLD);
    let block = rounded_block(
        Line::from(Span::styled(" 确认停止 Colab 运行时 ", title_style)),
        true,
    )
    .title_bottom(Line::from(Span::styled(
        " Enter/y 确认停机 · Esc/n 取消 ",
        muted(),
    )));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    let iw = inner.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    let cmd_text = match session_name {
        Some(name) if !name.trim().is_empty() && name != "?" => format!("colab stop -s {name}"),
        _ => "colab stop".to_string(),
    };
    lines.push(Line::from(vec![
        Span::styled("执行命令: ", muted()),
        Span::styled(truncate(&cmd_text, iw.saturating_sub(10)), bold_primary()),
    ]));

    let bal_str = balance_x100
        .map(format_balance_2dp)
        .unwrap_or_else(|| "--".to_string());
    let rate_str = format_rate_1dp(rate_per_hr_x100);
    let multi_note = if active_assignments > 1 {
        format!("（共 {active_assignments} 个活跃分配）")
    } else {
        String::new()
    };
    lines.push(Line::from(vec![
        Span::styled("算力状态: ", muted()),
        Span::styled(
            truncate(
                &format!("{gpu} · {rate_str} CU/h · 余额 {bal_str} CU{multi_note}"),
                iw.saturating_sub(10),
            ),
            primary(),
        ),
    ]));

    if run_name.is_some() || step.is_some() {
        let task_desc = match (run_name, step) {
            (Some(rn), Some(st)) => format!("{rn} step {st}"),
            (Some(rn), None) => rn.to_string(),
            (None, Some(st)) => format!("step {st}"),
            (None, None) => String::new(),
        };
        lines.push(Line::from(vec![
            Span::styled("关联任务: ", muted()),
            Span::styled(truncate(&task_desc, iw.saturating_sub(10)), primary()),
        ]));
    }

    if let Some(reason) = idle_reason {
        lines.push(Line::from(vec![
            Span::styled(
                "空转告警: ",
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate(reason, iw.saturating_sub(10)),
                Style::default().fg(STATUS_FAILED),
            ),
        ]));
    }

    lines.push(Line::raw(""));
    for l in wrap_text(
        "确认后将在后台执行停机并释放远端 Colab 运行时；未保存训练进度将丢失，停机后会自动刷新状态。",
        iw,
    ) {
        lines.push(Line::from(Span::styled(l, primary())));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(crate) fn colab_card_needed_height(colab: &ColabState) -> usize {
    let mut rows = 1usize; // summary line
    if !colab.auth_failed_accounts.is_empty() {
        rows += 1;
    }
    if colab.idle_alert.is_some() {
        rows += 1;
    }
    if colab.accounts.len() > 1 {
        rows += colab.accounts.len().min(6);
    }
    if colab.active_assignments == 0 {
        rows += 1; // idle hint
    } else if colab.sessions.is_empty() {
        rows += 1; // orphan notice
    } else {
        rows += colab.sessions.len().min(3) * 2;
    }
    if colab.last_error.is_some() {
        rows += 1;
    }
    let max_h = if colab.is_multi_account() { 15 } else { 11 };
    (rows + 2).clamp(4, max_h)
}

pub(crate) fn build_colab_detail_lines(
    app: &App,
    colab: &ColabState,
    inner_w: usize,
    now_epoch: i64,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let bal_str = colab
        .balance_x100
        .map(format_balance_2dp)
        .unwrap_or_else(|| "--".to_string());
    let rate_str = format_rate_2dp(colab.rate_per_hr_x100);
    let upd_str = if app.colab_stopping {
        "停机中…".to_string()
    } else if app.colab_refreshing {
        "刷新中…".to_string()
    } else if colab.stale {
        "缓存旧".to_string()
    } else if let Some(ep) = colab.updated_at_epoch {
        format!("{}前", format_duration_short((now_epoch - ep).max(0)))
    } else {
        "-".to_string()
    };

    let summary_txt = if colab.is_multi_account() {
        let cap = colab
            .effective_capacity()
            .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
        if inner_w < 44 {
            let bal_1dp = colab
                .balance_x100
                .map(format_balance_1dp)
                .unwrap_or_else(|| "--".to_string());
            let rate_1dp = format_rate_1dp(colab.rate_per_hr_x100);
            format!(
                "并发 {}/{cap} · 余 {bal_1dp} CU · {rate_1dp}/h",
                colab.active_assignments
            )
        } else {
            format!(
                "并发 {}/{cap} · 总余额 {bal_str} CU · 速率 {rate_str} CU/h · {upd_str}",
                colab.active_assignments
            )
        }
    } else if inner_w < 44 {
        let bal_1dp = colab
            .balance_x100
            .map(format_balance_1dp)
            .unwrap_or_else(|| "--".to_string());
        let rate_1dp = format_rate_1dp(colab.rate_per_hr_x100);
        if colab.active_assignments > 0 {
            format!("余 {bal_1dp} CU · {rate_1dp}/h · 活跃 {}", colab.active_assignments)
        } else {
            format!("余额 {bal_1dp} CU · {rate_1dp}/h · {upd_str}")
        }
    } else {
        format!(
            "余额 {bal_str} CU · 速率 {rate_str} CU/h · 活跃 {} · {upd_str}",
            colab.active_assignments
        )
    };
    let summary_style = if colab.idle_alert.is_some() || !colab.auth_failed_accounts.is_empty() {
        Style::default()
            .fg(STATUS_FAILED)
            .add_modifier(Modifier::BOLD)
    } else if colab.active_assignments > 0 {
        Style::default()
            .fg(STATUS_RUNNING)
            .add_modifier(Modifier::BOLD)
    } else {
        primary()
    };
    lines.push(Line::from(Span::styled(
        truncate(&summary_txt, inner_w),
        summary_style,
    )));

    if !colab.auth_failed_accounts.is_empty() {
        let cmds: Vec<String> = colab
            .auth_failed_accounts
            .iter()
            .map(|id| format!("delegate colab login {id}"))
            .collect();
        let warn_txt = format!(
            "⚠ 登录已失效（{}）· 运行 {}",
            colab.auth_failed_accounts.join("、"),
            cmds.join(" / ")
        );
        lines.push(Line::from(Span::styled(
            truncate(&warn_txt, inner_w),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        )));
    }

    if let Some(ref alert) = colab.idle_alert {
        let reason = format_idle_reason_detail(alert);
        let warn_txt = format!("⚠ 空转告警: {reason} · 按 X 停机");
        lines.push(Line::from(Span::styled(
            truncate(&warn_txt, inner_w),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        )));
    }

    if colab.accounts.len() > 1 {
        for acc in colab.accounts.iter().take(6) {
            let max_c = acc.max_concurrent.max(1);
            let acc_bal = if inner_w < 46 {
                format_balance_1dp(acc.balance_x100)
            } else {
                format_balance_2dp(acc.balance_x100)
            };
            let label = acc
                .label
                .as_deref()
                .map(|l| format!("({l})"))
                .unwrap_or_default();
            let (status_tag, row_style) = if acc.auth_failed {
                (
                    format!(" · ⚠ 登录失效 · delegate colab login {}", acc.id),
                    Style::default()
                        .fg(STATUS_FAILED)
                        .add_modifier(Modifier::BOLD),
                )
            } else if acc.active_assignments >= max_c {
                (
                    " 满".to_string(),
                    Style::default().fg(STATUS_PENDING),
                )
            } else if acc.active_assignments > 0 {
                (
                    " 活跃".to_string(),
                    Style::default().fg(STATUS_RUNNING),
                )
            } else {
                (String::new(), primary())
            };
            let row = format!(
                "  {}{label} · {acc_bal} CU · {}/{max_c}{status_tag}",
                acc.id, acc.active_assignments
            );
            lines.push(Line::from(Span::styled(
                truncate(&row, inner_w),
                row_style,
            )));
        }
        if colab.accounts.len() > 6 {
            lines.push(Line::from(Span::styled(
                format!("  … 另有 {} 个账号", colab.accounts.len() - 6),
                muted(),
            )));
        }
    }

    if colab.active_assignments == 0 {
        let idle_hint = if inner_w < 40 {
            "无活跃会话 · r/Q/R 刷新"
        } else {
            "  当前无活跃 GPU 会话 · r/Q/R 立即刷新"
        };
        lines.push(Line::from(Span::styled(
            truncate(idle_hint, inner_w),
            muted(),
        )));
    } else if colab.sessions.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    "  活跃分配 {} 个，无本地会话元数据（疑似手工开卡 · 按 X 停机）",
                    colab.active_assignments
                ),
                inner_w,
            ),
            Style::default().fg(STATUS_PENDING),
        )));
    } else {
        let dead_pid = match colab.idle_alert.as_ref() {
            Some(ColabIdleAlert {
                reason: ColabIdleReason::DeadPid { pid, .. },
                ..
            }) => Some(*pid),
            _ => None,
        };
        for s in colab.sessions.iter().take(3) {
            let name = if s.name.trim().is_empty() {
                "?"
            } else {
                s.name.trim()
            };
            let gpu = if s.gpu.trim().is_empty() {
                "GPU"
            } else {
                s.gpu.trim()
            };
            let mut parts: Vec<String> = vec![format!("[{name}] {gpu}")];
            match (
                s.run_name.as_deref().filter(|r| !r.trim().is_empty()),
                s.step,
            ) {
                (Some(rn), Some(st)) => parts.push(format!("{rn} step {st}")),
                (Some(rn), None) => parts.push(rn.to_string()),
                (None, Some(st)) => parts.push(format!("step {st}")),
                (None, None) => {}
            }
            if s.started_at.is_some() {
                parts.push(format!(
                    "已跑 {}",
                    format_elapsed_since(s.started_at.as_deref(), now_epoch)
                ));
            }
            if let Some(pid) = s.local_pid {
                if dead_pid == Some(pid) {
                    parts.push(format!("PID {pid}(已退)"));
                } else {
                    parts.push(format!("PID {pid}"));
                }
            }
            if !s.status.trim().is_empty() {
                parts.push(s.status.trim().to_string());
            }
            let row_style = if dead_pid.is_some() && dead_pid == s.local_pid {
                Style::default().fg(STATUS_FAILED)
            } else {
                primary()
            };
            lines.push(Line::from(Span::styled(
                truncate(&format!("  {}", parts.join(" · ")), inner_w),
                row_style,
            )));

            let log_rel = format_relative_iso(s.last_log_at.as_deref(), now_epoch);
            let ckpt_rel = format_relative_iso(s.last_ckpt_at.as_deref(), now_epoch);
            let mut sub = format!("    日志 {log_rel} · ckpt {ckpt_rel}");
            if let Some(ref lp) = s.log_path {
                if inner_w > 46 {
                    sub.push_str(&format!(" · {lp}"));
                }
            }
            lines.push(Line::from(Span::styled(truncate(&sub, inner_w), muted())));
        }
        if colab.sessions.len() > 3 {
            lines.push(Line::from(Span::styled(
                format!("  … 另有 {} 个会话", colab.sessions.len() - 3),
                muted(),
            )));
        }
    }

    if let Some(ref err) = colab.last_error {
        lines.push(Line::from(Span::styled(
            truncate(&format!("  ⚠ 上次采样失败: {err}（沿用缓存）"), inner_w),
            Style::default().fg(STATUS_PENDING),
        )));
    }
    lines
}

pub(crate) fn render_colab_detail_card(frame: &mut Frame, app: &App, area: Rect) {
    let Some(ref colab) = app.colab else {
        return;
    };
    let cap_tag = if colab.is_multi_account() {
        let cap = colab
            .effective_capacity()
            .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
        format!(" {}/{cap}", colab.active_assignments)
    } else {
        String::new()
    };
    let (title_txt, title_style, focus_border) = if app.colab_stopping {
        (
            format!(" Colab 算力{cap_tag} · 停机中… "),
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
            true,
        )
    } else if colab.idle_alert.is_some() {
        (
            format!(" Colab 算力{cap_tag} · ⚠ 空转告警 (按 X 停机) "),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
            true,
        )
    } else if !colab.auth_failed_accounts.is_empty() && colab.is_multi_account() {
        (
            format!(" Colab 算力{cap_tag} · ⚠ 登录失效 "),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
            true,
        )
    } else if colab.active_assignments > 0 {
        (
            format!(" Colab 算力{cap_tag} · 运行中 (按 X 停机) "),
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
            false,
        )
    } else if app.colab_refreshing {
        (format!(" Colab 算力{cap_tag} · 刷新中… "), muted(), false)
    } else {
        (format!(" Colab 算力{cap_tag} · 空闲 "), muted(), false)
    };

    let block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_txt, area.width.saturating_sub(2) as usize),
            title_style,
        )),
        focus_border,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let now_epoch = current_utc_epoch();
    let lines = build_colab_detail_lines(app, colab, inner.width as usize, now_epoch);
    let visible: Vec<Line> = lines.into_iter().take(inner.height as usize).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

pub(crate) fn gpu_card_needed_height(gpu: &GpuState) -> usize {
    let mut rows = 1usize; // host/freshness summary header
    rows += gpu.devices.len().clamp(1, 4);
    if gpu.devices.len() > 4 {
        rows += 1;
    }
    if gpu.last_error.is_some() {
        rows += 1;
    }
    (rows + 2).clamp(4, 9)
}

pub(crate) fn compute_resource_panel_needed_height(app: &App, area_width: u16) -> usize {
    match (&app.colab, &app.gpu) {
        (None, None) => 0,
        (Some(colab), None) => colab_card_needed_height(colab),
        (None, Some(gpu)) => gpu_card_needed_height(gpu),
        (Some(colab), Some(gpu)) => {
            if area_width >= 48 {
                colab_card_needed_height(colab).max(gpu_card_needed_height(gpu))
            } else {
                (colab_card_needed_height(colab) + gpu_card_needed_height(gpu)).min(12)
            }
        }
    }
}

fn gpu_freshness_label(app: &App, gpu: &GpuState, now_epoch: i64) -> String {
    if app.gpu_refreshing {
        "刷新中…".to_string()
    } else if gpu.stale {
        "缓存旧".to_string()
    } else if let Some(ep) = gpu.updated_at_epoch {
        format!("{}前", format_duration_short((now_epoch - ep).max(0)))
    } else {
        "-".to_string()
    }
}

pub(crate) fn build_gpu_detail_lines(
    app: &App,
    gpu: &GpuState,
    inner_w: usize,
    now_epoch: i64,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let upd_str = gpu_freshness_label(app, gpu, now_epoch);

    let mut unique_hosts: Vec<&str> = Vec::new();
    for d in &gpu.devices {
        let h = d.host.trim();
        if !h.is_empty() && !unique_hosts.contains(&h) {
            unique_hosts.push(h);
        }
    }
    let single_host = if unique_hosts.len() == 1 {
        Some(unique_hosts[0])
    } else {
        None
    };

    let host_summary = match single_host {
        Some(h) => format!("节点 {h} · {} 卡 · {upd_str}", gpu.devices.len()),
        None if unique_hosts.is_empty() => format!("本机 GPU · {} 卡 · {upd_str}", gpu.devices.len()),
        None => format!("{} 节点 · {} 卡 · {upd_str}", unique_hosts.len(), gpu.devices.len()),
    };
    lines.push(Line::from(Span::styled(
        truncate(&host_summary, inner_w),
        muted(),
    )));

    for dev in gpu.devices.iter().take(4) {
        let metrics = dev.summary_line();
        let row_style = match dev.util_pct {
            Some(u) if u >= 75 => Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
            Some(u) if u >= 15 => Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
            _ if gpu.stale => muted(),
            _ => primary(),
        };
        let row_txt = if single_host.is_none() && !dev.host.trim().is_empty() {
            let with_host = format!("[{}] {metrics}", dev.host.trim());
            if display_width(&with_host) <= inner_w {
                with_host
            } else {
                metrics
            }
        } else {
            metrics
        };
        lines.push(Line::from(Span::styled(
            truncate(&row_txt, inner_w),
            row_style,
        )));
    }
    if gpu.devices.len() > 4 {
        lines.push(Line::from(Span::styled(
            format!("… 另有 {} 张 GPU", gpu.devices.len() - 4),
            muted(),
        )));
    }
    if let Some(ref err) = gpu.last_error {
        lines.push(Line::from(Span::styled(
            truncate(&format!("⚠ 采样失败: {err}"), inner_w),
            Style::default().fg(STATUS_PENDING),
        )));
    }
    lines
}

pub(crate) fn render_gpu_detail_card(frame: &mut Frame, app: &App, area: Rect) {
    let Some(ref gpu) = app.gpu else {
        return;
    };
    let (title_txt, title_style) = if app.gpu_refreshing {
        (" GPU 算力 · 刷新中… ", muted())
    } else if gpu.stale {
        (" GPU 算力 · 缓存旧 ", Style::default().fg(STATUS_PENDING))
    } else if gpu.is_busy() {
        (
            " GPU 算力 · 计算中 ",
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (" GPU 算力 · 空闲 ", Style::default().fg(STATUS_QUEUED))
    };

    let block = rounded_block(
        Line::from(Span::styled(
            truncate(title_txt, area.width.saturating_sub(2) as usize),
            title_style,
        )),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let now_epoch = current_utc_epoch();
    let lines = build_gpu_detail_lines(app, gpu, inner.width as usize, now_epoch);
    let visible: Vec<Line> = lines.into_iter().take(inner.height as usize).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_compact_colab_column_lines(
    app: &App,
    colab: &ColabState,
    col_w: usize,
    now_epoch: i64,
) -> Vec<(String, Style)> {
    let mut out: Vec<(String, Style)> = Vec::new();
    let upd_str = if app.colab_stopping {
        "停机中…".to_string()
    } else if app.colab_refreshing {
        "刷新中…".to_string()
    } else if colab.stale {
        "旧".to_string()
    } else if let Some(ep) = colab.updated_at_epoch {
        format!("{}前", format_duration_short((now_epoch - ep).max(0)))
    } else {
        "-".to_string()
    };

    let (hdr, hdr_style) = if colab.idle_alert.is_some() {
        (
            "Colab ⚠ 空转 (按 X 停)".to_string(),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        )
    } else if colab.is_multi_account() {
        let cap = colab
            .effective_capacity()
            .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
        if colab.active_assignments > 0 {
            (
                format!("Colab ⚡ {}/{cap} · {upd_str}", colab.active_assignments),
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (format!("Colab 0/{cap} · 空闲 · {upd_str}"), muted())
        }
    } else if colab.active_assignments > 0 {
        (
            format!("Colab ⚡ 活跃 {} · {upd_str}", colab.active_assignments),
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (format!("Colab · 空闲 · {upd_str}"), muted())
    };
    out.push((truncate(&hdr, col_w), hdr_style));

    let bal_str = colab
        .balance_x100
        .map(format_balance_1dp)
        .unwrap_or_else(|| "--".to_string());
    let rate_str = format_rate_1dp(colab.rate_per_hr_x100);
    let summary = if colab.is_multi_account() {
        format!("总余 {bal_str} CU · {rate_str}/h")
    } else {
        format!("余 {bal_str} CU · {rate_str}/h")
    };
    out.push((
        truncate(&summary, col_w),
        if colab.active_assignments > 0 {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else {
            primary()
        },
    ));

    if !colab.auth_failed_accounts.is_empty() {
        out.push((
            truncate(
                &format!(
                    "⚠ 登录失效({}) · delegate colab login {}",
                    colab.auth_failed_accounts.join(","),
                    colab.auth_failed_accounts[0]
                ),
                col_w,
            ),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if let Some(ref alert) = colab.idle_alert {
        out.push((
            truncate(&format!("⚠ {} 空转 {}m", alert.gpu, alert.idle_mins), col_w),
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        ));
    } else if colab.accounts.len() > 1 {
        let brief: Vec<String> = colab
            .accounts
            .iter()
            .take(3)
            .map(|a| {
                let flag = if a.auth_failed { "!" } else { "" };
                format!(
                    "{}{flag} {}/{}",
                    a.id,
                    a.active_assignments,
                    a.max_concurrent.max(1)
                )
            })
            .collect();
        out.push((truncate(&brief.join(" · "), col_w), muted()));
    } else if let Some(s) = colab.sessions.first() {
        let gpu = if s.gpu.trim().is_empty() {
            "GPU"
        } else {
            s.gpu.trim()
        };
        let extra = match (s.run_name.as_deref().filter(|r| !r.is_empty()), s.step) {
            (Some(rn), Some(st)) => format!("{gpu} · {rn} #{st}"),
            (Some(rn), None) => format!("{gpu} · {rn}"),
            (None, Some(st)) => format!("{gpu} · step {st}"),
            (None, None) => gpu.to_string(),
        };
        out.push((truncate(&extra, col_w), primary()));
    }
    out
}

fn render_combined_compute_card(
    frame: &mut Frame,
    app: &App,
    gpu: &GpuState,
    colab: &ColabState,
    area: Rect,
) {
    let (title_txt, title_style, focus_border) = if colab.idle_alert.is_some() {
        (
            " 算力资源 · ⚠ Colab 空转 (按 X 停机) ",
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
            true,
        )
    } else if gpu.is_busy() || colab.active_assignments > 0 {
        (
            " 算力资源 · GPU │ Colab ",
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
            false,
        )
    } else {
        (" 算力资源 · GPU │ Colab ", bold_primary(), false)
    };

    let block = rounded_block(
        Line::from(Span::styled(
            truncate(title_txt, area.width.saturating_sub(2) as usize),
            title_style,
        )),
        focus_border,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height == 0 {
        return;
    }

    let now_epoch = current_utc_epoch();
    let iw = inner.width as usize;
    // Left half = GPU (`5090 · 42% · 12/32G · 180W` = 26 cols), spaced divider ` │ ` when room allows, right half = Colab.
    let (left_w, div_str, right_w) = if iw >= 52 {
        let lw = (iw.saturating_sub(3) / 2).max(26);
        let rw = iw.saturating_sub(3 + lw);
        (lw, " │ ", rw)
    } else {
        let lw = iw.saturating_sub(1).div_ceil(2);
        let rw = iw.saturating_sub(1 + lw);
        (lw, "│", rw)
    };

    let mut gpu_cols: Vec<(String, Style)> = Vec::new();
    let upd_str = gpu_freshness_label(app, gpu, now_epoch);
    let first_host = gpu
        .devices
        .first()
        .map(|d| d.host.trim())
        .filter(|h| !h.is_empty());
    let gpu_hdr = match first_host {
        Some(h) if gpu.devices.iter().all(|d| d.host.trim() == h) => {
            format!("GPU · {h} · {upd_str}")
        }
        _ => format!("GPU · {} 卡 · {upd_str}", gpu.devices.len()),
    };
    gpu_cols.push((
        truncate(&gpu_hdr, left_w),
        if gpu.is_busy() {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(STATUS_QUEUED)
        },
    ));
    for dev in gpu.devices.iter().take(3) {
        let st = match dev.util_pct {
            Some(u) if u >= 75 => Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
            Some(u) if u >= 15 => Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD),
            _ if gpu.stale => muted(),
            _ => primary(),
        };
        gpu_cols.push((truncate(&dev.summary_line(), left_w), st));
    }
    if let Some(ref err) = gpu.last_error {
        gpu_cols.push((
            truncate(&format!("⚠ {err}"), left_w),
            Style::default().fg(STATUS_PENDING),
        ));
    }

    let colab_cols = build_compact_colab_column_lines(app, colab, right_w, now_epoch);
    let row_count = gpu_cols
        .len()
        .max(colab_cols.len())
        .min(inner.height as usize);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(row_count);
    for i in 0..row_count {
        let (lt, ls) = gpu_cols
            .get(i)
            .cloned()
            .unwrap_or_else(|| (String::new(), muted()));
        let (rt, rs) = colab_cols
            .get(i)
            .cloned()
            .unwrap_or_else(|| (String::new(), muted()));
        lines.push(Line::from(vec![
            Span::styled(pad_right(&lt, left_w), ls),
            Span::styled(div_str, muted()),
            Span::styled(pad_right(&rt, right_w), rs),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Render optional compute resources (local/remote GPU and/or Colab) side by side when both exist.
/// Silently renders nothing when neither is present (P7).
pub(crate) fn render_compute_resource_panel(frame: &mut Frame, app: &App, area: Rect) {
    match (&app.colab, &app.gpu) {
        (None, None) => {}
        (Some(_), None) => render_colab_detail_card(frame, app, area),
        (None, Some(_)) => render_gpu_detail_card(frame, app, area),
        (Some(colab), Some(gpu)) => {
            if area.width >= 66 {
                let halves = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .split(area);
                render_gpu_detail_card(frame, app, halves[0]);
                render_colab_detail_card(frame, app, halves[1]);
            } else if area.width >= 48 {
                render_combined_compute_card(frame, app, gpu, colab, area);
            } else {
                let h_gpu = gpu_card_needed_height(gpu).min((area.height as usize) / 2).max(3);
                let stacked = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(h_gpu as u16), Constraint::Min(3)])
                    .split(area);
                render_gpu_detail_card(frame, app, stacked[0]);
                render_colab_detail_card(frame, app, stacked[1]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{format_eta_compact, format_eta_zh_phrase, pace_prefix};
    use crate::model::QuotaWindowEstimate;

    #[test]
    fn pace_prefix_and_eta_interval_formatting() {
        let mk = |basis: &str, running: usize| QuotaWindowEstimate {
            basis: basis.to_string(),
            running_count: running,
            ..QuotaWindowEstimate::default()
        };
        assert_eq!(pace_prefix(&mk("30m", 2)), "按近 30 分钟额度变化（在跑 2）");
        assert_eq!(pace_prefix(&mk("1h", 0)), "按近 1 小时额度变化");
        assert_eq!(pace_prefix(&mk("24h", 1)), "按近 24 小时额度变化（在跑 1）");
        assert_eq!(pace_prefix(&mk("window", 0)), "按本周期额度变化");
        assert_eq!(pace_prefix(&mk("passive", 1)), "已触发额度耗尽");
        assert_eq!(pace_prefix(&mk("", 0)), "按当前额度变化");

        assert_eq!(
            format_eta_zh_phrase(60, 75, Some(90), Some(14_400)),
            "约 1–1.5 小时后用完"
        );
        assert_eq!(
            format_eta_zh_phrase(90, 120, None, Some(14_400)),
            "约 1.5 小时后到重置前之间用完"
        );
        assert_eq!(
            format_eta_compact(60, 75, Some(90), Some(14_400)),
            "~1-1.5h"
        );
        // Tiny reset window (< 5m) must never round above resetAt.
        assert_eq!(format_eta_zh_phrase(2, 2, Some(2), Some(240)), "约 3 分钟后用完");
        assert_eq!(format_eta_zh_phrase(2, 2, Some(3), Some(240)), "约 3 分钟后到重置前之间用完");
        assert_eq!(format_eta_compact(2, 2, Some(3), Some(240)), "~3m");
        assert_eq!(format_eta_zh_phrase(1, 1, None, Some(90)), "即将用完");
    }
}
