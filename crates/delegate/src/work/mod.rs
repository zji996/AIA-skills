//! Machine-wide unified work table (`<state_dir>/work.jsonl`), 7-state machine,
//! structured `wait_on` evaluation (including `run_applied` and read-only `owner:Qxx`
//! scanning), progressive-disclosure 6-column table & card views, timely command-tail
//! hints, automatic one-time migration of `notes.json` / `deferred.tsv`, and
//! `delegate work import-md --dry-run`.
use crate::common::*;
use crate::{dag_queue, events, notes, runs};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const STATES: [&str; 7] = [
    "attention",
    "ready",
    "verify",
    "active",
    "blocked",
    "deferred",
    "done",
];

pub const OWNER_KINDS: [&str; 4] = ["act", "nod", "card", "direction"];
pub const NEEDS_OWNER_KINDS: [&str; 3] = ["nod", "act", "card"];
pub const WORK_CLASSES: [&str; 4] = ["feat", "unblock", "infra", "docs"];
pub const DEFAULT_STALE_VERIFY_HOURS: f64 = 4.0;
pub const DEFAULT_STALE_READY_HOURS: f64 = 8.0;
pub const DEFAULT_REMIND_COOLDOWN_HOURS: f64 = 6.0;
pub const DEFAULT_CLAIM_UNTIL: &str = "2h";

pub fn work_class_priority(cls: &str) -> u8 {
    match cls {
        "feat" => 0,
        "unblock" => 1,
        "infra" => 2,
        "docs" => 3,
        _ => 9,
    }
}

pub fn validate_work_class(raw: &str) -> Res<String> {
    let k = raw.trim();
    if WORK_CLASSES.contains(&k) {
        Ok(k.to_string())
    } else {
        Err(format!(
            "invalid --class '{k}' (expected: {})",
            WORK_CLASSES.join("|")
        ))
    }
}

fn is_infra_or_docs(cls: &str) -> bool {
    matches!(cls, "infra" | "docs")
}

fn is_readonly_start_args(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--read-only" {
            return true;
        }
        if let Some(val) = a.strip_prefix("--tier=") {
            if matches!(val, "scout" | "review") {
                return true;
            }
        } else if a == "--tier" {
            if let Some(val) = args.get(i + 1) {
                if matches!(val.as_str(), "scout" | "review") {
                    return true;
                }
            }
            i += 1;
        }
        i += 1;
    }
    false
}
const OWNER_WAIT_KEYWORDS: [&str; 11] = [
    "点头", "确认", "真机", "对外", "发布", "删除", "不可逆", "所有者", "批准", "拍板", "审批",
];
const OWNER_WAIT_WARNING: &str =
    "这项像要所有者点头或等前置，仍放进就绪；若是，加 --needs-owner nod 或 --after-applied / --after-time（或单建：delegate work ask nod \"…\" --blocks Wxx）";
const OWNER_DEFER_KEYWORDS: [&str; 10] = [
    "所有者",
    "待拍板",
    "等拍板",
    "拍板",
    "批准",
    "审批",
    "点头",
    "用户决定",
    "等用户",
    "人工确认",
];

pub fn is_owner_pending_item(w: &WorkItem) -> bool {
    w.state != "done"
        && w.state != "deferred"
        && w.owner
            .as_ref()
            .is_some_and(|o| matches!(o.kind.as_str(), "nod" | "act" | "card"))
}

pub fn owner_waiting_secs(w: &WorkItem, now_epoch: i64) -> i64 {
    let anchor = if !w.state_since.trim().is_empty() {
        w.state_since.trim()
    } else {
        w.created_at.trim()
    };
    iso_epoch(anchor)
        .map(|ts| (now_epoch - ts).max(0))
        .unwrap_or(0)
}

pub fn owner_blocking_ids(owner_id: &str, all_items: &[WorkItem]) -> Vec<String> {
    waiting_work_for_owner(owner_id, all_items)
        .into_iter()
        .map(|w| w.id.clone())
        .collect()
}

pub fn open_owner_ids(items: &[WorkItem]) -> HashSet<String> {
    items
        .iter()
        .filter(|w| w.owner.is_some() && w.state != "done")
        .map(|w| w.id.clone())
        .collect()
}

pub fn item_has_open_owner_wait(item: &WorkItem, open_owners: &HashSet<String>) -> bool {
    if open_owners.is_empty() {
        return false;
    }
    item.wait_on.iter().any(|c| {
        c.strip_prefix("owner:").is_some_and(|raw| {
            let trimmed = raw.trim();
            if let Some(norm) = normalize_work_id(trimmed) {
                open_owners.contains(&norm)
            } else {
                open_owners.iter().any(|id| id.eq_ignore_ascii_case(trimmed))
            }
        })
    })
}

