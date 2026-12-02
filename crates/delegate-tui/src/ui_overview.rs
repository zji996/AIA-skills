#![forbid(unsafe_code)]
//! `1 总览` — Global 5-card dashboard answering the owner's 5 questions on one screen:
//! ① 需要关注 (owner decisions + fresh controller pending + stale fold)
//! ② 正在运行与波次预估 (running/queued runs + wave p50/p75 ETA + dag queue)
//! ③ 工作表推进链 (active work chain tree + timed/deferred footnote)
//! ④ 额度与消耗 (active/backup quota bars + depletion warnings + 24h mini spark + 7d summary)
//! ⑤ 最近交付 (all 7d merged deliveries from history, including cleaned runs, scrollable)
//!
//! Wide (`>= 110`): 53% left (①②③) + 47% right (④⑤) with dynamic height donation.
//! Narrow (`< 110`): single-column scrollable stream in priority order.

use crate::app::{App, OverviewAttentionEntry, OverviewFocus, Overlay, WorkRow};
use crate::model::*;
use crate::ui::{
    bold_primary, format_tokens_short, muted, primary, rounded_block, run_glyph_color,
    short_repo_display, NARROW_BREAKPOINT, STATUS_FAILED, STATUS_PENDING, STATUS_QUEUED,
    STATUS_RUNNING,
};
use crate::ui_compute::{
    build_colab_detail_lines, build_gpu_detail_lines, compute_resource_panel_needed_height,
    render_compute_resource_panel,
};
use crate::ui_quota::{
    build_horiz_bar, evaluate_window_outcome, format_eta_compact, format_quota_updated,
    format_reset_countdown_zh, inline_spark_text, quota_bar_color, render_quota_bar_spans,
    short_pool_name, WindowEstimateOutcome,
};
use crate::ui_work::{format_tree_prefix_wide, merge_work_live_and_eta, work_item_glyph_color};
use crate::width::{display_width, pad_left, pad_right, truncate};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

fn format_disk_bytes_short(bytes: u64) -> String {
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1}T", b / TIB)
    } else if b >= GIB {
        format!("{:.0}G", b / GIB)
    } else if b >= MIB {
        format!("{:.0}M", b / MIB)
    } else {
        format!("{bytes}B")
    }
}

pub(crate) fn format_overview_disk_line(dh: &DiskHealthSnapshot) -> Option<(String, Color)> {
    if !dh.should_display_in_overview() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(ref p) = dh.primary {
        let pct = (p.used_pct_tenths + 5) / 10;
        parts.push(format!(
            "主盘 {pct}%(余{})",
            format_disk_bytes_short(p.avail_bytes)
        ));
    }
    if let Some(ref o) = dh.overflow {
        let pct = (o.used_pct_tenths + 5) / 10;
        parts.push(format!(
            "溢出盘 {pct}%(余{})",
            format_disk_bytes_short(o.avail_bytes)
        ));
    }
    if dh.overflow.is_some() || !dh.overflow_slots.is_empty() {
        parts.push(format!("溢出槽 {}", dh.overflow_slots.len()));
    }
    if let Some(top) = dh.stale_runs.first() {
        let extra = if dh.stale_runs.len() > 1 {
            format!("+{}", dh.stale_runs.len() - 1)
        } else {
            String::new()
        };
        parts.push(format!(
            "⚠占槽>24h: {}({}h/{}){}",
            top.name,
            top.idle_hours,
            format_disk_bytes_short(top.bytes),
            extra
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let color = match dh.level.as_str() {
        "critical" => STATUS_FAILED,
        "high" | "warn" => STATUS_PENDING,
        _ if !dh.stale_runs.is_empty() => STATUS_PENDING,
        _ => Color::DarkGray,
    };
    Some((format!("磁盘: {}", parts.join(" · ")), color))
}

pub(crate) fn render_overview_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.width < NARROW_BREAKPOINT {
        render_overview_narrow(frame, app, area);
        return;
    }

    let disk_strip = app
        .snapshot
        .disk_health
        .as_ref()
        .and_then(format_overview_disk_line);
    let body_area = if let Some((ref txt, color)) = disk_strip {
        if area.height >= 10 {
            let v = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(8), Constraint::Length(1)])
                .split(area);
            let style = if color == Color::DarkGray {
                muted()
            } else {
                Style::default().fg(color).add_modifier(Modifier::BOLD)
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(&format!(" {txt}"), v[1].width as usize),
                    style,
                ))),
                v[1],
            );
            v[0]
        } else {
            area
        }
    } else {
        area
    };

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(53), Constraint::Percentage(47)])
        .split(body_area);

    let h = body_area.height as usize;

    // Gather card contents ahead of layout so heights donate cleanly without blank space.
    let attention_entries = app.overview_attention_entries();
    let running_entries = app.overview_running_entries();
    let dag_pending_count = app
        .snapshot
        .dag_queue
        .iter()
        .filter(|q| {
            matches!(q.status.as_str(), "pending" | "paused") && app.matches_repo_scope(&q.repo)
        })
        .count();
    let work_rows = app.overview_work_chain_rows();
    let deliveries = app.overview_delivery_entries();
    let pulse = app.scoped_pulse();

    // Left column 4-quadrant adaptive layout:
    //   1. 需要关注 (1-line compact green strip when empty; bordered card when blocking items exist)
    //   2. 工作表推进链 (primary top-left card, exact height to rows — zero empty void)
    //   3. 正在运行与波次预估 (exact height to rows)
    //   4. 最近交付 (moved to bottom-left, absorbs remaining height for 6-8+ lines)
    let attn_visual_rows: usize = attention_entries
        .iter()
        .map(|ent| attention_entry_visual_lines(app, ent))
        .sum();
    let need_attn: usize = if attention_entries.is_empty() {
        1
    } else {
        attn_visual_rows + 2
    };
    let has_work_footnote = pulse.work_timed > 0 || pulse.work_deferred > 0;
    let need_work: usize = if work_rows.is_empty() {
        3 + usize::from(has_work_footnote)
    } else {
        work_rows.len() + 2 + usize::from(has_work_footnote)
    };
    let need_run: usize = if running_entries.is_empty() && dag_pending_count == 0 {
        3
    } else {
        1 + running_entries.len() + 1 + 2 // col header + rows + queue note + borders
    };
    let min_deliv: usize = if h >= 22 { 8 } else if h >= 16 { 6 } else { 4 };

    let (h_attn, h_work, h_run, h_deliv) =
        allocate_left_4_heights(h, need_attn, need_work, need_run, min_deliv);

    let left_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(h_attn as u16),
            Constraint::Length(h_work as u16),
            Constraint::Length(h_run as u16),
            Constraint::Min(h_deliv as u16),
        ])
        .split(cols[0]);

    render_attention_card(frame, app, &attention_entries, left_chunks[0]);
    render_work_chains_card(frame, app, &work_rows, left_chunks[1]);
    render_running_card(frame, app, &running_entries, dag_pending_count, left_chunks[2]);
    render_recent_deliveries_card(frame, app, &deliveries, left_chunks[3]);

    // Right column layout: (optional GPU + Colab compute panel) + 额度紧凑卡 + 代码量紧凑卡
    let compute_h = compute_resource_panel_needed_height(app, cols[1].width);
    let right_area = if compute_h > 0 && cols[1].height >= 12 {
        let h_compute = compute_h.min((cols[1].height as usize).saturating_sub(9).max(4));
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(h_compute as u16), Constraint::Min(9)])
            .split(cols[1]);
        render_compute_resource_panel(frame, app, split[0]);
        split[1]
    } else {
        cols[1]
    };

    let right_h = right_area.height as usize;
    let acct_count = app.snapshot.agy_accounts.accounts.len();
    // Active primary account expanded (1 header + 3 pool bars) + 1 folded backup line + divider + 2 7d summary + 2 borders
    let need_quota: usize = if acct_count == 0 {
        7
    } else {
        4 + usize::from(acct_count > 1) + 3 + 2
    };
    let need_lines: usize = if let Some(ref ls) = app.snapshot.line_stats {
        let repo_rows = match ls.total_lines.as_ref() {
            Some(tl) if !tl.by_repo.is_empty() => {
                let visible =
                    select_visible_line_stats_repos(&tl.by_repo, app.repo_scope.as_deref());
                let over_cnt = visible
                    .iter()
                    .filter(|r| r.size_budget.is_some_and(|b| r.gate_code() > b.limit()))
                    .count();
                let has_monoliths = tl.by_repo.iter().any(|r| r.over_2500_count > 0);
                visible.len()
                    + over_cnt
                    + usize::from(tl.by_repo.len() > visible.len())
                    + usize::from(has_monoliths)
            }
            Some(tl) if tl.counts.total > 0 => 1,
            _ => 1,
        };
        repo_rows + 1 + 2 // compact per-repo + exceeded alerts + secondary change line + 2 borders
    } else {
        4 // compact loading/empty card + 2 borders
    };
    let (h_quota, h_lines) = allocate_right_2_heights(right_h, need_quota, need_lines);

    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(h_quota as u16),
            Constraint::Min(h_lines as u16),
        ])
        .split(right_area);

    render_quota_summary_card(frame, app, right_chunks[0]);
    render_line_stats_card(frame, app, right_chunks[1]);
}

fn allocate_right_2_heights(total_h: usize, need_quota: usize, need_lines: usize) -> (usize, usize) {
    if need_quota + need_lines <= total_h {
        return (need_quota, total_h.saturating_sub(need_quota));
    }
    let min_lines = need_lines.min(5).min(total_h / 2);
    let h_quota = need_quota
        .min(total_h.saturating_sub(min_lines).max(4))
        .min(total_h);
    let h_lines = total_h.saturating_sub(h_quota);
    (h_quota, h_lines)
}

/// Dynamic 4-slot height allocation for the left column of `1 总览`:
/// Attention (1-line green strip when empty) -> WorkChains -> Running -> Recent Deliveries.
/// Eliminates empty-box voids by sizing top cards strictly to actual rows and donating surplus to Deliveries.
pub(crate) fn allocate_left_4_heights(
    total_h: usize,
    need_attn: usize,
    need_work: usize,
    need_run: usize,
    min_deliv: usize,
) -> (usize, usize, usize, usize) {
    if need_attn + need_work + need_run + min_deliv <= total_h {
        let h_deliv = total_h.saturating_sub(need_attn + need_work + need_run);
        return (need_attn, need_work, need_run, h_deliv);
    }
    let budget_top = total_h.saturating_sub(min_deliv);
    let mut h_attn = if need_attn <= 1 {
        need_attn.min(budget_top)
    } else {
        need_attn.min((budget_top * 25 / 100).max(4))
    };
    let mut h_work = if need_work <= 4 {
        need_work.min(budget_top.saturating_sub(h_attn))
    } else {
        need_work.min((budget_top * 40 / 100).max(5))
    };
    let mut h_run = if need_run <= 3 {
        need_run.min(budget_top.saturating_sub(h_attn + h_work))
    } else {
        need_run.min((budget_top * 35 / 100).max(5))
    };
    // Trim excess if top 3 exceed budget_top
    while h_attn + h_work + h_run > budget_top {
        if h_work > 4 && h_work >= h_run && h_work >= h_attn {
            h_work -= 1;
        } else if h_run > 4 && h_run >= h_attn {
            h_run -= 1;
        } else if h_attn > 3 {
            h_attn -= 1;
        } else {
            break;
        }
    }
    let h_deliv = total_h.saturating_sub(h_attn + h_work + h_run);
    (h_attn, h_work, h_run, h_deliv)
}

