use crate::common::*;
use crate::output;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const STATUS_FILE_NAME: &str = "colab-status.json";
pub const ACCOUNTS_DIR_NAME: &str = "colab-accounts";
pub const KEYRING_FILE_NAME: &str = "keyring_pass.cfg";
pub const ACCOUNTS_META_FILE: &str = "accounts.json";
pub const STATUS_CMD_TIMEOUT_SECS: u64 = 5;
pub const STOP_CMD_TIMEOUT_SECS: u64 = 15;
pub const IDLE_LOG_STALE_SECS: i64 = 5 * 60;
pub const IDLE_ORPHAN_SECS: i64 = 2 * 60;

pub const COLAB_SUBCOMMANDS: &[&str] = &["status", "stop", "login", "list", "use"];

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedUsage {
    pub balance: f64,
    pub usage_rate: f64,
    pub active_assignments: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSession {
    pub name: String,
    pub endpoint: String,
    pub hardware: String,
    pub shape: String,
    pub variant: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColabAccountSummary {
    pub id: String,
    pub label: Option<String>,
    pub balance: f64,
    pub usage_rate: f64,
    pub active_assignments: u64,
    pub auth_failed_epoch: Option<i64>,
    pub auth_failed_at: Option<String>,
    pub last_error: Option<String>,
}

impl ColabAccountSummary {
    pub fn is_auth_failed(&self) -> bool {
        self.auth_failed_epoch.is_some_and(|e| e > 0)
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "balance": self.balance,
            "usageRate": self.usage_rate,
            "activeAssignments": self.active_assignments,
        });
        if let Some(ref label) = self.label {
            obj["label"] = json!(label);
        }
        if let Some(ep) = self.auth_failed_epoch.filter(|&e| e > 0) {
            obj["authFailedEpoch"] = json!(ep);
            if let Some(ref at) = self.auth_failed_at {
                obj["authFailedAt"] = json!(at);
            }
            if let Some(ref err) = self.last_error {
                obj["lastError"] = json!(err);
            }
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColabAuthFailure {
    pub account: Option<String>,
    pub auth_failed_epoch: i64,
    pub auth_failed_at: Option<String>,
    pub last_error: Option<String>,
}

impl ColabAuthFailure {
    pub fn display_account(&self) -> &str {
        self.account
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
    }

    pub fn login_command(&self) -> String {
        match self
            .account
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => format!("delegate colab login {}", quote_arg_if_needed(id)),
            None => "delegate colab login <id>".to_string(),
        }
    }

    pub fn format_status_line(&self) -> String {
        format!(
            "⚠ Colab 账号 {} 登录已失效 → 请运行 {} 重新登录",
            self.display_account(),
            self.login_command()
        )
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "account": self.display_account(),
            "authFailedEpoch": self.auth_failed_epoch,
            "loginCommand": self.login_command(),
            "line": self.format_status_line(),
        });
        if let Some(ref at) = self.auth_failed_at {
            obj["authFailedAt"] = json!(at);
        }
        if let Some(ref err) = self.last_error {
            obj["lastError"] = json!(err);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColabSessionView {
    pub name: String,
    pub endpoint: String,
    pub gpu: String,
    pub shape: String,
    pub variant: String,
    pub account: Option<String>,
    pub rate: Option<f64>,
    pub local_pid: Option<i32>,
    pub last_log_at: Option<i64>,
    pub last_log_raw: Option<String>,
    pub run_name: Option<String>,
    pub step: Option<String>,
}

impl ColabSessionView {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("name".into(), json!(self.name));
        if !self.endpoint.is_empty() {
            obj.insert("endpoint".into(), json!(self.endpoint));
        }
        obj.insert("gpu".into(), json!(self.gpu));
        obj.insert("hardware".into(), json!(self.gpu));
        if !self.shape.is_empty() {
            obj.insert("shape".into(), json!(self.shape));
        }
        if !self.variant.is_empty() {
            obj.insert("variant".into(), json!(self.variant));
        }
        if let Some(ref acc) = self.account {
            obj.insert("account".into(), json!(acc));
        }
        if let Some(rate) = self.rate {
            obj.insert("rate".into(), json!(rate));
        }
        if let Some(pid) = self.local_pid {
            obj.insert("localPid".into(), json!(pid));
        }
        if let Some(ref raw) = self.last_log_raw {
            obj.insert("lastLogAt".into(), json!(raw));
        } else if let Some(ts) = self.last_log_at {
            obj.insert("lastLogAt".into(), json!(format_utc_iso(ts)));
        }
        if let Some(ref rn) = self.run_name {
            obj.insert("runName".into(), json!(rn));
        }
        if let Some(ref st) = self.step {
            obj.insert("step".into(), json!(st));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IdleAlert {
    pub gpu: String,
    pub idle_mins: u64,
    pub rate: f64,
    pub session: Option<String>,
    pub account: Option<String>,
    pub reason_code: &'static str,
    pub reason_text: String,
}

impl IdleAlert {
    pub fn stop_command(&self) -> String {
        colab_stop_command(self.session.as_deref())
    }

    pub fn format_rate(&self) -> String {
        format!("{:.2}", self.rate)
    }

    pub fn format_pending_line(&self) -> String {
        format!(
            "[Colab 空转] {} 空转 {}m ({} CU/h) · 下一步：{}",
            self.gpu,
            self.idle_mins,
            self.format_rate(),
            self.stop_command()
        )
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "gpu": self.gpu,
            "idleMins": self.idle_mins,
            "rate": self.rate,
            "reasonCode": self.reason_code,
            "reason": self.reason_text,
            "nextCommand": self.stop_command(),
            "line": self.format_pending_line(),
        });
        if let Some(ref sess) = self.session {
            obj["session"] = json!(sess);
        }
        if let Some(ref acc) = self.account {
            obj["account"] = json!(acc);
        }
        obj
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColabSnapshot {
    pub status_file: PathBuf,
    pub updated_at: Option<String>,
    pub updated_epoch: Option<i64>,
    pub balance: f64,
    pub usage_rate: f64,
    pub active_assignments: u64,
    pub top_gpu: Option<String>,
    pub top_run_name: Option<String>,
    pub top_step: Option<String>,
    pub sessions: Vec<ColabSessionView>,
    pub accounts: Vec<ColabAccountSummary>,
    pub idle_alerts: Vec<IdleAlert>,
    pub auth_failures: Vec<ColabAuthFailure>,
}

impl ColabSnapshot {
    pub fn is_active(&self) -> bool {
        self.active_assignments > 0
    }

    pub fn has_idle_alert(&self) -> bool {
        !self.idle_alerts.is_empty()
    }

    pub fn has_auth_failure(&self) -> bool {
        !self.auth_failures.is_empty()
    }

    /// Compact single-line status for `delegate status` when actively training (no idle alert).
    /// Format: `Colab: <gpu> · <rate> CU/h · 剩 <balance> CU · <runName> step <step>`
    pub fn format_status_compact_line(&self) -> Option<String> {
        if !self.is_active() || self.has_idle_alert() {
            return None;
        }
        let primary = self.sessions.first();
        let gpu = primary
            .map(|s| s.gpu.as_str())
            .filter(|g| !g.is_empty())
            .or(self.top_gpu.as_deref())
            .unwrap_or("GPU");
        let run_name = primary
            .and_then(|s| s.run_name.as_deref())
            .or(self.top_run_name.as_deref())
            .filter(|s| !s.is_empty());
        let step = primary
            .and_then(|s| s.step.as_deref())
            .or(self.top_step.as_deref())
            .filter(|s| !s.is_empty());
        let tail = match (run_name, step) {
            (Some(rn), Some(st)) => Some(format!("{rn} step {st}")),
            (Some(rn), None) => Some(rn.to_string()),
            (None, Some(st)) => Some(format!("step {st}")),
            (None, None) => primary
                .map(|s| s.name.as_str())
                .filter(|n| !n.is_empty() && *n != "?")
                .map(str::to_string),
        };
        let base = format!(
            "Colab: {gpu} · {:.2} CU/h · 剩 {:.2} CU",
            self.usage_rate, self.balance
        );
        match tail {
            Some(t) => Some(format!("{base} · {t}")),
            None => Some(base),
        }
    }

    /// Prominent alert lines for `delegate status` when auth failure(s) or idle alert(s) triggered.
    pub fn format_status_alert_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .auth_failures
            .iter()
            .map(ColabAuthFailure::format_status_line)
            .collect();
        lines.extend(
            self.idle_alerts
                .iter()
                .map(|a| format!("⚠ {}（{}）", a.format_pending_line(), a.reason_text)),
        );
        lines
    }

    pub fn to_summary_json(&self) -> Value {
        let mut obj = json!({
            "configured": true,
            "statusFile": self.status_file.to_string_lossy(),
            "balance": self.balance,
            "usageRate": self.usage_rate,
            "activeAssignments": self.active_assignments,
            "idle": self.has_idle_alert(),
            "sessions": self.sessions.iter().map(ColabSessionView::to_json).collect::<Vec<_>>(),
            "idleAlerts": self.idle_alerts.iter().map(IdleAlert::to_json).collect::<Vec<_>>(),
        });
        if let Some(ref updated) = self.updated_at {
            obj["updatedAt"] = json!(updated);
        }
        if !self.accounts.is_empty() {
            obj["accounts"] = json!(self
                .accounts
                .iter()
                .map(ColabAccountSummary::to_json)
                .collect::<Vec<_>>());
        }
        if self.has_auth_failure() {
            obj["authFailures"] = json!(self
                .auth_failures
                .iter()
                .map(ColabAuthFailure::to_json)
                .collect::<Vec<_>>());
        }
        obj
    }
}

pub fn colab_stop_command(session: Option<&str>) -> String {
    match session.map(str::trim).filter(|s| !s.is_empty() && *s != "?") {
        Some(name) => format!("delegate colab stop {}", quote_arg_if_needed(name)),
        None => "delegate colab stop".to_string(),
    }
}

fn quote_arg_if_needed(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
    {
        s.to_string()
    } else {
        shell_quote(s)
    }
}

pub fn format_utc_iso(ts: i64) -> String {
    format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")
}

pub fn resolve_status_path_in(cache: &Path) -> PathBuf {
    if let Some(override_path) = env::var_os("DELEGATE_COLAB_STATUS_FILE").filter(|v| !v.is_empty())
    {
        return PathBuf::from(override_path);
    }
    cache.join(STATUS_FILE_NAME)
}

pub fn resolve_status_path() -> PathBuf {
    resolve_status_path_in(&cache_dir())
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn resolve_colab_bin() -> Option<PathBuf> {
    if let Some(override_bin) = env::var_os("DELEGATE_COLAB_BIN") {
        if override_bin.is_empty() {
            return None;
        }
        let p = PathBuf::from(&override_bin);
        if p.components().count() > 1 {
            return p.is_file().then_some(p);
        }
        return find_in_path(&p.to_string_lossy());
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        if let Some(found) = find_in_path("colab") {
            return Some(found);
        }
        let local = home().join(".local/bin/colab");
        local.is_file().then_some(local)
    }
}

/// Default process liveness check on the local host (treats zombie 'Z' / dead 'X' as dead).
pub fn default_pid_alive(pid: i32) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    let stat = read(format!("/proc/{pid}/stat"));
    if let Some((_, tail)) = stat.rsplit_once(") ") {
        if let Some(state) = tail.split_whitespace().next() {
            if matches!(state, "Z" | "X") {
                return false;
            }
        }
    }
    true
}

/// Strictly zero-network, zero-subprocess, zero-lock read of local `colab-status.json` (P13).
/// Returns `None` silently when the status file does not exist or cannot be parsed as a JSON object.
pub fn inspect_readonly_in(cache: &Path, now: i64) -> Option<ColabSnapshot> {
    let path = resolve_status_path_in(cache);
    inspect_readonly_path(&path, now)
}

pub fn inspect_readonly_path(path: &Path, now: i64) -> Option<ColabSnapshot> {
    inspect_readonly_path_with(path, now, default_pid_alive)
}

pub fn inspect_readonly_path_with(
    path: &Path,
    now: i64,
    is_pid_alive: impl Fn(i32) -> bool,
) -> Option<ColabSnapshot> {
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    if !doc.is_object() {
        return None;
    }
    Some(evaluate_document(
        &doc,
        path.to_path_buf(),
        now,
        is_pid_alive,
    ))
}

/// Flexible timestamp parser supporting Unix epoch (seconds/ms) and ISO-8601 strings
/// (`YYYY-MM-DDTHH:MM:SSZ`, fractional seconds, `±HH:MM` / `±HHMM` offsets, space separator).
pub fn parse_timestamp_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let secs = n
                .as_i64()
                .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))?;
            Some(normalize_epoch_secs(secs))
        }
        Value::String(raw) => parse_timestamp_str(raw),
        _ => None,
    }
}

fn normalize_epoch_secs(val: i64) -> i64 {
    if val.abs() > 10_000_000_000 {
        val / 1000
    } else {
        val
    }
}

pub fn parse_timestamp_str(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(normalize_epoch_secs(n));
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() {
            return Some(normalize_epoch_secs(f as i64));
        }
    }
    if let Some(ts) = iso_epoch(s) {
        return Some(ts);
    }
    parse_flexible_iso(s)
}

fn parse_flexible_iso(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let field = |a: usize, b: usize| s.get(a..b)?.parse::<i32>().ok();
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    tm.tm_year = field(0, 4)? - 1900;
    tm.tm_mon = field(5, 7)? - 1;
    tm.tm_mday = field(8, 10)?;
    tm.tm_hour = field(11, 13)?;
    tm.tm_min = field(14, 16)?;
    tm.tm_sec = field(17, 19)?;

    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case("Z") {
        0
    } else {
        let sign = rest
            .as_bytes()
            .first()
            .copied()
            .filter(|b| matches!(b, b'+' | b'-'))?;
        let tz = &rest[1..];
        let (hh, mm) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else if tz.len() == 2 {
            (tz.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        let mag = hh * 3600 + mm * 60;
        if sign == b'+' {
            mag
        } else {
            -mag
        }
    };

    let utc_base = unsafe { libc::timegm(&mut tm) };
    Some(utc_base - offset_secs)
}

fn value_f64(v: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(val) = v.get(*key) {
            if let Some(f) = val.as_f64() {
                if f.is_finite() {
                    return Some(f);
                }
            }
            if let Some(s) = val.as_str() {
                if let Ok(f) = s.trim().parse::<f64>() {
                    if f.is_finite() {
                        return Some(f);
                    }
                }
            }
        }
    }
    None
}

fn value_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(val) = v.get(*key) {
            if let Some(u) = val.as_u64() {
                return Some(u);
            }
            if let Some(s) = val.as_str() {
                if let Ok(u) = s.trim().parse::<u64>() {
                    return Some(u);
                }
            }
        }
    }
    None
}

