//! Append-only follow-up mailbox for active runs, with race-safe turn-boundary delivery
//! and post-settle fallback (`pending-reply.json` + `_reply-pending` worker).
//!
//! Locking discipline:
//! - Every mutating operation (`enqueue`, `take_or_close_in_run`, `close_in_run`,
//!   `revert_to_fallback`, `cancel`, `deliver`) synchronizes on `<run>/reply.lock`
//!   (`LockKind::ReplyMailbox`).
//! - Read-only paths (`status`, `summary_json`, `append_delivered_rounds`) read
//!   atomically-renamed JSON files without taking any lock.
use crate::common::*;
use crate::{launch, runs};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const APPEND_HEADER: &str =
    "追加问题（主控在你作答期间补充）：把它并进你的完整答复，最终答复要覆盖原任务和全部追加";

pub const NOW_MERGED_HEADER: &str =
    "主控打断了上一轮并合并以下指令（按原顺序，请一起处理）：";

pub const SCOUTING_APPEND_HEADER: &str =
    "## 主控在侦察期间的追加说明\n以下为主控在侦察阶段补充的说明（与上文任务说明冲突时以追加说明为准，请一并落实）：";

pub const SCOUTING_HUMAN_NOTICE: &str = "侦察中，追加内容会在写手开工时一并交给它。";

#[derive(Clone, Debug, Default)]
pub struct CancelOutcome {
    pub cancelled: usize,
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum TakeForNow {
    Active(Vec<AppendItem>),
    AlreadyFinished,
}

const APPENDS_FILE: &str = "appends.json";
const PENDING_FILE: &str = "pending-reply.json";
const LOCK_FILE: &str = "reply.lock";

pub const PI_RPC_STEER_MARKER: &str = ".pi-rpc-steer";

#[derive(Clone, Debug)]
pub struct AppendItem {
    pub seq: u64,
    pub message: String,
    pub git_ignored_note: Option<String>,
    pub images: Vec<Value>,
    pub args: Vec<String>,
    pub cwd: String,
    pub queued_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnqueueMode {
    Scouting,
    InRun,
    InRunSteer,
    FallbackClosing,
    FallbackOptions,
}

#[derive(Clone, Debug)]
pub struct EnqueueOutcome {
    pub run: PathBuf,
    pub name: String,
    pub seq: u64,
    pub mode: EnqueueMode,
}

impl EnqueueOutcome {
    pub fn mode_str(&self) -> &'static str {
        match self.mode {
            EnqueueMode::Scouting => "scouting",
            EnqueueMode::InRun => "in_run",
            EnqueueMode::InRunSteer => "steer",
            EnqueueMode::FallbackClosing | EnqueueMode::FallbackOptions => "fallback",
        }
    }