fn attention_entry_visual_lines(app: &App, ent: &OverviewAttentionEntry) -> usize {
    match ent {
        OverviewAttentionEntry::TableAlert {
            table_idx,
            alert_idx,
        } if !app.snapshot.tables[*table_idx].alerts[*alert_idx]
            .next
            .trim()
            .is_empty() =>
        {
            2
        }
        _ => 1,
    }
}

fn render_attention_card(
    frame: &mut Frame,
    app: &mut App,
    entries: &[OverviewAttentionEntry],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Attention && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();

    // Compact 1-line green strip when there are zero blocking attention items.
    if entries.is_empty() && area.height <= 2 {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let w = area.width as usize;
        let ok_msg = "✓ 需要关注：等你 0 · 待主控 0（当前无阻塞）";
        let line = if focused {
            Line::from(vec![
                Span::styled(
                    "▎",
                    Style::default()
                        .fg(STATUS_RUNNING)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    truncate(ok_msg, w.saturating_sub(2)),
                    Style::default()
                        .fg(STATUS_RUNNING)
                        .add_modifier(Modifier::BOLD),
                ),
            ])
        } else {
            Line::from(Span::styled(
                truncate(&format!(" {ok_msg}"), w),
                Style::default().fg(STATUS_RUNNING),
            ))
        };
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let table_alert_count = entries
        .iter()
        .filter(|e| matches!(e, OverviewAttentionEntry::TableAlert { .. }))
        .count();
    let title_str = if table_alert_count > 0 {
        format!(
            " 需要关注 (等你 {} · 待主控 {} · 外挂表 {}) ",
            pulse.owner_open, pulse.controller_pending, table_alert_count
        )
    } else {
        format!(
            " 需要关注 (等你 {} · 待主控 {}) ",
            pulse.owner_open, pulse.controller_pending
        )
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    if entries.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            let ok_msg = " ✓ 所有者待拍板 0 · 待主控 0（当前无阻塞）";
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(ok_msg, inner_w),
                    Style::default().fg(STATUS_RUNNING),
                ))),
                inner,
            );
        }
        return;
    }

    if app.overview_attention_sel >= entries.len() {
        app.overview_attention_sel = entries.len().saturating_sub(1);
    }
    let sel = app.overview_attention_sel;
    let heights: Vec<usize> = entries
        .iter()
        .map(|ent| attention_entry_visual_lines(app, ent))
        .collect();
    let total_visual_lines: usize = heights.iter().sum();

    if sel < app.overview_attention_scroll {
        app.overview_attention_scroll = sel;
    } else if inner_h > 0 {
        while app.overview_attention_scroll < sel {
            let span: usize = heights[app.overview_attention_scroll..=sel].iter().sum();
            if span <= inner_h {
                break;
            }
            app.overview_attention_scroll += 1;
        }
    }

    let max_scroll = if inner_h == 0 || entries.is_empty() {
        0
    } else {
        let mut used = 0usize;
        let mut start = entries.len();
        while start > 0 {
            let h = heights[start - 1];
            if used > 0 && used + h > inner_h {
                break;
            }
            used += h;
            start -= 1;
            if used >= inner_h {
                break;
            }
        }
        start
    };
    if app.overview_attention_scroll > max_scroll {
        app.overview_attention_scroll = max_scroll;
    }

    let inner = block.inner(area);
    if inner.width == 0 || inner.height == 0 {
        frame.render_widget(block, area);
        return;
    }

    let mut lines = Vec::with_capacity(inner_h);
    let mut rendered_entries = 0usize;
    for (idx, ent) in entries
        .iter()
        .enumerate()
        .skip(app.overview_attention_scroll)
    {
        let ent_h = heights[idx];
        if lines.len() >= inner_h || (!lines.is_empty() && lines.len() + ent_h > inner_h) {
            break;
        }
        rendered_entries += 1;
        let is_sel = focused && idx == sel;
        match ent {
            OverviewAttentionEntry::OwnerWork { work_idx } => {
                let w = &app.snapshot.work[*work_idx];
                let (glyph, col) = work_item_glyph_color(w);
                let live = app.snapshot.work_live_status(w);
                let txt = format!(
                    "{glyph} {} [{}] {} · {}",
                    pad_right(w.state_badge(), 6),
                    w.id,
                    w.display_title(),
                    live
                );
                lines.push(style_overview_row(
                    &txt,
                    col.unwrap_or(STATUS_PENDING),
                    is_sel,
                    inner_w,
                ));
            }
            OverviewAttentionEntry::TableAlert {
                table_idx,
                alert_idx,
            } => {
                let tbl = &app.snapshot.tables[*table_idx];
                let al = &tbl.alerts[*alert_idx];
                let (glyph, col) = if al.severity == "high" {
                    ("▲", STATUS_FAILED)
                } else {
                    ("!", STATUS_PENDING)
                };
                let txt = format!("{glyph} [外挂表] {} · {}", tbl.title, al.message);
                lines.push(style_overview_row(&txt, col, is_sel, inner_w));
                let next_trimmed = al.next.trim();
                if !next_trimmed.is_empty() && lines.len() < inner_h {
                    let next_txt = format!("  ↳ 下一步：{next_trimmed}");
                    lines.push(Line::from(Span::styled(
                        truncate(&next_txt, inner_w),
                        Style::default().fg(STATUS_QUEUED),
                    )));
                }
            }
            OverviewAttentionEntry::PendingRun { repo_idx, run_idx } => {
                let r = &app.snapshot.repos[*repo_idx].runs[*run_idx];
                let (glyph, col) = run_glyph_color(r);
                let short_repo = r.display_repo_name();
                let wid_tag = app
                    .snapshot
                    .work_id_for_run(r)
                    .map(|id| format!(" [{id}]"))
                    .unwrap_or_default();
                let mut meta = Vec::new();
                if let Some(rev) = &r.review {
                    let sn = rev.row_snippet();
                    if !sn.is_empty() {
                        meta.push(sn);
                    }
                }
                if let Some(pm) = &r.premerge {
                    let sn = pm.row_snippet();
                    if !sn.is_empty() {
                        meta.push(sn);
                    }
                }
                let (f, add, del) = r.display_changes();
                if f > 0 {
                    if add > 0 || del > 0 {
                        meta.push(format!("{f}f +{add}/-{del}"));
                    } else {
                        meta.push(format!("{f}f"));
                    }
                }
                if let Some(ref cl) = r.claim_label {
                    meta.push(cl.clone());
                } else if let Some(ref dl) = r.defer_label {
                    meta.push(dl.clone());
                } else {
                    let age = r.last_activity_seconds();
                    if age != u64::MAX {
                        meta.push(format!("卡主控 {}", format_duration(Some(age))));
                    }
                }
                let meta_str = meta.join(" · ");
                let txt = format!(
                    "{glyph} {} {} {}{wid_tag}  {meta_str}",
                    pad_right(&r.state_badge(), 6),
                    pad_right(&truncate(&short_repo, 10), 10),
                    r.display_name_with_round()
                );
                lines.push(style_overview_row(
                    &txt,
                    col.unwrap_or(STATUS_PENDING),
                    is_sel,
                    inner_w,
                ));
            }
            OverviewAttentionEntry::StaleFold { count } => {
                let arrow = if app.overview_stale_expanded { "▾" } else { "▸" };
                let txt = format!(
                    "{arrow} 更早陈旧待处理 {count} 条（静默 >24h，Space 展开或按 2 查看）"
                );
                lines.push(style_overview_row(&txt, Color::DarkGray, is_sel, inner_w));
            }
        }
    }
    if total_visual_lines > inner_h && inner_h > 0 && rendered_entries > 0 {
        let first = app.overview_attention_scroll + 1;
        let last = (app.overview_attention_scroll + rendered_entries).min(entries.len());
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {first}-{last}/{} ", entries.len()),
            muted(),
        )));
    }
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_running_card(
    frame: &mut Frame,
    app: &mut App,
    entries: &[(usize, usize)],
    dag_pending: usize,
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Running && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let wave = &app.snapshot.eta.wave;
    let mut title_parts = vec![
        format!("在跑 {}", pulse.running_runs),
        format!("排队 {}", pulse.queued_runs),
    ];
    if app.repo_scope.is_none() {
        if let Some(ref early) = wave.earliest_p50_clock {
            title_parts.push(format!("最快 {early}"));
        }
        if let Some(ref p50) = wave.wave_p50_clock {
            let p75 = wave
                .wave_p75_clock
                .as_deref()
                .map(|c| format!(" / p75 {c}"))
                .unwrap_or_default();
            title_parts.push(format!("本波 {p50}{p75}"));
        }
    }
    let title_str = format!(" 正在运行与波次预估 ({}) ", title_parts.join(" · "));
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    if entries.is_empty() && dag_pending == 0 {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(" 空闲 · 无在跑或排队运行", inner_w),
                    muted(),
                ))),
                inner,
            );
        }
        return;
    }

    let show_header = inner_h >= 3;
    let show_footer = inner_h >= 2;
    let list_h = inner_h.saturating_sub(usize::from(show_header) + usize::from(show_footer));

    if app.overview_running_sel >= entries.len() {
        app.overview_running_sel = entries.len().saturating_sub(1);
    }
    let sel = app.overview_running_sel;
    if sel < app.overview_running_scroll {
        app.overview_running_scroll = sel;
    } else if list_h > 0 && sel >= app.overview_running_scroll + list_h {
        app.overview_running_scroll = sel + 1 - list_h;
    }
    let max_scroll = entries.len().saturating_sub(list_h);
    if app.overview_running_scroll > max_scroll {
        app.overview_running_scroll = max_scroll;
    }
    if entries.len() > list_h && list_h > 0 {
        let first = app.overview_running_scroll + 1;
        let last = (app.overview_running_scroll + list_h).min(entries.len());
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {first}-{last}/{} ", entries.len()),
            muted(),
        )));
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let state_w = 7usize;
    let repo_w = 10usize;
    let elapsed_w = 6usize;
    let eta_w = 6usize;
    let act_w = if inner_w >= 82 { 18 } else { 0 };
    let fixed = 4
        + state_w
        + 1
        + repo_w
        + 1
        + 1
        + (if act_w > 0 { act_w + 1 } else { 0 })
        + elapsed_w
        + 1
        + eta_w;
    let name_w = inner_w.saturating_sub(fixed).max(10);

    let mut lines = Vec::with_capacity(inner_h);
    if show_header {
        let mut hdr = format!(
            "    {} {} {}",
            pad_right("状态", state_w),
            pad_right("仓库", repo_w),
            pad_right("任务", name_w),
        );
        if act_w > 0 {
            hdr.push(' ');
            hdr.push_str(&pad_right("当前动作", act_w));
        }
        hdr.push_str(&format!(
            " {} {}",
            pad_left("已跑", elapsed_w),
            pad_left("预计", eta_w),
        ));
        lines.push(Line::from(Span::styled(truncate(&hdr, inner_w), muted())));
    }

    for (idx, &(ri, rj)) in entries
        .iter()
        .enumerate()
        .skip(app.overview_running_scroll)
        .take(list_h)
    {
        let r = &app.snapshot.repos[ri].runs[rj];
        let is_sel = focused && idx == sel;
        let (glyph, col) = run_glyph_color(r);
        let short_repo = r.display_repo_name();
        let elapsed = format_duration(r.elapsed_seconds.or(r.age_seconds));
        let eta = r
            .eta_badge()
            .map(|(b, _)| b.to_string())
            .unwrap_or_else(|| "-".to_string());
        let local_act_text = r.activity.as_ref().map(|a| {
            if let Some(cmd) = &a.cmd {
                let sc = shorten_running_cmd(cmd);
                if !sc.is_empty() {
                    return format!("跑 {sc}");
                }
            }
            a.label.clone()
        });
        let act_text = if let Some(re) = r.remote_exec.as_ref().filter(|re| re.active) {
            let cmd_s = re
                .cmd
                .as_deref()
                .map(shorten_running_cmd)
                .filter(|s| !s.is_empty());
            let dur_s = re.elapsed_seconds.map(|s| format_duration(Some(s)));
            if re.running {
                match (cmd_s, dur_s) {
                    (Some(c), Some(d)) => format!("@{} {c} {d}", re.host),
                    (Some(c), None) => format!("@{} {c}", re.host),
                    (None, Some(d)) => format!("@{} {d}", re.host),
                    (None, None) => format!("@{}", re.host),
                }
            } else {
                match cmd_s {
                    Some(c) => format!("@{} 排队 {c}", re.host),
                    None => format!("@{} 排队", re.host),
                }
            }
        } else if let Some(act) = local_act_text {
            act
        } else if let Some(re) = &r.remote_exec {
            format!("@{}", re.host)
        } else {
            "-".to_string()
        };

        let mut task_label = r.display_name_with_round();
        if act_w == 0 {
            if let Some(re) = &r.remote_exec {
                let full_tag = if re.active && re.running {
                    let cmd_s = re
                        .cmd
                        .as_deref()
                        .map(shorten_running_cmd)
                        .filter(|s| !s.is_empty())
                        .map(|c| format!(" {c}"))
                        .unwrap_or_default();
                    format!(" [@{}{cmd_s}]", re.host)
                } else if re.active {
                    format!(" [@{} 排队]", re.host)
                } else {
                    format!(" [@{}]", re.host)
                };
                let short_tag = format!(" [@{}]", re.host);
                let chosen_tag = if display_width(&full_tag) + 4 <= name_w {
                    &full_tag
                } else if display_width(&short_tag) + 2 <= name_w {
                    &short_tag
                } else {
                    ""
                };
                if !chosen_tag.is_empty() {
                    let tw = display_width(chosen_tag);
                    task_label = format!("{}{chosen_tag}", truncate(&task_label, name_w - tw));
                }
            }
        }

        let mut row_txt = format!(
            "{glyph} {} {} {}",
            pad_right(&r.state_badge(), state_w),
            pad_right(&truncate(&short_repo, repo_w), repo_w),
            pad_right(&truncate(&task_label, name_w), name_w),
        );
        if act_w > 0 {
            row_txt.push(' ');
            row_txt.push_str(&pad_right(&truncate(&act_text, act_w), act_w));
        }
        row_txt.push_str(&format!(
            " {} {}",
            pad_left(&truncate(&elapsed, elapsed_w), elapsed_w),
            pad_left(&truncate(&eta, eta_w), eta_w),
        ));
        lines.push(style_overview_row(
            &row_txt,
            col.unwrap_or(STATUS_RUNNING),
            is_sel,
            inner_w,
        ));
    }

    if show_footer {
        let footer = if dag_pending > 0 {
            format!("待续派 {dag_pending} 项（按 2 查看续派队列）")
        } else if pulse.queued_runs > 0 {
            format!("容量排队 {} 项 · 无待触发续派", pulse.queued_runs)
        } else {
            "无容量排队 · 无待触发续派".to_string()
        };
        lines.push(Line::from(Span::styled(
            truncate(&format!(" {footer}"), inner_w),
            muted(),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_work_chains_card(
    frame: &mut Frame,
    app: &mut App,
    rows: &[WorkRow],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::WorkChains && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let wc = app.filtered_work_counts();
    let we = &app.snapshot.eta.work;

    let active_pool = wc.active_pool();
    let title_str = if active_pool == 0 {
        " 工作表推进链 (推进 0 项 · 空闲) ".to_string()
    } else {
        let mut tparts = vec![format!("推进 {active_pool} 项")];
        if app.repo_scope.is_none() {
            if we.write_chains > 0 {
                tparts.push(format!("{} 条活跃链", we.write_chains));
            }
            if !we.dev_wall_range.is_empty() {
                tparts.push(format!("剩余 {}", we.dev_wall_range));
            }
            if let Some(ref cl) = we.earliest_finish_p50_clock {
                tparts.push(format!("活跃链预计 {cl}"));
            }
        }
        format!(" 工作表推进链 ({}) ", tparts.join(" · "))
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    let has_footnote = pulse.work_timed > 0 || pulse.work_deferred > 0;
    let foot_h = usize::from(has_footnote && inner_h >= 2);
    let list_h = inner_h.saturating_sub(foot_h);

    if rows.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            let mut lines = vec![Line::from(Span::styled(
                truncate(
                    &format!(
                        " 当前无推进中工作链（共完成 {} 项，按 2 查看工作表）",
                        wc.done_total
                    ),
                    inner_w,
                ),
                muted(),
            ))];
            if has_footnote && inner_h >= 2 {
                lines.push(build_timed_deferred_footnote(app, inner_w));
            }
            frame.render_widget(Paragraph::new(lines), inner);
        }
        return;
    }

    if app.overview_work_sel >= rows.len() {
        app.overview_work_sel = rows.len().saturating_sub(1);
    }
    let sel = app.overview_work_sel;
    if sel < app.overview_work_scroll {
        app.overview_work_scroll = sel;
    } else if list_h > 0 && sel >= app.overview_work_scroll + list_h {
        app.overview_work_scroll = sel + 1 - list_h;
    }
    let max_scroll = rows.len().saturating_sub(list_h);
    if app.overview_work_scroll > max_scroll {
        app.overview_work_scroll = max_scroll;
    }
    if rows.len() > list_h && list_h > 0 {
        let first = app.overview_work_scroll + 1;
        let last = (app.overview_work_scroll + list_h).min(rows.len());
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {first}-{last}/{} ", rows.len()),
            muted(),
        )));
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::with_capacity(inner_h);
    for (idx, row) in rows
        .iter()
        .enumerate()
        .skip(app.overview_work_scroll)
        .take(list_h)
    {
        let WorkRow::Item {
            work_idx,
            depth,
            branch_guides,
            is_last_sibling,
            ..
        } = row
        else {
            continue;
        };
        let w = &app.snapshot.work[*work_idx];
        let is_sel = focused && idx == sel;
        let (glyph, col) = work_item_glyph_color(w);
        let tree_prefix = format_tree_prefix_wide(*depth, branch_guides, *is_last_sibling);
        let live_raw = app.snapshot.work_live_status(w);
        let (live_merged, eta_opt) = merge_work_live_and_eta(w, &live_raw, false);
        let status_full = match eta_opt {
            Some((tag, _)) => format!("{live_merged}{tag}"),
            None => live_merged,
        };

        let status_w = if inner_w >= 86 { 28 } else { 18 };
        let state_w = 6usize;
        let repo_w = if inner_w >= 76 { 9 } else { 0 };
        let id_str = truncate(&w.id, 8);
        let lead = format!("{tree_prefix}{glyph} {id_str}");
        let lead_w = display_width(&lead);
        let fixed = 2 + lead_w + 1 + (if repo_w > 0 { repo_w + 1 } else { 0 }) + 1 + state_w + 1 + status_w;
        let title_w = inner_w.saturating_sub(fixed).max(8);

        let mut txt = format!("{lead} ");
        if repo_w > 0 {
            txt.push_str(&pad_right(&truncate(&w.repo_label, repo_w), repo_w));
            txt.push(' ');
        }
        let state_badge = app
            .snapshot
            .work_stage_tag(w)
            .map(RunStage::bracketed)
            .unwrap_or_else(|| w.state_badge());
        txt.push_str(&format!(
            "{} {} {}",
            pad_right(&truncate(w.display_title(), title_w), title_w),
            pad_right(state_badge, state_w),
            truncate(&status_full, status_w),
        ));
        lines.push(style_overview_row(
            &txt,
            col.unwrap_or(Color::Reset),
            is_sel,
            inner_w,
        ));
    }

    if foot_h > 0 {
        while lines.len() < list_h {
            lines.push(Line::raw(""));
        }
        lines.push(build_timed_deferred_footnote(app, inner_w));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn build_timed_deferred_footnote(app: &App, inner_w: usize) -> Line<'static> {
    let pulse = app.scoped_pulse();
    let we = &app.snapshot.eta.work;
    let unscoped = app.repo_scope.is_none();
    let mut parts = Vec::new();
    if pulse.work_timed > 0 {
        match we.earliest_date_wait_clock.as_deref().filter(|_| unscoped) {
            Some(c) => parts.push(format!("定时等待 {} 项（最早 {c}）", pulse.work_timed)),
            None => parts.push(format!("定时等待 {} 项", pulse.work_timed)),
        }
    }
    if pulse.work_deferred > 0 {
        match we.earliest_deferred_clock.as_deref().filter(|_| unscoped) {
            Some(c) => parts.push(format!("暂缓 {} 项（最早 {c}）", pulse.work_deferred)),
            None => parts.push(format!("暂缓 {} 项", pulse.work_deferred)),
        }
    }
    let txt = format!(" 另有 {}（不入 ETA）→ 按 2 详", parts.join(" · "));
    Line::from(Span::styled(truncate(&txt, inner_w), muted()))
}

fn render_quota_summary_card(frame: &mut Frame, app: &App, area: Rect) {
    let agy = &app.snapshot.agy_accounts;
    let an = &app.snapshot.analytics;
    let total_24h: u64 = an.hourly_24h_total.iter().sum();
    let total_7d = an.by_purpose.total();
    let upd = if app.quota_refreshing {
        "刷新中…".to_string()
    } else if let Some(age) = agy.quota_age_seconds {
        format_quota_updated(age)
    } else {
        "未同步".to_string()
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let is_auto_mode = agy.auto_switch.enabled;
    let host_lbl = agy.host_login_summary_for(&app.revealed_accounts);
    let del_lbl = if is_auto_mode {
        "auto 负载均衡".to_string()
    } else if let Some(active) = agy.active.as_deref().filter(|s| !s.is_empty()) {
        let disp = if app.is_account_revealed(active) {
            active.to_string()
        } else {
            mask_account_name(active)
        };
        format!("固定 {disp}")
    } else {
        "未设".to_string()
    };
    let title_str = if !agy.accounts.is_empty() {
        let full = format!(
            " 额度 · 委派: {del_lbl} · 主控: {host_lbl} (24h {} · 7d {} · {upd}) ",
            format_tokens_short(total_24h),
            format_tokens_short(total_7d)
        );
        if display_width(&full) <= inner_w {
            full
        } else {
            let mid = format!(" 额度 · 委派: {del_lbl} · 主控: {host_lbl} ({upd}) ");
            if display_width(&mid) <= inner_w {
                mid
            } else {
                format!(" 额度 · 委派:{del_lbl} · 主控:{host_lbl} ")
            }
        }
    } else {
        format!(
            " 额度与消耗 (近24h {} · 近7d {} · {upd}) ",
            format_tokens_short(total_24h),
            format_tokens_short(total_7d)
        )
    };
    let block = rounded_block(
        Line::from(Span::styled(truncate(&title_str, inner_w.max(8)), muted())),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    if agy.accounts.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " 本地账本：近24h {} · 近7d {}",
                    format_tokens_short(total_24h),
                    format_tokens_short(total_7d)
                ),
                inner_w,
            ),
            primary(),
        )));
        lines.push(Line::from(Span::styled(
            truncate(" 未配置 agy 账号 · 运行 delegate agy account add 接入额度监控", inner_w),
            muted(),
        )));
    } else {
        let mut sorted: Vec<&AgyAccountItem> = agy.accounts.iter().collect();
        if is_auto_mode {
            let quota_score = |a: &AgyAccountItem| -> (i64, i64) {
                let Some(q) = a.quota.as_ref().filter(|q| q.ok && !q.identity_mismatch) else {
                    return (-1, -1);
                };
                let fh = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window == "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window == "fiveHour"))
                    .map(|e| e.remaining_pct_x100 as i64)
                    .unwrap_or(-1);
                let wk = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window != "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window != "fiveHour"))
                    .map(|e| e.remaining_pct_x100 as i64)
                    .unwrap_or(-1);
                (fh, wk)
            };
            sorted.sort_by(|a, b| {
                a.is_auth_failed()
                    .cmp(&b.is_auth_failed())
                    .then_with(|| {
                        agy.running_count_for(&b.id)
                            .cmp(&agy.running_count_for(&a.id))
                    })
                    .then_with(|| quota_score(b).cmp(&quota_score(a)))
                    .then_with(|| a.id.cmp(&b.id))
            });
        } else {
            sorted.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.id.cmp(&b.id)));
        }
        // Overview quota card expands only the primary account (most active / highest quota in auto mode,
        // or the fixed delegation slot in fixed mode); other accounts fold into 1 compact line
        // (`同池: ...` in auto mode, `其余: ...` in fixed mode), keeping full multi-account gauges on `3 额度`.
        if let Some(&acct) = sorted.first() {
            let acct_procs = agy.running_count_for(&acct.id);
            let role = if is_auto_mode {
                if acct_procs > 0 {
                    format!("池内·{acct_procs}进程")
                } else {
                    "池内".to_string()
                }
            } else if acct.active {
                if agy.running_agy.is_empty() {
                    "固定".to_string()
                } else {
                    format!("固定·{}进程", agy.running_agy.len())
                }
            } else {
                "闲置".to_string()
            };
            let prefix = if is_auto_mode {
                if acct_procs > 0 { "●" } else { "·" }
            } else if acct.active {
                "★"
            } else {
                "·"
            };
            let name = acct.display_name(app.is_account_revealed(&acct.id));
            let is_host = agy.is_host_login(&acct.id);
            let is_pending_host = agy.is_pending_host_login(&acct.id);
            let u24: u64 = acct.usage.hourly_24h.iter().sum();
            let spark = inline_spark_text(&acct.usage.hourly_24h, 10);
            let head_style = if (is_auto_mode && acct_procs > 0) || (!is_auto_mode && acct.active) {
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD)
            } else {
                bold_primary()
            };
            if let Some((badge, badge_fg)) = if is_host {
                Some(("[主控]", STATUS_QUEUED))
            } else if is_pending_host {
                Some(("[待切主控]", STATUS_PENDING))
            } else {
                None
            } {
                let left = format!("{prefix} {name} ");
                let right = format!(
                    " ({role})  24h {}  {spark}  近1h {}",
                    format_tokens_short(u24),
                    format_tokens_short(acct.usage.one_hour.total)
                );
                let left_w = display_width(&left);
                let badge_w = display_width(badge);
                let mut head_spans = vec![Span::styled(truncate(&left, inner_w), head_style)];
                if left_w + badge_w <= inner_w {
                    head_spans.push(Span::styled(
                        badge,
                        Style::default()
                            .fg(badge_fg)
                            .add_modifier(Modifier::BOLD),
                    ));
                    let rem = inner_w.saturating_sub(left_w + badge_w);
                    if rem > 0 {
                        head_spans.push(Span::styled(truncate(&right, rem), head_style));
                    }
                }
                lines.push(Line::from(head_spans));
            } else {
                let head = format!(
                    "{prefix} {name} ({role})  24h {}  {spark}  近1h {}",
                    format_tokens_short(u24),
                    format_tokens_short(acct.usage.one_hour.total)
                );
                lines.push(Line::from(Span::styled(truncate(&head, inner_w), head_style)));
            }

            if let Some(q) = &acct.quota {
                if q.is_auth_failed() {
                    lines.push(Line::from(Span::styled(
                        truncate(
                            &format!("  ⚠ 登录已失效 · 运行 delegate agy login {}", acct.id),
                            inner_w,
                        ),
                        Style::default()
                            .fg(STATUS_FAILED)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else if q.identity_mismatch {
                    lines.push(Line::from(Span::styled(
                        truncate("  ⚠ 身份不符，未更新（按 3 核对）", inner_w),
                        Style::default().fg(STATUS_PENDING),
                    )));
                } else if q.ok && !q.entries.is_empty() {
                    let bar_w = if inner_w >= 68 { 14 } else { 10 };
                    for entry in q.entries.iter().take(3) {
                        let pname = short_pool_name(&entry.pool);
                        let wname = if entry.window == "fiveHour" { "5h" } else { "本周" };
                        let lbl = pad_right(&truncate(&format!("  {pname} {wname}"), 14), 15);
                        let pct = (entry.remaining_pct_x100 + 50) / 100;
                        let reset = format_reset_countdown_zh(entry.reset_in_seconds);
                        let warn_txt = find_entry_depletion_note(acct, entry);
                        let mut spans = vec![Span::styled(lbl, muted())];
                        spans.extend(render_quota_bar_spans(
                            (entry.remaining_pct_x100 as f64 / 10000.0).clamp(0.0, 1.0),
                            bar_w,
                            quota_bar_color(entry.remaining_pct_x100),
                        ));
                        let used_left = 15 + bar_w;
                        let right = format!(" {pct:>3}% · {reset}{warn_txt}");
                        let style = if warn_txt.contains('⚠') {
                            Style::default()
                                .fg(STATUS_FAILED)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            muted()
                        };
                        spans.push(Span::styled(
                            truncate(&right, inner_w.saturating_sub(used_left)),
                            style,
                        ));
                        lines.push(Line::from(spans));
                    }
                } else {
                    lines.push(Line::from(Span::styled("  额度未刷新（按 Q 刷新）", muted())));
                }
            } else {
                lines.push(Line::from(Span::styled("  额度未刷新（按 Q 刷新）", muted())));
            }
        }
        if sorted.len() > 1 {
            lines.push(build_backup_accounts_compact_line(app, &sorted[1..], inner_w));
        }
        // Surface pulse-computed auth_failed / colab_auth_failed alerts right inside the Overview
        // quota card so expired backups or Colab logins stay visible even when backups are folded.
        let primary_already_shown = sorted.first().is_some_and(|a| a.is_auth_failed())
            && sorted.iter().filter(|a| a.is_auth_failed()).count() == 1;
        for alert in app
            .snapshot
            .effective_alerts()
            .into_iter()
            .filter(|a| matches!(a.kind.as_str(), "auth_failed" | "colab_auth_failed"))
        {
            if alert.kind == "auth_failed" && primary_already_shown {
                continue;
            }
            lines.push(Line::from(Span::styled(
                truncate(&format!("⚠ [{}] {}", alert.label, alert.message), inner_w),
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            )));
        }
    }

    // Compact 7d purpose + 7d efficiency summary at bottom of card ④
    let bp = &an.by_purpose;
    let tot = bp.total().max(1);
    let p_line = format!(
        "7d 用途: 写 {}({}%) · 审 {}({}%) · 返 {}({}%) · 读 {}({}%)",
        format_tokens_short(bp.write),
        bp.write * 100 / tot,
        format_tokens_short(bp.review),
        bp.review * 100 / tot,
        format_tokens_short(bp.rework),
        bp.rework * 100 / tot,
        format_tokens_short(bp.read_only),
        bp.read_only * 100 / tot,
    );
    let (merged_7d, median_s, pass_pct) = summarize_7d_trend(&an.daily_7d);
    let t_line = format!(
        "7d 走势: 合入 {merged_7d} 单 · 派发→合入中位 {} · 一轮通过率 {} → 按 3 详",
        median_s
            .map(|s| format_duration(Some(s)))
            .unwrap_or_else(|| "-".to_string()),
        pass_pct
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "-".to_string()),
    );
    if lines.len() + 3 <= inner_h {
        lines.push(Line::from(Span::styled("─".repeat(inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&p_line, inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&t_line, inner_w), muted())));
    } else if lines.len() + 2 <= inner_h {
        lines.push(Line::from(Span::styled(truncate(&p_line, inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&t_line, inner_w), muted())));
    }

    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_backup_accounts_compact_line(
    app: &App,
    backups: &[&AgyAccountItem],
    inner_w: usize,
) -> Line<'static> {
    let agy = &app.snapshot.agy_accounts;
    let is_auto_mode = agy.auto_switch.enabled;
    let lead = if is_auto_mode { "同池: " } else { "其余: " };
    let mut spans: Vec<Span<'static>> = vec![Span::styled(lead, muted())];
    let mut used = display_width(lead);
    for (idx, acct) in backups.iter().enumerate() {
        if idx > 0 {
            if used + 3 >= inner_w {
                break;
            }
            spans.push(Span::styled(" · ", muted()));
            used += 3;
        }
        let disp = acct.display_name(app.is_account_revealed(&acct.id));
        let short_id = disp
            .trim_end_matches('…')
            .split([' ', '(', '@'])
            .next()
            .unwrap_or(&disp);
        let is_host = agy.is_host_login(&acct.id);
        let is_pending_host = agy.is_pending_host_login(&acct.id);
        let host_sfx = if is_host {
            " [主控]"
        } else if is_pending_host {
            " [待切主控]"
        } else {
            ""
        };
        let procs = agy.running_count_for(&acct.id);
        let proc_sfx = if is_auto_mode && procs > 0 {
            format!("·跑{procs}")
        } else {
            String::new()
        };
        let (chip, color) = if let Some(q) = &acct.quota {
            if q.is_auth_failed() {
                (format!("{}{host_sfx} ⚠掉登录", acct.id), STATUS_FAILED)
            } else if q.identity_mismatch {
                (format!("{short_id}{host_sfx} ⚠"), STATUS_PENDING)
            } else if q.ok && !q.entries.is_empty() {
                let entry = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window != "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window != "fiveHour"))
                    .or_else(|| q.entries.first())
                    .unwrap();
                let pct = (entry.remaining_pct_x100 + 50) / 100;
                (
                    format!("{short_id}{host_sfx} {pct}%{proc_sfx}"),
                    quota_bar_color(entry.remaining_pct_x100),
                )
            } else {
                (format!("{short_id}{host_sfx} --{proc_sfx}"), Color::DarkGray)
            }
        } else {
            (format!("{short_id}{host_sfx} --{proc_sfx}"), Color::DarkGray)
        };
        let rem = inner_w.saturating_sub(used);
        if rem < 3 {
            break;
        }
        let clipped = truncate(&chip, rem);
        used += display_width(&clipped);
        let style = if color == Color::DarkGray {
            muted()
        } else {
            Style::default().fg(color)
        };
        spans.push(Span::styled(clipped, style));
    }
    let hint = "  (按 3 详)";
    if used + display_width(hint) <= inner_w {
        spans.push(Span::styled(hint, muted()));
    }
    Line::from(spans)
}