fn value_i32(v: &Value, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(val) = v.get(*key) {
            if let Some(i) = val.as_i64() {
                return i32::try_from(i).ok();
            }
            if let Some(s) = val.as_str() {
                if let Ok(i) = s.trim().parse::<i32>() {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn value_str(v: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = v.get(*key) {
            if let Some(s) = val.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn value_step(v: &Value) -> Option<String> {
    let val = v.get("step")?;
    match val {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_session_obj(
    obj: &Value,
    default_account: Option<&str>,
    fallback_gpu: Option<&str>,
    single_fallback: Option<&Value>,
) -> ColabSessionView {
    let name = value_str(obj, &["name", "session", "sessionName"]).unwrap_or_default();
    let endpoint = value_str(obj, &["endpoint"]).unwrap_or_default();
    let gpu = value_str(obj, &["gpu", "hardware", "accelerator"])
        .or_else(|| fallback_gpu.map(str::to_string))
        .unwrap_or_else(|| "GPU".to_string());
    let shape = value_str(obj, &["shape", "machineShape"]).unwrap_or_default();
    let variant = value_str(obj, &["variant"]).unwrap_or_default();
    let account = value_str(obj, &["account", "accountId"])
        .or_else(|| default_account.map(str::to_string));
    let rate = value_f64(obj, &["rate", "usageRate", "consumptionRateHourly"]);
    let local_pid = value_i32(obj, &["localPid", "local_pid", "pid"]).or_else(|| {
        single_fallback.and_then(|d| value_i32(d, &["localPid", "local_pid", "pid"]))
    });
    let last_log_val = obj
        .get("lastLogAt")
        .or_else(|| obj.get("last_log_at"))
        .or_else(|| {
            single_fallback.and_then(|d| d.get("lastLogAt").or_else(|| d.get("last_log_at")))
        });
    let last_log_at = last_log_val.and_then(parse_timestamp_value);
    let last_log_raw = last_log_val.and_then(|v| v.as_str()).map(|s| s.trim().to_string());
    let run_name = value_str(obj, &["runName", "run_name"])
        .or_else(|| single_fallback.and_then(|d| value_str(d, &["runName", "run_name"])));
    let step = value_step(obj).or_else(|| single_fallback.and_then(value_step));

    ColabSessionView {
        name,
        endpoint,
        gpu,
        shape,
        variant,
        account,
        rate,
        local_pid,
        last_log_at,
        last_log_raw,
        run_name,
        step,
    }
}

/// Evaluate a parsed `colab-status.json` document into a unified `ColabSnapshot`
/// with multi-account aggregation and unified 3-rule idle detection.
pub fn evaluate_document(
    doc: &Value,
    status_file: PathBuf,
    now: i64,
    is_pid_alive: impl Fn(i32) -> bool,
) -> ColabSnapshot {
    let updated_at = value_str(doc, &["updatedAt", "updated_at"]);
    let updated_epoch = doc
        .get("updatedAt")
        .or_else(|| doc.get("updated_at"))
        .and_then(parse_timestamp_value);
    let top_gpu = value_str(doc, &["gpu", "hardware", "accelerator"]);
    let top_run_name = value_str(doc, &["runName", "run_name"]);
    let top_step = value_step(doc);
    let top_account = value_str(doc, &["account", "accountId"]);

    let mut accounts: Vec<ColabAccountSummary> = Vec::new();
    let mut auth_failures: Vec<ColabAuthFailure> = Vec::new();
    let mut sessions: Vec<ColabSessionView> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut acc_orphan_candidates: Vec<(String, f64, Option<String>, Option<i64>)> = Vec::new();
    let mut acc_rate_by_id: HashMap<String, f64> = HashMap::new();

    if let Some(arr) = doc.get("accounts").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            if !item.is_object() {
                continue;
            }
            let id = value_str(item, &["id", "name", "email", "account"])
                .unwrap_or_else(|| format!("account-{}", idx + 1));
            let label = value_str(item, &["label"]);
            let balance = value_f64(item, &["balance", "paidComputeUnitsBalance"]).unwrap_or(0.0);
            let usage_rate =
                value_f64(item, &["usageRate", "rate", "consumptionRateHourly"]).unwrap_or(0.0);
            let active_assignments =
                value_u64(item, &["activeAssignments", "assignmentsCount"]).unwrap_or(0);
            let auth_failed_epoch = item
                .get("authFailedEpoch")
                .or_else(|| item.get("auth_failed_epoch"))
                .and_then(Value::as_i64)
                .filter(|&e| e > 0);
            let auth_failed_at = value_str(item, &["authFailedAt", "auth_failed_at"]);
            let last_error = value_str(item, &["lastError", "last_error"])
                .map(|e| crate::agy_accounts::sanitize_error_for_storage(&e))
                .filter(|e| !e.is_empty());
            if let Some(ep) = auth_failed_epoch {
                auth_failures.push(ColabAuthFailure {
                    account: Some(id.clone()),
                    auth_failed_epoch: ep,
                    auth_failed_at: auth_failed_at.clone(),
                    last_error: last_error.clone(),
                });
            }
            acc_rate_by_id.insert(id.clone(), usage_rate);

            let acc_sessions_arr = item.get("sessions").and_then(Value::as_array);
            let acc_session_count = acc_sessions_arr.map_or(0, Vec::len);
            if let Some(sarr) = acc_sessions_arr {
                let single_fb = (sarr.len() == 1).then_some(item);
                let acc_gpu = value_str(item, &["gpu", "hardware"]);
                for sobj in sarr {
                    if !sobj.is_object() {
                        continue;
                    }
                    let sv = parse_session_obj(
                        sobj,
                        Some(&id),
                        acc_gpu.as_deref().or(top_gpu.as_deref()),
                        single_fb,
                    );
                    let dedup_key = session_dedup_key(&sv);
                    if seen_keys.insert(dedup_key) {
                        sessions.push(sv);
                    }
                }
            }
            if active_assignments > 0 && acc_session_count == 0 {
                let since = item
                    .get("orphanSinceAt")
                    .or_else(|| item.get("orphan_since_at"))
                    .and_then(parse_timestamp_value)
                    .or_else(|| {
                        item.get("updatedAt")
                            .or_else(|| item.get("updated_at"))
                            .and_then(parse_timestamp_value)
                    });
                acc_orphan_candidates.push((
                    id.clone(),
                    usage_rate,
                    value_str(item, &["gpu", "hardware"]),
                    since,
                ));
            }

            accounts.push(ColabAccountSummary {
                id,
                label,
                balance,
                usage_rate,
                active_assignments,
                auth_failed_epoch,
                auth_failed_at,
                last_error,
            });
        }
    }

    if auth_failures.is_empty() {
        if let Some(ep) = doc
            .get("authFailedEpoch")
            .or_else(|| doc.get("auth_failed_epoch"))
            .and_then(Value::as_i64)
            .filter(|&e| e > 0)
        {
            auth_failures.push(ColabAuthFailure {
                account: top_account.clone(),
                auth_failed_epoch: ep,
                auth_failed_at: value_str(doc, &["authFailedAt", "auth_failed_at"]),
                last_error: value_str(doc, &["lastError", "last_error"])
                    .map(|e| crate::agy_accounts::sanitize_error_for_storage(&e))
                    .filter(|e| !e.is_empty()),
            });
        }
    }

    if let Some(sarr) = doc.get("sessions").and_then(Value::as_array) {
        let single_fb = (sarr.len() == 1 && sessions.is_empty()).then_some(doc);
        for sobj in sarr {
            if !sobj.is_object() {
                continue;
            }
            let sv = parse_session_obj(sobj, top_account.as_deref(), top_gpu.as_deref(), single_fb);
            let dedup_key = session_dedup_key(&sv);
            if seen_keys.insert(dedup_key) {
                sessions.push(sv);
            }
        }
    }

    let top_balance = value_f64(doc, &["balance", "paidComputeUnitsBalance"]).unwrap_or(0.0);
    let top_rate = value_f64(doc, &["usageRate", "rate", "consumptionRateHourly"]).unwrap_or(0.0);
    let top_active = value_u64(doc, &["activeAssignments", "assignmentsCount"]).unwrap_or(0);

    let (balance, usage_rate, active_assignments) = if !accounts.is_empty() {
        let sum_bal: f64 = accounts.iter().map(|a| a.balance).sum();
        let sum_rate: f64 = accounts.iter().map(|a| a.usage_rate).sum();
        let sum_active: u64 = accounts.iter().map(|a| a.active_assignments).sum();
        (
            sum_bal,
            if sum_rate > 0.0 { sum_rate } else { top_rate },
            sum_active.max(top_active),
        )
    } else {
        (top_balance, top_rate, top_active)
    };

    // Unified 3-rule idle detection (only when activeAssignments > 0).
    let mut idle_alerts: Vec<IdleAlert> = Vec::new();
    if active_assignments > 0 {
        for sess in &sessions {
            let sess_rate = sess
                .rate
                .or_else(|| sess.account.as_deref().and_then(|a| acc_rate_by_id.get(a).copied()))
                .unwrap_or(usage_rate);
            let stop_session = (!sess.name.is_empty() && sess.name != "?")
                .then(|| sess.name.clone());

            // Rule 1: localPid does not exist on this machine.
            if let Some(pid) = sess.local_pid {
                if !is_pid_alive(pid) {
                    let ref_ts = sess.last_log_at.or(updated_epoch);
                    let idle_mins = ref_ts.map_or(0, |t| (now - t).max(0) as u64 / 60);
                    let mut reason = format!("localPid {pid} 已退出");
                    if let Some(ts) = sess.last_log_at {
                        if now - ts > IDLE_LOG_STALE_SECS {
                            let stale_m = (now - ts).max(0) as u64 / 60;
                            reason.push_str(&format!("，且日志已 {stale_m}m 无更新"));
                        }
                    }
                    idle_alerts.push(IdleAlert {
                        gpu: sess.gpu.clone(),
                        idle_mins,
                        rate: sess_rate,
                        session: stop_session,
                        account: sess.account.clone(),
                        reason_code: "dead_pid",
                        reason_text: reason,
                    });
                    continue;
                }
            }

            // Rule 2: lastLogAt has not updated for > 5 minutes.
            if let Some(last_log) = sess.last_log_at {
                let stale_secs = now - last_log;
                if stale_secs > IDLE_LOG_STALE_SECS {
                    let idle_mins = (stale_secs.max(0) as u64) / 60;
                    idle_alerts.push(IdleAlert {
                        gpu: sess.gpu.clone(),
                        idle_mins,
                        rate: sess_rate,
                        session: stop_session,
                        account: sess.account.clone(),
                        reason_code: "log_stale",
                        reason_text: format!("日志已 {idle_mins}m 无更新"),
                    });
                }
            }
        }

        // Rule 3: activeAssignments > 0 with empty sessions for > 2 minutes.
        let top_orphan_since = doc
            .get("orphanSinceAt")
            .or_else(|| doc.get("orphan_since_at"))
            .and_then(parse_timestamp_value)
            .or(updated_epoch);

        if sessions.is_empty() {
            if let Some(since) = top_orphan_since {
                let elapsed = now - since;
                if elapsed > IDLE_ORPHAN_SECS {
                    let idle_mins = (elapsed.max(0) as u64) / 60;
                    let gpu = top_gpu.clone().unwrap_or_else(|| "Colab GPU".to_string());
                    idle_alerts.push(IdleAlert {
                        gpu,
                        idle_mins,
                        rate: usage_rate,
                        session: None,
                        account: top_account.clone(),
                        reason_code: "orphan_assignment",
                        reason_text: format!("活跃卡无受管会话已 {idle_mins}m，疑似手工裸开卡"),
                    });
                }
            }
        } else if !acc_orphan_candidates.is_empty() {
            // Multi-account case: one account has activeAssignments > 0 and no sessions of its own.
            let covered_accounts: HashSet<&str> = sessions
                .iter()
                .filter_map(|s| s.account.as_deref())
                .collect();
            for (acc_id, acc_rate, acc_gpu, acc_since) in acc_orphan_candidates {
                if covered_accounts.contains(acc_id.as_str()) {
                    continue;
                }
                if let Some(since) = acc_since.or(top_orphan_since) {
                    let elapsed = now - since;
                    if elapsed > IDLE_ORPHAN_SECS {
                        let idle_mins = (elapsed.max(0) as u64) / 60;
                        let gpu = acc_gpu
                            .or_else(|| top_gpu.clone())
                            .unwrap_or_else(|| "Colab GPU".to_string());
                        idle_alerts.push(IdleAlert {
                            gpu,
                            idle_mins,
                            rate: if acc_rate > 0.0 { acc_rate } else { usage_rate },
                            session: None,
                            account: Some(acc_id),
                            reason_code: "orphan_assignment",
                            reason_text: format!("活跃卡无受管会话已 {idle_mins}m，疑似手工裸开卡"),
                        });
                    }
                }
            }
        }
    }

    ColabSnapshot {
        status_file,
        updated_at,
        updated_epoch,
        balance,
        usage_rate,
        active_assignments,
        top_gpu,
        top_run_name,
        top_step,
        sessions,
        accounts,
        idle_alerts,
        auth_failures,
    }
}

fn session_dedup_key(sv: &ColabSessionView) -> String {
    if !sv.endpoint.is_empty() {
        format!("ep:{}", sv.endpoint)
    } else {
        format!(
            "nm:{}:{}",
            sv.account.as_deref().unwrap_or(""),
            sv.name
        )
    }
}

/// Parse `colab usage` stdout (google-colab-cli 0.8.0):
/// ```text
/// Current balance: 100.00 compute units
/// Usage rate: 1.96/hr
/// Active assignments: 1
/// ```
pub fn parse_usage_output(text: &str) -> Result<ParsedUsage, String> {
    let mut balance: Option<f64> = None;
    let mut usage_rate: Option<f64> = None;
    let mut active_assignments: Option<u64> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((label, rest)) = line.split_once(':') else {
            continue;
        };
        let label_lc = label.trim().to_ascii_lowercase();
        let val_str = rest.trim();
        if label_lc.contains("current balance") || label_lc == "balance" {
            let num = val_str.split_whitespace().next().unwrap_or("");
            if let Ok(v) = num.parse::<f64>() {
                if v.is_finite() {
                    balance = Some(v);
                }
            }
        } else if label_lc.contains("usage rate") || label_lc == "rate" {
            let num = val_str
                .split(['/', ' ', '\t'])
                .next()
                .unwrap_or("");
            if let Ok(v) = num.parse::<f64>() {
                if v.is_finite() {
                    usage_rate = Some(v);
                }
            }
        } else if label_lc.contains("active assignments") || label_lc == "assignments" {
            let num = val_str.split_whitespace().next().unwrap_or("");
            if let Ok(v) = num.parse::<u64>() {
                active_assignments = Some(v);
            }
        }
    }

    match (balance, usage_rate, active_assignments) {
        (Some(balance), Some(usage_rate), Some(active_assignments)) => Ok(ParsedUsage {
            balance,
            usage_rate,
            active_assignments,
        }),
        _ => Err(format!(
            "无法解析 colab usage 输出：{}",
            text.trim().lines().next().unwrap_or("<empty>")
        )),
    }
}

/// Parse `colab sessions` stdout (google-colab-cli 0.8.0):
/// ```text
/// [train-a100] m-s-abc123def | Hardware: A100 | Shape: High-RAM | Variant: GPU
/// [?] m-s-orphan999 | Hardware: T4 | Shape: Standard | Variant: GPU
/// ```
/// or `[colab] No active sessions found on server.`
pub fn parse_sessions_output(text: &str) -> Vec<ParsedSession> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("[colab]") {
            continue;
        }
        let Some(after_open) = line.strip_prefix('[') else {
            continue;
        };
        let Some((name_part, rest)) = after_open.split_once(']') else {
            continue;
        };
        let name = name_part.trim().to_string();
        if name.eq_ignore_ascii_case("colab") {
            continue;
        }
        let mut segments = rest.split('|');
        let endpoint = segments.next().unwrap_or("").trim().to_string();
        if endpoint.is_empty() {
            continue;
        }
        let mut hardware = String::new();
        let mut shape = String::new();
        let mut variant = String::new();
        for seg in segments {
            if let Some((k, v)) = seg.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                match key.as_str() {
                    "hardware" | "gpu" | "accelerator" => hardware = val,
                    "shape" => shape = val,
                    "variant" => variant = val,
                    _ => {}
                }
            }
        }
        if hardware.is_empty() {
            hardware = "GPU".to_string();
        }
        out.push(ParsedSession {
            name,
            endpoint,
            hardware,
            shape,
            variant,
        });
    }
    out
}

#[derive(Debug)]
struct CmdResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

fn run_colab_cmd(bin: &Path, args: &[&str], timeout: Duration) -> Result<CmdResult, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 失败：{e}", bin.display()))?;
    let pid = child.id() as i32;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_reader = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_string(&mut buf);
        }
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_group(pid, 0.5);
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                kill_group(pid, 0.5);
                break child.wait().ok();
            }
        }
    };

    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    let exit_code = status.and_then(|s| s.code()).unwrap_or(-1);

    Ok(CmdResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
    })
}