fn owner_close_drop_hint(id: &str) -> String {
    format!(
        "delegate work close {id} --evidence \"所有者：…\"（否决：delegate work drop {id} --reason \"…\"）"
    )
}

fn owner_backfill_hint(id: &str) -> String {
    format!(
        "补齐建议：delegate work wait {id} --rec \"…\" --if-undecided \"…\" --cost \"…\""
    )
}

fn matches_owner_defer_keyword(reason: &str) -> bool {
    OWNER_DEFER_KEYWORDS.iter().any(|kw| reason.contains(kw))
}

fn sole_open_owner_blocker<'a>(
    conds: &[String],
    item: &WorkItem,
    all_items: &'a [WorkItem],
    state: &Path,
    now_epoch: i64,
) -> Option<&'a WorkItem> {
    let mut sole_owner_raw: Option<&str> = None;
    let mut unsatisfied = 0usize;
    for c in conds {
        let ev = evaluate_condition(c, item, all_items, state, now_epoch);
        if !ev.satisfied {
            unsatisfied += 1;
            if unsatisfied > 1 {
                return None;
            }
            sole_owner_raw = c.strip_prefix("owner:").map(str::trim);
        }
    }
    let raw = sole_owner_raw?;
    let norm = normalize_work_id(raw);
    all_items.iter().find(|q| {
        q.owner.is_some()
            && q.state != "done"
            && (norm.as_deref() == Some(q.id.as_str()) || q.id.eq_ignore_ascii_case(raw))
    })
}

