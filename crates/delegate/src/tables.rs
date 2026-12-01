//! Repository-level read-only external tables (`.delegate.json` `"tables"`).
//!
//! Strictly adheres to:
//! - P8 (single write entry): `delegate` NEVER writes back to `snapshotPath`. Cooldown and
//!   time-bounded `snooze` live exclusively in `<state>/table-remind.json`.
//! - P7 (fail-safe degradation): `fs::metadata` (`is_file()`) + `take(256 KiB)` prevents
//!   blocking on FIFOs or OOM on huge files; missing/broken/stale snapshots never crash
//!   `hook check`, `status`, or `board`.
//! - Zero subprocesses on read-only paths: `refreshCmd` runs ONLY on explicit
//!   `delegate table refresh [<id>]` or `delegate table <id> --refresh`.

use crate::common::*;
use crate::config;
use crate::owner_drop;
use crate::work::{self, WorkItem};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_TABLES_PER_REPO: usize = 8;
pub const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024;
pub const DEFAULT_STALE_AFTER_SECONDS: i64 = 3600;
pub const DEFAULT_HIGH_COOLDOWN_SECONDS: i64 = 1800;
pub const DEFAULT_NORMAL_COOLDOWN_SECONDS: i64 = 6 * 3600;
pub const DEFAULT_REFRESH_TIMEOUT_SECS: u64 = 15;
pub const MAX_DETAIL_CHARS: usize = 1000;
pub const HOOK_RESOLVE_WINDOW_SECS: i64 = 3600;

pub const VALID_ROW_STATES: &[&str] = &[
    "attention",
    "ready",
    "active",
    "verify",
    "blocked",
    "deferred",
    "done",
];

pub const TABLE_SUBCOMMANDS: &[&str] = &["refresh", "snooze"];

const RESERVED_TABLE_IDS: &[&str] = &["refresh", "snooze"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookLevel {
    Off,
    Normal,
    High,
}

impl HookLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            HookLevel::Off => "off",
            HookLevel::Normal => "normal",
            HookLevel::High => "high",
        }
    }

    pub fn effective_severity(self, raw_severity: &str) -> Option<&'static str> {
        match self {
            HookLevel::Off => None,
            HookLevel::Normal => Some("normal"),
            HookLevel::High => {
                if raw_severity == "high" {
                    Some("high")
                } else {
                    Some("normal")
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableConfig {
    pub id: String,
    pub title: String,
    pub snapshot_path: String,
    pub refresh_cmd: Option<String>,
    pub hook: HookLevel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableAlert {
    pub id: String,
    pub severity: String, // "high" | "normal"
    pub message: String,
    pub next: String,
    pub work_id: Option<String>,
    pub detail_path: Option<String>,
    pub cooldown_seconds: Option<i64>,
}

impl TableAlert {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "severity": self.severity,
            "message": self.message,
            "next": self.next,
        });
        if let Some(ref wid) = self.work_id {
            obj["workId"] = json!(wid);
        }
        if let Some(ref dp) = self.detail_path {
            obj["detailPath"] = json!(dp);
        }
        if let Some(cd) = self.cooldown_seconds {
            obj["cooldownSeconds"] = json!(cd);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub focus: String,
    pub next: String,
    pub work_id: Option<String>,
    pub detail: Option<String>,
    pub detail_path: Option<String>,
}

impl TableRow {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "title": self.title,
            "state": self.state,
            "focus": self.focus,
            "next": self.next,
        });
        if let Some(ref wid) = self.work_id {
            obj["workId"] = json!(wid);
        }
        if let Some(ref det) = self.detail {
            obj["detail"] = json!(det);
        }
        if let Some(ref dp) = self.detail_path {
            obj["detailPath"] = json!(dp);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSnapshot {
    pub version: u64,
    pub updated_at: String,
    pub updated_epoch: i64,
    pub stale_after_seconds: i64,
    pub age_seconds: i64,
    pub is_stale: bool,
    pub summary: String,
    pub alerts: Vec<TableAlert>,
    pub rows: Vec<TableRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableLoadState {
    Ok(TableSnapshot),
    Missing,
    Invalid { reason: String },
}

#[derive(Clone, Debug)]
pub struct LoadedTable {
    pub repo_root: PathBuf,
    pub repo_key: String,
    pub repo_label: String,
    pub config: TableConfig,
    pub resolved_path: PathBuf,
    pub state: TableLoadState,
}

impl LoadedTable {
    pub fn table_key(&self) -> String {
        table_key(&self.repo_key, &self.config.id)
    }

    pub fn is_visible_in_resume(&self) -> bool {
        match &self.state {
            TableLoadState::Ok(snap) => {
                !snap.alerts.is_empty() || !snap.rows.is_empty() || snap.is_stale
            }
            TableLoadState::Missing => false,
            TableLoadState::Invalid { .. } => true,
        }
    }

    pub fn format_l0_line(&self, is_current: bool, snooze: Option<&SnoozeEntry>) -> String {
        let repo_part = if is_current || self.repo_label.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.repo_label)
        };
        let snooze_part = snooze
            .map(|sn| format!(" · 已暂缓至 {}", short_until_display(&sn.until)))
            .unwrap_or_default();
        match &self.state {
            TableLoadState::Ok(snap) => {
                let summary = clean_inline(&snap.summary);
                let body = if !summary.is_empty() {
                    summary
                } else if !snap.rows.is_empty() {
                    format!("{} 行", snap.rows.len())
                } else {
                    "空闲".to_string()
                };
                let alert_part = if !snap.alerts.is_empty() && !snap.is_stale {
                    format!(" · 告警 {}", snap.alerts.len())
                } else {
                    String::new()
                };
                let stale_part = if snap.is_stale {
                    let age = format_age_compact(snap.age_seconds);
                    if self.config.refresh_cmd.is_some() {
                        format!(
                            "（过旧 {age} · 刷新：delegate table refresh {}）",
                            self.config.id
                        )
                    } else {
                        format!("（过旧 {age}）")
                    }
                } else {
                    String::new()
                };
                format!(
                    "[{}] {}{repo_part} · {body}{alert_part}{snooze_part}{stale_part} · delegate table {}",
                    self.config.id, self.config.title, self.config.id
                )
            }
            TableLoadState::Missing => {
                let refresh_hint = if self.config.refresh_cmd.is_some() {
                    format!(" · 刷新：delegate table refresh {}", self.config.id)
                } else {
                    String::new()
                };
                format!(
                    "[{}] {}{repo_part} · 快照不存在（{}）{refresh_hint}",
                    self.config.id, self.config.title, self.config.snapshot_path
                )
            }
            TableLoadState::Invalid { reason } => {
                format!(
                    "[{}] {}{repo_part} · ⚠ 快照异常（{}）",
                    self.config.id,
                    self.config.title,
                    clean_inline(reason)
                )
            }
        }
    }

    pub fn to_summary_json(&self) -> Value {
        let mut obj = json!({
            "id": self.config.id,
            "title": self.config.title,
            "repo": self.repo_key,
            "repoLabel": self.repo_label,
            "snapshotPath": self.config.snapshot_path,
            "resolvedPath": self.resolved_path.to_string_lossy(),
            "hook": self.config.hook.as_str(),
        });
        if let Some(ref cmd) = self.config.refresh_cmd {
            obj["refreshCmd"] = json!(cmd);
        }
        match &self.state {
            TableLoadState::Ok(snap) => {
                obj["status"] = json!(if snap.is_stale { "stale" } else { "ok" });
                obj["updatedAt"] = json!(snap.updated_at);
                obj["staleAfterSeconds"] = json!(snap.stale_after_seconds);
                obj["ageSeconds"] = json!(snap.age_seconds);
                obj["stale"] = json!(snap.is_stale);
                obj["summary"] = json!(snap.summary);
                obj["alertCount"] = json!(snap.alerts.len());
                obj["rowCount"] = json!(snap.rows.len());
                obj["alerts"] = json!(snap
                    .alerts
                    .iter()
                    .map(TableAlert::to_json)
                    .collect::<Vec<_>>());
            }
            TableLoadState::Missing => {
                obj["status"] = json!("missing");
            }
            TableLoadState::Invalid { reason } => {
                obj["status"] = json!("invalid");
                obj["error"] = json!(reason);
            }
        }
        obj
    }

    /// Export full read-only snapshot JSON for `delegate snapshot` / `delegate-tui`.
    /// Always emits the canonical keys: `repo`, `repoLabel`, `id`, `title`, `summary`,
    /// `stale`, `error`, `updatedAt`, `alerts`, `rows`.
    pub fn to_snapshot_json(
        &self,
        remind: &TableRemindState,
        work_by_id: &HashMap<&str, &WorkItem>,
        now: i64,
    ) -> Value {
        let mut obj = json!({
            "repo": self.repo_key,
            "repoLabel": self.repo_label,
            "id": self.config.id,
            "title": self.config.title,
            "snapshotPath": self.config.snapshot_path,
            "hook": self.config.hook.as_str(),
            "summary": "",
            "stale": false,
            "error": Value::Null,
            "updatedAt": Value::Null,
            "alerts": [],
            "rows": [],
        });
        if let Some(ref cmd) = self.config.refresh_cmd {
            obj["refreshCmd"] = json!(cmd);
        }
        if let Some(sn) = remind.active_table_snooze(&self.repo_key, &self.config.id, now) {
            obj["snooze"] = sn.to_json();
        }
        match &self.state {
            TableLoadState::Ok(snap) => {
                obj["status"] = json!(if snap.is_stale { "stale" } else { "ok" });
                obj["summary"] = json!(snap.summary);
                obj["stale"] = json!(snap.is_stale);
                obj["updatedAt"] = json!(snap.updated_at);
                obj["staleAfterSeconds"] = json!(snap.stale_after_seconds);
                obj["ageSeconds"] = json!(snap.age_seconds);
                let alerts_json: Vec<Value> = snap
                    .alerts
                    .iter()
                    .map(|a| {
                        let mut av = a.to_json();
                        let snoozed = remind.is_snoozed(&self.repo_key, &self.config.id, &a.id, now);
                        let claimed = is_alert_work_claimed(a, work_by_id, now);
                        let active = !snap.is_stale && !snoozed && !claimed;
                        av["snoozed"] = json!(snoozed);
                        av["claimed"] = json!(claimed);
                        av["active"] = json!(active);
                        av
                    })
                    .collect();
                obj["alerts"] = json!(alerts_json);
                obj["rows"] = json!(snap
                    .rows
                    .iter()
                    .map(TableRow::to_json)
                    .collect::<Vec<_>>());
            }
            TableLoadState::Missing => {
                obj["status"] = json!("missing");
            }
            TableLoadState::Invalid { reason } => {
                obj["status"] = json!("invalid");
                obj["error"] = json!(reason);
            }
        }
        obj
    }
}

/// True when `alert.work_id` points to a work item currently claimed by the controller.
pub fn is_alert_work_claimed(
    alert: &TableAlert,
    work_by_id: &HashMap<&str, &WorkItem>,
    now: i64,
) -> bool {
    alert.work_id.as_deref().is_some_and(|wid| {
        work_by_id
            .get(wid)
            .is_some_and(|w| w.active_claim_for_latest_or_item(now).is_some())
    })
}

/// Build the `snapshot["tables"]` JSON array from already-loaded tables (zero locks, zero subprocesses).
/// Missing snapshot files are omitted silently (P7 fail-safe / zero noise on freshly cloned repos).
pub fn export_snapshot_tables_json(
    loaded: &[LoadedTable],
    remind: &TableRemindState,
    work_items: &[WorkItem],
    now: i64,
) -> Vec<Value> {
    let work_by_id: HashMap<&str, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.as_str(), w))
        .collect();
    loaded
        .iter()
        .filter(|lt| !matches!(lt.state, TableLoadState::Missing))
        .map(|lt| lt.to_snapshot_json(remind, &work_by_id, now))
        .collect()
}