fn fetch_live_usage(bin: &Path, timeout: Duration) -> Result<ParsedUsage, String> {
    let usage_res = run_colab_cmd(bin, &["usage"], timeout)?;
    if usage_res.timed_out {
        return Err(format!("colab usage 超时（>{}s）", timeout.as_secs()));
    }
    if usage_res.exit_code != 0 {
        let msg = first_nonempty_line(&usage_res.stderr)
            .or_else(|| first_nonempty_line(&usage_res.stdout))
            .unwrap_or("unknown error");
        return Err(format!(
            "colab usage 退出 {}：{msg}",
            usage_res.exit_code
        ));
    }
    parse_usage_output(&usage_res.stdout)
}

fn fetch_live_sessions(bin: &Path, timeout: Duration) -> Result<Vec<ParsedSession>, String> {
    let sess_res = run_colab_cmd(bin, &["sessions"], timeout)?;
    if sess_res.timed_out {
        return Err(format!("colab sessions 超时（>{}s）", timeout.as_secs()));
    }
    if sess_res.exit_code != 0 {
        let msg = first_nonempty_line(&sess_res.stderr)
            .or_else(|| first_nonempty_line(&sess_res.stdout))
            .unwrap_or("unknown error");
        return Err(format!(
            "colab sessions 退出 {}：{msg}",
            sess_res.exit_code
        ));
    }
    Ok(parse_sessions_output(&sess_res.stdout))
}

fn fetch_live_colab(bin: &Path, timeout: Duration) -> Result<(ParsedUsage, Vec<ParsedSession>), String> {
    let usage = fetch_live_usage(bin, timeout)?;
    let sessions = fetch_live_sessions(bin, timeout)?;
    Ok((usage, sessions))
}

fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

/// Merge fresh `colab usage` + `colab sessions` output into an existing `colab-status.json`
/// document, preserving unknown fields (e.g. training wrapper metadata like `localPid`,
/// `lastLogAt`, `runName`, `step`, `accounts`, and `orphanSinceAt`).
pub fn merge_refresh_into_doc(
    existing: Option<Value>,
    usage: &ParsedUsage,
    fresh_sessions: &[ParsedSession],
    now: i64,
) -> Value {
    let mut doc = match existing {
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };

    let now_iso = format_utc_iso(now);

    // Index existing sessions by endpoint and by name (excluding "?") so wrapper fields survive.
    let mut prev_by_endpoint: HashMap<String, Value> = HashMap::new();
    let mut prev_by_name: HashMap<String, Value> = HashMap::new();
    if let Some(arr) = doc.get("sessions").and_then(Value::as_array) {
        for item in arr {
            if !item.is_object() {
                continue;
            }
            if let Some(ep) = value_str(item, &["endpoint"]) {
                prev_by_endpoint.insert(ep, item.clone());
            }
            if let Some(nm) = value_str(item, &["name", "session", "sessionName"]) {
                if nm != "?" {
                    prev_by_name.insert(nm, item.clone());
                }
            }
        }
    }

    let mut merged_sessions: Vec<Value> = Vec::with_capacity(fresh_sessions.len());
    for fsess in fresh_sessions {
        let mut entry = prev_by_endpoint
            .get(&fsess.endpoint)
            .or_else(|| (fsess.name != "?").then(|| prev_by_name.get(&fsess.name)).flatten())
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        entry["name"] = json!(fsess.name);
        entry["endpoint"] = json!(fsess.endpoint);
        entry["gpu"] = json!(fsess.hardware);
        entry["hardware"] = json!(fsess.hardware);
        if !fsess.shape.is_empty() {
            entry["shape"] = json!(fsess.shape);
        }
        if !fsess.variant.is_empty() {
            entry["variant"] = json!(fsess.variant);
        }
        merged_sessions.push(entry);
    }

    doc["schemaVersion"] = json!(1);
    doc["updatedAt"] = json!(now_iso);
    doc["source"] = json!("colab-cli");
    doc["sessions"] = Value::Array(merged_sessions.clone());

    if usage.active_assignments > 0 && fresh_sessions.is_empty() {
        let has_orphan_since = doc
            .get("orphanSinceAt")
            .or_else(|| doc.get("orphan_since_at"))
            .and_then(parse_timestamp_value)
            .is_some();
        if !has_orphan_since {
            doc["orphanSinceAt"] = json!(now_iso);
        }
    } else if let Some(obj) = doc.as_object_mut() {
        obj.remove("orphanSinceAt");
        obj.remove("orphan_since_at");
    }

    // If multi-account list is present and identifies a local/default account (or has 1 entry),
    // update that account entry and recompute totals across all accounts.
    let mut updated_multi_account = false;
    let top_acc_id = value_str(&doc, &["account", "accountId"]);
    if let Some(obj) = doc.as_object_mut() {
        clear_auth_failed_fields(obj);
    }
    if let Some(accounts) = doc.get_mut("accounts").and_then(Value::as_array_mut) {
        if !accounts.is_empty() {
            let target_idx = accounts
                .iter()
                .position(|a| {
                    b(a, "isLocal")
                        || b(a, "active")
                        || b(a, "default")
                        || top_acc_id
                            .as_deref()
                            .is_some_and(|id| value_str(a, &["id", "name", "email"]).as_deref() == Some(id))
                })
                .or_else(|| (accounts.len() == 1).then_some(0));
            if let Some(idx) = target_idx {
                accounts[idx]["balance"] = json!(usage.balance);
                accounts[idx]["usageRate"] = json!(usage.usage_rate);
                accounts[idx]["activeAssignments"] = json!(usage.active_assignments);
                accounts[idx]["updatedAt"] = json!(now_iso);
                accounts[idx]["sessions"] = Value::Array(merged_sessions);
                if let Some(obj) = accounts[idx].as_object_mut() {
                    clear_auth_failed_fields(obj);
                }
                let total_bal: f64 = accounts
                    .iter()
                    .map(|a| value_f64(a, &["balance", "paidComputeUnitsBalance"]).unwrap_or(0.0))
                    .sum();
                let total_rate: f64 = accounts
                    .iter()
                    .map(|a| value_f64(a, &["usageRate", "rate", "consumptionRateHourly"]).unwrap_or(0.0))
                    .sum();
                let total_active: u64 = accounts
                    .iter()
                    .map(|a| value_u64(a, &["activeAssignments", "assignmentsCount"]).unwrap_or(0))
                    .sum();
                doc["balance"] = json!(total_bal);
                doc["usageRate"] = json!(total_rate);
                doc["activeAssignments"] = json!(total_active);
                updated_multi_account = true;
            }
        }
    }

    if !updated_multi_account {
        doc["balance"] = json!(usage.balance);
        doc["usageRate"] = json!(usage.usage_rate);
        doc["activeAssignments"] = json!(usage.active_assignments);
    }

    doc
}

fn clear_auth_failed_fields(obj: &mut Map<String, Value>) {
    for key in [
        "authFailedEpoch",
        "auth_failed_epoch",
        "authFailedAt",
        "auth_failed_at",
        "lastError",
        "last_error",
    ] {
        obj.remove(key);
    }
}

fn record_auth_failure_in_doc(
    doc: &mut Value,
    target_account: Option<&str>,
    now: i64,
    raw_err: &str,
) {
    let now_iso = format_utc_iso(now);
    let sanitized = crate::agy_accounts::sanitize_error_for_storage(raw_err);
    let err_msg = if sanitized.is_empty() {
        "authentication failed".to_string()
    } else {
        sanitized
    };
    let top_acc_id = target_account
        .map(str::to_string)
        .or_else(|| value_str(doc, &["account", "accountId"]));
    let mut marked_account = false;
    if let Some(accounts) = doc.get_mut("accounts").and_then(Value::as_array_mut) {
        if !accounts.is_empty() {
            let target_idx = accounts
                .iter()
                .position(|a| {
                    target_account.is_some_and(|tid| {
                        value_str(a, &["id", "name", "email"]).as_deref() == Some(tid)
                    })
                })
                .or_else(|| {
                    accounts.iter().position(|a| {
                        b(a, "isLocal")
                            || b(a, "active")
                            || b(a, "default")
                            || top_acc_id.as_deref().is_some_and(|id| {
                                value_str(a, &["id", "name", "email"]).as_deref() == Some(id)
                            })
                    })
                })
                .or_else(|| (accounts.len() == 1).then_some(0));
            if let Some(idx) = target_idx {
                accounts[idx]["authFailedEpoch"] = json!(now);
                accounts[idx]["authFailedAt"] = json!(now_iso);
                accounts[idx]["lastError"] = json!(err_msg);
                marked_account = true;
            }
        }
    }
    if !marked_account {
        doc["authFailedEpoch"] = json!(now);
        doc["authFailedAt"] = json!(now_iso);
        doc["lastError"] = json!(err_msg);
    }
}

fn read_existing_doc(path: &Path) -> Option<Value> {
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.is_object().then_some(val)
}

#[derive(Debug)]
pub struct StatusOutcome {
    pub configured: bool,
    pub refreshed: bool,
    pub refresh_error: Option<String>,
    pub snapshot: Option<ColabSnapshot>,
    pub status_file: PathBuf,
}

pub fn run_status(
    status_file: &Path,
    colab_bin: Option<&Path>,
    now: i64,
    timeout: Duration,
    is_pid_alive: impl Fn(i32) -> bool,
) -> Res<StatusOutcome> {
    let existing = read_existing_doc(status_file);
    let mut refreshed = false;
    let mut refresh_error: Option<String> = None;

    let final_doc = if let Some(bin) = colab_bin {
        match fetch_live_colab(bin, timeout) {
            Ok((usage, sessions)) => {
                let merged = merge_refresh_into_doc(existing, &usage, &sessions, now);
                write_json(status_file, &merged)?;
                refreshed = true;
                Some(merged)
            }
            Err(err) => {
                let is_auth_err = crate::agy_accounts::is_auth_failure_error(&err);
                refresh_error = Some(err.clone());
                if is_auth_err {
                    if let Some(mut doc) = existing {
                        record_auth_failure_in_doc(&mut doc, None, now, &err);
                        let _ = write_json(status_file, &doc);
                        Some(doc)
                    } else {
                        None
                    }
                } else {
                    existing
                }
            }
        }
    } else {
        existing
    };

    match final_doc {
        Some(doc) => {
            let snap = evaluate_document(&doc, status_file.to_path_buf(), now, is_pid_alive);
            Ok(StatusOutcome {
                configured: true,
                refreshed,
                refresh_error,
                snapshot: Some(snap),
                status_file: status_file.to_path_buf(),
            })
        }
        None => Ok(StatusOutcome {
            configured: false,
            refreshed: false,
            refresh_error,
            snapshot: None,
            status_file: status_file.to_path_buf(),
        }),
    }
}

pub fn render_status_json(outcome: &StatusOutcome) -> Value {
    match &outcome.snapshot {
        Some(snap) => {
            let mut obj = snap.to_summary_json();
            obj["configured"] = json!(outcome.configured);
            obj["refreshed"] = json!(outcome.refreshed);
            if let Some(ref err) = outcome.refresh_error {
                obj["refreshError"] = json!(err);
            }
            obj
        }
        None => {
            let mut obj = json!({
                "configured": outcome.configured,
                "refreshed": false,
                "statusFile": outcome.status_file.to_string_lossy(),
                "message": "未配置 Colab",
                "balance": 0.0,
                "usageRate": 0.0,
                "activeAssignments": 0,
                "idle": false,
                "sessions": [],
                "idleAlerts": [],
            });
            if let Some(ref err) = outcome.refresh_error {
                obj["refreshError"] = json!(err);
            }
            obj
        }
    }
}