    pub fn human_line(&self) -> String {
        match self.mode {
            EnqueueMode::Scouting => format!(
                "已追加到 {}：{SCOUTING_HUMAN_NOTICE}（第 {} 条追加）",
                self.name, self.seq
            ),
            EnqueueMode::InRun => format!(
                "已追加到 {}：当前轮结束后在同一会话接着答（第 {} 条追加）",
                self.name, self.seq
            ),
            EnqueueMode::InRunSteer => format!(
                "已追加到 {}：当前工具调用结束后通过 steer 注入同一会话（第 {} 条追加）",
                self.name, self.seq
            ),
            EnqueueMode::FallbackClosing => format!(
                "已追加到 {}：当前轮已在收尾，已退回结束后同会话开新 round（第 {} 条追加）",
                self.name, self.seq
            ),
            EnqueueMode::FallbackOptions => format!(
                "已追加到 {}：指定了新会话或模型变更，已退回结束后开新 round（第 {} 条追加）",
                self.name, self.seq
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub enum TakeInRun {
    Messages(Vec<AppendItem>),
    Closed,
}

/// Lock-free read of the post-settle fallback file (`pending-reply.json`), if present.
/// Used by `gc`, `clean`, `apply`, and `runs::status` to protect runs that still have
/// an undelivered post-settle follow-up round.
pub fn status(run: &Path) -> Option<Value> {
    let value = json(run.join(PENDING_FILE));
    value.is_object().then_some(value)
}

fn load_mailbox(run: &Path) -> Value {
    let value = json(run.join(APPENDS_FILE));
    if value.is_object() && value["items"].is_array() {
        value
    } else {
        json!({
            "closed": false,
            "closedAt": Value::Null,
            "nextSeq": 1,
            "items": [],
        })
    }
}

fn item_from_value(v: &Value) -> AppendItem {
    let git_ignored_note = s(v, "gitIgnoredNote");
    AppendItem {
        seq: v["seq"].as_u64().unwrap_or(0),
        message: s(v, "message").to_string(),
        git_ignored_note: (!git_ignored_note.is_empty()).then(|| git_ignored_note.to_string()),
        images: v["images"].as_array().cloned().unwrap_or_default(),
        args: strings(&v["args"]),
        cwd: s(v, "cwd").to_string(),
        queued_at: s(v, "queuedAt").to_string(),
    }
}

/// Merge and deduplicate `git_ignored_note` lines across a batch of appended messages,
/// preserving mention order into a single factual footer line.
pub fn merge_git_ignored_notes(items: &[AppendItem]) -> Option<String> {
    let prefix = crate::brief_check::GIT_IGNORED_PATHS_NOTE_PREFIX;
    let mut seen_paths = HashSet::new();
    let mut paths = Vec::new();
    let mut seen_other = HashSet::new();
    let mut other = Vec::new();
    for item in items {
        let Some(note) = item.git_ignored_note.as_deref() else {
            continue;
        };
        let trimmed = note.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            for p in rest.split('、').map(str::trim).filter(|p| !p.is_empty()) {
                if seen_paths.insert(p.to_string()) {
                    paths.push(p.to_string());
                }
            }
        } else if seen_other.insert(trimmed.to_string()) {
            other.push(trimmed.to_string());
        }
    }
    let mut lines = Vec::new();
    if !paths.is_empty() {
        lines.push(format!("{prefix}{}", paths.join("、")));
    }
    lines.extend(other);
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn format_merged_followup_body(items: &[AppendItem]) -> String {
    let mut text = String::from(APPEND_HEADER);
    text.push_str("\n\n");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            text.push_str("\n\n");
        }
        let body = item.message.trim_end();
        text.push_str(&format!("{}. {body}", item.seq));
    }
    text
}

/// Format one or more appended messages into the single merged prompt sent at a turn boundary
/// (or via `steer`), appending a deduplicated git-ignored paths footer when present.
pub fn format_merged_followup(items: &[AppendItem]) -> String {
    let mut text = format_merged_followup_body(items);
    if let Some(note) = merge_git_ignored_notes(items) {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    text
}

/// Merge undelivered appends (in their original sequence order) with the urgent `--now` message
/// into a single follow-up prompt. When no undelivered appends exist, returns `current` as-is.
pub fn format_now_merged_prompt(undelivered: &[AppendItem], current: &str) -> String {
    if undelivered.is_empty() {
        return current.to_string();
    }
    let mut text = String::from(NOW_MERGED_HEADER);
    text.push_str("\n\n");
    for (idx, item) in undelivered.iter().enumerate() {
        if idx > 0 {
            text.push_str("\n\n");
        }
        let n = idx + 1;
        text.push_str(&format!("{n}. {}", item.message.trim_end()));
    }
    let last_n = undelivered.len() + 1;
    text.push_str(&format!("\n\n{last_n}. {}", current.trim_end()));
    text
}

/// Format one or more appends queued during the two-step scouting phase into the section
/// injected into the writer's first-round `prompt.md`, preserving order and deduplicating
/// any git-ignored path footnotes.
pub fn format_scouting_appends(items: &[AppendItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut text = String::from(SCOUTING_APPEND_HEADER);
    text.push_str("\n\n");
    if items.len() == 1 {
        text.push_str(items[0].message.trim_end());
    } else {
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                text.push_str("\n\n");
            }
            let n = idx + 1;
            text.push_str(&format!("{n}. {}", item.message.trim_end()));
        }
    }
    if let Some(note) = merge_git_ignored_notes(items) {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    text
}

/// Collect unique image attachments across a batch of appended messages, preserving order.
pub fn merged_images(items: &[AppendItem]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        for img in &item.images {
            if let Some(p) = img.as_str() {
                if !p.is_empty() && seen.insert(p.to_string()) {
                    out.push(json!(p));
                }
            }
        }
    }
    out
}

fn run_display_name(run: &Path) -> String {
    let meta = json(run.join("meta.json"));
    let name = s(&meta, "name");
    if !name.is_empty() {
        name.to_string()
    } else {
        run.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

fn format_fallback_message(items: &[AppendItem]) -> String {
    if items.len() == 1 {
        return items[0].message.clone();
    }
    format_merged_followup_body(items)
}

fn write_fallback_file_and_spawn(
    run: &Path,
    mailbox: &Value,
    had_active_pending: bool,
) -> Res<()> {
    let pending_items: Vec<AppendItem> = mailbox["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|it| {
            s(it, "delivery") == "fallback"
                && it["deliveredAt"].is_null()
                && it["cancelledAt"].is_null()
        })
        .map(item_from_value)
        .collect();
    if pending_items.is_empty() {
        return Ok(());
    }
    let last = pending_items.last().unwrap();
    let first = pending_items.first().unwrap();
    let merged_msg = format_fallback_message(&pending_items);
    let merged_imgs = merged_images(&pending_items);
    let all_args: Vec<Vec<String>> = pending_items
        .iter()
        .filter(|it| !it.args.is_empty())
        .map(|it| it.args.clone())
        .collect();
    let messages_json: Vec<Value> = pending_items
        .iter()
        .map(|it| {
            json!({
                "seq": it.seq,
                "message": it.message,
                "queuedAt": it.queued_at,
            })
        })
        .collect();
    let saved = json!({
        "args": last.args,
        "allArgs": all_args,
        "images": merged_imgs,
        "message": merged_msg,
        "messages": messages_json,
        "count": pending_items.len(),
        "queuedAt": first.queued_at,
        "cwd": last.cwd,
    });
    write_json(run.join(PENDING_FILE), &saved)?;
    if !had_active_pending {
        let mut command = Command::new(script());
        command
            .arg("_reply-pending")
            .arg(run)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        group(&mut command);
        if let Err(error) = command.spawn() {
            let _ = fs::remove_file(run.join(PENDING_FILE));
            return Err(error.to_string());
        }
    }
    Ok(())
}

/// Enqueue a follow-up message onto an active run.
///
/// Returns `Ok(None)` when the target run is no longer active so the caller falls through
/// to normal `launch::reply`. Otherwise appends to `<run>/appends.json` under `reply.lock`,
/// queuing into writer round 1 during scouting, choosing in-run turn-boundary delivery when
/// the channel is open and session/model options are unchanged, or falling back to post-settle
/// `pending-reply.json` + `_reply-pending`.
pub fn enqueue(args: &[String], o: &mut launch::Options) -> Res<Option<EnqueueOutcome>> {
    enqueue_inner(args, o, false)
}

/// Atomically enqueue a follow-up message ONLY if the target run is still actively in its
/// read-only scouting phase (`.scouting` present under `reply.lock`). Used by `reply --now`
/// so scouting runs are never interrupted and their appends flow into writer round 1.
pub fn enqueue_if_scouting(
    args: &[String],
    o: &mut launch::Options,
) -> Res<Option<EnqueueOutcome>> {
    enqueue_inner(args, o, true)
}

fn enqueue_inner(
    args: &[String],
    o: &mut launch::Options,
    scouting_only: bool,
) -> Res<Option<EnqueueOutcome>> {
    let run = runs::resolve_head(o.run.as_deref().unwrap_or("last"))?;
    if !runs::active(&runs::state(&run)) {
        return Ok(None);
    }
    if scouting_only && !run.join(".scouting").exists() {
        return Ok(None);
    }
    if o.wait && !scouting_only {
        return Err(
            "cannot combine --wait when appending to an active run; collect the reply later".into(),
        );
    }
    // Snapshot stdin/files now before taking the lock (and preserve in `o` in case the run
    // finishes before we acquire the lock and we fall through to normal `launch::reply`).
    let prompt = launch::read_prompt(o)?;
    o.prompt = Some(prompt.clone());
    o.prompt_file = None;
    o.words.clear();
    let meta = json(run.join("meta.json"));
    if !o.no_brief_check && !o.brief_checked {
        let check_root = [
            s(&meta["worktree"], "source"),
            s(&meta, "top"),
            s(&meta, "workdir"),
        ]
        .into_iter()
        .find(|p| !p.is_empty() && Path::new(p).is_dir())
        .map(Path::new);
        if let Some(root) = check_root {
            let enabled = crate::config::load(Some(root))
                .map(|cfg| crate::config::brief_check_enabled(&cfg.value))
                .unwrap_or(true);
            if enabled {
                crate::brief_check::run_and_report(&prompt, root);
            }
            o.brief_checked = true;
        }
    }
    let git_ignored_note = if meta["worktree"].is_object() {
        let source_root = {
            let root = s(&meta, "sourceBuildRoot");
            if root.is_empty() {
                s(&meta["worktree"], "source")
            } else {
                root
            }
        };
        if !source_root.is_empty() {
            let wt_path = s(&meta["worktree"], "path");
            let worktree_root = (!wt_path.is_empty()).then(|| Path::new(wt_path));
            crate::brief_check::format_git_ignored_paths_note(
                &prompt,
                Path::new(source_root),
                worktree_root,
            )
        } else {
            None
        }
    } else {
        None
    };

    let cwd = std::env::current_dir()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let images: Vec<Value> = o.images.iter().map(|p| json!(p)).collect();
    let pi_rpc_steer = run.join(PI_RPC_STEER_MARKER).is_file();
    let force_fallback_scouting =
        o.model.is_some() || o.tier.is_some() || o.thinking_cli.is_some() || o.no_remote;
    let force_fallback =
        o.fresh || force_fallback_scouting || (pi_rpc_steer && !o.images.is_empty());

    let outcome = {
        let _guard = crate::locks::acquire(
            crate::locks::LockKind::ReplyMailbox,
            &run.join(LOCK_FILE),
            true,
        )
        .map_err(|e| e.to_string())?;
        if !runs::active(&runs::state(&run)) {
            return Ok(None);
        }
        let is_scouting = run.join(".scouting").exists();
        if scouting_only && !is_scouting {
            return Ok(None);
        }
        let mut mailbox = load_mailbox(&run);
        let closed = b(&mailbox, "closed");
        let seq = mailbox["nextSeq"].as_u64().unwrap_or(1).max(1);
        mailbox["nextSeq"] = json!(seq + 1);
        let name = run_display_name(&run);

        let use_scouting = is_scouting && !closed && (scouting_only || !force_fallback_scouting);
        let use_fallback = !use_scouting && (closed || force_fallback);
        let delivery = if use_scouting {
            "scouting"
        } else if use_fallback {
            "fallback"
        } else {
            "in_run"
        };
        let item = json!({
            "seq": seq,
            "message": prompt,
            "gitIgnoredNote": git_ignored_note,
            "images": images,
            "args": args,
            "cwd": cwd,
            "queuedAt": iso(),
            "deliveredAt": Value::Null,
            "deliveredRound": Value::Null,
            "delivery": delivery,
            "cancelledAt": Value::Null,
        });
        if let Some(arr) = mailbox["items"].as_array_mut() {
            arr.push(item);
        }
        if let Some(obj) = mailbox.as_object_mut() {
            obj.remove("fallbackError");
        }
        if use_scouting {
            write_json(run.join(APPENDS_FILE), &mailbox)?;
            EnqueueOutcome {
                run: run.clone(),
                name,
                seq,
                mode: EnqueueMode::Scouting,
            }
        } else if use_fallback {
            let existing = status(&run);
            let had_active_pending = existing
                .as_ref()
                .is_some_and(|v| s(v, "error").is_empty());
            write_json(run.join(APPENDS_FILE), &mailbox)?;
            write_fallback_file_and_spawn(&run, &mailbox, had_active_pending)?;
            EnqueueOutcome {
                run: run.clone(),
                name,
                seq,
                mode: if closed {
                    EnqueueMode::FallbackClosing
                } else {
                    EnqueueMode::FallbackOptions
                },
            }
        } else {
            write_json(run.join(APPENDS_FILE), &mailbox)?;
            let is_steer = run.join(PI_RPC_STEER_MARKER).is_file();
            EnqueueOutcome {
                run: run.clone(),
                name,
                seq,
                mode: if is_steer {
                    EnqueueMode::InRunSteer
                } else {
                    EnqueueMode::InRun
                },
            }
        }
    };
    crate::index::upsert_run(&run);
    crate::board::refresh_for_run(&run);
    Ok(Some(outcome))
}

/// Atomically transition out of the scouting phase under `reply.lock`:
/// touches `.waiting` (when `enter_waiting` is true), removes `.scouting`, and drains all
/// undelivered scouting/in-run appends so the supervisor can merge them into writer round 1's
/// `prompt.md` and `meta["images"]`. Keeps `closed = false` so appends arriving after the
/// writer starts still use the normal in-run channel.
pub fn take_scouting_appends(run: &Path, enter_waiting: bool) -> Res<Vec<AppendItem>> {
    let taken = {
        let _guard = crate::locks::acquire(
            crate::locks::LockKind::ReplyMailbox,
            &run.join(LOCK_FILE),
            true,
        )
        .map_err(|e| e.to_string())?;
        if enter_waiting {
            touch(run.join(".waiting"));
        }
        let _ = fs::remove_file(run.join(".scouting"));
        if !run.join(APPENDS_FILE).is_file() {
            return Ok(Vec::new());
        }
        let mut mailbox = load_mailbox(run);
        let now = iso();
        let stopped = run.join(".stopped").exists();
        let mut taken = Vec::new();
        if let Some(arr) = mailbox["items"].as_array_mut() {
            for item in arr.iter_mut() {
                if matches!(s(item, "delivery"), "scouting" | "in_run")
                    && item["deliveredAt"].is_null()
                    && item["cancelledAt"].is_null()
                {
                    if stopped {
                        item["cancelledAt"] = json!(&now);
                    } else {
                        item["delivery"] = json!("scouting");
                        item["deliveredAt"] = json!(&now);
                        item["deliveredRound"] = json!(1);
                        taken.push(item_from_value(item));
                    }
                }
            }
        }
        taken.sort_by_key(|it| it.seq);
        if !taken.is_empty() || stopped {
            write_json(run.join(APPENDS_FILE), &mailbox)?;
        }
        taken
    };
    if !taken.is_empty() {
        crate::index::upsert_run(run);
        crate::board::refresh_for_run(run);
    }
    Ok(taken)
}

/// Drain currently pending `in_run` items for mid-turn Pi RPC `steer` injection without closing
/// the mailbox. Marks taken items with `delivery = "steer"` and `deliveredAt = now`.
pub fn take_pending_in_run_for_steer(run: &Path) -> Res<Vec<AppendItem>> {
    if !run.join(APPENDS_FILE).is_file() {
        return Ok(Vec::new());
    }
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    if b(&mailbox, "closed") || run.join(".stopped").exists() {
        return Ok(Vec::new());
    }
    let now = iso();
    let mut taken = Vec::new();
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            if s(item, "delivery") == "in_run"
                && item["deliveredAt"].is_null()
                && item["cancelledAt"].is_null()
            {
                item["deliveredAt"] = json!(&now);
                item["delivery"] = json!("steer");
                taken.push(item_from_value(item));
            }
        }
    }
    if !taken.is_empty() {
        write_json(run.join(APPENDS_FILE), &mailbox)?;
    }
    Ok(taken)
}

/// If a mid-turn RPC `steer` command was rejected by the agent, restore those items as pending
/// `in_run` (or promote to `fallback` if the in-run channel already closed) so they are delivered
/// at turn end or in a post-settle round without loss.
pub fn revert_steer_to_in_run(run: &Path, items: &[AppendItem]) -> Res<()> {
    let seqs: HashSet<u64> = items.iter().map(|it| it.seq).collect();
    if seqs.is_empty() {
        return Ok(());
    }
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    let closed = b(&mailbox, "closed");
    let stopped = run.join(".stopped").exists();
    let now = iso();
    let mut promoted = false;
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            let seq = item["seq"].as_u64().unwrap_or(0);
            if seqs.contains(&seq) && item["cancelledAt"].is_null() {
                item["deliveredAt"] = Value::Null;
                item["deliveredRound"] = Value::Null;
                if stopped {
                    item["cancelledAt"] = json!(&now);
                } else if closed {
                    item["delivery"] = json!("fallback");
                    promoted = true;
                } else {
                    item["delivery"] = json!("in_run");
                }
            }
        }
    }
    write_json(run.join(APPENDS_FILE), &mailbox)?;
    if promoted {
        let had_active_pending = status(run)
            .as_ref()
            .is_some_and(|v| s(v, "error").is_empty());
        write_fallback_file_and_spawn(run, &mailbox, had_active_pending)?;
    }
    Ok(())
}