// ---------------------------------------------------------------------------
// Config validation & parsing
// ---------------------------------------------------------------------------

pub fn is_valid_table_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn validate_snapshot_path(raw: &str, field_name: &str) -> Res<String> {
    if raw.contains(['\0', '\n', '\r']) {
        return Err(format!("{field_name} contains invalid control characters"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} must be a non-empty file path"));
    }
    if trimmed == "~" || trimmed == "~/" {
        return Err(format!("{field_name} must point to a file, not '~'"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let norm = config::validate_relative_drop_path(rest, field_name)?;
        return Ok(format!("~/{norm}"));
    }
    if trimmed.starts_with('/') {
        if Path::new(trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "{field_name} must not contain '..' path segments (got '{trimmed}')"
            ));
        }
        return Ok(trimmed.to_string());
    }
    config::validate_relative_drop_path(trimmed, field_name)
}

fn parse_hook_level(v: Option<&Value>, ctx: &str) -> Res<HookLevel> {
    match v {
        None | Some(Value::Null) => Ok(HookLevel::Normal),
        Some(Value::Bool(false)) => Ok(HookLevel::Off),
        Some(Value::String(s)) => match s.trim() {
            "off" => Ok(HookLevel::Off),
            "normal" => Ok(HookLevel::Normal),
            "high" => Ok(HookLevel::High),
            other => Err(format!(
                "{ctx}.hook must be 'off', 'normal', or 'high' (got '{other}')"
            )),
        },
        Some(_) => Err(format!("{ctx}.hook must be 'off', 'normal', or 'high'")),
    }
}

pub fn validate_tables_config(v: Option<&Value>) -> Res<()> {
    let Some(val) = v else {
        return Ok(());
    };
    if val.is_null() {
        return Ok(());
    }
    let Some(arr) = val.as_array() else {
        return Err("tables must be an array of table declarations".into());
    };
    if arr.len() > MAX_TABLES_PER_REPO {
        return Err(format!(
            "tables supports at most {MAX_TABLES_PER_REPO} entries per repository (got {})",
            arr.len()
        ));
    }
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for (idx, item) in arr.iter().enumerate() {
        let ctx = format!("tables[{idx}]");
        let Some(obj) = item.as_object() else {
            return Err(format!("{ctx} must be an object"));
        };
        for key in obj.keys() {
            if !["id", "title", "snapshotPath", "refreshCmd", "hook"].contains(&key.as_str()) {
                return Err(format!("{ctx}: unknown field '{key}'"));
            }
        }
        let Some(id_raw) = obj.get("id").and_then(Value::as_str) else {
            return Err(format!("{ctx}.id is required and must be a string"));
        };
        if !is_valid_table_id(id_raw) {
            return Err(format!(
                "{ctx}.id '{id_raw}' must match ^[a-z0-9][a-z0-9_-]{{0,31}}$"
            ));
        }
        if RESERVED_TABLE_IDS.contains(&id_raw) {
            return Err(format!(
                "{ctx}.id '{id_raw}' is a reserved subcommand name"
            ));
        }
        if !seen_ids.insert(id_raw.to_string()) {
            return Err(format!("tables: duplicate table id '{id_raw}'"));
        }
        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            return Err(format!("{ctx}.title is required and must be a non-empty string"));
        };
        if title_raw.contains(['\0', '\n', '\r']) || title_raw.trim().is_empty() {
            return Err(format!(
                "{ctx}.title must be a non-empty single-line string"
            ));
        }
        let Some(sp_raw) = obj.get("snapshotPath").and_then(Value::as_str) else {
            return Err(format!(
                "{ctx}.snapshotPath is required and must be a file path string"
            ));
        };
        validate_snapshot_path(sp_raw, &format!("{ctx}.snapshotPath"))?;
        match obj.get("refreshCmd") {
            None | Some(Value::Null) => {}
            Some(Value::String(cmd)) if !cmd.trim().is_empty() && !cmd.contains('\0') => {}
            Some(_) => {
                return Err(format!(
                    "{ctx}.refreshCmd must be a non-empty command string or null"
                ));
            }
        }
        parse_hook_level(obj.get("hook"), &ctx)?;
    }
    Ok(())
}

pub fn parse_tables_config(v: Option<&Value>) -> Vec<TableConfig> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for item in arr.iter().take(MAX_TABLES_PER_REPO) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id_raw) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_table_id(id_raw)
            || RESERVED_TABLE_IDS.contains(&id_raw)
            || !seen.insert(id_raw.to_string())
        {
            continue;
        }
        let Some(title_raw) = obj.get("title").and_then(Value::as_str) else {
            continue;
        };
        let title = title_raw.trim();
        if title.is_empty() || title_raw.contains(['\0', '\n', '\r']) {
            continue;
        }
        let Some(sp_raw) = obj.get("snapshotPath").and_then(Value::as_str) else {
            continue;
        };
        let Ok(snapshot_path) = validate_snapshot_path(sp_raw, "tables.snapshotPath") else {
            continue;
        };
        let refresh_cmd = obj
            .get("refreshCmd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .map(str::to_string);
        let hook = parse_hook_level(obj.get("hook"), "tables").unwrap_or(HookLevel::Normal);
        out.push(TableConfig {
            id: id_raw.to_string(),
            title: title.to_string(),
            snapshot_path,
            refresh_cmd,
            hook,
        });
    }
    out
}

/// Read repository-level `tables` directly from `<repo_root>/.delegate.json` (zero locks, zero git).
pub fn load_repo_tables_config(repo_root: &Path) -> Vec<TableConfig> {
    if repo_root.as_os_str().is_empty() {
        return Vec::new();
    }
    let cfg_path = repo_root.join(".delegate.json");
    let Ok(Some(val)) = config::read_file(&cfg_path) else {
        return Vec::new();
    };
    parse_tables_config(val.get("tables"))
}

pub fn resolve_snapshot_path(repo_root: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        home().join(rest)
    } else if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else if let Ok(norm) = config::validate_relative_drop_path(trimmed, "snapshotPath") {
        repo_root.join(norm)
    } else {
        repo_root.join(trimmed)
    }
}

// ---------------------------------------------------------------------------
// Safe read-only snapshot loader (P7: is_file + take(256 KiB))
// ---------------------------------------------------------------------------

fn parse_rfc3339_str(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 || !trimmed.contains('-') || !trimmed.contains(':') {
        return None;
    }
    crate::colab::parse_timestamp_str(trimmed)
}

fn clip_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_DETAIL_CHARS {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(MAX_DETAIL_CHARS.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

pub fn load_snapshot_readonly(path: &Path, now: i64) -> TableLoadState {
    let md = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return TableLoadState::Missing,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("无法访问快照文件：{e}"),
            }
        }
    };
    if !md.file_type().is_file() {
        return TableLoadState::Invalid {
            reason: "快照路径不是普通文件（拒绝读取管道/目录/特殊设备）".to_string(),
        };
    }
    if md.len() > MAX_SNAPSHOT_BYTES {
        return TableLoadState::Invalid {
            reason: format!(
                "快照超过 {} KiB 上限（当前 {}）",
                MAX_SNAPSHOT_BYTES / 1024,
                format_bytes(md.len())
            ),
        };
    }
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return TableLoadState::Missing,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("无法打开快照文件：{e}"),
            }
        }
    };
    let mut buf = Vec::with_capacity((md.len() as usize).min(MAX_SNAPSHOT_BYTES as usize));
    if let Err(e) = file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut buf) {
        return TableLoadState::Invalid {
            reason: format!("读取快照失败：{e}"),
        };
    }
    if buf.len() as u64 > MAX_SNAPSHOT_BYTES {
        return TableLoadState::Invalid {
            reason: format!("快照超过 {} KiB 上限", MAX_SNAPSHOT_BYTES / 1024),
        };
    }
    let text = match String::from_utf8(buf) {
        Ok(t) => t,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("快照不是有效 UTF-8：{e}"),
            }
        }
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return TableLoadState::Invalid {
                reason: format!("JSON 解析失败：{e}"),
            }
        }
    };
    parse_snapshot_doc(&doc, now)
}