pub fn render_status_human(outcome: &StatusOutcome) -> String {
    let Some(ref snap) = outcome.snapshot else {
        return match outcome.refresh_error.as_deref() {
            Some(err) => format!(
                "未配置 Colab（实时查询失败：{err}；无缓存状态文件 {}）",
                outcome.status_file.display()
            ),
            None => format!(
                "未配置 Colab（未检测到 colab 命令，且无缓存状态文件 {}）",
                outcome.status_file.display()
            ),
        };
    };

    let mut lines: Vec<String> = Vec::new();
    if let Some(ref err) = outcome.refresh_error {
        lines.push(format!("提示：实时刷新失败（{err}），以下为本地缓存数据"));
    }

    let source_tag = if outcome.refreshed {
        "已实时刷新"
    } else {
        "本地缓存"
    };
    let updated = snap.updated_at.as_deref().unwrap_or("-");
    if snap.accounts.len() > 1 {
        lines.push(format!(
            "Colab 汇总（{} 个账号 · {source_tag} · 更新 {updated}）：总余额 {:.2} CU · 总速率 {:.2} CU/h · 活跃实例 {}",
            snap.accounts.len(),
            snap.balance,
            snap.usage_rate,
            snap.active_assignments
        ));
        for acc in &snap.accounts {
            let label = acc
                .label
                .as_deref()
                .map(|l| format!("（{l}）"))
                .unwrap_or_default();
            let auth_tag = if acc.is_auth_failed() {
                " [⚠ 登录已失效]"
            } else {
                ""
            };
            lines.push(format!(
                "  账号 {}{label}{auth_tag}：余额 {:.2} CU · 速率 {:.2} CU/h · 活跃 {}",
                acc.id, acc.balance, acc.usage_rate, acc.active_assignments
            ));
        }
    } else {
        lines.push(format!(
            "Colab 状态（{source_tag} · 更新 {updated}）：余额 {:.2} CU · 速率 {:.2} CU/h · 活跃实例 {}",
            snap.balance, snap.usage_rate, snap.active_assignments
        ));
    }

    if snap.sessions.is_empty() {
        if snap.active_assignments == 0 {
            lines.push("  当前无活跃会话。".to_string());
        } else {
            lines.push(format!(
                "  活跃实例 {} 个，但本地/服务端会话列表为空。",
                snap.active_assignments
            ));
        }
    } else {
        for sess in &snap.sessions {
            let mut parts = vec![format!(
                "[{}] {}",
                if sess.name.is_empty() { "?" } else { &sess.name },
                sess.gpu
            )];
            if !sess.shape.is_empty() {
                parts.push(sess.shape.clone());
            }
            if let Some(ref acc) = sess.account {
                if snap.accounts.len() > 1 {
                    parts.push(format!("账号 {acc}"));
                }
            }
            if let Some(ref rn) = sess.run_name {
                if let Some(ref st) = sess.step {
                    parts.push(format!("{rn} step {st}"));
                } else {
                    parts.push(rn.clone());
                }
            } else if let Some(ref st) = sess.step {
                parts.push(format!("step {st}"));
            }
            if let Some(pid) = sess.local_pid {
                parts.push(format!("pid {pid}"));
            }
            if let Some(ref raw) = sess.last_log_raw {
                parts.push(format!("lastLog {raw}"));
            }
            if !sess.endpoint.is_empty() {
                parts.push(sess.endpoint.clone());
            }
            lines.push(format!("  {}", parts.join(" · ")));
        }
    }

    lines.extend(snap.format_status_alert_lines());

    lines.join("\n")
}

#[derive(Debug)]
pub struct StopOutcome {
    pub session: Option<String>,
    pub stop_stdout: String,
    pub snapshot: Option<ColabSnapshot>,
    pub refresh_error: Option<String>,
    pub status_file: PathBuf,
}

pub fn run_stop(
    status_file: &Path,
    colab_bin: Option<&Path>,
    session_name: Option<&str>,
    now: i64,
    stop_timeout: Duration,
    refresh_timeout: Duration,
    is_pid_alive: impl Fn(i32) -> bool,
) -> Res<StopOutcome> {
    let bin = colab_bin.ok_or_else(|| {
        "未检测到 colab 命令，无法执行停机（请先安装 google-colab-cli 或设置 DELEGATE_COLAB_BIN）"
            .to_string()
    })?;

    let sess = session_name.map(str::trim).filter(|s| !s.is_empty());
    let args: Vec<&str> = match sess {
        Some(name) => vec!["stop", "-s", name],
        None => vec!["stop"],
    };

    let res = run_colab_cmd(bin, &args, stop_timeout)?;
    if res.timed_out {
        return Err(format!("colab stop 超时（>{}s）", stop_timeout.as_secs()));
    }
    if res.exit_code != 0 {
        let msg = first_nonempty_line(&res.stderr)
            .or_else(|| first_nonempty_line(&res.stdout))
            .unwrap_or("unknown error");
        return Err(format!("colab stop 失败（exit {}）：{msg}", res.exit_code));
    }

    let combined_lc = format!("{}\n{}", res.stdout, res.stderr).to_ascii_lowercase();
    if combined_lc.contains("not found") && !combined_lc.contains("terminated") {
        let msg = first_nonempty_line(&res.stdout)
            .or_else(|| first_nonempty_line(&res.stderr))
            .unwrap_or("session not found");
        return Err(format!("Colab 会话未找到：{msg}"));
    }

    // Immediately refresh usage & sessions and atomically update status file.
    let existing = read_existing_doc(status_file);
    let mut refresh_error = None;
    let snapshot = match fetch_live_colab(bin, refresh_timeout) {
        Ok((usage, sessions)) => {
            let merged = merge_refresh_into_doc(existing, &usage, &sessions, now);
            write_json(status_file, &merged)?;
            Some(evaluate_document(
                &merged,
                status_file.to_path_buf(),
                now,
                is_pid_alive,
            ))
        }
        Err(err) => {
            refresh_error = Some(err);
            existing.map(|doc| {
                evaluate_document(&doc, status_file.to_path_buf(), now, is_pid_alive)
            })
        }
    };

    Ok(StopOutcome {
        session: sess.map(str::to_string),
        stop_stdout: res.stdout.trim().to_string(),
        snapshot,
        refresh_error,
        status_file: status_file.to_path_buf(),
    })
}

pub fn render_stop_json(outcome: &StopOutcome) -> Value {
    let mut obj = json!({
        "stopped": true,
        "session": outcome.session,
        "output": outcome.stop_stdout,
        "statusFile": outcome.status_file.to_string_lossy(),
    });
    if let Some(ref snap) = outcome.snapshot {
        obj["balance"] = json!(snap.balance);
        obj["usageRate"] = json!(snap.usage_rate);
        obj["activeAssignments"] = json!(snap.active_assignments);
        obj["sessions"] = json!(snap
            .sessions
            .iter()
            .map(ColabSessionView::to_json)
            .collect::<Vec<_>>());
        if !snap.accounts.is_empty() {
            obj["accounts"] = json!(snap
                .accounts
                .iter()
                .map(ColabAccountSummary::to_json)
                .collect::<Vec<_>>());
        }
    }
    if let Some(ref err) = outcome.refresh_error {
        obj["refreshError"] = json!(err);
    }
    obj
}

pub fn render_stop_human(outcome: &StopOutcome) -> String {
    let target = outcome
        .session
        .as_deref()
        .map(|s| format!("（{s}）"))
        .unwrap_or_default();
    let mut lines = Vec::new();
    if let Some(ref snap) = outcome.snapshot {
        lines.push(format!(
            "Colab 已停机{target} · 剩余 {:.2} CU · 当前速率 {:.2} CU/h · 活跃实例 {}",
            snap.balance, snap.usage_rate, snap.active_assignments
        ));
    } else {
        lines.push(format!("Colab 已停机{target}"));
    }
    if let Some(ref err) = outcome.refresh_error {
        lines.push(format!("提示：停机后刷新状态失败：{err}"));
    }
    lines.join("\n")
}

/// Validate a Colab account alias used as a directory name under `colab-accounts/`.
pub fn validate_alias(alias: &str) -> Res<()> {
    if alias.is_empty() || alias.len() > 64 {
        return Err("Colab 账号别名长度须为 1..=64 个字符".into());
    }
    if alias.starts_with('.') || alias.contains("..") || alias.contains('/') || alias.contains('\\') {
        return Err(format!(
            "无效的 Colab 账号别名 {alias:?}：不能以 '.' 开头，也不能包含 '..' 或路径分隔符"
        ));
    }
    if !alias
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
    {
        return Err(format!(
            "无效的 Colab 账号别名 {alias:?}：仅支持 ASCII 字母、数字、'-'、'_'、'.'、'@'"
        ));
    }
    Ok(())
}

pub fn colab_accounts_root() -> PathBuf {
    state_dir().join(ACCOUNTS_DIR_NAME)
}

pub fn resolve_keyring_path() -> PathBuf {
    if let Some(override_path) = env::var_os("DELEGATE_COLAB_KEYRING_FILE").filter(|v| !v.is_empty())
    {
        return PathBuf::from(override_path);
    }
    home().join(".local/share/python_keyring").join(KEYRING_FILE_NAME)
}

fn account_slot_dir(accounts_dir: &Path, alias: &str) -> PathBuf {
    accounts_dir.join(alias)
}

fn account_keyring_path(accounts_dir: &Path, alias: &str) -> PathBuf {
    account_slot_dir(accounts_dir, alias).join(KEYRING_FILE_NAME)
}

fn accounts_meta_path(accounts_dir: &Path) -> PathBuf {
    accounts_dir.join(ACCOUNTS_META_FILE)
}

fn ensure_dir_0700(path: &Path) -> Res<()> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod 700 {}: {e}", path.display()))
}

fn ensure_secret_parent_0700(path: &Path, force_chmod: bool) -> Res<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let existed = parent.exists();
    if !existed {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if force_chmod || !existed || parent.file_name().and_then(|n| n.to_str()) == Some("python_keyring") {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod 700 {}: {e}", parent.display()))?;
    }
    Ok(())
}

/// Atomic secret file write with `0600` permissions from creation (no world-readable window).
fn write_secret_0600(path: &Path, data: &[u8], force_parent_0700: bool) -> Res<()> {
    ensure_secret_parent_0700(path, force_parent_0700)?;
    let tmp = atomic_tmp_path(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_data()?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(())
}

/// Fast, lock-free account alias listing for shell completion (reads directory entries only;
/// never hits the network, never invokes `colab`, and returns empty on any error).
pub fn list_account_aliases_for_completion(accounts_dir: &Path) -> Vec<String> {
    discover_stored_aliases(accounts_dir)
}

fn discover_stored_aliases(accounts_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(accounts_dir) else {
        return Vec::new();
    };
    let mut aliases = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if validate_alias(name).is_err() {
            continue;
        }
        if entry.path().join(KEYRING_FILE_NAME).is_file() {
            aliases.push(name.to_string());
        }
    }
    aliases.sort();
    aliases
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StoredAccountRecord {
    pub balance: f64,
    pub usage_rate: f64,
    pub active_assignments: u64,
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct AccountsStore {
    active: Option<String>,
    records: HashMap<String, StoredAccountRecord>,
}

fn read_accounts_store(accounts_dir: &Path) -> AccountsStore {
    let path = accounts_meta_path(accounts_dir);
    let Some(doc) = read_existing_doc(&path) else {
        return AccountsStore::default();
    };
    let active = value_str(&doc, &["active"]);
    let mut records = HashMap::new();
    if let Some(obj) = doc.get("accounts").and_then(Value::as_object) {
        for (alias, item) in obj {
            if !item.is_object() {
                continue;
            }
            records.insert(
                alias.clone(),
                StoredAccountRecord {
                    balance: value_f64(item, &["balance", "paidComputeUnitsBalance"]).unwrap_or(0.0),
                    usage_rate: value_f64(item, &["usageRate", "rate", "consumptionRateHourly"])
                        .unwrap_or(0.0),
                    active_assignments: value_u64(item, &["activeAssignments", "assignmentsCount"])
                        .unwrap_or(0),
                    updated_at: value_str(item, &["updatedAt", "updated_at"]),
                },
            );
        }
    }
    AccountsStore { active, records }
}

fn write_accounts_store(accounts_dir: &Path, store: &AccountsStore) -> Res<()> {
    ensure_dir_0700(accounts_dir)?;
    let mut acc_map = Map::new();
    let mut keys: Vec<&String> = store.records.keys().collect();
    keys.sort();
    for alias in keys {
        let rec = &store.records[alias];
        let mut entry = json!({
            "balance": rec.balance,
            "usageRate": rec.usage_rate,
            "activeAssignments": rec.active_assignments,
        });
        if let Some(ref ts) = rec.updated_at {
            entry["updatedAt"] = json!(ts);
        }
        acc_map.insert(alias.clone(), entry);
    }
    let mut doc = json!({
        "schemaVersion": 1,
        "accounts": Value::Object(acc_map),
    });
    if let Some(ref act) = store.active {
        doc["active"] = json!(act);
    }
    let body = serde_json::to_vec_pretty(&doc).map_err(|e| format!("serialize accounts.json: {e}"))?;
    write_secret_0600(&accounts_meta_path(accounts_dir), &body, true)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColabAccountListItem {
    pub id: String,
    pub active: bool,
    pub balance: f64,
    pub usage_rate: f64,
    pub active_assignments: u64,
    pub updated_at: Option<String>,
}

impl ColabAccountListItem {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "id": self.id,
            "active": self.active,
            "isLocal": self.active,
            "balance": self.balance,
            "usageRate": self.usage_rate,
            "activeAssignments": self.active_assignments,
        });
        if let Some(ref ts) = self.updated_at {
            obj["updatedAt"] = json!(ts);
        }
        obj
    }
}

