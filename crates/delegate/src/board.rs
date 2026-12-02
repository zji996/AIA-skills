//! Automatically maintained per-workspace delegation status board (`BOARD.md` or
//! `.delegate.json` `board`). Atomic projection from live run metadata and `history.jsonl`;
//! write errors log diagnostics and never block delegation operations.
use crate::archive;
use crate::common::*;
use crate::config;
use crate::history::{self, HistoryEntry};
use crate::runs;
use crate::work;
use crate::worktree;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn clean_inline(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_conclusion_sentence(conclusion: &str) -> String {
    for line in conclusion.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        // Skip bare markdown headings like `## 结论` so the actual finding shows up.
        let stripped = t.trim_start_matches('#').trim();
        if t.starts_with('#') && stripped.chars().count() <= 12 {
            continue;
        }
        let body = stripped
            .trim_start_matches(['-', '*', '•', ' '])
            .trim();
        if !body.is_empty() {
            return history::clip_chars(body, 60);
        }
    }
    history::clip_chars(&clean_inline(conclusion), 60)
}

fn format_duration_short(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 60 {
        format!("{s} 秒")
    } else if s < 3600 {
        format!("{} 分钟", s / 60)
    } else {
        format!("{} 小时 {} 分", s / 3600, (s % 3600) / 60)
    }
}

fn format_short_time(iso_str: &str) -> String {
    let Some(ts) = iso_epoch(iso_str) else {
        return "未知时间".into();
    };
    let today = format_time(true, "%Y-%m-%d");
    let day = format_epoch(ts, true, "%Y-%m-%d");
    if day == today {
        format_epoch(ts, true, "%H:%M")
    } else {
        format_epoch(ts, true, "%m-%d %H:%M")
    }
}

fn latest_step(run: &Path, meta: &Value) -> String {
    let evs = runs::events(run);
    if let Some(last) = evs.iter().rev().find(|x| {
        !["session", "turn", "result", "settled", "agent_end", "bash_done"].contains(&s(x, "e"))
    }) {
        let ev = s(last, "e");
        let detail = ["cmd", "path", "arg", "detail"]
            .iter()
            .map(|k| s(last, k))
            .find(|x| !x.is_empty())
            .unwrap_or("");
        if detail.is_empty() {
            return history::clip_chars(ev, 48);
        }
        let mut clean = clean_inline(detail);
        for root in [
            s(meta, "top"),
            s(meta, "workdir"),
            s(&meta["worktree"], "source"),
        ] {
            if !root.is_empty() {
                clean = clean.replace(&format!("{root}/"), "").replace(root, ".");
            }
        }
        return history::clip_chars(&format!("{ev}: {clean}"), 48);
    }
    "等待动作".into()
}

fn changes_scale(files_count: usize, added: i64, deleted: i64, dirs: &BTreeMap<String, usize>) -> String {
    if files_count == 0 {
        return "无改动".into();
    }
    let mut top: Vec<(&String, &usize)> = dirs.iter().collect();
    top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let dir_part = top
        .iter()
        .take(2)
        .map(|(d, c)| format!("{d} {c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = format!("改 {files_count} 文件 +{added}/-{deleted}");
    if !dir_part.is_empty() {
        out.push_str(&format!("（{dir_part}）"));
    }
    out
}

fn accept_short_verdict(meta: &Value, sum: &Value) -> &'static str {
    if sum["accept"].is_object() {
        if b(&sum["accept"], "notExecuted") {
            "验收未执行"
        } else if b(sum, "infrastructureFailure") {
            "验收基础设施失败"
        } else if b(&sum["accept"], "ok") {
            "验收通过"
        } else {
            "验收未通过"
        }
    } else if !s(meta, "accept").is_empty() {
        "验收未运行"
    } else {
        "未设验收"
    }
}

fn failure_reason(st: &str, sum: &Value) -> String {
    let label = history::state_label(st, false, false);
    if !sum["protectViolation"].is_null() {
        return format!("{label}：触及保护路径");
    }
    if !sum["sourceWriteViolation"].is_null() {
        return format!("{label}：写到了源仓库");
    }
    if !sum["readOnlyViolation"].is_null() {
        return format!("{label}：只读任务产生了写入");
    }
    if b(&sum["accept"], "notExecuted") || b(sum, "infrastructureFailure") {
        return format!("{label}：验收未执行（排队/基础设施）");
    }
    if st == "blocked_mainline" {
        return format!("{label}：主干阻塞（主干修复后自动重验）");
    }
    if st == "rejected" && sum["accept"].is_object() && !b(&sum["accept"], "ok") {
        return format!("{label}：验收未通过");
    }
    let err = s(sum, "error");
    if !err.is_empty() {
        return format!("{label}：{}", history::clip_chars(&clean_inline(err), 48));
    }
    let transient = s(sum, "transientError");
    if !transient.is_empty() {
        return format!(
            "{label}：{}",
            history::clip_chars(&clean_inline(transient), 48)
        );
    }
    label
}

fn failure_next_short(id: &str, st: &str, sum: &Value) -> String {
    if b(sum, "infrastructureFailure") || b(&sum["accept"], "notExecuted") {
        return format!("delegate reply {id} '重试验收'");
    }
    match st {
        "blocked_mainline" => "等待主干修复后自动重验".to_string(),
        "rejected" | "malformed" => format!("delegate reply {id} '<修正>' 或接手"),
        "timeout" | "stalled" => format!("delegate reply {id} '继续完成'（不计返工）"),
        "stopped" => format!("delegate clean {id}"),
        "needs-redispatch" => format!("delegate status {id} 获取重派命令"),
        _ => format!("delegate result {id} 或重派"),
    }
}

fn current_source_root() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    if let Some(top) = git_top(&cwd) {
        return Some(top);
    }
    // In tests or non-git cwds with explicit DELEGATE_RUNS, infer source repo from latest run.
    if env::var_os("DELEGATE_RUNS")
        .or_else(|| env::var_os("PI_DELEGATE_RUNS"))
        .is_some_and(|v| !v.is_empty())
    {
        if let Some(last) = runs::all_runs().last() {
            let meta = json(last.join("meta.json"));
            let root = history::source_root_for_meta(&meta);
            if !root.is_empty() {
                return Some(PathBuf::from(root));
            }
        }
    }
    None
}

pub fn resolve_board_path(key: &str, source_root: Option<&Path>) -> PathBuf {
    if let Some(root) = source_root.filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(cfg) = config::load(Some(root)) {
            if let Some(board) = cfg.value["board"].as_str().filter(|s| !s.trim().is_empty()) {
                let p = Path::new(board);
                return if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    root.join(p)
                };
            }
        }
    }
    history::history_dir_for_key(key).join("BOARD.md")
}

fn canonical_run(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn machine_in_flight_count(local_active: &[PathBuf]) -> usize {
    // Read-only scan of slot files: never block on `.start.lock`, because board refresh
    // is called from inside `start` and `admit_waiting` while `.start.lock` may be held.
    let mut set: HashSet<PathBuf> = fs::read_dir(state_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "slot"))
        .map(|entry| PathBuf::from(read(entry.path()).trim()))
        .filter(|run| run.join("meta.json").is_file() && runs::active(&runs::state(run)))
        .map(|p| canonical_run(&p))
        .collect();
    for run in local_active {
        set.insert(canonical_run(run));
    }
    set.len()
}

fn runs_in_root(runs_dir: Option<&Path>) -> Vec<PathBuf> {
    let Some(dir) = runs_dir.filter(|d| d.is_dir()) else {
        return runs::all_runs();
    };
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("meta.json").is_file())
        .collect();
    v.sort_by_key(|p| json(p.join("meta.json"))["startedNs"].as_u64().unwrap_or(0));
    v
}

pub fn render(key: &str) -> String {
    render_for(key, None)
}