/// Format a line count using thousands abbreviations (`542k`, `62.3k`, `1.2M`, `850`).
pub(crate) fn format_lines_k(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n >= 999_500 {
        let tenths = (n + 50_000) / 100_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}M")
        } else {
            format!("{whole}.{frac}M")
        }
    } else if n >= 99_950 {
        let k = (n + 500) / 1_000;
        format!("{k}k")
    } else {
        let tenths = (n + 50) / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    }
}

fn select_visible_line_stats_repos<'a>(
    by_repo: &'a [RepoTotalLines],
    active_scope: Option<&str>,
) -> Vec<&'a RepoTotalLines> {
    const MAX_VISIBLE: usize = 6;
    let mut shown: Vec<&RepoTotalLines> = by_repo.iter().take(MAX_VISIBLE).collect();
    if let Some(scope) = active_scope {
        let in_top = shown.iter().any(|r| App::repo_lane_key(&r.repo) == scope);
        if !in_top {
            if let Some(matched) = by_repo.iter().find(|r| App::repo_lane_key(&r.repo) == scope) {
                if shown.len() >= MAX_VISIBLE {
                    shown[MAX_VISIBLE - 1] = matched;
                } else {
                    shown.push(matched);
                }
            }
        }
    }
    shown
}

#[allow(clippy::too_many_arguments)]
fn build_compact_repo_line(
    label: Option<(&str, usize)>,
    counts: &TotalLineCounts,
    prod_code: Option<u64>,
    size_budget: Option<RepoSizeBudget>,
    inner_w: usize,
    indent: &str,
    prefix_mark: &str,
    highlighted: bool,
) -> Line<'static> {
    let display_code = prod_code.unwrap_or(counts.code);
    let head_part = match label {
        Some((name, repo_w)) => {
            let rname = pad_right(&truncate(name, 14), repo_w);
            format!("{indent}{prefix_mark}{rname}  {}", format_lines_k(display_code))
        }
        None => format!("{indent}{prefix_mark}现有 {}", format_lines_k(display_code)),
    };
    let tail_part = format!(
        " (测{} 文{})",
        format_lines_k(counts.test),
        format_lines_k(counts.docs),
    );
    // Optional inline remaining gate budget when under limit (exceeded repos get a dedicated yellow milestone line below).
    let gate_inline = match size_budget {
        Some(budget) if display_code <= budget.limit() => {
            let rem = budget.limit().saturating_sub(display_code);
            let style = if budget.prod_allowance > 0
                && rem.saturating_mul(5) <= budget.prod_allowance
            {
                Style::default().fg(STATUS_PENDING)
            } else {
                Style::default().fg(STATUS_RUNNING)
            };
            Some((format!(" · 剩{}", format_lines_k(rem)), style))
        }
        _ => None,
    };

    let head_style = if highlighted {
        Style::default()
            .fg(STATUS_QUEUED)
            .add_modifier(Modifier::BOLD)
    } else {
        bold_primary()
    };
    let head_w = display_width(&head_part);
    let tail_w = display_width(&tail_part);
    let mut spans = vec![Span::styled(truncate(&head_part, inner_w), head_style)];
    let used = head_w.min(inner_w);
    if used < inner_w {
        let gate_w = gate_inline
            .as_ref()
            .map(|(t, _)| display_width(t))
            .unwrap_or(0);
        if used + tail_w + gate_w <= inner_w {
            spans.push(Span::styled(tail_part, muted()));
            if let Some((gt, gs)) = gate_inline {
                spans.push(Span::styled(gt, gs));
            }
        } else if let Some((gt, gs)) = gate_inline {
            let avail_tail = inner_w.saturating_sub(used + gate_w);
            if avail_tail >= 6 {
                spans.push(Span::styled(truncate(&tail_part, avail_tail), muted()));
            }
            let cur_w: usize = spans.iter().map(|s| display_width(&s.content)).sum();
            let rem_gate = inner_w.saturating_sub(cur_w);
            if rem_gate >= 3 {
                spans.push(Span::styled(truncate(&gt, rem_gate), gs));
            }
        } else if used + tail_w <= inner_w {
            spans.push(Span::styled(tail_part, muted()));
        } else {
            let rem_w = inner_w - used;
            if rem_w >= 4 {
                spans.push(Span::styled(truncate(&tail_part, rem_w), muted()));
            }
        }
    }
    Line::from(spans)
}

