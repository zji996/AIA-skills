mod accept;
mod activity;
mod agents;
mod agy;
mod agy_accounts;
mod archive;
mod usage;
mod board;
mod brief_check;
mod card;
mod changes;
mod cleanup;
mod cmd_out;
mod colab;
mod common;
mod completion;
mod config;
mod dag_queue;
mod deny;
mod disk;
mod escapes;
mod eta;
mod events;
mod fill;
mod fit;
mod fit_bench;
mod gc;
mod handoff;
mod help;
mod history;
mod hook;
mod hook_check;
mod hosts;
mod index;
mod inotify;
mod jobserver;
mod lane;
mod launch;
mod lines;
mod locks;
mod measure;
mod merge;
mod models;
mod notes;
mod output;
mod owner_drop;
mod pool;
mod premerge;
mod probe;
mod process_match;
mod pulse;
mod pending_reply;
mod quota_rate;
mod source_guard;
mod queue;
mod radar;
mod refs;
mod resources;
mod remote;
mod review;
mod runs;
mod scout_first;
mod source_build;
mod source_watch;
mod speed;
mod step_gate;
mod supervise;
mod tables;
mod transient;
mod tui;
mod waiting;
mod work;
mod worktree;
use common::*;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) fn mark_result_read(run: &Path) {
    let meta_path = run.join("meta.json");
    if meta_path.is_file() {
        let mut meta = json(&meta_path);
        if meta.is_object() {
            meta["resultReadAt"] = json!(iso());
            let _ = write_json(&meta_path, &meta);
            index::upsert_run(run);
        }
    }
}

fn print_status_lanes() -> Res<()> {
    for (label, since, running) in lane::remote_holders()? {
        println!(
            "remote {:<8} {since}  [重队列]  {label}",
            if running { "running" } else { "queued" }
        );
    }
    for (label, since, running) in lane::remote_light_holders()? {
        println!(
            "remote {:<8} {since}  [轻队列]  {label}",
            if running { "running" } else { "queued" }
        );
    }
    for (label, since, running) in lane::holders()? {
        println!(
            "local  {:<8} {since}  [本机]  {label}",
            if running { "running" } else { "queued" }
        );
    }
    Ok(())
}

fn status_line(run: &Path) -> String {
    output_line(run, runs::status(run))
}
fn output_line(run: &Path, status: serde_json::Value) -> String {
    if output::json_enabled() {
        format_status(status)
    } else {
        output::human(run, &status)
    }
}

fn default_check_in_with(get: impl Fn(&str) -> Option<String>) -> Option<f64> {
    hosts::check_in_50m_with(get)
}

fn check_in(max: Option<f64>, runs: &[PathBuf]) -> Option<f64> {
    if max.is_some() {
        return max;
    }
    let configured = setting("CHECK_IN", "");
    let configured = if configured.is_empty() {
        runs.iter()
            .find_map(|run| {
                json(run.join("meta.json"))["checkIn"]
                    .as_str()
                    .map(str::to_string)
            })
            .or_else(|| {
                config::load(git_top(&env::current_dir().unwrap_or_default()).as_deref())
                    .ok()
                    .and_then(|c| c.value["checkIn"].as_str().map(str::to_string))
            })
    } else {
        Some(configured)
    };
    if let Some(value) = configured {
        return if value.trim() == "0" {
            None
        } else {
            seconds(&value).ok()
        };
    }
    default_check_in_with(|k| env::var(k).ok())
}

fn minutes_text(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    if minutes >= 60 {
        format!("{} 小时 {} 分钟", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} 分钟")
    }
}

fn health_verdict(run: &Path) -> (String, bool) {
    let events = runs::events(run);
    let now = epoch() as i64;
    // A long command in flight (a test suite, a lane-queued gate) is progress, not silence.
    let mut in_flight: Vec<&serde_json::Value> = Vec::new();
    for e in &events {
        match s(e, "e") {
            "bash" => in_flight.push(e),
            "bash_done" => {
                in_flight.pop();
            }
            _ => {}
        }
    }
    if let Some(command) = in_flight.last() {
        let age = iso_epoch(s(command, "at")).map_or(0, |at| now - at);
        let mut cmd: String = s(command, "cmd").chars().take(60).collect();
        if s(command, "cmd").chars().count() > 60 {
            cmd.push('…');
        }
        return (format!("正在执行 {cmd}（{}）", minutes_text(age)), false);
    }
    let last_at = events.iter().rev().find_map(|e| iso_epoch(s(e, "at")));
    let idle = last_at.map(|at| (now - at).max(0)).unwrap_or(0);
    if idle >= 15 * 60 {
        return (
            format!("可能卡住：已 {} 无新动作", minutes_text(idle)),
            true,
        );
    }
    let mut failures: Vec<(String, usize)> = Vec::new();
    for e in events
        .iter()
        .rev()
        .filter(|e| s(e, "e") == "bash_done" && !b(e, "ok"))
    {
        let cmd = s(e, "cmd").to_string();
        if let Some((last, count)) = failures.last_mut() {
            if *last == cmd {
                *count += 1;
                continue;
            }
        }
        failures.push((cmd, 1));
        if failures.len() > 1 {
            break;
        }
    }
    if let Some((_, count)) = failures.first().filter(|(_, n)| *n >= 3) {
        return (
            format!("可能在原地打转：同一命令连续失败 {} 次", count),
            true,
        );
    }
    ("正常推进".into(), false)
}

/// One check-in line for a still-running run: its status line plus a health verdict.
/// Callers print `继续等：<next>` once after all lines.
fn glance_line(run: &Path, next: &str) -> String {
    let status = runs::status(run);
    let (verdict, warn) = health_verdict(run);
    if output::json_enabled() {
        let mut status = status;
        status["health"] = json!(verdict);
        status["glance"] = json!(true);
        status["next"] = json!(next);
        if warn {
            status["suggestion"] = json!(format!(
                "delegate stop {} then delegate reply {} \"纠正\"",
                s(&status, "run"),
                s(&status, "run")
            ));
        }
        return format_status(status);
    }
    let suggestion = if warn {
        format!(
            "；建议：{} stop {}，再 {} reply {} \"纠正\"",
            script().display(),
            s(&status, "run"),
            script().display(),
            s(&status, "run")
        )
    } else {
        String::new()
    };
    format!(
        "{} · {verdict}{suggestion}",
        output_line(run, status.clone())
    )
}

fn print_continue(next: &str) {
    if !output::json_enabled() {
        println!("继续等：{next}");
    }
}
/// A finished run's status (zero locks, zero side effects).
fn outcome_line(run: &Path, timing: Option<&str>) -> String {
    let mut status = runs::status(run);
    if runs::active(&runs::state(run)) {
        return output_line(run, status);
    }
    if let Some(timing) = timing {
        status["completionTiming"] = json!(timing);
    }
    output_line(run, status)
}
fn format_status(status: serde_json::Value) -> String {
    let keys = [
        "run",
        "name",
        "state",
        "finishedAt",
        "completionTiming",
        "agent",
        "agentBin",
        "tier",
        "mode",
        "area",
        "areaGroup",
        "areaExperiment",
        "cmdOutGroup",
        "cmdOut",
        "parent",
        "redispatch",
        "worktree",
        "netBase",
        "ageSeconds",
        "elapsedSeconds",
        "attempts",
        "model",
        "turns",
        "files",
        "changes",
        "pendingChanges",
        "shape",
        "accept",
        "card",
        "review",
        "sign",
        "readOnlyViolation",
        "protectViolation",
        "protectViolationReasons",
        "promptProtectedPaths",
        "workspaceChanged",
        "escalatedFrom",
        "queuedSeconds",
        "graceSeconds",
        "tokens",
        "tokensDelta",
        "scoutRun",
        "scoutTokens",
        "scoutMapStatus",
        "scoutMapDropReason",
        "scoutBadAnchors",
        "scoutAnchorsTotal",
        "preEditSteps",
        "cleanup",
        "warnings",
        "warning",
        "error",
        "policyRefused",
        "policyRewriteAttempted",
        "missingObjects",
        "recovery",
        "last",
        "activity",
        "stallWarning",
        "idleSeconds",
        "result",
        "resultChars",
        "sourceDrift",
        "next",
        "dir",
    ];
    let mut fields = Vec::new();
    for key in keys {
        if let Some(value) = status.get(key) {
            fields.push(format!("\"{key}\":{value}"));
        }
    }
    if let Some(object) = status.as_object() {
        for (key, value) in object {
            if !keys.contains(&key.as_str()) {
                fields.push(format!("{}:{value}", json!(key)));
            }
        }
    }
    format!("{{{}}}", fields.join(","))
}
fn hint_undelivered_other_runs(created: &Path) {
    let current = caller();
    let others = runs::all_runs()
        .into_iter()
        .filter(|run| {
            run != created && !runs::active(&runs::state(run)) && !run.join(".delivered").exists()
        })
        .filter(|run| {
            let meta = json(run.join("meta.json"));
            current
                .as_deref()
                .is_none_or(|id| meta["caller"].as_str() != Some(id))
        })
        .collect::<Vec<_>>();
    runs::other_runs_hint(&others);
}