pub fn render_for(key: &str, runs_dir: Option<&Path>) -> String {
    let all = runs_in_root(runs_dir);
    let hist_entries = history::load_entries(key);
    let hist_by_id: HashMap<String, &HistoryEntry> =
        hist_entries.iter().map(|e| (e.run.clone(), e)).collect();

    let replied_ids = runs::superseded_by_reply(&all, &hist_entries);

    let now = epoch() as i64;
    let day_cutoff = now - 86400;

    // Each vec holds (sort_ts, id, line) so every section is sorted oldest-on-top, newest-on-bottom.
    let mut running_rows: Vec<(i64, String, String)> = Vec::new();
    let mut pending_apply_rows: Vec<(i64, String, String)> = Vec::new();
    let mut pending_answer_rows: Vec<(i64, String, String)> = Vec::new();
    let mut applied_24h_map: HashMap<String, (i64, String)> = HashMap::new();
    let mut failed_rows: Vec<(i64, String, String)> = Vec::new();

    let mut running_exec = 0usize;
    let mut queued_count = 0usize;
    let mut local_active_paths = Vec::new();
    let mut all_known_ids = HashSet::<String>::new();

    for run in &all {
        let meta = json(run.join("meta.json"));
        let st = runs::state(run);
        let sum = json(run.join("summary.json"));
        let id = if !s(&meta, "run").is_empty() {
            s(&meta, "run").to_string()
        } else {
            run.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        all_known_ids.insert(id.clone());
        let name = clean_inline(s(&meta, "name"));
        let started_ts = meta["startedEpoch"]
            .as_i64()
            .or_else(|| iso_epoch(s(&meta, "startedAt")))
            .unwrap_or(now);
        let finished_iso = s(&sum, "finishedAt");
        let finished_ts = iso_epoch(finished_iso).unwrap_or(started_ts);

        let is_replied = replied_ids.contains(&id);
        let applied_json = json(run.join(".applied"));
        let applied_at = if !s(&meta, "appliedAt").is_empty() {
            s(&meta, "appliedAt").to_string()
        } else {
            s(&applied_json, "at").to_string()
        };
        let applied_head = if !s(&meta, "appliedHead").is_empty() {
            s(&meta, "appliedHead").to_string()
        } else {
            s(&applied_json, "head").to_string()
        };
        let is_applied = (run.join(".applied").exists() && !run.join(".generate-pending").exists())
            || !applied_at.is_empty();
        let has_explicit_read = !s(&meta, "resultReadAt").is_empty();
        let is_delivered_read =
            has_explicit_read || (run.join(".delivered").exists() && !run.join(".truncated").exists());

        // Track 24h applied runs from live dirs (merged with history below).
        if is_applied && !applied_at.is_empty() {
            if let Some(ts) = iso_epoch(&applied_at) {
                if ts >= day_cutoff {
                    let head_part = if applied_head.len() >= 7 {
                        format!(" · HEAD {}", &applied_head[..7])
                    } else if !applied_head.is_empty() {
                        format!(" · HEAD {applied_head}")
                    } else {
                        String::new()
                    };
                    let line = format!(
                        "- {name} · 合入 {}{head_part} · delegate show {id}",
                        format_short_time(&applied_at)
                    );
                    applied_24h_map.insert(id.clone(), (ts, line));
                }
            }
        }

        if matches!(st.as_str(), "running" | "starting" | "waiting" | "scouting") {
            local_active_paths.push(run.clone());
            let model_label = history::compact_model_label(
                s(&meta, "agent"),
                s(&meta, "model"),
                s(&meta, "modelName"),
                s(&meta, "tier"),
            );
            let tier_label = if !s(&meta, "tier").is_empty() {
                s(&meta, "tier")
            } else {
                "固定"
            };
            let prompt = history::extract_user_prompt(run, &meta);
            let first_line = history::clip_chars(&clean_inline(&history::prompt_first_line(&prompt)), 60);
            let (time_part, step_part) = if st == "waiting" {
                queued_count += 1;
                let q = crate::queue::status(run);
                let since_ts = q
                    .as_ref()
                    .and_then(|v| iso_epoch(s(v, "since")))
                    .unwrap_or(started_ts);
                let reason = q
                    .as_ref()
                    .map(|v| s(v, "reason").to_string())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "容量排队".into());
                (
                    format!("排队 {}", format_duration_short(now - since_ts)),
                    format!("排队中（{}）", history::clip_chars(&reason, 36)),
                )
            } else {
                running_exec += 1;
                (
                    format!("已跑 {}", format_duration_short(now - started_ts)),
                    latest_step(run, &meta),
                )
            };
            let line = format!(
                "- {name} · {model_label} · {tier_label} · {time_part} · {step_part} · {first_line} · delegate show {id}"
            );
            running_rows.push((started_ts, id, line));
            continue;
        }

        let unresolved_conflicts = sum["conflictMarkers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|path| {
                !worktree::conflict_labels(&Path::new(s(&meta["worktree"], "source")).join(path))
                    .is_empty()
            });

        if b(&sum, "question") {
            if !is_replied {
                let conclusion = history::extract_conclusion(&read(run.join("result.md")));
                let summary_line = first_conclusion_sentence(&conclusion);
                let line = format!(
                    "- {name} · 提问 · 交付 {} · {} · delegate show {id}",
                    format_short_time(finished_iso),
                    if summary_line.is_empty() {
                        "等待主控决定".into()
                    } else {
                        summary_line
                    }
                );
                pending_answer_rows.push((finished_ts, id, line));
            }
            continue;
        }

        if matches!(st.as_str(), "delivered" | "answered") {
            let changes_val = sum
                .get("pendingChanges")
                .filter(|v| v.is_object())
                .unwrap_or(&sum["changes"]);
            let pending_files = runs::chain_pending_apply_files(run, &meta, &sum, &all);
            let has_worktree_changes = pending_files > 0;
            if unresolved_conflicts || (has_worktree_changes && !is_applied && !is_replied) {
                let conclusion = history::extract_conclusion(&read(run.join("result.md")));
                let summary_line = first_conclusion_sentence(&conclusion);
                let (files, dirs) = history::files_and_dirs(run, &meta, &sum);
                let fc = changes_val["files"]
                    .as_u64()
                    .map(|x| x as usize)
                    .unwrap_or(files.len());
                let scale = changes_scale(
                    fc,
                    n(changes_val, "added"),
                    n(changes_val, "deleted"),
                    &dirs,
                );
                let verdict = if unresolved_conflicts {
                    "有冲突待解"
                } else {
                    accept_short_verdict(&meta, &sum)
                };
                let line = format!(
                    "- {name} · 交付 {} · {} · {scale} · {verdict} · delegate show {id}",
                    format_short_time(finished_iso),
                    if summary_line.is_empty() {
                        "已交付改动".into()
                    } else {
                        summary_line
                    }
                );
                pending_apply_rows.push((finished_ts, id, line));
            } else if !is_applied && !is_replied && !is_delivered_read {
                let conclusion = history::extract_conclusion(&read(run.join("result.md")));
                let summary_line = first_conclusion_sentence(&conclusion);
                let line = format!(
                    "- {name} · 待读 · 交付 {} · {} · delegate show {id}",
                    format_short_time(finished_iso),
                    if summary_line.is_empty() {
                        "已答复，待查看".into()
                    } else {
                        summary_line
                    }
                );
                pending_answer_rows.push((finished_ts, id, line));
            }
            continue;
        }

        // Failure or interruption states: rejected, failed, timeout, stalled, malformed,
        // crashed, killed, stopped, needs-redispatch.
        // Stay visible until replied to, explicitly read with `result`, applied, or cleaned.
        let handled = if st == "needs-redispatch" {
            false
        } else {
            is_replied || has_explicit_read || is_applied || run.join(".applied-cleaned").exists()
        };
        if !handled {
            let reason = failure_reason(&st, &sum);
            let next = failure_next_short(&id, &st, &sum);
            let line = format!("- {name} · {reason} · 下一步：{next} · delegate show {id}");
            failed_rows.push((finished_ts, id, line));
        }
    }

    // Merge 24h applied entries from history.jsonl (covers cleaned runs applied in last 24h).
    for e in &hist_entries {
        all_known_ids.insert(e.run.clone());
        if !e.applied_at.is_empty() && !applied_24h_map.contains_key(&e.run) {
            if let Some(ts) = iso_epoch(&e.applied_at) {
                if ts >= day_cutoff {
                    let head_part = if e.applied_head.len() >= 7 {
                        format!(" · HEAD {}", &e.applied_head[..7])
                    } else if !e.applied_head.is_empty() {
                        format!(" · HEAD {}", e.applied_head)
                    } else {
                        String::new()
                    };
                    let name = clean_inline(&e.name);
                    let line = format!(
                        "- {name} · 合入 {}{head_part} · delegate show {}",
                        format_short_time(&e.applied_at),
                        e.run
                    );
                    applied_24h_map.insert(e.run.clone(), (ts, line));
                }
            }
        }
    }

    running_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    pending_apply_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    pending_answer_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut applied_24h_rows: Vec<(i64, String, String)> = applied_24h_map
        .into_iter()
        .map(|(id, (ts, line))| (ts, id, line))
        .collect();
    applied_24h_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    failed_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let machine_total = machine_in_flight_count(&local_active_paths);
    let updated_hm = format_time(true, "%H:%M");

    let mut out = String::new();
    out.push_str(&format!(
        "在跑 {running_exec}（排队 {queued_count}）· 整机在途 {machine_total} · 待审合 {} · 待回答 {} · 24 小时内已合入 {} · 失败或中断 {} · 更新于 {updated_hm}\n",
        pending_apply_rows.len(),
        pending_answer_rows.len(),
        applied_24h_rows.len(),
        failed_rows.len(),
    ));

    type BoardRow = (i64, String, String);
    let sections: [(&str, &[BoardRow]); 5] = [
        ("在跑", &running_rows),
        ("待审合", &pending_apply_rows),
        ("待回答", &pending_answer_rows),
        ("24 小时内已合入", &applied_24h_rows),
        ("失败或中断", &failed_rows),
    ];
    for (title, rows) in sections {
        if rows.is_empty() {
            continue;
        }
        out.push_str(&format!("\n## {title}\n"));
        for (_, _, line) in rows {
            out.push_str(line);
            out.push('\n');
        }
    }

    let arch = archive::usage();
    let history_total = hist_by_id.len().max(all_known_ids.len());
    out.push('\n');
    let mut footer = format!(
        "归档占用：{}（{} 份） · 历史总计：{history_total} 条：delegate history",
        format_bytes(arch.bytes),
        arch.count
    );
    if arch.size_warning {
        footer.push_str(&format!(
            " · 提示：归档总量异常偏大（超过阈值 {}）",
            format_bytes(arch.warn_bytes)
        ));
    }
    if arch.fs_critical {
        if let Some(avail) = arch.fs_avail_bytes {
            footer.push_str(&format!(
                " · 警告：归档文件系统剩余仅 {}，将按最久未读淘汰可重建字节",
                format_bytes(avail)
            ));
        }
    }
    out.push_str(&footer);
    out.push('\n');
    out
}