/// Merge stored account records with any fresher cached entries from existing `colab-status.json`.
fn build_account_list_items(
    aliases: &[String],
    store: &AccountsStore,
    existing_status: Option<&Value>,
) -> (Option<String>, Vec<ColabAccountListItem>) {
    let mut status_by_id: HashMap<String, &Value> = HashMap::new();
    if let Some(arr) = existing_status
        .and_then(|d| d.get("accounts"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(id) = value_str(item, &["id", "name", "email", "account"]) {
                status_by_id.insert(id, item);
            }
        }
    }

    let active = store
        .active
        .as_deref()
        .filter(|a| aliases.iter().any(|x| x == a))
        .map(str::to_string)
        .or_else(|| {
            existing_status
                .and_then(|d| value_str(d, &["account", "accountId"]))
                .filter(|a| aliases.iter().any(|x| x == a))
        });

    let mut items = Vec::with_capacity(aliases.len());
    for alias in aliases {
        let stored = store.records.get(alias);
        let status_item = status_by_id.get(alias).copied();

        let stored_ts = stored
            .and_then(|r| r.updated_at.as_deref())
            .and_then(parse_timestamp_str);
        let status_ts = status_item
            .and_then(|v| v.get("updatedAt").or_else(|| v.get("updated_at")))
            .and_then(parse_timestamp_value);

        let use_status = match (stored, status_item) {
            (None, Some(_)) => true,
            (Some(_), Some(_)) => match (stored_ts, status_ts) {
                (Some(a), Some(b)) => b > a,
                (None, Some(_)) => true,
                _ => false,
            },
            _ => false,
        };

        let (balance, usage_rate, active_assignments, updated_at) = if use_status {
            let v = status_item.unwrap();
            (
                value_f64(v, &["balance", "paidComputeUnitsBalance"]).unwrap_or(0.0),
                value_f64(v, &["usageRate", "rate", "consumptionRateHourly"]).unwrap_or(0.0),
                value_u64(v, &["activeAssignments", "assignmentsCount"]).unwrap_or(0),
                value_str(v, &["updatedAt", "updated_at"]),
            )
        } else if let Some(rec) = stored {
            (
                rec.balance,
                rec.usage_rate,
                rec.active_assignments,
                rec.updated_at.clone(),
            )
        } else {
            (0.0, 0.0, 0, None)
        };

        items.push(ColabAccountListItem {
            id: alias.clone(),
            active: active.as_deref() == Some(alias.as_str()),
            balance,
            usage_rate,
            active_assignments,
            updated_at,
        });
    }

    (active, items)
}

/// Atomically sync `accounts: [...]`, active account marker, and multi-account totals into a
/// `colab-status.json` document while preserving existing wrapper metadata and sessions.
fn sync_accounts_into_doc(
    existing: Option<Value>,
    active: Option<&str>,
    items: &[ColabAccountListItem],
    now: i64,
) -> Value {
    let mut doc = match existing {
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };

    let mut prev_by_id: HashMap<String, Value> = HashMap::new();
    if let Some(arr) = doc.get("accounts").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = value_str(item, &["id", "name", "email", "account"]) {
                prev_by_id.insert(id, item.clone());
            }
        }
    }

    let mut accounts_arr: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        let mut entry = prev_by_id
            .get(&item.id)
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        entry["id"] = json!(item.id);
        entry["balance"] = json!(item.balance);
        entry["usageRate"] = json!(item.usage_rate);
        entry["activeAssignments"] = json!(item.active_assignments);
        entry["active"] = json!(item.active);
        entry["isLocal"] = json!(item.active);
        if !item.active {
            if let Some(obj) = entry.as_object_mut() {
                obj.remove("default");
            }
        }
        if let Some(ref ts) = item.updated_at {
            entry["updatedAt"] = json!(ts);
        }
        if item.active_assignments == 0 {
            entry["sessions"] = json!([]);
        }
        accounts_arr.push(entry);
    }

    let total_balance: f64 = items.iter().map(|i| i.balance).sum();
    let total_rate: f64 = items.iter().map(|i| i.usage_rate).sum();
    let total_active: u64 = items.iter().map(|i| i.active_assignments).sum();

    doc["schemaVersion"] = json!(1);
    if doc.get("updatedAt").is_none() {
        doc["updatedAt"] = json!(format_utc_iso(now));
    }
    match active {
        Some(act) => doc["account"] = json!(act),
        None => {
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("account");
            }
        }
    }
    doc["accounts"] = Value::Array(accounts_arr);
    doc["balance"] = json!(total_balance);
    doc["usageRate"] = json!(total_rate);
    doc["activeAssignments"] = json!(total_active);
    if doc.get("sessions").is_none() {
        doc["sessions"] = json!([]);
    }
    doc
}

#[derive(Debug)]
pub struct LoginOutcome {
    pub alias: String,
    pub usage: ParsedUsage,
    pub accounts: Vec<ColabAccountListItem>,
    pub total_balance: f64,
    pub snapshot_path: PathBuf,
    pub status_file: PathBuf,
}

/// Interactive `delegate colab login <alias>`: runs `colab usage` with inherited stdio and NO
/// timeout so interactive OAuth is never cut off, then atomically snapshots `keyring_pass.cfg`
/// with mode `0600`, fetches usage/sessions, updates `accounts.json` and `colab-status.json`.
pub fn run_login(
    alias: &str,
    accounts_dir: &Path,
    keyring_file: &Path,
    status_file: &Path,
    colab_bin: Option<&Path>,
    now: i64,
    refresh_timeout: Duration,
) -> Res<LoginOutcome> {
    validate_alias(alias)?;
    let bin = colab_bin.ok_or_else(|| {
        "未检测到 colab 命令，无法登录（请先安装 google-colab-cli 或设置 DELEGATE_COLAB_BIN）"
            .to_string()
    })?;

    // Interactive OAuth: inherit stdio and do NOT apply the 5s status timeout.
    let status = Command::new(bin)
        .arg("usage")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("启动 {} 失败：{e}", bin.display()))?;
    if !status.success() {
        return Err(format!(
            "colab usage 登录失败（exit {}）",
            status.code().unwrap_or(-1)
        ));
    }

    if !keyring_file.is_file() {
        return Err(format!(
            "登录完成但未找到 Colab 凭据文件：{}（请确认 OAuth 授权已完成）",
            keyring_file.display()
        ));
    }
    let keyring_bytes = fs::read(keyring_file)
        .map_err(|e| format!("读取凭据文件 {} 失败：{e}", keyring_file.display()))?;
    if keyring_bytes.is_empty() {
        return Err(format!("Colab 凭据文件为空：{}", keyring_file.display()));
    }

    ensure_dir_0700(accounts_dir)?;
    let slot_dir = account_slot_dir(accounts_dir, alias);
    ensure_dir_0700(&slot_dir)?;
    let snapshot_path = account_keyring_path(accounts_dir, alias);
    write_secret_0600(&snapshot_path, &keyring_bytes, true)?;

    // Fetch live usage (and best-effort sessions) to record the balance immediately.
    let usage = fetch_live_usage(bin, refresh_timeout)?;
    let sessions = fetch_live_sessions(bin, refresh_timeout).unwrap_or_default();

    let now_iso = format_utc_iso(now);
    let mut store = read_accounts_store(accounts_dir);
    store.active = Some(alias.to_string());
    store.records.insert(
        alias.to_string(),
        StoredAccountRecord {
            balance: usage.balance,
            usage_rate: usage.usage_rate,
            active_assignments: usage.active_assignments,
            updated_at: Some(now_iso),
        },
    );
    write_accounts_store(accounts_dir, &store)?;

    let existing = read_existing_doc(status_file);
    let aliases = discover_stored_aliases(accounts_dir);
    let (active, items) = build_account_list_items(&aliases, &store, existing.as_ref());
    let synced = sync_accounts_into_doc(existing, active.as_deref(), &items, now);
    let mut merged = merge_refresh_into_doc(Some(synced), &usage, &sessions, now);
    if let Some(accounts) = merged.get_mut("accounts").and_then(Value::as_array_mut) {
        for acc in accounts {
            if value_str(acc, &["id", "name", "email"]).as_deref() == Some(alias) {
                if let Some(obj) = acc.as_object_mut() {
                    clear_auth_failed_fields(obj);
                }
            }
        }
    }
    write_json(status_file, &merged)?;

    let total_balance: f64 = items.iter().map(|i| i.balance).sum();
    Ok(LoginOutcome {
        alias: alias.to_string(),
        usage,
        accounts: items,
        total_balance,
        snapshot_path,
        status_file: status_file.to_path_buf(),
    })
}

pub fn render_login_json(outcome: &LoginOutcome) -> Value {
    json!({
        "loggedIn": true,
        "account": outcome.alias,
        "active": outcome.alias,
        "balance": outcome.usage.balance,
        "usageRate": outcome.usage.usage_rate,
        "activeAssignments": outcome.usage.active_assignments,
        "totalBalance": outcome.total_balance,
        "accounts": outcome.accounts.iter().map(ColabAccountListItem::to_json).collect::<Vec<_>>(),
        "snapshotPath": outcome.snapshot_path.to_string_lossy(),
        "statusFile": outcome.status_file.to_string_lossy(),
    })
}

pub fn render_login_human(outcome: &LoginOutcome) -> String {
    format!(
        "Colab 账号 {} 登录并快照成功（已激活） · 余额 {:.2} CU · 速率 {:.2} CU/h · 活跃实例 {} · 多账号总余额 {:.2} CU（共 {} 个账号）",
        outcome.alias,
        outcome.usage.balance,
        outcome.usage.usage_rate,
        outcome.usage.active_assignments,
        outcome.total_balance,
        outcome.accounts.len()
    )
}

#[derive(Debug)]
pub struct ListOutcome {
    pub colab_installed: bool,
    pub active: Option<String>,
    pub accounts: Vec<ColabAccountListItem>,
    pub total_balance: f64,
    pub total_usage_rate: f64,
    pub total_active_assignments: u64,
    pub status_file: PathBuf,
}

pub fn run_list(
    accounts_dir: &Path,
    status_file: &Path,
    colab_installed: bool,
    now: i64,
) -> Res<ListOutcome> {
    let aliases = discover_stored_aliases(accounts_dir);
    if aliases.is_empty() {
        return Ok(ListOutcome {
            colab_installed,
            active: None,
            accounts: Vec::new(),
            total_balance: 0.0,
            total_usage_rate: 0.0,
            total_active_assignments: 0,
            status_file: status_file.to_path_buf(),
        });
    }

    let store = read_accounts_store(accounts_dir);
    let existing = read_existing_doc(status_file);
    let (active, items) = build_account_list_items(&aliases, &store, existing.as_ref());

    let synced = sync_accounts_into_doc(existing, active.as_deref(), &items, now);
    write_json(status_file, &synced)?;

    let total_balance: f64 = items.iter().map(|i| i.balance).sum();
    let total_usage_rate: f64 = items.iter().map(|i| i.usage_rate).sum();
    let total_active_assignments: u64 = items.iter().map(|i| i.active_assignments).sum();

    Ok(ListOutcome {
        colab_installed,
        active,
        accounts: items,
        total_balance,
        total_usage_rate,
        total_active_assignments,
        status_file: status_file.to_path_buf(),
    })
}

pub fn render_list_json(outcome: &ListOutcome) -> Value {
    let configured = !outcome.accounts.is_empty();
    let mut obj = json!({
        "configured": configured,
        "colabInstalled": outcome.colab_installed,
        "active": outcome.active,
        "totalBalance": outcome.total_balance,
        "totalUsageRate": outcome.total_usage_rate,
        "totalActiveAssignments": outcome.total_active_assignments,
        "accounts": outcome.accounts.iter().map(ColabAccountListItem::to_json).collect::<Vec<_>>(),
        "statusFile": outcome.status_file.to_string_lossy(),
    });
    if !configured {
        obj["message"] = json!(if outcome.colab_installed {
            "未保存任何 Colab 账号"
        } else {
            "未保存任何 Colab 账号，且未检测到 colab 命令"
        });
    }
    obj
}

pub fn render_list_human(outcome: &ListOutcome) -> String {
    if outcome.accounts.is_empty() {
        return if outcome.colab_installed {
            "未保存任何 Colab 账号（运行 `delegate colab login <别名>` 登录并保存首个账号）"
                .to_string()
        } else {
            "未保存任何 Colab 账号，且未检测到 colab 命令（安装 google-colab-cli 后可用 `delegate colab login <别名>` 登录并保存账号）"
                .to_string()
        };
    }

    let mut lines = vec![format!(
        "Colab 账号列表（共 {} 个 · 总余额 {:.2} CU · 总速率 {:.2} CU/h · 活跃 {}）",
        outcome.accounts.len(),
        outcome.total_balance,
        outcome.total_usage_rate,
        outcome.total_active_assignments
    )];
    for acc in &outcome.accounts {
        let marker = if acc.active { "*" } else { " " };
        let active_tag = if acc.active { "（当前激活）" } else { "" };
        let updated = acc
            .updated_at
            .as_deref()
            .map(|ts| format!(" · 更新 {ts}"))
            .unwrap_or_default();
        lines.push(format!(
            "  {marker} {}{active_tag}：余额 {:.2} CU · 速率 {:.2} CU/h · 活跃 {}{updated}",
            acc.id, acc.balance, acc.usage_rate, acc.active_assignments
        ));
    }
    lines.join("\n")
}

#[derive(Debug)]
pub struct UseOutcome {
    pub alias: String,
    pub previous_active: Option<String>,
    pub forced: bool,
    pub refreshed: bool,
    pub refresh_error: Option<String>,
    pub usage: Option<ParsedUsage>,
    pub accounts: Vec<ColabAccountListItem>,
    pub total_balance: f64,
    pub status_file: PathBuf,
}

#[derive(Clone, Copy, Debug)]
pub struct ColabAccountPaths<'a> {
    pub accounts_dir: &'a Path,
    pub keyring_file: &'a Path,
    pub status_file: &'a Path,
}

