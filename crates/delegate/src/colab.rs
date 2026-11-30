use crate::common::*;
use crate::output;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const STATUS_FILE_NAME: &str = "colab-status.json";
pub const STATUS_CMD_TIMEOUT_SECS: u64 = 5;
pub const STOP_CMD_TIMEOUT_SECS: u64 = 15;
pub const IDLE_LOG_STALE_SECS: i64 = 5 * 60;
pub const IDLE_ORPHAN_SECS: i64 = 2 * 60;

pub const COLAB_SUBCOMMANDS: &[&str] = &["status", "stop"];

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
}

impl ColabAccountSummary {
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
}

impl ColabSnapshot {
    pub fn is_active(&self) -> bool {
        self.active_assignments > 0
    }

    pub fn has_idle_alert(&self) -> bool {
        !self.idle_alerts.is_empty()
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

    /// Prominent alert lines for `delegate status` when idle alert(s) triggered.
    pub fn format_status_alert_lines(&self) -> Vec<String> {
        self.idle_alerts
            .iter()
            .map(|a| format!("⚠ {}（{}）", a.format_pending_line(), a.reason_text))
            .collect()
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

fn fetch_live_colab(bin: &Path, timeout: Duration) -> Result<(ParsedUsage, Vec<ParsedSession>), String> {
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
    let usage = parse_usage_output(&usage_res.stdout)?;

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
    let sessions = parse_sessions_output(&sess_res.stdout);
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
    if let Some(accounts) = doc.get_mut("accounts").and_then(Value::as_array_mut) {
        if !accounts.is_empty() {
            let target_idx = accounts
                .iter()
                .position(|a| {
                    b(a, "isLocal")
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
                refresh_error = Some(err);
                existing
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
            lines.push(format!(
                "  账号 {}{label}：余额 {:.2} CU · 速率 {:.2} CU/h · 活跃 {}",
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

    for alert in &snap.idle_alerts {
        lines.push(format!(
            "⚠ {}（{}）",
            alert.format_pending_line(),
            alert.reason_text
        ));
    }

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

/// CLI entrypoint for `delegate colab <status|stop> ...`.
pub fn command(args: &[String]) -> Res<i32> {
    let Some((first, rest)) = args.split_first() else {
        return status_cmd(&[]);
    };
    match first.as_str() {
        "status" => status_cmd(rest),
        "stop" => stop_cmd(rest),
        "--json" => status_cmd(args),
        "-h" | "--help" => {
            crate::help::print(Some("colab"));
            Ok(0)
        }
        other => Err(format!(
            "unknown colab subcommand '{other}' (expected: status, stop)"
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
}