fn write_atomic_to(lock_dir: &Path, board_path: &Path, content: &str) -> Res<()> {
    fs::create_dir_all(lock_dir).map_err(|e| e.to_string())?;
    let _guard = crate::locks::acquire(crate::locks::LockKind::Board, &lock_dir.join("board.lock"), true).map_err(|e| e.to_string())?;
    if let Some(parent) = board_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    atomic_write(board_path, content)?;
    Ok(())
}

fn refresh_with(
    key: &str,
    source_root: Option<&Path>,
    runs_dir: Option<&Path>,
) -> Res<(PathBuf, String)> {
    let board_path = resolve_board_path(key, source_root);
    let content = render_for(key, runs_dir);
    let lock_dir = history::history_dir_for_key(key);
    write_atomic_to(&lock_dir, &board_path, &content)?;
    Ok((board_path, content))
}

pub fn refresh_for_meta(meta: &Value) {
    let key = history::history_key_for_run(meta);
    let src = history::source_root_for_meta(meta);
    let source_root = (!src.is_empty()).then(|| PathBuf::from(&src));
    let runs_dir = Path::new(s(meta, "dir")).parent().map(Path::to_path_buf);
    if let Err(err) = refresh_with(&key, source_root.as_deref(), runs_dir.as_deref()) {
        eprintln!("delegate: board update failed: {err}");
    }
}

pub fn refresh_for_run(run: &Path) {
    let meta = json(run.join("meta.json"));
    if meta.is_object() {
        refresh_for_meta(&meta);
    } else {
        refresh_current();
    }
}

pub fn refresh_current() {
    let key = history::current_history_key();
    let src = current_source_root();
    if let Err(err) = refresh_with(&key, src.as_deref(), None) {
        eprintln!("delegate: board update failed: {err}");
    }
}

pub const BOARD_FLAGS: &[&str] = &["--path", "--resume", "--json"];

#[derive(Debug, Clone)]
pub struct ResumeActiveCard {
    pub id: String,
    pub title: String,
    pub state: String,
    pub state_label: String,
    pub stage: String,
    pub repo: String,
    pub latest_run: Option<String>,
    pub next: String,
}

#[derive(Debug, Clone)]
pub struct ResumeUnregisteredRun {
    pub run: String,
    pub name: String,
    pub state: String,
    pub tier: String,
    pub repo: String,
}

#[derive(Debug, Clone)]
pub struct ResumePendingDelivery {
    pub run: String,
    pub name: String,
    pub work_id: Option<String>,
    pub repo: String,
    pub files: usize,
    pub added: i64,
    pub deleted: i64,
    pub verdict: String,
    pub review_verdict: Option<String>,
    pub summary: String,
    pub next: String,
}

#[derive(Debug, Clone)]
pub struct ResumeOwnerItem {
    pub id: String,
    pub kind: String,
    pub kind_label: String,
    pub title: String,
    pub ask: String,
    pub recommendation: String,
    pub drop_hint: Option<String>,
    pub repo: String,
    pub waiting_secs: i64,
    pub waiting_age: String,
    pub blocking: Vec<String>,
    pub next: String,
}