fn parse_snapshot_doc(doc: &Value, now: i64) -> TableLoadState {
    let Some(obj) = doc.as_object() else {
        return TableLoadState::Invalid {
            reason: "快照根节点必须为 JSON 对象".to_string(),
        };
    };
    let Some(version) = obj.get("version").and_then(Value::as_u64) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 version 字段（需为整数 1）".to_string(),
        };
    };
    if version != 1 {
        return TableLoadState::Invalid {
            reason: format!("不支持的快照版本 version={version}（当前仅支持 1）"),
        };
    }
    let Some(updated_raw) = obj.get("updatedAt").and_then(Value::as_str) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 updatedAt（需为 RFC3339 时间字符串）".to_string(),
        };
    };
    let Some(updated_epoch) = parse_rfc3339_str(updated_raw) else {
        return TableLoadState::Invalid {
            reason: format!("无法解析 updatedAt='{updated_raw}'（需为 RFC3339）"),
        };
    };
    let Some(summary_raw) = obj.get("summary").and_then(Value::as_str) else {
        return TableLoadState::Invalid {
            reason: "缺少或非法的 summary 字段（需为字符串）".to_string(),
        };
    };
    let stale_after_seconds = match obj.get("staleAfterSeconds") {
        None | Some(Value::Null) => DEFAULT_STALE_AFTER_SECONDS,
        Some(v) => match v.as_i64() {
            Some(n) if n >= 0 => n,
            _ => {
                return TableLoadState::Invalid {
                    reason: "staleAfterSeconds 必须为非负整数".to_string(),
                }
            }
        },
    };
    let mut alerts = Vec::new();
    match obj.get("alerts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for item in arr {
                let Some(ao) = item.as_object() else {
                    continue;
                };
                let id = ao
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let sev = ao
                    .get("severity")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let msg = ao
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let next = ao
                    .get("next")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                // P7: skip incomplete or unknown-severity alert entries rather than crashing
                if id.is_empty()
                    || msg.is_empty()
                    || next.is_empty()
                    || !matches!(sev, "high" | "normal")
                {
                    continue;
                }
                let work_id = ao
                    .get("workId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let detail_path = ao
                    .get("detailPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let cooldown_seconds = ao
                    .get("cooldownSeconds")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0);
                alerts.push(TableAlert {
                    id: id.to_string(),
                    severity: sev.to_string(),
                    message: msg.to_string(),
                    next: next.to_string(),
                    work_id,
                    detail_path,
                    cooldown_seconds,
                });
            }
        }
        Some(_) => {
            return TableLoadState::Invalid {
                reason: "alerts 字段必须为数组".to_string(),
            }
        }
    }

    let mut rows = Vec::new();
    match obj.get("rows") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for (idx, item) in arr.iter().enumerate() {
                let Some(ro) = item.as_object() else {
                    return TableLoadState::Invalid {
                        reason: format!("rows[{idx}] 必须为对象"),
                    };
                };
                let id = ro
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if id.is_empty() {
                    return TableLoadState::Invalid {
                        reason: format!("rows[{idx}].id 不能为空"),
                    };
                }
                let state = ro
                    .get("state")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !VALID_ROW_STATES.contains(&state) {
                    return TableLoadState::Invalid {
                        reason: format!(
                            "rows[{idx}].state='{state}' 非法（允许：{}）",
                            VALID_ROW_STATES.join("|")
                        ),
                    };
                }
                let title = ro
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let focus = ro
                    .get("focus")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let next = ro
                    .get("next")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let work_id = ro
                    .get("workId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let detail = ro
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(clip_detail)
                    .filter(|s| !s.is_empty());
                let detail_path = ro
                    .get("detailPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                rows.push(TableRow {
                    id: id.to_string(),
                    title,
                    state: state.to_string(),
                    focus,
                    next,
                    work_id,
                    detail,
                    detail_path,
                });
            }
        }
        Some(_) => {
            return TableLoadState::Invalid {
                reason: "rows 字段必须为数组".to_string(),
            }
        }
    }

    let age_seconds = (now - updated_epoch).max(0);
    let is_stale = stale_after_seconds > 0 && (now - updated_epoch) > stale_after_seconds;

    TableLoadState::Ok(TableSnapshot {
        version,
        updated_at: updated_raw.trim().to_string(),
        updated_epoch,
        stale_after_seconds,
        age_seconds,
        is_stale,
        summary: summary_raw.trim().to_string(),
        alerts,
        rows,
    })
}

pub fn load_repo_tables_readonly(repo_root: &Path, now: i64) -> Vec<LoadedTable> {
    let configs = load_repo_tables_config(repo_root);
    if configs.is_empty() {
        return Vec::new();
    }
    let repo_key = owner_drop::canonical_repo_key(&repo_root.to_string_lossy());
    let repo_label = Path::new(&repo_key)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&repo_key)
        .to_string();
    let canon_root = PathBuf::from(&repo_key);
    configs
        .into_iter()
        .map(|cfg| {
            let resolved_path = resolve_snapshot_path(&canon_root, &cfg.snapshot_path);
            let state = load_snapshot_readonly(&resolved_path, now);
            LoadedTable {
                repo_root: canon_root.clone(),
                repo_key: repo_key.clone(),
                repo_label: repo_label.clone(),
                config: cfg,
                resolved_path,
                state,
            }
        })
        .collect()
}

pub fn collect_target_repos(
    state: &Path,
    work_items: &[WorkItem],
    current_repo: Option<&Path>,
    extra_repos: &[PathBuf],
) -> Vec<PathBuf> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(p) = current_repo {
        let k = owner_drop::canonical_repo_key(&p.to_string_lossy());
        if !k.is_empty() {
            set.insert(k);
        }
    }
    for p in extra_repos {
        let k = owner_drop::canonical_repo_key(&p.to_string_lossy());
        if !k.is_empty() {
            set.insert(k);
        }
    }
    for w in work_items {
        if w.state == "done" {
            continue;
        }
        let k = owner_drop::canonical_repo_key(&w.repo);
        if !k.is_empty() {
            set.insert(k);
        }
        for r in &w.repos {
            let rk = owner_drop::canonical_repo_key(r);
            if !rk.is_empty() {
                set.insert(rk);
            }
        }
    }
    // Registered repos in `<state>/repos.json`
    let repos_doc = json(state.join("repos.json"));
    if let Some(arr) = repos_doc.as_array() {
        for item in arr {
            if let Some(p) = item.as_str() {
                let k = owner_drop::canonical_repo_key(p);
                if !k.is_empty() {
                    set.insert(k);
                }
            }
        }
    } else if let Some(inner) = repos_doc.get("repos").and_then(Value::as_object) {
        for (k_raw, entry) in inner {
            let repo_str = s(entry, "repo");
            let candidate = if !repo_str.is_empty() {
                repo_str.to_string()
            } else {
                let runs_str = s(entry, "runs");
                if !runs_str.is_empty() {
                    let rdir = Path::new(runs_str);
                    rdir.parent()
                        .and_then(Path::parent)
                        .and_then(Path::parent)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| runs_str.to_string())
                } else {
                    k_raw.clone()
                }
            };
            let k = owner_drop::canonical_repo_key(&candidate);
            if !k.is_empty() {
                set.insert(k);
            }
        }
    } else if let Some(map) = repos_doc.as_object() {
        for (k_raw, _) in map {
            let k = owner_drop::canonical_repo_key(k_raw);
            if !k.is_empty() {
                set.insert(k);
            }
        }
    }
    set.into_iter().map(PathBuf::from).collect()
}