/// Promote specific items (e.g. image-bearing appends queued before `.pi-rpc-steer` existed)
/// to post-settle fallback WITHOUT closing the in-run text channel.
pub fn promote_items_to_fallback(run: &Path, items: &[AppendItem]) -> Res<()> {
    let seqs: HashSet<u64> = items.iter().map(|it| it.seq).collect();
    if seqs.is_empty() {
        return Ok(());
    }
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    let stopped = run.join(".stopped").exists();
    let now = iso();
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            let seq = item["seq"].as_u64().unwrap_or(0);
            if seqs.contains(&seq) && item["cancelledAt"].is_null() {
                item["deliveredAt"] = Value::Null;
                item["deliveredRound"] = Value::Null;
                if stopped {
                    item["cancelledAt"] = json!(&now);
                } else {
                    item["delivery"] = json!("fallback");
                }
            }
        }
    }
    write_json(run.join(APPENDS_FILE), &mailbox)?;
    if !stopped {
        let had_active_pending = status(run)
            .as_ref()
            .is_some_and(|v| s(v, "error").is_empty());
        write_fallback_file_and_spawn(run, &mailbox, had_active_pending)?;
    }
    Ok(())
}

/// Atomically re-claim unconsumed `steer` items (confirmed still `queued` by `get_queue` after
/// `agent_settled`) together with any newly arrived `in_run` items for `next_round`.
pub fn take_next_round_with_requeued(
    run: &Path,
    requeued: &[AppendItem],
    next_round: usize,
) -> Res<TakeInRun> {
    let requeued_seqs: HashSet<u64> = requeued.iter().map(|it| it.seq).collect();
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    let now = iso();
    if run.join(".stopped").exists() {
        if let Some(arr) = mailbox["items"].as_array_mut() {
            for item in arr.iter_mut() {
                let seq = item["seq"].as_u64().unwrap_or(0);
                if (item["deliveredAt"].is_null() || requeued_seqs.contains(&seq))
                    && item["cancelledAt"].is_null()
                {
                    item["deliveredAt"] = Value::Null;
                    item["deliveredRound"] = Value::Null;
                    item["cancelledAt"] = json!(&now);
                }
            }
        }
        mailbox["closed"] = json!(true);
        if mailbox["closedAt"].is_null() {
            mailbox["closedAt"] = json!(&now);
        }
        write_json(run.join(APPENDS_FILE), &mailbox)?;
        return Ok(TakeInRun::Closed);
    }
    let mut taken = Vec::new();
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            if !item["cancelledAt"].is_null() {
                continue;
            }
            let seq = item["seq"].as_u64().unwrap_or(0);
            let is_requeued = requeued_seqs.contains(&seq);
            let is_pending_in_run =
                s(item, "delivery") == "in_run" && item["deliveredAt"].is_null();
            if is_requeued || is_pending_in_run {
                item["delivery"] = json!("in_run");
                item["deliveredAt"] = json!(&now);
                item["deliveredRound"] = json!(next_round);
                taken.push(item_from_value(item));
            }
        }
    }
    taken.sort_by_key(|it| it.seq);
    if !taken.is_empty() {
        write_json(run.join(APPENDS_FILE), &mailbox)?;
        return Ok(TakeInRun::Messages(taken));
    }
    mailbox["closed"] = json!(true);
    if mailbox["closedAt"].is_null() {
        mailbox["closedAt"] = json!(&now);
    }
    write_json(run.join(APPENDS_FILE), &mailbox)?;
    Ok(TakeInRun::Closed)
}