#[derive(Debug, Clone)]
pub struct ResumeColabSummary {
    pub configured: bool,
    pub active: bool,
    pub idle_alert: bool,
    pub compact_line: String,
    pub alert_lines: Vec<String>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct ResumeTableSummary {
    pub line: String,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct ResumeBoard {
    pub generated_at: String,
    pub active_cards: Vec<ResumeActiveCard>,
    pub unregistered_active: Vec<ResumeUnregisteredRun>,
    pub pending_deliveries: Vec<ResumePendingDelivery>,
    pub owner_items: Vec<ResumeOwnerItem>,
    pub deferred_owner_count: usize,
    pub colab: ResumeColabSummary,
    pub tables: Vec<ResumeTableSummary>,
}

impl ResumeBoard {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": "resume",
            "generatedAt": self.generated_at,
            "counts": {
                "activeCards": self.active_cards.len(),
                "unregisteredActive": self.unregistered_active.len(),
                "pendingDeliveries": self.pending_deliveries.len(),
                "ownerItems": self.owner_items.len(),
                "colabIdleAlerts": self.colab.alert_lines.len(),
                "tables": self.tables.len(),
            },
            "activeCards": self.active_cards.iter().map(|c| {
                let mut obj = json!({
                    "id": c.id,
                    "title": c.title,
                    "state": c.state,
                    "stateLabel": c.state_label,
                    "stage": c.stage,
                    "repo": c.repo,
                    "next": c.next,
                });
                if let Some(ref run) = c.latest_run {
                    obj["latestRun"] = json!(run);
                }
                obj
            }).collect::<Vec<_>>(),
            "unregisteredActive": self.unregistered_active.iter().map(|r| json!({
                "run": r.run,
                "name": r.name,
                "state": r.state,
                "tier": r.tier,
                "repo": r.repo,
            })).collect::<Vec<_>>(),
            "pendingDeliveries": self.pending_deliveries.iter().map(|d| {
                let mut obj = json!({
                    "run": d.run,
                    "name": d.name,
                    "repo": d.repo,
                    "files": d.files,
                    "added": d.added,
                    "deleted": d.deleted,
                    "verdict": d.verdict,
                    "summary": d.summary,
                    "next": d.next,
                });
                if let Some(ref wid) = d.work_id {
                    obj["workId"] = json!(wid);
                }
                if let Some(ref rv) = d.review_verdict {
                    obj["reviewVerdict"] = json!(rv);
                }
                obj
            }).collect::<Vec<_>>(),
            "ownerItems": self.owner_items.iter().map(|o| {
                let mut obj = json!({
                    "id": o.id,
                    "kind": o.kind,
                    "kindLabel": o.kind_label,
                    "title": o.title,
                    "ask": o.ask,
                    "recommendation": o.recommendation,
                    "repo": o.repo,
                    "waitingSecs": o.waiting_secs,
                    "waitingAge": o.waiting_age,
                    "blocking": o.blocking,
                    "next": o.next,
                });
                if let Some(ref dh) = o.drop_hint {
                    obj["dropHint"] = json!(dh);
                }
                obj
            }).collect::<Vec<_>>(),
            "colab": self.colab.raw,
            "tables": self.tables.iter().map(|t| t.raw.clone()).collect::<Vec<_>>(),
        })
    }

    pub fn render_markdown(&self) -> String {
        let updated_hm = iso_epoch(&self.generated_at)
            .map(|ts| format_epoch(ts, true, "%H:%M"))
            .unwrap_or_else(|| format_time(true, "%H:%M"));
        let colab_brief = if self.colab.idle_alert {
            format!("⚠ 空转告警 {}", self.colab.alert_lines.len())
        } else if self.colab.active {
            self.colab
                .compact_line
                .strip_prefix("Colab: ")
                .unwrap_or(&self.colab.compact_line)
                .to_string()
        } else if self.colab.configured {
            self.colab
                .compact_line
                .strip_prefix("Colab: ")
                .unwrap_or("空闲")
                .to_string()
        } else {
            "未配置".to_string()
        };

        let mut out = String::new();
        out.push_str(&format!(
            "Board 恢复摘要（更新于 {updated_hm}）· 推进中卡片 {} · 待合入交付 {} · 待所有者拍板 {} · Colab：{colab_brief}\n",
            self.active_cards.len(),
            self.pending_deliveries.len(),
            self.owner_items.len(),
        ));

        out.push_str("\n## 推进中卡片\n");
        if self.active_cards.is_empty() && self.unregistered_active.is_empty() {
            out.push_str("- 无\n");
        } else {
            for c in &self.active_cards {
                let repo_part = if c.repo.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", c.repo)
                };
                let run_part = c
                    .latest_run
                    .as_deref()
                    .map(|r| format!(" · 运行 {r}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- [{}]{repo_part} {} · {}（{}）{run_part} · {}\n",
                    c.id, c.title, c.state_label, c.stage, c.next
                ));
            }
            for r in &self.unregistered_active {
                let repo_part = if r.repo.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.repo)
                };
                out.push_str(&format!(
                    "- [未登记]{repo_part} {} · {} · {} · delegate show {}\n",
                    r.name, r.tier, r.state, r.run
                ));
            }
        }

        out.push_str("\n## 待合入交付\n");
        if self.pending_deliveries.is_empty() {
            out.push_str("- 无\n");
        } else {
            for d in &self.pending_deliveries {
                let wid_part = d
                    .work_id
                    .as_deref()
                    .map(|w| format!(" [{w}]"))
                    .unwrap_or_default();
                let repo_part = if d.repo.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", d.repo)
                };
                let rv_part = d
                    .review_verdict
                    .as_deref()
                    .map(|v| format!(" · 审查 {v}"))
                    .unwrap_or_default();
                let sum_part = if d.summary.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", d.summary)
                };
                out.push_str(&format!(
                    "- {}{wid_part}{repo_part} · 改 {} 文件 +{}/-{} · {}{rv_part}{sum_part} · {}\n",
                    d.name, d.files, d.added, d.deleted, d.verdict, d.next
                ));
            }
        }

        out.push_str("\n## 待所有者拍板\n");
        if self.owner_items.is_empty() {
            out.push_str("- 无\n");
        } else {
            for o in &self.owner_items {
                let repo_part = if o.repo.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", o.repo)
                };
                let text = if o.ask.trim().is_empty() {
                    o.title.as_str()
                } else {
                    o.ask.as_str()
                };
                let age_part = if o.waiting_age.is_empty() {
                    String::new()
                } else {
                    format!(" · 已等 {}", o.waiting_age)
                };
                let blocking_part = if o.blocking.is_empty() {
                    String::new()
                } else {
                    format!(" · 阻塞 {}", o.blocking.join("、"))
                };
                let rec_part = if o.recommendation.is_empty() {
                    String::new()
                } else {
                    format!(" · 推荐：{}", history::clip_chars(&clean_inline(&o.recommendation), 48))
                };
                let drop_part = o
                    .drop_hint
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|h| format!(" · 新交付：{}", history::clip_chars(&clean_inline(h), 36)))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- [{}] [{}]{repo_part} {text}{age_part}{blocking_part}{rec_part}{drop_part} · {}\n",
                    o.id, o.kind_label, o.next
                ));
            }
        }
        if self.deferred_owner_count > 0 {
            out.push_str(&format!(
                "（另有 {} 项已暂缓：delegate work --owner --all）\n",
                self.deferred_owner_count
            ));
        }

        out.push_str("\n## Colab 状态\n");
        if self.colab.idle_alert {
            for alert in &self.colab.alert_lines {
                out.push_str(&format!("- {alert}\n"));
            }
        } else {
            out.push_str(&format!("- {}\n", self.colab.compact_line));
        }

        if !self.tables.is_empty() {
            out.push_str("\n## 外挂表\n");
            for t in &self.tables {
                out.push_str(&format!("- {}\n", t.line));
            }
        }

        out
    }
}

fn short_repo_name(repo: &str) -> String {
    let trimmed = repo.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed)
        .to_string()
}

fn work_state_priority(st: &str) -> u8 {
    match st {
        "attention" => 0,
        "active" => 1,
        "verify" => 2,
        "ready" => 3,
        "blocked" => 4,
        _ => 5,
    }
}

fn work_state_label(st: &str) -> &'static str {
    match st {
        "attention" => "需关注",
        "active" => "推进中",
        "verify" => "待结项",
        "ready" => "就绪",
        "blocked" => "等前置",
        "deferred" => "已暂缓",
        "done" => "已完成",
        _ => "进行中",
    }
}

fn run_stage_label(run: &Path, meta: &Value, sum: &Value, st: &str) -> String {
    match st {
        "scouting" => "探路中".into(),
        "waiting" => "排队中".into(),
        "starting" | "running" => {
            if run.join("stall-warning.json").is_file() {
                return "疑似卡住".into();
            }
            match s(meta, "phase") {
                "scouting" => "探路中".into(),
                "reviewing" => "审查中".into(),
                "accepting" => "验收中".into(),
                "delivering" => "收尾中".into(),
                _ => {
                    if run.join("remote-active.json").is_file() {
                        let rdoc = json(run.join("remote-active.json"));
                        let host = s(&rdoc, "host");
                        if !host.is_empty() {
                            return format!("远端运行@{host}");
                        }
                        return "远端运行中".into();
                    }
                    "运行中".into()
                }
            }
        }
        "delivered" => {
            if b(sum, "question") {
                "待决定".into()
            } else {
                "已交付待合入".into()
            }
        }
        "answered" => {
            if b(sum, "question") {
                "提问待答".into()
            } else {
                "已答复".into()
            }
        }
        "rejected" => "已拒收".into(),
        "blocked_mainline" => {
            if run.join(".applied").exists() || !s(meta, "appliedAt").trim().is_empty() {
                "已合入".into()
            } else {
                "主干阻塞".into()
            }
        }
        "timeout" | "stalled" | "failed" | "crashed" | "launch_failed" => "异常待处理".into(),
        _ => st.to_string(),
    }
}