/// Switch active Colab account manually (`delegate colab use <alias> [--force]`).
/// Unless `--force` is passed, checks `Active assignments == 0` via `colab usage` before replacing
/// `keyring_pass.cfg` (mode `0600`) so active GPUs cannot be orphaned, then immediately refreshes
/// `colab usage` to update the new account's balance and `colab-status.json`.
pub fn run_use(
    alias: &str,
    force: bool,
    paths: ColabAccountPaths<'_>,
    colab_bin: Option<&Path>,
    now: i64,
    timeout: Duration,
) -> Res<UseOutcome> {
    let ColabAccountPaths {
        accounts_dir,
        keyring_file,
        status_file,
    } = paths;
    validate_alias(alias)?;
    let slot_keyring = account_keyring_path(accounts_dir, alias);
    if !slot_keyring.is_file() {
        let existing_aliases = discover_stored_aliases(accounts_dir);
        let hint = if existing_aliases.is_empty() {
            format!("请先运行 `delegate colab login {alias}` 登录保存")
        } else {
            format!(
                "已保存账号：{}；或先运行 `delegate colab login {alias}`",
                existing_aliases.join(", ")
            )
        };
        return Err(format!("Colab 账号 '{alias}' 不存在（{hint}）"));
    }

    let bin = colab_bin.ok_or_else(|| {
        "未检测到 colab 命令，无法切换账号并刷新状态（请先安装 google-colab-cli 或设置 DELEGATE_COLAB_BIN）"
            .to_string()
    })?;

    let mut store = read_accounts_store(accounts_dir);
    let previous_active = store.active.clone();

    if !force {
        let pre_usage = fetch_live_usage(bin, timeout).map_err(|err| {
            format!(
                "切换前检查当前账号活跃实例失败（{err}）；如确认无运行中的 GPU，可加 `--force` 强制切换"
            )
        })?;
        if pre_usage.active_assignments > 0 {
            return Err(format!(
                "拒绝切换：当前 Colab 账号仍有 {} 个活跃实例（速率 {:.2} CU/h），直接切号会导致运行中的卡变成孤儿卡。请先运行 `delegate colab stop` 停机，或确认风险后加 `--force` 强制切换。",
                pre_usage.active_assignments, pre_usage.usage_rate
            ));
        }
        // Keep the previous account's cached balance fresh before switching away.
        if let Some(ref prev) = previous_active {
            if prev != alias {
                store.records.insert(
                    prev.clone(),
                    StoredAccountRecord {
                        balance: pre_usage.balance,
                        usage_rate: pre_usage.usage_rate,
                        active_assignments: pre_usage.active_assignments,
                        updated_at: Some(format_utc_iso(now)),
                    },
                );
            }
        }
    }

    let keyring_bytes = fs::read(&slot_keyring)
        .map_err(|e| format!("读取账号 '{alias}' 凭据 {} 失败：{e}", slot_keyring.display()))?;
    if keyring_bytes.is_empty() {
        return Err(format!(
            "账号 '{alias}' 的凭据快照为空：{}",
            slot_keyring.display()
        ));
    }

    // Atomically replace active keyring_pass.cfg with 0600 permissions.
    write_secret_0600(keyring_file, &keyring_bytes, false)?;

    store.active = Some(alias.to_string());

    // Immediately refresh `colab usage` (and best-effort `colab sessions`) for the switched account.
    let mut refreshed = false;
    let mut refresh_error = None;
    let mut live_usage = None;
    let mut live_sessions = Vec::new();
    match fetch_live_usage(bin, timeout) {
        Ok(usage) => {
            live_sessions = fetch_live_sessions(bin, timeout).unwrap_or_default();
            store.records.insert(
                alias.to_string(),
                StoredAccountRecord {
                    balance: usage.balance,
                    usage_rate: usage.usage_rate,
                    active_assignments: usage.active_assignments,
                    updated_at: Some(format_utc_iso(now)),
                },
            );
            refreshed = true;
            live_usage = Some(usage);
        }
        Err(err) => {
            refresh_error = Some(err);
        }
    }

    write_accounts_store(accounts_dir, &store)?;

    let existing = read_existing_doc(status_file);
    let aliases = discover_stored_aliases(accounts_dir);
    let (active, items) = build_account_list_items(&aliases, &store, existing.as_ref());
    let synced = sync_accounts_into_doc(existing, active.as_deref(), &items, now);
    let mut final_doc = if let Some(ref usage) = live_usage {
        merge_refresh_into_doc(Some(synced), usage, &live_sessions, now)
    } else {
        synced
    };
    if let Some(ref err) = refresh_error {
        if crate::agy_accounts::is_auth_failure_error(err) {
            record_auth_failure_in_doc(&mut final_doc, Some(alias), now, err);
        }
    }
    write_json(status_file, &final_doc)?;

    let total_balance: f64 = items.iter().map(|i| i.balance).sum();
    Ok(UseOutcome {
        alias: alias.to_string(),
        previous_active,
        forced: force,
        refreshed,
        refresh_error,
        usage: live_usage,
        accounts: items,
        total_balance,
        status_file: status_file.to_path_buf(),
    })
}

pub fn render_use_json(outcome: &UseOutcome) -> Value {
    let mut obj = json!({
        "switched": true,
        "account": outcome.alias,
        "previousAccount": outcome.previous_active,
        "forced": outcome.forced,
        "refreshed": outcome.refreshed,
        "totalBalance": outcome.total_balance,
        "accounts": outcome.accounts.iter().map(ColabAccountListItem::to_json).collect::<Vec<_>>(),
        "statusFile": outcome.status_file.to_string_lossy(),
    });
    if let Some(ref usage) = outcome.usage {
        obj["balance"] = json!(usage.balance);
        obj["usageRate"] = json!(usage.usage_rate);
        obj["activeAssignments"] = json!(usage.active_assignments);
    }
    if let Some(ref err) = outcome.refresh_error {
        obj["refreshError"] = json!(err);
    }
    obj
}

pub fn render_use_human(outcome: &UseOutcome) -> String {
    let mut lines = Vec::new();
    let force_tag = if outcome.forced { "（--force）" } else { "" };
    if let Some(ref usage) = outcome.usage {
        lines.push(format!(
            "已切换 Colab 账号至 {}{force_tag} · 余额 {:.2} CU · 速率 {:.2} CU/h · 活跃实例 {} · 多账号总余额 {:.2} CU",
            outcome.alias,
            usage.balance,
            usage.usage_rate,
            usage.active_assignments,
            outcome.total_balance
        ));
    } else {
        lines.push(format!(
            "已切换 Colab 账号至 {}{force_tag} · 多账号总余额 {:.2} CU",
            outcome.alias, outcome.total_balance
        ));
    }
    if let Some(ref err) = outcome.refresh_error {
        lines.push(format!("提示：切号后刷新状态失败：{err}"));
    }
    lines.join("\n")
}

/// CLI entrypoint for `delegate colab <status|stop|login|list|use> ...`.
pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return status_cmd(&[]);
    };
    match first.as_str() {
        "status" => status_cmd(rest),
        "stop" => stop_cmd(rest),
        "login" => login_cmd(rest),
        "list" => list_cmd(rest),
        "use" => use_cmd(rest),
        "--json" => status_cmd(args),
        "-h" | "--help" => {
            crate::help::print(Some("colab"));
            Ok(0)
        }
        other => Err(format!(
            "unknown colab subcommand '{other}' (expected: {})",
            COLAB_SUBCOMMANDS.join(", ")
        )),
    }
}

fn status_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("colab"));
                return Ok(0);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    "delegate colab status [--json]",
                ));
            }
        }
    }
    let status_file = resolve_status_path();
    let bin = resolve_colab_bin();
    let now = epoch() as i64;
    let outcome = run_status(
        &status_file,
        bin.as_deref(),
        now,
        Duration::from_secs(STATUS_CMD_TIMEOUT_SECS),
        default_pid_alive,
    )?;
    if json_mode {
        println!("{}", render_status_json(&outcome));
    } else {
        println!("{}", render_status_human(&outcome));
    }
    Ok(0)
}

fn stop_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = output::json_enabled();
    let mut session_name: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("colab"));
                return Ok(0);
            }
            "-s" | "--session" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --session: expected a session name")?
                    }
                };
                session_name = Some(raw);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["-s", "--session", "--json"],
                    "delegate colab stop [session_name] [--json]",
                ));
            }
            _ => {
                if session_name.is_some() {
                    return Err("usage: delegate colab stop [session_name] [--json]".into());
                }
                session_name = Some(a.clone());
            }
        }
        i += 1;
    }

    let status_file = resolve_status_path();
    let bin = resolve_colab_bin();
    let now = epoch() as i64;
    let outcome = run_stop(
        &status_file,
        bin.as_deref(),
        session_name.as_deref(),
        now,
        Duration::from_secs(STOP_CMD_TIMEOUT_SECS),
        Duration::from_secs(STATUS_CMD_TIMEOUT_SECS),
        default_pid_alive,
    )?;
    if json_mode {
        println!("{}", render_stop_json(&outcome));
    } else {
        println!("{}", render_stop_human(&outcome));
    }
    Ok(0)
}

fn login_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = output::json_enabled();
    let mut alias: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("colab"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    "delegate colab login <别名> [--json]",
                ));
            }
            _ => {
                if alias.is_some() {
                    return Err("usage: delegate colab login <别名> [--json]".into());
                }
                alias = Some(a.clone());
            }
        }
    }
    let Some(alias) = alias else {
        return Err("缺少账号别名：usage: delegate colab login <别名> [--json]".into());
    };

    let accounts_dir = colab_accounts_root();
    let keyring_file = resolve_keyring_path();
    let status_file = resolve_status_path();
    let bin = resolve_colab_bin();
    let now = epoch() as i64;
    let outcome = run_login(
        &alias,
        &accounts_dir,
        &keyring_file,
        &status_file,
        bin.as_deref(),
        now,
        Duration::from_secs(STATUS_CMD_TIMEOUT_SECS),
    )?;
    if json_mode {
        println!("{}", render_login_json(&outcome));
    } else {
        println!("{}", render_login_human(&outcome));
    }
    Ok(0)
}

fn list_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = output::json_enabled();
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "-h" | "--help" => {
                crate::help::print(Some("colab"));
                return Ok(0);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--json"],
                    "delegate colab list [--json]",
                ));
            }
        }
    }

    let accounts_dir = colab_accounts_root();
    let status_file = resolve_status_path();
    let colab_installed = resolve_colab_bin().is_some();
    let now = epoch() as i64;
    let outcome = run_list(&accounts_dir, &status_file, colab_installed, now)?;
    if json_mode {
        println!("{}", render_list_json(&outcome));
    } else {
        println!("{}", render_list_human(&outcome));
    }
    Ok(0)
}