fn build_size_gate_line(
    code: u64,
    size_budget: Option<RepoSizeBudget>,
    inner_w: usize,
    indent: &str,
) -> Option<Line<'static>> {
    let budget = size_budget?;
    let limit = budget.limit();
    if code <= limit {
        return None;
    }
    // Reached checkup milestone: delta = current prod code - baseline.
    let delta = code.saturating_sub(budget.prod_baseline);
    let full = format!(
        "{indent}  · 距基线 +{}（达体检线 {}）· 体检或 lines baseline",
        format_lines_k(delta),
        format_lines_k(limit),
    );
    let text = if display_width(&full) <= inner_w {
        full
    } else {
        let compact = format!("{indent}  · 达体检线 +{}", format_lines_k(delta));
        truncate(&compact, inner_w)
    };
    Some(Line::from(Span::styled(
        text,
        Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::BOLD),
    )))
}

fn build_monolith_summary_line(
    tl: &TotalLinesSnapshot,
    inner_w: usize,
    indent: &str,
) -> Option<Line<'static>> {
    let total_monoliths: u64 = tl.by_repo.iter().map(|r| r.over_2500_count).sum();
    if total_monoliths == 0 {
        return None;
    }
    let biggest = tl
        .by_repo
        .iter()
        .filter_map(|r| r.top_monolith.as_ref())
        .max_by(|a, b| a.prod_lines.cmp(&b.prod_lines).then_with(|| b.path.cmp(&a.path)));
    let text = match biggest {
        Some(m) => {
            let basename = m.path.rsplit('/').next().unwrap_or(&m.path);
            format!(
                "{indent}· 巨石 {total_monoliths}（最大 {basename} {}）",
                format_lines_k(m.prod_lines)
            )
        }
        None => format!("{indent}· 巨石 {total_monoliths}"),
    };
    Some(Line::from(Span::styled(truncate(&text, inner_w), muted())))
}