pub fn inspect_repos_readonly(repos: &[PathBuf], now: i64) -> Vec<LoadedTable> {
    let mut out = Vec::new();
    for repo in repos {
        if repo.join(".delegate.json").is_file() {
            out.extend(load_repo_tables_readonly(repo, now));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Host-side cooldown & time-bounded snooze (`<state>/table-remind.json`)
// ---------------------------------------------------------------------------

pub fn remind_path(state: &Path) -> PathBuf {
    state.join("table-remind.json")
}

pub fn table_key(repo_key: &str, table_id: &str) -> String {
    format!("{repo_key}::{table_id}")
}

pub fn alert_key(repo_key: &str, table_id: &str, alert_id: &str) -> String {
    format!("{repo_key}::{table_id}::{alert_id}")
}

pub fn hook_token(table_id: &str, alert_id: &str) -> String {
    format!("table:{table_id}:{alert_id}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnoozeEntry {
    pub until: String,
    pub until_epoch: i64,
    pub reason: String,
    pub at: String,
}

impl SnoozeEntry {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let until = obj.get("until").and_then(Value::as_str)?.trim().to_string();
        let until_epoch = parse_rfc3339_str(&until)?;
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let at = obj
            .get("at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        Some(Self {
            until,
            until_epoch,
            reason,
            at,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "until": self.until,
            "reason": self.reason,
            "at": self.at,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct TableRemindState {
    pub reminded: BTreeMap<String, BTreeMap<String, i64>>,
    pub snoozes: BTreeMap<String, SnoozeEntry>,
}

impl TableRemindState {
    pub fn load(state: &Path) -> Self {
        let doc = json(remind_path(state));
        let mut reminded = BTreeMap::new();
        if let Some(rmap) = doc["reminded"].as_object() {
            for (k, v) in rmap {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                if let Some(inner) = v.as_object() {
                    let mut per_caller = BTreeMap::new();
                    for (ck, cv) in inner {
                        let c = ck.trim();
                        if c.is_empty() {
                            continue;
                        }
                        let ts = cv
                            .as_i64()
                            .or_else(|| cv.as_f64().map(|f| f as i64))
                            .or_else(|| cv.as_str().and_then(parse_rfc3339_str));
                        if let Some(t) = ts {
                            per_caller.insert(c.to_string(), t);
                        }
                    }
                    if !per_caller.is_empty() {
                        reminded.insert(kt.to_string(), per_caller);
                    }
                }
            }
        }
        let mut snoozes = BTreeMap::new();
        if let Some(smap) = doc["snoozes"].as_object() {
            for (k, v) in smap {
                let kt = k.trim();
                if kt.is_empty() {
                    continue;
                }
                if let Some(se) = SnoozeEntry::from_value(v) {
                    snoozes.insert(kt.to_string(), se);
                }
            }
        }
        Self { reminded, snoozes }
    }

    pub fn save(&self, state: &Path, now: i64) -> Res<()> {
        let _ = fs::create_dir_all(state);
        let cutoff = now - 7 * 86_400;
        let mut rroot = Map::new();
        for (k, per_caller) in &self.reminded {
            let mut inner = Map::new();
            for (ck, &ts) in per_caller {
                if ts >= cutoff {
                    inner.insert(
                        ck.clone(),
                        json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                    );
                }
            }
            if !inner.is_empty() {
                rroot.insert(k.clone(), Value::Object(inner));
            }
        }
        let mut sroot = Map::new();
        for (k, se) in &self.snoozes {
            if se.until_epoch > now {
                sroot.insert(k.clone(), se.to_json());
            }
        }
        let doc = json!({
            "reminded": Value::Object(rroot),
            "snoozes": Value::Object(sroot),
        });
        write_json(remind_path(state), &doc)
    }

    pub fn active_table_snooze(&self, repo_key: &str, table_id: &str, now: i64) -> Option<&SnoozeEntry> {
        let tk = table_key(repo_key, table_id);
        self.snoozes.get(&tk).filter(|s| s.until_epoch > now)
    }

    pub fn active_alert_snooze(
        &self,
        repo_key: &str,
        table_id: &str,
        alert_id: &str,
        now: i64,
    ) -> Option<&SnoozeEntry> {
        let ak = alert_key(repo_key, table_id, alert_id);
        self.snoozes
            .get(&ak)
            .filter(|s| s.until_epoch > now)
            .or_else(|| self.active_table_snooze(repo_key, table_id, now))
    }

    pub fn is_snoozed(&self, repo_key: &str, table_id: &str, alert_id: &str, now: i64) -> bool {
        self.active_alert_snooze(repo_key, table_id, alert_id, now)
            .is_some()
    }

    pub fn is_in_cooldown(
        &self,
        repo_key: &str,
        table_id: &str,
        alert_id: &str,
        caller_key: &str,
        cooldown_secs: i64,
        now: i64,
    ) -> bool {
        if cooldown_secs <= 0 {
            return false;
        }
        let ak = alert_key(repo_key, table_id, alert_id);
        self.reminded
            .get(&ak)
            .and_then(|m| m.get(caller_key))
            .is_some_and(|&last_ts| (now - last_ts) < cooldown_secs)
    }

    pub fn record_reminded(&mut self, full_alert_key: &str, caller_key: &str, now: i64) {
        self.reminded
            .entry(full_alert_key.to_string())
            .or_default()
            .insert(caller_key.to_string(), now);
    }

    /// Detect recently reminded alerts (<1h) whose table was freshly loaded and where the
    /// alert has now vanished from the snapshot; emit `close` hook attribution and prune
    /// the old reminder entry so a future recurrence is treated as fresh.
    pub fn reconcile_disappeared_alerts(
        &mut self,
        state: &Path,
        fresh_tables: &BTreeSet<String>,
        active_alerts: &BTreeSet<String>,
        now: i64,
    ) -> usize {
        if fresh_tables.is_empty() || self.reminded.is_empty() {
            return 0;
        }
        let mut resolved_keys: Vec<(String, String, String)> = Vec::new();
        for (full_key, callers) in &self.reminded {
            let mut parts = full_key.splitn(3, "::");
            let Some(rk) = parts.next() else { continue };
            let Some(tid) = parts.next() else { continue };
            let Some(aid) = parts.next() else { continue };
            let tk = table_key(rk, tid);
            if !fresh_tables.contains(&tk) || active_alerts.contains(full_key) {
                continue;
            }
            let recent = callers
                .values()
                .any(|&ts| ts <= now && (now - ts) <= HOOK_RESOLVE_WINDOW_SECS);
            if recent {
                resolved_keys.push((full_key.clone(), tid.to_string(), aid.to_string()));
            }
        }
        if resolved_keys.is_empty() {
            return 0;
        }
        let has_stop_log = crate::hook::stop_log_path(state).is_file();
        for (full_key, tid, aid) in &resolved_keys {
            self.reminded.remove(full_key);
            if has_stop_log {
                crate::hook::record_action_in(
                    state,
                    "close",
                    &[hook_token(tid, aid)],
                    None,
                    false,
                );
            }
        }
        let _ = self.save(state, now);
        resolved_keys.len()
    }
}

// ---------------------------------------------------------------------------
// Status & board --resume integration helpers
// ---------------------------------------------------------------------------

pub struct StatusTablesReport {
    pub warning_lines: Vec<String>,
    pub summary_json: Vec<Value>,
}

/// Strictly read-only, zero-subprocess summary for `delegate status`.
/// Produces zero warning lines when there are no active unsnoozed/unclaimed alerts and no
/// broken snapshots; missing and stale snapshots never produce alert noise.
pub fn inspect_for_status(
    state: &Path,
    repos: &[PathBuf],
    current_repo: Option<&Path>,
    work_items: &[WorkItem],
    now: i64,
) -> StatusTablesReport {
    let loaded = inspect_repos_readonly(repos, now);
    if loaded.is_empty() {
        return StatusTablesReport {
            warning_lines: Vec::new(),
            summary_json: Vec::new(),
        };
    }
    let remind = TableRemindState::load(state);
    let cur_key = current_repo
        .map(|p| owner_drop::canonical_repo_key(&p.to_string_lossy()))
        .unwrap_or_default();
    let work_by_id: HashMap<&str, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.as_str(), w))
        .collect();

    let mut warning_lines = Vec::new();
    let mut summary_json = Vec::new();

    for lt in &loaded {
        let is_current = cur_key.is_empty() || lt.repo_key == cur_key;
        let repo_prefix = if is_current || lt.repo_label.is_empty() {
            String::new()
        } else {
            format!("[{}] ", lt.repo_label)
        };
        summary_json.push(lt.to_summary_json());
        match &lt.state {
            TableLoadState::Missing => {}
            TableLoadState::Invalid { reason } => {
                warning_lines.push(format!(
                    "⚠ 外挂表 {repo_prefix}[{}] 快照解析失败（{}）",
                    lt.config.id,
                    clean_inline(reason)
                ));
            }
            TableLoadState::Ok(snap) => {
                if snap.is_stale {
                    continue;
                }
                for alert in &snap.alerts {
                    if remind.is_snoozed(&lt.repo_key, &lt.config.id, &alert.id, now) {
                        continue;
                    }
                    if let Some(ref wid) = alert.work_id {
                        if work_by_id
                            .get(wid.as_str())
                            .is_some_and(|w| w.active_claim_for_latest_or_item(now).is_some())
                        {
                            continue;
                        }
                    }
                    warning_lines.push(format!(
                        "⚠ 外挂表 {repo_prefix}[{}] {} · 下一步：{}",
                        lt.config.title,
                        clean_inline(&alert.message),
                        clean_inline(&alert.next)
                    ));
                }
            }
        }
    }

    StatusTablesReport {
        warning_lines,
        summary_json,
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn clean_inline(raw: &str) -> String {
    raw.replace(['\n', '\r'], " ").trim().to_string()
}

pub fn format_age_compact(secs: i64) -> String {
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

fn short_until_display(until_iso: &str) -> String {
    parse_rfc3339_str(until_iso)
        .map(|ts| format_epoch(ts, true, "%m-%d %H:%M"))
        .unwrap_or_else(|| until_iso.to_string())
}

fn row_state_priority(st: &str) -> u8 {
    match st {
        "attention" => 0,
        "ready" => 1,
        "verify" => 2,
        "active" => 3,
        "blocked" => 4,
        "deferred" => 5,
        "done" => 6,
        _ => 7,
    }
}

// ---------------------------------------------------------------------------
// Refresh command execution (explicit opt-in ONLY, default 15s timeout)
// ---------------------------------------------------------------------------

struct RefreshOutcome {
    table_id: String,
    ok: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    elapsed_ms: u64,
    stderr_tail: String,
    resolved_alerts: usize,
    summary_after: Option<String>,
    stale_after: Option<bool>,
}

impl RefreshOutcome {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.table_id,
            "ok": self.ok,
            "timedOut": self.timed_out,
            "elapsedMs": self.elapsed_ms,
            "resolvedAlerts": self.resolved_alerts,
        });
        if let Some(code) = self.exit_code {
            obj["exitCode"] = json!(code);
        }
        if !self.stderr_tail.is_empty() {
            obj["stderr"] = json!(self.stderr_tail);
        }
        if let Some(ref s) = self.summary_after {
            obj["summary"] = json!(s);
        }
        if let Some(st) = self.stale_after {
            obj["stale"] = json!(st);
        }
        obj
    }
}

fn run_refresh_for_table(
    repo_root: &Path,
    cfg: &TableConfig,
    state: &Path,
    timeout_secs: u64,
) -> Res<RefreshOutcome> {
    let Some(ref cmd_str) = cfg.refresh_cmd else {
        return Err(format!(
            "table '{}' has no refreshCmd configured in .delegate.json",
            cfg.id
        ));
    };
    let resolved = resolve_snapshot_path(repo_root, &cfg.snapshot_path);
    let now_before = epoch() as i64;
    let before_alerts: Vec<(String, Option<String>)> =
        match load_snapshot_readonly(&resolved, now_before) {
            TableLoadState::Ok(snap) => snap
                .alerts
                .into_iter()
                .map(|a| (a.id, a.work_id))
                .collect(),
            _ => Vec::new(),
        };

    let started = Instant::now();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", cmd_str])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn refreshCmd for '{}': {e}", cfg.id))?;
    let pid = child.id() as i32;
    let deadline = started + Duration::from_secs(timeout_secs.max(1));

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    killpg(pid, libc::SIGTERM);
                    thread::sleep(Duration::from_millis(100));
                    killpg(pid, libc::SIGKILL);
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break None,
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut stderr_buf = String::new();
    if let Some(se) = child.stderr.take() {
        let _ = se.take(4096).read_to_string(&mut stderr_buf);
    }
    let stderr_tail = stderr_buf
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();

    let exit_code = status.and_then(|s| s.code());
    let ok = !timed_out && exit_code == Some(0);

    let now_after = epoch() as i64;
    let after_state = load_snapshot_readonly(&resolved, now_after);
    let (after_alert_ids, summary_after, stale_after) = match &after_state {
        TableLoadState::Ok(snap) => (
            snap.alerts.iter().map(|a| a.id.as_str()).collect::<BTreeSet<_>>(),
            Some(snap.summary.clone()),
            Some(snap.is_stale),
        ),
        _ => (BTreeSet::new(), None, None),
    };

    let mut resolved_alerts = 0usize;
    if ok && matches!(after_state, TableLoadState::Ok(_)) {
        let repo_key = owner_drop::canonical_repo_key(&repo_root.to_string_lossy());
        let mut remind = TableRemindState::load(state);
        let mut remind_changed = false;
        let has_stop_log = crate::hook::stop_log_path(state).is_file();
        for (aid, wid) in &before_alerts {
            if !after_alert_ids.contains(aid.as_str()) {
                resolved_alerts += 1;
                if remind
                    .reminded
                    .remove(&alert_key(&repo_key, &cfg.id, aid))
                    .is_some()
                {
                    remind_changed = true;
                }
                if has_stop_log {
                    crate::hook::record_action_in(
                        state,
                        "close",
                        &[hook_token(&cfg.id, aid)],
                        wid.as_deref(),
                        false,
                    );
                }
            }
        }
        if remind_changed {
            let _ = remind.save(state, now_after);
        }
    }

    Ok(RefreshOutcome {
        table_id: cfg.id.clone(),
        ok,
        exit_code,
        timed_out,
        elapsed_ms,
        stderr_tail,
        resolved_alerts,
        summary_after,
        stale_after,
    })
}

// ---------------------------------------------------------------------------
// CLI entrypoint: `delegate table ...`
// ---------------------------------------------------------------------------

fn resolve_current_repo_for_cli() -> Option<PathBuf> {
    owner_drop::current_repo_fast()
}

pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return list_tables_cmd(&[]);
    };
    match first.as_str() {
        "refresh" => refresh_cmd(rest),
        "snooze" => snooze_cmd(rest),
        "--json" => list_tables_cmd(args),
        other if other.starts_with('-') => Err(unrecognized_arg(
            other,
            &["--json"],
            "delegate table [<id> [<row_id>]] [--all] [--state <态>] [--refresh] [--json] | refresh [<id>] | snooze <id>[:<alert_id>] --until <dur|ISO> --reason <text>",
        )),
        table_id => show_table_or_row_cmd(table_id, rest),
    }
}