fn hint_concurrent_writes(created: &Path) {
    for other in worktree::concurrent_writes(created) {
        let run_id = s(&other, "run");
        let name = s(&other, "name");
        let status = s(&other, "status");
        let named_list = other["named"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let collisions = other["collisions"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let files = other["sample"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let files_part = if files.is_empty() {
            String::new()
        } else {
            format!(": {files}")
        };
        let coll_part = if collisions.is_empty() {
            String::new()
        } else {
            format!("; {}", collisions.join("、"))
        };
        if status == "unapplied" {
            let mut reasons = Vec::new();
            if !named_list.is_empty() {
                reasons.push(format!("同文件 {}", named_list.join(", ")));
            }
            if !collisions.is_empty() {
                reasons.push(collisions.join("、"));
            }
            eprintln!(
                "delegate: overlap: unapplied write task {name} ({run_id}) on this source ({} files changed{files_part}; {}): consider applying it first or queueing with delegate queue add … --after {run_id}",
                other["changed"],
                reasons.join("；")
            );
        } else if !named_list.is_empty() {
            eprintln!(
                "delegate: overlap: write task {name} is running on this source ({} files changed so far{files_part}); this prompt names {} of them ({}){coll_part}: consider waiting for {name}, using --protect, or queueing with --after {run_id}",
                other["changed"],
                named_list.len(),
                named_list.join(", ")
            );
        } else if !collisions.is_empty() {
            eprintln!(
                "delegate: overlap: write task {name} ({run_id}) is running on this source ({} files changed so far{files_part}; {}): consider waiting for {name} or queueing with delegate queue add … --after {run_id}",
                other["changed"],
                collisions.join("、")
            );
        } else {
            eprintln!(
                "delegate: note: write task {name} is running on this source ({} files changed so far{files_part})",
                other["changed"]
            );
        }
    }
}

pub(crate) type Parsed = (Vec<String>, Vec<String>, Vec<(String, String)>);
pub(crate) fn parse_simple(
    usage: &str,
    args: &[String],
    flags: &[&str],
    values: &[&str],
) -> Res<Parsed> {
    let mut pos = vec![];
    let mut present = vec![];
    let mut kv = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if flags.contains(&a.as_str()) {
            present.push(a.clone());
        } else if values.contains(&a.as_str()) {
            i += 1;
            if i >= args.len() {
                return Err(format!("argument {a}: expected one argument"));
            }
            kv.push((a.clone(), args[i].clone()));
        } else if a.starts_with('-') && a != "-" {
            let mut valid = Vec::with_capacity(flags.len() + values.len());
            valid.extend_from_slice(flags);
            valid.extend_from_slice(values);
            return Err(unrecognized_arg(a, &valid, usage));
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    Ok((pos, present, kv))
}
pub(crate) fn has(flags: &[String], key: &str) -> bool {
    flags.iter().any(|x| x == key)
}
pub(crate) fn value<'a>(kv: &'a [(String, String)], key: &str) -> Option<&'a str> {
    kv.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}
/// Returns true when the answer was abbreviated.
fn print_answer(run: &Path, full: bool) -> bool {
    let result = read(run.join("result.md"));
    let configured = json(run.join("meta.json"))["resultDisplayChars"]
        .as_u64()
        .unwrap_or(20000);
    let limit = setting("RESULT_CHARS", &configured.to_string())
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(20000);
    println!(
        "\n===== result: {} ({} chars) =====",
        run.file_name().unwrap_or_default().to_string_lossy(),
        result.chars().count()
    );
    let compression = json(run.join("compression.json"));
    let failed_compression = compression.is_object() && !b(&compression, "ok");
    let limit = if failed_compression && !full {
        limit.min(
            json(run.join("meta.json"))["maxAnswer"]
                .as_u64()
                .unwrap_or(limit as u64) as usize,
        )
    } else {
        limit
    };
    let truncated = !full
        && (failed_compression && result.chars().count() > limit
            || result.chars().count() > limit.saturating_add(limit / 4));
    if compression.is_object() && !failed_compression {
        println!("答复压缩完成；原文：{}", s(&compression, "original"));
    }
    if !truncated {
        println!("{}", result.trim_end_matches('\n'));
    } else {
        let head_len = (limit * 2).div_ceil(3);
        let tail_len = limit - head_len;
        let head: String = result.chars().take(head_len).collect();
        let tail: String = result
            .chars()
            .skip(result.chars().count() - tail_len)
            .collect();
        println!(
            "{}\n[… 省略 {} 字符；完整答复: {}]\n{}",
            head.trim_end_matches('\n'),
            result.chars().count() - limit,
            if output::json_enabled() {
                run.join("result.md").display().to_string()
            } else {
                format!(
                    "delegate result {}",
                    run.file_name().unwrap_or_default().to_string_lossy()
                )
            },
            tail.trim_end_matches('\n')
        );
    }
    println!(
        "===== end: {} =====",
        run.file_name().unwrap_or_default().to_string_lossy()
    );
    if failed_compression && !full {
        println!(
            "答复压缩失败，保留原答复；原文：{}；原文字数：{}；压缩失败：{}",
            s(&compression, "original"),
            result.trim_end_matches('\n').chars().count(),
            s(&compression, "error").lines().next().unwrap_or("unknown")
        );
    }
    if !output::json_enabled() {
        let rounds = runs::collect_result_rounds(run, true);
        if rounds.len() > 1 {
            let run_id = run.file_name().unwrap_or_default().to_string_lossy();
            println!(
                "各轮答复：共 {} 轮（当前最新；查看各轮：delegate result {run_id} --round <1..={}> / --all / --rounds）",
                rounds.len(),
                rounds.len()
            );
        }
    }
    truncated
}
fn progress(run: &Path, tag: &str) {
    let marker = run.join(".progress");
    let seen = read(&marker).trim().parse::<usize>().unwrap_or(0);
    let evs = runs::events(run);
    for e in evs.iter().skip(seen) {
        if [
            "edit",
            "write",
            "tool_error",
            "turn_error",
            "retry",
            "rerun",
            "compaction_start",
            "compaction_end",
        ]
        .contains(&s(e, "e"))
        {
            let mut x = e.clone();
            if !tag.is_empty() {
                x["run"] = json!(tag);
            }
            println!("{x}");
        }
    }
    let _ = write(marker, evs.len().to_string());
}
fn sleep_on_supervisors(runs: &[PathBuf], timeout: Option<f64>) -> bool {
    let locks: Vec<_> = runs
        .iter()
        .filter(|run| runs::active(&runs::state(run)))
        .map(|run| run.join("supervisor.lock"))
        .collect();
    if locks.iter().any(|lock| !lock.is_file()) {
        return false;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let count = locks.len();
    for path in locks {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _guard = common::lock(&path, false, false);
            let _ = tx.send(());
        });
    }
    drop(tx);
    let start = Instant::now();
    for _ in 0..count {
        if let Some(seconds) = timeout {
            let left = (seconds - start.elapsed().as_secs_f64()).max(0.0);
            if rx.recv_timeout(Duration::from_secs_f64(left)).is_err() {
                break;
            }
        } else if rx.recv().is_err() {
            break;
        }
    }
    true
}
fn collect(
    runs: &[PathBuf],
    max: Option<f64>,
    show_progress: bool,
    full: bool,
    show_result: bool,
    exclusive: bool,
    next: &str,
) -> i32 {
    let requested = runs;
    let Ok((runs, _claims)) = waiting::claim(runs, exclusive) else {
        return 2;
    };
    if exclusive
        && (runs.is_empty()
            || requested
                .iter()
                .any(|r| !runs.contains(r) && runs::active(&runs::state(r))))
    {
        return waiting::COVERED;
    }
    collect_timed(&runs, max, show_progress, full, show_result, None, next)
}
fn collect_timed(
    runs: &[PathBuf],
    max: Option<f64>,
    show_progress: bool,
    full: bool,
    show_result: bool,
    already: Option<&std::collections::HashSet<PathBuf>>,
    next: &str,
) -> i32 {
    let begin = Instant::now();
    let poll = setting("POLL", "1").parse::<f64>().unwrap_or(1.0).max(0.01);
    loop {
        let mut active = false;
        for run in runs {
            if show_progress {
                progress(
                    run,
                    if runs.len() > 1 {
                        run.file_name().unwrap_or_default().to_str().unwrap_or("")
                    } else {
                        ""
                    },
                );
            }
            active |= runs::active(&runs::state(run));
        }
        if !active || max.is_some_and(|m| begin.elapsed().as_secs_f64() >= m) {
            break;
        }
        let left = max.map(|m| (m - begin.elapsed().as_secs_f64()).max(0.0));
        if show_progress || !sleep_on_supervisors(runs, left) {
            std::thread::sleep(Duration::from_secs_f64(left.unwrap_or(poll).min(poll)));
        }
    }
    let timed_out = max.is_some_and(|m| begin.elapsed().as_secs_f64() >= m);
    let mut code = 0;
    let mut glanced = false;
    let mut settled_for_hints: Vec<PathBuf> = Vec::new();
    for run in runs {
        if run.join("exit_code").is_file() {
            let lock = run.join("supervisor.lock");
            if lock.is_file() {
                // Wait briefly for `_supervise` to finish post-exit_code bookkeeping (events/work/index).
                let _ = common::lock(&lock, false, false);
            }
        }
        let state = runs::state(run);
        if timed_out && runs::active(&state) {
            glanced = true;
            println!("{}", glance_line(run, next));
        } else {
            println!(
                "{}",
                outcome_line(run, already.map(|a| completion_timing(a, run)))
            );
        }
        if runs::active(&state) {
            code = 75;
            continue;
        }
        let summary = json(run.join("summary.json"));
        if (!["delivered", "answered"].contains(&state.as_str()) || b(&summary, "policyRefused"))
            && code == 0
        {
            code = 1;
        }
        if output::json_enabled() {
            changes::print_changes(run);
            changes::print_shape(run);
        }
        if let Some(cleanup) = summary
            .get("cleanup")
            .filter(|c| c["terminated"].as_u64().unwrap_or(0) > 0)
        {
            let ports = cleanup["ports"]
                .as_array()
                .map(|v| {
                    v.iter()
                        .map(|p| p.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let executables = cleanup["executables"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut details = Vec::new();
            if !executables.is_empty() {
                details.push(format!("进程 {executables}"));
            }
            if !ports.is_empty() {
                details.push(format!("端口 {ports}"));
            }
            println!(
                "note: 任务结束时终止了 {} 个后台进程{}；答复中提到的服务/地址已不可用",
                cleanup["terminated"],
                if details.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", details.join("；"))
                }
            );
        }
        if let Some(count) = summary["cleanup"]["systemdStopped"]
            .as_u64()
            .filter(|n| *n > 0)
        {
            println!(
                "note: 任务结束时停止了 {count} 个 systemd 服务；答复中提到的服务/地址已不可用"
            );
        }
        if let Some(warnings) = summary["warnings"].as_array() {
            if output::json_enabled() {
                for warning in warnings {
                    println!("warning: {}", warning.as_str().unwrap_or(""));
                }
            } else if !warnings.is_empty() {
                println!(
                    "提示：{} 个 worktree 参考路径问题；详情：delegate status {} --json",
                    warnings.len(),
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
        let notices_path = run.join("prepare-notices.txt");
        if notices_path.is_file() {
            let notices_text = read(&notices_path);
            for line in notices_text.lines().filter(|l| !l.trim().is_empty()) {
                eprintln!("{line}");
            }
        }
        let has_result = run.join("result.md").is_file();
        if has_result && show_result {
            // A truncated answer counts as reported, but clean keeps it until read in full.
            if print_answer(run, full) {
                touch(run.join(".truncated"));
            } else {
                fs::remove_file(run.join(".truncated")).ok();
                if matches!(state.as_str(), "delivered" | "answered")
                    && !b(&summary, "question")
                    && !b(&summary, "policyRefused")
                {
                    mark_result_read(run);
                }
            }
            if !output::json_enabled() {
                review::print_delivery_review(run);
            }
        } else if !output::json_enabled() && show_result {
            review::print_delivery_review(run);
        }
        if show_result || !has_result {
            touch(run.join(".delivered"));
            board::refresh_for_run(run);
            let meta = json(run.join("meta.json"));
            events::mark_run_read(&events::run_id_for(run, &meta));
            if !run.join(".truncated").exists() {
                work::on_run_result_read(run, &meta);
            }
            index::upsert_run(run);
        }
        settled_for_hints.push(run.clone());
    }
    if !output::json_enabled() && !settled_for_hints.is_empty() {
        for hint in work::hints_for_wait(&settled_for_hints) {
            println!("{hint}");
        }
    }
    if glanced {
        print_continue(next);
    }
    if code == 75 {
        let pending = runs
            .iter()
            .filter(|r| runs::active(&runs::state(r)))
            .map(|r| {
                r.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        eprintln!(
            "delegate: still running ({}); call wait again (exit 75)",
            pending.join(", ")
        );
    }
    code
}
/// Fast raw scan of a `runs_dir` for active (and optionally undelivered) runs, skipping finished
/// runs via cheap stat checks without opening `meta.json` or `summary.json`.
fn scan_wait_candidates_in(
    runs_dir: &Path,
    include_undelivered: bool,
    mut push: impl FnMut(PathBuf),
) {
    let Ok(rd) = fs::read_dir(runs_dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let has_exit = p.join("exit_code").is_file();
        if has_exit {
            if !include_undelivered {
                continue;
            }
            if p.join(".delivered").exists() || p.join(".stopped").exists() {
                continue;
            }
        }
        if !p.join("meta.json").is_file() {
            continue;
        }
        let st = runs::state(&p);
        let live = runs::active(&st);
        if live
            || (include_undelivered
                && !p.join(".delivered").exists()
                && !p.join(".stopped").exists()
                && st != "stopped")
        {
            push(p);
        }
    }
}

/// Collect runs across all registered repositories (plus current repo and live `.slot`
/// machine runs), deduplicated by canonical path.
fn machine_wait_runs(include_undelivered: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::<PathBuf>::new();
    let mut push_unique = |p: PathBuf| {
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            out.push(p);
        }
    };
    let is_candidate = |r: &Path| {
        let has_exit = r.join("exit_code").is_file();
        if has_exit && !include_undelivered {
            return false;
        }
        let st = runs::state(r);
        let live = runs::active(&st);
        if live {
            return true;
        }
        include_undelivered
            && !r.join(".delivered").exists()
            && !r.join(".stopped").exists()
            && st != "stopped"
    };
    let state = state_dir();
    for r in launch::machine_runs(&state) {
        if is_candidate(&r) {
            push_unique(r);
        }
    }
    let mut scanned_roots = std::collections::HashSet::<PathBuf>::new();
    let mut scan_root = |root: PathBuf, push: &mut dyn FnMut(PathBuf)| {
        if !root.is_dir() {
            return;
        }
        let canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if scanned_roots.insert(canon) {
            scan_wait_candidates_in(&root, include_undelivered, push);
        }
    };
    scan_root(runs_root(), &mut push_unique);
    if let Some(old) = legacy_runs_root() {
        scan_root(old, &mut push_unique);
    }
    for (_, runs_dir) in work::registered_repo_runs(&state) {
        scan_root(runs_dir, &mut push_unique);
    }
    out.sort();
    out
}

/// Collect active or undelivered runs across all registered repositories (plus live `.slot`
/// machine runs), deduplicated by canonical path.
fn cross_repo_wait_runs(session: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::<PathBuf>::new();
    let mut push_unique = |p: PathBuf| {
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            out.push(p);
        }
    };
    let state = state_dir();
    let mut cur_roots = vec![runs_root()];
    if let Some(old) = legacy_runs_root() {
        cur_roots.push(old);
    }
    for root in cur_roots {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        for ent in rd.flatten() {
            let r = ent.path();
            if r.join("exit_code").is_file() && r.join(".delivered").exists() {
                continue;
            }
            if !r.join("meta.json").is_file() {
                continue;
            }
            if runs::active(&runs::state(&r)) || !r.join(".delivered").exists() {
                push_unique(r);
            }
        }
    }
    for r in launch::machine_runs(&state) {
        push_unique(r);
    }
    if let Some(caller_id) = session {
        for (_, runs_dir) in work::registered_repo_runs(&state) {
            scan_wait_candidates_in(&runs_dir, true, |r| {
                if runs::run_belongs_to_session(s(&json(r.join("meta.json")), "caller"), caller_id)
                {
                    push_unique(r);
                }
            });
        }
    }
    out.sort();
    out
}

/// The runs a `wait` collects; the flag is set when a hint about other sessions' runs was printed.
fn wait_list(pos: &[String], flags: &[String], quiet: bool) -> Res<(Vec<PathBuf>, bool)> {
    if has(flags, "--machine") {
        let mut v = machine_wait_runs(false);
        let mut hinted = false;
        if !has(flags, "--all") {
            if let Some(caller) = caller() {
                let (own, other): (Vec<_>, Vec<_>) = v.into_iter().partition(|run| {
                    runs::run_belongs_to_session(s(&json(run.join("meta.json")), "caller"), &caller)
                });
                if !quiet {
                    runs::other_runs_hint_with(&other, true);
                }
                hinted = !other.is_empty();
                v = own;
            }
        }
        return Ok((v, hinted));
    }
    if !pos.is_empty() {
        return Ok((
            pos.iter()
                .map(|x| runs::resolve_head(x))
                .collect::<Res<Vec<_>>>()?,
            false,
        ));
    }
    let session = caller();
    let mut v = if has(flags, "--current-repo") {
        runs::all_runs()
            .into_iter()
            .filter(|r| runs::active(&runs::state(r)) || !r.join(".delivered").exists())
            .collect::<Vec<_>>()
    } else {
        cross_repo_wait_runs(session.as_deref())
    };
    let mut hinted = false;
    if !has(flags, "--all") {
        if let Some(caller) = session {
            let (own, other): (Vec<_>, Vec<_>) = v.into_iter().partition(|run| {
                runs::run_belongs_to_session(s(&json(run.join("meta.json")), "caller"), &caller)
            });
            if !quiet {
                runs::other_runs_hint(&other);
            }
            hinted = !other.is_empty();
            v = own;
        }
    }
    Ok((v, hinted))
}
/// End every human-readable wait with the same command to collect the next result.
fn wait_remaining_hint(args: &[String]) {
    if output::json_enabled() {
        return;
    }
    let session = caller();
    let list = if has(args, "--machine") {
        machine_wait_runs(true)
    } else if has(args, "--current-repo") {
        runs::all_runs()
    } else {
        cross_repo_wait_runs(session.as_deref())
    };
    let left = list
        .iter()
        .filter(|run| runs::active(&runs::state(run)))
        .filter(|run| {
            session.as_ref().is_none_or(|id| {
                runs::run_belongs_to_session(s(&json(run.join("meta.json")), "caller"), id)
            })
        })
        .count();
    let undelivered = list
        .iter()
        .filter(|run| {
            let st = runs::state(run);
            !runs::active(&st)
                && !run.join(".delivered").exists()
                && !run.join(".stopped").exists()
                && st != "stopped"
        })
        .filter(|run| {
            session.as_ref().is_none_or(|id| {
                runs::run_belongs_to_session(s(&json(run.join("meta.json")), "caller"), id)
            })
        })
        .count();
    if undelivered > 0 {
        println!(
            "另有 {undelivered} 个本会话已结束未收取，运行 {} wait 收取",
            script().display()
        );
    }
    if left == 0 {
        println!("本会话没有在跑的任务");
    } else {
        let command = std::iter::once(script().to_string_lossy().into_owned())
            .chain(args.iter().cloned())
            .map(|arg| shell_quote(&arg))
            .collect::<Vec<_>>()
            .join(" ");
        println!("本会话还剩 {left} 个任务在跑；原样再跑：{command}");
    }
}
/// Blocks until the run leaves its active states: on its supervisor lock, else via `inotify`
/// with exponential backoff so idle waiting avoids fixed-interval wakeups.
fn until_finished(run: &Path, poll: f64) {
    let watcher = inotify::StateWatcher::watch_run_dir(run);
    let max_poll = if watcher.is_some() { 15.0 } else { 5.0 };
    let mut cur_poll = poll.max(0.05);
    while runs::active(&runs::state(run)) {
        let lock = run.join("supervisor.lock");
        if lock.is_file() {
            let _held = common::lock(&lock, false, false);
        }
        if runs::active(&runs::state(run)) {
            let woke = inotify::wait_or_sleep(watcher.as_ref(), Duration::from_secs_f64(cur_poll));
            if woke {
                cur_poll = poll.max(0.05);
            } else {
                cur_poll = (cur_poll * 2.0).min(max_poll);
            }
        }
    }
}
fn stall_warning_key(sw: &serde_json::Value) -> String {
    if let Some(seq) = sw["seq"].as_u64() {
        return format!("seq:{seq}");
    }
    let at = s(sw, "at");
    if !at.is_empty() {
        return format!("at:{at}");
    }
    format!("kind:{}:{}", s(sw, "kind"), s(sw, "detail"))
}

fn check_new_stall_warning(
    run: &Path,
    machine: bool,
    reported_stalls: &mut std::collections::HashMap<PathBuf, String>,
) -> Option<serde_json::Value> {
    let path = run.join("stall-warning.json");
    if !path.is_file() {
        return None;
    }
    let sw = json(&path);
    if !sw.is_object() {
        return None;
    }
    if !machine && s(&sw, "kind") != "lane" {
        return None;
    }
    let key = stall_warning_key(&sw);
    if reported_stalls.get(run).is_some_and(|k| k == &key) {
        return None;
    }
    let marker = run.join(".stall-warning-reported");
    if read(&marker).trim() == key {
        reported_stalls.insert(run.to_path_buf(), key);
        return None;
    }
    let _ = write(&marker, format!("{key}\n"));
    reported_stalls.insert(run.to_path_buf(), key);
    Some(sw)
}

fn format_wait_stall_warning(run: &Path, sw: &serde_json::Value, next: &str) -> String {
    let run_id = run
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let meta = json(run.join("meta.json"));
    let name = s(&meta, "name");
    let pid = sw["pid"].as_u64();
    let suggestion = if let Some(p) = pid {
        format!(
            "{} reply {run_id} \"...\" 或查看进程 ps -fp {p} / {} status {run_id}",
            script().display(),
            script().display()
        )
    } else {
        format!(
            "{} reply {run_id} \"...\" 或 {} status {run_id}",
            script().display(),
            script().display()
        )
    };
    if output::json_enabled() {
        let mut obj = json!({
            "event": "stall_warning",
            "run": run_id,
            "name": name,
            "state": runs::state(run),
            "stallWarning": sw,
            "next": next,
            "suggestion": suggestion,
        });
        if let Some(p) = pid {
            obj["pid"] = json!(p);
        }
        return obj.to_string();
    }
    let name_part = if name.is_empty() {
        String::new()
    } else {
        format!("（{name}）")
    };
    let proc_info = output::format_stall_proc(sw);
    let det = s(sw, "detail");
    if !proc_info.is_empty() {
        let det_part = if det.is_empty() {
            String::new()
        } else {
            format!("（{det}）")
        };
        format!("⚠ 疑似卡住 {run_id}{name_part}：{proc_info}{det_part} · 下一步：{suggestion}")
    } else {
        let body = if det.is_empty() { s(sw, "kind") } else { det };
        format!("⚠ 疑似卡住 {run_id}{name_part}：{body} · 下一步：{suggestion}")
    }
}

/// `wait --any` reports the runs finished when the first one ends; `wait --stream` prints one
/// outcome line per run as each ends and exits once none is left. A stream started without
/// run arguments also picks up runs this caller starts while it waits.
#[allow(clippy::too_many_arguments)]
fn wait_each(
    mut list: Vec<PathBuf>,
    rescan: Option<(&[String], &[String])>,
    max: Option<f64>,
    stream: bool,
    machine: bool,
    show_progress: bool,
    full: bool,
    show_result: bool,
    exclusive: bool,
    next: &str,
) -> i32 {
    let initial = list.clone();
    let Ok((claimed, mut claims)) = waiting::claim(&list, exclusive) else {
        return 2;
    };
    list = claimed;
    let mut covered = initial
        .into_iter()
        .filter(|run| !list.contains(run))
        .collect::<std::collections::HashSet<_>>();
    if list.is_empty() {
        return waiting::COVERED;
    }
    let mut begin = Instant::now();
    let already = list
        .iter()
        .filter(|run| !runs::active(&runs::state(run)))
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let poll = setting("POLL", "1").parse::<f64>().unwrap_or(1.0).max(0.01);
    let state = state_dir();
    let mut watcher = inotify::StateWatcher::watch(&state);
    if let Some(ref mut w) = watcher {
        if rescan.is_some() {
            w.add_runs_dir(&runs_root());
            if let Some(old) = legacy_runs_root() {
                w.add_runs_dir(&old);
            }
            for (_, runs_dir) in work::registered_repo_runs(&state) {
                w.add_runs_dir(&runs_dir);
            }
        }
        for run in &list {
            w.add_run_dir(run);
        }
    }
    let wake_fd = inotify::WakeFd::new().map(std::sync::Arc::new);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let mut watched = std::collections::HashSet::new();
    let mut reported = std::collections::HashSet::new();
    let mut reported_stalls = std::collections::HashMap::<PathBuf, String>::new();
    let mut code = 0;
    let mut delivered = false;
    let max_backoff = if watcher.is_some() { 30.0 } else { 5.0 };
    let mut idle_backoff = if watcher.is_some() {
        poll.max(1.0)
    } else {
        poll.min(1.0)
    };
    loop {
        if show_progress {
            for run in &list {
                progress(
                    run,
                    run.file_name().unwrap_or_default().to_str().unwrap_or(""),
                );
            }
        }
        // Controller cancellation is not a delivery; dependency skips must be reported.
        reported.extend(list.iter().filter(|r| {
            r.join(".stopped").exists() || runs::state(r) == "stopped"
        }).cloned());
        let rescan_into =
            |list: &mut Vec<PathBuf>,
             covered: &mut std::collections::HashSet<PathBuf>,
             claims: &mut Vec<locks::LockGuard>| {
                if let Some((pos, flags)) = rescan {
                    if let Ok((fresh, _)) = wait_list(pos, flags, true) {
                        for run in fresh {
                            if !list.contains(&run) && !covered.contains(&run) {
                                if let Ok((fresh, held)) =
                                    waiting::claim(std::slice::from_ref(&run), exclusive)
                                {
                                    if fresh.is_empty() {
                                        covered.insert(run);
                                    }
                                    list.extend(fresh);
                                    claims.extend(held);
                                }
                            }
                        }
                    }
                }
            };
        let done = list
            .iter()
            .filter(|r| !reported.contains(*r) && !runs::active(&runs::state(r)))
            .cloned()
            .collect::<Vec<_>>();
        if !done.is_empty() {
            if stream {
                for run in &done {
                    let state = runs::state(run);
                    let mut line = outcome_line(run, Some(completion_timing(&already, run)));
                    if run.join("result.md").is_file() && !run.join(".delivered").exists() {
                        // The answer is not printed here; name the command that reports it.
                        if output::json_enabled() {
                            line.pop();
                            line.push_str(&format!(
                                ",\"report\":{}}}",
                                json!(format!(
                                    "{} wait {}",
                                    script().display(),
                                    run.file_name().unwrap_or_default().to_string_lossy()
                                ))
                            ));
                        } else {
                            let suffix = format!(
                                " · 答复：delegate result {}",
                                run.file_name().unwrap_or_default().to_string_lossy()
                            );
                            if let Some(pos) = line.find('\n') {
                                line.insert_str(pos, &suffix);
                            } else {
                                line.push_str(&suffix);
                            }
                        }
                    }
                    println!("{line}");
                    let meta = json(run.join("meta.json"));
                    events::mark_run_read(&events::run_id_for(run, &meta));
                    let sum_pol = json(run.join("summary.json"));
                    if !["delivered", "answered"].contains(&state.as_str())
                        || b(&sum_pol, "policyRefused")
                    {
                        code = 1;
                    }
                }
                reported.extend(done);
            } else {
                // Report every run that settled since the previous wait:
                // full answer for the first, one-line summary + view command for the rest.
                rescan_into(&mut list, &mut covered, &mut claims);
                reported.extend(
                    list.iter()
                        .filter(|r| r.join(".stopped").exists() || runs::state(r) == "stopped")
                        .cloned(),
                );
                let mut settled = list
                    .iter()
                    .filter(|r| !reported.contains(*r) && !runs::active(&runs::state(r)))
                    .cloned()
                    .collect::<Vec<_>>();
                code = collect_timed(&settled[..1], None, false, full, show_result, Some(&already), next);
                reported.insert(settled[0].clone());
                // Pick up any sibling run that settled while the first answer was printed.
                rescan_into(&mut list, &mut covered, &mut claims);
                reported.extend(
                    list.iter()
                        .filter(|r| r.join(".stopped").exists() || runs::state(r) == "stopped")
                        .cloned(),
                );
                for run in &list {
                    if !reported.contains(run)
                        && !runs::active(&runs::state(run))
                        && !settled.contains(run)
                    {
                        settled.push(run.clone());
                    }
                }
                for run in settled.iter().skip(1) {
                    let state = runs::state(run);
                    let id = run
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let notices_path = run.join("prepare-notices.txt");
        if notices_path.is_file() {
            let notices_text = read(&notices_path);
            for line in notices_text.lines().filter(|l| !l.trim().is_empty()) {
                eprintln!("{line}");
            }
        }
        let has_result = run.join("result.md").is_file();
                    let mut line = outcome_line(run, Some(completion_timing(&already, run)));
                    if has_result && show_result {
                        if output::json_enabled() {
                            line.pop();
                            line.push_str(&format!(
                                ",\"summaryOnly\":true,\"view\":{}}}",
                                json!(format!("{} result {id}", script().display()))
                            ));
                        } else {
                            line.push_str(&format!(" · 查看全文：{} result {id}", script().display()));
                        }
                        touch(run.join(".truncated"));
                        touch(run.join(".delivered"));
                        index::upsert_run(run);
                    } else if !has_result {
                        touch(run.join(".delivered"));
                        index::upsert_run(run);
                    }
                    println!("{line}");
                    events::mark_run_read(&id);
                    let sum_pol = json(run.join("summary.json"));
                    if (!["delivered", "answered"].contains(&state.as_str())
                        || b(&sum_pol, "policyRefused"))
                        && code == 0
                    {
                        code = 1;
                    }
                    reported.insert(run.clone());
                }
            }
            delivered = true;
            if !stream {
                break;
            }
        }
        if let Some(ref mut w) = watcher {
            for r in &reported {
                w.remove_dir(r);
            }
        }
        let pending = list
            .iter()
            .filter(|r| !reported.contains(*r))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            break;
        }
        let mut stall_emitted = false;
        for run in &pending {
            if runs::active(&runs::state(run)) {
                if let Some(sw) = check_new_stall_warning(run, machine, &mut reported_stalls) {
                    println!("{}", format_wait_stall_warning(run, &sw, next));
                    stall_emitted = true;
                    if !stream {
                        break;
                    }
                }
            }
        }
        if stall_emitted && !stream {
            break;
        }
        let left = max.map(|m| m - begin.elapsed().as_secs_f64());
        if left.is_some_and(|l| l <= 0.0) {
            for run in list
                .iter()
                .filter(|r| !reported.contains(*r) && runs::active(&runs::state(r)))
            {
                println!("{}", glance_line(run, next));
            }
            print_continue(next);
            if stream {
                begin = Instant::now();
                continue;
            }
            if stream || !delivered {
                code = 75;
            }
            break;
        }
        for run in pending {
            if let Some(ref mut w) = watcher {
                w.add_run_dir(&run);
            }
            if watched.insert(run.clone()) {
                let tx = tx.clone();
                let wake = wake_fd.clone();
                std::thread::spawn(move || {
                    until_finished(&run, poll);
                    if let Some(w) = wake {
                        w.notify();
                    }
                    let _ = tx.send(());
                });
            }
        }
        let mut wake = left;
        if show_progress {
            wake = Some(wake.map_or(poll, |l| l.min(poll)));
        } else if watcher.is_some() {
            wake = Some(wake.map_or(idle_backoff, |l| l.min(idle_backoff)));
        } else {
            let fallback = if rescan.is_some() {
                idle_backoff.min(5.0)
            } else {
                idle_backoff
            };
            wake = Some(wake.map_or(fallback, |l| l.min(fallback)));
        }
        let mut should_rescan = rescan.is_some();
        if let (Some(ref w), Some(ref wf)) = (&watcher, &wake_fd) {
            let seconds = wake.unwrap_or(idle_backoff).max(0.0);
            let ev = w.wait_with_wake(Some(wf), Duration::from_secs_f64(seconds));
            if ev.any() {
                idle_backoff = poll.max(1.0);
                // Re-drain channel so fallback rx doesn't hold stale tokens.
                while rx.try_recv().is_ok() {}
            } else {
                idle_backoff = (idle_backoff * 2.0).min(max_backoff);
            }
            // Only rescan across repos when `<state>` or a `runs_dir` changed (or safety-net
            // timeout fired); status/stall file writes inside an already-tracked run (`run_changed`)
            // must not trigger a cross-repo `wait_list` scan.
            should_rescan = rescan.is_some() && (ev.needs_rescan() || !ev.any());
        } else {
            match wake {
                Some(seconds) => {
                    if rx.recv_timeout(Duration::from_secs_f64(seconds.max(0.0))).is_ok() {
                        idle_backoff = poll.min(1.0);
                    } else {
                        idle_backoff = (idle_backoff * 2.0).min(max_backoff);
                    }
                }
                None => {
                    let _ = rx.recv();
                    idle_backoff = poll.min(1.0);
                }
            }
        }
        if should_rescan {
            if let Some((pos, flags)) = rescan {
                if let Ok((fresh, _)) = wait_list(pos, flags, true) {
                    for run in fresh {
                        if !list.contains(&run) && !covered.contains(&run) {
                            if let Ok((fresh, held)) =
                                waiting::claim(std::slice::from_ref(&run), exclusive)
                            {
                                if fresh.is_empty() {
                                    covered.insert(run);
                                }
                                if let Some(ref mut w) = watcher {
                                    for r in &fresh {
                                        w.add_run_dir(r);
                                    }
                                }
                                list.extend(fresh);
                                claims.extend(held);
                            }
                        }
                    }
                }
            }
        }
    }
    let left = list
        .iter()
        .filter(|r| !reported.contains(*r) && runs::active(&runs::state(r)))
        .map(|r| {
            r.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    if !left.is_empty() {
        eprintln!(
            "delegate: {} still running ({}); {}",
            left.len(),
            left.join(", "),
            if stream {
                "call wait --stream again (exit 75)".to_string()
            } else if code == 75 {
                "call wait --any again (exit 75)".to_string()
            } else {
                format!("collect the next with: {} wait --any", script().display())
            }
        );
    } else if stream {
        eprintln!("delegate: all {} runs reported", reported.len());
    }
    code
}
fn completion_timing(already: &std::collections::HashSet<PathBuf>, run: &Path) -> &'static str {
    if already.contains(run) {
        "already-finished"
    } else {
        "finished-during-wait"
    }
}
fn print_archive_rescan(res: &archive::ArchiveRescan) {
    if output::json_enabled() {
        println!(
            "{}",
            json!({
                "archiveRescan": {
                    "path": res.root,
                    "count": res.count,
                    "bytes": res.bytes,
                    "updatedManifests": res.updated_manifests,
                    "previousBytes": res.previous_bytes,
                    "previousCount": res.previous_count,
                }
            })
        );
    } else if let (Some(pb), Some(pc)) = (res.previous_bytes, res.previous_count) {
        println!(
            "archive rescan: {} 份，共 {}（更新 {} 份 manifest；此前 {} 份 / {}）",
            res.count,
            format_bytes(res.bytes),
            res.updated_manifests,
            pc,
            format_bytes(pb),
        );
    } else {
        println!(
            "archive rescan: {} 份，共 {}（更新 {} 份 manifest）",
            res.count,
            format_bytes(res.bytes),
            res.updated_manifests,
        );
    }
}
fn clean(args: &[String]) -> Res<i32> {
    let (pos, flags, _) = parse_simple(
        "clean",
        args,
        &[
            "--finished",
            "--force",
            "--json",
            "--no-archive",
            "--sync",
            "--rescan-archive",
        ],
        &[],
    )?;
    if has(&flags, "--json") {
        output::enable_json();
    }
    let sync_gc = has(&flags, "--sync");
    let rescan_archive = has(&flags, "--rescan-archive");
    if pos.is_empty() && !has(&flags, "--finished") {
        if rescan_archive {
            let res = archive::rescan()?;
            print_archive_rescan(&res);
            return Ok(0);
        }
        return Err("clean requires runs, --finished, or --rescan-archive".into());
    }
    let mut targets = pos
        .iter()
        .map(|p| runs::resolve(p))
        .collect::<Res<Vec<_>>>()?;
    if has(&flags, "--finished") {
        for run in runs::all_runs().into_iter().chain(runs::archived_runs()) {
            // Archived records follow archive LRU policy, not `clean --finished`.
            if archive::is_record(&run) {
                continue;
            }
            if runs::settled_apply_lock_owner(&run) == runs::ApplyLockOwner::Apply {
                eprintln!(
                    "delegate: skip run {} (apply in flight)",
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
                continue;
            }
            if !runs::active(&runs::state(&run)) {
                let m = json(run.join("meta.json"));
                if worktree::detect_applied_outcome(&run, &m)
                    == worktree::DetectAppliedOutcome::Undecided
                {
                    eprintln!(
                        "delegate: skip run {} (apply in flight)",
                        run.file_name().unwrap_or_default().to_string_lossy()
                    );
                    continue;
                }
            }
            if !run.is_dir() {
                continue;
            }
            if has(&flags, "--force")
                || (run.join(".delivered").exists() && !runs::unmerged(&run))
            {
                targets.push(run);
            } else if runs::unmerged(&run) {
                eprintln!(
                    "delegate: keep unmerged worktree run {}; apply it or pass --force",
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
            } else if !runs::active(&runs::state(&run)) {
                eprintln!(
                    "delegate: keep unreported run {}; read it with wait/result or pass --force",
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
    }
    targets.sort();
    targets.dedup();
    let mut staged_any = false;
    for run in targets {
        if archive::is_record(&run) {
            let meta = json(run.join("meta.json"));
            let id = notes::run_id(&run, &meta);
            let arch_path = run
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if output::json_enabled() {
                println!(
                    "{}",
                    json!({"run": id, "alreadyCleaned": true, "removed": false, "archive": arch_path})
                );
            } else {
                println!("already cleaned & archived: {id} ({arch_path})");
            }
            continue;
        }
        if !run.is_dir() {
            continue;
        }
        let st = runs::state(&run);
        let name = run.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if pending_reply::status(&run).is_some() && !has(&flags, "--force") {
            eprintln!("delegate: keep run {name}; pending reply (stop cancels it)");
            continue;
        }
        if runs::active(&st) || runs::agent_alive(&run) {
            if runs::active(&st) {
                eprintln!("delegate: skip active run {name}");
            } else {
                eprintln!("delegate: skip active run {name} (its agent outlived the supervisor; stop it first: {} stop {name})",script().display());
            }
            continue;
        }
        // W026 fix: detect if changes are already in working tree or HEAD BEFORE archiving/removing,
        // even under `clean --force`, so `run_applied` dependencies unlock cleanly!
        let pre_meta = json(run.join("meta.json"));
        if worktree::detect_applied_outcome(&run, &pre_meta)
            == worktree::DetectAppliedOutcome::Undecided
        {
            eprintln!("delegate: skip active run {name} (apply in flight)");
            continue;
        }
        // Serialize archive + trash staging against `_gc-worker` (`remove_after_apply` /
        // `auto_clean_run`) and skip runs with an active foreground `delegate apply`/`land`.
        let _clean_apply_guard = match runs::acquire_apply_guard_for_maintenance(&run) {
            Ok(Some(guard)) => guard,
            Ok(None) | Err(_) => {
                if !run.is_dir() {
                    continue;
                }
                eprintln!("delegate: skip active run {name} (apply in flight)");
                continue;
            }
        };
        if !run.is_dir() {
            continue;
        }
        let st = runs::state(&run);
        if runs::active(&st) || runs::agent_alive(&run) {
            if runs::active(&st) {
                eprintln!("delegate: skip active run {name}");
            } else {
                eprintln!("delegate: skip active run {name} (its agent outlived the supervisor; stop it first: {} stop {name})",script().display());
            }
            continue;
        }
        let note = if runs::unmerged(&run) {
            "; its worktree was never applied"
        } else {
            ""
        };
        let run_meta = json(run.join("meta.json"));
        let archived = if has(&flags, "--no-archive") {
            None
        } else {
            archive::preserve(&run)?
        };
        let pending_notes = notes::pending_count_for_run(&run);
        let work_keep_hint = work::on_run_cleaned(&run, &run_meta);
        let run_id_for_ev = events::run_id_for(&run, &run_meta);
        let repo_for_ev = events::repo_for_meta(&run_meta);

        // Fast foreground bookkeeping: delete refs, stop any tracked systemd scopes, update history/index/events,
        // and atomically rename run + unshared non-pooled worktree to trash (<5ms).
        refs::delete_run(&run, &run_meta);
        let units = cleanup::reclaim_on_clean(&run, sync_gc);
        let wt_path = s(&run_meta["worktree"], "path").to_string();
        let wt_source = s(&run_meta["worktree"], "source").to_string();
        let shared = !wt_path.is_empty()
            && runs::all_runs().iter().any(|r| {
                r != &run && s(&json(r.join("meta.json"))["worktree"], "path") == wt_path
            });
        // In synchronous `--sync` mode, reclaim compose containers BEFORE renaming the worktree away
        // so compose/docker checks that expect the project working_dir still present succeed.
        let sync_containers = if sync_gc && !shared && !wt_path.is_empty() {
            let wt_p = Path::new(&wt_path);
            if wt_p.is_absolute() && wt_p != Path::new(&wt_source) {
                cleanup::containers(wt_p, false)
            } else {
                cleanup::Containers::default()
            }
        } else {
            cleanup::Containers::default()
        };
        let job_path = gc::stage_clean_to_trash(&run, &run_meta, !shared)?;
        staged_any = true;
        history::record_clean(&run, &run_meta, archived.as_deref());
        index::remove_run(&run);
        board::refresh_for_meta(&run_meta);
        events::emit(
            &run_id_for_ev,
            &repo_for_ev,
            "cleaned",
            json!({
                "name": s(&run_meta, "name"),
                "state": st,
                "archive": archived.as_ref().map(|p| p.to_string_lossy().into_owned()),
            }),
        );
        events::mark_run_read(&run_id_for_ev);
        drop(_clean_apply_guard);

        let containers = if sync_gc {
            let _ = gc::execute_job_inner(&job_path, false);
            sync_containers
        } else {
            cleanup::Containers::default()
        };
        let cleanup_note = if units > 0 {
            format!("；停止了 {units} 个 systemd 服务")
        } else {
            String::new()
        };
        let todo_note = if pending_notes > 0 {
            format!("；保留 {pending_notes} 条未完成待办")
        } else {
            String::new()
        };
        if output::json_enabled() {
            let mut obj = json!({"run":name,"state":st,"removed":true,"archive":archived,"systemdStopped":units,"containersRemoved":containers.removed,"containersRemovedNames":containers.removed_names,"containersKeptServing":containers.kept_serving,"diagnostic":containers.diagnostic,"gcAsync":!sync_gc});
            if pending_notes > 0 {
                obj["pendingNotes"] = json!(pending_notes);
            }
            println!("{obj}");
        } else {
            let container_note = if containers.removed > 0 {
                format!("；删除了容器 {}", containers.removed_names.join("、"))
            } else {
                String::new()
            };
            println!("removed {name} ({st}{note}{cleanup_note}{container_note}{todo_note})");
            if let Some(hint) = work_keep_hint {
                println!("{hint}");
            }
            containers.warn_kept();
            if let Some(path) = archived {
                println!("archive: {}", path.display());
            }
        }
    }
    if sync_gc {
        let orphans = cleanup::containers(&cache_dir().join("worktrees"), true);
        let agy_orphans = agy_accounts::cleanup_orphan_agy_homes();
        if output::json_enabled() {
            println!(
                "{}",
                json!({"orphanCleanup": orphans.json(), "agyHomeCleanup": agy_orphans.json()})
            );
        } else {
            if orphans.removed > 0 {
                println!(
                    "清理：删除了孤儿容器 {}（worktree 目录已不存在）",
                    orphans.removed_names.join("、")
                );
            }
            if agy_orphans.removed > 0 {
                println!("清理：删除了 {} 个孤儿 agy 临时目录", agy_orphans.removed);
            }
        }
        orphans.warn_kept();
    } else {
        let agy_orphans = agy_accounts::cleanup_orphan_agy_homes();
        if !output::json_enabled() && agy_orphans.removed > 0 {
            println!("清理：删除了 {} 个孤儿 agy 临时目录", agy_orphans.removed);
        }
        // Always kick off detached `_gc-worker` so trash removal, `git worktree prune`,
        // and orphan container sweeps run asynchronously without blocking foreground `clean`.
        if staged_any || has(&flags, "--finished") {
            gc::spawn_worker();
        }
        if output::json_enabled() {
            println!(
                "{}",
                json!({"orphanCleanup":{"async":true}, "agyHomeCleanup": agy_orphans.json()})
            );
        }
    }
    if rescan_archive {
        let res = archive::rescan()?;
        print_archive_rescan(&res);
    }
    Ok(0)
}
fn recover_session_id(run: &Path, meta: &Value) -> Option<String> {
    let evs = runs::events(run);
    if let Some(id) = evs
        .iter()
        .rev()
        .find(|x| s(x, "e") == "session" && !s(x, "id").is_empty())
        .map(|x| s(x, "id").to_string())
    {
        if agents::continuation_target(meta, &id).is_some() {
            return Some(id);
        }
    }
    if !crate::agy::is_agy(s(meta, "model")) {
        let sdir = s(meta, "sessionDir");
        if !sdir.is_empty() {
            for f in agents::session_files(Path::new(sdir)).into_iter().rev() {
                if let Some(stem) = f.file_stem().and_then(|x| x.to_str()) {
                    if let Some((_, id)) = stem.rsplit_once('_') {
                        if !id.is_empty() && agents::continuation_target(meta, id).is_some() {
                            return Some(id.to_string());
                        }
                    }
                }
            }
        }
    }
    let fork = s(meta, "fork");
    if !fork.is_empty() {
        if crate::agy::is_agy(s(meta, "model")) {
            return Some(fork.to_string());
        } else if Path::new(fork).is_file() {
            let sdir = Path::new(s(meta, "sessionDir"));
            if !sdir.as_os_str().is_empty() {
                let _ = fs::create_dir_all(sdir);
                if let Some(fname) = Path::new(fork).file_name() {
                    let dst = sdir.join(fname);
                    if !dst.is_file() {
                        let _ = fs::copy(fork, &dst);
                    }
                    if let Some(stem) = Path::new(fname).file_stem().and_then(|x| x.to_str()) {
                        if let Some((_, id)) = stem.rsplit_once('_') {
                            if !id.is_empty() && agents::continuation_target(meta, id).is_some() {
                                return Some(id.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn stop_run_process(run: &Path, interrupted_by_now: bool) -> Res<()> {
    let old = runs::state(run);
    if !runs::active(&old) && runs::agent_alive(run) {
        let pid = read(run.join("agent.pid"))
            .trim()
            .parse::<i32>()
            .unwrap_or(0);
        cleanup::record(run, pid);
        kill_group(pid, 1.0);
        agy_accounts::cleanup_run_agy_home(run);
    }
    if runs::active(&old) || runs::supervisor_alive(run) {
        let pid = read(run.join("pid")).trim().parse::<i32>().unwrap_or(0);
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        for tick in 0..60 {
            if run.join("exit_code").is_file() {
                break;
            }
            if tick >= 1 && !runs::supervisor_alive(run) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let run_meta = json(run.join("meta.json"));
        if !run.join("exit_code").is_file() {
            for file in ["agent.pid", "pi.pid", "pid"] {
                let pid = read(run.join(file)).trim().parse::<i32>().unwrap_or(0);
                if pid > 0 {
                    cleanup::record(run, pid);
                    kill_group(pid, 1.0);
                }
            }
            cleanup::record(run, 0);
            agy_accounts::cleanup_run_agy_home(run);
            let mut sum = json!({"state":"stopped"});
            if interrupted_by_now {
                sum["interruptedByNow"] = json!(true);
                sum["stoppedReason"] = json!("reply_now");
            }
            if let Some(sid) = recover_session_id(run, &run_meta) {
                sum["session"] = json!(sid);
            }
            if let Some(cleanup) = cleanup::summary(run) {
                sum["cleanup"] = cleanup;
            }
            finish_run(run, sum, 1)?;
        } else {
            let mut sum = json(run.join("summary.json"));
            let mut changed = false;
            let state_changed = s(&sum, "state") != "stopped";
            if state_changed {
                sum["state"] = json!("stopped");
                changed = true;
            }
            if interrupted_by_now && !b(&sum, "interruptedByNow") {
                sum["interruptedByNow"] = json!(true);
                sum["stoppedReason"] = json!("reply_now");
                changed = true;
            }
            if s(&sum, "session").is_empty() {
                if let Some(sid) = recover_session_id(run, &run_meta) {
                    sum["session"] = json!(sid);
                    changed = true;
                }
            }
            if changed {
                write_json(run.join("summary.json"), &sum)?;
                history::record_finish(run);
                if state_changed || interrupted_by_now {
                    let mut payload = json!({"name": s(&run_meta, "name"), "state": "stopped"});
                    if interrupted_by_now {
                        payload["interruptedByNow"] = json!(true);
                        payload["stoppedReason"] = json!("reply_now");
                    }
                    events::emit(
                        &events::run_id_for(run, &run_meta),
                        &events::repo_for_meta(&run_meta),
                        "stopped",
                        payload,
                    );
                }
            }
        }
    }
    if runs::agent_alive(run) {
        let pid = read(run.join("agent.pid"))
            .trim()
            .parse::<i32>()
            .unwrap_or(0);
        cleanup::record(run, pid);
        kill_group(pid, 1.0);
        agy_accounts::cleanup_run_agy_home(run);
    }
    if !run.join("result.md").exists() {
        touch(run.join(".delivered"));
    }
    index::upsert_run(run);
    board::refresh_for_run(run);
    Ok(())
}

fn stop(args: &[String]) -> Res<i32> {
    let (args, flags, _) = parse_simple("stop", args, &["--json"], &[])?;
    if has(&flags, "--json") {
        output::enable_json();
    }
    if args.is_empty() {
        return Err("stop requires at least one run".into());
    }
    for reference in args {
        let run1 = runs::resolve_head(&reference)?;
        let c1 = crate::pending_reply::cancel(&run1)?;
        let run = runs::resolve_head(&reference)?;
        let c2 = crate::pending_reply::cancel(&run)?;
        let mut discarded: Vec<(usize, PathBuf)> = Vec::new();
        for c in [c1, c2] {
            if c.cancelled > 0 {
                if let Some(p) = c.path {
                    if let Some(entry) = discarded.iter_mut().find(|(_, ep)| ep == &p) {
                        entry.0 += c.cancelled;
                    } else {
                        discarded.push((c.cancelled, p));
                    }
                }
            }
        }
        stop_run_process(&run, false)?;
        work::on_run_stopped(&run);
        let total_discarded: usize = discarded.iter().map(|(n, _)| *n).sum();
        if output::json_enabled() {
            let mut st = runs::status(&run);
            if total_discarded > 0 {
                st["discardedAppends"] = json!(total_discarded);
                if let Some((_, p)) = discarded.first() {
                    st["discardedAppendsPath"] = json!(p.to_string_lossy());
                }
                if discarded.len() > 1 {
                    st["discardedAppendsPaths"] = json!(discarded
                        .iter()
                        .map(|(n, p)| json!({"count": n, "path": p.to_string_lossy()}))
                        .collect::<Vec<_>>());
                }
            }
            println!("{}", format_status(st));
        } else {
            println!("{}", status_line(&run));
            for (count, path) in &discarded {
                println!(
                    "已丢弃 {count} 条未投递的追加（原文：{}）",
                    path.display()
                );
            }
        }
    }
    Ok(0)
}
fn filter_patch_bytes(data: &[u8], paths: &[String]) -> Res<Vec<u8>> {
    if paths.is_empty() {
        return Ok(data.to_vec());
    }
    let mut out_bytes = Vec::new();
    let mut blocks = Vec::<Vec<u8>>::new();
    for line in data.split_inclusive(|b| *b == b'\n') {
        if let Some(name) = line.strip_prefix(b"# binary/large file omitted: ") {
            if let Ok(name) = serde_json::from_slice::<String>(name) {
                if paths.iter().any(|p| crate::changes::under_path(&name, p)) {
                    out_bytes.extend_from_slice(line);
                }
            }
            continue;
        }
        if line.starts_with(b"diff --git ") || blocks.is_empty() {
            blocks.push(Vec::new());
        }
        blocks.last_mut().unwrap().extend_from_slice(line);
    }
    for block in blocks {
        if !block.starts_with(b"diff --git ") {
            continue;
        }
        let mut child = git_command()
            .args(["apply", "--numstat", "-z"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&block)
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into());
        }
        let name = out
            .stdout
            .splitn(3, |b| *b == b'\t')
            .nth(2)
            .unwrap_or_default();
        let name = String::from_utf8_lossy(name)
            .trim_end_matches('\0')
            .to_string();
        if paths.iter().any(|p| crate::changes::under_path(&name, p)) {
            out_bytes.extend_from_slice(&block);
        }
    }
    Ok(out_bytes)
}

fn archived_patch_file(run: &Path) -> Option<PathBuf> {
    if run.join("applied.patch").is_file() {
        Some(run.join("applied.patch"))
    } else if run.join("changes.patch").is_file() {
        Some(run.join("changes.patch"))
    } else {
        None
    }
}

fn print_archived_diff(run: &Path, paths: &[String], stat_only: bool) -> Res<i32> {
    let Some(patch_file) = archived_patch_file(run) else {
        return Err(format!("archived run {} has no retained patch", run.display()));
    };
    let meta = json(run.join("meta.json"));
    let id = notes::run_id(run, &meta);
    eprintln!(
        "delegate: {id} 已清理归档，从归档补丁读取（完整信息见 `delegate show {id}`）：{}",
        patch_file.display()
    );
    let data = fs::read(&patch_file).map_err(|e| format!("{}: {e}", patch_file.display()))?;
    let filtered = filter_patch_bytes(&data, paths)?;
    if stat_only {
        let mut child = git_command()
            .args(["apply", "--stat"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&filtered)
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            io::stdout().write_all(&out.stdout).map_err(|e| e.to_string())?;
            return Ok(0);
        }
    }
    io::stdout().write_all(&filtered).map_err(|e| e.to_string())?;
    Ok(0)
}

fn diff(args: &[String]) -> Res<i32> {
    let (options, separated_paths) = match args.iter().position(|arg| arg == "--") {
        Some(index) => (&args[..index], &args[index + 1..]),
        None => (args, &[][..]),
    };
    let (pos, flags, _) = parse_simple("diff", options, &["--stat", "--total", "--risky", "--round"], &[])?;
    let reference = pos.first().map(String::as_str).unwrap_or("last");
    let run = match runs::resolve_head(reference) {
        Ok(r) => r,
        Err(err) => match history::resolve_archive_record(reference) {
            Some(rec) => rec,
            None => return Err(err),
        },
    };
    let filter_paths: Vec<String> = pos
        .iter()
        .skip(1)
        .chain(separated_paths.iter())
        .cloned()
        .collect();
    if has(&flags, "--risky") {
        let meta = json(run.join("meta.json"));
        let round_only = has(&flags, "--round") && !has(&flags, "--total");
        let (rendered, _) = card::render_risky_diff(&run, &meta, round_only, &filter_paths)?;
        print!("{rendered}");
        return Ok(0);
    }
    if archive::is_record(&run) && archived_patch_file(&run).is_some() {
        return print_archived_diff(&run, &filter_paths, has(&flags, "--stat"));
    }
    let (meta, top, mut before, after) = match changes::chain_changes(&run) {
        Ok(x) => x,
        Err(err) => {
            if archived_patch_file(&run).is_some() {
                return print_archived_diff(&run, &filter_paths, has(&flags, "--stat"));
            }
            return Err(err);
        }
    };
    let before_label = if has(&flags, "--total") {
        let (total_before, label) = worktree::effective_total_base(&top, &meta);
        before = total_before;
        label
    } else if b(&meta, "netBaseAdvanced") {
        if let Some(tree) = changes::net_base_tree(&top, &meta) {
            before = tree;
            "net-base"
        } else {
            "base"
        }
    } else {
        "base"
    };
    let missing = refs::missing_in_top(
        &top,
        &run,
        &meta,
        &[(before_label, &before), ("after", &after)],
    );
    if !missing.is_empty() {
        if archive::is_record(&run) && archived_patch_file(&run).is_some() {
            return print_archived_diff(&run, &filter_paths, has(&flags, "--stat"));
        }
        return Err(refs::recovery_message(&run, &meta, &missing));
    }
    let mut cmd = git_command();
    cmd.arg("-C").arg(&top).args([
        "diff",
        "--no-renames",
        if unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1 {
            "--color=always"
        } else {
            "--color=never"
        },
    ]);
    if has(&flags, "--stat") {
        cmd.arg("--stat");
    }
    cmd.args([&before, &after, "--"]);
    cmd.args(pos.iter().skip(1));
    cmd.args(separated_paths);
    let status = cmd.status().map_err(|e| e.to_string())?;
    if !status.success() && run.join("changes.patch").is_file() && !has(&flags, "--total") {
        print!("{}", read(run.join("changes.patch")));
        return Ok(0);
    }
    Ok(status.code().unwrap_or(1))
}
fn patch(args: &[String]) -> Res<i32> {
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    if split != 1 {
        return Err("patch requires one run, followed by optional -- paths".into());
    }
    let run = match runs::resolve(&args[0]) {
        Ok(r) => r,
        Err(err) => match history::resolve_archive_record(&args[0]) {
            Some(rec) => rec,
            None => return Err(err),
        },
    };
    let file = if run.join("applied.patch").is_file() {
        run.join("applied.patch")
    } else {
        run.join("changes.patch")
    };
    let data = fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let paths = args.get(split + 1..).unwrap_or_default();
    let filtered = filter_patch_bytes(&data, paths)?;
    io::stdout().write_all(&filtered).map_err(|e| e.to_string())?;
    Ok(0)
}
fn adopt_command(args: &[String]) -> Res<i32> {
    let (pos, flags, _) = parse_simple("adopt", args, &["--json"], &[])?;
    if has(&flags, "--json") {
        output::enable_json();
    }
    if pos.is_empty() {
        return Err("adopt requires at least one run (usage: delegate adopt <run>...)".into());
    }
    let Some((new_caller, new_source)) = caller_source() else {
        return Err(format!(
            "adopt requires an active caller session ({})",
            hosts::caller_env_display_list()
        ));
    };
    touch_caller_session();

    let mut seen_runs = std::collections::HashSet::<PathBuf>::new();
    for reference in &pos {
        let resolved = runs::resolve(reference)?;
        let chain = runs::chain_rounds(&resolved);
        if chain.is_empty() {
            continue;
        }
        // Skip if this chain was already adopted by an earlier argument in the same invocation.
        if chain.iter().all(|r| seen_runs.contains(r)) {
            continue;
        }
        let head = chain.last().cloned().unwrap_or_else(|| resolved.clone());
        let head_meta_before = json(head.join("meta.json"));
        let head_id = events::run_id_for(&head, &head_meta_before);
        let head_name = s(&head_meta_before, "name").to_string();
        let head_repo = events::repo_for_meta(&head_meta_before);
        let from_caller = s(&head_meta_before, "caller").to_string();

        let mut round_ids: Vec<String> = Vec::with_capacity(chain.len());
        let mut work_ids: Vec<String> = Vec::new();
        for round in &chain {
            seen_runs.insert(round.clone());
            let mut meta = json(round.join("meta.json"));
            if !meta.is_object() {
                continue;
            }
            let rid = events::run_id_for(round, &meta);
            let wid = s(&meta, "workId").to_string();
            if !wid.is_empty() && !work_ids.contains(&wid) {
                work_ids.push(wid);
            }
            meta["caller"] = json!(&new_caller);
            meta["callerSource"] = json!(new_source);
            write_json(round.join("meta.json"), &meta)?;
            index::upsert_run(round);
            board::refresh_for_run(round);
            round_ids.push(rid);
        }

        work::on_runs_adopted(&round_ids, &work_ids, &new_caller);

        events::emit(
            &head_id,
            &head_repo,
            "adopted",
            json!({
                "name": head_name,
                "fromCaller": from_caller,
                "toCaller": new_caller,
                "callerSource": new_source,
                "rounds": round_ids,
            }),
        );

        if output::json_enabled() {
            println!(
                "{}",
                json!({
                    "run": head_id,
                    "name": head_name,
                    "fromCaller": from_caller,
                    "toCaller": new_caller,
                    "callerSource": new_source,
                    "rounds": round_ids,
                })
            );
        } else {
            let from_disp = if from_caller.is_empty() {
                "(无)"
            } else {
                from_caller.as_str()
            };
            let rounds_note = if round_ids.len() > 1 {
                format!("，共 {} 轮", round_ids.len())
            } else {
                String::new()
            };
            println!(
                "已接手 {head_id}（{head_name}{rounds_note}）：caller {from_disp} → {new_caller}"
            );
        }
    }
    Ok(0)
}

fn mark_applied_command(args: &[String]) -> Res<i32> {
    let (pos, flags, values) = parse_simple(
        "mark-applied",
        args,
        &["--check-files", "--json"],
        &["--commit"],
    )?;
    if has(&flags, "--json") {
        output::enable_json();
    }
    if pos.len() != 1 {
        return Err(
            "usage: delegate mark-applied <run> [--commit <sha>] [--check-files] [--json]".into(),
        );
    }
    let resolved = runs::resolve(&pos[0])?;
    let run = if runs::continues_conversation(&resolved) {
        runs::latest(resolved)
    } else {
        resolved
    };
    if runs::active(&runs::state(&run)) {
        return Err(format!(
            "{} is still running",
            run.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    let commit_arg = value(&values, "--commit");
    let check_files = has(&flags, "--check-files");
    let res = worktree::mark_applied(&run, commit_arg, check_files)?;

    let mut applied_ids = Vec::new();
    let mut committed_runs = std::collections::HashSet::new();
    for (rdir, meta, applied_doc) in &res.marked_runs {
        let rid = events::run_id_for(rdir, meta);
        let arch = archive::status(rdir).map(|m| PathBuf::from(s(&m, "path")));
        history::record_apply(
            rdir,
            meta,
            s(applied_doc, "at"),
            &res.commit_sha,
            "manual",
            arch.as_deref(),
        );
        events::emit(
            &rid,
            &events::repo_for_meta(meta),
            "applied",
            json!({
                "name": s(meta, "name"),
                "head": res.commit_sha,
                "commit": res.commit_sha,
                "appliedBy": "manual",
            }),
        );
        eta::record_calibration_applied(rdir, meta, s(applied_doc, "at"));
        events::mark_run_read(&rid);
        index::upsert_run(rdir);
        board::refresh_for_run(rdir);
        applied_ids.push(rid.clone());
        committed_runs.insert(rid);
    }

    let work_opts = work::ApplyWorkOptions {
        committed_runs,
        ..Default::default()
    };
    let work_hints = work::on_runs_applied_with_options(&res.marked_runs, &work_opts);
    work::check_stale_and_expired();
    dag_queue::advance();
    hook::record_action("apply", &applied_ids, None, false);
    for (rdir, _, _) in &res.marked_runs {
        pool::release_if_applied_chain(rdir);
    }
    premerge::spawn_worker_force(&res.source);

    let head_meta = json(run.join("meta.json"));
    let head_id = events::run_id_for(&run, &head_meta);
    let head_name = s(&head_meta, "name").to_string();
    let short_sha = &res.commit_sha[..res.commit_sha.len().min(7)];

    if output::json_enabled() {
        println!(
            "{}",
            json!({
                "run": head_id,
                "name": head_name,
                "commit": res.commit_sha,
                "appliedAt": res.applied_at,
                "appliedBy": "manual",
                "markedRuns": applied_ids,
                "checkedFiles": res.checked_files,
                "missingFiles": res.missing_files,
                "workHints": work_hints,
            })
        );
    } else {
        println!(
            "已标记为已合入：{}（{}）· commit {}（manual）",
            head_name, head_id, short_sha
        );
        if !res.missing_files.is_empty() {
            eprintln!(
                "提示：以下净改动文件未在 commit {} 中出现（可能是拆分提交或手工改名）：{}",
                short_sha,
                res.missing_files.join("、")
            );
        }
        for hint in work_hints {
            println!("{hint}");
        }
    }
    Ok(0)
}

fn files_command(args: &[String]) -> Res<i32> {
    let (pos, flags, _) = parse_simple("files", args, &["--json"], &[])?;
    if pos.len() > 1 {
        return Err(unrecognized_arg(&pos[1..].join(" "), &["--json"], "files"));
    }
    let reference = pos.first().map(String::as_str).unwrap_or("last");
    let resolved = match runs::resolve(reference) {
        Ok(r) => r,
        Err(err) => match history::resolve_archive_record(reference) {
            Some(rec) => rec,
            None => return Err(err),
        },
    };
    let run = if runs::continues_conversation(&resolved) {
        runs::latest(resolved)
    } else {
        resolved
    };
    let meta = json(run.join("meta.json"));
    let run_id = {
        let r = s(&meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            run.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    let files = worktree::run_files(&run);
    if has(&flags, "--json") || output::json_enabled() {
        println!(
            "{}",
            json!({
                "run": run_id,
                "count": files.len(),
                "files": files,
            })
        );
    } else {
        for path in &files {
            println!("{path}");
        }
    }
    Ok(0)
}
fn apply(args: &[String]) -> Res<i32> {
    apply_or_land(args, false)
}
fn land(args: &[String]) -> Res<i32> {
    apply_or_land(args, true)
}
fn apply_step_label_zh(step: &str) -> &'static str {
    match step {
        "dirty-overlap" => "源工作区目标文件已有未提交改动",
        "conflicts" => "文件冲突",
        "skipped-conflicts" => "跳过无法合并的文件",
        "conflict-markers" => "存在冲突标记",
        "regeneration" => "重新生成生成物",
        "cherry-pick" => "cherry-pick 保留提交",
        "commit" => "自动提交",
        _ => "应用",
    }
}
fn apply_or_land(args: &[String], land_mode: bool) -> Res<i32> {
    let apply_started_at = iso();
    let apply_t0 = std::time::Instant::now();
    let apply_flags: &[&str] = if land_mode {
        &[
            "--dry-run",
            "--merge",
            "--allow-dirty-overlap",
            "--resume-regenerate",
            "--verify",
            "--no-verify",
            "--keep",
            "--keep-open",
            "--force",
            "--json",
        ]
    } else {
        &[
            "--dry-run",
            "--merge",
            "--allow-dirty-overlap",
            "--resume-regenerate",
            "--verify",
            "--no-verify",
            "--keep",
            "--keep-open",
            "--force",
            "--keep-commits",
            "--commit",
            "--json",
        ]
    };
    let (pos, flags, kv) = parse_simple(
        if land_mode { "land" } else { "apply" },
        args,
        apply_flags,
        &["--closes", "-m", "--message", "-F"],
    )?;
    let closes_work = value(&kv, "--closes").map(str::to_string);
    if let Some(ref raw_w) = closes_work {
        let _ = work::validate_work_id(raw_w)?;
    }
    let keep_open = has(&flags, "--keep-open");
    let force_apply = has(&flags, "--force");
    if keep_open && closes_work.is_some() {
        return Err("--keep-open and --closes are exclusive".into());
    }
    if has(&flags, "--json") {
        output::enable_json();
    }
    if has(&flags, "--verify") && has(&flags, "--no-verify") {
        return Err("--verify and --no-verify are exclusive".into());
    }
    let commit_mode = land_mode || has(&flags, "--commit");
    if !land_mode && commit_mode && has(&flags, "--keep-commits") {
        return Err("--commit and --keep-commits are exclusive".into());
    }
    let mut msg_parts = Vec::<String>::new();
    let mut msg_files = Vec::<String>::new();
    for (k, v) in &kv {
        match k.as_str() {
            "-m" | "--message" => msg_parts.push(v.clone()),
            "-F" => msg_files.push(v.clone()),
            _ => {}
        }
    }
    if !msg_parts.is_empty() && !msg_files.is_empty() {
        return Err("-m/--message and -F are exclusive".into());
    }
    if msg_files.len() > 1 {
        return Err("-F may only be specified once".into());
    }
    let custom_message: Option<String> = if !msg_parts.is_empty() {
        let joined = msg_parts.join("\n\n");
        if joined.trim().is_empty() {
            return Err("commit message must not be empty".into());
        }
        Some(joined)
    } else if let Some(path) = msg_files.first() {
        let raw = if path == "-" {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                .map_err(|e| format!("read commit message from stdin: {e}"))?;
            buf
        } else {
            fs::read_to_string(path)
                .map_err(|e| format!("read commit message file {path}: {e}"))?
        };
        if raw.trim().is_empty() {
            return Err(format!("commit message file is empty: {path}"));
        }
        Some(raw)
    } else {
        None
    };
    if !land_mode && custom_message.is_some() && !commit_mode {
        return Err("-m/--message/-F require --commit (or use delegate land)".into());
    }
    let names = if pos.is_empty() {
        vec!["last".to_string()]
    } else {
        pos.clone()
    };
    let mut targets = Vec::new();
    for name in &names {
        let resolved = runs::resolve(name)?;
        let run = if runs::continues_conversation(&resolved) {
            runs::latest(resolved)
        } else {
            resolved
        };
        if runs::active(&runs::state(&run)) {
            return Err(format!(
                "{} is still running",
                run.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        if !targets.contains(&run) {
            targets.push(run);
        }
    }
    let forced = if has(&flags, "--verify") {
        Some(true)
    } else if has(&flags, "--no-verify") {
        Some(false)
    } else {
        None
    };
    let dry = has(&flags, "--dry-run");
    // Hold per-run `<run>/apply.lock` across apply + post-merge verify + commit so background
    // `_gc-worker` / `detect_applied` cannot reclaim a run or kill its `verify` scope mid-flight.
    // Acquire in sorted canonical path order to prevent AB-BA deadlocks across multi-run batches.
    let mut apply_guards = Vec::new();
    if !dry {
        let mut sorted_runs: Vec<PathBuf> = targets
            .iter()
            .map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
            .collect();
        sorted_runs.sort();
        sorted_runs.dedup();
        for run in sorted_runs {
            apply_guards.push(runs::acquire_apply_guard(&run)?);
        }
    }
    // Runs apply in the order given and stop at the first that fails; their acceptance
    // reruns once on the merged tree, after the last merge (field notes 16).
    struct DoneApply {
        run: PathBuf,
        name: String,
        source: String,
        conclusion: serde_json::Value,
        commands: Vec<String>,
        written_files: Vec<String>,
        regenerated_files: Vec<String>,
        had_dirty_merge: bool,
        already_applied: bool,
        stdout_lines: Vec<String>,
        committed_count: Option<usize>,
    }
    let mut done: Vec<DoneApply> = Vec::new();
    let mut applied_runs = Vec::new();
    let mut code = 0;
    let mut plan = Vec::<String>::new();
    for run in &targets {
        let meta = json(run.join("meta.json"));
        let keep_commits =
            !commit_mode && (has(&flags, "--keep-commits") || b(&meta["defaults"], "keepCommits"));
        let mut outcome = worktree::apply(
            run,
            has(&flags, "--merge"),
            dry,
            keep_commits,
            commit_mode,
            has(&flags, "--allow-dirty-overlap"),
            has(&flags, "--resume-regenerate"),
            land_mode,
        )?;
        if !outcome.already_applied && !dry && run.join(".applied").exists() {
            if !applied_runs.contains(run) {
                applied_runs.push(run.clone());
            }
            let applied_json = json(run.join(".applied"));
            let run_meta = json(run.join("meta.json"));
            let has_conflict_markers = outcome.conclusion["apply"]["conflictMarkers"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            if b(&run_meta, "isMerge") && !has_conflict_markers {
                merge::mark_merge_run_applied(run, s(&applied_json, "head"));
            }
            let path = s(&run_meta["worktree"], "path").to_string();
            let run_ns = run_meta["startedNs"].as_u64().unwrap_or(0);
            let mut propagate_targets: Vec<PathBuf> = Vec::new();
            if !path.is_empty() {
                for other in runs::all_runs() {
                    if other == *run {
                        continue;
                    }
                    let other_meta = json(other.join("meta.json"));
                    let other_ns = other_meta["startedNs"].as_u64().unwrap_or(0);
                    if s(&other_meta["worktree"], "path") == path
                        && !runs::active(&runs::state(&other))
                        && (other_ns <= run_ns || !runs::continues_conversation(&other))
                    {
                        propagate_targets.push(other);
                    }
                }
            }
            // Also propagate along inactive `parent` ancestors (including scoutQuestion parents
            // and cross-worktree continuations whose fresh worktree path differs from the parent).
            let mut cur_dir = run.clone();
            let mut cur_meta = run_meta.clone();
            let mut seen_anc = std::collections::BTreeSet::new();
            seen_anc.insert(events::run_id_for(run, &run_meta));
            while !s(&cur_meta, "parent").is_empty() {
                let parent_id = s(&cur_meta, "parent").to_string();
                if !seen_anc.insert(parent_id.clone()) {
                    break;
                }
                let Some(pdir) = cur_dir.parent().map(|d| d.join(&parent_id)) else {
                    break;
                };
                if !pdir.join("meta.json").is_file() {
                    break;
                }
                let pmeta = json(pdir.join("meta.json"));
                if !pdir.join(".applied").exists()
                    && !runs::active(&runs::state(&pdir))
                    && !runs::agent_alive(&pdir)
                    && !propagate_targets.contains(&pdir)
                {
                    propagate_targets.push(pdir.clone());
                }
                cur_dir = pdir;
                cur_meta = pmeta;
            }
            let tail_id = events::run_id_for(run, &run_meta);
            for other in propagate_targets {
                let mut other_meta = json(other.join("meta.json"));
                let mut other_applied = applied_json.clone();
                if !tail_id.is_empty() && other_applied.is_object() {
                    other_applied["supersededBy"] = json!(&tail_id);
                }
                let _ = write_json(other.join(".applied"), &other_applied);
                if !s(&applied_json, "at").is_empty() {
                    other_meta["appliedAt"] = applied_json["at"].clone();
                }
                if !s(&applied_json, "head").is_empty() {
                    other_meta["appliedHead"] = applied_json["head"].clone();
                }
                if !tail_id.is_empty() {
                    other_meta["supersededBy"] = json!(&tail_id);
                }
                let _ = write_json(other.join("meta.json"), &other_meta);
                if run.join(".sync-base").is_file() {
                    let _ = write(other.join(".sync-base"), read(run.join(".sync-base")));
                }
                refs::pin_run(&other, &other_meta);
                index::upsert_run(&other);
                if !applied_runs.contains(&other) {
                    applied_runs.push(other);
                }
            }
        }
        if outcome.code == 0 && (!outcome.already_applied || (forced == Some(true) && !dry)) {
            let verify_cmds = if land_mode {
                worktree::verify_plan_for_land(run, forced, &mut outcome.conclusion)?
            } else {
                worktree::verify_plan(run, forced, &mut outcome.conclusion)?
            };
            for command in verify_cmds {
                if !plan.contains(&command) {
                    plan.push(command);
                }
            }
        }
        code = outcome.code;
        // Capture acceptance before cleaning, since clean removes the recorded task metadata.
        let commands = worktree::acceptance(&meta);
        done.push(DoneApply {
            run: run.clone(),
            name: s(&meta, "name").to_string(),
            source: s(&meta["worktree"], "source").to_string(),
            conclusion: outcome.conclusion,
            commands,
            written_files: outcome.written_files,
            regenerated_files: outcome.regenerated_files,
            had_dirty_merge: outcome.had_dirty_merge,
            already_applied: outcome.already_applied,
            stdout_lines: outcome.stdout_lines,
            committed_count: None,
        });
        if code != 0 {
            break;
        }
    }
    let mut verify = serde_json::Value::Null;
    if code == 0 && !plan.is_empty() {
        if let Some(last) = done.last_mut() {
            verify = worktree::run_verify(&last.run, &plan);
            if verify["ok"] != json!(true) {
                code = 1;
            }
            last.conclusion["verify"] = verify.clone();
        }
    }
    let mut commit_failed_sources = std::collections::HashSet::<String>::new();
    if code == 0 && !dry && commit_mode {
        let mut sources = Vec::<String>::new();
        for item in &done {
            if item.already_applied {
                continue;
            }
            if !item.source.is_empty() && !sources.contains(&item.source) {
                sources.push(item.source.clone());
            }
        }
        for (src_idx, src) in sources.iter().enumerate() {
            let mut paths_set = std::collections::BTreeSet::<String>::new();
            let mut titles = Vec::<String>::new();
            let mut run_names = Vec::<String>::new();
            let mut dirty_merge = false;
            let mut indices = Vec::new();
            for (idx, item) in done.iter().enumerate() {
                if item.already_applied || item.source != *src {
                    continue;
                }
                indices.push(idx);
                // Stage the full chain net-changed file set (identical to `delegate files` / `diff --total`).
                for p in worktree::run_files(&item.run) {
                    paths_set.insert(p);
                }
                for p in &item.written_files {
                    paths_set.insert(p.clone());
                }
                for p in &item.regenerated_files {
                    paths_set.insert(p.clone());
                }
                if let Some(arr) = item.conclusion["commits"].as_array() {
                    for c in arr {
                        let t = s(c, "title");
                        if !t.is_empty() {
                            titles.push(t.to_string());
                        }
                    }
                }
                if !item.name.is_empty() {
                    run_names.push(item.name.clone());
                }
                dirty_merge |= item.had_dirty_merge;
            }
            let paths: Vec<String> = paths_set.into_iter().collect();
            if paths.is_empty() {
                continue;
            }
            let src_runs: Vec<PathBuf> = applied_runs
                .iter()
                .filter(|r| s(&json(r.join("meta.json"))["worktree"], "source") == src.as_str())
                .cloned()
                .collect();
            let mut trailer_runs = Vec::<String>::new();
            for &idx in &indices {
                let dm = json(done[idx].run.join("meta.json"));
                let rid = events::run_id_for(&done[idx].run, &dm);
                if !rid.is_empty() && !trailer_runs.contains(&rid) {
                    trailer_runs.push(rid);
                }
            }
            let msg_file_path = land_mode
                .then(|| indices.last().map(|&i| done[i].run.join("land-commit-msg.txt")))
                .flatten();
            let commit_opts = worktree::CommitAppliedOptions {
                custom_message: custom_message.as_deref(),
                keep_staged_on_error: land_mode,
                message_file_on_error: msg_file_path.as_deref(),
            };
            match worktree::commit_applied(
                Path::new(src),
                &src_runs,
                &paths,
                &titles,
                &run_names,
                &trailer_runs,
                dirty_merge,
                &commit_opts,
            ) {
                Ok((head, subject, staged_count)) => {
                    for idx in indices {
                        done[idx].conclusion["apply"]["committed"] = json!(true);
                        if !head.is_empty() {
                            done[idx].conclusion["apply"]["commit"] = json!(&head);
                        }
                        done[idx].conclusion["apply"]["commitSubject"] = json!(&subject);
                        done[idx].committed_count = Some(staged_count);
                    }
                    // HEAD advanced: wake `_merge-worker` for any other pending / blocked_mainline runs in this repo.
                    premerge::spawn_worker_force(Path::new(src));
                }
                Err(err) => {
                    code = 1;
                    for failed_src in &sources[src_idx..] {
                        commit_failed_sources.insert(failed_src.clone());
                    }
                    if let Some(&last_idx) = indices.last() {
                        done[last_idx].conclusion["apply"]["ok"] = json!(false);
                        done[last_idx].conclusion["apply"]["failedStep"] = json!("commit");
                        done[last_idx].conclusion["apply"]["failureDetail"] = json!(err.detail);
                        done[last_idx].conclusion["apply"]["writtenFiles"] = json!(&paths);
                        let next_cmds = if err.staged_kept {
                            if let Some(msg_file) = err.msg_file {
                                vec![format!(
                                    "已写入与暂存保持原样；修复后直接续做提交：git -C {} commit -F {}",
                                    shell_quote(src),
                                    shell_quote(&msg_file.to_string_lossy()),
                                )]
                            } else {
                                vec![format!(
                                    "已写入与暂存保持原样；修复后直接运行 git -C {} commit（附 Delegate-Run: {}）",
                                    shell_quote(src),
                                    trailer_runs.join(", "),
                                )]
                            }
                        } else {
                            let dm = json(done[last_idx].run.join("meta.json"));
                            let last_rid = events::run_id_for(&done[last_idx].run, &dm);
                            vec![format!(
                                "已写入文件保持原样；处理暂存区后按全链文件集提交：git -C {} add -A -- $({} files {last_rid}) && git -C {} commit",
                                shell_quote(src),
                                shell_quote(&script().to_string_lossy()),
                                shell_quote(src),
                            )]
                        };
                        done[last_idx].conclusion["apply"]["next"] = json!(next_cmds);
                    }
                    break;
                }
            }
        }
    }
    // Invariant: whenever any run reported `apply.ok == false`, a `failedStep`, unresolved
    // conflict markers, or a failed verify step, `apply`/`land` MUST NOT exit 0 (3 for conflicts /
    // unresolved conflict markers, 1 for other failures; signal codes >= 128 are preserved).
    {
        let mut has_conflict = false;
        let mut has_failure = !verify.is_null() && verify["ok"] != json!(true);
        for item in &done {
            let ap = &item.conclusion["apply"];
            let step = s(ap, "failedStep");
            let has_markers = ap["conflictMarkers"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            if has_markers || matches!(step, "conflicts" | "skipped-conflicts" | "conflict-markers")
            {
                has_conflict = true;
            }
            if ap["ok"] == json!(false) || !step.is_empty() {
                has_failure = true;
            }
        }
        if has_conflict && code < 128 {
            code = worktree::EXIT_CONFLICT;
        } else if has_failure && code == 0 {
            code = 1;
        }
    }
    let verb = if land_mode { "LAND" } else { "APPLY" };
    let cmd_lower = if land_mode { "land" } else { "apply" };
    let run_id_of = |item: &DoneApply| -> String {
        let r = s(&item.conclusion, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            item.run
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    let (verdict_line, single_line_only) = if code == 0 {
        if done.len() == 1 && done[0].already_applied {
            let rid = run_id_of(&done[0]);
            let at = s(&done[0].conclusion["apply"], "appliedAt");
            (format!("{verb} OK {rid}（已于 {at} 合入）"), true)
        } else {
            let ids = done.iter().map(&run_id_of).collect::<Vec<_>>().join(" ");
            (format!("{verb} OK {ids}"), false)
        }
    } else {
        let failing_item = done
            .iter()
            .rev()
            .find(|item| {
                let ap = &item.conclusion["apply"];
                ap["ok"] == json!(false)
                    || !s(ap, "failedStep").is_empty()
                    || ap["conflictMarkers"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty())
            })
            .or_else(|| done.last());
        let rid = failing_item.map(&run_id_of).unwrap_or_default();
        let reason = if !verify.is_null() && verify["ok"] != json!(true) {
            if b(&verify, "notExecuted") || b(&verify, "infrastructureFailure") {
                "验收未完成".to_string()
            } else {
                "验收失败".to_string()
            }
        } else if let Some(item) = failing_item {
            let ap = &item.conclusion["apply"];
            let step = s(ap, "failedStep");
            let zh = apply_step_label_zh(step);
            let written_empty = strings(&ap["writtenFiles"]).is_empty();
            if written_empty && matches!(step, "conflicts" | "dirty-overlap" | "conflict-markers") {
                format!("未合入：{zh}")
            } else {
                zh.to_string()
            }
        } else {
            "应用".to_string()
        };
        (format!("{verb} FAILED（{reason}） {rid}"), false)
    };
    if !output::json_enabled() {
        println!("{verdict_line}");
    }
    if output::json_enabled() || !single_line_only {
        for item in &done {
            for line in &item.stdout_lines {
                println!("{line}");
            }
            let run = &item.run;
            let conclusion = &item.conclusion;
            let commands = &item.commands;
            if item.already_applied {
                let run_id = s(conclusion, "run");
                let at = s(&conclusion["apply"], "appliedAt");
                if output::json_enabled() {
                    println!("{}", format_status(conclusion.clone()));
                    eprintln!("delegate: {run_id} 已于 {at} 合入");
                } else {
                    println!("{run_id} 已于 {at} 合入");
                }
                continue;
            }
            let final_line = if land_mode && conclusion["verify"]["skipped"] == json!("no-verify") {
                "已跳过验收（--no-verify）".to_string()
            } else if land_mode && conclusion["verify"]["skipped"] == json!("acceptStillValid") {
                "沿用交付时验收（仓库快照范围）".to_string()
            } else if conclusion["apply"]["ok"] == json!(true)
                && !dry
                && !verify.is_null()
                && conclusion["verify"].get("skipped").is_none()
            {
                String::new()
            } else if conclusion["acceptStillValid"] == json!(true) {
                "验收仍然有效（仓库快照范围）".to_string()
            } else if conclusion["apply"]["ok"] == json!(true)
                && !dry
                && b(conclusion, "applyVerifyDisabled")
                && conclusion["acceptStillValid"] == json!(false)
                && !b(conclusion, "acceptPending")
                && s(conclusion, "acceptValidityReason") != "acceptance failed"
            {
                if commands.is_empty() {
                    "主干已前进，验收快照失效；本仓库配置合入后不自动验收（任务没有验收命令）"
                        .to_string()
                } else {
                    format!(
                        "主干已前进，验收快照失效；本仓库配置合入后不自动验收，批量门禁时跑：{}",
                        commands.join("；")
                    )
                }
            } else {
                let validity = if b(conclusion, "acceptPending") {
                    "验收未完成（排队/基础设施）"
                } else if conclusion["acceptStillValid"] == json!(false) {
                    "验收无效"
                } else {
                    "验收有效性未确认"
                };
                if commands.is_empty() {
                    format!("{validity}；任务没有验收命令")
                } else if b(conclusion, "acceptPending") {
                    format!("{validity}；重排：{} apply --verify --keep {}；或本地：DELEGATE_REMOTE=0 {} lane {}",
                        shell_quote(&script().to_string_lossy()), run.file_name().unwrap_or_default().to_string_lossy(),
                        shell_quote(&script().to_string_lossy()), shell_quote(&commands.join(" && ")))
                } else {
                    format!("{validity}；需要在主干重跑：{}", commands.join("；"))
                }
            };
            let blind_note = output::blind_note(&conclusion["acceptBlind"]);
            println!("{}", format_status(conclusion.clone()));
            if !output::json_enabled() && conclusion["fastForward"].is_object() {
                let ff = &conclusion["fastForward"];
                if b(ff, "hit") {
                    let bh = s(ff, "baseHead");
                    let short = &bh[..7.min(bh.len())];
                    let ms = ff["ms"].as_u64().unwrap_or(0);
                    if dry {
                        println!("快进预演 ✓（基于 {short}）");
                    } else if conclusion["acceptStillValid"] == json!(true) {
                        println!("快进合入 ✓（基于 {short}，跳过重跑验收，{ms}ms）");
                    } else {
                        println!("快进合入 ✓（基于 {short}，{ms}ms）");
                    }
                } else {
                    let reason = s(ff, "reason");
                    if !reason.is_empty() && s(ff, "missCode") != "missing_premerge" {
                        println!("{reason}");
                    }
                }
            }
            if !output::json_enabled() && !dry && conclusion["apply"]["ok"] == json!(true) {
                let mut touched = std::collections::BTreeSet::<&str>::new();
                for p in &item.written_files {
                    touched.insert(p.as_str());
                }
                for p in &item.regenerated_files {
                    touched.insert(p.as_str());
                }
                let count = item.committed_count.unwrap_or(touched.len());
                if b(&conclusion["apply"], "committed") {
                    let hash = s(&conclusion["apply"], "commit");
                    let short = &hash[..7.min(hash.len())];
                    let subject = s(&conclusion["apply"], "commitSubject");
                    println!("已提交 {short} {subject}（{count} 个文件）");
                } else if !b(&conclusion["apply"], "keepCommits") && count > 0 {
                    let titles: Vec<&str> = conclusion["commits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| s(c, "title"))
                        .filter(|t| !t.is_empty())
                        .collect();
                    if titles.is_empty() {
                        println!("改动未提交：{count} 个文件");
                    } else if titles.len() == 1 {
                        println!("改动未提交：{count} 个文件；同事原提交标题：{}", titles[0]);
                    } else {
                        println!("改动未提交：{count} 个文件；同事原提交标题：");
                        for title in titles {
                            println!("  - {title}");
                        }
                    }
                }
            }
            if !output::json_enabled() && !(final_line.is_empty() && blind_note.is_empty()) {
                println!(
                    "{final_line}{}",
                    if blind_note.is_empty() || final_line.is_empty() {
                        blind_note.clone()
                    } else {
                        format!("；{blind_note}")
                    }
                );
            }
        }
        if !output::json_enabled() && !verify.is_null() {
            println!(
                "{}",
                if verify["ok"] == json!(true) {
                    format!("合并后验收通过：{}", plan.join("；"))
                } else if b(&verify, "notExecuted") || b(&verify, "infrastructureFailure") {
                    format!("合并已写入；{}；日志 {}", s(&verify, "next"), s(&verify, "log"))
                } else {
                    format!(
                        "合并后验收失败：{}；合并已写入主干，在主干修或 reply 同事；日志 {}",
                        s(&verify, "command"),
                        s(&verify, "log")
                    )
                }
            );
            if land_mode && verify["ok"] != json!(true) {
                if let Some(last) = done.last() {
                    let last_rid = run_id_of(last);
                    if b(&verify, "notExecuted") || b(&verify, "infrastructureFailure") {
                        println!("  下一步：{}", s(&verify, "next"));
                    } else {
                        println!(
                            "  下一步：在源工作区修复后重跑验收并提交（文件清单：{} files {last_rid}），或 {} reply {last_rid} \"修复验收失败\"",
                            shell_quote(&script().to_string_lossy()),
                            shell_quote(&script().to_string_lossy()),
                        );
                    }
                }
            }
        }
        if !output::json_enabled() {
            for item in &done {
                let conclusion = &item.conclusion;
                if conclusion["apply"]["ok"] == json!(false) {
                    let step = s(&conclusion["apply"], "failedStep");
                    let step_zh = apply_step_label_zh(step);
                    let detail = s(&conclusion["apply"], "failureDetail");
                    let written = strings(&conclusion["apply"]["writtenFiles"]);
                    let written_note = if written.is_empty() {
                        "未写入源工作区".to_string()
                    } else {
                        let shown: Vec<_> = written.iter().take(10).cloned().collect();
                        if written.len() > 10 {
                            format!(
                                "以下 {} 个文件已写入源工作区：{} 等",
                                written.len(),
                                shown.join("、")
                            )
                        } else {
                            format!(
                                "以下 {} 个文件已写入源工作区：{}",
                                written.len(),
                                shown.join("、")
                            )
                        }
                    };
                    println!(
                        "!!! {cmd_lower} 失败（阶段：{step_zh} / {step}{}）；{written_note}",
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!("；{detail}")
                        }
                    );
                    if let Some(nexts) = conclusion["apply"]["next"].as_array() {
                        for next_cmd in nexts.iter().filter_map(serde_json::Value::as_str) {
                            if !next_cmd.is_empty() {
                                println!("  下一步：{next_cmd}");
                            }
                        }
                    }
                }
            }
        }
        if !output::json_enabled() && !dry {
            for item in &done {
                let conclusion = &item.conclusion;
                if let Some(paths) = conclusion["apply"]["conflictMarkers"]
                    .as_array()
                    .filter(|p| !p.is_empty())
                {
                    println!(
                        "!!! applied with conflict markers / 有冲突待解决: {}",
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
    }
    if !dry {
        let apply_finished_at = iso();
        let apply_elapsed_ms = apply_t0.elapsed().as_millis() as u64;
        let mut conflict_marker_runs: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for d in &done {
            let marked = strings(&d.conclusion["apply"]["conflictMarkers"]);
            if !marked.is_empty() {
                let dm = json(d.run.join("meta.json"));
                conflict_marker_runs.insert(events::run_id_for(&d.run, &dm), marked);
            }
        }
        let mut applied_records: Vec<(PathBuf, Value, Value)> = Vec::new();
        for run in &applied_runs {
            let applied = json(run.join(".applied"));
            if !applied.is_object() {
                continue;
            }
            let meta = json(run.join("meta.json"));
            let run_id_ev = events::run_id_for(run, &meta);
            let superseded_by = s(&applied, "supersededBy");
            let has_conflicts = if conflict_marker_runs.contains_key(&run_id_ev) {
                true
            } else if !superseded_by.is_empty()
                && conflict_marker_runs.contains_key(superseded_by)
            {
                if let Some(m) = conflict_marker_runs.get(superseded_by).cloned() {
                    conflict_marker_runs.insert(run_id_ev.clone(), m);
                }
                true
            } else {
                let sum = json(run.join("summary.json"));
                let marked = strings(&sum["conflictMarkers"]);
                if !marked.is_empty() {
                    conflict_marker_runs.insert(run_id_ev.clone(), marked);
                    true
                } else {
                    false
                }
            };
            if !has_conflicts {
                let arch = archive::status(run).map(|m| PathBuf::from(s(&m, "path")));
                let by = s(&applied, "appliedBy");
                history::record_apply(
                    run,
                    &meta,
                    s(&applied, "at"),
                    s(&applied, "head"),
                    if by.is_empty() { "delegate" } else { by },
                    arch.as_deref(),
                );
                let done_item = done.iter().find(|d| d.run == *run);
                let run_started = done_item
                    .map(|d| s(&d.conclusion, "startedAt"))
                    .filter(|v| !v.is_empty())
                    .unwrap_or(&apply_started_at);
                let run_finished = done_item
                    .map(|d| s(&d.conclusion, "finishedAt"))
                    .filter(|v| !v.is_empty())
                    .unwrap_or(&apply_finished_at);
                let run_elapsed_ms = done_item
                    .and_then(|d| d.conclusion["elapsedMs"].as_u64())
                    .unwrap_or(apply_elapsed_ms);
                let mut ev_payload = json!({
                    "name": s(&meta, "name"),
                    "head": s(&applied, "head"),
                    "appliedBy": if by.is_empty() { "delegate" } else { by },
                    "startedAt": run_started,
                    "finishedAt": run_finished,
                    "elapsedMs": run_elapsed_ms,
                });
                if !superseded_by.is_empty() {
                    ev_payload["supersededBy"] = json!(superseded_by);
                }
                if let Some(d) = done_item {
                    if d.conclusion["fastForward"].is_object() {
                        ev_payload["fastForward"] = json!(b(&d.conclusion["fastForward"], "hit"));
                    }
                    if let Some(gms) = d.conclusion["applyTiming"]["generateMs"].as_u64() {
                        ev_payload["generateMs"] = json!(gms);
                    }
                    if b(&d.conclusion["applyTiming"], "regenerateTargetIsolated") {
                        ev_payload["regenerateTargetIsolated"] = json!(true);
                    }
                }
                events::emit(
                    &run_id_ev,
                    &events::repo_for_meta(&meta),
                    "applied",
                    ev_payload,
                );
                eta::record_calibration_applied(run, &meta, s(&applied, "at"));
                events::mark_run_read(&run_id_ev);
            }
            index::upsert_run(run);
            board::refresh_for_run(run);
            applied_records.push((run.clone(), meta, applied));
        }
        if !applied_records.is_empty() {
            let clean_applied_ids: Vec<String> = applied_records
                .iter()
                .map(|(r, m, _)| events::run_id_for(r, m))
                .filter(|rid| !conflict_marker_runs.contains_key(rid))
                .collect();
            if !clean_applied_ids.is_empty() {
                hook::record_action_timed(
                    "apply",
                    &clean_applied_ids,
                    None,
                    false,
                    &apply_started_at,
                    &apply_finished_at,
                    apply_elapsed_ms,
                );
            }
            let work_records: Vec<(PathBuf, Value, Value)> = if commit_failed_sources.is_empty() {
                applied_records
            } else {
                applied_records
                    .into_iter()
                    .filter(|(_, m, _)| {
                        !commit_failed_sources.contains(s(&m["worktree"], "source"))
                    })
                    .collect()
            };
            if !work_records.is_empty() {
                let mut committed_runs = std::collections::HashSet::new();
                let mut committed_worktrees = std::collections::HashSet::new();
                let mut verify_failed_runs = std::collections::HashSet::new();
                let post_verify_failed = !verify.is_null() && verify["ok"] == json!(false);
                for d in &done {
                    let is_committed = b(&d.conclusion["apply"], "committed")
                        || b(&d.conclusion["apply"], "keepCommits");
                    if is_committed {
                        let dm = json(d.run.join("meta.json"));
                        committed_runs.insert(events::run_id_for(&d.run, &dm));
                        let wt = s(&dm["worktree"], "path");
                        if !wt.is_empty() {
                            committed_worktrees.insert(wt.to_string());
                        }
                    }
                }
                for (r, m, _) in &work_records {
                    let rid = events::run_id_for(r, m);
                    let wt = s(&m["worktree"], "path");
                    if !wt.is_empty() && committed_worktrees.contains(wt) {
                        committed_runs.insert(rid.clone());
                    }
                    if post_verify_failed {
                        verify_failed_runs.insert(rid);
                    }
                }
                let no_conflicts = conflict_marker_runs.is_empty();
                let work_opts = work::ApplyWorkOptions {
                    closes_work_id: if commit_failed_sources.is_empty() && no_conflicts {
                        closes_work.clone()
                    } else {
                        None
                    },
                    keep_open,
                    forced: force_apply,
                    committed_runs,
                    verify_failed_runs,
                    conflict_marker_runs,
                };
                let work_hints = work::on_runs_applied_with_options(&work_records, &work_opts);
                work::check_stale_and_expired();
                if commit_failed_sources.is_empty() && no_conflicts {
                    dag_queue::advance();
                }
                if !output::json_enabled() {
                    for hint in work_hints {
                        println!("{hint}");
                    }
                }
            }
        }
    }
    if code == 0 && !dry && !output::json_enabled() {
        for item in &done {
            if item.already_applied {
                continue;
            }
            let count = worktree::run_files(&item.run).len();
            if count > 0 {
                let run_id = run_id_of(item);
                println!("本 run 改动文件（{count} 个）：delegate files {run_id}");
            }
        }
    }
    if !output::json_enabled() && !single_line_only {
        println!("{verdict_line}");
    }
    drop(apply_guards);
    if code == 0 && !dry && !has(&flags, "--keep") {
        let done_set: std::collections::HashSet<PathBuf> =
            done.iter().map(|item| item.run.clone()).collect();
        let mut staged_gc = false;

        let wt_is_shared_active = |run: &Path, wt_path: &str| -> bool {
            !wt_path.is_empty()
                && runs::all_runs().iter().any(|other| {
                    other != run
                        && s(&json(other.join("meta.json"))["worktree"], "path") == wt_path
                        && (runs::active(&runs::state(other))
                            || runs::apply_in_flight(other)
                            || !other.join(".applied").exists())
                })
        };

        // 1. Chain-tail applied runs (`done`):
        //    Fail-closed full auto-clean when committed (`--commit`/`--keep-commits`) or
        //    `verify.ok == true` or `acceptStillValid == true` (with no conflicts, no pending
        //    reply, and no `.generate-pending`; `.truncated` no longer blocks because
        //    `archive::preserve` saves full `result.md` and `result-original.md`).
        //    Otherwise keep lightweight `.applied-cleaned` and stage worktree removal to trash.
        for item in &done {
            if item.already_applied || !worktree::clean_on_apply(&item.run) {
                continue;
            }
            let sum = json(item.run.join("summary.json"));
            let no_conflicts = item.conclusion["apply"]["conflictMarkers"]
                .as_array()
                .is_none_or(|a| a.is_empty())
                && sum["conflictMarkers"]
                    .as_array()
                    .is_none_or(|a| a.is_empty());
            let no_gen_pending = !item.run.join(".generate-pending").exists();
            let no_pending_reply = pending_reply::status(&item.run).is_none();
            let not_active =
                !runs::active(&runs::state(&item.run)) && !runs::agent_alive(&item.run);
            let committed = b(&item.conclusion["apply"], "committed")
                || b(&item.conclusion["apply"], "keepCommits");
            let verify_ok = verify["ok"] == json!(true);
            let accept_valid = item.conclusion["acceptStillValid"] == json!(true);
            let should_full_clean = no_conflicts
                && no_gen_pending
                && no_pending_reply
                && not_active
                && (committed || verify_ok || accept_valid);

            if should_full_clean {
                let meta = json(item.run.join("meta.json"));
                let wt_path = s(&meta["worktree"], "path").to_string();
                let shared = wt_is_shared_active(&item.run, &wt_path);
                match runs::auto_clean_applied_run(&item.run, !shared) {
                    Ok(Some(arch)) => {
                        staged_gc = true;
                        eprintln!("delegate: archive: {}", arch.display());
                    }
                    Ok(None) => staged_gc = true,
                    Err(err) => {
                        eprintln!("delegate: apply cleanup: kept run: {err}");
                    }
                }
            } else {
                let (diagnostics, staged) = runs::remove_after_apply(&item.run);
                if staged {
                    staged_gc = true;
                }
                for diagnostic in diagnostics {
                    eprintln!("delegate: apply cleanup: {diagnostic}");
                }
                index::upsert_run(&item.run);
                board::refresh_for_run(&item.run);
            }
        }

        // 2. Superseded predecessors in the applied chain (`applied_runs` not in `done`):
        //    Clean immediately (fail-closed) so applied reply chains never leave dead rounds behind.
        for pred in &applied_runs {
            if done_set.contains(pred) || !pred.is_dir() {
                continue;
            }
            if !worktree::clean_on_apply(pred)
                || pred.join(".generate-pending").exists()
                || pending_reply::status(pred).is_some()
                || runs::active(&runs::state(pred))
                || runs::agent_alive(pred)
            {
                continue;
            }
            let sum = json(pred.join("summary.json"));
            if sum["conflictMarkers"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                continue;
            }
            let meta = json(pred.join("meta.json"));
            let wt_path = s(&meta["worktree"], "path").to_string();
            let shared = wt_is_shared_active(pred, &wt_path);
            match runs::auto_clean_applied_run(pred, !shared) {
                Ok(_) => staged_gc = true,
                Err(err) => {
                    eprintln!("delegate: apply predecessor cleanup: kept run: {err}");
                }
            }
        }

        if staged_gc {
            gc::spawn_worker();
        }
    }
    // Always release pool slots for runs that wrote `.applied` and have no unapplied/active sharer
    // left in the chain (even when `verify` failed, `--keep`, or `cleanOnApply: false`).
    if !dry {
        for run in &applied_runs {
            pool::release_if_applied_chain(run);
        }
        for item in &done {
            pool::release_if_applied_chain(&item.run);
        }
    }
    Ok(code)
}
fn main_inner(args: &[String]) -> Res<i32> {
    let Some((command, rest)) = args.split_first() else {
        return Err("the following arguments are required: command".into());
    };
    if command == "--version" {
        println!("delegate {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if command == "--help" || command == "-h" {
        help::print(None);
        return Ok(0);
    }
    if command == "__complete" {
        return completion::complete_command(rest);
    }
    let help_requested = if command == "lane" {
        let mut i = 0;
        while let Some(arg) = rest.get(i) {
            if arg == "--label" {
                i += 2;
            } else if matches!(arg.as_str(), "--measure" | "--json" | "--stdin-inherit") {
                i += 1;
            } else {
                break;
            }
        }
        rest.get(i)
            .is_some_and(|arg| arg == "--help" || arg == "-h")
    } else {
        rest.iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--help" || arg == "-h")
    };
    if help_requested && help::print(Some(command)) {
        return Ok(0);
    }
    if command == "_reply-pending" {
        pending_reply::deliver(Path::new(rest.first().ok_or("missing run")?))?;
        return Ok(0);
    }
    if command == "_source-check" { return source_guard::command(rest); }
    if command == "_supervise" {
        let run = rest.first().ok_or("missing run")?;
        supervise::supervise(Path::new(run))?;
        return Ok(0);
    }
    if command == "_remote" { return remote::command(rest); }
    if command == "remote" { return remote::check(rest); }
    if command == "_resource" {
        return resources::command(rest);
    }
    if command == "_measure" {
        let run = rest.first().ok_or("missing measurement run")?;
        let real = rest.get(1).ok_or("missing measured executable")?;
        return measure::execute_argv(Path::new(run), real, &rest[2..]);
    }
    if command == "_cmd-out" {
        let run = rest.first().ok_or("missing cmd-out run")?;
        let real = rest.get(1).ok_or("missing cmd-out executable")?;
        return cmd_out::execute_argv(Path::new(run), real, &rest[2..]);
    }
    if command == "_process-match" {
        return process_match::command(rest);
    }
    if command == "_gc-worker" {
        return gc::worker_command(rest);
    }
    if command == "_disk-prune-worker" {
        return disk::worker_command(rest);
    }
    if command == "_merge-worker" {
        return premerge::worker_command(rest);
    }
    if command == "_agy-models-refresh" {
        return agy_accounts::refresh_models_worker_command(rest);
    }
    if command == "_agy-keepalive-refresh" {
        return agy_accounts::refresh_keepalive_worker_command(rest);
    }
    if command == "snapshot" {
        return index::snapshot_command(rest);
    }
    if command == "tui" {
        return tui::command(rest);
    }
    match command.as_str() {
        "start" | "run" => {
            let o = launch::parse_launch(rest, false, command == "run")?;
            let max = o.max;
            let prog = o.progress;
            let full = o.full;
            let run = launch::start(o)?;
            let created_meta = json(run.join("meta.json"));
            let created_prompt = history::extract_user_prompt(&run, &created_meta);
            history::warn_similar_runs(&run, s(&created_meta, "name"), &created_prompt);
            hint_undelivered_other_runs(&run);
            hint_concurrent_writes(&run);
            if command == "start" {
                println!("{}", status_line(&run));
                queue::notice(&run);
                eprintln!(
                    "delegate: started {}; collect with: {} wait {}",
                    run.file_name().unwrap_or_default().to_string_lossy(),
                    script().display(),
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
                Ok(0)
            } else {
                eprintln!(
                    "delegate: started {}",
                    run.file_name().unwrap_or_default().to_string_lossy()
                );
                let max = check_in(max, std::slice::from_ref(&run));
                Ok(collect(
                    std::slice::from_ref(&run),
                    max,
                    prog,
                    full,
                    true,
                    false,
                    &format!(
                        "{} wait {}",
                        script().display(),
                        run.file_name().unwrap_or_default().to_string_lossy()
                    ),
                ))
            }
        }
        "reply" => {
            let mut o = launch::parse_launch(rest, true, true)?;
            if o.now {
                let mut target = runs::resolve_head(o.run.as_deref().unwrap_or("last"))?;
                if !runs::active(&runs::state(&target)) {
                    let latest_target = runs::latest(target.clone());
                    if latest_target != target {
                        target = latest_target;
                    }
                }
                let target_meta = json(target.join("meta.json"));
                let target_id = crate::notes::run_id(&target, &target_meta);
                let orig_run_ref = o.run.clone();
                o.run = Some(target.to_string_lossy().into_owned());
                if let Some(enqueued) = pending_reply::enqueue_if_scouting(rest, &mut o)? {
                    if o.wait {
                        eprintln!("{}", enqueued.human_line());
                        let max = check_in(o.max, std::slice::from_ref(&enqueued.run));
                        return Ok(collect(
                            std::slice::from_ref(&enqueued.run),
                            max,
                            o.progress,
                            o.full,
                            true,
                            false,
                            &format!("{} wait {}", script().display(), target_id),
                        ));
                    }
                    if output::json_enabled() {
                        eprintln!("delegate: {}", pending_reply::SCOUTING_HUMAN_NOTICE);
                        let mut st = runs::status(&enqueued.run);
                        st["appendDelivery"] = json!(enqueued.mode_str());
                        st["appendSeq"] = json!(enqueued.seq);
                        println!("{}", format_status(st));
                    } else {
                        println!("{}", enqueued.human_line());
                    }
                    return Ok(0);
                }
                if !runs::active(&runs::state(&target)) {
                    launch::check_reply_continuable(&target, &o, false)?;
                    eprintln!("delegate: {target_id} 已结束，--now 按普通 reply 处理");
                    o.now = false;
                    o.run = orig_run_ref;
                } else {
                    launch::check_reply_continuable(&target, &o, true)?;
                    let current_prompt = launch::read_prompt(&mut o)?;
                    match pending_reply::take_undelivered_for_now(&target)? {
                        pending_reply::TakeForNow::AlreadyFinished => {
                            launch::check_reply_continuable(&target, &o, false)?;
                            eprintln!("delegate: {target_id} 已结束，--now 按普通 reply 处理");
                            o.now = false;
                            o.prompt = Some(current_prompt);
                            o.prompt_file = None;
                            o.words.clear();
                            o.run = orig_run_ref;
                        }
                        pending_reply::TakeForNow::Active(undelivered) => {
                            let merged = pending_reply::format_now_merged_prompt(
                                &undelivered,
                                &current_prompt,
                            );
                            if !undelivered.is_empty() {
                                let mut imgs: Vec<String> =
                                    pending_reply::merged_images(&undelivered)
                                        .into_iter()
                                        .filter_map(|v| v.as_str().map(str::to_string))
                                        .collect();
                                for img in &o.images {
                                    if !imgs.contains(img) {
                                        imgs.push(img.clone());
                                    }
                                }
                                o.images = imgs;
                            }
                            o.prompt = Some(merged);
                            o.prompt_file = None;
                            o.words.clear();
                            stop_run_process(&target, true)?;
                            o.run = Some(target.to_string_lossy().into_owned());
                        }
                    }
                }
            } else if let Some(enqueued) = pending_reply::enqueue(rest, &mut o)? {
                if output::json_enabled() {
                    if enqueued.mode == pending_reply::EnqueueMode::Scouting {
                        eprintln!("delegate: {}", pending_reply::SCOUTING_HUMAN_NOTICE);
                    }
                    let mut st = runs::status(&enqueued.run);
                    st["appendDelivery"] = json!(enqueued.mode_str());
                    st["appendSeq"] = json!(enqueued.seq);
                    println!("{}", format_status(st));
                } else {
                    println!("{}", enqueued.human_line());
                }
                return Ok(0);
            }
            let max = o.max;
            let prog = o.progress;
            let full = o.full;
            let wait = o.wait;
            let parent = o.run.clone().unwrap_or_default();
            let run = launch::reply(o)?;
            hint_undelivered_other_runs(&run);
            let name = run
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if wait {
                eprintln!("delegate: started {name} (reply to {parent})");
                let max = check_in(max, std::slice::from_ref(&run));
                Ok(collect(
                    std::slice::from_ref(&run),
                    max,
                    prog,
                    full,
                    true,
                    false,
                    &format!("{} wait {}", script().display(), name),
                ))
            } else {
                println!("{}", status_line(&run));
                queue::notice(&run);
                eprintln!(
                    "delegate: started {name} (reply to {parent}); collect with: {} wait {name}",
                    script().display()
                );
                Ok(0)
            }
        }
        "wait" => {
            let (pos, flags, kv) = parse_simple(
                "wait",
                rest,
                &[
                    "--all",
                    "--machine",
                    "--current-repo",
                    "--no-result",
                    "--full",
                    "--progress",
                    "--any",
                    "--until-all",
                    "--stream",
                    "--exclusive",
                    "--json",
                ],
                &["--max", "--since"],
            )?;
            hook::record_action("wait", &pos, None, has(&flags, "--machine"));
            if has(&flags, "--json") {
                output::enable_json();
            }
            let mut max = value(&kv, "--max").map(seconds).transpose()?;
            if let Some(raw_since) = value(&kv, "--since") {
                let since = raw_since
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --since sequence number: {raw_since}"))?;
                return events::wait_since(since, &pos, max);
            }
            if has(&flags, "--machine") && !pos.is_empty() {
                return Err("--machine does not take run arguments".into());
            }
            let (explicit_any, stream, explicit_until_all) = (
                has(&flags, "--any"),
                has(&flags, "--stream"),
                has(&flags, "--until-all"),
            );
            if explicit_any && stream {
                return Err("--any and --stream cannot be combined".into());
            }
            if explicit_until_all && (explicit_any || stream) {
                return Err("--until-all cannot be combined with --any or --stream".into());
            }
            let until_all = explicit_until_all || (has(&flags, "--all") && !explicit_any && !stream);
            // Named waits have the same first-completion semantics as the default wait;
            // use --until-all when the caller needs every selected run.
            let any = !until_all && (explicit_any || !stream);
            let (mut list, hinted) = wait_list(&pos, &flags, false)?;
            if !until_all && !output::json_enabled() {
                let delivered = list
                    .iter()
                    .filter(|r| r.join(".delivered").exists())
                    .map(|r| {
                        r.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect::<Vec<_>>();
                if !delivered.is_empty() {
                    println!("以下 run 已交付，未等待：{}", delivered.join(", "));
                }
            }

            if any && (pos.is_empty() || explicit_any) {
                // A named run that was already reported in full is not waited for again, so
                // repeating the same `wait --any` walks through the rest.
                list.retain(|r| runs::active(&runs::state(r)) || !r.join(".delivered").exists());
            }
            if list.is_empty() {
                if !hinted {
                    eprintln!("delegate: no active or undelivered runs");
                }
                return Ok(0);
            }
            max = check_in(max, &list);
            if until_all {
                max = Some(max.unwrap_or(3000.0).min(3000.0));
            }
            let exclusive = has(&flags, "--exclusive");
            if any || stream {
                return Ok(wait_each(
                    list,
                    pos.is_empty().then_some((pos.as_slice(), flags.as_slice())),
                    max,
                    stream,
                    has(&flags, "--machine"),
                    has(&flags, "--progress"),
                    has(&flags, "--full"),
                    !has(&flags, "--no-result"),
                    exclusive,
                    &std::iter::once(script().to_string_lossy().into_owned())
                        .chain(std::iter::once("wait".into()))
                        .chain(rest.iter().cloned())
                        .map(|arg| shell_quote(&arg))
                        .collect::<Vec<_>>()
                        .join(" "),
                ));
            }
            Ok(collect(
                &list,
                max,
                has(&flags, "--progress"),
                has(&flags, "--full"),
                !has(&flags, "--no-result"),
                exclusive,
                &std::iter::once(script().to_string_lossy().into_owned())
                    .chain(std::iter::once("wait".into()))
                    .chain(rest.iter().cloned())
                    .map(|arg| shell_quote(&arg))
                    .collect::<Vec<_>>()
                    .join(" "),
            ))
        }
        "config" => {
            if !rest.is_empty() { return Err("usage: delegate config".into()); }
            let cwd = env::current_dir().map_err(|e| e.to_string())?;
            let cfg = config::load(git_top(&cwd).as_deref())?;
            println!("{}", serde_json::to_string_pretty(&cfg.value).map_err(|e| e.to_string())?);
            Ok(0)
        }
        "status" | "list" => {
            let (pos, flags, _) = parse_simple("status", rest, &["--json", "--all", "--files"], &[])?;
            if has(&flags, "--json") {
                output::enable_json();
            }
            let include_files = has(&flags, "--files");
            let detail = !pos.is_empty();
            let show_all = has(&flags, "--all");
            if detail {
                let mut head_cache: std::collections::HashMap<PathBuf, Option<String>> =
                    std::collections::HashMap::new();
                let mut stale_repos = std::collections::BTreeSet::<PathBuf>::new();
                let mut eta_env: Option<(speed::EtaModel, eta::LiveContext)> = None;
                for x in &pos {
                    match runs::resolve_head(x) {
                        Ok(run) => {
                            let mut status = runs::status_detail(&run);
                            premerge::overlay_live_status(&mut status, &run, &mut head_cache);
                            premerge::collect_stale_repo(&run, &status, &mut stale_repos);
                            let (eta_model, eta_ctx) = eta_env.get_or_insert_with(|| {
                                let st = state_dir();
                                let now_ts = epoch() as i64;
                                let mut vis = runs::all_runs();
                                if !vis.contains(&run) {
                                    vis.push(run.clone());
                                }
                                (
                                    speed::load_or_refresh_eta_model_in(&st, now_ts, true),
                                    eta::LiveContext::capture(&st, now_ts, &vis),
                                )
                            });
                            eta::overlay_status_eta(&mut status, &run, eta_model, eta_ctx);
                            if output::json_enabled() {
                                if !include_files {
                                    if let Some(obj) = status.as_object_mut() {
                                        obj.remove("files");
                                    }
                                }
                                println!("{}", format_status(status));
                            } else {
                                println!("{}", output::human_detail(&run, &status));
                            }
                        }
                        Err(err) => {
                            if let Ok(chain) = notes::resolve_cleaned(x) {
                                if output::json_enabled() {
                                    println!("{}", format_status(output::cleaned_note_json(&chain)));
                                } else {
                                    println!("{}", output::human_cleaned_note(&chain, true));
                                }
                            } else {
                                return Err(err);
                            }
                        }
                    }
                }
                premerge::wake_repos(&stale_repos);
                return Ok(0);
            }

            let state_root = state_dir();
            let idx = index::load_index(&state_root);
            let wsig = index::work_file_sig(&state_root);
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let cur_repo_canon = {
                let raw = git_top_fast(&cwd).unwrap_or_else(|| cwd.clone());
                fs::canonicalize(&raw).unwrap_or(raw)
            };
            let all_with_repos = runs::all_machine_runs_sorted_with_index(&state_root, &idx);
            let mut repo_tag_by_run: std::collections::HashMap<PathBuf, String> =
                std::collections::HashMap::new();
            let all: Vec<PathBuf> = all_with_repos
                .into_iter()
                .map(|(repo_root, run_dir)| {
                    let repo_canon = fs::canonicalize(&repo_root).unwrap_or(repo_root);
                    if repo_canon != cur_repo_canon {
                        if let Some(name) = repo_canon.file_name().and_then(|n| n.to_str()) {
                            if !name.is_empty() {
                                repo_tag_by_run.insert(run_dir.clone(), name.to_string());
                            }
                        }
                    }
                    run_dir
                })
                .collect();
            let cleaned_notes = notes::cleaned_pending_chains(&all);
            let mut head_cache: std::collections::HashMap<PathBuf, Option<String>> =
                std::collections::HashMap::new();
            let mut stale_repos = std::collections::BTreeSet::<PathBuf>::new();
            if show_all {
                let eta_env = if !all.is_empty() {
                    let now_ts = epoch() as i64;
                    Some((
                        speed::load_or_refresh_eta_model_in(&state_root, now_ts, true),
                        eta::LiveContext::capture(&state_root, now_ts, &all),
                    ))
                } else {
                    None
                };
                let mut rows: Vec<(&PathBuf, Value)> = Vec::with_capacity(all.len());
                let mut superseded_parents = std::collections::HashSet::<String>::new();
                for run in &all {
                    let mut status = index::status_cached(run, &idx, &wsig);
                    premerge::overlay_live_status(&mut status, run, &mut head_cache);
                    premerge::collect_stale_repo(run, &status, &mut stale_repos);
                    if let Some((ref eta_model, ref eta_ctx)) = eta_env {
                        eta::overlay_status_eta(&mut status, run, eta_model, eta_ctx);
                    }
                    let parent_id = s(&status, "parent");
                    if !parent_id.is_empty() {
                        superseded_parents.insert(parent_id.to_string());
                    }
                    rows.push((run, status));
                }
                for (run, mut status) in rows {
                    if output::json_enabled() {
                        if !include_files {
                            if let Some(obj) = status.as_object_mut() {
                                obj.remove("files");
                            }
                        }
                        println!("{}", format_status(status));
                    } else {
                        let rid = s(&status, "run");
                        if !rid.is_empty() && superseded_parents.contains(rid) {
                            continue;
                        }
                        let repo_tag = repo_tag_by_run.get(run).map(String::as_str);
                        println!(
                            "{}",
                            output::human_line_with_repo(run, &status, true, repo_tag)
                        );
                    }
                }
                for chain in &cleaned_notes {
                    if output::json_enabled() {
                        println!("{}", format_status(output::cleaned_note_json(chain)));
                    } else {
                        println!("{}", output::human_cleaned_note(chain, false));
                    }
                }
                if !output::json_enabled() {
                    print_status_lanes()?;
                }
                premerge::wake_repos(&stale_repos);
                return Ok(0);
            }

            let hist_entries = history::load_entries(&history::current_history_key());
            let entries: Vec<(PathBuf, Value, Value)> = all
                .iter()
                .map(|run| {
                    let (mut st, m) = index::status_and_meta_cached(run, &idx, &wsig);
                    premerge::overlay_live_status(&mut st, run, &mut head_cache);
                    (run.clone(), st, m)
                })
                .collect();
            let replied_ids = runs::superseded_by_reply_cached(&entries, &hist_entries);
            let notes_exist = work::any_notes_exist();

            let now_ts = epoch() as i64;
            let work_items_all = work::load_readonly_in(&state_root);
            let mut owner_pending_items: Vec<(&work::WorkItem, Vec<String>, i64)> = work_items_all
                .iter()
                .filter(|w| work::is_owner_pending_item(w))
                .map(|w| {
                    let bl = work::owner_blocking_ids(&w.id, &work_items_all);
                    let ws = work::owner_waiting_secs(w, now_ts);
                    (w, bl, ws)
                })
                .collect();
            owner_pending_items.sort_by(|a, b| {
                (!b.1.is_empty())
                    .cmp(&(!a.1.is_empty()))
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| a.0.id.cmp(&b.0.id))
            });
            let owner_pending = owner_pending_items.len();
            let open_work_json: Vec<Value> = work_items_all
                .iter()
                .filter(|w| w.state != "done")
                .map(work::WorkItem::to_json)
                .collect();
            let work_overlays = work::collect_active_run_overlays(&work_items_all, now_ts);
            let all_statuses: Vec<&Value> = entries.iter().map(|(_, st, _)| st).collect();
            let all_by_id: std::collections::HashMap<String, &Value> = all_statuses
                .iter()
                .filter_map(|st| {
                    let r = s(st, "run");
                    (!r.is_empty()).then(|| (r.to_string(), *st))
                })
                .collect();
            let pending_split =
                pulse::split_pending_runs_refs(&all_statuses, &open_work_json, now_ts);
            let active_pending_set: std::collections::HashSet<&str> = pending_split
                .active_pending
                .iter()
                .map(String::as_str)
                .collect();
            let stale_pending_set: std::collections::HashSet<&str> = pending_split
                .stale_pending
                .iter()
                .map(String::as_str)
                .collect();

            let mut running = 0usize;
            let mut pending_apply = 0usize;
            let mut pending_question = 0usize;
            let mut queued = 0usize;
            let mut unread = 0usize;
            let mut rejected = 0usize;
            let mut other_actionable = 0usize;
            let mut claimed_count = 0usize;
            let mut deferred_count = 0usize;
            let mut pending_todo = 0usize;
            let mut shown: Vec<(PathBuf, Value)> = Vec::new();
            let mut shown_ids = std::collections::HashSet::<String>::new();
            let mut hidden_ids = std::collections::HashSet::<String>::new();

            for (i, (run, status, idx_meta)) in entries.iter().enumerate() {
                let st = s(status, "state");
                let id = {
                    let r = s(status, "run");
                    if !r.is_empty() {
                        r.to_string()
                    } else {
                        run.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    }
                };
                let is_replied = replied_ids.contains(&id);
                let is_applied =
                    b(status, "applied") || !s(idx_meta, "appliedAt").is_empty();
                let is_cleaned = b(status, "cleaned") || st == "cleaned";
                let is_adopted_scout =
                    !s(status, "scoutAdoptedBy").trim().is_empty() || b(status, "scoutAdopted");
                let is_work_closed = !s(status, "workClosedAt").trim().is_empty();
                let wid = s(status, "workId");
                let active_claim = work_overlays.claim_for(&id, wid);
                let active_defer = work_overlays.defer_for(&id, wid);
                let unresolved_conflicts = status["conflictMarkers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|path| {
                        let src = s(idx_meta, "worktreeSource");
                        !src.is_empty()
                            && !worktree::conflict_labels(&Path::new(src).join(path)).is_empty()
                    });
                let is_question =
                    b(status, "question") && !is_replied && !is_adopted_scout && !is_work_closed;
                let result_read = !s(status, "resultReadAt").trim().is_empty();
                let zero_change = hook_check::is_zero_change_delivery_ref(status, &all_by_id);
                let eligible_for_overlay = !is_applied
                    && !is_cleaned
                    && !is_replied
                    && !is_adopted_scout
                    && !is_work_closed
                    && (unresolved_conflicts
                        || hook_check::is_run_pending_actionable(
                            st,
                            s(status, "mode"),
                            is_applied,
                            is_cleaned,
                            is_question,
                            result_read,
                            is_replied,
                            zero_change,
                        ));
                let note_pending = if notes_exist {
                    notes::for_run(run, &all).map_or(0, |c| c.pending_count())
                } else {
                    0
                };

                let mut status_out = status.clone();
                let mut keep = if pulse::is_run_active_running_state(status) {
                    running += 1;
                    true
                } else if is_status_queued_run(
                    status,
                    st,
                    is_applied,
                    is_cleaned,
                    is_replied,
                    is_work_closed,
                ) {
                    queued += 1;
                    true
                } else if eligible_for_overlay && active_claim.is_some() {
                    if let Some(c) = active_claim {
                        status_out["claim"] = json!({
                            "note": c.note,
                            "at": c.at,
                            "until": c.until,
                            "workId": c.work_id,
                            "label": work::active_claim_label(&c.note, &c.at, now_ts),
                        });
                    }
                    claimed_count += 1;
                    true
                } else if eligible_for_overlay && active_defer.is_some() {
                    if let Some(d) = active_defer {
                        status_out["defer"] = json!({
                            "reason": d.reason,
                            "until": d.until,
                            "workId": d.work_id,
                            "label": work::active_defer_label(&d.reason, &d.until, now_ts),
                        });
                    }
                    deferred_count += 1;
                    true
                } else if stale_pending_set.contains(id.as_str()) {
                    // >24h unattached pending runs are tracked in `stalePending` (same as `SnapshotPulse`)
                    false
                } else if active_pending_set.contains(id.as_str()) {
                    if b(status, "question") {
                        pending_question += 1;
                    } else if st == "rejected" {
                        rejected += 1;
                    } else if matches!(st, "delivered" | "answered") {
                        let has_worktree_changes =
                            runs::chain_pending_apply_files_cached(i, &entries) > 0;
                        let needs_ctrl = s(&status["review"], "verdict") == "NEEDS_CONTROLLER"
                            && !is_applied
                            && !is_replied
                            && !(status["sign"].is_object() && b(&status["sign"], "valid"));
                        if unresolved_conflicts
                            || (has_worktree_changes && !is_applied && !is_replied)
                        {
                            pending_apply += 1;
                        } else if needs_ctrl {
                            other_actionable += 1;
                        } else {
                            unread += 1;
                        }
                    } else {
                        other_actionable += 1;
                    }
                    true
                } else {
                    false
                };

                if !keep && !is_replied && note_pending > 0 {
                    keep = true;
                }

                if keep {
                    if !is_replied {
                        pending_todo += note_pending;
                    }
                    shown_ids.insert(id);
                    shown.push((run.clone(), status_out));
                } else {
                    hidden_ids.insert(id);
                }
            }
            pending_todo += cleaned_notes
                .iter()
                .map(|c| c.pending_count())
                .sum::<usize>();

            let mut finished_ids = hidden_ids;
            for e in &hist_entries {
                if !shown_ids.contains(&e.run) {
                    finished_ids.insert(e.run.clone());
                }
            }
            let finished_count = finished_ids.len();

            let arch_usage = archive::usage();
            let disk_health = disk::inspect_readonly(&state_root, &cache_dir(), now_ts);
            let colab_snap = colab::inspect_readonly_in(&cache_dir(), now_ts);
            let owner_drop_diags =
                owner_drop::diagnostics_readonly(&state_root, Some(&cur_repo_canon));
            let table_repos = tables::collect_target_repos(
                &state_root,
                &work_items_all,
                (!cur_repo_canon.as_os_str().is_empty()).then_some(cur_repo_canon.as_path()),
                &[],
            );
            let tables_report = tables::inspect_for_status(
                &state_root,
                &table_repos,
                (!cur_repo_canon.as_os_str().is_empty()).then_some(cur_repo_canon.as_path()),
                &work_items_all,
                now_ts,
            );
            let concurrency_plan = lane::local_plan(None).ok();
            let concurrency_pool = concurrency_plan
                .as_ref()
                .map(|plan| jobserver::inspect_pool_readonly(plan.pool_tokens, plan.budget));

            if !shown.is_empty() {
                let shown_paths: Vec<PathBuf> = shown.iter().map(|(r, _)| r.clone()).collect();
                let eta_model = speed::load_or_refresh_eta_model_in(&state_root, now_ts, true);
                let eta_ctx = eta::LiveContext::capture(&state_root, now_ts, &shown_paths);
                for (run, status) in &mut shown {
                    eta::overlay_status_eta(status, run, &eta_model, &eta_ctx);
                }
            }

            if output::json_enabled() {
                for (_run, status) in &shown {
                    let mut status = status.clone();
                    if !include_files {
                        if let Some(obj) = status.as_object_mut() {
                            obj.remove("files");
                        }
                    }
                    println!("{}", format_status(status));
                }
                for chain in &cleaned_notes {
                    println!("{}", format_status(output::cleaned_note_json(chain)));
                }
                let mut summary = json!({
                    "running": running,
                    "pendingApply": pending_apply,
                    "pendingQuestion": pending_question,
                    "queued": queued,
                    "unread": unread,
                    "rejected": rejected,
                    "pendingNotes": pending_todo,
                    "otherActionable": other_actionable,
                    "claimed": claimed_count,
                    "deferred": deferred_count,
                    "ownerPending": owner_pending,
                    "controllerPending": pending_split.active_pending.len(),
                    "stalePending": pending_split.stale_pending.len(),
                    "finished": finished_count,
                    "archiveBytes": arch_usage.bytes,
                    "archiveCount": arch_usage.count,
                    "archiveFsCritical": arch_usage.fs_critical,
                    "archiveSizeWarning": arch_usage.size_warning,
                    "archiveWarnBytes": arch_usage.warn_bytes,
                    "diskHealth": disk_health.to_json(),
                    "history": "delegate history"
                });
                if let Some(ref plan) = concurrency_plan {
                    summary["concurrency"] = match concurrency_pool.as_ref() {
                        Some(pool) => plan.to_json_with_pool(pool),
                        None => plan.to_json(),
                    };
                }
                if !owner_drop_diags.is_empty() {
                    summary["ownerDropWarnings"] = json!(owner_drop_diags
                        .iter()
                        .map(|d| d.to_json())
                        .collect::<Vec<_>>());
                }
                if let Some(ref snap) = colab_snap {
                    summary["colab"] = snap.to_summary_json();
                }
                if !tables_report.summary_json.is_empty() {
                    summary["tables"] = json!(tables_report.summary_json);
                }
                println!("{}", json!({"statusSummary": summary}));
            } else {
                let warn_line = pulse::format_status_quota_alert_line_in(&state_root, now_ts);
                if let Some(ref line) = warn_line {
                    println!("{line}");
                }
                if let Some(diag) = owner_drop_diags.first() {
                    println!("{}", diag.format_warning_line());
                }
                if let Some(ref snap) = colab_snap {
                    for line in snap.format_status_alert_lines() {
                        println!("{line}");
                    }
                }
                for line in &tables_report.warning_lines {
                    println!("{line}");
                }
                let mut counts = format!(
                    "运行中 {running} · 待合入 {pending_apply} · 待回答 {pending_question} · 排队 {queued}"
                );
                if unread > 0 {
                    counts.push_str(&format!(" · 待读 {unread}"));
                }
                if rejected > 0 {
                    counts.push_str(&format!(" · 未通过 {rejected}"));
                }
                if pending_todo > 0 {
                    counts.push_str(&format!(" · 待办 {pending_todo}"));
                }
                if other_actionable > 0 {
                    counts.push_str(&format!(" · 异常 {other_actionable}"));
                }
                if claimed_count > 0 {
                    counts.push_str(&format!(" · 处理中 {claimed_count}"));
                }
                if deferred_count > 0 {
                    counts.push_str(&format!(" · 暂缓 {deferred_count}"));
                }
                if owner_pending > 0 {
                    counts.push_str(&format!(" · 待拍板 {owner_pending}"));
                }
                println!("{counts}");
                for (run, status) in &shown {
                    let repo_tag = repo_tag_by_run.get(run).map(String::as_str);
                    println!(
                        "{}",
                        output::human_line_with_repo(run, status, true, repo_tag)
                    );
                }
                for chain in &cleaned_notes {
                    println!("{}", output::human_cleaned_note(chain, false));
                }
                let mut footer_parts = Vec::new();
                if finished_count > 0 {
                    footer_parts.push(format!("另有 {finished_count} 条已结束：delegate history"));
                }
                if arch_usage.count > 0 {
                    let mut arch_text = format!(
                        "归档占用 {}（{} 份）",
                        format_bytes(arch_usage.bytes),
                        arch_usage.count
                    );
                    if arch_usage.size_warning {
                        arch_text.push_str(&format!(
                            "（归档总量异常偏大，超过阈值 {}，位于 {}）",
                            format_bytes(arch_usage.warn_bytes),
                            cache_dir().join("archive").display()
                        ));
                    }
                    if arch_usage.fs_critical {
                        if let Some(avail) = arch_usage.fs_avail_bytes {
                            arch_text.push_str(&format!(
                                "（文件系统剩余仅 {}，将按最久未读清理可重建字节）",
                                format_bytes(avail)
                            ));
                        }
                    }
                    footer_parts.push(arch_text);
                }
                if let Some(ref plan) = concurrency_plan {
                    if plan.heavy_jobs_explicit {
                        let summary_str = match concurrency_pool.as_ref() {
                            Some(pool) => plan.format_summary_with_pool(pool),
                            None => plan.format_summary(),
                        };
                        footer_parts.push(format!("编译并发：{summary_str}"));
                    }
                }
                if !footer_parts.is_empty() {
                    println!("{}", footer_parts.join(" · "));
                }
                if disk_health.should_show_in_status() {
                    if let Some(line) = disk_health.format_compact_line() {
                        println!("{line}");
                    }
                    for line in disk_health.format_stale_lines() {
                        println!("{line}");
                    }
                }
                print_status_lanes()?;
                if let Some(ref snap) = colab_snap {
                    if let Some(line) = snap.format_status_compact_line() {
                        println!("{line}");
                    }
                }
                if owner_pending > 0 {
                    let preview: Vec<String> = owner_pending_items
                        .iter()
                        .take(2)
                        .map(|(w, _, _)| {
                            let ask = w
                                .owner
                                .as_ref()
                                .map(|o| o.ask.trim())
                                .filter(|s| !s.is_empty())
                                .unwrap_or(w.title.as_str());
                            let clean_ask = ask.replace(['\n', '\r'], " ");
                            format!(
                                "{} [{}] {}",
                                w.id,
                                w.repo_label(),
                                history::clip_chars(clean_ask.trim(), 32)
                            )
                        })
                        .collect();
                    let more = if owner_pending > 2 {
                        format!(" 等 {owner_pending} 项")
                    } else {
                        String::new()
                    };
                    println!(
                        "待拍板：{}{more}（全览：delegate work --owner）",
                        preview.join("；")
                    );
                }
            }
            for (run, st, _) in &entries {
                premerge::collect_stale_repo(run, st, &mut stale_repos);
            }
            premerge::wake_repos(&stale_repos);
            disk::maybe_spawn_auto_prune();
            Ok(0)
        }
        "history" => history::history_command(rest),
        "show" => history::show_command(rest),
        "board" => board::command(rest),
        "result" => result_command(rest),
        "work" => work::command(rest),
        "fill" => fill::command(rest),
        "quota-shadow" => agy_accounts::quota_shadow_command(rest),
        "agy" => agy_accounts::command(rest),
        "completion" => completion::command(rest),
        "usage" => usage::command(rest),
        "lines" => lines::command(rest),
        "escapes" => escapes::command(rest),
        "speed" => speed::command(rest),
        "step" => step_gate::step_command(rest),
        "steps" => step_gate::steps_command(rest),
        "gate" => step_gate::gate_command(rest),
        "eta" => eta::command(rest),
        "hook" => hook::command(rest),
        "hosts" => hosts::hosts_command(rest),
        "install-hooks" => hosts::install_hooks_command(rest),
        "events" => events::command(rest),
        "queue" => dag_queue::command(rest),
        "sign" => review::sign_command(rest),
        "card" => card::card_command(rest),
        "merge" => merge::command(rest),
        "radar" => radar::command(rest),
        "diff" => diff(rest),
        "files" => files_command(rest),
        "patch" => patch(rest),
        "apply" => apply(rest),
        "land" => land(rest),
        "mark-applied" => mark_applied_command(rest),
        "adopt" => adopt_command(rest),
        "lane" => lane::lane_command(rest),
        "busy" => {
            if rest.len() != 1 {
                return Err("busy requires one resource name".into());
            }
            Ok(resources::busy(&rest[0]))
        }
        "stop" => stop(rest),
        "clean" => clean(rest),
        "disk" => disk::command(rest),
        "colab" => colab::command(rest),
        "table" => tables::command(rest),
        "tiers" => tiers(rest),
        "fit" => fit::command(rest),
        "handoff" => handoff::command(rest),
        "note" => notes::command(rest),
        "probe" => probe::command(rest),
        "protocol" => {
            if let Some(arg) = rest.first() {
                return Err(unrecognized_arg(arg, &[], "protocol"));
            }
            println!("{}", crate::agents::protocol());
            Ok(0)
        }
        _ => Err(format!("invalid choice: {command}")),
    }
}
fn tiers_hints(config: &Value, listed: &[models::PiModel]) -> Res<Vec<String>> {
    let active_alias = |tier: &str| -> Option<String> {
        if models::tier_rules(config, tier).is_empty() {
            return None;
        }
        let pick = models::pick(config, tier, None, listed, agents::local_clock(), &|_| 0).ok()?;
        Some(models::selected_alias(&pick.name, config).to_string())
    };
    let mut hints = Vec::new();
    if let Some(warn) = crate::agy::agent_cost_warning(&config["agy"]) {
        hints.push(warn);
    }
    let Some(write) = active_alias("write") else {
        return Ok(hints);
    };
    let wc = models::model_cost(&write, config);
    if let Some(review) = active_alias("review") {
        let rc = models::model_cost(&review, config);
        if let (Some(rc), Some(wc)) = (rc, wc) {
            if models::cost_rank(rc).zip(models::cost_rank(wc)).is_some_and(|(r, w)| r > w) {
                hints.push(format!(
                    "提示：审查档 {review}（价位 {rc}）比写入档 {write}（价位 {wc}）贵；审查一般用便宜一档的模型就够，漏检靠 Fixes-Run 统计盯（见 references/model-routing.md「换模型」）。"
                ));
            }
        }
    }
    if !fit::has_record("build", &write, config)? {
        hints.push(format!(
            "提示：写入档 {write} 还没有 build 类适配卡记录；先拿一份规格同题对比再长期用（delegate fit）。"
        ));
    }
    if let Some(scout) = active_alias("scout") {
        let sc = models::model_cost(&scout, config);
        if let (Some(sc), Some(wc)) = (sc, wc) {
            if models::cost_rank(sc).zip(models::cost_rank(wc)).is_some_and(|(s, w)| s > w) {
                hints.push(format!(
                    "提示：探路档 {scout}（价位 {sc}）比写入档 {write}（价位 {wc}）贵；探路只读不写，一般用中价模型加中等思考。"
                ));
            }
        }
    }
    Ok(hints)
}

/// Show the model tiers, or write them to the user config.
fn tiers(args: &[String]) -> Res<i32> {
    let path = config::user_path();
    let mut user = config::read_file(&path)?.unwrap_or_else(|| json!({}));
    let mut changed = false;
    let mut want_json = output::json_enabled();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--json" {
            want_json = true;
            i += 1;
            continue;
        }
        let (key, inline) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(k, v)| (k, Some(v.to_string())));
        let name = key
            .strip_prefix("--")
            .filter(|n| models::TIERS.contains(n) || ["alias", "thinking"].contains(n))
            .ok_or_else(|| {
                unrecognized_arg(
                    &args[i],
                    &[
                        "--scout",
                        "--review",
                        "--write",
                        "--alias",
                        "--thinking",
                        "--json",
                    ],
                    "tiers",
                )
            })?;
        let value = match inline {
            Some(v) => v,
            None => {
                i += 1;
                args.get(i)
                    .cloned()
                    .ok_or_else(|| format!("{key}: expected one argument"))?
            }
        };
        match name {
            "alias" => {
                let (alias, id) = value
                    .split_once('=')
                    .ok_or("--alias expects name=provider/id")?;
                if !user["models"].is_object() {
                    user["models"] = json!({});
                }
                user["models"][alias] = json!(id);
            }
            "thinking" => {
                models::validate_thinking(&value)?;
                user["thinking"] = json!(value);
            }
            tier => {
                models::validate_model(&value)?;
                if !user["tiers"].is_object() {
                    user["tiers"] = json!({});
                }
                user["tiers"][tier] = json!(value);
            }
        }
        changed = true;
        i += 1;
    }
    let listed = agents::pi_models();
    if changed {
        config::validate(&user, &path, false)?;
        // Validate before the atomic write, including every alias and inactive rule.
        if let Some(aliases) = user["models"].as_object() {
            for id in aliases.values().filter_map(models::alias_model) {
                models::resolve_model(id, &user, &listed)?;
            }
        }
        for tier in models::TIERS {
            match &user["tiers"][tier] {
                Value::String(_) => {
                    models::candidate(&user["tiers"][tier], &user, None, &listed)?;
                }
                Value::Array(rules) => {
                    for rule in rules {
                        models::candidate(rule, &user, None, &listed)?;
                    }
                }
                _ => {}
            }
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        atomic_write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&user).unwrap()),
        )?;
    }
    let top = git_top(&env::current_dir().unwrap_or_default());
    let config = config::load(top.as_deref())?;
    let mut missing = false;
    let mut tier_lines = Vec::new();
    let mut tiers_json = serde_json::Map::new();
    for tier in models::TIERS {
        let rules = models::tier_rules(&config.value, tier);
        if rules.is_empty() {
            tier_lines.push(format!("{tier}: (not set)"));
            tiers_json.insert(tier.into(), json!([]));
            missing = true;
            continue;
        }
        let mut descriptions = Vec::new();
        let mut rule_items = Vec::new();
        for rule in rules {
            let pick = models::candidate(&rule, &config.value, None, &listed)?;
            let conditions = agents::describe_tier(&json!([rule.clone()])).unwrap_or_default();
            descriptions.push(format!(
                "{} → {} (thinking {}; {})",
                pick.name,
                pick.model,
                pick.thinking.as_deref().unwrap_or("Pi default"),
                conditions
            ));
            rule_items.push(json!({
                "name": pick.name,
                "model": pick.model,
                "thinking": pick.thinking,
                "conditions": conditions,
            }));
        }
        tier_lines.push(format!("{tier}: {}", descriptions.join(", ")));
        tiers_json.insert(tier.into(), Value::Array(rule_items));
    }
    let mut alias_lines = Vec::new();
    let mut aliases_json = serde_json::Map::new();
    if let Some(aliases) = config.value["models"].as_object() {
        for (name, spec) in aliases {
            let id = crate::models::alias_model(spec).unwrap_or("");
            let cost = crate::models::alias_cost(spec);
            let cost_display = cost.unwrap_or("—");
            if let Some(model) = listed.iter().find(|m| m.name == id) {
                alias_lines.push(format!(
                    "  {name} → {id} | {cost_display} | {} | {} | {}",
                    model.context, model.images, model.thinking
                ));
                aliases_json.insert(
                    name.clone(),
                    json!({
                        "model": id,
                        "cost": cost,
                        "context": model.context,
                        "images": model.images,
                        "thinking": model.thinking,
                    }),
                );
            } else {
                alias_lines.push(format!(
                    "  {name} → {id} | {cost_display} | unknown | unknown | unknown"
                ));
                aliases_json.insert(
                    name.clone(),
                    json!({
                        "model": id,
                        "cost": cost,
                        "context": Value::Null,
                        "images": Value::Null,
                        "thinking": Value::Null,
                    }),
                );
            }
        }
    }
    let unregistered = models::unregistered_count(&config.value, &listed);
    let hints = tiers_hints(&config.value, &listed)?;
    if want_json {
        println!(
            "{}",
            json!({
                "tiers": Value::Object(tiers_json),
                "aliases": Value::Object(aliases_json),
                "config": path.display().to_string(),
                "unregistered": unregistered,
                "hints": hints,
            })
        );
        if missing {
            eprintln!("{}", agents::tiers_guide(&config.value));
            return Ok(1);
        }
        return Ok(0);
    }
    for line in &tier_lines {
        println!("{line}");
    }
    println!("aliases: name → model | cost | context | images | thinking");
    for line in &alias_lines {
        println!("{line}");
    }
    if missing {
        println!("Pi 里还有 {unregistered} 个模型未登记");
        for hint in &hints {
            println!("{hint}");
        }
        eprintln!("{}", agents::tiers_guide(&config.value));
        return Ok(1);
    }
    println!("config: {}", path.display());
    println!("Pi 里还有 {unregistered} 个模型未登记");
    for hint in &hints {
        println!("{hint}");
    }
    Ok(0)
}

fn result_command(rest: &[String]) -> Res<i32> {
    let (pos, flags, kv) = parse_simple(
        "result",
        rest,
        &["--path", "--no-mark", "--all", "--rounds", "--json"],
        &["--round"],
    )?;
    if pos.len() > 1 {
        return Err("result takes one run".into());
    }
    let want_path = has(&flags, "--path");
    let no_mark = has(&flags, "--no-mark");
    let show_all = has(&flags, "--all");
    let list_rounds = has(&flags, "--rounds");
    let want_json = has(&flags, "--json") || output::json_enabled();
    let want_round_raw = value(&kv, "--round");

    let mode_count = usize::from(want_round_raw.is_some())
        + usize::from(show_all)
        + usize::from(list_rounds);
    if mode_count > 1 {
        return Err("result: --round, --all, and --rounds are mutually exclusive".into());
    }
    if want_path && want_json {
        return Err("result: --path and --json cannot be used together".into());
    }
    let want_round = match want_round_raw {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n >= 1 => Some(n),
            _ => {
                return Err(format!(
                    "result: invalid --round value {raw:?} (expected a positive 1-based integer)"
                ))
            }
        },
        None => None,
    };

    let run = runs::resolve_head(pos.first().map(String::as_str).unwrap_or("last"))?;
    let run_meta = json(run.join("meta.json"));
    let run_id = notes::run_id(&run, &run_meta);
    let rounds = runs::collect_result_rounds(&run, true);
    let result = run.join("result.md");

    if want_round.is_some() || show_all || list_rounds {
        if rounds.is_empty() {
            eprintln!(
                "delegate: no result for {} (state: {})",
                run_id,
                runs::state(&run)
            );
            return Ok(1);
        }
    } else if !result.exists() {
        eprintln!(
            "delegate: no result for {} (state: {})",
            run_id,
            runs::state(&run)
        );
        return Ok(1);
    }

    if let Some(k) = want_round {
        if k > rounds.len() {
            return Err(format!(
                "result: round {k} out of range for {run_id} (available: 1..={}; use --rounds to list or --all to print all)",
                rounds.len()
            ));
        }
    }

    if !want_json {
        if let Some(archive) = archive::status(&run) {
            eprintln!("archive: {}", s(&archive, "path"));
        }
        if want_round.is_none() && !show_all && !list_rounds && rounds.len() > 1 {
            eprintln!(
                "rounds: 共 {} 轮（当前最新；单轮 delegate result {run_id} --round <1..={}>，全部 --all，索引 --rounds）",
                rounds.len(),
                rounds.len()
            );
        }
    }

    let rounds_index_json = || -> Vec<Value> {
        rounds.iter().map(runs::ResultRound::to_json).collect()
    };
    let multi_run = rounds
        .iter()
        .map(|r| r.run_id.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        > 1;
    let round_label = |r: &runs::ResultRound| -> String {
        let mut parts = Vec::new();
        if multi_run && !r.run_id.is_empty() {
            parts.push(r.run_id.clone());
        }
        parts.push(r.kind_zh().to_string());
        if r.current {
            format!("{}，当前", parts.join(" · "))
        } else {
            parts.join(" · ")
        }
    };

    let mut should_mark_read = false;
    let mut wrote_full_current = false;

    if list_rounds {
        if want_json {
            let doc = json!({
                "run": run_id,
                "totalRounds": rounds.len(),
                "rounds": rounds_index_json(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
            );
        } else if want_path {
            for r in &rounds {
                println!("{}", r.path.display());
            }
        } else {
            println!("共 {} 轮（{run_id}）：", rounds.len());
            for r in &rounds {
                println!(
                    "  {}. [{}] {}（共 {} 行 / {} 字）",
                    r.round,
                    round_label(r),
                    r.path.display(),
                    r.total_lines,
                    r.total_chars
                );
            }
            println!(
                "查看单轮：delegate result {run_id} --round <1..={}> · 全部：delegate result {run_id} --all",
                rounds.len()
            );
        }
    } else if show_all {
        if want_json {
            let items: Vec<Value> = rounds
                .iter()
                .map(|r| r.to_json_with_text(&read(&r.path)))
                .collect();
            let doc = json!({
                "run": run_id,
                "totalRounds": rounds.len(),
                "rounds": items,
            });
            let text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
            let mut out = io::stdout().lock();
            if out
                .write_all(format!("{text}\n").as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
            {
                wrote_full_current = true;
            }
        } else if want_path {
            for r in &rounds {
                println!("{}", r.path.display());
            }
        } else {
            let mut buf = String::new();
            let total = rounds.len();
            for (i, r) in rounds.iter().enumerate() {
                if i > 0 {
                    buf.push('\n');
                }
                buf.push_str(&format!(
                    "===== round {}/{total} ({} · {}) =====\n",
                    r.round,
                    round_label(r),
                    r.path.display()
                ));
                let body = read(&r.path);
                buf.push_str(body.trim_end_matches('\n'));
                buf.push('\n');
            }
            let mut out = io::stdout().lock();
            if out
                .write_all(buf.as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
            {
                wrote_full_current = true;
            }
        }
        should_mark_read = !no_mark;
    } else if let Some(k) = want_round {
        let entry = &rounds[k - 1];
        if want_json {
            let body = read(&entry.path);
            let doc = json!({
                "run": run_id,
                "totalRounds": rounds.len(),
                "selectedRound": k,
                "round": entry.to_json_with_text(&body),
                "text": body,
                "rounds": rounds_index_json(),
            });
            let text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
            let mut out = io::stdout().lock();
            if out
                .write_all(format!("{text}\n").as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
                && entry.current
            {
                wrote_full_current = true;
            }
        } else if want_path {
            println!("{}", entry.path.display());
        } else {
            let mut out = io::stdout().lock();
            if out
                .write_all(read(&entry.path).as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
                && entry.current
            {
                wrote_full_current = true;
            }
        }
        should_mark_read = !no_mark && entry.current;
    } else {
        if want_json {
            let body = read(&result);
            let doc = json!({
                "run": run_id,
                "totalRounds": rounds.len().max(1),
                "selectedRound": rounds.len().max(1),
                "path": result.to_string_lossy(),
                "totalLines": body.lines().count(),
                "totalChars": body.chars().count(),
                "text": body,
                "rounds": rounds_index_json(),
            });
            let text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
            let mut out = io::stdout().lock();
            if out
                .write_all(format!("{text}\n").as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
            {
                wrote_full_current = true;
            }
        } else if want_path {
            println!("{}", result.display());
        } else {
            let mut out = io::stdout().lock();
            // 全文确实写出后才解除保留，写入失败时 clean 仍会保留它。
            if out
                .write_all(read(&result).as_bytes())
                .and_then(|()| out.flush())
                .is_ok()
            {
                wrote_full_current = true;
            }
        }
        should_mark_read = !no_mark;
    }

    if should_mark_read {
        let is_active = runs::active(&runs::state(&run));
        if wrote_full_current {
            fs::remove_file(run.join(".truncated")).ok();
            if !is_active {
                touch(run.join(".delivered"));
                mark_result_read(&run);
            }
        } else if want_path && !is_active && !run.join(".truncated").exists() {
            touch(run.join(".delivered"));
            mark_result_read(&run);
        } else if !is_active {
            touch(run.join(".delivered"));
            index::upsert_run(&run);
        }
        if !is_active {
            board::refresh_for_run(&run);
            events::mark_run_read(&events::run_id_for(&run, &run_meta));
            work::on_run_result_read(&run, &run_meta);
        }
    }
    Ok(0)
}

fn is_status_queued_run(
    status: &Value,
    st: &str,
    is_applied: bool,
    is_cleaned: bool,
    is_replied: bool,
    is_work_closed: bool,
) -> bool {
    pulse::is_run_queued_state(status)
        && !(st == "blocked_mainline"
            && (is_applied || is_cleaned || is_replied || is_work_closed))
}

fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let result = main_inner(&args);
    if result.is_ok()
        && args
            .first()
            .is_some_and(|command| matches!(command.as_str(), "status" | "list" | "wait"))
    {
        let wait_since_mode = args.first().is_some_and(|c| c == "wait")
            && args.iter().any(|a| a == "--since" || a.starts_with("--since="));
        if !wait_since_mode {
            output::disk_warnings();
            if args.first().is_some_and(|command| command == "wait") {
                wait_remaining_hint(&args);
            }
        }
    }
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("delegate: {e}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod check_in_tests {
    use super::*;

    #[test]
    fn default_check_in_enabled_for_claude_and_antigravity_sessions() {
        assert_eq!(default_check_in_with(|_| None), None);
        assert_eq!(
            default_check_in_with(|k| (k == "CLAUDE_CODE_SESSION_ID").then(|| "c-1".into())),
            Some(3000.0)
        );
        assert_eq!(
            default_check_in_with(|k| (k == "ANTIGRAVITY_CONVERSATION_ID").then(|| "a-1".into())),
            Some(3000.0)
        );
        assert_eq!(
            default_check_in_with(|k| (k == "ANTIGRAVITY_CONVERSATION_ID").then(|| "   ".into())),
            None
        );
    }

    #[test]
    fn status_queued_filter_excludes_applied_cleaned_or_replied_blocked_mainline() {
        let bm_live = json!({"run": "r-1", "state": "blocked_mainline", "mode": "write"});
        let bm_applied = json!({"run": "r-2", "state": "blocked_mainline", "mode": "write", "applied": true});
        let bm_cleaned = json!({"run": "r-3", "state": "blocked_mainline", "mode": "write", "cleaned": true});

        // Unapplied, uncleaned blocked_mainline stays queued in `delegate status`.
        assert!(is_status_queued_run(&bm_live, "blocked_mainline", false, false, false, false));

        // Applied via status JSON or idx_meta appliedAt leaves queued/active table.
        assert!(!is_status_queued_run(&bm_applied, "blocked_mainline", true, false, false, false));
        assert!(!is_status_queued_run(&bm_live, "blocked_mainline", true, false, false, false));

        // Cleaned, replied/superseded, or work-closed leaves queued/active table.
        assert!(!is_status_queued_run(&bm_cleaned, "blocked_mainline", false, true, false, false));
        assert!(!is_status_queued_run(&bm_live, "blocked_mainline", false, false, true, false));
        assert!(!is_status_queued_run(&bm_live, "blocked_mainline", false, false, false, true));
    }
}