fn build_change_footer_line(ls: &LineStatsSnapshot, inner_w: usize, indent: &str) -> Line<'static> {
    const MINUS: char = '\u{2212}';
    let net_7d = (ls.win_7d.total.added as i128) - (ls.win_7d.total.deleted as i128);
    let avg_abs = ((net_7d.abs() + 3) / 7) as u64;
    let avg_str = if avg_abs == 0 {
        "0".to_string()
    } else if net_7d > 0 {
        format!("+{}", format_lines_k(avg_abs))
    } else {
        format!("{MINUS}{}", format_lines_k(avg_abs))
    };
    let mut text = format!("{indent}改动  近 7 天日均 {avg_str}");
    if let Some(pct) = ls.win_7d.delegated_share_pct {
        text.push_str(&format!(" · 委派 {pct}%"));
    }
    if let Some(lpm) = ls.win_7d.lines_per_million_tokens {
        text.push_str(&format!(" · {} 行/M tok", format_lines_k(lpm)));
    }
    Line::from(Span::styled(truncate(&text, inner_w), muted()))
}

fn build_line_stats_lines(
    ls: &LineStatsSnapshot,
    inner_w: usize,
    indent: &str,
    active_scope: Option<&str>,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(12);
    match ls.total_lines.as_ref() {
        Some(tl) if !tl.by_repo.is_empty() => {
            let shown = select_visible_line_stats_repos(&tl.by_repo, active_scope);
            let has_highlight = active_scope
                .is_some_and(|sc| shown.iter().any(|r| App::repo_lane_key(&r.repo) == sc));
            let repo_w = shown
                .iter()
                .map(|r| display_width(&r.repo).min(14))
                .max()
                .unwrap_or(4);
            for r in &shown {
                let is_active = active_scope.is_some_and(|sc| App::repo_lane_key(&r.repo) == sc);
                let prefix_mark = if is_active {
                    "▸ "
                } else if has_highlight {
                    "  "
                } else {
                    ""
                };
                lines.push(build_compact_repo_line(
                    Some((&r.repo, repo_w)),
                    &r.counts,
                    r.prod_code,
                    r.size_budget,
                    inner_w,
                    indent,
                    prefix_mark,
                    is_active,
                ));
                if let Some(alert_line) = build_size_gate_line(
                    r.gate_code(),
                    r.size_budget,
                    inner_w,
                    indent,
                ) {
                    lines.push(alert_line);
                }
            }
            if tl.by_repo.len() > shown.len() {
                let more = format!("{indent}… 其余 {} 仓", tl.by_repo.len() - shown.len());
                lines.push(Line::from(Span::styled(truncate(&more, inner_w), muted())));
            }
            if let Some(mono_line) = build_monolith_summary_line(tl, inner_w, indent) {
                lines.push(mono_line);
            }
        }
        Some(tl) if tl.counts.total > 0 => {
            lines.push(build_compact_repo_line(
                None,
                &tl.counts,
                tl.prod_code,
                None,
                inner_w,
                indent,
                "",
                false,
            ));
        }
        _ => {
            lines.push(Line::from(Span::styled(
                truncate(&format!("{indent}暂无仓库代码量统计"), inner_w),
                muted(),
            )));
        }
    }
    lines.push(build_change_footer_line(ls, inner_w, indent));
    lines
}