/// Called by the supervisor at a turn boundary.
///
/// Atomically under `reply.lock`:
/// - If there are undelivered `in_run` items (and the run was not stopped), marks them
///   delivered for `next_round` and returns `TakeInRun::Messages(items)`.
/// - Otherwise marks `closed = true` and returns `TakeInRun::Closed` so the caller can
///   close stdin / proceed to accept/review while any later arrivals fall back to `_reply-pending`.
pub fn take_or_close_in_run(run: &Path, next_round: usize) -> Res<TakeInRun> {
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    let now = iso();
    if run.join(".stopped").exists() {
        if let Some(arr) = mailbox["items"].as_array_mut() {
            for item in arr.iter_mut() {
                if item["deliveredAt"].is_null() && item["cancelledAt"].is_null() {
                    item["cancelledAt"] = json!(&now);
                }
            }
        }
        mailbox["closed"] = json!(true);
        if mailbox["closedAt"].is_null() {
            mailbox["closedAt"] = json!(&now);
        }
        write_json(run.join(APPENDS_FILE), &mailbox)?;
        return Ok(TakeInRun::Closed);
    }
    let mut taken = Vec::new();
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            if s(item, "delivery") == "in_run"
                && item["deliveredAt"].is_null()
                && item["cancelledAt"].is_null()
            {
                item["deliveredAt"] = json!(&now);
                item["deliveredRound"] = json!(next_round);
                taken.push(item_from_value(item));
            }
        }
    }
    if !taken.is_empty() {
        write_json(run.join(APPENDS_FILE), &mailbox)?;
        return Ok(TakeInRun::Messages(taken));
    }
    mailbox["closed"] = json!(true);
    if mailbox["closedAt"].is_null() {
        mailbox["closedAt"] = json!(&now);
    }
    write_json(run.join(APPENDS_FILE), &mailbox)?;
    Ok(TakeInRun::Closed)
}

/// Return all `in_run` / `steer` appended items that were already delivered to an earlier session
/// of `run`, sorted by `seq` (excluding post-settle `fallback`, `--now`, and `scouting` items
/// which are already embedded in round 1 `prompt.md` or child runs).
/// Used by mid-run account handoff and review prompt assembly so consumed follow-up messages are
/// never lost.
pub fn delivered_in_run_items(run: &Path) -> Vec<AppendItem> {
    let mailbox = load_mailbox(run);
    let mut out: Vec<AppendItem> = mailbox["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            !matches!(s(item, "delivery"), "fallback" | "now" | "scouting")
                && !item["deliveredAt"].is_null()
                && item["cancelledAt"].is_null()
        })
        .map(item_from_value)
        .collect();
    out.sort_by_key(|it| it.seq);
    out
}

/// Atomically exit scouting when the scout returns a question (`will_ask == true`): removes
/// `.scouting` under `reply.lock`, closes the in-run channel, and promotes any undelivered
/// scouting appends to post-settle `fallback` so `_reply-pending` auto-replies and starts the writer.
pub fn close_scouting_channel(run: &Path) -> Res<()> {
    close_in_run_inner(run, true)
}

/// Ensure the in-run append channel is marked closed before entering accept/review/settlement.
/// Any still-undelivered `in_run` / `scouting` items (e.g. if the agent failed or timed out before
/// a turn boundary) are cancelled when `.stopped` is present, or promoted to post-settle fallback
/// so no appended message is ever silently lost.
pub fn close_in_run(run: &Path) -> Res<()> {
    close_in_run_inner(run, false)
}

fn close_in_run_inner(run: &Path, remove_scouting: bool) -> Res<()> {
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    if remove_scouting {
        let _ = fs::remove_file(run.join(".scouting"));
    }
    let mut mailbox = load_mailbox(run);
    let now = iso();
    let stopped = run.join(".stopped").exists();
    let mut promoted = false;
    let mut changed = !b(&mailbox, "closed");
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            if matches!(s(item, "delivery"), "in_run" | "scouting")
                && item["deliveredAt"].is_null()
                && item["cancelledAt"].is_null()
            {
                changed = true;
                if stopped {
                    item["cancelledAt"] = json!(&now);
                } else {
                    item["delivery"] = json!("fallback");
                    promoted = true;
                }
            }
        }
    }
    mailbox["closed"] = json!(true);
    if mailbox["closedAt"].is_null() {
        mailbox["closedAt"] = json!(&now);
    }
    if changed || run.join(APPENDS_FILE).is_file() {
        write_json(run.join(APPENDS_FILE), &mailbox)?;
    }
    if promoted {
        let had_active_pending = status(run)
            .as_ref()
            .is_some_and(|v| s(v, "error").is_empty());
        let _ = write_fallback_file_and_spawn(run, &mailbox, had_active_pending);
    }
    Ok(())
}

/// Revert a batch taken for in-run delivery back to post-settle fallback if injecting into the
/// live process fails (e.g., broken pipe on `agy` stdin or missing Pi session file).
pub fn revert_to_fallback(run: &Path, items: &[AppendItem]) -> Res<()> {
    let seqs: HashSet<u64> = items.iter().map(|it| it.seq).collect();
    if seqs.is_empty() {
        return close_in_run(run);
    }
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let mut mailbox = load_mailbox(run);
    let now = iso();
    let stopped = run.join(".stopped").exists();
    if let Some(arr) = mailbox["items"].as_array_mut() {
        for item in arr.iter_mut() {
            let seq = item["seq"].as_u64().unwrap_or(0);
            if seqs.contains(&seq) {
                if stopped {
                    item["deliveredAt"] = Value::Null;
                    item["deliveredRound"] = Value::Null;
                    item["cancelledAt"] = json!(&now);
                } else {
                    item["deliveredAt"] = Value::Null;
                    item["deliveredRound"] = Value::Null;
                    item["delivery"] = json!("fallback");
                }
            }
        }
    }
    mailbox["closed"] = json!(true);
    if mailbox["closedAt"].is_null() {
        mailbox["closedAt"] = json!(&now);
    }
    write_json(run.join(APPENDS_FILE), &mailbox)?;
    if !stopped {
        let had_active_pending = status(run)
            .as_ref()
            .is_some_and(|v| s(v, "error").is_empty());
        write_fallback_file_and_spawn(run, &mailbox, had_active_pending)?;
    }
    Ok(())
}

/// Extract legacy `pending-reply.json` items into `mailbox["items"]` when `appends.json`
/// does not exist yet so cancelled or `--now`-taken messages always retain their original text
/// at `<run>/appends.json`.
fn import_legacy_pending_items(pending: &Value, mailbox: &mut Value) -> usize {
    let mut imported = 0usize;
    let mut next_seq = mailbox["nextSeq"].as_u64().unwrap_or(1).max(1);
    let cwd = s(pending, "cwd").to_string();
    let images = pending["images"].as_array().cloned().unwrap_or_default();
    let args = pending["args"].clone();
    if let Some(msgs) = pending["messages"].as_array().filter(|a| !a.is_empty()) {
        for m in msgs {
            let msg = s(m, "message");
            if msg.is_empty() {
                continue;
            }
            let seq = m["seq"].as_u64().unwrap_or(next_seq);
            next_seq = next_seq.max(seq + 1);
            let queued_at = {
                let q = s(m, "queuedAt");
                if q.is_empty() { s(pending, "queuedAt") } else { q }
            };
            if let Some(arr) = mailbox["items"].as_array_mut() {
                arr.push(json!({
                    "seq": seq,
                    "message": msg,
                    "gitIgnoredNote": Value::Null,
                    "images": if imported == 0 { images.clone() } else { Vec::new() },
                    "args": args,
                    "cwd": cwd,
                    "queuedAt": queued_at,
                    "deliveredAt": Value::Null,
                    "deliveredRound": Value::Null,
                    "delivery": "fallback",
                    "cancelledAt": Value::Null,
                }));
            }
            imported += 1;
        }
    } else if !s(pending, "message").is_empty() {
        let seq = next_seq;
        next_seq += 1;
        if let Some(arr) = mailbox["items"].as_array_mut() {
            arr.push(json!({
                "seq": seq,
                "message": s(pending, "message"),
                "gitIgnoredNote": Value::Null,
                "images": images,
                "args": args,
                "cwd": cwd,
                "queuedAt": s(pending, "queuedAt"),
                "deliveredAt": Value::Null,
                "deliveredRound": Value::Null,
                "delivery": "fallback",
                "cancelledAt": Value::Null,
            }));
        }
        imported += 1;
    }
    mailbox["nextSeq"] = json!(next_seq);
    imported
}