fn format_sole_owner_gate_hint(q: &WorkItem, blocked_wid: &str) -> String {
    let ask = q
        .owner
        .as_ref()
        .map(|o| o.ask.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(q.title.as_str());
    let clean_ask = ask.replace(['\n', '\r'], " ");
    let rec = q
        .owner
        .as_ref()
        .map(|o| o.recommendation.trim())
        .unwrap_or("");
    let rec_part = if rec.is_empty() {
        String::new()
    } else {
        format!("建议：{} · ", clip_chars(&rec.replace(['\n', '\r'], " "), 36))
    };
    format!(
        "待所有者拍板 [{}] {}（{rec_part}阻塞 {} · 闭环：delegate work close {} --evidence \"所有者：…\"）",
        q.id,
        clip_chars(clean_ask.trim(), 48),
        blocked_wid,
        q.id
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerInfo {
    pub kind: String,
    pub ask: String,
    pub recommendation: String,
    pub if_undecided: String,
    pub cost: String,
    pub drop_path: String,
    pub last_drop_hint: String,
}

impl OwnerInfo {
    pub fn kind_label(kind: &str) -> &'static str {
        match kind {
            "act" => "动手",
            "nod" => "点头",
            "card" => "看卡",
            "direction" => "方向",
            _ => "其他",
        }
    }

    pub fn kind_priority(kind: &str) -> u8 {
        match kind {
            "act" => 0,
            "nod" => 1,
            "card" => 2,
            "direction" => 3,
            _ => 4,
        }
    }

    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let kind = s(v, "kind").trim().to_string();
        if !OWNER_KINDS.contains(&kind.as_str()) {
            return None;
        }
        Some(Self {
            kind,
            ask: s(v, "ask").to_string(),
            recommendation: s(v, "recommendation").to_string(),
            if_undecided: s(v, "ifUndecided").to_string(),
            cost: s(v, "cost").to_string(),
            drop_path: s(v, "dropPath").to_string(),
            last_drop_hint: s(v, "lastDropHint").to_string(),
        })
    }

    fn to_json(&self) -> Value {
        let mut obj = json!({
            "kind": self.kind,
            "ask": self.ask,
        });
        if !self.recommendation.is_empty() {
            obj["recommendation"] = json!(self.recommendation);
        }
        if !self.if_undecided.is_empty() {
            obj["ifUndecided"] = json!(self.if_undecided);
        }
        if !self.cost.is_empty() {
            obj["cost"] = json!(self.cost);
        }
        if !self.drop_path.is_empty() {
            obj["dropPath"] = json!(self.drop_path);
        }
        if !self.last_drop_hint.is_empty() {
            obj["lastDropHint"] = json!(self.last_drop_hint);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowupItem {
    pub id: usize,
    pub kind: String,
    pub text: String,
    pub anchor: String,
    pub source_run: String,
    pub done: bool,
    pub created_at: String,
    pub done_at: Option<String>,
}

impl FollowupItem {
    fn from_value(v: &Value, fallback_id: usize) -> Option<Self> {
        let text = s(v, "text").trim().to_string();
        if text.is_empty() {
            return None;
        }
        let id = v["id"].as_u64().map(|x| x as usize).unwrap_or(fallback_id);
        let kind = {
            let k = s(v, "kind");
            if k.is_empty() {
                "note".to_string()
            } else {
                k.to_string()
            }
        };
        Some(Self {
            id,
            kind,
            text,
            anchor: s(v, "anchor").to_string(),
            source_run: s(v, "sourceRun").to_string(),
            done: b(v, "done"),
            created_at: s(v, "createdAt").to_string(),
            done_at: v["doneAt"]
                .as_str()
                .filter(|x| !x.is_empty())
                .map(str::to_string),
        })
    }

    fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "kind": self.kind,
            "text": self.text,
            "done": self.done,
            "createdAt": self.created_at,
        });
        if !self.anchor.is_empty() {
            obj["anchor"] = json!(self.anchor);
        }
        if !self.source_run.is_empty() {
            obj["sourceRun"] = json!(self.source_run);
        }
        if let Some(done_at) = &self.done_at {
            obj["doneAt"] = json!(done_at);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactItem {
    pub path: String,
    pub source_run: String,
    pub added_at: String,
    pub note: String,
}

impl ArtifactItem {
    fn from_value(v: &Value) -> Option<Self> {
        if let Some(path) = v.as_str() {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                return None;
            }
            return Some(Self {
                path: trimmed.to_string(),
                source_run: String::new(),
                added_at: String::new(),
                note: String::new(),
            });
        }
        let path = s(v, "path").trim().to_string();
        if path.is_empty() {
            return None;
        }
        Some(Self {
            path,
            source_run: s(v, "sourceRun").to_string(),
            added_at: s(v, "addedAt").to_string(),
            note: s(v, "note").to_string(),
        })
    }

    fn to_json(&self) -> Value {
        let mut obj = json!({ "path": self.path });
        if !self.source_run.is_empty() {
            obj["sourceRun"] = json!(self.source_run);
        }
        if !self.added_at.is_empty() {
            obj["addedAt"] = json!(self.added_at);
        }
        if !self.note.is_empty() {
            obj["note"] = json!(self.note);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoDispatch {
    pub prompt_file: String,
    pub start_args: Vec<String>,
    pub cwd: String,
    pub repo: String,
    pub runs_dir: String,
    pub caller: String,
    pub dispatched_run: String,
}

impl AutoDispatch {
    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let prompt_file = s(v, "promptFile").to_string();
        if prompt_file.is_empty() {
            return None;
        }
        Some(Self {
            prompt_file,
            start_args: strings(&v["startArgs"]),
            cwd: s(v, "cwd").to_string(),
            repo: s(v, "repo").to_string(),
            runs_dir: s(v, "runsDir").to_string(),
            caller: s(v, "caller").to_string(),
            dispatched_run: s(v, "dispatchedRun").to_string(),
        })
    }

    fn to_json(&self) -> Value {
        let mut obj = json!({
            "promptFile": self.prompt_file,
            "startArgs": self.start_args,
            "cwd": self.cwd,
            "repo": self.repo,
        });
        if !self.runs_dir.is_empty() {
            obj["runsDir"] = json!(self.runs_dir);
        }
        if !self.caller.is_empty() {
            obj["caller"] = json!(self.caller);
        }
        if !self.dispatched_run.is_empty() {
            obj["dispatchedRun"] = json!(self.dispatched_run);
        }
        obj
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunDeferral {
    pub reason: String,
    pub until: String,
    pub at: String,
}

impl RunDeferral {
    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let reason = s(v, "reason").to_string();
        let until = s(v, "until").to_string();
        let at = s(v, "at").to_string();
        if reason.is_empty() && until.is_empty() {
            return None;
        }
        Some(Self { reason, until, at })
    }

    fn to_json(&self) -> Value {
        json!({
            "reason": self.reason,
            "until": self.until,
            "at": self.at,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunClaim {
    pub note: String,
    pub at: String,
    pub until: String,
}

impl RunClaim {
    fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let note = s(v, "note").to_string();
        let at = s(v, "at").to_string();
        let until = s(v, "until").to_string();
        if note.is_empty() && until.is_empty() {
            return None;
        }
        Some(Self { note, at, until })
    }

    fn to_json(&self) -> Value {
        json!({
            "note": self.note,
            "at": self.at,
            "until": self.until,
        })
    }

    pub fn is_active(&self, now_epoch: i64) -> bool {
        if self.note.trim().is_empty() {
            return false;
        }
        if self.until.trim().is_empty() {
            return true;
        }
        parse_iso_or_date_epoch(self.until.trim()).is_some_and(|ts| ts > now_epoch)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveRunClaim {
    pub note: String,
    pub at: String,
    pub until: String,
    pub work_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveRunDefer {
    pub reason: String,
    pub until: String,
    pub work_id: String,
}

pub fn active_claim_elapsed_minutes(at: &str, now_epoch: i64) -> i64 {
    iso_epoch(at.trim())
        .map(|ts| ((now_epoch - ts).max(0)) / 60)
        .unwrap_or(0)
}

pub fn active_claim_label(note: &str, at: &str, now_epoch: i64) -> String {
    let mins = active_claim_elapsed_minutes(at, now_epoch);
    let clean = note.replace(['\n', '\r'], " ");
    let clean = clean.trim();
    if clean.is_empty() {
        format!("主控处理中（已 {mins} 分钟）")
    } else {
        format!("主控处理中：{clean}（已 {mins} 分钟）")
    }
}

pub fn active_defer_label(reason: &str, until: &str, now_epoch: i64) -> String {
    let local_t = parse_iso_or_date_epoch(until.trim())
        .map(|ts| crate::eta::format_local_short(ts, now_epoch))
        .unwrap_or_else(|| {
            let t = until.trim();
            t[..t.len().min(16)].to_string()
        });
    let clean = reason.replace(['\n', '\r'], " ");
    let clean = clean.trim();
    if local_t.is_empty() {
        if clean.is_empty() {
            "已暂缓".into()
        } else {
            format!("已暂缓：{clean}")
        }
    } else if clean.is_empty() {
        format!("暂缓至 {local_t}")
    } else {
        format!("暂缓至 {local_t}：{clean}")
    }
}

#[derive(Clone, Debug, Default)]
pub struct ActiveRunOverlays {
    pub run_claims: HashMap<String, ActiveRunClaim>,
    pub work_claims: HashMap<String, ActiveRunClaim>,
    pub run_defers: HashMap<String, ActiveRunDefer>,
    pub work_defers: HashMap<String, ActiveRunDefer>,
}

impl ActiveRunOverlays {
    pub fn claim_for(&self, run_id: &str, work_id: &str) -> Option<&ActiveRunClaim> {
        if !run_id.is_empty() {
            if let Some(c) = self.run_claims.get(run_id) {
                return Some(c);
            }
        }
        if !work_id.is_empty() {
            if let Some(c) = self.work_claims.get(work_id) {
                return Some(c);
            }
        }
        None
    }

    pub fn defer_for(&self, run_id: &str, work_id: &str) -> Option<&ActiveRunDefer> {
        if !run_id.is_empty() {
            if let Some(d) = self.run_defers.get(run_id) {
                return Some(d);
            }
        }
        if !work_id.is_empty() {
            if let Some(d) = self.work_defers.get(work_id) {
                return Some(d);
            }
        }
        None
    }
}

pub fn collect_active_run_overlays(items: &[WorkItem], now_epoch: i64) -> ActiveRunOverlays {
    let mut ov = ActiveRunOverlays::default();
    for w in items {
        if w.state == "done" {
            continue;
        }
        if let Some((note, at, until)) = w.active_claim(now_epoch) {
            let ac = ActiveRunClaim {
                note: note.to_string(),
                at: at.to_string(),
                until: until.to_string(),
                work_id: w.id.clone(),
            };
            ov.work_claims.insert(w.id.clone(), ac.clone());
            for rid in &w.runs {
                if !rid.is_empty() {
                    ov.run_claims.entry(rid.clone()).or_insert_with(|| ac.clone());
                }
            }
        }
        for (rid, rc) in &w.run_claims {
            if !rid.is_empty() && rc.is_active(now_epoch) {
                ov.run_claims.insert(
                    rid.clone(),
                    ActiveRunClaim {
                        note: rc.note.clone(),
                        at: rc.at.clone(),
                        until: rc.until.clone(),
                        work_id: w.id.clone(),
                    },
                );
            }
        }
        if w.state == "deferred"
            && parse_iso_or_date_epoch(w.defer_until.trim()).is_some_and(|ts| ts > now_epoch)
        {
            let ad = ActiveRunDefer {
                reason: w.defer_reason.clone(),
                until: w.defer_until.clone(),
                work_id: w.id.clone(),
            };
            ov.work_defers.insert(w.id.clone(), ad.clone());
            for rid in &w.runs {
                if !rid.is_empty() {
                    ov.run_defers.entry(rid.clone()).or_insert_with(|| ad.clone());
                }
            }
        }
        for (rid, rd) in &w.run_defers {
            if !rid.is_empty()
                && parse_iso_or_date_epoch(rd.until.trim()).is_some_and(|ts| ts > now_epoch)
            {
                ov.run_defers.insert(
                    rid.clone(),
                    ActiveRunDefer {
                        reason: rd.reason.clone(),
                        until: rd.until.clone(),
                        work_id: w.id.clone(),
                    },
                );
            }
        }
    }
    ov
}

#[derive(Clone, Debug, Default)]
pub struct WorkItem {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub repo_explicit: bool,
    pub repos: Vec<String>,
    pub state: String,
    pub class: String,
    pub files: Vec<String>,
    pub closed_kind: String,
    pub done_when: String,
    pub needs_verify: bool,
    pub wait_on: Vec<String>,
    pub verify_on: Vec<String>,
    pub auto_dispatch: Option<AutoDispatch>,
    pub runs: Vec<String>,
    pub run_dirs: BTreeMap<String, String>,
    pub artifacts: Vec<ArtifactItem>,
    pub brief: String,
    pub followups: Vec<FollowupItem>,
    pub owner: Option<OwnerInfo>,
    pub owner_ref: String,
    pub defer_reason: String,
    pub defer_until: String,
    pub defer_streak: u32,
    pub run_defers: BTreeMap<String, RunDeferral>,
    pub claim_note: String,
    pub claim_at: String,
    pub claim_until: String,
    pub run_claims: BTreeMap<String, RunClaim>,
    pub created_at: String,
    pub updated_at: String,
    pub state_since: String,
    pub last_reminded_at: String,
    pub close_reason: String,
    pub close_evidence: String,
    pub origin: String,
    pub caller: String,
    pub note_root: String,
    pub applied: bool,
    pub cleaned: bool,
    pub apply_conflicts: Vec<String>,
    pub reopen_reason: String,
    pub reopened_at: String,
}

impl WorkItem {
    pub fn pending_followups(&self) -> usize {
        self.followups.iter().filter(|f| !f.done).count()
    }

    pub fn has_open_closure(&self) -> bool {
        self.needs_verify
            || !self.verify_on.is_empty()
            || !self.artifacts.is_empty()
            || self.pending_followups() > 0
    }

    pub fn has_human_verify(&self) -> bool {
        self.verify_on.iter().any(|c| c.starts_with("human:"))
    }

    pub fn first_human_verify(&self) -> Option<&str> {
        self.verify_on
            .iter()
            .find_map(|c| c.strip_prefix("human:").map(str::trim).filter(|t| !t.is_empty()))
    }

    /// True when an un-run non-owner work item without brief/auto_dispatch carries `human:`
    /// verification or `needs_verify`, so it should enter and stay in `verify` once unblocked.
    pub fn enters_verify_without_runs(&self) -> bool {
        self.owner.is_none()
            && self.brief.trim().is_empty()
            && self.auto_dispatch.is_none()
            && (self.has_human_verify() || self.needs_verify)
    }

    /// True when a non-owner work item has no brief, no auto_dispatch, and no runs yet.
    pub fn is_unbriefed_unrun(&self) -> bool {
        self.owner.is_none()
            && self.brief.trim().is_empty()
            && self.auto_dispatch.is_none()
            && self.runs.is_empty()
    }

    /// True when an open non-direction owner item lacks any of the four required fields
    /// (`ask`, `recommendation`, `if_undecided`, `cost`).
    pub fn is_missing_owner_fields(&self) -> bool {
        let Some(ow) = &self.owner else {
            return false;
        };
        if self.state == "done" || ow.kind == "direction" {
            return false;
        }
        ow.ask.trim().is_empty()
            || ow.recommendation.trim().is_empty()
            || ow.if_undecided.trim().is_empty()
            || ow.cost.trim().is_empty()
    }

    /// True when an open non-owner work item lacks a valid value class (`feat|unblock|infra|docs`).
    pub fn is_missing_class(&self) -> bool {
        self.owner.is_none()
            && self.state != "done"
            && !WORK_CLASSES.contains(&self.class.as_str())
    }

    pub fn repo_label(&self) -> String {
        let base = short_repo_name(&self.repo);
        let extra = self
            .repos
            .iter()
            .filter(|r| !r.is_empty() && r.as_str() != self.repo.as_str())
            .count();
        if extra > 0 {
            format!("{base}+{extra}")
        } else {
            base.to_string()
        }
    }

    pub fn latest_run_id(&self) -> Option<&str> {
        self.runs.last().map(String::as_str)
    }

    pub fn matches_run(&self, run_id: &str) -> bool {
        if run_id.is_empty() {
            return false;
        }
        self.runs.iter().any(|r| r == run_id) || self.note_root == run_id
    }

    pub fn add_run(&mut self, run_id: &str, run_dir: Option<&Path>, repo_path: Option<&str>) {
        if !run_id.is_empty() && !self.runs.iter().any(|r| r == run_id) {
            self.runs.push(run_id.to_string());
        }
        if let Some(dir) = run_dir {
            let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            self.run_dirs
                .insert(run_id.to_string(), canon.to_string_lossy().into_owned());
        }
        if let Some(rp) = repo_path.filter(|p| !p.is_empty()) {
            if self.repo.is_empty() {
                self.repo = rp.to_string();
            } else if self.repo != rp && !self.repos.iter().any(|x| x == rp) {
                self.repos.push(rp.to_string());
            }
        }
    }

    pub fn set_state(&mut self, new_state: &str, now_iso: &str) -> bool {
        if self.state != new_state {
            self.state = new_state.to_string();
            self.state_since = now_iso.to_string();
            self.updated_at = now_iso.to_string();
            true
        } else {
            false
        }
    }

    pub fn active_claim(&self, now_epoch: i64) -> Option<(&str, &str, &str)> {
        if self.state == "done" || self.claim_note.trim().is_empty() {
            return None;
        }
        let until = self.claim_until.trim();
        if !until.is_empty() && !parse_iso_or_date_epoch(until).is_some_and(|ts| ts > now_epoch) {
            return None;
        }
        Some((self.claim_note.as_str(), self.claim_at.as_str(), self.claim_until.as_str()))
    }

    pub fn active_claim_for_latest_or_item(&self, now_epoch: i64) -> Option<(&str, &str, &str)> {
        if let Some(c) = self.active_claim(now_epoch) {
            return Some(c);
        }
        if self.state == "done" {
            return None;
        }
        if let Some(rid) = self.latest_run_id() {
            if let Some(rc) = self.run_claims.get(rid) {
                if rc.is_active(now_epoch) {
                    return Some((rc.note.as_str(), rc.at.as_str(), rc.until.as_str()));
                }
            }
        }
        None
    }

    pub fn clear_claim(&mut self) -> bool {
        let had = !self.claim_note.is_empty()
            || !self.claim_at.is_empty()
            || !self.claim_until.is_empty();
        self.claim_note.clear();
        self.claim_at.clear();
        self.claim_until.clear();
        had
    }

    pub fn clear_all_claims(&mut self) -> bool {
        let had_item = self.clear_claim();
        let had_runs = !self.run_claims.is_empty();
        self.run_claims.clear();
        had_item || had_runs
    }

    pub fn clear_claims_for_run(&mut self, rid: &str) -> bool {
        let mut cleared = self.run_claims.remove(rid).is_some();
        if self.matches_run(rid) && self.clear_claim() {
            cleared = true;
        }
        cleared
    }

    fn from_value(v: &Value) -> Option<Self> {
        let id = s(v, "id").trim().to_string();
        if id.is_empty() {
            return None;
        }
        let state = {
            let st = s(v, "state");
            if STATES.contains(&st) {
                st.to_string()
            } else {
                "ready".to_string()
            }
        };
        let mut run_dirs = BTreeMap::new();
        if let Some(map) = v["runDirs"].as_object() {
            for (k, val) in map {
                if let Some(p) = val.as_str().filter(|x| !x.is_empty()) {
                    run_dirs.insert(k.clone(), p.to_string());
                }
            }
        }
        let artifacts = v["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(ArtifactItem::from_value)
            .collect();
        let followups = v["followups"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(i, item)| FollowupItem::from_value(item, i + 1))
            .collect();
        let created_at = s(v, "createdAt").to_string();
        let state_since = {
            let ss = s(v, "stateSince");
            if ss.is_empty() {
                created_at.clone()
            } else {
                ss.to_string()
            }
        };
        Some(Self {
            id,
            title: s(v, "title").to_string(),
            repo: s(v, "repo").to_string(),
            repo_explicit: b(v, "repoExplicit"),
            repos: strings(&v["repos"]),
            state,
            class: s(v, "class").trim().to_string(),
            files: strings(&v["files"]),
            closed_kind: s(v, "closedKind").to_string(),
            done_when: s(v, "doneWhen").to_string(),
            needs_verify: b(v, "needsVerify"),
            wait_on: strings(&v["waitOn"]),
            verify_on: strings(&v["verifyOn"]),
            auto_dispatch: AutoDispatch::from_value(&v["autoDispatch"]),
            runs: strings(&v["runs"]),
            run_dirs,
            artifacts,
            brief: s(v, "brief").to_string(),
            followups,
            owner: OwnerInfo::from_value(&v["owner"]),
            owner_ref: s(v, "ownerRef").to_string(),
            defer_reason: s(v, "deferReason").to_string(),
            defer_until: s(v, "deferUntil").to_string(),
            defer_streak: v["deferStreak"].as_u64().unwrap_or(0) as u32,
            run_defers: v["runDefers"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| {
                            (!k.is_empty())
                                .then(|| RunDeferral::from_value(val).map(|rd| (k.clone(), rd)))
                                .flatten()
                        })
                        .collect()
                })
                .unwrap_or_default(),
            claim_note: s(v, "claimNote").to_string(),
            claim_at: s(v, "claimAt").to_string(),
            claim_until: s(v, "claimUntil").to_string(),
            run_claims: v["runClaims"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| {
                            (!k.is_empty())
                                .then(|| RunClaim::from_value(val).map(|rc| (k.clone(), rc)))
                                .flatten()
                        })
                        .collect()
                })
                .unwrap_or_default(),
            created_at,
            updated_at: s(v, "updatedAt").to_string(),
            state_since,
            last_reminded_at: s(v, "lastRemindedAt").to_string(),
            close_reason: s(v, "closeReason").to_string(),
            close_evidence: s(v, "closeEvidence").to_string(),
            origin: s(v, "origin").to_string(),
            caller: s(v, "caller").trim().to_string(),
            note_root: s(v, "noteRoot").to_string(),
            applied: b(v, "applied"),
            cleaned: b(v, "cleaned"),
            apply_conflicts: strings(&v["applyConflicts"]),
            reopen_reason: s(v, "reopenReason").to_string(),
            reopened_at: s(v, "reopenedAt").to_string(),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "title": self.title,
            "repo": self.repo,
            "state": self.state,
            "waitOn": self.wait_on,
            "runs": self.runs,
            "artifacts": self.artifacts.iter().map(ArtifactItem::to_json).collect::<Vec<_>>(),
            "followups": self.followups.iter().map(FollowupItem::to_json).collect::<Vec<_>>(),
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "stateSince": self.state_since,
        });
        if self.repo_explicit {
            obj["repoExplicit"] = json!(true);
        }
        if !self.repos.is_empty() {
            obj["repos"] = json!(self.repos);
        }
        if !self.class.is_empty() {
            obj["class"] = json!(self.class);
        }
        if !self.files.is_empty() {
            obj["files"] = json!(self.files);
        }
        if !self.closed_kind.is_empty() {
            obj["closedKind"] = json!(self.closed_kind);
        }
        if !self.done_when.is_empty() {
            obj["doneWhen"] = json!(self.done_when);
        }
        if self.needs_verify {
            obj["needsVerify"] = json!(true);
        }
        if !self.verify_on.is_empty() {
            obj["verifyOn"] = json!(self.verify_on);
        }
        if let Some(ad) = &self.auto_dispatch {
            obj["autoDispatch"] = ad.to_json();
        }
        if !self.run_dirs.is_empty() {
            obj["runDirs"] = json!(self.run_dirs);
        }
        if !self.brief.is_empty() {
            obj["brief"] = json!(self.brief);
        }
        if let Some(ow) = &self.owner {
            obj["owner"] = ow.to_json();
        }
        if !self.owner_ref.is_empty() {
            obj["ownerRef"] = json!(self.owner_ref);
        }
        if !self.defer_reason.is_empty() {
            obj["deferReason"] = json!(self.defer_reason);
        }
        if !self.defer_until.is_empty() {
            obj["deferUntil"] = json!(self.defer_until);
        }
        if self.defer_streak > 0 {
            obj["deferStreak"] = json!(self.defer_streak);
        }
        if !self.run_defers.is_empty() {
            let mut m = serde_json::Map::new();
            for (rid, rd) in &self.run_defers {
                m.insert(rid.clone(), rd.to_json());
            }
            obj["runDefers"] = Value::Object(m);
        }
        if !self.claim_note.is_empty() {
            obj["claimNote"] = json!(self.claim_note);
        }
        if !self.claim_at.is_empty() {
            obj["claimAt"] = json!(self.claim_at);
        }
        if !self.claim_until.is_empty() {
            obj["claimUntil"] = json!(self.claim_until);
        }
        if !self.run_claims.is_empty() {
            let mut m = serde_json::Map::new();
            for (rid, rc) in &self.run_claims {
                m.insert(rid.clone(), rc.to_json());
            }
            obj["runClaims"] = Value::Object(m);
        }
        if !self.last_reminded_at.is_empty() {
            obj["lastRemindedAt"] = json!(self.last_reminded_at);
        }
        if !self.close_reason.is_empty() {
            obj["closeReason"] = json!(self.close_reason);
        }
        if !self.close_evidence.is_empty() {
            obj["closeEvidence"] = json!(self.close_evidence);
        }
        if !self.origin.is_empty() {
            obj["origin"] = json!(self.origin);
        }
        if !self.caller.is_empty() {
            obj["caller"] = json!(self.caller);
        }
        if !self.note_root.is_empty() {
            obj["noteRoot"] = json!(self.note_root);
        }
        if self.applied {
            obj["applied"] = json!(true);
        }
        if self.cleaned {
            obj["cleaned"] = json!(true);
        }
        if !self.apply_conflicts.is_empty() {
            obj["applyConflicts"] = json!(self.apply_conflicts);
        }
        if !self.reopen_reason.is_empty() {
            obj["reopenReason"] = json!(self.reopen_reason);
        }
        if !self.reopened_at.is_empty() {
            obj["reopenedAt"] = json!(self.reopened_at);
        }
        obj
    }
}


mod store;
mod run_lookup;
mod eval;
mod reconcile;
mod dispatch;
mod lifecycle;
mod hints;
mod notes_backend;
mod render;
mod view;
mod cli;
mod cli_create;
mod cli_state;
mod import;
#[cfg(test)]
mod tests;

pub use store::{
    any_notes_exist, check_stale_and_expired, current_repo_str, load_raw_readonly,
    load_readonly_in, load_readonly_in_at, normalize_work_id, parse_time_spec, short_repo_name,
    work_path,
};
#[allow(unused_imports)]
pub use store::load_readonly;
pub use run_lookup::{is_run_applied, is_run_delivered};
#[allow(unused_imports)]
pub use eval::{OwnerStatus, check_owner_readme, CondEval, commit_exists_in_repo, evaluate_condition};
pub use dispatch::resolve_auto_dispatch_repo;
#[allow(unused_imports)]
pub use lifecycle::{
    ApplyWorkOptions, blocked_downstream_for_run, blocked_downstream_for_run_with_items,
    blocked_downstream_in, create_auto_card, create_auto_card_in, on_run_cleaned, on_run_finished,
    on_run_replied, on_run_result_read, on_run_started, on_run_stopped, on_runs_adopted,
    on_runs_applied, on_runs_applied_with_options, on_scout_adopted, ready_command_for,
    rollback_auto_card, rollback_auto_card_in, run_chain_ids_for_ref, run_chain_ids_from_dir,
    validate_work_id,
};
pub use hints::{eta_hint_for_wait, hints_for_wait, hints_for_events, hints_for_merge};
pub use notes_backend::{note_chains_for_current_root, note_chains_for_root_with_items, note_chains_for_root, note_chain_for_run_with_items, note_chain_for_run, note_add_for_run, note_done_for_run};
pub use cli::command;
pub(crate) use store::registered_repo_runs;
pub(crate) use run_lookup::{replied_auto_close_target, is_replied_auto_closed, run_descendants_chronological};
#[allow(unused_imports)]
pub(crate) use eval::resolve_run_display_name;
pub(crate) use render::{TableRow, detect_terminal_width, format_compact_table_row};
#[allow(unused_imports)]
pub(crate) use render::EphemeralRunInfo;
pub(crate) use view::{UnifiedWorkView, build_unified_work_view, visible_runs_for_work};
use store::{work_migrations_path, parse_prefixed_num, validate_run_ref, validate_owner_ref, is_owner_id, next_owner_id, next_id_locked, load_raw, save_raw, parse_iso_or_date_epoch, format_age, clip_chars, migrate_legacy_locked, migrate_legacy_impl, needs_legacy_migration, load_synced_in};
use run_lookup::{is_archived_run_dir, find_live_run_dir, delivered_pending_files, is_zero_change_delivered, run_slug_part, find_run_dir, resolve_run_ref_checked, run_id_matches, history_files_for_state, folded_history_for_run, history_entry_for_run, find_archived_record, is_meta_replied, is_applied_marker_superseded, run_conflict_markers_from_summary, run_conflict_markers, run_has_conflict_markers, is_single_run_dir_applied, ChainTailResolution, resolve_reply_chain_tail};
use eval::{ReconcilePrefetch, prefetch_reconcile_conditions, prefetch_reconcile_for_state, evaluate_condition_with_prefetch, latest_live_run_excluding, latest_live_run};
use reconcile::{ReconcileOutcome, canonical_repo_key, is_adopted_scout_run, reconcile_all_locked_with_prefetch, reconcile_all_locked_full_at, fill_claims_path, try_claim_fill_item, release_fill_claim};
use dispatch::{path_is_inside, normalize_repo_arg, detect_cross_repo_add_warning, emit_reconcile_events_and_dispatch};
use render::{state_priority, focus_for_item, next_action_for, short_run_id, ephemeral_run_rows_with_info, embed_focus_eta, format_table_row_with_width, render_layer0_summary_with_pulse, waiting_work_for_owner, owner_drop_location_for, render_card_with_eta};
use view::{render_owner_list};
use cli::{has_work_cycle, matches_owner_wait_keyword, ParsedWaitArgs, parse_wait_conditions, build_auto_dispatch, validate_owner_fields, suggest_owner_kind};
use cli_create::{add_cmd, ask_cmd, wait_cmd};
use cli_state::{close_cmd, reopen_cmd, drop_cmd, defer_cmd, claim_cmd, unclaim_cmd, ack_drop_cmd};
use import::{tokenize_for_match, import_md_cmd, import_dag_cmd};
#[cfg(test)]
pub use store::load_readonly_json;
#[cfg(test)]
use reconcile::{select_fill_candidates, reconcile_all_locked, reconcile_all_locked_full};
#[cfg(test)]
use dispatch::{resolve_auto_dispatch_caller_env_with};
#[cfg(test)]
use lifecycle::{other_active_or_question_run_reasons};
#[cfg(test)]
use render::{run_ref_for_command, ephemeral_run_rows, format_table_row, render_layer0_summary_with_eta, render_card};
#[cfg(test)]
use cli::{normalize_verify_condition};
#[cfg(test)]
use import::{parse_markdown_backlog, parse_dag_import_json};