fn use_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = output::json_enabled();
    let mut force = false;
    let mut alias: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--json" => json_mode = true,
            "--force" => force = true,
            "-h" | "--help" => {
                crate::help::print(Some("colab"));
                return Ok(0);
            }
            _ if a.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--force", "--json"],
                    "delegate colab use <别名> [--force] [--json]",
                ));
            }
            _ => {
                if alias.is_some() {
                    return Err("usage: delegate colab use <别名> [--force] [--json]".into());
                }
                alias = Some(a.clone());
            }
        }
    }
    let Some(alias) = alias else {
        return Err("缺少账号别名：usage: delegate colab use <别名> [--force] [--json]".into());
    };

    let accounts_dir = colab_accounts_root();
    let keyring_file = resolve_keyring_path();
    let status_file = resolve_status_path();
    let bin = resolve_colab_bin();
    let now = epoch() as i64;
    let outcome = run_use(
        &alias,
        force,
        ColabAccountPaths {
            accounts_dir: &accounts_dir,
            keyring_file: &keyring_file,
            status_file: &status_file,
        },
        bin.as_deref(),
        now,
        Duration::from_secs(STATUS_CMD_TIMEOUT_SECS),
    )?;
    if json_mode {
        println!("{}", render_use_json(&outcome));
    } else {
        println!("{}", render_use_human(&outcome));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "delegate-colab-test-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }

    #[test]
    fn parses_real_google_colab_cli_0_8_0_usage_and_sessions_fixtures() {
        let usage_raw = include_str!("../../../tests/fixtures/google-colab-cli-0.8.0/usage.txt");
        let parsed = parse_usage_output(usage_raw).expect("parse usage.txt");
        assert!((parsed.balance - 100.0).abs() < 1e-6);
        assert!((parsed.usage_rate - 1.96).abs() < 1e-6);
        assert_eq!(parsed.active_assignments, 1);

        let usage_idle_raw =
            include_str!("../../../tests/fixtures/google-colab-cli-0.8.0/usage_idle.txt");
        let parsed_idle = parse_usage_output(usage_idle_raw).expect("parse usage_idle.txt");
        assert!((parsed_idle.balance - 98.04).abs() < 1e-6);
        assert!((parsed_idle.usage_rate - 0.0).abs() < 1e-6);
        assert_eq!(parsed_idle.active_assignments, 0);

        let sessions_raw =
            include_str!("../../../tests/fixtures/google-colab-cli-0.8.0/sessions.txt");
        let sessions = parse_sessions_output(sessions_raw);
        assert_eq!(sessions.len(), 3);
        assert_eq!(
            sessions[0],
            ParsedSession {
                name: "train-a100".into(),
                endpoint: "m-s-abc123def".into(),
                hardware: "A100".into(),
                shape: "High-RAM".into(),
                variant: "GPU".into(),
            }
        );
        assert_eq!(sessions[1].name, "?");
        assert_eq!(sessions[1].hardware, "T4");
        assert_eq!(sessions[2].name, "cpu-dev");
        assert_eq!(sessions[2].hardware, "CPU");
        assert_eq!(sessions[2].variant, "DEFAULT");

        let empty_raw =
            include_str!("../../../tests/fixtures/google-colab-cli-0.8.0/sessions_empty.txt");
        assert!(parse_sessions_output(empty_raw).is_empty());
    }

    #[test]
    fn parses_flexible_timestamps() {
        let base = iso_epoch("2026-11-30T06:00:00Z").unwrap();
        assert_eq!(parse_timestamp_str("2026-11-30T06:00:00Z"), Some(base));
        assert_eq!(parse_timestamp_str("2026-11-30T06:00:00.456Z"), Some(base));
        assert_eq!(
            parse_timestamp_str("2026-11-30T14:00:00+08:00"),
            Some(base)
        );
        assert_eq!(parse_timestamp_value(&json!(base)), Some(base));
        assert_eq!(parse_timestamp_value(&json!(base * 1000)), Some(base));
    }

    #[test]
    fn idle_detection_dead_pid_log_stale_and_orphan_assignment() {
        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
        let file = PathBuf::from("/tmp/colab-status.json");

        // 1. Healthy training: alive PID + fresh log (2m ago) => no idle alert, compact status line.
        let healthy = json!({
            "updatedAt": "2026-11-30T06:29:00Z",
            "balance": 85.4,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "train-a100",
                "endpoint": "m-s-abc",
                "gpu": "A100",
                "localPid": 4242,
                "runName": "lora-v3",
                "step": 420,
                "lastLogAt": "2026-11-30T06:28:00Z"
            }]
        });
        let snap = evaluate_document(&healthy, file.clone(), now, |pid| pid == 4242);
        assert!(!snap.has_idle_alert());
        assert_eq!(
            snap.format_status_compact_line().as_deref(),
            Some("Colab: A100 · 1.96 CU/h · 剩 85.40 CU · lora-v3 step 420")
        );

        // 2. Rule 1: Dead PID => idle alert even if log was recent.
        let snap_dead = evaluate_document(&healthy, file.clone(), now, |_| false);
        assert_eq!(snap_dead.idle_alerts.len(), 1);
        assert_eq!(snap_dead.idle_alerts[0].reason_code, "dead_pid");
        assert_eq!(
            snap_dead.idle_alerts[0].format_pending_line(),
            "[Colab 空转] A100 空转 2m (1.96 CU/h) · 下一步：delegate colab stop train-a100"
        );
        assert!(snap_dead.format_status_compact_line().is_none());

        // 3. Rule 2: Alive PID, but lastLogAt > 5m ago (8m) => idle alert.
        let stale_log = json!({
            "updatedAt": "2026-11-30T06:29:00Z",
            "balance": 85.4,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "train-a100",
                "gpu": "A100",
                "localPid": 4242,
                "lastLogAt": "2026-11-30T06:22:00Z"
            }]
        });
        let snap_stale = evaluate_document(&stale_log, file.clone(), now, |pid| pid == 4242);
        assert_eq!(snap_stale.idle_alerts.len(), 1);
        assert_eq!(snap_stale.idle_alerts[0].reason_code, "log_stale");
        assert_eq!(snap_stale.idle_alerts[0].idle_mins, 8);
        assert_eq!(
            snap_stale.idle_alerts[0].format_pending_line(),
            "[Colab 空转] A100 空转 8m (1.96 CU/h) · 下一步：delegate colab stop train-a100"
        );

        // 4. Rule 2 boundary: exactly 5m (300s) is NOT > 5m.
        let boundary_log = json!({
            "updatedAt": "2026-11-30T06:29:00Z",
            "balance": 85.4,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "train-a100",
                "gpu": "A100",
                "localPid": 4242,
                "lastLogAt": "2026-11-30T06:25:00Z"
            }]
        });
        assert!(!evaluate_document(&boundary_log, file.clone(), now, |pid| pid == 4242).has_idle_alert());

        // 5. Rule 3: Orphan assignment (activeAssignments > 0, empty sessions, > 2m).
        let orphan_doc = json!({
            "updatedAt": "2026-11-30T06:29:00Z",
            "orphanSinceAt": "2026-11-30T06:25:00Z",
            "balance": 50.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": []
        });
        let snap_orphan = evaluate_document(&orphan_doc, file.clone(), now, |_| true);
        assert_eq!(snap_orphan.idle_alerts.len(), 1);
        assert_eq!(snap_orphan.idle_alerts[0].reason_code, "orphan_assignment");
        assert_eq!(snap_orphan.idle_alerts[0].idle_mins, 5);
        assert_eq!(
            snap_orphan.idle_alerts[0].format_pending_line(),
            "[Colab 空转] Colab GPU 空转 5m (1.96 CU/h) · 下一步：delegate colab stop"
        );

        // 6. Rule 3 grace: < 2m does not trigger yet.
        let orphan_young = json!({
            "updatedAt": "2026-11-30T06:29:30Z",
            "orphanSinceAt": "2026-11-30T06:29:00Z",
            "balance": 50.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": []
        });
        assert!(!evaluate_document(&orphan_young, file.clone(), now, |_| true).has_idle_alert());

        // 7. activeAssignments == 0 never triggers even with old stale session metadata.
        let inactive = json!({
            "updatedAt": "2026-11-30T06:00:00Z",
            "balance": 50.0,
            "usageRate": 0.0,
            "activeAssignments": 0,
            "sessions": [{
                "name": "old",
                "gpu": "A100",
                "localPid": 999999,
                "lastLogAt": "2026-11-30T05:00:00Z"
            }]
        });
        assert!(!evaluate_document(&inactive, file, now, |_| false).has_idle_alert());
    }

    #[test]
    fn multi_account_aggregation_in_human_and_json() {
        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
        let doc = json!({
            "updatedAt": "2026-11-30T06:29:00Z",
            "accounts": [
                {
                    "id": "main@example.com",
                    "label": "主号",
                    "balance": 60.5,
                    "usageRate": 1.96,
                    "activeAssignments": 1,
                    "sessions": [{
                        "name": "s1",
                        "endpoint": "m-s-1",
                        "gpu": "A100",
                        "localPid": 1001,
                        "lastLogAt": "2026-11-30T06:29:00Z"
                    }]
                },
                {
                    "id": "backup@example.com",
                    "label": "备号",
                    "balance": 39.5,
                    "usageRate": 0.0,
                    "activeAssignments": 0,
                    "sessions": []
                }
            ]
        });
        let snap = evaluate_document(&doc, PathBuf::from("/tmp/s.json"), now, |pid| pid == 1001);
        assert_eq!(snap.accounts.len(), 2);
        assert!((snap.balance - 100.0).abs() < 1e-6);
        assert!((snap.usage_rate - 1.96).abs() < 1e-6);
        assert_eq!(snap.active_assignments, 1);
        assert_eq!(snap.sessions.len(), 1);
        assert!(!snap.has_idle_alert());

        let outcome = StatusOutcome {
            configured: true,
            refreshed: false,
            refresh_error: None,
            snapshot: Some(snap),
            status_file: PathBuf::from("/tmp/s.json"),
        };
        let human = render_status_human(&outcome);
        assert!(human.contains("总余额 100.00 CU"), "human={human}");
        assert!(human.contains("main@example.com（主号）：余额 60.50 CU"), "human={human}");
        assert!(human.contains("backup@example.com（备号）：余额 39.50 CU"), "human={human}");

        let js = render_status_json(&outcome);
        assert!((js["balance"].as_f64().unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(js["accounts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn colab_status_gracefully_degrades_when_unconfigured() {
        let dir = temp_dir("unconfigured");
        let status_file = dir.join("colab-status.json");
        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
        let out = run_status(&status_file, None, now, Duration::from_secs(5), |_| true).unwrap();
        assert!(!out.configured);
        assert!(out.snapshot.is_none());
        let human = render_status_human(&out);
        assert!(human.contains("未配置 Colab"), "human={human}");
        let js = render_status_json(&out);
        assert_eq!(js["configured"], json!(false));
        assert_eq!(js["message"], json!("未配置 Colab"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_status_and_stop_with_mock_binary_preserve_wrapper_fields_and_refresh() {
        let dir = temp_dir("mock-bin");
        let status_file = dir.join("colab-status.json");
        let state_marker = dir.join("stopped.flag");
        let args_log = dir.join("args.log");

        // Pre-seed status file with wrapper-written fields (`localPid`, `runName`, `step`, `lastLogAt`).
        let seed = json!({
            "updatedAt": "2026-11-30T06:20:00Z",
            "balance": 102.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "customKeep": "yes",
            "sessions": [{
                "name": "train-a100",
                "endpoint": "m-s-abc123def",
                "gpu": "A100",
                "localPid": 7777,
                "runName": "lora-v3",
                "step": 420,
                "lastLogAt": "2026-11-30T06:29:00Z"
            }]
        });
        write_json(&status_file, &seed).unwrap();

        let mock_bin = write_mock_script(
            &dir,
            "mock-colab",
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "{args_log}"
case "${{1:-}}" in
  usage)
    if [ -f "{marker}" ]; then
      printf 'Current balance: 98.04 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n'
    else
      printf 'Current balance: 100.00 compute units\nUsage rate: 1.96/hr\nActive assignments: 1\n'
    fi
    ;;
  sessions)
    if [ -f "{marker}" ]; then
      printf '[colab] No active sessions found on server.\n'
    else
      printf '[train-a100] m-s-abc123def | Hardware: A100 | Shape: High-RAM | Variant: GPU\n'
    fi
    ;;
  stop)
    if [ "${{2:-}}" = "-s" ] && [ "${{3:-}}" = "missing" ]; then
      printf "[colab] Session 'missing' not found.\n"
      exit 0
    fi
    touch "{marker}"
    printf "[colab] Stopping session 'train-a100'...\n[colab] Session terminated.\n"
    ;;
  *)
    exit 2
    ;;
esac
"#,
                args_log = args_log.display(),
                marker = state_marker.display()
            ),
        );

        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();

        // 1. `colab status` refreshes from mock and preserves wrapper fields.
        let st_out = run_status(
            &status_file,
            Some(&mock_bin),
            now,
            Duration::from_secs(5),
            |pid| pid == 7777,
        )
        .unwrap();
        assert!(st_out.configured);
        assert!(st_out.refreshed);
        let snap = st_out.snapshot.as_ref().unwrap();
        assert!((snap.balance - 100.0).abs() < 1e-6);
        assert_eq!(snap.active_assignments, 1);
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].local_pid, Some(7777));
        assert_eq!(snap.sessions[0].run_name.as_deref(), Some("lora-v3"));
        assert_eq!(snap.sessions[0].step.as_deref(), Some("420"));
        assert_eq!(snap.sessions[0].shape, "High-RAM");
        // Verify custom top-level field survived atomic write-back.
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&status_file).unwrap()).unwrap();
        assert_eq!(on_disk["customKeep"], json!("yes"));

        // 2. `colab stop missing` catches 0-exit "not found" message from google-colab-cli.
        let err = run_stop(
            &status_file,
            Some(&mock_bin),
            Some("missing"),
            now,
            Duration::from_secs(5),
            Duration::from_secs(5),
            |_| true,
        )
        .unwrap_err();
        assert!(err.contains("未找到"), "err={err}");

        // 3. `colab stop train-a100` runs `colab stop -s train-a100`, refreshes & updates status file.
        let stop_out = run_stop(
            &status_file,
            Some(&mock_bin),
            Some("train-a100"),
            now + 60,
            Duration::from_secs(5),
            Duration::from_secs(5),
            |_| true,
        )
        .unwrap();
        let stop_snap = stop_out.snapshot.as_ref().unwrap();
        assert_eq!(stop_snap.active_assignments, 0);
        assert!((stop_snap.balance - 98.04).abs() < 1e-6);
        assert!(stop_snap.sessions.is_empty());
        let stop_human = render_stop_human(&stop_out);
        assert!(stop_human.contains("Colab 已停机（train-a100）"), "human={stop_human}");
        assert!(stop_human.contains("剩余 98.04 CU"), "human={stop_human}");

        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("stop -s train-a100"), "args={logged}");

        // Verify disk file now reflects 0 active assignments.
        let readonly = inspect_readonly_path(&status_file, now + 60).unwrap();
        assert_eq!(readonly.active_assignments, 0);
        assert!(!readonly.has_idle_alert());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_status_timeout_degrades_to_cached_file() {
        let dir = temp_dir("timeout");
        let status_file = dir.join("colab-status.json");
        let seed = json!({
            "updatedAt": "2026-11-30T06:28:00Z",
            "balance": 42.0,
            "usageRate": 1.96,
            "activeAssignments": 1,
            "sessions": [{
                "name": "s1",
                "gpu": "T4",
                "localPid": 123,
                "lastLogAt": "2026-11-30T06:28:00Z"
            }]
        });
        write_json(&status_file, &seed).unwrap();

        let slow_bin = write_mock_script(&dir, "slow-colab", "#!/usr/bin/env bash\nsleep 5\n");
        let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
        let out = run_status(
            &status_file,
            Some(&slow_bin),
            now,
            Duration::from_millis(150),
            |pid| pid == 123,
        )
        .unwrap();
        assert!(out.configured);
        assert!(!out.refreshed);
        assert!(out.refresh_error.as_deref().unwrap_or("").contains("超时"));
        assert!((out.snapshot.as_ref().unwrap().balance - 42.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_alias_validation_rejects_traversal_and_invalid_chars() {
        assert!(validate_alias("main").is_ok());
        assert!(validate_alias("backup-1").is_ok());
        assert!(validate_alias("acc_2.pro").is_ok());
        assert!(validate_alias("user@example.com").is_ok());

        assert!(validate_alias("").is_err());
        assert!(validate_alias(".hidden").is_err());
        assert!(validate_alias("..").is_err());
        assert!(validate_alias("a..b").is_err());
        assert!(validate_alias("a/b").is_err());
        assert!(validate_alias("a\\b").is_err());
        assert!(validate_alias("bad alias").is_err());
    }

    #[test]
    fn colab_list_gracefully_handles_empty_without_colab_bin() {
        let dir = temp_dir("list-empty");
        let accounts_dir = dir.join("colab-accounts");
        let status_file = dir.join("colab-status.json");
        let now = iso_epoch("2026-11-30T07:00:00Z").unwrap();

        let out = run_list(&accounts_dir, &status_file, false, now).unwrap();
        assert!(out.accounts.is_empty());
        assert!(!out.colab_installed);
        assert!(!status_file.exists());

        let human = render_list_human(&out);
        assert!(human.contains("未保存任何 Colab 账号"), "human={human}");
        assert!(human.contains("未检测到 colab"), "human={human}");

        let js = render_list_json(&out);
        assert_eq!(js["configured"], json!(false));
        assert_eq!(js["colabInstalled"], json!(false));
        assert_eq!(js["accounts"].as_array().unwrap().len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_login_list_use_permissions_and_active_guard() {
        let dir = temp_dir("multi-account");
        let accounts_dir = dir.join("colab-accounts");
        let keyring_dir = dir.join("python_keyring");
        let keyring_file = keyring_dir.join("keyring_pass.cfg");
        let status_file = dir.join("colab-status.json");
        let next_token_file = dir.join("next_oauth_token.txt");
        let main_active_flag = dir.join("main_active.flag");

        // Seed status file with a wrapper field to verify preservation across list/login/use.
        write_json(
            &status_file,
            &json!({
                "customKeep": "preserve-me",
                "sessions": []
            }),
        )
        .unwrap();

        let mock_bin = write_mock_script(
            &dir,
            "mock-colab",
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
KEYRING="{keyring}"
NEXT_TOK="{next_tok}"
ACTIVE_FLAG="{active_flag}"
case "${{1:-}}" in
  usage)
    if [ -f "$NEXT_TOK" ]; then
      mkdir -p "$(dirname "$KEYRING")"
      cp "$NEXT_TOK" "$KEYRING"
      rm -f "$NEXT_TOK"
    fi
    tok=""
    if [ -f "$KEYRING" ]; then
      tok="$(cat "$KEYRING")"
    fi
    case "$tok" in
      TOKEN_MAIN)
        if [ -f "$ACTIVE_FLAG" ]; then
          printf 'Current balance: 100.00 compute units\nUsage rate: 1.96/hr\nActive assignments: 1\n'
        else
          printf 'Current balance: 100.00 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n'
        fi
        ;;
      TOKEN_BACKUP)
        printf 'Current balance: 55.50 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n'
        ;;
      *)
        echo "not logged in" >&2
        exit 1
        ;;
    esac
    ;;
  sessions)
    tok=""
    if [ -f "$KEYRING" ]; then
      tok="$(cat "$KEYRING")"
    fi
    if [ "$tok" = "TOKEN_MAIN" ] && [ -f "$ACTIVE_FLAG" ]; then
      printf '[train-a100] m-s-abc123 | Hardware: A100 | Shape: High-RAM | Variant: GPU\n'
    else
      printf '[colab] No active sessions found on server.\n'
    fi
    ;;
  *)
    exit 2
    ;;
esac
"#,
                keyring = keyring_file.display(),
                next_tok = next_token_file.display(),
                active_flag = main_active_flag.display(),
            ),
        );

        let now = iso_epoch("2026-11-30T07:00:00Z").unwrap();

        // 1. Login `main`
        fs::write(&next_token_file, "TOKEN_MAIN").unwrap();
        let login_main = run_login(
            "main",
            &accounts_dir,
            &keyring_file,
            &status_file,
            Some(&mock_bin),
            now,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(login_main.alias, "main");
        assert!((login_main.usage.balance - 100.0).abs() < 1e-6);
        assert!((login_main.total_balance - 100.0).abs() < 1e-6);
        assert_eq!(
            fs::read_to_string(accounts_dir.join("main/keyring_pass.cfg")).unwrap(),
            "TOKEN_MAIN"
        );
        // Check minimal permissions: dirs 0700, credential files 0600.
        assert_eq!(
            fs::metadata(&accounts_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(accounts_dir.join("main")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(accounts_dir.join("main/keyring_pass.cfg"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(accounts_dir.join("accounts.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 2. Login `backup`
        fs::write(&next_token_file, "TOKEN_BACKUP").unwrap();
        let login_backup = run_login(
            "backup",
            &accounts_dir,
            &keyring_file,
            &status_file,
            Some(&mock_bin),
            now + 10,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(login_backup.alias, "backup");
        assert!((login_backup.usage.balance - 55.5).abs() < 1e-6);
        assert!((login_backup.total_balance - 155.5).abs() < 1e-6);
        assert_eq!(login_backup.accounts.len(), 2);
        let login_human = render_login_human(&login_backup);
        assert!(login_human.contains("backup"), "human={login_human}");
        assert!(login_human.contains("155.50 CU"), "human={login_human}");

        // 3. `colab list` reports active marker, per-account balances, total balance & writes status file.
        let list_out = run_list(&accounts_dir, &status_file, true, now + 20).unwrap();
        assert_eq!(list_out.active.as_deref(), Some("backup"));
        assert!((list_out.total_balance - 155.5).abs() < 1e-6);
        assert_eq!(list_out.accounts.len(), 2);
        let list_human = render_list_human(&list_out);
        assert!(list_human.contains("* backup（当前激活）"), "human={list_human}");
        assert!(list_human.contains("main：余额 100.00 CU"), "human={list_human}");
        assert!(list_human.contains("总余额 155.50 CU"), "human={list_human}");
        let disk_status: Value =
            serde_json::from_str(&fs::read_to_string(&status_file).unwrap()).unwrap();
        assert_eq!(disk_status["customKeep"], json!("preserve-me"));
        assert_eq!(disk_status["accounts"].as_array().unwrap().len(), 2);
        assert!((disk_status["balance"].as_f64().unwrap() - 155.5).abs() < 1e-6);

        let paths = ColabAccountPaths {
            accounts_dir: &accounts_dir,
            keyring_file: &keyring_file,
            status_file: &status_file,
        };

        // 4. `colab use main` succeeds when `backup` has Active assignments == 0.
        let use_main = run_use(
            "main",
            false,
            paths,
            Some(&mock_bin),
            now + 30,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(use_main.alias, "main");
        assert_eq!(use_main.previous_active.as_deref(), Some("backup"));
        assert!(use_main.refreshed);
        assert!(!use_main.forced);
        assert_eq!(fs::read_to_string(&keyring_file).unwrap(), "TOKEN_MAIN");
        assert_eq!(
            fs::metadata(&keyring_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&keyring_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // 5. While `main` has Active assignments == 1, `colab use backup` is REJECTED without --force.
        fs::write(&main_active_flag, "1").unwrap();
        let err = run_use(
            "backup",
            false,
            paths,
            Some(&mock_bin),
            now + 40,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.contains("拒绝切换"), "err={err}");
        assert!(err.contains("--force"), "err={err}");
        // Keyring was NOT modified on rejection.
        assert_eq!(fs::read_to_string(&keyring_file).unwrap(), "TOKEN_MAIN");

        // 6. With `--force`, `colab use backup` overrides the guard, swaps keyring, and refreshes.
        let use_backup_forced = run_use(
            "backup",
            true,
            paths,
            Some(&mock_bin),
            now + 50,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(use_backup_forced.alias, "backup");
        assert!(use_backup_forced.forced);
        assert!(use_backup_forced.refreshed);
        assert_eq!(fs::read_to_string(&keyring_file).unwrap(), "TOKEN_BACKUP");
        assert_eq!(
            fs::metadata(&keyring_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let use_human = render_use_human(&use_backup_forced);
        assert!(use_human.contains("backup（--force）"), "human={use_human}");
        assert!(use_human.contains("余额 55.50 CU"), "human={use_human}");

        // 7. Unknown alias fails cleanly.
        let missing_err = run_use(
            "ghost",
            false,
            paths,
            Some(&mock_bin),
            now + 60,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(missing_err.contains("不存在"), "err={missing_err}");
        assert!(missing_err.contains("backup"), "err={missing_err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_use_clears_stale_default_flag_so_refresh_updates_switched_account() {
        let dir = temp_dir("stale-default-flag");
        let accounts_dir = dir.join("colab-accounts");
        let keyring_dir = dir.join("python_keyring");
        let keyring_file = keyring_dir.join("keyring_pass.cfg");
        let status_file = dir.join("colab-status.json");

        ensure_dir_0700(&accounts_dir).unwrap();
        ensure_dir_0700(&accounts_dir.join("alpha")).unwrap();
        ensure_dir_0700(&accounts_dir.join("beta")).unwrap();
        write_secret_0600(&accounts_dir.join("alpha/keyring_pass.cfg"), b"TOK_ALPHA", true)
            .unwrap();
        write_secret_0600(&accounts_dir.join("beta/keyring_pass.cfg"), b"TOK_BETA", true).unwrap();
        write_secret_0600(&keyring_file, b"TOK_ALPHA", false).unwrap();

        let now = iso_epoch("2026-11-30T08:00:00Z").unwrap();
        let mut store = AccountsStore {
            active: Some("alpha".into()),
            records: HashMap::new(),
        };
        store.records.insert(
            "alpha".into(),
            StoredAccountRecord {
                balance: 100.0,
                usage_rate: 0.0,
                active_assignments: 0,
                updated_at: Some(format_utc_iso(now - 60)),
            },
        );
        store.records.insert(
            "beta".into(),
            StoredAccountRecord {
                balance: 40.0,
                usage_rate: 0.0,
                active_assignments: 0,
                updated_at: Some(format_utc_iso(now - 60)),
            },
        );
        write_accounts_store(&accounts_dir, &store).unwrap();

        // Pre-existing status file where alphabetically-earlier `alpha` carries legacy `"default": true`.
        write_json(
            &status_file,
            &json!({
                "schemaVersion": 1,
                "account": "alpha",
                "balance": 140.0,
                "usageRate": 0.0,
                "activeAssignments": 0,
                "accounts": [
                    {
                        "id": "alpha",
                        "default": true,
                        "isLocal": true,
                        "balance": 100.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0,
                        "sessions": []
                    },
                    {
                        "id": "beta",
                        "isLocal": false,
                        "balance": 40.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0,
                        "sessions": []
                    }
                ],
                "sessions": []
            }),
        )
        .unwrap();

        let mock_bin = write_mock_script(
            &dir,
            "mock-colab",
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
tok="$(cat "{keyring}")"
case "${{1:-}}" in
  usage)
    if [ "$tok" = "TOK_ALPHA" ]; then
      printf 'Current balance: 100.00 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n'
    else
      printf 'Current balance: 35.00 compute units\nUsage rate: 1.96/hr\nActive assignments: 1\n'
    fi
    ;;
  sessions)
    if [ "$tok" = "TOK_BETA" ]; then
      printf '[beta-run] m-s-beta1 | Hardware: L4 | Shape: High-RAM | Variant: GPU\n'
    else
      printf '[colab] No active sessions found on server.\n'
    fi
    ;;
  *) exit 2 ;;
esac
"#,
                keyring = keyring_file.display()
            ),
        );

        let paths = ColabAccountPaths {
            accounts_dir: &accounts_dir,
            keyring_file: &keyring_file,
            status_file: &status_file,
        };
        let out = run_use("beta", false, paths, Some(&mock_bin), now, Duration::from_secs(5))
            .unwrap();
        assert_eq!(out.alias, "beta");
        assert!((out.total_balance - 135.0).abs() < 1e-6);

        let disk: Value =
            serde_json::from_str(&fs::read_to_string(&status_file).unwrap()).unwrap();
        assert_eq!(disk["account"], json!("beta"));
        assert!((disk["balance"].as_f64().unwrap() - 135.0).abs() < 1e-6);

        let accounts = disk["accounts"].as_array().unwrap();
        let alpha = accounts.iter().find(|a| a["id"] == "alpha").unwrap();
        let beta = accounts.iter().find(|a| a["id"] == "beta").unwrap();

        // Stale `"default": true` must be stripped from `alpha`, and `alpha` must keep its 100.0 balance.
        assert!(alpha.get("default").is_none(), "alpha still has default: {alpha}");
        assert_eq!(alpha["isLocal"], json!(false));
        assert!((alpha["balance"].as_f64().unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(alpha["activeAssignments"], json!(0));

        // Refreshed usage/sessions must land on `beta`, NOT `alpha`.
        assert_eq!(beta["isLocal"], json!(true));
        assert_eq!(beta["active"], json!(true));
        assert!((beta["balance"].as_f64().unwrap() - 35.0).abs() < 1e-6);
        assert_eq!(beta["activeAssignments"], json!(1));
        assert_eq!(beta["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(beta["sessions"][0]["name"], json!("beta-run"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colab_auth_failure_persists_alerts_and_clears_on_relogin_or_refresh() {
        let dir = temp_dir("colab-auth-fail");
        let accounts_dir = dir.join("colab-accounts");
        let keyring_file = dir.join("keyring_pass.cfg");
        let status_file = dir.join("colab-status.json");
        let now = 1_770_010_000i64;

        write_json(
            &status_file,
            &json!({
                "schemaVersion": 1,
                "account": "main",
                "balance": 120.0,
                "usageRate": 0.0,
                "activeAssignments": 0,
                "accounts": [
                    {
                        "id": "main",
                        "active": true,
                        "isLocal": true,
                        "balance": 100.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0,
                        "sessions": []
                    },
                    {
                        "id": "backup",
                        "active": false,
                        "isLocal": false,
                        "balance": 20.0,
                        "usageRate": 0.0,
                        "activeAssignments": 0,
                        "sessions": []
                    }
                ],
                "sessions": []
            }),
        )
        .unwrap();

        // 1. Mock `colab usage` failing with 401 unauthorized + leaked token & email.
        let fail_bin = write_mock_script(
            &dir,
            "mock-colab-401",
            r#"#!/usr/bin/env bash
echo "HTTP 401 Unauthorized: token has been expired or revoked for user@example.com Bearer ya29.COLAB_SECRET" >&2
exit 1
"#,
        );
        let outcome = run_status(&status_file, Some(&fail_bin), now, Duration::from_secs(5), |_| true)
            .unwrap();
        assert!(!outcome.refreshed);
        let snap = outcome.snapshot.expect("snapshot preserved on 401");
        assert!(snap.has_auth_failure());
        assert_eq!(snap.auth_failures.len(), 1);
        assert_eq!(snap.auth_failures[0].display_account(), "main");
        assert_eq!(snap.auth_failures[0].login_command(), "delegate colab login main");
        let last_err = snap.auth_failures[0].last_error.as_deref().unwrap_or("");
        assert!(!last_err.contains("user@example.com"), "leaked email: {last_err}");
        assert!(!last_err.contains("ya29.COLAB_SECRET"), "leaked token: {last_err}");

        let alert_lines = snap.format_status_alert_lines();
        assert_eq!(alert_lines.len(), 1);
        assert!(
            alert_lines[0].contains("main")
                && alert_lines[0].contains("登录已失效")
                && alert_lines[0].contains("delegate colab login main"),
            "unexpected alert line: {:?}",
            alert_lines
        );

        // 2. Re-login via `run_login` clears auth failure immediately.
        let ok_bin = write_mock_script(
            &dir,
            "mock-colab-ok",
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
printf 'FRESH_KEYRING_MAIN' > "{keyring}"
case "${{1:-}}" in
  usage)
    printf 'Current balance: 99.50 compute units\nUsage rate: 0.00/hr\nActive assignments: 0\n'
    ;;
  sessions)
    printf '[colab] No active sessions found on server.\n'
    ;;
  *) exit 2 ;;
esac
"#,
                keyring = keyring_file.display()
            ),
        );
        let _ = run_login(
            "main",
            &accounts_dir,
            &keyring_file,
            &status_file,
            Some(&ok_bin),
            now + 120,
            Duration::from_secs(5),
        )
        .unwrap();
        let after_snap = inspect_readonly_path(&status_file, now + 130).expect("status exists");
        assert!(!after_snap.has_auth_failure(), "re-login must clear auth failure");
        assert!(after_snap.format_status_alert_lines().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