/// Atomically drain all undelivered appended messages for `delegate reply --now`, close the
/// mailbox, mark `.stopped`, and remove `pending-reply.json` so neither the stopping supervisor
/// nor `_reply-pending` can deliver them concurrently.
pub fn take_undelivered_for_now(run: &Path) -> Res<TakeForNow> {
    let taken = {
        let _guard = crate::locks::acquire(
            crate::locks::LockKind::ReplyMailbox,
            &run.join(LOCK_FILE),
            true,
        )
        .map_err(|e| e.to_string())?;
        if !runs::active(&runs::state(run)) {
            return Ok(TakeForNow::AlreadyFinished);
        }
        touch(run.join(".stopped"));
        let appends_path = run.join(APPENDS_FILE);
        let pending_path = run.join(PENDING_FILE);
        let has_appends = appends_path.is_file();
        let legacy_pending = if !has_appends && pending_path.is_file() {
            let v = json(&pending_path);
            v.is_object().then_some(v)
        } else {
            None
        };
        let _ = fs::remove_file(&pending_path);

        let mut taken = Vec::new();
        if has_appends || legacy_pending.is_some() {
            let mut mailbox = load_mailbox(run);
            if let Some(ref lp) = legacy_pending {
                import_legacy_pending_items(lp, &mut mailbox);
            }
            let now = iso();
            if let Some(arr) = mailbox["items"].as_array_mut() {
                for item in arr.iter_mut() {
                    if item["deliveredAt"].is_null() && item["cancelledAt"].is_null() {
                        taken.push(item_from_value(item));
                        item["delivery"] = json!("now");
                        item["deliveredAt"] = json!(&now);
                    }
                }
            }
            taken.sort_by_key(|it| it.seq);
            mailbox["closed"] = json!(true);
            if mailbox["closedAt"].is_null() {
                mailbox["closedAt"] = json!(&now);
            }
            if let Some(obj) = mailbox.as_object_mut() {
                obj.remove("fallbackError");
            }
            write_json(&appends_path, &mailbox)?;
        }
        taken
    };
    crate::index::upsert_run(run);
    crate::board::refresh_for_run(run);
    Ok(TakeForNow::Active(taken))
}

/// Cancel all undelivered appended messages (both in-run and post-settle fallback).
/// Returns how many undelivered appends were discarded and the path to `<run>/appends.json`
/// retaining their original text.
pub fn cancel(run: &Path) -> Res<CancelOutcome> {
    let outcome = {
        let _guard = crate::locks::acquire(
            crate::locks::LockKind::ReplyMailbox,
            &run.join(LOCK_FILE),
            true,
        )
        .map_err(|e| e.to_string())?;
        touch(run.join(".stopped"));
        let appends_path = run.join(APPENDS_FILE);
        let pending_path = run.join(PENDING_FILE);
        let has_appends = appends_path.is_file();
        let legacy_pending = if !has_appends && pending_path.is_file() {
            let v = json(&pending_path);
            v.is_object().then_some(v)
        } else {
            None
        };
        let _ = fs::remove_file(&pending_path);

        let mut cancelled = 0usize;
        if has_appends || legacy_pending.is_some() {
            let mut mailbox = load_mailbox(run);
            if let Some(ref lp) = legacy_pending {
                import_legacy_pending_items(lp, &mut mailbox);
            }
            let now = iso();
            if let Some(arr) = mailbox["items"].as_array_mut() {
                for item in arr.iter_mut() {
                    if item["deliveredAt"].is_null() && item["cancelledAt"].is_null() {
                        item["cancelledAt"] = json!(&now);
                        cancelled += 1;
                    }
                }
            }
            mailbox["closed"] = json!(true);
            if mailbox["closedAt"].is_null() {
                mailbox["closedAt"] = json!(&now);
            }
            if let Some(obj) = mailbox.as_object_mut() {
                obj.remove("fallbackError");
            }
            write_json(&appends_path, &mailbox)?;
        }
        CancelOutcome {
            cancelled,
            path: (cancelled > 0).then_some(appends_path),
        }
    };
    crate::index::upsert_run(run);
    crate::board::refresh_for_run(run);
    Ok(outcome)
}

/// Lock-free summary for `status`, `card`, `snapshot`, and TUI.
/// Returns `None` when no non-cancelled appends exist and no legacy `pending-reply.json` exists.
pub fn summary_json(run: &Path) -> Option<Value> {
    let mailbox = json(run.join(APPENDS_FILE));
    let pending_file = status(run);
    let mut total: usize = 0;
    let mut delivered: usize = 0;
    let mut pending: usize = 0;
    let mut fallback_pending: usize = 0;
    let mut items_out: Vec<Value> = Vec::new();
    let mut closed = false;
    let mut err_str = String::new();

    if mailbox.is_object() && mailbox["items"].is_array() {
        closed = b(&mailbox, "closed");
        if !s(&mailbox, "fallbackError").is_empty() {
            err_str = s(&mailbox, "fallbackError").to_string();
        }
        for item in mailbox["items"].as_array().into_iter().flatten() {
            if !item["cancelledAt"].is_null() {
                continue;
            }
            total += 1;
            let is_delivered = !item["deliveredAt"].is_null();
            if is_delivered {
                delivered += 1;
            } else {
                pending += 1;
                if s(item, "delivery") == "fallback" {
                    fallback_pending += 1;
                }
            }
            items_out.push(json!({
                "seq": item["seq"],
                "queuedAt": item["queuedAt"],
                "deliveredAt": item["deliveredAt"],
                "deliveredRound": item["deliveredRound"],
                "delivery": item["delivery"],
            }));
        }
    }
    if let Some(pf) = &pending_file {
        let pe = s(pf, "error");
        if !pe.is_empty() {
            err_str = pe.to_string();
        }
        if total == 0 {
            let count = pf["count"].as_u64().unwrap_or(1).max(1) as usize;
            total = count;
            pending = count;
            fallback_pending = count;
        }
    }
    if total == 0 && err_str.is_empty() {
        return None;
    }
    let mut out = json!({
        "total": total,
        "delivered": delivered,
        "pending": pending,
        "fallbackPending": fallback_pending,
        "closed": closed,
    });
    if !items_out.is_empty() {
        out["items"] = json!(items_out);
    }
    if !err_str.is_empty() {
        out["error"] = json!(err_str);
    }
    Some(out)
}

/// Lock-free set of intra-run round numbers produced by in-run append delivery.
pub fn append_delivered_rounds(run: &Path) -> HashSet<usize> {
    let mailbox = json(run.join(APPENDS_FILE));
    let mut rounds = HashSet::new();
    for item in mailbox["items"].as_array().into_iter().flatten() {
        if s(item, "delivery") == "in_run" && item["cancelledAt"].is_null() {
            if let Some(r) = item["deliveredRound"].as_u64() {
                if r >= 2 {
                    rounds.insert(r as usize);
                }
            }
        }
    }
    rounds
}