fn render_line_stats_card(frame: &mut Frame, app: &App, area: Rect) {
    let title_str = if app.lines_refreshing {
        " 代码量 (统计中…) ".to_string()
    } else if let Some(ref ls) = app.snapshot.line_stats {
        if ls.errors.is_empty() {
            " 代码量 ".to_string()
        } else {
            format!(" 代码量 ({} 仓读取失败) ", ls.errors.len())
        }
    } else {
        " 代码量 ".to_string()
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let block = rounded_block(
        Line::from(Span::styled(truncate(&title_str, inner_w.max(8)), muted())),
        false,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let lines = if let Some(ref ls) = app.snapshot.line_stats {
        build_line_stats_lines(ls, inner_w, "", app.repo_scope.as_deref())
    } else if let Some(ref err) = app.line_stats_error {
        vec![Line::from(Span::styled(
            truncate(&format!(" 统计失败：{err}"), inner_w),
            Style::default().fg(STATUS_FAILED),
        ))]
    } else if app.lines_refreshing {
        vec![Line::from(Span::styled(" 统计各仓库默认分支代码量中…", muted()))]
    } else {
        vec![Line::from(Span::styled(" 未加载（按 Q 刷新）", muted()))]
    };

    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn find_entry_depletion_note(acct: &AgyAccountItem, entry: &QuotaPoolEntry) -> String {
    let Some(est) = &acct.quota_estimate else {
        return String::new();
    };
    let mut matched: Option<&QuotaWindowEstimate> = None;
    for pe in &est.pools {
        if pe.pool == entry.pool {
            matched = if entry.window == "fiveHour" {
                pe.five_hour.as_ref()
            } else {
                pe.weekly.as_ref()
            };
        }
    }
    if matched.is_none() {
        let candidate = if entry.window == "fiveHour" {
            est.five_hour.as_ref()
        } else {
            est.weekly.as_ref()
        };
        if let Some(w) = candidate {
            if w.pool
                .as_deref()
                .is_none_or(|p| p.is_empty() || p == entry.pool)
            {
                matched = Some(w);
            }
        }
    }
    let Some(w) = matched else {
        return String::new();
    };
    match evaluate_window_outcome(acct, &entry.window, w) {
        Some(WindowEstimateOutcome::RunsOutIn {
            fast_m,
            mid_m,
            slow_m,
            reset_secs,
            alert: true,
        }) => {
            let compact = format_eta_compact(fast_m, mid_m, slow_m, reset_secs);
            if mid_m == 0 || compact == "即将用完" {
                "  ⚠ 即将用完".to_string()
            } else {
                let stripped = compact.strip_prefix('~').unwrap_or(&compact);
                format!("  ⚠ 约 {stripped} 用完")
            }
        }
        _ => String::new(),
    }
}

pub(crate) fn summarize_7d_trend(days: &[DailyTrendPoint]) -> (u64, Option<u64>, Option<u64>) {
    let merged: u64 = days.iter().map(|d| d.merged_count).sum();
    let total_chains: u64 = days.iter().map(|d| d.total_chains).sum();
    let first_pass: u64 = days.iter().map(|d| d.first_round_pass).sum();
    let pass_pct = (first_pass * 100 + total_chains / 2).checked_div(total_chains);
    let mut meds: Vec<u64> = days.iter().filter_map(|d| d.median_merge_secs).collect();
    meds.sort_unstable();
    let median = if meds.is_empty() {
        None
    } else {
        Some(meds[meds.len() / 2])
    };
    (merged, median, pass_pct)
}

fn render_recent_deliveries_card(
    frame: &mut Frame,
    app: &mut App,
    deliveries: &[RecentDeliveryItem],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Deliveries && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let title_str = format!(
        " 最近交付 (今日合入 {} · 近7d {}) ",
        pulse.merged_today,
        deliveries.len()
    );
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    if deliveries.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(" 近 7 天暂无已合入交付", muted()))),
                inner,
            );
        }
        return;
    }

    // 2 lines per delivery (header + one-line conclusion), scrollable over ALL 7-day deliveries.
    let items_per_view = (inner_h / 2).max(1);
    if app.overview_deliveries_sel >= deliveries.len() {
        app.overview_deliveries_sel = deliveries.len().saturating_sub(1);
    }
    let sel = app.overview_deliveries_sel;
    if sel < app.overview_deliveries_scroll {
        app.overview_deliveries_scroll = sel;
    } else if sel >= app.overview_deliveries_scroll + items_per_view {
        app.overview_deliveries_scroll = sel + 1 - items_per_view;
    }
    let max_scroll = deliveries.len().saturating_sub(items_per_view);
    if app.overview_deliveries_scroll > max_scroll {
        app.overview_deliveries_scroll = max_scroll;
    }

    let footer = if deliveries.len() > items_per_view {
        let first = app.overview_deliveries_scroll + 1;
        let last = (app.overview_deliveries_scroll + items_per_view).min(deliveries.len());
        format!(" {first}-{last}/{} · Enter 看结论 ", deliveries.len())
    } else {
        " Enter 看结论 ".to_string()
    };
    block = block.title_bottom(Line::from(Span::styled(footer, muted())));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::with_capacity(inner_h);
    for (idx, d) in deliveries
        .iter()
        .enumerate()
        .skip(app.overview_deliveries_scroll)
        .take(items_per_view)
    {
        let is_sel = focused && idx == sel;
        let when_raw = format_iso_local_short(&d.applied_at, &app.snapshot.today_ymd)
            .unwrap_or_else(|| "-".to_string());
        // Today -> `HH:MM` (5 cols); earlier day -> `MM-DD` (5 cols), never `11-25…`.
        let when = when_raw.split_whitespace().next().unwrap_or("-").to_string();
        let wid = d
            .work_id
            .as_deref()
            .map(|w| format!(" [{w}]"))
            .unwrap_or_default();
        let chg = if d.changes_files > 0 {
            format!("{}f +{}/-{}", d.changes_files, d.added, d.deleted)
        } else {
            String::new()
        };
        let dur = format_duration(Some(d.elapsed_seconds.max(0) as u64));
        let right = if chg.is_empty() {
            format!("{dur} · {}轮", d.rounds.max(1))
        } else {
            format!("{chg} · {dur} · {}轮", d.rounds.max(1))
        };
        let right_w = display_width(&right);
        let short_repo = short_repo_display(std::path::Path::new(&d.repo), &d.repo);
        let left_prefix = format!(
            "{} {} ",
            pad_right(&when, 5),
            pad_right(&truncate(&short_repo, 10), 10)
        );
        let name_budget = inner_w.saturating_sub(2 + display_width(&left_prefix) + right_w + 2);
        let name_col = pad_right(&truncate(&format!("{}{wid}", d.name), name_budget), name_budget);
        let line1_txt = format!("{left_prefix}{name_col} {right}");
        lines.push(style_overview_row(&line1_txt, STATUS_RUNNING, is_sel, inner_w));

        if lines.len() < inner_h {
            let head_tag = if d.applied_head.is_empty() {
                String::new()
            } else {
                format!(" (合入 {})", &d.applied_head[..d.applied_head.len().min(7)])
            };
            let conc_clean = clean_delivery_one_liner(&d.conclusion);
            let line2 = if conc_clean.is_empty() {
                format!("      └ 已合入{head_tag}")
            } else {
                format!("      └ {conc_clean}{head_tag}")
            };
            lines.push(Line::from(Span::styled(truncate(&line2, inner_w), muted())));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn clean_delivery_one_liner(raw: &str) -> String {
    for ln in raw.lines() {
        let stripped = ln.trim().trim_start_matches('#').trim();
        let cleaned = stripped
            .replace("**", "")
            .replace('`', "");
        let t = cleaned.trim();
        if t.is_empty()
            || matches!(
                t,
                "结论" | "核心结论" | "总结" | "Summary" | "Conclusion" | "摘要"
            )
        {
            continue;
        }
        return t.to_string();
    }
    String::new()
}

fn style_overview_row(text: &str, accent_color: Color, selected: bool, width: usize) -> Line<'static> {
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let clipped = truncate(text, width.saturating_sub(2));
        let pad = width.saturating_sub(2 + display_width(&clipped));
        Line::from(vec![
            Span::styled(
                "▎",
                Style::default()
                    .fg(accent_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let clipped = truncate(&format!(" {text}"), width);
        let st = if accent_color == Color::DarkGray {
            muted()
        } else {
            primary()
        };
        Line::from(Span::styled(clipped, st))
    }
}

/// Narrow-screen (`< 110` cols) single-column scrollable flow for `1 总览`:
/// ① 需要关注 → ② 正在运行与波次 → ④ 额度紧凑行 → ③ 工作表推进链 → ⑤ 最近交付
fn render_overview_narrow(frame: &mut Frame, app: &mut App, area: Rect) {
    let pulse = app.scoped_pulse();
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut lines: Vec<Line<'static>> = Vec::new();

    // ① 需要关注
    let att = app.overview_attention_entries();
    let table_alert_count = att
        .iter()
        .filter(|e| matches!(e, OverviewAttentionEntry::TableAlert { .. }))
        .count();
    let has_high_table_alert = att.iter().any(|e| match e {
        OverviewAttentionEntry::TableAlert {
            table_idx,
            alert_idx,
        } => app.snapshot.tables[*table_idx].alerts[*alert_idx].severity == "high",
        _ => false,
    });
    let attn_hdr = if table_alert_count > 0 {
        format!(
            "▸ 需要关注 (等你 {} · 待主控 {} · 外挂表 {})",
            pulse.owner_open, pulse.controller_pending, table_alert_count
        )
    } else {
        format!(
            "▸ 需要关注 (等你 {} · 待主控 {})",
            pulse.owner_open, pulse.controller_pending
        )
    };
    lines.push(Line::from(Span::styled(
        truncate(&attn_hdr, inner_w),
        Style::default()
            .fg(if has_high_table_alert {
                STATUS_FAILED
            } else if table_alert_count > 0 || pulse.owner_open > 0 || pulse.controller_pending > 0
            {
                STATUS_PENDING
            } else {
                STATUS_RUNNING
            })
            .add_modifier(Modifier::BOLD),
    )));
    if att.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate("  ✓ 所有者待拍板 0 · 待主控 0（无阻塞）", inner_w),
            Style::default().fg(STATUS_RUNNING),
        )));
    } else {
        for ent in &att {
            match ent {
                OverviewAttentionEntry::OwnerWork { work_idx } => {
                    let w = &app.snapshot.work[*work_idx];
                    let txt = format!("  ! [{}] {} · {}", w.id, w.display_title(), w.state_badge());
                    lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
                }
                OverviewAttentionEntry::TableAlert {
                    table_idx,
                    alert_idx,
                } => {
                    let tbl = &app.snapshot.tables[*table_idx];
                    let al = &tbl.alerts[*alert_idx];
                    let (glyph, col) = if al.severity == "high" {
                        ("▲", STATUS_FAILED)
                    } else {
                        ("!", STATUS_PENDING)
                    };
                    let txt = format!("  {glyph} [外挂表] {} · {}", tbl.title, al.message);
                    lines.push(Line::from(Span::styled(
                        truncate(&txt, inner_w),
                        Style::default().fg(col).add_modifier(Modifier::BOLD),
                    )));
                    if !al.next.trim().is_empty() {
                        let nxt = format!("    ↳ 下一步：{}", al.next.trim());
                        lines.push(Line::from(Span::styled(
                            truncate(&nxt, inner_w),
                            Style::default().fg(STATUS_QUEUED),
                        )));
                    }
                }
                OverviewAttentionEntry::PendingRun { repo_idx, run_idx } => {
                    let r = &app.snapshot.repos[*repo_idx].runs[*run_idx];
                    let txt = format!(
                        "  ◆ {} {} {}",
                        r.state_badge(),
                        r.display_repo_name(),
                        r.display_name_with_round()
                    );
                    lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
                }
                OverviewAttentionEntry::StaleFold { count } => {
                    let txt = format!("  ▸ 更早陈旧待处理 {count} 条（按 2 展开）");
                    lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
                }
            }
        }
    }
    lines.push(Line::raw(""));

    // ② 正在运行与波次
    let wave = &app.snapshot.eta.wave;
    let wave_clock = if app.repo_scope.is_none() {
        wave.wave_p50_clock
            .as_deref()
            .map(|c| format!(" · 本波 {c}"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    lines.push(Line::from(Span::styled(
        truncate(
            &format!(
                "▸ 正在运行 (在跑 {} · 排队 {}{wave_clock})",
                pulse.running_runs, pulse.queued_runs
            ),
            inner_w,
        ),
        Style::default()
            .fg(STATUS_RUNNING)
            .add_modifier(Modifier::BOLD),
    )));
    let running = app.overview_running_entries();
    if running.is_empty() {
        lines.push(Line::from(Span::styled("  空闲 · 无在跑或排队运行", muted())));
    } else {
        for &(ri, rj) in &running {
            let r = &app.snapshot.repos[ri].runs[rj];
            let eta = r.eta_badge().map(|(b, _)| b).unwrap_or("-");
            let elapsed = format_duration(r.elapsed_seconds.or(r.age_seconds));
            let remote_tag = r
                .remote_exec
                .as_ref()
                .map(|re| {
                    if re.active && re.running {
                        let c = re
                            .cmd
                            .as_deref()
                            .map(shorten_running_cmd)
                            .filter(|s| !s.is_empty())
                            .map(|s| format!(" {s}"))
                            .unwrap_or_default();
                        format!(" [@{}{c}]", re.host)
                    } else if re.active {
                        format!(" [@{} 排队]", re.host)
                    } else {
                        format!(" [@{}]", re.host)
                    }
                })
                .unwrap_or_default();
            let txt = format!(
                "  ● {} {} {}{remote_tag} ({elapsed} {eta})",
                r.state_badge(),
                r.display_repo_name(),
                r.display_name_with_round()
            );
            lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
        }
    }
    lines.push(Line::raw(""));

    // ④ 额度紧凑单行
    if let Some((txt, color)) = app
        .snapshot
        .disk_health
        .as_ref()
        .and_then(format_overview_disk_line)
    {
        let style = if color == Color::DarkGray {
            muted()
        } else {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        };
        lines.push(Line::from(Span::styled(truncate(&format!("▸ {txt}"), inner_w), style)));
        lines.push(Line::raw(""));
    }
    let an = &app.snapshot.analytics;
    let agy = &app.snapshot.agy_accounts;
    let is_auto_mode = agy.auto_switch.enabled;
    let host_lbl = agy.host_login_summary_for(&app.revealed_accounts);
    let del_lbl = if is_auto_mode {
        "auto 负载均衡".to_string()
    } else if let Some(active) = agy.active.as_deref().filter(|s| !s.is_empty()) {
        let disp = if app.is_account_revealed(active) {
            active.to_string()
        } else {
            mask_account_name(active)
        };
        format!("固定 {disp}")
    } else {
        "未设".to_string()
    };
    let quota_hdr = if !agy.accounts.is_empty() {
        format!(
            "▸ 额度 · 委派: {del_lbl} · 主控: {host_lbl} (24h {} · 7d {})",
            format_tokens_short(an.hourly_24h_total.iter().sum()),
            format_tokens_short(an.by_purpose.total())
        )
    } else {
        format!(
            "▸ 额度与消耗 (近24h {} · 近7d {})",
            format_tokens_short(an.hourly_24h_total.iter().sum()),
            format_tokens_short(an.by_purpose.total())
        )
    };
    lines.push(Line::from(Span::styled(
        truncate(&quota_hdr, inner_w),
        bold_primary(),
    )));
    if agy.accounts.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate("  未配置 agy 账号 · delegate agy account add", inner_w),
            muted(),
        )));
    } else {
        for acct in &agy.accounts {
            let acct_procs = agy.running_count_for(&acct.id);
            let (mark, role_sfx, row_style) = if acct.is_auth_failed() {
                ("⚠", String::new(), Style::default().fg(STATUS_FAILED))
            } else if is_auto_mode {
                if acct_procs > 0 {
                    (
                        "●",
                        format!(" (池内·{acct_procs}进程)"),
                        Style::default().fg(STATUS_RUNNING),
                    )
                } else {
                    ("·", " (池内)".to_string(), primary())
                }
            } else if acct.active {
                ("★", " (固定)".to_string(), primary())
            } else {
                ("·", " (闲置)".to_string(), primary())
            };
            let name = acct.display_name(app.is_account_revealed(&acct.id));
            let host_sfx = if agy.is_host_login(&acct.id) {
                " [主控]"
            } else if agy.is_pending_host_login(&acct.id) {
                " [待切主控]"
            } else {
                ""
            };
            let mut summary = format!("  {mark} {name}{host_sfx}{role_sfx}");
            if let Some(q) = &acct.quota {
                if q.is_auth_failed() {
                    summary.push_str("  ⚠ 登录已失效");
                } else if q.ok && !q.identity_mismatch {
                    if let Some(e) = q.entries.first() {
                        let ratio = (e.remaining_pct_x100 as f64 / 10000.0).clamp(0.0, 1.0);
                        let (fill, empty) = build_horiz_bar(ratio, 8);
                        let pct = (e.remaining_pct_x100 + 50) / 100;
                        let warn = find_entry_depletion_note(acct, e);
                        summary.push_str(&format!("  {fill}{empty} {pct}%{warn}"));
                    }
                } else if q.identity_mismatch {
                    summary.push_str("  ⚠ 身份不符，未更新");
                }
            }
            lines.push(Line::from(Span::styled(truncate(&summary, inner_w), row_style)));
        }
    }
    lines.push(Line::raw(""));

    // 远端/本地 GPU 算力（有状态时展示，无配置/不可达时静默隐藏）
    if let Some(ref gpu) = app.gpu {
        let hdr_style = if gpu.is_busy() {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else if gpu.stale {
            Style::default().fg(STATUS_PENDING)
        } else {
            Style::default().fg(STATUS_QUEUED).add_modifier(Modifier::BOLD)
        };
        let hdr_txt = if gpu.is_busy() {
            "▸ GPU 算力 · 计算中"
        } else if gpu.stale {
            "▸ GPU 算力 · 缓存旧"
        } else {
            "▸ GPU 算力 · 空闲"
        };
        lines.push(Line::from(Span::styled(
            truncate(hdr_txt, inner_w),
            hdr_style,
        )));
        lines.extend(build_gpu_detail_lines(
            app,
            gpu,
            inner_w,
            current_utc_epoch(),
        ));
        lines.push(Line::raw(""));
    }

    // Colab 算力（有状态时展示，无安装/未授权时静默隐藏）
    if let Some(ref colab) = app.colab {
        let hdr_style = if colab.idle_alert.is_some() {
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD)
        } else if colab.active_assignments > 0 {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else {
            bold_primary()
        };
        let cap_tag = if colab.is_multi_account() {
            let cap = colab
                .effective_capacity()
                .unwrap_or_else(|| colab.accounts.len().max(1) * 2);
            format!(" {}/{cap}", colab.active_assignments)
        } else {
            String::new()
        };
        let hdr_txt = if colab.idle_alert.is_some() {
            format!("▸ Colab 算力{cap_tag} · ⚠ 空转告警 (按 X 停机)")
        } else if colab.active_assignments > 0 {
            format!("▸ Colab 算力{cap_tag} · 运行中 (按 X 停机)")
        } else {
            format!("▸ Colab 算力{cap_tag} · 空闲")
        };
        lines.push(Line::from(Span::styled(
            truncate(&hdr_txt, inner_w),
            hdr_style,
        )));
        lines.extend(build_colab_detail_lines(
            app,
            colab,
            inner_w,
            current_utc_epoch(),
        ));
        lines.push(Line::raw(""));
    }

    // ⑤ 代码量
    lines.push(Line::from(Span::styled(
        truncate(
            if app.lines_refreshing {
                "▸ 代码量 (统计中…)"
            } else {
                "▸ 代码量"
            },
            inner_w,
        ),
        bold_primary(),
    )));
    if let Some(ref ls) = app.snapshot.line_stats {
        lines.extend(build_line_stats_lines(ls, inner_w, "  ", app.repo_scope.as_deref()));
    } else if let Some(ref err) = app.line_stats_error {
        lines.push(Line::from(Span::styled(
            truncate(&format!("  统计失败：{err}"), inner_w),
            Style::default().fg(STATUS_FAILED),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            if app.lines_refreshing {
                "  统计各仓库默认分支代码量中…"
            } else {
                "  未加载（按 Q 刷新）"
            },
            muted(),
        )));
    }
    lines.push(Line::raw(""));

    // ③ 工作表推进链
    let wc = app.filtered_work_counts();
    lines.push(Line::from(Span::styled(
        truncate(
            &format!(
                "▸ 工作表推进链 (推进 {} · 定时/暂缓 {})",
                wc.active_pool(),
                pulse.work_timed + pulse.work_deferred
            ),
            inner_w,
        ),
        Style::default()
            .fg(STATUS_QUEUED)
            .add_modifier(Modifier::BOLD),
    )));
    let wrows = app.overview_work_chain_rows();
    if wrows.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate("  当前无推进中工作链（按 2 查看工作表）", inner_w),
            muted(),
        )));
    } else {
        for r in &wrows {
            if let WorkRow::Item { work_idx, depth, .. } = r {
                let w = &app.snapshot.work[*work_idx];
                let indent = "  ".repeat((*depth).min(3) + 1);
                let txt = format!(
                    "{indent}{} [{}] {} · {}",
                    w.state_badge(),
                    w.id,
                    w.display_title(),
                    app.snapshot.work_live_status(w)
                );
                lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
            }
        }
    }
    lines.push(Line::raw(""));

    // ⑤ 最近交付
    let deliveries = app.overview_delivery_entries();
    lines.push(Line::from(Span::styled(
        truncate(
            &format!(
                "▸ 最近交付 (今日合入 {} · 近7d {})",
                pulse.merged_today,
                deliveries.len()
            ),
            inner_w,
        ),
        bold_primary(),
    )));
    if deliveries.is_empty() {
        lines.push(Line::from(Span::styled("  近 7 天暂无已合入交付", muted())));
    } else {
        for d in &deliveries {
            let when = format_iso_local_short(&d.applied_at, &app.snapshot.today_ymd)
                .unwrap_or_else(|| "-".to_string());
            let txt = format!(
                "  {when} [{}] {} ({}f · {}轮)",
                d.repo,
                d.name,
                d.changes_files,
                d.rounds.max(1)
            );
            lines.push(Line::from(Span::styled(truncate(&txt, inner_w), primary())));
        }
    }

    let max_scroll = lines.len().saturating_sub(inner_h);
    if app.overview_scroll > max_scroll {
        app.overview_scroll = max_scroll;
    }
    let footer = if lines.len() > inner_h && inner_h > 0 {
        format!(
            " {}-{}/{} ",
            app.overview_scroll + 1,
            (app.overview_scroll + inner_h).min(lines.len()),
            lines.len()
        )
    } else {
        String::new()
    };
    let mut block = rounded_block(
        Line::from(Span::styled(" 总览 ", bold_primary())),
        matches!(app.overlay, Overlay::None),
    );
    if !footer.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(footer, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.overview_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

#[cfg(test)]
mod tests {
    use super::{
        build_change_footer_line, build_compact_repo_line, build_line_stats_lines,
        build_size_gate_line, find_entry_depletion_note, format_lines_k, STATUS_PENDING,
    };
    use crate::model::*;

    #[test]
    fn find_entry_depletion_note_does_not_duplicate_imminent_wording() {
        let entry = QuotaPoolEntry {
            pool: "Gemini Models".to_string(),
            window: "fiveHour".to_string(),
            window_label: "5h".to_string(),
            remaining_pct_x100: 500,
            reset_at: String::new(),
            reset_in_seconds: Some(90),
        };
        let acct = AgyAccountItem {
            id: "slot-a".to_string(),
            email: String::new(),
            label: String::new(),
            active: true,
            added_at: String::new(),
            last_used_at: String::new(),
            last_synced_at: String::new(),
            token_expires_at: String::new(),
            file_count: 0,
            files: Vec::new(),
            source: String::new(),
            usage: AccountUsageStats::default(),
            quota: Some(AccountRealQuota {
                ok: true,
                entries: vec![entry.clone()],
                ..AccountRealQuota::default()
            }),
            quota_note: None,
            quota_estimate: Some(QuotaEstimate {
                five_hour: Some(QuotaWindowEstimate {
                    status: QuotaEtaStatus::Depletes,
                    alert: true,
                    fast_minutes: Some(1),
                    mid_minutes: Some(1),
                    slow_minutes: None,
                    reset_in_seconds: Some(90),
                    running_count: 1,
                    basis: "30m".to_string(),
                    pool: Some("Gemini Models".to_string()),
                    ..QuotaWindowEstimate::default()
                }),
                ..QuotaEstimate::default()
            }),
        };
        let note = find_entry_depletion_note(&acct, &entry);
        assert_eq!(note, "  ⚠ 即将用完");
    }

    #[test]
    fn format_lines_k_abbreviates_cleanly() {
        assert_eq!(format_lines_k(0), "0");
        assert_eq!(format_lines_k(850), "850");
        assert_eq!(format_lines_k(999), "999");
        assert_eq!(format_lines_k(1_000), "1k");
        assert_eq!(format_lines_k(1_250), "1.3k");
        assert_eq!(format_lines_k(60_000), "60k");
        assert_eq!(format_lines_k(62_345), "62.3k");
        assert_eq!(format_lines_k(99_949), "99.9k");
        assert_eq!(format_lines_k(99_950), "100k");
        assert_eq!(format_lines_k(542_400), "542k");
        assert_eq!(format_lines_k(542_710), "543k");
        assert_eq!(format_lines_k(999_499), "999k");
        assert_eq!(format_lines_k(999_500), "1M");
        assert_eq!(format_lines_k(1_250_000), "1.3M");
    }

    #[test]
    fn size_gate_boundary_exact_limit_and_negative_net_change() {
        let budget = RepoSizeBudget {
            prod_baseline: 50_000,
            prod_allowance: 5_000,
        };
        // Exact boundary (code == limit = 55,000): NOT exceeded, no alert line, inline remaining 0.
        assert!(build_size_gate_line(55_000, Some(budget), 64, "").is_none());
        let at_limit = build_compact_repo_line(
            Some(("api", 6)),
            &TotalLineCounts {
                code: 55_000,
                test: 2_000,
                docs: 500,
                total: 57_500,
            },
            None,
            Some(budget),
            64,
            "",
            "",
            false,
        );
        let at_limit_str: String = at_limit.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(at_limit_str.contains("剩0"), "{at_limit_str}");
        assert!(!at_limit_str.contains("需要整理"), "{at_limit_str}");

        // 1 line over limit (55,001 > 55,000): reached checkup milestone in yellow, delta = 55,001 - 50,000 = 5,001 -> 5k.
        let over = build_size_gate_line(55_001, Some(budget), 64, "").expect("milestone line");
        let over_str: String = over.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(over.spans[0].style.fg, Some(STATUS_PENDING));
        assert!(
            over_str.contains("· 距基线 +5k（达体检线 55k）· 体检或 lines baseline"),
            "{over_str}"
        );
        assert!(!over_str.contains("需要整理"), "{over_str}");

        // Narrow width falls back to `· 达体检线 +{delta}`
        let narrow_over = build_size_gate_line(55_001, Some(budget), 24, "").expect("narrow milestone");
        let narrow_str: String = narrow_over.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(narrow_str.contains("· 达体检线 +5k"), "{narrow_str}");
        assert!(!narrow_str.contains("需要整理"), "{narrow_str}");

        // Monolith summary line: N=0 emits nothing; N>0 emits single compact line with basename.
        let mut mono_ls = LineStatsSnapshot {
            total_lines: Some(TotalLinesSnapshot {
                counts: TotalLineCounts::default(),
                by_repo: vec![RepoTotalLines {
                    repo: "demo".into(),
                    counts: TotalLineCounts { code: 10_000, test: 500, docs: 100, total: 10_600 },
                    over_2500_count: 0,
                    ..RepoTotalLines::default()
                }],
                ..TotalLinesSnapshot::default()
            }),
            ..LineStatsSnapshot::default()
        };
        let no_mono = build_line_stats_lines(&mono_ls, 64, "", None);
        let no_mono_txt: String = no_mono
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!no_mono_txt.contains("巨石"), "{no_mono_txt}");

        let tl = mono_ls.total_lines.as_mut().unwrap();
        tl.by_repo[0].over_2500_count = 3;
        tl.by_repo[0].top_monolith = Some(MonolithFile {
            path: "crates/core/src/foo.rs".into(),
            prod_lines: 6_200,
        });
        let with_mono = build_line_stats_lines(&mono_ls, 64, "", None);
        let with_mono_txt: String = with_mono
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(with_mono_txt.contains("· 巨石 3（最大 foo.rs 6.2k）"), "{with_mono_txt}");

        // Unconfigured gate emits no redundant alert line.
        assert!(build_size_gate_line(10_000, None, 64, "").is_none());

        // Negative 7d net change displays U+2212 minus sign.
        let mut ls = LineStatsSnapshot::default();
        ls.win_7d.total = LineCountPair {
            added: 500,
            deleted: 1_900,
            churn: 2_400,
        };
        let footer = build_change_footer_line(&ls, 64, "");
        let footer_str: String = footer.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(footer_str.contains("改动  近 7 天日均 \u{2212}200"), "{footer_str}");
    }

    #[test]
    fn line_stats_highlights_active_scope_and_promotes_repo_past_top_six() {
        let mut by_repo = Vec::new();
        for idx in 1..=8 {
            by_repo.push(RepoTotalLines {
                repo: format!("repo-{idx}"),
                counts: TotalLineCounts {
                    code: (9 - idx as u64) * 10_000,
                    test: 1_000,
                    docs: 500,
                    total: (9 - idx as u64) * 10_000 + 1_500,
                },
                ..RepoTotalLines::default()
            });
        }
        let ls = LineStatsSnapshot {
            total_lines: Some(TotalLinesSnapshot {
                counts: TotalLineCounts::default(),
                by_repo,
                ..TotalLinesSnapshot::default()
            }),
            ..LineStatsSnapshot::default()
        };

        // Unscoped: top 6 repos only, no highlight marker, `… 其余 2 仓`
        let unscoped = build_line_stats_lines(&ls, 64, "", None);
        let unscoped_txt: String = unscoped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(unscoped_txt.contains("repo-1") && unscoped_txt.contains("repo-6"), "{unscoped_txt}");
        assert!(!unscoped_txt.contains("repo-7"), "{unscoped_txt}");
        assert!(!unscoped_txt.contains("▸ "), "{unscoped_txt}");
        assert!(unscoped_txt.contains("… 其余 2 仓"), "{unscoped_txt}");

        // Scoped to repo-7 (originally outside top 6): pulled into visible 6 with `▸ ` highlight
        let scoped = build_line_stats_lines(&ls, 64, "", Some("repo-7"));
        let scoped_txt: String = scoped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(scoped_txt.contains("▸ repo-7"), "repo-7 must be visible and highlighted:\n{scoped_txt}");
        assert!(scoped_txt.contains("repo-1"), "host-wide comparison must remain:\n{scoped_txt}");
        assert!(scoped_txt.contains("… 其余 2 仓"), "{scoped_txt}");
    }
}