fn list_tables_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = crate::output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            other => {
                return Err(unrecognized_arg(
                    other,
                    &["--json"],
                    "delegate table [--json]",
                ));
            }
        }
    }
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        if json_mode {
            println!("{}", json!({"repo": "", "tables": []}));
        } else {
            println!("当前不在 git 仓库中，未找到 .delegate.json 外挂表。");
        }
        return Ok(0);
    };
    let now = epoch() as i64;
    let loaded = load_repo_tables_readonly(&repo_root, now);
    let state = state_dir();
    let remind = TableRemindState::load(&state);

    if json_mode {
        let items: Vec<Value> = loaded
            .iter()
            .map(|lt| {
                let mut v = lt.to_summary_json();
                if let Some(sn) = remind.active_table_snooze(&lt.repo_key, &lt.config.id, now) {
                    v["snooze"] = sn.to_json();
                }
                v
            })
            .collect();
        println!(
            "{}",
            json!({
                "repo": owner_drop::canonical_repo_key(&repo_root.to_string_lossy()),
                "tables": items,
            })
        );
        return Ok(0);
    }

    if loaded.is_empty() {
        println!("当前仓库未配置外挂表（可在 .delegate.json 的 \"tables\" 中声明）。");
        return Ok(0);
    }
    println!("本仓外挂表（{} 张）：", loaded.len());
    for lt in &loaded {
        let sn = remind.active_table_snooze(&lt.repo_key, &lt.config.id, now);
        println!("  {}", lt.format_l0_line(true, sn));
    }
    Ok(0)
}