pub fn build_resume_summary_in(
    state: &Path,
    cache: &Path,
    runs: &[PathBuf],
    now_epoch: i64,
) -> ResumeBoard {
    let generated_at = format_epoch(now_epoch, false, "%Y-%m-%dT%H:%M:%SZ");
    let work_items = work::load_readonly_in(state);
    let replied_ids = runs::superseded_by_reply(runs, &[]);

    struct LiveRunInfo {
        id: String,
        name: String,
        work_id: String,
        repo: String,
        state: String,
        stage: String,
        tier: String,
        is_active: bool,
        pending_delivery: Option<ResumePendingDelivery>,
    }

    let mut run_by_id: HashMap<String, LiveRunInfo> = HashMap::new();
    let mut pending_deliveries: Vec<(i64, String, ResumePendingDelivery)> = Vec::new();
    let mut unregistered_active: Vec<(i64, String, ResumeUnregisteredRun)> = Vec::new();

    for run in runs {
        if !run.join("meta.json").is_file() {
            continue;
        }
        let meta = json(run.join("meta.json"));
        let sum = json(run.join("summary.json"));
        let st = runs::state(run);
        let id = if !s(&meta, "run").is_empty() {
            s(&meta, "run").to_string()
        } else {
            run.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let name = clean_inline(s(&meta, "name"));
        let work_id = s(&meta, "workId").trim().to_string();
        let repo_full = crate::events::repo_for_meta(&meta);
        let repo = short_repo_name(&repo_full);
        let stage = run_stage_label(run, &meta, &sum, &st);
        let is_active = matches!(st.as_str(), "running" | "starting" | "waiting" | "scouting");
        let tier = {
            let t = s(&meta, "tier");
            if !t.is_empty() {
                t.to_string()
            } else if s(&meta, "mode") == "read-only" {
                "read-only".to_string()
            } else {
                "write".to_string()
            }
        };

        let is_replied = replied_ids.contains(&id)
            || !s(&meta, "repliedBy").is_empty()
            || !s(&meta, "supersededBy").is_empty();
        let applied_json = json(run.join(".applied"));
        let applied_at = if !s(&meta, "appliedAt").is_empty() {
            s(&meta, "appliedAt").to_string()
        } else {
            s(&applied_json, "at").to_string()
        };
        let is_applied = (run.join(".applied").exists() && !run.join(".generate-pending").exists())
            || !applied_at.is_empty();

        let started_ts = meta["startedEpoch"]
            .as_i64()
            .or_else(|| iso_epoch(s(&meta, "startedAt")))
            .unwrap_or(now_epoch);
        let finished_ts = iso_epoch(s(&sum, "finishedAt")).unwrap_or(started_ts);

        let unresolved_conflicts = sum["conflictMarkers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|path| {
                !worktree::conflict_labels(&Path::new(s(&meta["worktree"], "source")).join(path))
                    .is_empty()
            });

        let mut pending_delivery = None;
        if !b(&sum, "question") && matches!(st.as_str(), "delivered" | "answered") {
            let changes_val = sum
                .get("pendingChanges")
                .filter(|v| v.is_object())
                .unwrap_or(&sum["changes"]);
            let pending_files = runs::chain_pending_apply_files(run, &meta, &sum, runs);
            let has_worktree_changes = pending_files > 0;
            if unresolved_conflicts || (has_worktree_changes && !is_applied && !is_replied) {
                let conclusion = history::extract_conclusion(&read(run.join("result.md")));
                let summary_line = first_conclusion_sentence(&conclusion);
                let (files, _) = history::files_and_dirs(run, &meta, &sum);
                let fc = changes_val["files"]
                    .as_u64()
                    .map(|x| x as usize)
                    .unwrap_or(files.len().max(pending_files.max(0) as usize));
                let verdict = if unresolved_conflicts {
                    "有冲突待解".to_string()
                } else {
                    accept_short_verdict(&meta, &sum).to_string()
                };
                let review_verdict = {
                    let rv = s(&sum["review"], "verdict").trim();
                    (!rv.is_empty()).then(|| rv.to_string())
                };
                let delivery = ResumePendingDelivery {
                    run: id.clone(),
                    name: name.clone(),
                    work_id: (!work_id.is_empty()).then(|| work_id.clone()),
                    repo: repo.clone(),
                    files: fc,
                    added: n(changes_val, "added"),
                    deleted: n(changes_val, "deleted"),
                    verdict,
                    review_verdict,
                    summary: history::clip_chars(&summary_line, 48),
                    next: format!("delegate land {id}"),
                };
                pending_deliveries.push((finished_ts, id.clone(), delivery.clone()));
                pending_delivery = Some(delivery);
            }
        }

        if is_active && work_id.is_empty() {
            unregistered_active.push((
                started_ts,
                id.clone(),
                ResumeUnregisteredRun {
                    run: id.clone(),
                    name: name.clone(),
                    state: stage.clone(),
                    tier: tier.clone(),
                    repo: repo.clone(),
                },
            ));
        }

        run_by_id.insert(
            id.clone(),
            LiveRunInfo {
                id,
                name,
                work_id,
                repo,
                state: st,
                stage,
                tier,
                is_active,
                pending_delivery,
            },
        );
    }

    // Track runs already linked via work_items.runs so we don't duplicate them in unregistered_active.
    let mut linked_run_ids: HashSet<String> = HashSet::new();
    for w in &work_items {
        for rid in &w.runs {
            linked_run_ids.insert(rid.clone());
        }
    }
    unregistered_active.retain(|(_, id, _)| !linked_run_ids.contains(id));
    unregistered_active.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut active_cards: Vec<(u8, String, ResumeActiveCard)> = Vec::new();
    let mut owner_items: Vec<ResumeOwnerItem> = Vec::new();
    let mut deferred_owner_count: usize = 0;

    for w in &work_items {
        if w.state == "done" {
            continue;
        }
        if w.state == "deferred" {
            if w.owner
                .as_ref()
                .is_some_and(|o| matches!(o.kind.as_str(), "nod" | "act" | "card"))
            {
                deferred_owner_count += 1;
            }
            continue;
        }
        let repo = short_repo_name(&w.repo);
        if let Some(ref ow) = w.owner {
            if !matches!(ow.kind.as_str(), "nod" | "act" | "card") {
                continue;
            }
            let wait_secs = work::owner_waiting_secs(w, now_epoch);
            let wait_age = crate::eta::format_age_short(wait_secs);
            let blocking = work::owner_blocking_ids(&w.id, &work_items);
            owner_items.push(ResumeOwnerItem {
                id: w.id.clone(),
                kind: ow.kind.clone(),
                kind_label: work::OwnerInfo::kind_label(&ow.kind).to_string(),
                title: history::clip_chars(&clean_inline(&w.title), 60),
                ask: history::clip_chars(&clean_inline(&ow.ask), 80),
                recommendation: history::clip_chars(&clean_inline(&ow.recommendation), 80),
                drop_hint: (!ow.last_drop_hint.trim().is_empty())
                    .then(|| ow.last_drop_hint.trim().to_string()),
                repo,
                waiting_secs: wait_secs,
                waiting_age: wait_age,
                blocking,
                next: format!("delegate work show {}", w.id),
            });
            continue;
        }

        // Determine latest linked run (check explicit work.runs first, then any live run with workId == w.id).
        let latest_run_info = w
            .runs
            .iter()
            .rev()
            .find_map(|rid| run_by_id.get(rid))
            .or_else(|| {
                run_by_id
                    .values()
                    .filter(|r| r.work_id == w.id)
                    .max_by(|a, b| a.id.cmp(&b.id))
            });

        let latest_run = latest_run_info
            .map(|r| r.id.clone())
            .or_else(|| w.runs.last().cloned());

        let stage = if !w.apply_conflicts.is_empty() {
            format!("合入冲突（{} 文件）", w.apply_conflicts.len())
        } else if !w.claim_note.trim().is_empty() {
            let claim_ok = w.claim_until.trim().is_empty()
                || iso_epoch(w.claim_until.trim()).is_some_and(|ts| ts > now_epoch);
            if claim_ok {
                format!("主控处理中：{}", history::clip_chars(&clean_inline(&w.claim_note), 28))
            } else {
                latest_run_info
                    .map(|r| r.stage.clone())
                    .unwrap_or_else(|| work_state_label(&w.state).to_string())
            }
        } else if let Some(info) = latest_run_info {
            let _ = (&info.name, &info.repo, &info.state, &info.tier, info.is_active);
            info.stage.clone()
        } else if w.state == "blocked" && !w.wait_on.is_empty() {
            format!("等 {}", history::clip_chars(&w.wait_on.join(", "), 36))
        } else if w.applied && w.state == "verify" {
            "已合入待结项".into()
        } else {
            work_state_label(&w.state).to_string()
        };

        let next = if let Some(info) = latest_run_info {
            if info.pending_delivery.is_some() {
                format!("delegate land {}", info.id)
            } else {
                format!("delegate work show {}", w.id)
            }
        } else {
            format!("delegate work show {}", w.id)
        };

        active_cards.push((
            work_state_priority(&w.state),
            w.id.clone(),
            ResumeActiveCard {
                id: w.id.clone(),
                title: history::clip_chars(&clean_inline(&w.title), 60),
                state: w.state.clone(),
                state_label: work_state_label(&w.state).to_string(),
                stage,
                repo,
                latest_run,
                next,
            },
        ));
    }

    active_cards.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    pending_deliveries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    owner_items.sort_by(|a, b| {
        (!b.blocking.is_empty())
            .cmp(&(!a.blocking.is_empty()))
            .then_with(|| b.waiting_secs.cmp(&a.waiting_secs))
            .then_with(|| a.id.cmp(&b.id))
    });

    let colab = match crate::colab::inspect_readonly_in(cache, now_epoch) {
        Some(snap) => {
            let alert_lines = snap.format_status_alert_lines();
            let compact_line = if let Some(line) = snap.format_status_compact_line() {
                line
            } else if snap.has_idle_alert() {
                alert_lines
                    .first()
                    .cloned()
                    .unwrap_or_else(|| format!("Colab: ⚠ 空转告警 · 剩 {:.2} CU", snap.balance))
            } else if !snap.accounts.is_empty() {
                format!(
                    "Colab: 空闲 · 剩 {:.2} CU（{} 账号）",
                    snap.balance,
                    snap.accounts.len()
                )
            } else {
                format!("Colab: 空闲 · 剩 {:.2} CU", snap.balance)
            };
            ResumeColabSummary {
                configured: true,
                active: snap.is_active(),
                idle_alert: snap.has_idle_alert(),
                compact_line,
                alert_lines,
                raw: snap.to_summary_json(),
            }
        }
        None => ResumeColabSummary {
            configured: false,
            active: false,
            idle_alert: false,
            compact_line: "Colab: 未配置".to_string(),
            alert_lines: Vec::new(),
            raw: json!({"configured": false}),
        },
    };

    let cur_repo = crate::owner_drop::current_repo_fast();
    let cur_repo_key = cur_repo
        .as_deref()
        .map(|p| crate::owner_drop::canonical_repo_key(&p.to_string_lossy()))
        .unwrap_or_default();
    let table_repos =
        crate::tables::collect_target_repos(state, &work_items, cur_repo.as_deref(), &[]);
    let loaded_tables = crate::tables::inspect_repos_readonly(&table_repos, now_epoch);
    let table_remind = if loaded_tables.is_empty() {
        crate::tables::TableRemindState::default()
    } else {
        crate::tables::TableRemindState::load(state)
    };
    let tables: Vec<ResumeTableSummary> = loaded_tables
        .into_iter()
        .filter(|lt| lt.is_visible_in_resume())
        .map(|lt| {
            let is_cur = cur_repo_key.is_empty() || lt.repo_key == cur_repo_key;
            let sn = table_remind.active_table_snooze(&lt.repo_key, &lt.config.id, now_epoch);
            let line = lt.format_l0_line(is_cur, sn);
            let raw = lt.to_summary_json();
            ResumeTableSummary { line, raw }
        })
        .collect();

    ResumeBoard {
        generated_at,
        active_cards: active_cards.into_iter().map(|(_, _, c)| c).collect(),
        unregistered_active: unregistered_active.into_iter().map(|(_, _, r)| r).collect(),
        pending_deliveries: pending_deliveries.into_iter().map(|(_, _, d)| d).collect(),
        owner_items,
        deferred_owner_count,
        colab,
        tables,
    }
}