fn merge_fallback_options(saved: &Value) -> Res<launch::Options> {
    let arg_lists: Vec<Vec<String>> = saved["allArgs"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(strings)
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![strings(&saved["args"])]);
    let mut merged = launch::parse_launch(&arg_lists[0], true, true)?;
    for extra in &arg_lists[1..] {
        let next = launch::parse_launch(extra, true, true)?;
        merged.fresh |= next.fresh;
        merged.no_sync |= next.no_sync;
        merged.sync |= next.sync;
        merged.sync_agent |= next.sync_agent;
        merged.hide_accept |= next.hide_accept;
        merged.review_full |= next.review_full;
        merged.no_brief_check |= next.no_brief_check;
        merged.minor |= next.minor;
        if next.model.is_some() {
            merged.model = next.model;
        }
        if next.tier.is_some() {
            merged.tier = next.tier;
        }
        if next.thinking_cli.is_some() {
            merged.thinking_cli = next.thinking_cli;
        }
        if next.thinking.is_some() {
            merged.thinking = next.thinking;
        }
        if next.overflow.is_some() {
            merged.overflow = next.overflow;
        }
        if next.name.is_some() {
            merged.name = next.name;
        }
        if next.accept_set {
            merged.accept = next.accept;
            merged.accept_set = true;
        }
        if next.accept_timeout.is_some() {
            merged.accept_timeout = next.accept_timeout;
        }
        if next.evidence_set {
            merged.evidence = next.evidence;
            merged.evidence_set = true;
        }
        if next.evidence_timeout.is_some() {
            merged.evidence_timeout = next.evidence_timeout;
        }
        if next.timeout.is_some() {
            merged.timeout = next.timeout;
        }
        if next.max_answer.is_some() {
            merged.max_answer = next.max_answer;
        }
        if next.over_limit.is_some() {
            merged.over_limit = next.over_limit;
        }
        if next.work.is_some() {
            merged.work = next.work;
        }
        for img in next.images {
            if !merged.images.contains(&img) {
                merged.images.push(img);
            }
        }
        for path in next.allow {
            if !merged.allow.contains(&path) {
                merged.allow.push(path);
            }
        }
        for cmd in next.accept_also {
            if !merged.accept_also.contains(&cmd) {
                merged.accept_also.push(cmd);
            }
        }
    }
    for img in strings(&saved["images"]) {
        if !img.is_empty() && !merged.images.contains(&img) {
            merged.images.push(img);
        }
    }
    Ok(merged)
}