fn show_table_or_row_cmd(table_id: &str, args: &[String]) -> Res<i32> {
    let mut show_all = false;
    let mut state_filter: Option<String> = None;
    let mut do_refresh = false;
    let mut json_mode = crate::output::json_enabled();
    let mut row_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--all" => show_all = true,
            "--refresh" => do_refresh = true,
            "--json" => json_mode = true,
            "--state" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --state: expected a state name")?
                    }
                };
                if !VALID_ROW_STATES.contains(&raw.as_str()) {
                    return Err(format!(
                        "invalid --state '{raw}' (expected one of: {})",
                        VALID_ROW_STATES.join(", ")
                    ));
                }
                state_filter = Some(raw);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--all", "--state", "--refresh", "--json"],
                    "delegate table <id> [<row_id>] [--all] [--state <态>] [--refresh] [--json]",
                ));
            }
            _ => {
                if row_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                row_id = Some(a.clone());
            }
        }
        i += 1;
    }

    let repo_root = resolve_current_repo_for_cli()
        .ok_or("delegate table requires a git repository with .delegate.json")?;
    let configs = load_repo_tables_config(&repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
        if avail.is_empty() {
            return Err(format!(
                "unknown table '{table_id}' (no tables configured in .delegate.json)"
            ));
        }
        return Err(format!(
            "unknown table '{table_id}' (available: {})",
            avail.join(", ")
        ));
    };

    let state = state_dir();
    if do_refresh {
        let res = run_refresh_for_table(&repo_root, cfg, &state, DEFAULT_REFRESH_TIMEOUT_SECS)?;
        if !res.ok {
            let reason = if res.timed_out {
                format!("timed out after {DEFAULT_REFRESH_TIMEOUT_SECS}s")
            } else {
                format!(
                    "exited with {}{}",
                    res.exit_code.map_or("signal".to_string(), |c| c.to_string()),
                    if res.stderr_tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", res.stderr_tail)
                    }
                )
            };
            return Err(format!("refreshCmd failed for table '{}': {reason}", cfg.id));
        }
    }

    let now = epoch() as i64;
    let repo_key = owner_drop::canonical_repo_key(&repo_root.to_string_lossy());
    let repo_label = Path::new(&repo_key)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&repo_key)
        .to_string();
    let resolved_path = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    let load_state = load_snapshot_readonly(&resolved_path, now);
    let remind = TableRemindState::load(&state);

    if let Some(ref target_row_id) = row_id {
        return render_row_detail(
            cfg,
            &repo_key,
            &resolved_path,
            &load_state,
            target_row_id,
            json_mode,
        );
    }

    render_table_l1(
        cfg,
        &repo_key,
        &repo_label,
        &resolved_path,
        &load_state,
        &remind,
        now,
        show_all,
        state_filter.as_deref(),
        json_mode,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_table_l1(
    cfg: &TableConfig,
    repo_key: &str,
    repo_label: &str,
    resolved_path: &Path,
    load_state: &TableLoadState,
    remind: &TableRemindState,
    now: i64,
    show_all: bool,
    state_filter: Option<&str>,
    json_mode: bool,
) -> Res<i32> {
    let table_snooze = remind.active_table_snooze(repo_key, &cfg.id, now);
    match load_state {
        TableLoadState::Missing => {
            if json_mode {
                println!(
                    "{}",
                    json!({
                        "id": cfg.id,
                        "title": cfg.title,
                        "repo": repo_key,
                        "snapshotPath": cfg.snapshot_path,
                        "resolvedPath": resolved_path.to_string_lossy(),
                        "hook": cfg.hook.as_str(),
                        "status": "missing",
                    })
                );
            } else {
                println!(
                    "[{}] {} · 快照文件不存在：{}",
                    cfg.id,
                    cfg.title,
                    resolved_path.display()
                );
                if cfg.refresh_cmd.is_some() {
                    println!("刷新：delegate table refresh {}", cfg.id);
                }
            }
            Ok(0)
        }
        TableLoadState::Invalid { reason } => {
            if json_mode {
                println!(
                    "{}",
                    json!({
                        "id": cfg.id,
                        "title": cfg.title,
                        "repo": repo_key,
                        "snapshotPath": cfg.snapshot_path,
                        "resolvedPath": resolved_path.to_string_lossy(),
                        "hook": cfg.hook.as_str(),
                        "status": "invalid",
                        "error": reason,
                    })
                );
            } else {
                println!("⚠ 外挂表 [{}] 快照异常（{}）", cfg.id, clean_inline(reason));
                println!("路径：{}", resolved_path.display());
                if cfg.refresh_cmd.is_some() {
                    println!("刷新：delegate table refresh {}", cfg.id);
                }
            }
            Ok(0)
        }
        TableLoadState::Ok(snap) => {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for st in VALID_ROW_STATES {
                counts.insert(st, 0);
            }
            for r in &snap.rows {
                if let Some(c) = counts.get_mut(r.state.as_str()) {
                    *c += 1;
                }
            }

            let mut indexed_rows: Vec<(usize, &TableRow)> =
                snap.rows.iter().enumerate().collect();
            indexed_rows.sort_by(|a, b| {
                row_state_priority(&a.1.state)
                    .cmp(&row_state_priority(&b.1.state))
                    .then_with(|| a.0.cmp(&b.0))
            });

            let visible: Vec<&TableRow> = indexed_rows
                .into_iter()
                .map(|(_, r)| r)
                .filter(|r| {
                    if let Some(sf) = state_filter {
                        r.state == sf
                    } else if show_all {
                        true
                    } else {
                        !matches!(r.state.as_str(), "blocked" | "deferred" | "done")
                    }
                })
                .collect();

            if json_mode {
                let alerts_json: Vec<Value> = snap
                    .alerts
                    .iter()
                    .map(|a| {
                        let mut v = a.to_json();
                        if let Some(sn) =
                            remind.active_alert_snooze(repo_key, &cfg.id, &a.id, now)
                        {
                            v["snooze"] = sn.to_json();
                        }
                        v
                    })
                    .collect();
                let mut doc = json!({
                    "id": cfg.id,
                    "title": cfg.title,
                    "repo": repo_key,
                    "snapshotPath": cfg.snapshot_path,
                    "resolvedPath": resolved_path.to_string_lossy(),
                    "hook": cfg.hook.as_str(),
                    "status": if snap.is_stale { "stale" } else { "ok" },
                    "version": snap.version,
                    "updatedAt": snap.updated_at,
                    "staleAfterSeconds": snap.stale_after_seconds,
                    "ageSeconds": snap.age_seconds,
                    "stale": snap.is_stale,
                    "summary": snap.summary,
                    "alerts": alerts_json,
                    "rows": visible.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
                    "totalRows": snap.rows.len(),
                    "counts": counts,
                });
                if let Some(ref cmd) = cfg.refresh_cmd {
                    doc["refreshCmd"] = json!(cmd);
                }
                if let Some(sn) = table_snooze {
                    doc["snooze"] = sn.to_json();
                }
                println!("{doc}");
                return Ok(0);
            }

            let updated_hm = format_epoch(snap.updated_epoch, true, "%H:%M");
            let summary_text = if snap.summary.is_empty() {
                format!("共 {} 行", snap.rows.len())
            } else {
                clean_inline(&snap.summary)
            };
            let stale_tag = if snap.is_stale {
                let age = format_age_compact(snap.age_seconds);
                if cfg.refresh_cmd.is_some() {
                    format!("（快照过旧 {age} · 刷新：delegate table refresh {}）", cfg.id)
                } else {
                    format!("（快照过旧 {age}）")
                }
            } else {
                format!("（更新于 {updated_hm}）")
            };
            println!(
                "[{}] {} · {summary_text}{stale_tag}",
                cfg.id, cfg.title
            );
            if let Some(sn) = table_snooze {
                println!(
                    "已整表暂缓至 {}（{}）",
                    short_until_display(&sn.until),
                    clean_inline(&sn.reason)
                );
            }

            if !snap.alerts.is_empty() {
                for a in &snap.alerts {
                    let snooze_tag = remind
                        .active_alert_snooze(repo_key, &cfg.id, &a.id, now)
                        .map(|sn| format!(" [已暂缓至 {}]", short_until_display(&sn.until)))
                        .unwrap_or_default();
                    let stale_muted = if snap.is_stale { " [过旧已静默]" } else { "" };
                    let wid_tag = a
                        .work_id
                        .as_deref()
                        .map(|w| format!(" [{w}]"))
                        .unwrap_or_default();
                    println!(
                        "⚠ [{}] ({}){wid_tag} {} · 下一步：{}{snooze_tag}{stale_muted}",
                        a.severity,
                        a.id,
                        clean_inline(&a.message),
                        clean_inline(&a.next)
                    );
                }
            }

            let term_w = work::detect_terminal_width();
            if visible.is_empty() {
                println!("（当前无可见行）");
            } else {
                for r in &visible {
                    println!(
                        "{}",
                        work::format_compact_table_row(
                            &r.id,
                            repo_label,
                            &clean_inline(&r.title),
                            &r.state,
                            &clean_inline(&r.focus),
                            &clean_inline(&r.next),
                            term_w,
                        )
                    );
                }
            }

            if !show_all && state_filter.is_none() {
                let mut folded = Vec::new();
                for (st, label) in [
                    ("blocked", "等待"),
                    ("deferred", "暂缓"),
                    ("done", "已完成"),
                ] {
                    let c = counts.get(st).copied().unwrap_or(0);
                    if c > 0 {
                        folded.push(format!("{label} {c}"));
                    }
                }
                if !folded.is_empty() {
                    println!(
                        "已折叠：{}（查看全部：delegate table {} --all）",
                        folded.join(" · "),
                        cfg.id
                    );
                }
            }

            let mut footer = vec![
                format!("详情：delegate table {} <行ID>", cfg.id),
                format!("全部：delegate table {} --all", cfg.id),
            ];
            if cfg.refresh_cmd.is_some() {
                footer.push(format!("刷新：delegate table refresh {}", cfg.id));
            }
            println!("{}", footer.join(" · "));
            Ok(0)
        }
    }
}

fn render_row_detail(
    cfg: &TableConfig,
    repo_key: &str,
    resolved_path: &Path,
    load_state: &TableLoadState,
    target_row_id: &str,
    json_mode: bool,
) -> Res<i32> {
    let snap = match load_state {
        TableLoadState::Ok(s) => s,
        TableLoadState::Missing => {
            return Err(format!(
                "table '{}' snapshot not found: {}",
                cfg.id,
                resolved_path.display()
            ));
        }
        TableLoadState::Invalid { reason } => {
            return Err(format!("table '{}' snapshot invalid: {reason}", cfg.id));
        }
    };
    let Some(row) = snap.rows.iter().find(|r| r.id == target_row_id) else {
        let preview: Vec<&str> = snap.rows.iter().take(6).map(|r| r.id.as_str()).collect();
        if preview.is_empty() {
            return Err(format!(
                "row '{target_row_id}' not found in table '{}' (table has no rows)",
                cfg.id
            ));
        }
        return Err(format!(
            "row '{target_row_id}' not found in table '{}' (rows: {})",
            cfg.id,
            preview.join(", ")
        ));
    };

    if json_mode {
        println!(
            "{}",
            json!({
                "tableId": cfg.id,
                "tableTitle": cfg.title,
                "repo": repo_key,
                "updatedAt": snap.updated_at,
                "stale": snap.is_stale,
                "row": row.to_json(),
            })
        );
        return Ok(0);
    }

    println!("[{}/{}] {}", cfg.id, row.id, clean_inline(&row.title));
    println!("状态：{}", row.state);
    if !row.focus.is_empty() {
        println!("焦点：{}", clean_inline(&row.focus));
    }
    if !row.next.is_empty() {
        println!("下一步：{}", clean_inline(&row.next));
    }
    if let Some(ref wid) = row.work_id {
        println!("关联工作项：{wid}");
    }
    if let Some(ref det) = row.detail {
        println!("详情：\n{det}");
    }
    if let Some(ref dp) = row.detail_path {
        println!("原文：{dp}");
    }
    if snap.is_stale {
        let age = format_age_compact(snap.age_seconds);
        if cfg.refresh_cmd.is_some() {
            println!(
                "（快照过旧 {age} · 刷新：delegate table refresh {}）",
                cfg.id
            );
        } else {
            println!("（快照过旧 {age}）");
        }
    }
    Ok(0)
}

fn refresh_cmd(args: &[String]) -> Res<i32> {
    let mut target_id: Option<String> = None;
    let mut timeout_secs = DEFAULT_REFRESH_TIMEOUT_SECS;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--timeout" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --timeout: expected seconds")?
                    }
                };
                let secs = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout '{raw}' (expected positive integer seconds)"))?;
                if secs == 0 {
                    return Err("--timeout must be >= 1".into());
                }
                timeout_secs = secs;
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--timeout", "--json"],
                    "delegate table refresh [<id>] [--timeout SECS] [--json]",
                ));
            }
            _ => {
                if target_id.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                target_id = Some(a.clone());
            }
        }
        i += 1;
    }

    let repo_root = resolve_current_repo_for_cli()
        .ok_or("delegate table refresh requires a git repository with .delegate.json")?;
    let configs = load_repo_tables_config(&repo_root);
    if configs.is_empty() {
        return Err("no tables configured in .delegate.json".into());
    }

    let targets: Vec<&TableConfig> = if let Some(ref tid) = target_id {
        let Some(cfg) = configs.iter().find(|c| &c.id == tid) else {
            let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
            return Err(format!(
                "unknown table '{tid}' (available: {})",
                avail.join(", ")
            ));
        };
        if cfg.refresh_cmd.is_none() {
            return Err(format!(
                "table '{tid}' has no refreshCmd configured in .delegate.json"
            ));
        }
        vec![cfg]
    } else {
        configs.iter().filter(|c| c.refresh_cmd.is_some()).collect()
    };

    if targets.is_empty() {
        if json_mode {
            println!("{}", json!({"refreshed": []}));
        } else {
            println!("当前仓库外挂表均未配置 refreshCmd，无需刷新。");
        }
        return Ok(0);
    }

    let state = state_dir();
    let mut outcomes = Vec::new();
    let mut any_failed = false;
    for cfg in targets {
        let res = run_refresh_for_table(&repo_root, cfg, &state, timeout_secs)?;
        if !res.ok {
            any_failed = true;
        }
        outcomes.push(res);
    }

    if json_mode {
        println!(
            "{}",
            json!({
                "ok": !any_failed,
                "refreshed": outcomes.iter().map(RefreshOutcome::to_json).collect::<Vec<_>>(),
            })
        );
    } else {
        for r in &outcomes {
            if r.ok {
                let sum = r
                    .summary_after
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" · {}", clean_inline(s)))
                    .unwrap_or_default();
                let res_note = if r.resolved_alerts > 0 {
                    format!(" · 已消警 {}", r.resolved_alerts)
                } else {
                    String::new()
                };
                println!("[{}] 刷新成功（{}ms）{sum}{res_note}", r.table_id, r.elapsed_ms);
            } else if r.timed_out {
                println!(
                    "[{}] 刷新超时（{}s）",
                    r.table_id, timeout_secs
                );
            } else {
                let detail = if r.stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("：{}", r.stderr_tail)
                };
                println!(
                    "[{}] 刷新失败（exit {}）{detail}",
                    r.table_id,
                    r.exit_code.map_or("?".to_string(), |c| c.to_string())
                );
            }
        }
    }

    Ok(if any_failed { 1 } else { 0 })
}

