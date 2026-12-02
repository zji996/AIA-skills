#![forbid(unsafe_code)]
//! Modals & full-screen overlays: FullResult / DiffStat text viewer, CommandModal, Help,
//! and confirmation modals (account switch, host login switch, Colab stop).

use crate::app::{App, Overlay};
use crate::colab::{format_balance_2dp, format_rate_1dp};
use crate::markdown::render_markdown;
use crate::ui::{
    bold_primary, muted, primary, rounded_block, STATUS_FAILED, STATUS_PENDING, STATUS_QUEUED,
    STATUS_RUNNING,
};
use crate::width::{pad_right, truncate, wrap_text};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

pub(crate) fn render_text_overlay(frame: &mut Frame, app: &mut App, area: Rect, is_result: bool) {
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

pub(crate) fn render_command_modal(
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

pub(crate) fn render_help_modal(frame: &mut Frame, area: Rect) {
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


#[allow(clippy::too_many_arguments)]
pub(crate) fn render_account_switch_modal(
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
pub(crate) fn render_host_login_switch_modal(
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
pub(crate) fn render_colab_stop_modal(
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

