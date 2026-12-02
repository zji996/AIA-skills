#![forbid(unsafe_code)]
//! Compute resource panels: local/remote GPU and Colab detail cards & side-by-side layout.

use crate::app::App;
use crate::colab::{
    format_balance_1dp, format_balance_2dp, format_duration_short, format_elapsed_since,
    format_idle_reason_detail, format_rate_1dp, format_rate_2dp, format_relative_iso,
    ColabIdleAlert, ColabIdleReason, ColabState,
};
use crate::gpu::GpuState;
use crate::model::current_utc_epoch;
use crate::ui::{
    bold_primary, muted, primary, rounded_block, STATUS_FAILED, STATUS_PENDING, STATUS_QUEUED,
    STATUS_RUNNING,
};
use crate::width::{display_width, pad_right, truncate};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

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