fn snooze_cmd(args: &[String]) -> Res<i32> {
    let mut target: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut reason_raw: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--until" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --until: expected duration or ISO time")?
                    }
                };
                until_raw = Some(raw);
            }
            "--reason" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected text")?
                    }
                };
                reason_raw = Some(raw);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--until", "--reason", "--json"],
                    "delegate table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason \"<原因>\" [--json]",
                ));
            }
            _ => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument '{a}'"));
                }
                target = Some(a.clone());
            }
        }
        i += 1;
    }

    let raw_target = target.ok_or(
        "usage: delegate table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason \"<原因>\"",
    )?;
    let (table_id, alert_id) = match raw_target.split_once(':') {
        Some((t, a)) => {
            if t.trim().is_empty() || a.trim().is_empty() {
                return Err(format!(
                    "invalid snooze target '{raw_target}' (expected <table_id> or <table_id>:<alert_id>)"
                ));
            }
            (t.trim().to_string(), Some(a.trim().to_string()))
        }
        None => (raw_target.trim().to_string(), None),
    };
    let until_spec = until_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(format!(
            "table snooze requires --until <4h|24h|ISO> (permanent ack is not supported; e.g. delegate table snooze {raw_target} --until 4h --reason \"…\")"
        ))?;
    let reason = reason_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(format!(
            "table snooze requires --reason \"<原因>\" (e.g. delegate table snooze {raw_target} --until 4h --reason \"维护窗口\")"
        ))?;

    let repo_root = resolve_current_repo_for_cli()
        .ok_or("delegate table snooze requires a git repository with .delegate.json")?;
    let configs = load_repo_tables_config(&repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        let avail: Vec<&str> = configs.iter().map(|c| c.id.as_str()).collect();
        if avail.is_empty() {
            return Err(format!(
                "unknown table '{table_id}' (no tables configured in .delegate.json)"
            ));
        }
        return Err(format!(
            "unknown table '{table_id}' (available: {})",
            avail.join(", ")
        ));
    };

    let now = epoch() as i64;
    let until_iso = work::parse_time_spec(until_spec, now)?;
    let until_epoch = parse_rfc3339_str(&until_iso)
        .ok_or_else(|| format!("failed to parse resolved timestamp '{until_iso}'"))?;
    if until_epoch <= now {
        return Err(format!(
            "--until '{until_spec}' ({until_iso}) must be in the future"
        ));
    }

    let state = state_dir();
    let repo_key = owner_drop::canonical_repo_key(&repo_root.to_string_lossy());
    let key = match alert_id.as_deref() {
        Some(aid) => alert_key(&repo_key, &table_id, aid),
        None => table_key(&repo_key, &table_id),
    };
    let entry = SnoozeEntry {
        until: until_iso.clone(),
        until_epoch,
        reason: reason.to_string(),
        at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
    };
    let mut remind = TableRemindState::load(&state);
    remind.snoozes.insert(key, entry);
    remind.save(&state, now)?;

    // Record hook attribution (`defer`) so `delegate hook stats` credits this snooze.
    let mut tokens: Vec<String> = Vec::new();
    let mut matched_work_id: Option<String> = None;
    let resolved = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    if let Some(ref aid) = alert_id {
        tokens.push(hook_token(&table_id, aid));
        if let TableLoadState::Ok(snap) = load_snapshot_readonly(&resolved, now) {
            if let Some(a) = snap.alerts.iter().find(|a| &a.id == aid) {
                matched_work_id = a.work_id.clone();
            }
        }
    } else {
        tokens.push(format!("table:{table_id}:"));
        if let TableLoadState::Ok(snap) = load_snapshot_readonly(&resolved, now) {
            for a in &snap.alerts {
                let tok = hook_token(&table_id, &a.id);
                if !tokens.contains(&tok) {
                    tokens.push(tok);
                }
                if matched_work_id.is_none() {
                    matched_work_id = a.work_id.clone();
                }
            }
        }
    }
    crate::hook::record_action("defer", &tokens, matched_work_id.as_deref(), false);

    if json_mode {
        let mut out = json!({
            "ok": true,
            "tableId": table_id,
            "repo": repo_key,
            "until": until_iso,
            "reason": reason,
        });
        if let Some(ref aid) = alert_id {
            out["alertId"] = json!(aid);
        }
        println!("{out}");
    } else {
        let label = match alert_id.as_deref() {
            Some(aid) => format!("{table_id}:{aid}"),
            None => table_id,
        };
        println!(
            "已暂缓外挂表告警 [{label}] 至 {}（原因：{reason}）",
            short_until_display(&until_iso)
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Completion helpers (read-only, zero-subprocess)
// ---------------------------------------------------------------------------

pub fn list_current_repo_table_ids_for_completion() -> Vec<String> {
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        return Vec::new();
    };
    load_repo_tables_config(&repo_root)
        .into_iter()
        .map(|c| c.id)
        .collect()
}

pub fn list_current_repo_row_ids_for_completion(table_id: &str) -> Vec<String> {
    let Some(repo_root) = resolve_current_repo_for_cli() else {
        return Vec::new();
    };
    let configs = load_repo_tables_config(&repo_root);
    let Some(cfg) = configs.iter().find(|c| c.id == table_id) else {
        return Vec::new();
    };
    let resolved = resolve_snapshot_path(&repo_root, &cfg.snapshot_path);
    match load_snapshot_readonly(&resolved, epoch() as i64) {
        TableLoadState::Ok(snap) => snap.rows.into_iter().map(|r| r.id).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delegate-tables-test-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_tables_config_enforces_schema_and_limits() {
        // Valid minimal + full
        let valid = json!([
            {
                "id": "gpu-queue",
                "title": "GPU 训练队列",
                "snapshotPath": ".local/run/training-queue-state.json",
                "refreshCmd": "uv run python scripts/train_queue.py sync-snapshot",
                "hook": "high"
            },
            {
                "id": "release_01",
                "title": "发版表",
                "snapshotPath": "~/cache/release.json"
            }
        ]);
        validate_tables_config(Some(&valid)).unwrap();
        let parsed = parse_tables_config(Some(&valid));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].hook, HookLevel::High);
        assert_eq!(parsed[1].hook, HookLevel::Normal); // default is normal

        // Invalid ID (uppercase / too long / reserved / duplicate)
        assert!(validate_tables_config(Some(&json!([
            {"id": "GPU", "title": "t", "snapshotPath": "a.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "refresh", "title": "t", "snapshotPath": "a.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "a", "title": "t1", "snapshotPath": "a.json"},
            {"id": "a", "title": "t2", "snapshotPath": "b.json"}
        ])))
        .is_err());

        // Traversal rejected in relative and ~/ paths
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "../secret.json"}
        ])))
        .is_err());
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "~/../etc/passwd"}
        ])))
        .is_err());

        // Unknown field rejected
        assert!(validate_tables_config(Some(&json!([
            {"id": "t1", "title": "t", "snapshotPath": "a.json", "extra": 1}
        ])))
        .is_err());

        // >8 tables rejected
        let nine: Vec<Value> = (0..9)
            .map(|i| json!({"id": format!("t{i}"), "title": "t", "snapshotPath": "a.json"}))
            .collect();
        assert!(validate_tables_config(Some(&Value::Array(nine))).is_err());
    }

    #[test]
    fn load_snapshot_readonly_handles_missing_invalid_oversized_fifo_and_stale() {
        let dir = temp_dir("snapshot-safety");
        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();

        // 1. Missing file
        assert_eq!(
            load_snapshot_readonly(&dir.join("absent.json"), now),
            TableLoadState::Missing
        );

        // 2. Directory instead of file -> Invalid
        let sub = dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        assert!(matches!(
            load_snapshot_readonly(&sub, now),
            TableLoadState::Invalid { .. }
        ));

        // 3. FIFO named pipe -> rejected BEFORE open (never blocks!)
        #[cfg(unix)]
        {
            let fifo = dir.join("trap.fifo");
            let cpath = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed");
            let st = load_snapshot_readonly(&fifo, now);
            assert!(
                matches!(st, TableLoadState::Invalid { .. }),
                "FIFO must be rejected as Invalid without blocking, got {st:?}"
            );
        }

        // 4. Oversized file (> 256 KiB) -> Invalid
        let big = dir.join("big.json");
        fs::write(&big, vec![b' '; (MAX_SNAPSHOT_BYTES + 10) as usize]).unwrap();
        assert!(matches!(
            load_snapshot_readonly(&big, now),
            TableLoadState::Invalid { .. }
        ));

        // 5. Unsupported version -> Invalid
        let bad_ver = dir.join("v2.json");
        write_json(
            &bad_ver,
            &json!({"version": 2, "updatedAt": "2026-12-01T20:15:00Z", "summary": "x"}),
        )
        .unwrap();
        assert!(matches!(
            load_snapshot_readonly(&bad_ver, now),
            TableLoadState::Invalid { .. }
        ));

        // 6. Invalid row state -> Invalid
        let bad_row = dir.join("bad_row.json");
        write_json(
            &bad_row,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:15:00Z",
                "summary": "x",
                "rows": [{"id": "T1", "title": "a", "state": "running", "focus": "", "next": ""}]
            }),
        )
        .unwrap();
        assert!(matches!(
            load_snapshot_readonly(&bad_row, now),
            TableLoadState::Invalid { .. }
        ));

        // 7. Valid fresh snapshot & stale snapshot & staleAfterSeconds=0
        let fresh = dir.join("fresh.json");
        write_json(
            &fresh,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:10:00Z",
                "staleAfterSeconds": 900,
                "summary": "在训 1 · 待训 3",
                "alerts": [
                    {
                        "id": "a1",
                        "severity": "high",
                        "message": "8.18 空卡",
                        "next": "uv run dispatch",
                        "workId": "W416"
                    },
                    {
                        "id": "bad-missing-next",
                        "severity": "high",
                        "message": "缺下一步",
                        "next": ""
                    }
                ],
                "rows": [
                    {
                        "id": "T042",
                        "title": "qwen3-rerank",
                        "state": "ready",
                        "focus": "P0",
                        "next": "uv run dispatch T042",
                        "detail": "x".repeat(1200),
                        "detailPath": "configs/t042.yaml"
                    }
                ]
            }),
        )
        .unwrap();
        let TableLoadState::Ok(snap) = load_snapshot_readonly(&fresh, now) else {
            panic!("expected Ok snapshot");
        };
        assert!(!snap.is_stale);
        assert_eq!(snap.alerts.len(), 1); // malformed alert skipped
        assert_eq!(snap.alerts[0].id, "a1");
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snap.rows[0].detail.as_deref().unwrap().chars().count(), MAX_DETAIL_CHARS);

        // Stale when evaluated 20m later (>900s)
        let TableLoadState::Ok(stale_snap) = load_snapshot_readonly(&fresh, now + 400) else {
            panic!("expected Ok stale snapshot");
        };
        assert!(stale_snap.is_stale);

        // staleAfterSeconds = 0 never expires
        let eternal = dir.join("eternal.json");
        write_json(
            &eternal,
            &json!({
                "version": 1,
                "updatedAt": "2020-01-01T00:00:00Z",
                "staleAfterSeconds": 0,
                "summary": "static"
            }),
        )
        .unwrap();
        let TableLoadState::Ok(eternal_snap) = load_snapshot_readonly(&eternal, now) else {
            panic!("expected Ok eternal snapshot");
        };
        assert!(!eternal_snap.is_stale);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_remind_state_persists_cooldown_snooze_and_disappearance_attribution() {
        let dir = temp_dir("remind");
        let state = dir.join("state");
        fs::create_dir_all(&state).unwrap();
        let now = epoch() as i64;

        let mut st = TableRemindState::default();
        let ak = alert_key("/repo/a", "gpu-queue", "idle-1");
        st.record_reminded(&ak, "caller-1", now - 300);
        st.snoozes.insert(
            table_key("/repo/a", "other"),
            SnoozeEntry {
                until: format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
                until_epoch: now + 3600,
                reason: "维护".into(),
                at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
            },
        );
        st.save(&state, now).unwrap();

        let mut loaded = TableRemindState::load(&state);
        assert!(loaded.is_in_cooldown("/repo/a", "gpu-queue", "idle-1", "caller-1", 1800, now));
        assert!(!loaded.is_in_cooldown("/repo/a", "gpu-queue", "idle-1", "caller-1", 100, now));
        assert!(loaded.is_snoozed("/repo/a", "other", "any-alert", now));
        assert!(!loaded.is_snoozed("/repo/a", "other", "any-alert", now + 4000));

        // When stop-hook.jsonl exists and alert disappears from fresh table -> records `close`
        fs::write(
            crate::hook::stop_log_path(&state),
            format!(
                "{{\"ts\":\"{}\",\"hook\":\"table\",\"runs\":\"table:gpu-queue:idle-1\",\"runIds\":[\"table:gpu-queue:idle-1\"]}}\n",
                format_epoch(now - 300, false, "%Y-%m-%dT%H:%M:%SZ")
            ),
        )
        .unwrap();
        let mut fresh_tables = BTreeSet::new();
        fresh_tables.insert(table_key("/repo/a", "gpu-queue"));
        let active_alerts = BTreeSet::new();
        let n = loaded.reconcile_disappeared_alerts(&state, &fresh_tables, &active_alerts, now);
        assert_eq!(n, 1);

        let stats = crate::hook::compute_stats(&state, None);
        assert_eq!(stats["byHook"]["table"], 1);
        assert_eq!(stats["outcomes"]["closed"], 1);
        assert_eq!(stats["outcomes"]["ignored"], 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_for_status_is_silent_when_clean_stale_snoozed_or_claimed_and_warns_on_active_or_broken() {
        let dir = temp_dir("status-report");
        let state = dir.join("state");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(repo.join(".local/run")).unwrap();
        let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();

        write_json(
            repo.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "gpu-queue",
                        "title": "GPU 队列",
                        "snapshotPath": ".local/run/gpu.json",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        let snap_path = repo.join(".local/run/gpu.json");
        let repos = vec![repo.clone()];

        // 1. Missing snapshot -> zero warning lines
        let r_missing = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_missing.warning_lines.is_empty());
        assert_eq!(r_missing.summary_json.len(), 1);
        assert_eq!(r_missing.summary_json[0]["status"], "missing");

        // 2. Healthy snapshot without alerts -> zero warning lines
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "summary": "在训 1",
                "alerts": []
            }),
        )
        .unwrap();
        let r_clean = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_clean.warning_lines.is_empty());

        // 3. Active alert -> 1 ⚠ warning line
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": "2026-12-01T20:18:00Z",
                "staleAfterSeconds": 600,
                "summary": "空卡",
                "alerts": [{
                    "id": "idle-0",
                    "severity": "high",
                    "message": "8.18 空闲",
                    "next": "uv run dispatch",
                    "workId": "W416"
                }]
            }),
        )
        .unwrap();
        let r_active = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert_eq!(r_active.warning_lines.len(), 1);
        assert!(r_active.warning_lines[0].starts_with("⚠ "));
        assert!(r_active.warning_lines[0].contains("8.18 空闲"));

        // 4. Stale snapshot -> suppresses alert warning
        let r_stale = inspect_for_status(&state, &repos, Some(&repo), &[], now + 1000);
        assert!(r_stale.warning_lines.is_empty());

        // 5. Claimed workId -> suppresses alert warning
        let mut claimed_w = WorkItem::default();
        claimed_w.id = "W416".into();
        claimed_w.state = "active".into();
        claimed_w.claim_note = "手动排障".into();
        claimed_w.claim_at = format_epoch(now - 60, false, "%Y-%m-%dT%H:%M:%SZ");
        claimed_w.claim_until = format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ");
        let r_claimed = inspect_for_status(&state, &repos, Some(&repo), &[claimed_w], now);
        assert!(r_claimed.warning_lines.is_empty());

        // 6. Snoozed alert -> suppresses alert warning
        let repo_key = owner_drop::canonical_repo_key(&repo.to_string_lossy());
        let mut rem = TableRemindState::default();
        rem.snoozes.insert(
            alert_key(&repo_key, "gpu-queue", "idle-0"),
            SnoozeEntry {
                until: format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
                until_epoch: now + 3600,
                reason: "维护".into(),
                at: format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
            },
        );
        rem.save(&state, now).unwrap();
        let r_snoozed = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert!(r_snoozed.warning_lines.is_empty());

        // 7. Broken JSON -> emits ⚠ diagnostic line without crashing
        fs::write(&snap_path, "{broken json").unwrap();
        let r_broken = inspect_for_status(&state, &repos, Some(&repo), &[], now);
        assert_eq!(r_broken.warning_lines.len(), 1);
        assert!(r_broken.warning_lines[0].contains("快照解析失败"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_refresh_executes_command_attributes_cleared_alerts_and_enforces_timeout() {
        let dir = temp_dir("refresh-exec");
        let state = dir.join("state");
        let repo = dir.join("repo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();

        let snap_path = repo.join("state.json");
        let now_str = iso();
        write_json(
            &snap_path,
            &json!({
                "version": 1,
                "updatedAt": now_str,
                "summary": "待训 1",
                "alerts": [{
                    "id": "idle-1",
                    "severity": "high",
                    "message": "空卡",
                    "next": "dispatch"
                }]
            }),
        )
        .unwrap();
        fs::write(
            crate::hook::stop_log_path(&state),
            format!(
                "{{\"ts\":\"{now_str}\",\"hook\":\"table\",\"runs\":\"table:gpu-queue:idle-1\",\"runIds\":[\"table:gpu-queue:idle-1\"]}}\n"
            ),
        )
        .unwrap();

        let cfg = TableConfig {
            id: "gpu-queue".into(),
            title: "GPU 队列".into(),
            snapshot_path: "state.json".into(),
            refresh_cmd: Some(format!(
                "printf '{{\"version\":1,\"updatedAt\":\"{now_str}\",\"summary\":\"已派 1\",\"alerts\":[]}}' > state.json"
            )),
            hook: HookLevel::High,
        };
        let out = run_refresh_for_table(&repo, &cfg, &state, 5).unwrap();
        assert!(out.ok);
        assert_eq!(out.resolved_alerts, 1);
        assert_eq!(out.summary_after.as_deref(), Some("已派 1"));

        let stats = crate::hook::compute_stats(&state, None);
        assert_eq!(stats["outcomes"]["closed"], 1);

        // Timeout enforcement
        let slow_cfg = TableConfig {
            id: "slow".into(),
            title: "Slow".into(),
            snapshot_path: "state.json".into(),
            refresh_cmd: Some("sleep 5".into()),
            hook: HookLevel::Normal,
        };
        let timed = run_refresh_for_table(&repo, &slow_cfg, &state, 1).unwrap();
        assert!(!timed.ok);
        assert!(timed.timed_out);
        assert_eq!(DEFAULT_NORMAL_COOLDOWN_SECONDS, 21_600);

        let _ = fs::remove_dir_all(&dir);
    }
}