/// Return `(parent_account, parent_model, parent_mode)` when `run` is an `agy` run that ended in
/// `failed` due to hard quota exhaustion (e.g. `429 RESOURCE_EXHAUSTED` / `quota reached`).
fn parent_failed_with_agy_quota(run: &Path) -> Option<(String, String, String)> {
    if runs::state(run) != "failed" {
        return None;
    }
    let meta = json(run.join("meta.json"));
    let model = s(&meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(&meta, "agent") == crate::agy::BIN;
    if !is_agy {
        return None;
    }
    let summary = json(run.join("summary.json"));
    let exhausted = crate::agy_accounts::is_quota_exhausted_error(s(&summary, "error"))
        || crate::agy_accounts::is_quota_exhausted_error(s(&summary, "transientError"))
        || crate::agy_accounts::attempt_quota_exhausted_error(
            run,
            n(&summary, "attempts").max(1),
        )
        .is_some();
    if !exhausted {
        return None;
    }
    let acct = {
        let a = s(&meta, "agyAccount");
        if !a.is_empty() {
            a.to_string()
        } else {
            s(&summary, "agyAccount").to_string()
        }
    };
    let mode = s(&meta, "mode").to_string();
    Some((acct, model, mode))
}

/// Detached worker (`_reply-pending <run>`) delivering post-settle fallback messages once the
/// parent run finishes.
pub fn deliver(run: &Path) -> Res<()> {
    loop {
        if status(run).is_none() || run.join(".stopped").exists() {
            return Ok(());
        }
        if !runs::active(&runs::state(run)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _guard = crate::locks::acquire(
        crate::locks::LockKind::ReplyMailbox,
        &run.join(LOCK_FILE),
        true,
    )
    .map_err(|e| e.to_string())?;
    let Some(saved) = status(run) else {
        return Ok(());
    };
    if run.join(".stopped").exists() || runs::state(run) == "stopped" {
        let _ = fs::remove_file(run.join(PENDING_FILE));
        if run.join(APPENDS_FILE).is_file() {
            let mut mailbox = load_mailbox(run);
            let now = iso();
            if let Some(arr) = mailbox["items"].as_array_mut() {
                for item in arr.iter_mut() {
                    if item["deliveredAt"].is_null() && item["cancelledAt"].is_null() {
                        item["cancelledAt"] = json!(&now);
                    }
                }
            }
            let _ = write_json(run.join(APPENDS_FILE), &mailbox);
        }
        return Ok(());
    }
    let mut options = merge_fallback_options(&saved)?;
    options.when_done = false;
    options.now = false;
    options.wait = false;
    options.no_brief_check = true;
    options.run = Some(run.to_string_lossy().into_owned());
    options.prompt_file = None;
    options.prompt = Some(s(&saved, "message").to_string());
    options.words.clear();
    if !options.fresh {
        if let Some((parent_acct, parent_model, parent_mode)) = parent_failed_with_agy_quota(run) {
            if !parent_acct.is_empty() {
                let _ = crate::agy_accounts::mark_slot_quota_exhausted_passive(
                    &parent_acct,
                    &parent_model,
                    epoch() as i64,
                );
            }
            if crate::agy_accounts::is_auto_mode_enabled() {
                options.fresh = true;
                let orig = options.prompt.take().unwrap_or_default();
                let prefix = if parent_mode == "write" {
                    "上一会话因账号额度用尽中断，这是新会话；已有改动在工作区（`git status`、`git diff` 可见）。追问如下："
                } else {
                    "上一会话因账号额度用尽中断，这是新会话。追问如下："
                };
                let wrapped = if orig.trim().is_empty() {
                    prefix.to_string()
                } else {
                    format!("{prefix}\n\n{}", orig.trim())
                };
                options.prompt = Some(wrapped);
            }
        }
    }
    std::env::set_current_dir(s(&saved, "cwd")).map_err(|e| e.to_string())?;
    // Leave a durable diagnostic instead of silently losing a failed launch.
    match launch::reply(options) {
        Ok(child) => {
            let now = iso();
            let mut seqs: Vec<u64> = Vec::new();
            if run.join(APPENDS_FILE).is_file() {
                let mut mailbox = load_mailbox(run);
                if let Some(arr) = mailbox["items"].as_array_mut() {
                    for item in arr.iter_mut() {
                        if s(item, "delivery") == "fallback"
                            && item["deliveredAt"].is_null()
                            && item["cancelledAt"].is_null()
                        {
                            item["deliveredAt"] = json!(&now);
                            item["childRun"] = json!(child.to_string_lossy());
                            if let Some(seq) = item["seq"].as_u64() {
                                seqs.push(seq);
                            }
                        }
                    }
                }
                if let Some(obj) = mailbox.as_object_mut() {
                    obj.remove("fallbackError");
                }
                let _ = write_json(run.join(APPENDS_FILE), &mailbox);
            }
            write_json(
                run.join("reply-delivered.json"),
                &json!({"run": child, "at": now, "seqs": seqs}),
            )?;
            fs::remove_file(run.join(PENDING_FILE)).map_err(|e| e.to_string())?;
            crate::index::upsert_run(run);
            crate::board::refresh_for_run(run);
        }
        Err(error) => {
            let mut failed = saved;
            failed["error"] = json!(&error);
            write_json(run.join(PENDING_FILE), &failed)?;
            if run.join(APPENDS_FILE).is_file() {
                let mut mailbox = load_mailbox(run);
                mailbox["fallbackError"] = json!(&error);
                let _ = write_json(run.join(APPENDS_FILE), &mailbox);
            }
            crate::index::upsert_run(run);
            crate::board::refresh_for_run(run);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_run(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delegate-append-test-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        write_json(dir.join("meta.json"), &json!({"name": "demo"})).unwrap();
        dir
    }

    #[test]
    fn merged_followup_includes_header_and_numbered_items_in_order() {
        let items = vec![
            AppendItem {
                seq: 1,
                message: "补测空输入\n".into(),
                git_ignored_note: None,
                images: vec![],
                args: vec![],
                cwd: "/tmp".into(),
                queued_at: "t1".into(),
            },
            AppendItem {
                seq: 2,
                message: "再检查错误码".into(),
                git_ignored_note: None,
                images: vec![json!("/tmp/a.png")],
                args: vec![],
                cwd: "/tmp".into(),
                queued_at: "t2".into(),
            },
        ];
        let text = format_merged_followup(&items);
        assert!(text.starts_with(APPEND_HEADER));
        assert!(text.contains("\n\n1. 补测空输入\n\n2. 再检查错误码"));
        assert_eq!(merged_images(&items), vec![json!("/tmp/a.png")]);
    }

    #[test]
    fn take_or_close_merges_pending_items_once_then_closes() {
        let run = temp_run("merge");
        write_json(
            run.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 3,
                "items": [
                    {"seq": 1, "message": "q1", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t1", "deliveredAt": Value::Null, "deliveredRound": Value::Null, "delivery": "in_run", "cancelledAt": Value::Null},
                    {"seq": 2, "message": "q2", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t2", "deliveredAt": Value::Null, "deliveredRound": Value::Null, "delivery": "in_run", "cancelledAt": Value::Null}
                ]
            }),
        )
        .unwrap();

        let before = summary_json(&run).unwrap();
        assert_eq!(n(&before, "total"), 2);
        assert_eq!(n(&before, "pending"), 2);
        assert_eq!(n(&before, "delivered"), 0);

        match take_or_close_in_run(&run, 2).unwrap() {
            TakeInRun::Messages(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].seq, 1);
                assert_eq!(items[1].seq, 2);
            }
            TakeInRun::Closed => panic!("expected messages"),
        }

        let after_take = summary_json(&run).unwrap();
        assert_eq!(n(&after_take, "total"), 2);
        assert_eq!(n(&after_take, "delivered"), 2);
        assert_eq!(n(&after_take, "pending"), 0);
        assert!(!b(&after_take, "closed"));
        assert!(append_delivered_rounds(&run).contains(&2));

        // Second boundary with no new messages closes the channel and never double-delivers.
        assert!(matches!(
            take_or_close_in_run(&run, 3).unwrap(),
            TakeInRun::Closed
        ));
        let after_close = summary_json(&run).unwrap();
        assert!(b(&after_close, "closed"));
        assert_eq!(n(&after_close, "delivered"), 2);

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn cancel_marks_pending_cancelled_and_keeps_delivered() {
        let run = temp_run("cancel");
        write_json(
            run.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 3,
                "items": [
                    {"seq": 1, "message": "q1", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t1", "deliveredAt": "t2", "deliveredRound": 2, "delivery": "in_run", "cancelledAt": Value::Null},
                    {"seq": 2, "message": "q2", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t3", "deliveredAt": Value::Null, "deliveredRound": Value::Null, "delivery": "in_run", "cancelledAt": Value::Null}
                ]
            }),
        )
        .unwrap();
        write_json(run.join(PENDING_FILE), &json!({"message": "q2"})).unwrap();

        cancel(&run).unwrap();
        assert!(status(&run).is_none());
        let sum = summary_json(&run).unwrap();
        assert_eq!(n(&sum, "total"), 1);
        assert_eq!(n(&sum, "delivered"), 1);
        assert_eq!(n(&sum, "pending"), 0);
        assert!(b(&sum, "closed"));

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn steer_take_and_revert_preserve_order_and_never_drop() {
        let run = temp_run("steer");
        write_json(
            run.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 3,
                "items": [
                    {"seq": 1, "message": "s1", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t1", "deliveredAt": Value::Null, "deliveredRound": Value::Null, "delivery": "in_run", "cancelledAt": Value::Null},
                    {"seq": 2, "message": "s2", "images": [], "args": [], "cwd": "/tmp", "queuedAt": "t2", "deliveredAt": Value::Null, "deliveredRound": Value::Null, "delivery": "in_run", "cancelledAt": Value::Null}
                ]
            }),
        )
        .unwrap();

        let taken = take_pending_in_run_for_steer(&run).unwrap();
        assert_eq!(taken.len(), 2);
        let after = summary_json(&run).unwrap();
        assert_eq!(n(&after, "delivered"), 2);
        assert_eq!(n(&after, "pending"), 0);
        assert!(!b(&after, "closed"));

        // Revert puts them back to pending in_run when channel is still open.
        revert_steer_to_in_run(&run, &taken).unwrap();
        let reverted = summary_json(&run).unwrap();
        assert_eq!(n(&reverted, "delivered"), 0);
        assert_eq!(n(&reverted, "pending"), 2);

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn merge_fallback_options_preserves_fresh_model_and_images_from_earlier_items() {
        let saved = json!({
            "args": ["r1", "second question"],
            "allArgs": [
                ["--fresh", "--model", "neon", "--image", "/tmp/a.png", "--allow", "tests/", "r1", "first question"],
                ["--image", "/tmp/b.png", "r1", "second question"]
            ],
            "images": ["/tmp/a.png", "/tmp/b.png"]
        });
        let merged = merge_fallback_options(&saved).unwrap();
        assert!(merged.fresh);
        assert_eq!(merged.model.as_deref(), Some("neon"));
        assert_eq!(merged.images, vec!["/tmp/a.png", "/tmp/b.png"]);
        assert_eq!(merged.allow, vec!["tests/"]);
    }

    #[test]
    fn git_ignored_note_appended_on_in_run_and_omitted_on_fallback_promotion() {
        let prefix = crate::brief_check::GIT_IGNORED_PATHS_NOTE_PREFIX;
        let note1 = format!("{prefix}/repo/.local/plan/a.md、/repo/.local/plan/b.md");
        let note2 = format!("{prefix}/repo/.local/plan/b.md、/repo/.local/plan/c.md");

        let run = temp_run("git-ignored-fallback");
        write_json(
            run.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 3,
                "items": [
                    {
                        "seq": 1,
                        "message": "按 `.local/plan/a.md` 补测",
                        "gitIgnoredNote": note1,
                        "images": [],
                        "args": ["r1", "按 `.local/plan/a.md` 补测"],
                        "cwd": "/tmp",
                        "queuedAt": "t1",
                        "deliveredAt": Value::Null,
                        "deliveredRound": Value::Null,
                        "delivery": "in_run",
                        "cancelledAt": Value::Null
                    },
                    {
                        "seq": 2,
                        "message": "再看 `.local/plan/c.md`",
                        "gitIgnoredNote": note2,
                        "images": [],
                        "args": ["r1", "再看 `.local/plan/c.md`"],
                        "cwd": "/tmp",
                        "queuedAt": "t2",
                        "deliveredAt": Value::Null,
                        "deliveredRound": Value::Null,
                        "delivery": "in_run",
                        "cancelledAt": Value::Null
                    }
                ]
            }),
        )
        .unwrap();

        // 1. in_run / steer delivery appends a single deduplicated footer line at the end
        //    without mutating each item's raw `message`.
        let loaded = load_mailbox(&run);
        let items: Vec<AppendItem> = loaded["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(item_from_value)
            .collect();
        assert_eq!(items[0].message, "按 `.local/plan/a.md` 补测");
        assert_eq!(items[1].message, "再看 `.local/plan/c.md`");
        let in_run_text = format_merged_followup(&items);
        let expected_footer = format!(
            "{prefix}/repo/.local/plan/a.md、/repo/.local/plan/b.md、/repo/.local/plan/c.md"
        );
        assert!(
            in_run_text.ends_with(&format!("\n\n2. 再看 `.local/plan/c.md`\n\n{expected_footer}")),
            "unexpected in_run_text:\n{in_run_text}"
        );
        assert_eq!(in_run_text.matches(prefix).count(), 1);

        // 2. Promoting unconsumed in_run items via `close_in_run` writes `pending-reply.json`
        //    with raw messages only (no git-ignored footer, so `launch::reply` adds it once).
        //    Pre-seed an empty placeholder so `had_active_pending` is true and no worker is spawned.
        write_json(run.join(PENDING_FILE), &json!({})).unwrap();
        close_in_run(&run).unwrap();

        let pending = status(&run).expect("pending-reply.json should exist");
        let fb_msg = s(&pending, "message");
        assert!(fb_msg.contains("1. 按 `.local/plan/a.md` 补测"));
        assert!(fb_msg.contains("2. 再看 `.local/plan/c.md`"));
        assert!(!fb_msg.contains(prefix), "fallback message must not contain footer: {fb_msg}");
        for entry in pending["messages"].as_array().unwrap() {
            assert!(!s(entry, "message").contains(prefix));
        }
        // Single-item fallback must also keep raw message untouched.
        assert_eq!(format_fallback_message(&items[..1]), "按 `.local/plan/a.md` 补测");

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn detects_parent_failed_with_agy_quota_exhaustion() {
        let run = temp_run("quota-parent");
        write_json(
            run.join("meta.json"),
            &json!({
                "name": "demo",
                "model": "agy/gemini-4-neon",
                "agent": "agy",
                "mode": "write",
                "agyAccount": "alpha"
            }),
        )
        .unwrap();
        write_json(
            run.join("summary.json"),
            &json!({
                "state": "failed",
                "attempts": 1,
                "error": r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h.","status":"RESOURCE_EXHAUSTED","error_code":429}"#
            }),
        )
        .unwrap();
        fs::write(run.join("exit_code"), "1\n").unwrap();
        let detected = parent_failed_with_agy_quota(&run);
        assert_eq!(
            detected,
            Some((
                "alpha".to_string(),
                "agy/gemini-4-neon".to_string(),
                "write".to_string()
            ))
        );

        // Non-quota failure must NOT match.
        write_json(
            run.join("summary.json"),
            &json!({
                "state": "failed",
                "attempts": 1,
                "error": "HTTP 429 Too Many Requests"
            }),
        )
        .unwrap();
        assert_eq!(parent_failed_with_agy_quota(&run), None);

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn format_now_merged_prompt_preserves_order_and_cancel_reports_count_and_path() {
        let items = vec![
            AppendItem {
                seq: 1,
                message: "先改 A".into(),
                git_ignored_note: None,
                images: vec![],
                args: vec![],
                cwd: String::new(),
                queued_at: String::new(),
            },
            AppendItem {
                seq: 2,
                message: "再改 B".into(),
                git_ignored_note: None,
                images: vec![],
                args: vec![],
                cwd: String::new(),
                queued_at: String::new(),
            },
        ];
        assert_eq!(format_now_merged_prompt(&[], "直接收尾"), "直接收尾");
        let merged = format_now_merged_prompt(&items, "直接收尾");
        assert!(merged.contains("1. 先改 A"), "{merged}");
        assert!(merged.contains("2. 再改 B"), "{merged}");
        assert!(merged.contains("3. 直接收尾"), "{merged}");
        assert!(merged.find("1. 先改 A").unwrap() < merged.find("2. 再改 B").unwrap());
        assert!(merged.find("2. 再改 B").unwrap() < merged.find("3. 直接收尾").unwrap());

        // Legacy pending-reply.json without appends.json is preserved into appends.json on cancel.
        let run = temp_run("legacy-cancel");
        write_json(
            run.join(PENDING_FILE),
            &json!({
                "message": "旧版待投递消息",
                "queuedAt": "2026-11-29T00:00:00Z",
                "cwd": "/tmp",
            }),
        )
        .unwrap();
        let outcome = cancel(&run).unwrap();
        assert_eq!(outcome.cancelled, 1);
        let saved_path = outcome.path.expect("cancel must return saved path");
        assert_eq!(saved_path, run.join(APPENDS_FILE));
        assert!(saved_path.is_file());
        assert!(read(&saved_path).contains("旧版待投递消息"));
        // Calling cancel a second time is idempotent and reports 0 newly discarded.
        let second = cancel(&run).unwrap();
        assert_eq!(second.cancelled, 0);
        assert!(second.path.is_none());

        let _ = fs::remove_dir_all(&run);
    }

    #[test]
    fn scouting_appends_take_format_and_close_behave_atomically() {
        let run = temp_run("scouting-take");
        touch(run.join(".scouting"));
        let prefix = crate::brief_check::GIT_IGNORED_PATHS_NOTE_PREFIX;
        write_json(
            run.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 3,
                "items": [
                    {
                        "seq": 1,
                        "message": "先保留旧接口",
                        "gitIgnoredNote": format!("{prefix}/repo/.local/a.md"),
                        "images": ["/tmp/s1.png"],
                        "args": [],
                        "cwd": "/tmp",
                        "queuedAt": "t1",
                        "deliveredAt": Value::Null,
                        "deliveredRound": Value::Null,
                        "delivery": "scouting",
                        "cancelledAt": Value::Null
                    },
                    {
                        "seq": 2,
                        "message": "再补一条边界测试",
                        "gitIgnoredNote": format!("{prefix}/repo/.local/a.md、/repo/.local/b.md"),
                        "images": ["/tmp/s2.png"],
                        "args": [],
                        "cwd": "/tmp",
                        "queuedAt": "t2",
                        "deliveredAt": Value::Null,
                        "deliveredRound": Value::Null,
                        "delivery": "scouting",
                        "cancelledAt": Value::Null
                    }
                ]
            }),
        )
        .unwrap();

        let taken = take_scouting_appends(&run, true).unwrap();
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].seq, 1);
        assert_eq!(taken[1].seq, 2);
        assert!(!run.join(".scouting").exists());
        assert!(run.join(".waiting").exists());

        // Mailbox stays open for later writer-phase in-run appends; delivered_in_run_items
        // excludes `scouting` items because they are already embedded in round 1 prompt.md.
        let sum = summary_json(&run).unwrap();
        assert_eq!(n(&sum, "delivered"), 2);
        assert_eq!(n(&sum, "pending"), 0);
        assert!(!b(&sum, "closed"));
        assert!(delivered_in_run_items(&run).is_empty());

        let formatted = format_scouting_appends(&taken);
        assert!(formatted.starts_with(SCOUTING_APPEND_HEADER));
        assert!(formatted.contains("1. 先保留旧接口"));
        assert!(formatted.contains("2. 再补一条边界测试"));
        assert_eq!(formatted.matches(prefix).count(), 1);
        assert!(formatted.contains("/repo/.local/a.md、/repo/.local/b.md"));

        // Single-item formatting omits numbering.
        let single = format_scouting_appends(&taken[..1]);
        assert!(single.contains("先保留旧接口"));
        assert!(!single.contains("1. 先保留旧接口"));

        // close_scouting_channel removes .scouting and promotes pending scouting appends to fallback.
        let qrun = temp_run("scouting-question");
        touch(qrun.join(".scouting"));
        write_json(qrun.join(PENDING_FILE), &json!({})).unwrap();
        write_json(
            qrun.join(APPENDS_FILE),
            &json!({
                "closed": false,
                "closedAt": Value::Null,
                "nextSeq": 2,
                "items": [
                    {
                        "seq": 1,
                        "message": "按方案 A 实现",
                        "images": [],
                        "args": ["--now", "r1", "按方案 A 实现"],
                        "cwd": "/tmp",
                        "queuedAt": "t1",
                        "deliveredAt": Value::Null,
                        "deliveredRound": Value::Null,
                        "delivery": "scouting",
                        "cancelledAt": Value::Null
                    }
                ]
            }),
        )
        .unwrap();
        close_scouting_channel(&qrun).unwrap();
        assert!(!qrun.join(".scouting").exists());
        let qsum = summary_json(&qrun).unwrap();
        assert!(b(&qsum, "closed"));
        assert_eq!(n(&qsum, "fallbackPending"), 1);
        let qpending = status(&qrun).unwrap();
        assert_eq!(s(&qpending, "message"), "按方案 A 实现");

        let _ = fs::remove_dir_all(&run);
        let _ = fs::remove_dir_all(&qrun);
    }
}