pub fn build_resume_summary() -> ResumeBoard {
    let state = state_dir();
    let cache = cache_dir();
    let index = crate::index::load_index(&state);
    let runs: Vec<PathBuf> = runs::all_machine_runs_sorted_with_index(&state, &index)
        .into_iter()
        .map(|(_, run_dir)| run_dir)
        .collect();
    build_resume_summary_in(&state, &cache, &runs, epoch() as i64)
}

pub fn command(args: &[String]) -> Res<i32> {
    let mut show_path = false;
    let mut resume = false;
    let mut json_mode = false;
    for arg in args {
        match arg.as_str() {
            "--path" => show_path = true,
            "--resume" => resume = true,
            "--json" => json_mode = true,
            other => {
                return Err(unrecognized_arg(other, BOARD_FLAGS, "board"));
            }
        }
    }
    if show_path && (resume || json_mode) {
        return Err("--path cannot be combined with --resume or --json".into());
    }
    if resume || json_mode {
        let summary = build_resume_summary();
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&summary.to_json()).unwrap_or_else(|_| "{}".into())
            );
        } else {
            print!("{}", summary.render_markdown());
        }
        return Ok(0);
    }
    let key = history::current_history_key();
    let src = current_source_root();
    let board_path = resolve_board_path(&key, src.as_deref());
    if show_path {
        println!("{}", board_path.display());
        return Ok(0);
    }
    let content = render(&key);
    let lock_dir = history::history_dir_for_key(&key);
    if let Err(err) = write_atomic_to(&lock_dir, &board_path, &content) {
        eprintln!(
            "delegate: board update failed ({}): {err}",
            board_path.display()
        );
    }
    print!("{content}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_atomic_board_writes_never_produce_partial_file() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-board-atomic-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let lock_dir = dir.join("lock");
        let target = dir.join("BOARD.md");
        fs::create_dir_all(&lock_dir).unwrap();

        let bodies: Vec<String> = (0..8)
            .map(|i| {
                format!(
                    "在跑 {i}（排队 0）· 整机在途 {i} · 待审合 0 · 待回答 0 · 24 小时内已合入 0 · 失败或中断 0 · 更新于 02:00\n{}\nEND-{i}\n",
                    format!("- task-{i} · line payload\n").repeat(64)
                )
            })
            .collect();

        let mut handles = Vec::new();
        for body in bodies.clone() {
            let lock_dir = lock_dir.clone();
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    write_atomic_to(&lock_dir, &target, &body).unwrap();
                    let observed = fs::read_to_string(&target).unwrap();
                    assert!(
                        observed.starts_with("在跑 ") && observed.contains("\nEND-"),
                        "observed torn/partial board file: {observed:?}"
                    );
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_content = fs::read_to_string(&target).unwrap();
        assert!(bodies.contains(&final_content));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_conclusion_sentence_skips_bare_heading() {
        assert_eq!(
            first_conclusion_sentence("## 结论\n已修复头像上传 500。\n\n## 证据\na.rs:1"),
            "已修复头像上传 500。"
        );
        assert_eq!(
            first_conclusion_sentence("- 发现 2 处竞态条件"),
            "发现 2 处竞态条件"
        );
    }

    #[test]
    fn board_resume_summary_renders_cards_deliveries_owner_and_colab_in_md_and_json() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-board-resume-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let runs_dir = dir.join("runs");
        let repo = dir.join("my-repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&runs_dir).unwrap();
        fs::create_dir_all(&repo).unwrap();

        let now = 1_796_000_000i64;

        // 1) Seed work.jsonl with active card, blocked card, done card, and owner decision item.
        let work_lines = [
            json!({
                "id": "W001",
                "title": "打通自动挂卡核心能力",
                "repo": repo.to_string_lossy(),
                "state": "active",
                "runs": ["20261130-100000-auto-card"],
                "createdAt": "2026-11-30T02:00:00Z",
                "updatedAt": "2026-11-30T02:00:00Z",
                "stateSince": "2026-11-30T02:00:00Z",
                "origin": "auto",
            }),
            json!({
                "id": "W002",
                "title": "补全文档与发布说明",
                "repo": repo.to_string_lossy(),
                "state": "blocked",
                "waitOn": ["work_applied:W001"],
                "createdAt": "2026-11-30T02:05:00Z",
                "updatedAt": "2026-11-30T02:05:00Z",
                "stateSince": "2026-11-30T02:05:00Z",
                "origin": "manual",
            }),
            json!({
                "id": "W003",
                "title": "已完成的历史任务",
                "repo": repo.to_string_lossy(),
                "state": "done",
                "createdAt": "2026-11-29T02:00:00Z",
                "updatedAt": "2026-11-29T03:00:00Z",
                "stateSince": "2026-11-29T03:00:00Z",
                "origin": "manual",
            }),
            json!({
                "id": "Q01",
                "title": "确认是否发布 6.66.0",
                "repo": repo.to_string_lossy(),
                "state": "attention",
                "owner": {
                    "kind": "nod",
                    "ask": "是否合入后立刻发版",
                    "recommendation": "合入验证通过后再统一发版",
                    "ifUndecided": "先留在 Unreleased",
                    "cost": "1 分钟",
                },
                "createdAt": "2026-11-30T02:10:00Z",
                "updatedAt": "2026-11-30T02:10:00Z",
                "stateSince": "2026-11-30T02:10:00Z",
                "origin": "manual",
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(state.join("work.jsonl"), format!("{work_lines}\n")).unwrap();

        // 2) Seed a pending delivery run linked to W001, plus an already-applied run (excluded),
        //    plus an unregistered active scout run.
        let r_deliv = runs_dir.join("20261130-100000-auto-card");
        fs::create_dir_all(&r_deliv).unwrap();
        write_json(
            &r_deliv.join("meta.json"),
            &json!({
                "run": "20261130-100000-auto-card",
                "name": "auto-card",
                "mode": "write",
                "tier": "write",
                "workId": "W001",
                "workdir": repo,
                "startedEpoch": now - 600,
                "accept": "cargo test",
                "worktree": {"source": repo, "path": r_deliv.join("wt")},
            }),
        )
        .unwrap();
        write_json(
            &r_deliv.join("summary.json"),
            &json!({
                "state": "delivered",
                "finishedAt": "2026-11-30T02:20:00Z",
                "changes": {"files": 3, "added": 120, "deleted": 15},
                "accept": {"ok": true},
                "review": {"verdict": "PASS"},
            }),
        )
        .unwrap();
        fs::write(r_deliv.join("exit_code"), "0\n").unwrap();
        fs::write(r_deliv.join("result.md"), "已完成自动挂卡实现并通过测试。\n").unwrap();

        let r_applied = runs_dir.join("20261130-090000-old-landed");
        fs::create_dir_all(&r_applied).unwrap();
        write_json(
            &r_applied.join("meta.json"),
            &json!({
                "run": "20261130-090000-old-landed",
                "name": "old-landed",
                "mode": "write",
                "workdir": repo,
                "startedEpoch": now - 3600,
                "appliedAt": "2026-11-30T01:30:00Z",
                "worktree": {"source": repo, "path": r_applied.join("wt")},
            }),
        )
        .unwrap();
        write_json(
            &r_applied.join("summary.json"),
            &json!({
                "state": "delivered",
                "changes": {"files": 1, "added": 5, "deleted": 1},
            }),
        )
        .unwrap();
        fs::write(r_applied.join("exit_code"), "0\n").unwrap();

        let r_scout = runs_dir.join("20261130-101500-scout-live");
        fs::create_dir_all(&r_scout).unwrap();
        write_json(
            &r_scout.join("meta.json"),
            &json!({
                "run": "20261130-101500-scout-live",
                "name": "scout-live",
                "mode": "read-only",
                "tier": "scout",
                "workdir": repo,
                "startedEpoch": now - 30,
                "pid": std::process::id(),
            }),
        )
        .unwrap();
        fs::write(r_scout.join("launch.pid"), format!("{}\n", std::process::id())).unwrap();

        // 3) Seed a read-only colab-status.json in `cache`.
        write_json(
            &cache.join("colab-status.json"),
            &json!({
                "updatedAt": format_epoch(now - 20, false, "%Y-%m-%dT%H:%M:%SZ"),
                "balance": 120.5,
                "usageRate": 13.08,
                "activeAssignments": 1,
                "gpu": "A100",
                "runName": "exp-v3",
                "step": "400",
                "sessions": [{
                    "name": "train-a100",
                    "gpu": "A100",
                    "state": "active",
                    "runName": "exp-v3",
                    "step": "400",
                    "remoteIndependent": true,
                    "lastLogAt": now - 15,
                }],
            }),
        )
        .unwrap();

        let runs_list = vec![r_applied, r_deliv, r_scout];
        let summary = build_resume_summary_in(&state, &cache, &runs_list, now);

        assert_eq!(summary.active_cards.len(), 2);
        assert_eq!(summary.active_cards[0].id, "W001");
        assert_eq!(summary.active_cards[0].stage, "已交付待合入");
        assert_eq!(summary.active_cards[0].next, "delegate land 20261130-100000-auto-card");
        assert_eq!(summary.active_cards[1].id, "W002");
        assert!(summary.active_cards[1].stage.contains("work_applied:W001"));

        assert_eq!(summary.unregistered_active.len(), 1);
        assert_eq!(summary.unregistered_active[0].name, "scout-live");

        assert_eq!(summary.pending_deliveries.len(), 1);
        assert_eq!(summary.pending_deliveries[0].run, "20261130-100000-auto-card");
        assert_eq!(summary.pending_deliveries[0].work_id.as_deref(), Some("W001"));
        assert_eq!(summary.pending_deliveries[0].review_verdict.as_deref(), Some("PASS"));

        assert_eq!(summary.owner_items.len(), 1);
        assert_eq!(summary.owner_items[0].id, "Q01");
        assert_eq!(summary.owner_items[0].kind, "nod");

        assert!(summary.colab.configured);
        assert!(summary.colab.active);
        assert!(!summary.colab.idle_alert);
        assert!(summary.colab.compact_line.contains("A100"));
        assert!(summary.colab.compact_line.contains("exp-v3 step 400"));

        let md = summary.render_markdown();
        assert!(md.contains("Board 恢复摘要"));
        assert!(md.contains("## 推进中卡片"));
        assert!(md.contains("[W001]"));
        assert!(md.contains("[W002]"));
        assert!(!md.contains("W003"));
        assert!(md.contains("## 待合入交付"));
        assert!(md.contains("delegate land 20261130-100000-auto-card"));
        assert!(md.contains("## 待所有者拍板"));
        assert!(md.contains("[Q01] [点头]"));
        assert!(md.contains("## Colab 状态"));
        assert!(md.contains("A100"));

        let js = summary.to_json();
        assert_eq!(js["mode"], "resume");
        assert_eq!(js["counts"]["activeCards"], 2);
        assert_eq!(js["counts"]["pendingDeliveries"], 1);
        assert_eq!(js["counts"]["ownerItems"], 1);
        assert_eq!(js["colab"]["configured"], true);

        // Mutually exclusive flags rejected cleanly.
        assert!(command(&["--path".into(), "--resume".into()]).is_err());
        assert!(command(&["--path".into(), "--json".into()]).is_err());

        // Missing colab-status.json degrades gracefully to `configured: false`.
        let empty_cache = dir.join("empty-cache");
        fs::create_dir_all(&empty_cache).unwrap();
        let summary_no_colab = build_resume_summary_in(&state, &empty_cache, &runs_list, now);
        assert!(!summary_no_colab.colab.configured);
        assert_eq!(summary_no_colab.colab.compact_line, "Colab: 未配置");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_owner_items_show_ask_age_blocking_order_exclude_direction_and_note_deferred() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-board-owner-resume-{}-{}",
            std::process::id(),
            epoch()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("state");
        let cache = dir.join("cache");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let now = iso_epoch("2026-12-01T12:00:00Z").unwrap();
        let work_lines = [
            json!({
                "id": "D001",
                "title": "长期架构方向",
                "repo": "/tmp/demo-repo",
                "state": "active",
                "owner": {"kind": "direction", "ask": "是否转向微服务？"},
                "createdAt": "2026-11-20T00:00:00Z",
                "stateSince": "2026-11-20T00:00:00Z",
            }),
            json!({
                "id": "Q01",
                "title": "旧待拍板标题",
                "repo": "/tmp/demo-repo",
                "state": "attention",
                "owner": {"kind": "nod", "ask": "是否允许删旧表？", "recommendation": "建议删"},
                "createdAt": "2026-11-30T00:00:00Z",
                "stateSince": "2026-11-30T00:00:00Z",
            }),
            json!({
                "id": "Q02",
                "title": "新阻塞项标题",
                "repo": "/tmp/demo-repo",
                "state": "attention",
                "owner": {"kind": "act", "ask": "请提供测试证书", "recommendation": "上传到 drop"},
                "createdAt": "2026-12-01T10:00:00Z",
                "stateSince": "2026-12-01T10:00:00Z",
            }),
            json!({
                "id": "Q03",
                "title": "空问句回退标题",
                "repo": "/tmp/demo-repo",
                "state": "attention",
                "owner": {"kind": "card", "ask": "", "recommendation": "看报告"},
                "createdAt": "2026-12-01T11:30:00Z",
                "stateSince": "2026-12-01T11:30:00Z",
            }),
            json!({
                "id": "Q04",
                "title": "已暂缓所有者项",
                "repo": "/tmp/demo-repo",
                "state": "deferred",
                "deferReason": "等下周",
                "deferUntil": "2026-12-10T00:00:00Z",
                "owner": {"kind": "nod", "ask": "下周是否上线？", "recommendation": "建议"},
                "createdAt": "2026-12-01T00:00:00Z",
                "stateSince": "2026-12-01T00:00:00Z",
            }),
            json!({
                "id": "W318",
                "title": "配置证书并验证",
                "repo": "/tmp/demo-repo",
                "state": "blocked",
                "waitOn": ["owner:Q02"],
                "createdAt": "2026-12-01T10:00:00Z",
                "stateSince": "2026-12-01T10:00:00Z",
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        fs::write(state.join("work.jsonl"), work_lines).unwrap();

        let summary = build_resume_summary_in(&state, &cache, &[], now);
        // Excludes D001 (direction) and Q04 (deferred); keeps Q02, Q01, Q03.
        assert_eq!(summary.owner_items.len(), 3);
        assert_eq!(summary.deferred_owner_count, 1);
        // Sorted by blocking first (Q02 blocks W318), then longest wait (Q01 = 36h > Q03 = 30m).
        assert_eq!(summary.owner_items[0].id, "Q02");
        assert_eq!(summary.owner_items[0].blocking, vec!["W318".to_string()]);
        assert_eq!(summary.owner_items[0].waiting_secs, 7200);
        assert_eq!(summary.owner_items[0].waiting_age, "2h");
        assert_eq!(summary.owner_items[1].id, "Q01");
        assert_eq!(summary.owner_items[2].id, "Q03");

        let md = summary.render_markdown();
        assert!(md.contains("待所有者拍板 3"), "{md}");
        assert!(!md.contains("[D001]"), "direction must be excluded: {md}");
        assert!(md.contains("请提供测试证书"), "must render ask not just title: {md}");
        assert!(md.contains("已等 2h"), "{md}");
        assert!(md.contains("阻塞 W318"), "{md}");
        assert!(md.contains("是否允许删旧表？"), "must render Q01 ask: {md}");
        assert!(md.contains("空问句回退标题"), "empty ask falls back to title: {md}");
        assert!(md.contains("（另有 1 项已暂缓：delegate work --owner --all）"), "{md}");

        let js = summary.to_json();
        assert_eq!(js["counts"]["ownerItems"], 3);
        assert_eq!(js["ownerItems"][0]["id"], "Q02");
        assert_eq!(js["ownerItems"][0]["waitingSecs"], 7200);
        assert_eq!(js["ownerItems"][0]["waitingAge"], "2h");
        assert_eq!(js["ownerItems"][0]["blocking"], json!(["W318"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_summary_shows_external_tables_only_when_non_empty_alerting_or_stale() {
        let dir = env::temp_dir().join(format!(
            "delegate-board-resume-tables-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let cache = dir.join("cache");
        let repo = dir.join("norvane");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(repo.join(".local/run")).unwrap();
        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();

        write_json(state.join("repos.json"), &json!([repo.to_string_lossy()])).unwrap();
        write_json(
            repo.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "gpu-queue",
                        "title": "GPU 训练队列",
                        "snapshotPath": ".local/run/gpu.json",
                        "refreshCmd": "echo sync",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        // 1. Missing snapshot -> entire ## 外挂表 section hidden
        let s1 = build_resume_summary_in(&state, &cache, &[], now);
        assert!(s1.tables.is_empty());
        assert!(!s1.render_markdown().contains("## 外挂表"));

        // 2. Fresh snapshot with empty rows & empty alerts -> still hidden
        let snap_path = repo.join(".local/run/gpu.json");
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "staleAfterSeconds": 900,
                "summary": "",
                "alerts": [],
                "rows": []
            }),
        )
        .unwrap();
        let s2 = build_resume_summary_in(&state, &cache, &[], now);
        assert!(s2.tables.is_empty());
        assert!(!s2.render_markdown().contains("## 外挂表"));

        // 3. Stale empty snapshot -> visible and marked (过旧 ...)
        let s3 = build_resume_summary_in(&state, &cache, &[], now + 3600);
        assert_eq!(s3.tables.len(), 1);
        let md3 = s3.render_markdown();
        assert!(md3.contains("## 外挂表"), "{md3}");
        assert!(md3.contains("过旧"), "{md3}");
        assert!(md3.contains("delegate table refresh gpu-queue"), "{md3}");

        // 4. Fresh snapshot with rows & alerts -> visible with 1-line L0 summary
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "staleAfterSeconds": 900,
                "summary": "在训 1 · 待训 3",
                "alerts": [{"id": "a1", "severity": "high", "message": "空卡", "next": "dispatch"}],
                "rows": [{"id": "T1", "title": "job1", "state": "ready", "focus": "P0", "next": "dispatch"}]
            }),
        )
        .unwrap();
        let s4 = build_resume_summary_in(&state, &cache, &[], now);
        assert_eq!(s4.tables.len(), 1);
        let md4 = s4.render_markdown();
        assert!(md4.contains("## 外挂表"), "{md4}");
        assert!(md4.contains("[gpu-queue] GPU 训练队列"), "{md4}");
        assert!(md4.contains("在训 1 · 待训 3"), "{md4}");
        assert!(md4.contains("告警 1"), "{md4}");
        assert_eq!(s4.to_json()["counts"]["tables"], 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
