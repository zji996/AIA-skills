//! Lightweight Colab compute-unit telemetry, idle-waste detection, and stop worker.
//!
//! Strictly adheres to:
//! - P7: silently hidden when `colab` is not installed or unauthorized and no valid
//!   `colab-status.json` is present.
//! - P13: sparse background polling (5 min idle / 30 s active, 5 s CLI timeout), never
//!   blocking the UI render thread.
//! - Domain-agnostic: reads only generic `colab-status.json` schema and `colab` CLI outputs.

use crate::model::{current_utc_epoch, parse_iso_utc_epoch};
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const COLAB_IDLE_POLL_SECS: u64 = 300;
pub const COLAB_ACTIVE_POLL_SECS: u64 = 30;
pub const COLAB_CLI_TIMEOUT: Duration = Duration::from_secs(5);
pub const COLAB_STOP_TIMEOUT: Duration = Duration::from_secs(15);
pub const IDLE_LOG_STALL_SECS: i64 = 300;
pub const IDLE_ORPHAN_SECS: i64 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColabUsage {
    pub balance_x100: i64,
    pub rate_per_hr_x100: u64,
    pub active_assignments: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColabCliSession {
    pub name: String,
    pub endpoint: String,
    pub gpu: String,
    pub shape: Option<String>,
    pub variant: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabSession {
    pub name: String,
    pub gpu: String,
    pub account: Option<String>,
    pub endpoint: Option<String>,
    pub started_at: Option<String>,
    pub local_pid: Option<u32>,
    pub run_name: Option<String>,
    pub step: Option<u64>,
    pub last_log_at: Option<String>,
    pub last_ckpt_at: Option<String>,
    pub log_path: Option<String>,
    pub status: String,
    pub remote_independent: bool,
    pub from_status_file: bool,
}

impl ColabSession {
    pub fn has_concrete_name(&self) -> bool {
        let trimmed = self.name.trim();
        !trimmed.is_empty() && trimmed != "?"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabAccountState {
    pub id: String,
    pub label: Option<String>,
    pub email: Option<String>,
    pub balance_x100: i64,
    pub rate_per_hr_x100: u64,
    pub active_assignments: usize,
    pub max_concurrent: usize,
    pub auth_failed: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabStatusFile {
    pub version: u32,
    pub provider: String,
    pub updated_at: Option<String>,
    pub balance_x100: Option<i64>,
    pub rate_per_hr_x100: Option<u64>,
    pub active_assignments: Option<usize>,
    pub total_capacity: Option<usize>,
    pub sessions: Vec<ColabSession>,
    pub accounts: Vec<ColabAccountState>,
    pub auth_failed_accounts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColabIdleReason {
    DeadPid {
        session_name: String,
        pid: u32,
    },
    LogStalled {
        session_name: String,
        stalled_secs: i64,
    },
    OrphanAssignment {
        elapsed_secs: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColabIdleAlert {
    pub gpu: String,
    pub idle_mins: u64,
    pub reason: ColabIdleReason,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabState {
    pub cli_available: bool,
    pub balance_x100: Option<i64>,
    pub rate_per_hr_x100: u64,
    pub active_assignments: usize,
    pub total_capacity: Option<usize>,
    pub sessions: Vec<ColabSession>,
    pub accounts: Vec<ColabAccountState>,
    pub updated_at_epoch: Option<i64>,
    pub orphan_active_since: Option<i64>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub idle_alert: Option<ColabIdleAlert>,
    pub auth_failed_accounts: Vec<String>,
}

impl ColabState {
    pub fn is_multi_account(&self) -> bool {
        self.accounts.len() > 1 || self.total_capacity.is_some_and(|cap| cap > 2)
    }

    pub fn effective_capacity(&self) -> Option<usize> {
        if let Some(cap) = self.total_capacity.filter(|&c| c > 0) {
            return Some(cap);
        }
        if self.accounts.len() > 1 {
            let sum: usize = self
                .accounts
                .iter()
                .map(|a| a.max_concurrent.max(1))
                .sum();
            if sum > 0 {
                return Some(sum);
            }
        }
        None
    }
    /// Returns the preferred target session for stop actions and status summary.
    ///
    /// Priority:
    /// 1. The session referenced by an active `DeadPid` / `LogStalled` idle alert.
    /// 2. The first session with a concrete name (`has_concrete_name()`).
    /// 3. Fallback to `sessions.first()`.
    pub fn primary_stop_session(&self) -> Option<&ColabSession> {
        if let Some(ref alert) = self.idle_alert {
            match &alert.reason {
                ColabIdleReason::DeadPid { session_name, pid } => {
                    let target_name = session_name.trim();
                    if !target_name.is_empty() && target_name != "?" {
                        if let Some(s) = self.sessions.iter().find(|s| s.name.trim() == target_name)
                        {
                            return Some(s);
                        }
                    }
                    if let Some(s) = self.sessions.iter().find(|s| s.local_pid == Some(*pid)) {
                        return Some(s);
                    }
                }
                ColabIdleReason::LogStalled { session_name, .. } => {
                    let target_name = session_name.trim();
                    if !target_name.is_empty() && target_name != "?" {
                        if let Some(s) = self.sessions.iter().find(|s| s.name.trim() == target_name)
                        {
                            return Some(s);
                        }
                    }
                }
                ColabIdleReason::OrphanAssignment { .. } => {}
            }
        }
        self.sessions
            .iter()
            .find(|s| s.has_concrete_name())
            .or_else(|| self.sessions.first())
    }

    /// Returns the preferred session name to pass to `colab stop -s <name>`, if concrete.
    pub fn primary_stop_session_name(&self) -> Option<String> {
        self.primary_stop_session()
            .filter(|s| s.has_concrete_name())
            .map(|s| s.name.trim().to_string())
    }

    pub fn primary_gpu(&self) -> String {
        if let Some(s) = self.primary_stop_session() {
            if !s.gpu.trim().is_empty() {
                return s.gpu.trim().to_string();
            }
        }
        self.sessions
            .iter()
            .find(|s| !s.gpu.trim().is_empty())
            .map(|s| s.gpu.trim().to_string())
            .unwrap_or_else(|| "GPU".to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColabCapsuleKind {
    Idle,
    Running,
    IdleAlert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColabCliError {
    NotFound,
    Unauthorized(String),
    Timeout(Duration),
    Failed(String),
}

impl ColabCliError {
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, ColabCliError::Unauthorized(_))
    }

    pub fn message(&self) -> String {
        match self {
            ColabCliError::NotFound => "未找到 colab 命令".to_string(),
            ColabCliError::Unauthorized(m) => format!("未授权: {m}"),
            ColabCliError::Timeout(d) => {
                if d.as_secs() > 0 && d.subsec_millis() == 0 {
                    format!("命令超时 (>{}s)", d.as_secs())
                } else if d.as_secs() > 0 {
                    format!("命令超时 (>{:.1}s)", d.as_secs_f64())
                } else {
                    format!("命令超时 (>{}ms)", d.as_millis())
                }
            }
            ColabCliError::Failed(m) => m.clone(),
        }
    }
}

pub enum ColabCmd {
    Refresh { manual: bool },
    Stop { session_name: Option<String> },
    Shutdown,
}

pub enum ColabEvent {
    Refreshed {
        state: Option<ColabState>,
        manual: bool,
        unauthorized_silent: bool,
        error: Option<String>,
    },
    Stopped {
        session_name: Option<String>,
        result: Result<String, String>,
        state: Option<ColabState>,
    },
}

pub fn colab_status_path(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(raw) = env::var_os("DELEGATE_COLAB_STATUS_FILE") {
        let p = PathBuf::from(raw);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    home.map(|h| h.join(".cache").join("delegate").join("colab-status.json"))
}

/// Read-only load of `~/.cache/delegate/colab-status.json` (or `DELEGATE_COLAB_STATUS_FILE`)
/// without spawning the `colab` CLI. Used by non-interactive `--dump-html`.
pub fn load_colab_state_from_file(home: Option<&Path>) -> Option<ColabState> {
    let path = colab_status_path(home)?;
    let raw = fs::read_to_string(path).ok()?;
    let sf = parse_colab_status_json(&raw)?;
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    merge_colab_state_with(
        find_colab_bin().is_some(),
        None,
        None,
        Some(sf),
        None,
        now_epoch,
        is_pid_alive,
    )
}

pub fn find_colab_bin() -> Option<PathBuf> {
    if let Some(raw) = env::var_os("DELEGATE_COLAB_BIN") {
        if raw.is_empty() {
            return None;
        }
        let p = PathBuf::from(raw);
        return is_executable_file(&p).then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join("colab");
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` with positive pid performs an existence/permission check
        // without sending any signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn f64_to_x100_i64(v: f64) -> Option<i64> {
    if !v.is_finite() {
        return None;
    }
    Some((v * 100.0).round() as i64)
}

fn f64_to_x100_u64(v: f64) -> Option<u64> {
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some((v * 100.0).round() as u64)
}

pub fn format_balance_clean(x100: i64) -> String {
    if x100 % 100 == 0 {
        format!("{}", x100 / 100)
    } else {
        format_balance_1dp(x100)
    }
}

pub fn format_balance_1dp(x100: i64) -> String {
    format!("{:.1}", x100 as f64 / 100.0)
}

pub fn format_balance_2dp(x100: i64) -> String {
    format!("{:.2}", x100 as f64 / 100.0)
}

pub fn format_rate_1dp(x100: u64) -> String {
    format!("{:.1}", x100 as f64 / 100.0)
}

pub fn format_rate_2dp(x100: u64) -> String {
    format!("{:.2}", x100 as f64 / 100.0)
}

pub fn format_duration_short(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    }
}

pub fn format_relative_iso(iso: Option<&str>, now_epoch: i64) -> String {
    let Some(raw) = iso else {
        return "-".to_string();
    };
    let Some(epoch) = parse_iso_utc_epoch(raw) else {
        return "-".to_string();
    };
    format!("{}前", format_duration_short((now_epoch - epoch).max(0)))
}

pub fn format_elapsed_since(iso: Option<&str>, now_epoch: i64) -> String {
    let Some(raw) = iso else {
        return "-".to_string();
    };
    let Some(epoch) = parse_iso_utc_epoch(raw) else {
        return "-".to_string();
    };
    format_duration_short((now_epoch - epoch).max(0))
}

fn is_remote_independent_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "remote"
            | "detached"
            | "remote_detached"
            | "remote-detached"
            | "remote_only"
            | "remote-only"
            | "independent"
            | "external"
    )
}

/// Parse `colab usage` stdout (e.g. `colab` v0.8.0 format):
/// ```text
/// Current balance: 2499.76 compute units
/// Usage rate: 0.00/hr
/// Active assignments: 0
/// ```
pub fn parse_colab_usage(text: &str) -> Option<ColabUsage> {
    let mut balance: Option<i64> = None;
    let mut rate: Option<u64> = None;
    let mut active: Option<usize> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = strip_ascii_prefix(line, &lower, "current balance:") {
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches("cu")
                .trim_end_matches("CU");
            if let Ok(val) = token.parse::<f64>() {
                balance = f64_to_x100_i64(val);
            }
        } else if let Some(rest) = strip_ascii_prefix(line, &lower, "usage rate:") {
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches("/hr")
                .trim_end_matches("/h")
                .trim_end_matches("CU/h")
                .trim_end_matches("cu/h");
            if let Ok(val) = token.parse::<f64>() {
                rate = f64_to_x100_u64(val);
            }
        } else if let Some(rest) = strip_ascii_prefix(line, &lower, "active assignments:") {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(n) = tok.parse::<usize>() {
                    active = Some(n);
                }
            }
        }
    }

    if balance.is_none() && active.is_none() {
        return None;
    }

    Some(ColabUsage {
        balance_x100: balance.unwrap_or(0),
        rate_per_hr_x100: rate.unwrap_or(0),
        active_assignments: active.unwrap_or(0),
    })
}

fn strip_ascii_prefix<'a>(line: &'a str, lower: &str, prefix: &str) -> Option<&'a str> {
    if lower.starts_with(prefix) {
        Some(line[prefix.len()..].trim())
    } else {
        None
    }
}

/// Parse `colab sessions` stdout (e.g. `colab` v0.8.0 format):
/// ```text
/// [train-l4] m-s-2abc123def | Hardware: L4 | Shape: Standard | Variant: GPU
/// [?] m-s-9orphan001 | Hardware: A100 | Shape: High-RAM | Variant: GPU
/// ```
pub fn parse_colab_sessions(text: &str) -> Vec<ColabCliSession> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("[colab]") {
            continue;
        }
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some(close_idx) = rest.find(']') else {
            continue;
        };
        let name = rest[..close_idx].trim().to_string();
        let after = rest[close_idx + 1..].trim();
        let mut parts = after.split('|').map(str::trim);
        let endpoint = parts.next().unwrap_or("").to_string();
        if endpoint.is_empty() {
            continue;
        }

        let mut gpu = String::new();
        let mut shape = None;
        let mut variant = None;
        let mut status = None;

        for part in parts {
            let Some((k, v)) = part.split_once(':') else {
                continue;
            };
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k.trim().to_ascii_lowercase().as_str() {
                "hardware" | "gpu" | "accelerator" => {
                    gpu = val.to_string();
                }
                "shape" => shape = Some(val.to_string()),
                "variant" => variant = Some(val.to_string()),
                "status" => status = Some(val.to_string()),
                _ => {}
            }
        }

        out.push(ColabCliSession {
            name,
            endpoint,
            gpu,
            shape,
            variant,
            status,
        });
    }
    out
}

const ACCOUNT_FIELD_KEYS: &[&str] = &["account", "accountId", "colab_account", "colabAccount"];

fn read_account_field(obj: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ACCOUNT_FIELD_KEYS {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Parse `~/.cache/delegate/colab-status.json`.
pub fn parse_colab_status_json(raw: &str) -> Option<ColabStatusFile> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let obj = v.as_object()?;
    let top_account = read_account_field(obj);
    let accounts_len = obj
        .get("accounts")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let version = obj.get("version").and_then(Value::as_u64).unwrap_or(1) as u32;
    let provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("colab")
        .to_string();
    let updated_at = obj
        .get("updatedAt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);
    let balance_x100 = obj
        .get("balance")
        .and_then(Value::as_f64)
        .and_then(f64_to_x100_i64);
    let rate_per_hr_x100 = obj
        .get("ratePerHr")
        .or_else(|| obj.get("usageRate"))
        .and_then(Value::as_f64)
        .and_then(f64_to_x100_u64);
    let active_assignments = obj
        .get("totalActive")
        .or_else(|| obj.get("activeAssignments"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let mut total_capacity = obj
        .get("totalCapacity")
        .or_else(|| obj.get("total_capacity"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| n as usize);

    let mut sessions = Vec::new();
    if let Some(arr) = obj.get("sessions").and_then(Value::as_array) {
        for item in arr {
            let Some(so) = item.as_object() else {
                continue;
            };
            let name = so
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let gpu = so
                .get("gpu")
                .or_else(|| so.get("hardware"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let account = read_account_field(so)
                .or_else(|| (accounts_len <= 1).then(|| top_account.clone()).flatten());
            let endpoint = so
                .get("endpoint")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let started_at = so
                .get("startedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let local_pid = so
                .get("localPid")
                .and_then(Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .filter(|&p| p > 0);
            let run_name = so
                .get("runName")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let step = so.get("step").and_then(Value::as_u64);
            let last_log_at = so
                .get("lastLogAt")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let last_ckpt_at = so
                .get("lastCkptAt")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let log_path = so
                .get("logPath")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            let status = so
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .trim()
                .to_string();
            let remote_flag = so
                .get("remote")
                .and_then(Value::as_bool)
                .or_else(|| so.get("remoteOnly").and_then(Value::as_bool))
                .or_else(|| so.get("remoteIndependent").and_then(Value::as_bool))
                .or_else(|| so.get("remote_independent").and_then(Value::as_bool))
                .unwrap_or(false);
            let remote_independent = remote_flag || is_remote_independent_status(&status);

            sessions.push(ColabSession {
                name,
                gpu,
                account,
                endpoint,
                started_at,
                local_pid,
                run_name,
                step,
                last_log_at,
                last_ckpt_at,
                log_path,
                status,
                remote_independent,
                from_status_file: true,
            });
        }
    }

    let mut accounts: Vec<ColabAccountState> = Vec::new();
    let mut auth_failed_accounts: Vec<String> = Vec::new();
    if let Some(arr) = obj.get("accounts").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let Some(ao) = item.as_object() else {
                continue;
            };
            let id = ao
                .get("id")
                .or_else(|| ao.get("name"))
                .or_else(|| ao.get("email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| read_account_field(ao))
                .unwrap_or_else(|| format!("account-{}", idx + 1));
            let label = ao
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let email = ao
                .get("email")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let acc_balance_x100 = ao
                .get("balance")
                .or_else(|| ao.get("paidComputeUnitsBalance"))
                .and_then(Value::as_f64)
                .and_then(f64_to_x100_i64)
                .unwrap_or(0);
            let acc_rate_x100 = ao
                .get("usageRate")
                .or_else(|| ao.get("rate"))
                .or_else(|| ao.get("ratePerHr"))
                .and_then(Value::as_f64)
                .and_then(f64_to_x100_u64)
                .unwrap_or(0);
            let acc_active = ao
                .get("activeAssignments")
                .or_else(|| ao.get("assignmentsCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let acc_max = ao
                .get("maxConcurrent")
                .or_else(|| ao.get("max_concurrent"))
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .unwrap_or(2) as usize;
            let ep = ao
                .get("authFailedEpoch")
                .or_else(|| ao.get("auth_failed_epoch"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let auth_failed = ep > 0;
            let last_error = ao
                .get("lastError")
                .or_else(|| ao.get("last_error"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if auth_failed {
                auth_failed_accounts.push(id.clone());
            }
            accounts.push(ColabAccountState {
                id,
                label,
                email,
                balance_x100: acc_balance_x100,
                rate_per_hr_x100: acc_rate_x100,
                active_assignments: acc_active,
                max_concurrent: acc_max,
                auth_failed,
                last_error,
            });
        }
    }
    if total_capacity.is_none() && accounts.len() > 1 {
        let cap: usize = accounts.iter().map(|a| a.max_concurrent.max(1)).sum();
        if cap > 0 {
            total_capacity = Some(cap);
        }
    }
    if auth_failed_accounts.is_empty() {
        let top_ep = obj
            .get("authFailedEpoch")
            .or_else(|| obj.get("auth_failed_epoch"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if top_ep > 0 {
            let id = top_account
                .clone()
                .unwrap_or_else(|| "default".to_string());
            auth_failed_accounts.push(id);
        }
    }

    // Require at least one recognizable field so arbitrary `{}` isn't treated as valid status.
    if balance_x100.is_none()
        && rate_per_hr_x100.is_none()
        && active_assignments.is_none()
        && sessions.is_empty()
        && updated_at.is_none()
        && accounts.is_empty()
        && auth_failed_accounts.is_empty()
    {
        return None;
    }

    Some(ColabStatusFile {
        version,
        provider,
        updated_at,
        balance_x100,
        rate_per_hr_x100,
        active_assignments,
        total_capacity,
        sessions,
        accounts,
        auth_failed_accounts,
    })
}

pub fn read_colab_status_file(path: &Path) -> Option<ColabStatusFile> {
    let raw = fs::read_to_string(path).ok()?;
    parse_colab_status_json(&raw)
}

/// Evaluate idle-waste alarm conditions against a merged `ColabState`.
///
/// Triggers when `active_assignments > 0` and any of:
/// 1. A tracked session's `local_pid` no longer exists locally (and not remote-independent).
/// 2. A session's `last_log_at` has not updated for > 5 minutes.
/// 3. `active_assignments > 0` with no tracked status-file sessions for > 2 minutes.
pub fn evaluate_idle_alert_with<F>(
    state: &ColabState,
    now_epoch: i64,
    pid_alive: F,
) -> Option<ColabIdleAlert>
where
    F: Fn(u32) -> bool,
{
    if state.active_assignments == 0 {
        return None;
    }

    // 1. Dead local PID (skip remote-independent sessions).
    for s in &state.sessions {
        if s.remote_independent {
            continue;
        }
        if let Some(pid) = s.local_pid {
            if !pid_alive(pid) {
                let ref_epoch = s
                    .last_log_at
                    .as_deref()
                    .and_then(parse_iso_utc_epoch)
                    .or_else(|| s.started_at.as_deref().and_then(parse_iso_utc_epoch))
                    .or(state.updated_at_epoch)
                    .unwrap_or(now_epoch);
                let idle_mins = ((now_epoch - ref_epoch).max(0) / 60) as u64;
                let gpu = if s.gpu.trim().is_empty() {
                    state.primary_gpu()
                } else {
                    s.gpu.trim().to_string()
                };
                return Some(ColabIdleAlert {
                    gpu,
                    idle_mins,
                    reason: ColabIdleReason::DeadPid {
                        session_name: s.name.clone(),
                        pid,
                    },
                });
            }
        }
    }

    // 2. Log stalled > 5 minutes.
    for s in &state.sessions {
        if let Some(log_epoch) = s.last_log_at.as_deref().and_then(parse_iso_utc_epoch) {
            let stalled_secs = now_epoch - log_epoch;
            if stalled_secs > IDLE_LOG_STALL_SECS {
                let gpu = if s.gpu.trim().is_empty() {
                    state.primary_gpu()
                } else {
                    s.gpu.trim().to_string()
                };
                return Some(ColabIdleAlert {
                    gpu,
                    idle_mins: (stalled_secs / 60) as u64,
                    reason: ColabIdleReason::LogStalled {
                        session_name: s.name.clone(),
                        stalled_secs,
                    },
                });
            }
        }
    }

    // 3. Active assignments > 0 with no tracked status-file sessions (globally or on an active
    //    account in multi-account mode) for > 2 minutes.
    if let Some(gpu) = orphan_account_gpu(state) {
        if let Some(since) = state.orphan_active_since {
            let elapsed_secs = now_epoch - since;
            if elapsed_secs > IDLE_ORPHAN_SECS {
                return Some(ColabIdleAlert {
                    gpu,
                    idle_mins: (elapsed_secs / 60) as u64,
                    reason: ColabIdleReason::OrphanAssignment { elapsed_secs },
                });
            }
        }
    }

    None
}

fn orphan_account_gpu(state: &ColabState) -> Option<String> {
    if state.active_assignments == 0 {
        return None;
    }
    let has_any_tracked = state.sessions.iter().any(|s| s.from_status_file);
    if !has_any_tracked {
        return Some(state.primary_gpu());
    }
    if state.accounts.len() > 1
        && !state
            .sessions
            .iter()
            .any(|s| s.from_status_file && s.account.is_none())
    {
        for acc in &state.accounts {
            if acc.active_assignments == 0 {
                continue;
            }
            let acc_covered = state
                .sessions
                .iter()
                .any(|s| s.from_status_file && s.account.as_deref() == Some(acc.id.as_str()));
            if !acc_covered {
                let gpu = state
                    .sessions
                    .iter()
                    .find(|s| {
                        s.account.as_deref() == Some(acc.id.as_str()) && !s.gpu.trim().is_empty()
                    })
                    .map(|s| s.gpu.trim().to_string())
                    .unwrap_or_else(|| state.primary_gpu());
                return Some(gpu);
            }
        }
    }
    None
}

pub fn evaluate_idle_alert(state: &ColabState, now_epoch: i64) -> Option<ColabIdleAlert> {
    evaluate_idle_alert_with(state, now_epoch, is_pid_alive)
}

/// Merge live CLI outputs, status file telemetry, and previous cached state.
pub fn merge_colab_state_with<F>(
    cli_available: bool,
    cli_usage: Option<Result<ColabUsage, ColabCliError>>,
    cli_sessions: Option<Vec<ColabCliSession>>,
    status_file: Option<ColabStatusFile>,
    prev: Option<&ColabState>,
    now_epoch: i64,
    pid_alive: F,
) -> Option<ColabState>
where
    F: Fn(u32) -> bool,
{
    let mut state = match cli_usage {
        Some(Ok(usage)) => {
            let sessions = if usage.active_assignments == 0 {
                Vec::new()
            } else {
                merge_sessions(
                    cli_sessions.as_deref(),
                    status_file.as_ref().map(|f| f.sessions.as_slice()),
                )
            };
            ColabState {
                cli_available,
                balance_x100: Some(usage.balance_x100),
                rate_per_hr_x100: usage.rate_per_hr_x100,
                active_assignments: usage.active_assignments,
                total_capacity: status_file.as_ref().and_then(|f| f.total_capacity),
                sessions,
                accounts: status_file
                    .as_ref()
                    .map(|f| f.accounts.clone())
                    .unwrap_or_default(),
                updated_at_epoch: Some(now_epoch),
                orphan_active_since: prev.and_then(|p| p.orphan_active_since),
                stale: false,
                last_error: None,
                idle_alert: None,
                auth_failed_accounts: status_file
                    .as_ref()
                    .map(|f| f.auth_failed_accounts.clone())
                    .unwrap_or_default(),
            }
        }
        Some(Err(err)) => {
            // CLI failed or timed out: degrade gracefully if we have cached state or status file.
            if let Some(prev_state) = prev {
                let mut degraded = prev_state.clone();
                degraded.cli_available = cli_available;
                degraded.stale = true;
                degraded.last_error = Some(err.message());
                if let Some(sf) = status_file {
                    degraded.auth_failed_accounts = sf.auth_failed_accounts;
                    if sf.total_capacity.is_some() {
                        degraded.total_capacity = sf.total_capacity;
                    }
                    if !sf.accounts.is_empty() {
                        degraded.accounts = sf.accounts;
                    }
                    let sf_epoch = sf.updated_at.as_deref().and_then(parse_iso_utc_epoch);
                    let sf_is_newer = match (sf_epoch, prev_state.updated_at_epoch) {
                        (Some(sf_ep), Some(prev_ep)) => sf_ep > prev_ep,
                        (Some(_), None) | (None, None) => true,
                        (None, Some(_)) => false,
                    };
                    if sf_is_newer {
                        degraded.sessions = sf.sessions;
                        if let Some(a) = sf.active_assignments {
                            degraded.active_assignments = a;
                        }
                        if let Some(b) = sf.balance_x100 {
                            degraded.balance_x100 = Some(b);
                        }
                        if let Some(r) = sf.rate_per_hr_x100 {
                            degraded.rate_per_hr_x100 = r;
                        }
                        if sf_epoch.is_some() {
                            degraded.updated_at_epoch = sf_epoch;
                        }
                    }
                }
                degraded
            } else if let Some(sf) = status_file {
                state_from_status_file(sf, cli_available, prev, true, Some(err.message()))
            } else {
                // P7: no prior valid state & no status file -> stay silently hidden.
                return None;
            }
        }
        None => {
            // CLI unavailable: render only if a valid status file exists.
            let sf = status_file?;
            state_from_status_file(sf, false, prev, false, None)
        }
    };

    // Update orphan timer (`active_assignments > 0` with no tracked status-file sessions).
    if orphan_account_gpu(&state).is_some() {
        if state.orphan_active_since.is_none() {
            state.orphan_active_since = Some(now_epoch);
        }
    } else {
        state.orphan_active_since = None;
    }

    state.idle_alert = evaluate_idle_alert_with(&state, now_epoch, pid_alive);
    Some(state)
}

fn state_from_status_file(
    sf: ColabStatusFile,
    cli_available: bool,
    prev: Option<&ColabState>,
    stale: bool,
    last_error: Option<String>,
) -> ColabState {
    let active_assignments = sf.active_assignments.unwrap_or(sf.sessions.len());
    let updated_at_epoch = sf.updated_at.as_deref().and_then(parse_iso_utc_epoch);
    ColabState {
        cli_available,
        balance_x100: sf.balance_x100,
        rate_per_hr_x100: sf.rate_per_hr_x100.unwrap_or(0),
        active_assignments,
        total_capacity: sf.total_capacity,
        sessions: sf.sessions,
        accounts: sf.accounts,
        updated_at_epoch,
        orphan_active_since: prev.and_then(|p| p.orphan_active_since),
        stale,
        last_error,
        idle_alert: None,
        auth_failed_accounts: sf.auth_failed_accounts,
    }
}

fn merge_sessions(
    cli_sessions: Option<&[ColabCliSession]>,
    file_sessions: Option<&[ColabSession]>,
) -> Vec<ColabSession> {
    let file_slice = file_sessions.unwrap_or(&[]);
    let Some(cli_slice) = cli_sessions else {
        return file_slice.to_vec();
    };
    if cli_slice.is_empty() {
        return file_slice.to_vec();
    }

    let mut matched_file = vec![false; file_slice.len()];
    let mut merged = Vec::with_capacity(cli_slice.len());

    for cs in cli_slice {
        // Match status-file session by exact endpoint first, then by concrete name.
        let file_idx = if !cs.endpoint.is_empty() {
            file_slice
                .iter()
                .enumerate()
                .find(|(idx, fs)| {
                    !matched_file[*idx] && fs.endpoint.as_deref() == Some(cs.endpoint.as_str())
                })
                .map(|(idx, _)| idx)
        } else {
            None
        }
        .or_else(|| {
            if cs.name != "?" && !cs.name.is_empty() {
                file_slice
                    .iter()
                    .enumerate()
                    .find(|(idx, fs)| !matched_file[*idx] && fs.name == cs.name)
                    .map(|(idx, _)| idx)
            } else {
                None
            }
        });

        if let Some(idx) = file_idx {
            matched_file[idx] = true;
            let mut s = file_slice[idx].clone();
            if !cs.gpu.is_empty() {
                s.gpu = cs.gpu.clone();
            }
            s.endpoint = Some(cs.endpoint.clone());
            s.from_status_file = true;
            merged.push(s);
        } else {
            merged.push(ColabSession {
                name: cs.name.clone(),
                gpu: cs.gpu.clone(),
                account: None,
                endpoint: Some(cs.endpoint.clone()),
                started_at: None,
                local_pid: None,
                run_name: None,
                step: None,
                last_log_at: None,
                last_ckpt_at: None,
                log_path: None,
                status: cs.status.clone().unwrap_or_else(|| "running".to_string()),
                remote_independent: false,
                from_status_file: false,
            });
        }
    }

    // Preserve any unmatched status-file sessions if CLI reported unnamed `?` server assignments.
    // Pass 1: match same GPU (case-insensitive) first so mixed-GPU accounts (e.g. L4 + T4) never swap.
    let apply_file_to_slot = |slot: &mut ColabSession, fs: &ColabSession| {
        let endpoint = slot.endpoint.clone();
        let cli_gpu = slot.gpu.clone();
        *slot = fs.clone();
        if !cli_gpu.is_empty() {
            slot.gpu = cli_gpu;
        }
        if endpoint.is_some() {
            slot.endpoint = endpoint;
        }
        slot.from_status_file = true;
    };
    for (idx, fs) in file_slice.iter().enumerate() {
        let fs_gpu = fs.gpu.trim();
        if matched_file[idx] || fs_gpu.is_empty() {
            continue;
        }
        if let Some(slot) = merged.iter_mut().find(|m| {
            !m.from_status_file
                && (m.name == "?" || m.name.is_empty())
                && !m.gpu.trim().is_empty()
                && m.gpu.trim().eq_ignore_ascii_case(fs_gpu)
        }) {
            matched_file[idx] = true;
            apply_file_to_slot(slot, fs);
        }
    }
    // Pass 2: fall back to any remaining unmatched `[?]` slot.
    for (idx, fs) in file_slice.iter().enumerate() {
        if matched_file[idx] {
            continue;
        }
        if let Some(slot) = merged
            .iter_mut()
            .find(|m| !m.from_status_file && (m.name == "?" || m.name.is_empty()))
        {
            matched_file[idx] = true;
            apply_file_to_slot(slot, fs);
        }
    }

    merged
}

/// Format top-bar status capsule text and severity kind.
pub fn format_colab_capsule(state: &ColabState) -> (ColabCapsuleKind, String) {
    let stale_suffix = if state.stale { " (旧)" } else { "" };

    if state.is_multi_account() {
        let cap = state
            .effective_capacity()
            .unwrap_or_else(|| state.accounts.len().max(1) * 2);
        let rate = format_rate_1dp(state.rate_per_hr_x100);
        if let Some(ref alert) = state.idle_alert {
            return (
                ColabCapsuleKind::IdleAlert,
                format!(
                    "Colab {}/{cap} ⚠ {} 空转 {}m ({rate} CU/h) · 按 X 停机",
                    state.active_assignments, alert.gpu, alert.idle_mins
                ),
            );
        }
        if !state.auth_failed_accounts.is_empty() {
            return (
                ColabCapsuleKind::IdleAlert,
                format!(
                    "Colab {}/{cap} ⚠ 登录失效({})",
                    state.active_assignments,
                    state.auth_failed_accounts.join(",")
                ),
            );
        }
        let bal = state
            .balance_x100
            .map(format_balance_clean)
            .unwrap_or_else(|| "--".to_string());
        if state.active_assignments == 0 {
            let txt = if state.stale {
                format!("Colab 0/{cap} · {bal} CU · 空闲(旧)")
            } else {
                format!("Colab 0/{cap} · {bal} CU · 空闲")
            };
            return (ColabCapsuleKind::Idle, txt);
        }
        let txt = if state.rate_per_hr_x100 > 0 {
            format!(
                "Colab {}/{cap} · {bal} CU · {rate} CU/h{stale_suffix}",
                state.active_assignments
            )
        } else {
            format!(
                "Colab {}/{cap} · {bal} CU{stale_suffix}",
                state.active_assignments
            )
        };
        return (ColabCapsuleKind::Running, txt);
    }

    if !state.auth_failed_accounts.is_empty() && state.idle_alert.is_none() {
        return (
            ColabCapsuleKind::IdleAlert,
            format!(
                "Colab ⚠ 登录失效({})",
                state.auth_failed_accounts.join(",")
            ),
        );
    }

    if state.active_assignments == 0 {
        let bal = state
            .balance_x100
            .map(format_balance_1dp)
            .unwrap_or_else(|| "--".to_string());
        let txt = if state.stale {
            format!("Colab {bal} CU · 空闲(旧)")
        } else {
            format!("Colab {bal} CU · 空闲")
        };
        return (ColabCapsuleKind::Idle, txt);
    }

    let rate = format_rate_1dp(state.rate_per_hr_x100);
    if let Some(ref alert) = state.idle_alert {
        return (
            ColabCapsuleKind::IdleAlert,
            format!(
                "Colab ⚠ {} 空转 {}m ({rate} CU/h) · 按 X 停机",
                alert.gpu, alert.idle_mins
            ),
        );
    }

    let gpu = state.primary_gpu();
    let bal = state
        .balance_x100
        .map(format_balance_1dp)
        .unwrap_or_else(|| "--".to_string());
    let tail = match state.primary_stop_session() {
        Some(s) => match (
            s.run_name.as_deref().filter(|r| !r.trim().is_empty()),
            s.step,
        ) {
            (Some(rn), Some(step)) => format!(" · {rn} step {step}"),
            (Some(rn), None) => format!(" · {rn}"),
            (None, Some(step)) => format!(" · step {step}"),
            (None, None) if s.has_concrete_name() => format!(" · {}", s.name.trim()),
            _ => String::new(),
        },
        None => String::new(),
    };

    (
        ColabCapsuleKind::Running,
        format!("Colab ⚡ {gpu} · {rate} CU/h · 剩 {bal} CU{tail}{stale_suffix}"),
    )
}

/// Format a compact idle reason description for the detail card / confirm modal.
pub fn format_idle_reason_detail(alert: &ColabIdleAlert) -> String {
    match &alert.reason {
        ColabIdleReason::DeadPid { session_name, pid } => {
            if session_name.is_empty() || session_name == "?" {
                format!("本地进程 PID {pid} 已不存在")
            } else {
                format!("会话 {session_name} 本地进程 PID {pid} 已不存在")
            }
        }
        ColabIdleReason::LogStalled {
            session_name,
            stalled_secs,
        } => {
            let dur = format_duration_short(*stalled_secs);
            if session_name.is_empty() || session_name == "?" {
                format!("日志已停滞 {dur} (>5m)")
            } else {
                format!("会话 {session_name} 日志已停滞 {dur} (>5m)")
            }
        }
        ColabIdleReason::OrphanAssignment { elapsed_secs } => {
            let dur = format_duration_short(*elapsed_secs);
            format!("有活跃卡但无登记训练会话已持续 {dur} (>2m)")
        }
    }
}

fn looks_unauthorized(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "to authorize colab-cli",
        "enter the authorization code",
        "eoferror",
        "no valid default credentials",
        "client oauth config not found",
        "invalid_grant",
        "refresherror",
        "unauthorized",
        "401 client error",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Execute `colab <args...>` with optional isolated `XDG_DATA_HOME` + `--config`, stdin
/// disconnected (`/dev/null`), and a hard timeout.
pub fn run_colab_command_env(
    bin: &Path,
    xdg_data_home: Option<&Path>,
    sessions_config: Option<&Path>,
    args: &[&str],
    timeout: Duration,
) -> Result<String, ColabCliError> {
    let mut cmd = Command::new(bin);
    if let Some(xdg) = xdg_data_home {
        cmd.env("XDG_DATA_HOME", xdg);
    }
    if let Some(cfg) = sessions_config {
        cmd.arg("--config").arg(cfg);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the child into its own
        // process group so timeouts can kill both the CLI and any spawned descendants.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ColabCliError::NotFound
        } else {
            ColabCliError::Failed(e.to_string())
        }
    })?;

    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let kill_child_tree = |child: &mut std::process::Child| {
        #[cfg(unix)]
        if child_pid > 0 && child_pid <= i32::MAX as u32 {
            // SAFETY: child was placed in its own process group via `setpgid(0, 0)`.
            unsafe {
                libc::kill(-(child_pid as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_child_tree(&mut child);
                    // Detach reader threads so any leaked descendant fd can never delay timeout return.
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(ColabCliError::Timeout(timeout));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_child_tree(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(ColabCliError::Failed(e.to_string()));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    if status.success() {
        return Ok(stdout);
    }

    let combined = format!("{stderr}\n{stdout}");
    if looks_unauthorized(&combined) {
        let first = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("colab 未授权")
            .to_string();
        return Err(ColabCliError::Unauthorized(first));
    }
    let msg = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("exit {}", status.code().unwrap_or(-1)));
    Err(ColabCliError::Failed(msg))
}

/// Execute `colab <args...>` with stdin disconnected (`/dev/null`) and a hard timeout.
pub fn run_colab_command(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, ColabCliError> {
    run_colab_command_env(bin, None, None, args, timeout)
}

fn colab_accounts_dir(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(raw) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw).join("delegate").join("colab-accounts"));
    }
    home.map(|h| {
        h.join(".local")
            .join("state")
            .join("delegate")
            .join("colab-accounts")
    })
}

fn discover_isolated_slots(accounts_dir: &Path) -> Vec<(String, PathBuf, PathBuf, usize)> {
    let Ok(rd) = fs::read_dir(accounts_dir) else {
        return Vec::new();
    };
    let mut slots = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let fname = entry.file_name();
        let Some(alias) = fname.to_str() else {
            continue;
        };
        if alias.is_empty() || alias.starts_with('.') {
            continue;
        }
        let slot_dir = entry.path();
        let data_dir = slot_dir.join("data");
        let isolated_keyring = data_dir.join("python_keyring").join("keyring_pass.cfg");
        if !isolated_keyring.is_file() {
            continue;
        }
        let sessions_cfg = slot_dir.join("sessions.json");
        let max_concurrent = fs::read_to_string(slot_dir.join("meta.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                v.get("maxConcurrent")
                    .or_else(|| v.get("max_concurrent"))
                    .and_then(Value::as_u64)
            })
            .filter(|&n| n > 0)
            .unwrap_or(2) as usize;
        slots.push((alias.to_string(), data_dir, sessions_cfg, max_concurrent));
    }
    slots.sort_by(|a, b| a.0.cmp(&b.0));
    slots
}

type SlotPollResult = (
    String,
    usize,
    Result<(ColabUsage, Vec<ColabCliSession>), ColabCliError>,
);

fn merge_isolated_slot_results_with<F>(
    results: Vec<SlotPollResult>,
    status_file: Option<ColabStatusFile>,
    prev: Option<&ColabState>,
    now_epoch: i64,
    pid_alive: F,
) -> (Option<ColabState>, bool, Option<String>)
where
    F: Fn(u32) -> bool,
{
    let sf_accounts = status_file
        .as_ref()
        .map(|f| f.accounts.as_slice())
        .unwrap_or(&[]);
    let sf_sessions = status_file
        .as_ref()
        .map(|f| f.sessions.as_slice())
        .unwrap_or(&[]);

    // Only assign legacy unscoped (`account: None`) status-file sessions when exactly
    // one account globally has `active_assignments > 0`.
    let active_account_count = results
        .iter()
        .filter(|(alias, _, res)| match res {
            Ok((usage, _)) => usage.active_assignments > 0,
            Err(_) => sf_accounts
                .iter()
                .find(|a| a.id == *alias)
                .or_else(|| prev.and_then(|p| p.accounts.iter().find(|a| a.id == *alias)))
                .map(|a| a.active_assignments)
                .unwrap_or(0)
                > 0,
        })
        .count();
    let assign_unscoped_to_sole_active = active_account_count == 1;

    let mut accounts = Vec::with_capacity(results.len());
    let mut auth_failed_accounts = Vec::new();
    let mut all_sessions = Vec::new();
    let mut total_balance_x100: i64 = 0;
    let mut total_rate_x100: u64 = 0;
    let mut total_active: usize = 0;
    let mut total_capacity: usize = 0;
    let mut any_ok = false;
    let mut errors = Vec::new();

    for (alias, max_c, res) in results {
        total_capacity += max_c;
        let cached_acc = sf_accounts.iter().find(|a| a.id == alias).or_else(|| {
            prev.and_then(|p| p.accounts.iter().find(|a| a.id == alias))
        });
        match res {
            Ok((usage, cli_sess)) => {
                any_ok = true;
                total_balance_x100 += usage.balance_x100;
                total_rate_x100 += usage.rate_per_hr_x100;
                total_active += usage.active_assignments;
                let include_unscoped =
                    assign_unscoped_to_sole_active && usage.active_assignments > 0;
                let acc_file_sessions: Vec<ColabSession> = sf_sessions
                    .iter()
                    .filter(|s| {
                        s.account.as_deref() == Some(alias.as_str())
                            || (include_unscoped && s.account.is_none())
                    })
                    .cloned()
                    .collect();
                if usage.active_assignments > 0 {
                    let mut merged_s = merge_sessions(
                        Some(&cli_sess),
                        (!acc_file_sessions.is_empty()).then_some(acc_file_sessions.as_slice()),
                    );
                    for s in &mut merged_s {
                        if s.account.is_none() {
                            s.account = Some(alias.clone());
                        }
                    }
                    all_sessions.extend(merged_s);
                }
                accounts.push(ColabAccountState {
                    id: alias,
                    label: cached_acc.and_then(|a| a.label.clone()),
                    email: cached_acc.and_then(|a| a.email.clone()),
                    balance_x100: usage.balance_x100,
                    rate_per_hr_x100: usage.rate_per_hr_x100,
                    active_assignments: usage.active_assignments,
                    max_concurrent: max_c,
                    auth_failed: false,
                    last_error: None,
                });
            }
            Err(err) => {
                let is_unauth = err.is_unauthorized();
                let msg = err.message();
                errors.push(format!("{alias}: {msg}"));
                if is_unauth {
                    auth_failed_accounts.push(alias.clone());
                }
                let bal = cached_acc.map(|a| a.balance_x100).unwrap_or(0);
                let rate = cached_acc.map(|a| a.rate_per_hr_x100).unwrap_or(0);
                let act = cached_acc.map(|a| a.active_assignments).unwrap_or(0);
                total_balance_x100 += bal;
                total_rate_x100 += rate;
                total_active += act;
                if act > 0 {
                    let acc_file_sessions: Vec<ColabSession> = sf_sessions
                        .iter()
                        .filter(|s| {
                            s.account.as_deref() == Some(alias.as_str())
                                || (assign_unscoped_to_sole_active && s.account.is_none())
                        })
                        .cloned()
                        .map(|mut s| {
                            if s.account.is_none() {
                                s.account = Some(alias.clone());
                            }
                            s
                        })
                        .collect();
                    if !acc_file_sessions.is_empty() {
                        all_sessions.extend(acc_file_sessions);
                    } else if let Some(p) = prev {
                        all_sessions.extend(
                            p.sessions
                                .iter()
                                .filter(|s| s.account.as_deref() == Some(alias.as_str()))
                                .cloned(),
                        );
                    }
                }
                accounts.push(ColabAccountState {
                    id: alias,
                    label: cached_acc.and_then(|a| a.label.clone()),
                    email: cached_acc.and_then(|a| a.email.clone()),
                    balance_x100: bal,
                    rate_per_hr_x100: rate,
                    active_assignments: act,
                    max_concurrent: max_c,
                    auth_failed: is_unauth || cached_acc.is_some_and(|a| a.auth_failed),
                    last_error: Some(msg),
                });
            }
        }
    }

    let mut state = ColabState {
        cli_available: true,
        balance_x100: Some(total_balance_x100),
        rate_per_hr_x100: total_rate_x100,
        active_assignments: total_active,
        total_capacity: Some(total_capacity),
        sessions: all_sessions,
        accounts,
        updated_at_epoch: if any_ok {
            Some(now_epoch)
        } else {
            prev.and_then(|p| p.updated_at_epoch)
        },
        orphan_active_since: prev.and_then(|p| p.orphan_active_since),
        stale: !any_ok,
        last_error: (!errors.is_empty()).then(|| errors.join("; ")),
        idle_alert: None,
        auth_failed_accounts,
    };

    if orphan_account_gpu(&state).is_some() {
        if state.orphan_active_since.is_none() {
            state.orphan_active_since = Some(now_epoch);
        }
    } else {
        state.orphan_active_since = None;
    }
    state.idle_alert = evaluate_idle_alert_with(&state, now_epoch, pid_alive);
    let err_msg = state.last_error.clone();
    (Some(state), false, err_msg)
}

fn poll_isolated_slots_once(
    bin: &Path,
    slots: &[(String, PathBuf, PathBuf, usize)],
    status_file: Option<ColabStatusFile>,
    prev: Option<&ColabState>,
    now_epoch: i64,
) -> (Option<ColabState>, bool, Option<String>) {
    let results: Vec<SlotPollResult> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(slots.len());
        for (alias, data_dir, sessions_cfg, max_c) in slots {
            let alias_owned = alias.clone();
            let max_c = *max_c;
            handles.push(scope.spawn(move || {
                let res = run_colab_command_env(
                    bin,
                    Some(data_dir),
                    Some(sessions_cfg),
                    &["usage"],
                    COLAB_CLI_TIMEOUT,
                )
                .and_then(|out| {
                    parse_colab_usage(&out).ok_or_else(|| {
                        ColabCliError::Failed("无法解析 colab usage 输出".to_string())
                    })
                })
                .map(|usage| {
                    let sessions = if usage.active_assignments > 0 {
                        run_colab_command_env(
                            bin,
                            Some(data_dir),
                            Some(sessions_cfg),
                            &["sessions"],
                            COLAB_CLI_TIMEOUT,
                        )
                        .ok()
                        .map(|out| parse_colab_sessions(&out))
                        .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    (usage, sessions)
                });
                (alias_owned, max_c, res)
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    merge_isolated_slot_results_with(results, status_file, prev, now_epoch, is_pid_alive)
}

fn poll_colab_once(
    colab_bin: Option<&Path>,
    status_path: Option<&Path>,
    accounts_dir: Option<&Path>,
    prev: Option<&ColabState>,
) -> (Option<ColabState>, bool, Option<String>) {
    let status_file = status_path.and_then(read_colab_status_file);
    let now_epoch = current_utc_epoch();

    let Some(bin) = colab_bin else {
        let merged = merge_colab_state_with(
            false,
            None,
            None,
            status_file,
            prev,
            now_epoch,
            is_pid_alive,
        );
        return (merged, false, None);
    };

    if let Some(dir) = accounts_dir {
        let slots = discover_isolated_slots(dir);
        if !slots.is_empty() {
            return poll_isolated_slots_once(bin, &slots, status_file, prev, now_epoch);
        }
    }

    let usage_res = run_colab_command(bin, &["usage"], COLAB_CLI_TIMEOUT).and_then(|out| {
        parse_colab_usage(&out)
            .ok_or_else(|| ColabCliError::Failed("无法解析 colab usage 输出".to_string()))
    });

    let mut unauthorized_silent = false;
    let mut err_msg = None;
    let cli_sessions = match &usage_res {
        Ok(u) if u.active_assignments > 0 => {
            run_colab_command(bin, &["sessions"], COLAB_CLI_TIMEOUT)
                .ok()
                .map(|out| parse_colab_sessions(&out))
        }
        Ok(_) => Some(Vec::new()),
        Err(e) => {
            if e.is_unauthorized() && prev.is_none() && status_file.is_none() {
                unauthorized_silent = true;
            }
            err_msg = Some(e.message());
            None
        }
    };

    let merged = merge_colab_state_with(
        true,
        Some(usage_res),
        cli_sessions,
        status_file,
        prev,
        now_epoch,
        is_pid_alive,
    );
    (merged, unauthorized_silent, err_msg)
}

fn stop_colab_session(
    bin: &Path,
    session_name: Option<&str>,
    accounts_dir: Option<&Path>,
    cached: Option<&ColabState>,
) -> Result<String, String> {
    let args: Vec<&str> = match session_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "?")
    {
        Some(name) => vec!["stop", "-s", name],
        None => vec!["stop"],
    };
    let target_account = cached.and_then(|st| {
        session_name
            .and_then(|nm| st.sessions.iter().find(|s| s.name.trim() == nm.trim()))
            .or_else(|| st.primary_stop_session())
            .and_then(|s| s.account.as_deref())
    });
    let slot_env = target_account.and_then(|alias| {
        let dir = accounts_dir?;
        let slot = dir.join(alias);
        let data = slot.join("data");
        if data.join("python_keyring").join("keyring_pass.cfg").is_file() {
            Some((data, slot.join("sessions.json")))
        } else {
            None
        }
    });
    let res = match slot_env {
        Some((ref data, ref cfg)) => {
            run_colab_command_env(bin, Some(data), Some(cfg), &args, COLAB_STOP_TIMEOUT)
        }
        None => run_colab_command(bin, &args, COLAB_STOP_TIMEOUT),
    };
    match res {
        Ok(out) => {
            let summary = out
                .lines()
                .map(str::trim)
                .rev()
                .find(|l| !l.is_empty())
                .unwrap_or("已停止")
                .to_string();
            Ok(summary)
        }
        Err(e) => Err(e.message()),
    }
}

/// Spawn the background worker thread for sparse Colab sampling and stop actions.
pub fn spawn_colab_worker(
    home: Option<PathBuf>,
) -> (
    mpsc::Sender<ColabCmd>,
    mpsc::Receiver<ColabEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<ColabCmd>();
    let (tx_ev, rx_ev) = mpsc::channel::<ColabEvent>();
    let handle = thread::spawn(move || {
        let colab_bin = find_colab_bin();
        let status_path = colab_status_path(home.as_deref());
        let accounts_dir = colab_accounts_dir(home.as_deref());
        let mut cached: Option<ColabState> = None;

        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                ColabCmd::Refresh { manual } => {
                    let (state, unauthorized_silent, error) = poll_colab_once(
                        colab_bin.as_deref(),
                        status_path.as_deref(),
                        accounts_dir.as_deref(),
                        cached.as_ref(),
                    );
                    cached = state.clone();
                    if tx_ev
                        .send(ColabEvent::Refreshed {
                            state,
                            manual,
                            unauthorized_silent,
                            error,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                ColabCmd::Stop { session_name } => {
                    let result = match colab_bin.as_deref() {
                        Some(bin) => stop_colab_session(
                            bin,
                            session_name.as_deref(),
                            accounts_dir.as_deref(),
                            cached.as_ref(),
                        ),
                        None => Err("未检测到 colab 命令".to_string()),
                    };
                    // Immediately re-sample after stop so UI reflects latest state.
                    let (state, _, _) = poll_colab_once(
                        colab_bin.as_deref(),
                        status_path.as_deref(),
                        accounts_dir.as_deref(),
                        cached.as_ref(),
                    );
                    cached = state.clone();
                    if tx_ev
                        .send(ColabEvent::Stopped {
                            session_name,
                            result,
                            state,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                ColabCmd::Shutdown => break,
            }
        }
    });
    (tx_cmd, rx_ev, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_colab_080_usage_fixtures() {
        let idle_txt = include_str!("../../../tests/fixtures/colab-0.8.0/usage-idle.txt");
        let idle = parse_colab_usage(idle_txt).expect("parse idle usage");
        assert_eq!(idle.balance_x100, 249976);
        assert_eq!(idle.rate_per_hr_x100, 0);
        assert_eq!(idle.active_assignments, 0);

        let active_txt = include_str!("../../../tests/fixtures/colab-0.8.0/usage-active.txt");
        let active = parse_colab_usage(active_txt).expect("parse active usage");
        assert_eq!(active.balance_x100, 249810);
        assert_eq!(active.rate_per_hr_x100, 180);
        assert_eq!(active.active_assignments, 1);

        assert!(parse_colab_usage("random error output").is_none());
    }

    #[test]
    fn parses_real_colab_080_sessions_fixtures() {
        let empty_txt = include_str!("../../../tests/fixtures/colab-0.8.0/sessions-empty.txt");
        assert!(parse_colab_sessions(empty_txt).is_empty());

        let active_txt = include_str!("../../../tests/fixtures/colab-0.8.0/sessions-active.txt");
        let sessions = parse_colab_sessions(active_txt);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].name, "train-l4");
        assert_eq!(sessions[0].endpoint, "m-s-2abc123def");
        assert_eq!(sessions[0].gpu, "L4");
        assert_eq!(sessions[0].shape.as_deref(), Some("Standard"));
        assert_eq!(sessions[0].variant.as_deref(), Some("GPU"));

        assert_eq!(sessions[1].name, "?");
        assert_eq!(sessions[1].gpu, "A100");
        assert_eq!(sessions[1].shape.as_deref(), Some("High-RAM"));
    }

    #[test]
    fn parses_and_merges_colab_status_json_with_cli_usage_and_sessions() {
        let status_json = r#"{
            "version": 1,
            "provider": "colab",
            "updatedAt": "2026-11-30T10:00:00Z",
            "balance": 2499.76,
            "ratePerHr": 1.8,
            "activeAssignments": 1,
            "sessions": [
                {
                    "name": "train-l4",
                    "gpu": "L4",
                    "startedAt": "2026-11-30T09:15:00Z",
                    "localPid": 42424,
                    "runName": "exp-v3",
                    "step": 12400,
                    "lastLogAt": "2026-11-30T09:59:30Z",
                    "lastCkptAt": "2026-11-30T09:50:00Z",
                    "logPath": "/tmp/train.log",
                    "status": "running"
                }
            ]
        }"#;
        let sf = parse_colab_status_json(status_json).expect("valid status json");
        assert_eq!(sf.balance_x100, Some(249976));
        assert_eq!(sf.sessions.len(), 1);
        assert_eq!(sf.sessions[0].step, Some(12400));

        let usage = parse_colab_usage(include_str!(
            "../../../tests/fixtures/colab-0.8.0/usage-active.txt"
        ))
        .unwrap();
        let cli_sessions = parse_colab_sessions(include_str!(
            "../../../tests/fixtures/colab-0.8.0/sessions-active.txt"
        ));
        let now = parse_iso_utc_epoch("2026-11-30T10:00:00Z").unwrap();
        let merged = merge_colab_state_with(
            true,
            Some(Ok(usage)),
            Some(cli_sessions),
            Some(sf),
            None,
            now,
            |pid| pid == 42424,
        )
        .expect("merged state");

        // Live CLI usage takes precedence for balance/rate/assignments.
        assert_eq!(merged.balance_x100, Some(249810));
        assert_eq!(merged.rate_per_hr_x100, 180);
        assert_eq!(merged.active_assignments, 1);
        assert!(!merged.stale);
        assert!(merged.idle_alert.is_none());
        assert_eq!(merged.sessions[0].name, "train-l4");
        assert_eq!(merged.sessions[0].run_name.as_deref(), Some("exp-v3"));
        assert_eq!(merged.sessions[0].step, Some(12400));
        assert_eq!(
            merged.sessions[0].endpoint.as_deref(),
            Some("m-s-2abc123def")
        );

        let (kind, capsule) = format_colab_capsule(&merged);
        assert_eq!(kind, ColabCapsuleKind::Running);
        assert_eq!(
            capsule,
            "Colab ⚡ L4 · 1.8 CU/h · 剩 2498.1 CU · exp-v3 step 12400"
        );
    }

    #[test]
    fn idle_detection_dead_pid_skips_remote_independent() {
        let now = parse_iso_utc_epoch("2026-11-30T10:10:00Z").unwrap();
        let mut state = ColabState {
            cli_available: true,
            balance_x100: Some(249810),
            rate_per_hr_x100: 180,
            active_assignments: 1,
            sessions: vec![ColabSession {
                name: "s1".to_string(),
                gpu: "L4".to_string(),
                started_at: Some("2026-11-30T10:00:00Z".to_string()),
                local_pid: Some(99999),
                run_name: Some("exp1".to_string()),
                step: Some(500),
                last_log_at: Some("2026-11-30T10:04:00Z".to_string()),
                status: "running".to_string(),
                remote_independent: false,
                from_status_file: true,
                ..ColabSession::default()
            }],
            updated_at_epoch: Some(now),
            ..ColabState::default()
        };

        let alert = evaluate_idle_alert_with(&state, now, |_| false).expect("dead pid alert");
        assert_eq!(alert.gpu, "L4");
        assert_eq!(alert.idle_mins, 6);
        assert!(matches!(
            alert.reason,
            ColabIdleReason::DeadPid { pid: 99999, .. }
        ));

        state.idle_alert = Some(alert);
        let (kind, cap) = format_colab_capsule(&state);
        assert_eq!(kind, ColabCapsuleKind::IdleAlert);
        assert_eq!(cap, "Colab ⚠ L4 空转 6m (1.8 CU/h) · 按 X 停机");

        // Remote-independent session should NOT trigger DeadPid (and recent log shouldn't stall).
        state.sessions[0].remote_independent = true;
        state.sessions[0].last_log_at = Some("2026-11-30T10:08:00Z".to_string());
        assert!(evaluate_idle_alert_with(&state, now, |_| false).is_none());
    }

    #[test]
    fn idle_detection_log_stalled_over_5m() {
        let now = parse_iso_utc_epoch("2026-11-30T10:10:00Z").unwrap();
        let make = |last_log: &str| ColabState {
            cli_available: true,
            balance_x100: Some(249810),
            rate_per_hr_x100: 180,
            active_assignments: 1,
            sessions: vec![ColabSession {
                name: "s1".to_string(),
                gpu: "L4".to_string(),
                local_pid: Some(12345),
                last_log_at: Some(last_log.to_string()),
                status: "running".to_string(),
                from_status_file: true,
                ..ColabSession::default()
            }],
            ..ColabState::default()
        };

        // Exactly 5m (300s) -> not yet stalled (> 5m required).
        assert!(evaluate_idle_alert_with(&make("2026-11-30T10:05:00Z"), now, |_| true).is_none());

        // 5m01s -> triggers LogStalled.
        let alert = evaluate_idle_alert_with(&make("2026-11-30T10:04:59Z"), now, |_| true)
            .expect("log stalled alert");
        assert!(matches!(
            alert.reason,
            ColabIdleReason::LogStalled {
                stalled_secs: 301,
                ..
            }
        ));
        assert_eq!(alert.idle_mins, 5);
    }

    #[test]
    fn idle_detection_orphan_active_assignments_over_2m() {
        let usage = parse_colab_usage(include_str!(
            "../../../tests/fixtures/colab-0.8.0/usage-active.txt"
        ))
        .unwrap();
        let t0 = parse_iso_utc_epoch("2026-11-30T10:00:00Z").unwrap();

        // First observation at t0: starts orphan timer, no alert yet.
        let s0 = merge_colab_state_with(
            true,
            Some(Ok(usage.clone())),
            Some(Vec::new()),
            None,
            None,
            t0,
            |_| true,
        )
        .unwrap();
        assert_eq!(s0.orphan_active_since, Some(t0));
        assert!(s0.idle_alert.is_none());

        // At t0 + 120s (exactly 2m): still no alert.
        let s1 = merge_colab_state_with(
            true,
            Some(Ok(usage.clone())),
            Some(Vec::new()),
            None,
            Some(&s0),
            t0 + 120,
            |_| true,
        )
        .unwrap();
        assert!(s1.idle_alert.is_none());

        // At t0 + 181s (> 2m): triggers OrphanAssignment alert!
        let s2 = merge_colab_state_with(
            true,
            Some(Ok(usage)),
            Some(Vec::new()),
            None,
            Some(&s1),
            t0 + 181,
            |_| true,
        )
        .unwrap();
        let alert = s2.idle_alert.as_ref().expect("orphan alert");
        assert!(matches!(
            alert.reason,
            ColabIdleReason::OrphanAssignment { elapsed_secs: 181 }
        ));
        assert_eq!(alert.idle_mins, 3);
        let (kind, cap) = format_colab_capsule(&s2);
        assert_eq!(kind, ColabCapsuleKind::IdleAlert);
        assert_eq!(cap, "Colab ⚠ GPU 空转 3m (1.8 CU/h) · 按 X 停机");
    }

    #[test]
    fn silent_hidden_when_cli_missing_or_unauthorized_and_no_status_file() {
        let now = parse_iso_utc_epoch("2026-11-30T10:00:00Z").unwrap();
        assert!(
            merge_colab_state_with(false, None, None, None, None, now, |_| true).is_none(),
            "missing CLI and missing status file must stay None"
        );
        assert!(
            merge_colab_state_with(
                true,
                Some(Err(ColabCliError::Unauthorized("EOFError".to_string()))),
                None,
                None,
                None,
                now,
                |_| true,
            )
            .is_none(),
            "unauthorized CLI with no prior cache/status file must stay None"
        );
    }

    #[test]
    fn graceful_degradation_preserves_cache_and_marks_stale_on_cli_error() {
        let now = parse_iso_utc_epoch("2026-11-30T10:00:00Z").unwrap();
        let usage = parse_colab_usage(include_str!(
            "../../../tests/fixtures/colab-0.8.0/usage-idle.txt"
        ))
        .unwrap();
        let ok_state = merge_colab_state_with(
            true,
            Some(Ok(usage)),
            Some(Vec::new()),
            None,
            None,
            now,
            |_| true,
        )
        .unwrap();
        let (kind, cap) = format_colab_capsule(&ok_state);
        assert_eq!(kind, ColabCapsuleKind::Idle);
        assert_eq!(cap, "Colab 2499.8 CU · 空闲");

        let degraded = merge_colab_state_with(
            true,
            Some(Err(ColabCliError::Timeout(COLAB_CLI_TIMEOUT))),
            None,
            None,
            Some(&ok_state),
            now + 60,
            |_| true,
        )
        .expect("cached state preserved on timeout");
        assert!(degraded.stale);
        assert_eq!(degraded.balance_x100, Some(249976));
        assert_eq!(degraded.last_error.as_deref(), Some("命令超时 (>5s)"));
        assert_eq!(
            ColabCliError::Timeout(COLAB_STOP_TIMEOUT).message(),
            "命令超时 (>15s)"
        );
    }

    #[test]
    fn cli_timeout_does_not_let_older_status_file_override_newer_idle_cache() {
        let t_old = parse_iso_utc_epoch("2026-11-30T09:58:00Z").unwrap();
        let t_idle = parse_iso_utc_epoch("2026-11-30T10:00:00Z").unwrap();
        let t_timeout = parse_iso_utc_epoch("2026-11-30T10:01:00Z").unwrap();

        let idle_usage = parse_colab_usage(include_str!(
            "../../../tests/fixtures/colab-0.8.0/usage-idle.txt"
        ))
        .unwrap();
        let prev_idle = merge_colab_state_with(
            true,
            Some(Ok(idle_usage)),
            Some(Vec::new()),
            None,
            None,
            t_idle,
            |_| false,
        )
        .unwrap();
        assert_eq!(prev_idle.active_assignments, 0);
        assert_eq!(prev_idle.updated_at_epoch, Some(t_idle));

        // Stale residual status file from before stop (`updatedAt` older than `prev_idle`).
        let stale_sf = parse_colab_status_json(
            r#"{
                "version": 1,
                "provider": "colab",
                "updatedAt": "2026-11-30T09:58:00Z",
                "balance": 2490.00,
                "ratePerHr": 1.8,
                "activeAssignments": 1,
                "sessions": [{
                    "name": "train-l4",
                    "gpu": "L4",
                    "localPid": 99999,
                    "status": "running"
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(
            parse_iso_utc_epoch(stale_sf.updated_at.as_deref().unwrap()),
            Some(t_old)
        );

        let degraded = merge_colab_state_with(
            true,
            Some(Err(ColabCliError::Timeout(COLAB_CLI_TIMEOUT))),
            None,
            Some(stale_sf),
            Some(&prev_idle),
            t_timeout,
            |_| false,
        )
        .unwrap();
        assert!(degraded.stale);
        assert_eq!(degraded.active_assignments, 0);
        assert!(degraded.sessions.is_empty());
        assert_eq!(degraded.balance_x100, Some(249976));
        assert!(
            degraded.idle_alert.is_none(),
            "older status file must not trigger false idle alert after stop"
        );

        // Status file without `updatedAt` must also NOT overwrite a timestamped cache.
        let untimestamped_sf = parse_colab_status_json(
            r#"{
                "version": 1,
                "provider": "colab",
                "balance": 2400.00,
                "ratePerHr": 1.8,
                "activeAssignments": 1,
                "sessions": [{"name": "old", "gpu": "L4", "localPid": 99999, "status": "running"}]
            }"#,
        )
        .unwrap();
        let degraded2 = merge_colab_state_with(
            true,
            Some(Err(ColabCliError::Timeout(COLAB_CLI_TIMEOUT))),
            None,
            Some(untimestamped_sf),
            Some(&prev_idle),
            t_timeout,
            |_| false,
        )
        .unwrap();
        assert_eq!(degraded2.active_assignments, 0);
        assert!(degraded2.idle_alert.is_none());

        // Newer status file (`updatedAt` > `prev_idle.updated_at_epoch`) SHOULD refresh degraded state.
        let newer_sf = parse_colab_status_json(
            r#"{
                "version": 1,
                "provider": "colab",
                "updatedAt": "2026-11-30T10:00:30Z",
                "balance": 2498.10,
                "ratePerHr": 1.8,
                "activeAssignments": 1,
                "sessions": [{
                    "name": "train-new",
                    "gpu": "L4",
                    "localPid": 11111,
                    "runName": "exp-new",
                    "step": 200,
                    "lastLogAt": "2026-11-30T10:00:30Z",
                    "status": "running"
                }]
            }"#,
        )
        .unwrap();
        let degraded3 = merge_colab_state_with(
            true,
            Some(Err(ColabCliError::Timeout(COLAB_CLI_TIMEOUT))),
            None,
            Some(newer_sf),
            Some(&prev_idle),
            t_timeout,
            |pid| pid == 11111,
        )
        .unwrap();
        assert!(degraded3.stale);
        assert_eq!(degraded3.active_assignments, 1);
        assert_eq!(degraded3.balance_x100, Some(249810));
        assert_eq!(degraded3.sessions[0].name, "train-new");
        assert!(degraded3.idle_alert.is_none());
    }

    #[test]
    fn multi_session_stop_target_prefers_idle_alert_and_keeps_fields_consistent() {
        let now = parse_iso_utc_epoch("2026-11-30T10:10:00Z").unwrap();

        // Case 1: sessions[0] is healthy, sessions[1] has DeadPid -> target must be sessions[1].
        let mut state = ColabState {
            cli_available: true,
            balance_x100: Some(249000),
            rate_per_hr_x100: 360,
            active_assignments: 2,
            sessions: vec![
                ColabSession {
                    name: "train-a".to_string(),
                    gpu: "L4".to_string(),
                    local_pid: Some(1001),
                    run_name: Some("exp-a".to_string()),
                    step: Some(100),
                    last_log_at: Some("2026-11-30T10:09:30Z".to_string()),
                    status: "running".to_string(),
                    from_status_file: true,
                    ..ColabSession::default()
                },
                ColabSession {
                    name: "train-b".to_string(),
                    gpu: "A100".to_string(),
                    local_pid: Some(2002),
                    run_name: Some("exp-b".to_string()),
                    step: Some(500),
                    last_log_at: Some("2026-11-30T10:02:00Z".to_string()),
                    status: "running".to_string(),
                    from_status_file: true,
                    ..ColabSession::default()
                },
            ],
            updated_at_epoch: Some(now),
            ..ColabState::default()
        };
        state.idle_alert = evaluate_idle_alert_with(&state, now, |pid| pid == 1001);
        let target = state.primary_stop_session().expect("target session");
        assert_eq!(target.name, "train-b");
        assert_eq!(target.gpu, "A100");
        assert_eq!(target.run_name.as_deref(), Some("exp-b"));
        assert_eq!(target.step, Some(500));
        assert_eq!(
            state.primary_stop_session_name().as_deref(),
            Some("train-b")
        );
        assert_eq!(state.primary_gpu(), "A100");

        // Case 2: sessions[0] is healthy, sessions[1] has LogStalled -> target must be sessions[1].
        state.idle_alert = evaluate_idle_alert_with(&state, now, |_| true);
        assert!(matches!(
            state.idle_alert.as_ref().unwrap().reason,
            ColabIdleReason::LogStalled { ref session_name, .. } if session_name == "train-b"
        ));
        assert_eq!(
            state.primary_stop_session().map(|s| s.name.as_str()),
            Some("train-b")
        );

        // Case 3: no idle alert, sessions[0] is anonymous `?` and sessions[1] is concrete ->
        // target consistently uses sessions[1] for name/gpu/run_name/step.
        let anon_first = ColabState {
            cli_available: true,
            balance_x100: Some(249000),
            rate_per_hr_x100: 180,
            active_assignments: 2,
            sessions: vec![
                ColabSession {
                    name: "?".to_string(),
                    gpu: "T4".to_string(),
                    status: "running".to_string(),
                    ..ColabSession::default()
                },
                ColabSession {
                    name: "train-l4".to_string(),
                    gpu: "L4".to_string(),
                    run_name: Some("exp-v3".to_string()),
                    step: Some(900),
                    status: "running".to_string(),
                    from_status_file: true,
                    ..ColabSession::default()
                },
            ],
            ..ColabState::default()
        };
        let t3 = anon_first.primary_stop_session().unwrap();
        assert_eq!(t3.name, "train-l4");
        assert_eq!(t3.gpu, "L4");
        assert_eq!(t3.run_name.as_deref(), Some("exp-v3"));
        assert_eq!(t3.step, Some(900));
    }

    #[test]
    fn real_pid_check_recognizes_self_and_rejects_zero() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_timeout_unauthorized_and_stop_args_with_fake_cli() {
        use std::os::unix::fs::PermissionsExt;

        let dir = env::temp_dir().join(format!("delegate-tui-colab-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_script = |name: &str, body: &str| -> PathBuf {
            let p = dir.join(name);
            fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        // 1. Timeout handling (must kill hung child promptly and preserve actual timeout)
        let slow = make_script("slow-colab", "sleep 5");
        let t0 = Instant::now();
        let res = run_colab_command(&slow, &["usage"], Duration::from_millis(120));
        assert_eq!(res, Err(ColabCliError::Timeout(Duration::from_millis(120))));
        assert!(t0.elapsed() < Duration::from_secs(2));

        // 2. Unauthorized classification (stdin is /dev/null so prompt exits immediately)
        let unauth = make_script(
            "unauth-colab",
            "echo 'To authorize colab-cli, visit this URL' >&2\nexit 1",
        );
        let res = run_colab_command(&unauth, &["usage"], Duration::from_secs(2));
        assert!(matches!(res, Err(ColabCliError::Unauthorized(_))));

        // 3. Stop args forwarding (`colab stop -s <name>` vs `colab stop`)
        let echo_stop = make_script("stop-colab", "echo \"args:$*\"");
        assert_eq!(
            stop_colab_session(&echo_stop, Some("train-l4"), None, None).unwrap(),
            "args:stop -s train-l4"
        );
        assert_eq!(
            stop_colab_session(&echo_stop, None, None, None).unwrap(),
            "args:stop"
        );
        assert_eq!(
            stop_colab_session(&echo_stop, Some("?"), None, None).unwrap(),
            "args:stop"
        );

        // 4. Status file read from disk
        let sf_path = dir.join("colab-status.json");
        fs::write(
            &sf_path,
            r#"{"version":1,"provider":"colab","balance":123.45,"ratePerHr":0.0,"activeAssignments":0,"sessions":[]}"#,
        )
        .unwrap();
        let sf = read_colab_status_file(&sf_path).expect("read status file");
        assert_eq!(sf.balance_x100, Some(12345));
        assert_eq!(sf.active_assignments, Some(0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_slot_status_json_parses_total_capacity_accounts_and_formats_capsule() {
        let raw = r#"{
            "schemaVersion": 1,
            "updatedAt": "2026-12-02T03:00:00Z",
            "balance": 4980.0,
            "usageRate": 3.92,
            "activeAssignments": 2,
            "totalActive": 2,
            "totalCapacity": 6,
            "accounts": [
                {
                    "id": "acc1",
                    "balance": 2400.0,
                    "usageRate": 1.96,
                    "activeAssignments": 1,
                    "maxConcurrent": 2
                },
                {
                    "id": "acc2",
                    "balance": 1580.0,
                    "usageRate": 1.96,
                    "activeAssignments": 1,
                    "maxConcurrent": 2
                },
                {
                    "id": "acc3",
                    "balance": 1000.0,
                    "usageRate": 0.0,
                    "activeAssignments": 0,
                    "maxConcurrent": 2
                }
            ],
            "sessions": [
                {
                    "name": "train-1",
                    "gpu": "A100",
                    "account": "acc1",
                    "localPid": 1111,
                    "lastLogAt": "2026-12-02T02:59:30Z"
                }
            ]
        }"#;
        let sf = parse_colab_status_json(raw).expect("parse multi-account status");
        assert_eq!(sf.total_capacity, Some(6));
        assert_eq!(sf.active_assignments, Some(2));
        assert_eq!(sf.accounts.len(), 3);
        assert_eq!(sf.accounts[0].max_concurrent, 2);

        let now = parse_iso_utc_epoch("2026-12-02T03:00:00Z").unwrap();
        let st = merge_colab_state_with(false, None, None, Some(sf), None, now, |_| true)
            .expect("merged multi-account state");
        assert!(st.is_multi_account());
        assert_eq!(st.effective_capacity(), Some(6));
        assert_eq!(st.active_assignments, 2);
        let (kind, cap) = format_colab_capsule(&st);
        assert_eq!(kind, ColabCapsuleKind::Running);
        assert!(
            cap.starts_with("Colab 2/6 · 4980 CU"),
            "unexpected multi-account capsule: {cap}"
        );
    }

    fn mk_unnamed_cli_session(endpoint: &str, gpu: &str) -> ColabCliSession {
        ColabCliSession {
            name: "?".to_string(),
            endpoint: endpoint.to_string(),
            gpu: gpu.to_string(),
            shape: None,
            variant: None,
            status: Some("running".to_string()),
        }
    }

    #[test]
    fn multi_account_colab_account_aliases_with_remote_and_unnamed_cli_prevent_false_idle() {
        let raw = r#"{
            "schemaVersion": 1,
            "updatedAt": "2026-12-02T08:29:30Z",
            "colab_account": "acc1",
            "sessions": [
                {
                    "name": "remote-l4",
                    "gpu": "L4",
                    "colab_account": "acc1",
                    "remoteIndependent": true,
                    "localPid": 91001,
                    "runName": "exp-l4-v2",
                    "step": 3400,
                    "lastLogAt": "2026-12-02T08:29:10Z"
                },
                {
                    "name": "remote-a100",
                    "gpu": "A100",
                    "colabAccount": "acc2",
                    "remoteIndependent": true,
                    "localPid": 91002,
                    "runName": "exp-a100-v5",
                    "step": 820,
                    "lastLogAt": "2026-12-02T08:28:40Z"
                }
            ]
        }"#;
        let sf = parse_colab_status_json(raw).expect("parse colab_account status");
        assert_eq!(sf.sessions.len(), 2);
        assert_eq!(sf.sessions[0].account.as_deref(), Some("acc1"));
        assert_eq!(sf.sessions[1].account.as_deref(), Some("acc2"));

        // Priority check: account > accountId > colab_account > colabAccount.
        let prio_sf = parse_colab_status_json(
            r#"{
                "sessions": [
                    {"name": "s1", "account": "a1", "accountId": "a2", "colab_account": "a3", "colabAccount": "a4"},
                    {"name": "s2", "account": " ", "accountId": "a2", "colab_account": "a3", "colabAccount": "a4"},
                    {"name": "s3", "colab_account": "a3", "colabAccount": "a4"},
                    {"name": "s4", "colabAccount": "a4"}
                ]
            }"#,
        )
        .expect("parse priority");
        assert_eq!(prio_sf.sessions[0].account.as_deref(), Some("a1"));
        assert_eq!(prio_sf.sessions[1].account.as_deref(), Some("a2"));
        assert_eq!(prio_sf.sessions[2].account.as_deref(), Some("a3"));
        assert_eq!(prio_sf.sessions[3].account.as_deref(), Some("a4"));

        // Local CLI sees remote assignments as unnamed `[?]`.
        let results: Vec<SlotPollResult> = vec![
            (
                "acc1".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 240_000,
                        rate_per_hr_x100: 180,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc1-l4", "L4")],
                )),
            ),
            (
                "acc2".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 150_000,
                        rate_per_hr_x100: 196,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc2-a100", "A100")],
                )),
            ),
            (
                "acc3".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 100_000,
                        rate_per_hr_x100: 0,
                        active_assignments: 0,
                    },
                    vec![],
                )),
            ),
        ];

        let now = parse_iso_utc_epoch("2026-12-02T08:30:00Z").unwrap();
        // Even with a stale `prev.orphan_active_since` > 10m ago and all PIDs dead locally,
        // remoteIndependent sessions matched via `colab_account` / `colabAccount` clear orphan
        // state and produce zero idle alerts.
        let prev = ColabState {
            orphan_active_since: Some(now - 600),
            ..ColabState::default()
        };
        let (state_opt, _, err) =
            merge_isolated_slot_results_with(results, Some(sf), Some(&prev), now, |_| false);
        assert!(err.is_none());
        let st = state_opt.expect("merged isolated state");
        assert!(
            st.idle_alert.is_none(),
            "unexpected idle alert: {:?}",
            st.idle_alert
        );
        assert!(st.orphan_active_since.is_none());
        assert_eq!(st.sessions.len(), 2);

        let s1 = st
            .sessions
            .iter()
            .find(|s| s.account.as_deref() == Some("acc1"))
            .expect("acc1 session");
        assert!(s1.from_status_file);
        assert_eq!(s1.name, "remote-l4");
        assert_eq!(s1.gpu, "L4");
        assert_eq!(s1.endpoint.as_deref(), Some("m-s-acc1-l4"));
        assert_eq!(s1.run_name.as_deref(), Some("exp-l4-v2"));
        assert_eq!(s1.step, Some(3400));

        let s2 = st
            .sessions
            .iter()
            .find(|s| s.account.as_deref() == Some("acc2"))
            .expect("acc2 session");
        assert!(s2.from_status_file);
        assert_eq!(s2.name, "remote-a100");
        assert_eq!(s2.gpu, "A100");
        assert_eq!(s2.endpoint.as_deref(), Some("m-s-acc2-a100"));
        assert_eq!(s2.run_name.as_deref(), Some("exp-a100-v5"));
        assert_eq!(s2.step, Some(820));
    }

    #[test]
    fn merge_sessions_pairs_unnamed_slots_by_gpu_before_fallback() {
        // CLI lists T4 first and L4 second, both unnamed `?`.
        let cli = vec![
            mk_unnamed_cli_session("m-s-t4-slot", "T4"),
            mk_unnamed_cli_session("m-s-l4-slot", "L4"),
        ];
        // Status file lists L4 (lowercase) first and T4 second.
        let file = vec![
            ColabSession {
                name: "job-l4".to_string(),
                gpu: "l4".to_string(),
                account: Some("acc1".to_string()),
                endpoint: None,
                started_at: None,
                local_pid: None,
                run_name: Some("run-l4".to_string()),
                step: Some(500),
                last_log_at: Some("2026-12-02T08:29:00Z".to_string()),
                last_ckpt_at: None,
                log_path: None,
                status: "running".to_string(),
                remote_independent: true,
                from_status_file: true,
            },
            ColabSession {
                name: "job-t4".to_string(),
                gpu: "T4".to_string(),
                account: Some("acc1".to_string()),
                endpoint: None,
                started_at: None,
                local_pid: None,
                run_name: Some("run-t4".to_string()),
                step: Some(120),
                last_log_at: Some("2026-12-02T08:29:00Z".to_string()),
                last_ckpt_at: None,
                log_path: None,
                status: "running".to_string(),
                remote_independent: true,
                from_status_file: true,
            },
        ];

        let merged = merge_sessions(Some(&cli), Some(&file));
        assert_eq!(merged.len(), 2);

        // Slot 0 (T4 endpoint) must receive job-t4; slot 1 (L4 endpoint) must receive job-l4.
        assert_eq!(merged[0].endpoint.as_deref(), Some("m-s-t4-slot"));
        assert_eq!(merged[0].gpu, "T4");
        assert_eq!(merged[0].name, "job-t4");
        assert_eq!(merged[0].run_name.as_deref(), Some("run-t4"));
        assert_eq!(merged[0].step, Some(120));
        assert!(merged[0].from_status_file);

        assert_eq!(merged[1].endpoint.as_deref(), Some("m-s-l4-slot"));
        assert_eq!(merged[1].gpu, "L4");
        assert_eq!(merged[1].name, "job-l4");
        assert_eq!(merged[1].run_name.as_deref(), Some("run-l4"));
        assert_eq!(merged[1].step, Some(500));
        assert!(merged[1].from_status_file);

        // Two-pass order independence: an untyped (empty GPU) file session listed first must not
        // steal the GPU-matched slot from a typed L4 session listed second.
        let mixed_file = vec![
            ColabSession {
                name: "job-generic".to_string(),
                gpu: "".to_string(),
                account: Some("acc1".to_string()),
                endpoint: None,
                started_at: None,
                local_pid: None,
                run_name: Some("run-generic".to_string()),
                step: Some(77),
                last_log_at: None,
                last_ckpt_at: None,
                log_path: None,
                status: "running".to_string(),
                remote_independent: true,
                from_status_file: true,
            },
            file[0].clone(),
        ];
        let merged_fallback = merge_sessions(Some(&cli), Some(&mixed_file));
        assert_eq!(merged_fallback[1].name, "job-l4");
        assert_eq!(merged_fallback[1].endpoint.as_deref(), Some("m-s-l4-slot"));
        assert_eq!(merged_fallback[0].name, "job-generic");
        assert_eq!(merged_fallback[0].endpoint.as_deref(), Some("m-s-t4-slot"));
    }

    #[test]
    fn legacy_unscoped_session_and_true_orphan_dead_pid_log_stalled_alerts() {
        let now = parse_iso_utc_epoch("2026-12-02T08:30:00Z").unwrap();

        // 1. Legacy single-account status file (`account: None`) + 1 active account globally:
        //    assigned to that sole active account without false idle alert.
        let legacy_sf = parse_colab_status_json(
            r#"{
                "updatedAt": "2026-12-02T08:29:30Z",
                "sessions": [{
                    "name": "legacy-train",
                    "gpu": "L4",
                    "remoteIndependent": true,
                    "runName": "legacy-run",
                    "step": 600,
                    "lastLogAt": "2026-12-02T08:29:00Z"
                }]
            }"#,
        )
        .expect("legacy sf");
        assert!(legacy_sf.sessions[0].account.is_none());

        let one_active: Vec<SlotPollResult> = vec![
            (
                "acc1".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 100_000,
                        rate_per_hr_x100: 0,
                        active_assignments: 0,
                    },
                    vec![],
                )),
            ),
            (
                "acc2".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 200_000,
                        rate_per_hr_x100: 180,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc2", "L4")],
                )),
            ),
        ];
        let (st_one_opt, _, _) = merge_isolated_slot_results_with(
            one_active,
            Some(legacy_sf.clone()),
            None,
            now,
            |_| false,
        );
        let st_one = st_one_opt.expect("state");
        assert!(st_one.idle_alert.is_none());
        assert_eq!(st_one.sessions.len(), 1);
        assert!(st_one.sessions[0].from_status_file);
        assert_eq!(st_one.sessions[0].account.as_deref(), Some("acc2"));
        assert_eq!(st_one.sessions[0].run_name.as_deref(), Some("legacy-run"));

        // 2. Same legacy `account: None` session when TWO accounts are active: must NOT guess;
        //    after >2m triggers OrphanAssignment.
        let two_active: Vec<SlotPollResult> = vec![
            (
                "acc1".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 100_000,
                        rate_per_hr_x100: 180,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc1", "L4")],
                )),
            ),
            (
                "acc2".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 200_000,
                        rate_per_hr_x100: 180,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc2", "T4")],
                )),
            ),
        ];
        let prev_old = ColabState {
            orphan_active_since: Some(now - 180),
            ..ColabState::default()
        };
        let (st_two_opt, _, _) = merge_isolated_slot_results_with(
            two_active,
            Some(legacy_sf),
            Some(&prev_old),
            now,
            |_| false,
        );
        let st_two = st_two_opt.expect("state");
        assert!(st_two.sessions.iter().all(|s| !s.from_status_file));
        assert!(matches!(
            st_two.idle_alert.as_ref().map(|a| &a.reason),
            Some(ColabIdleReason::OrphanAssignment { elapsed_secs: 180 })
        ));

        // 3. Multi-account where acc1 has a valid `colab_account` session, while acc2 has an
        //    active assignment with NO managed session for >2m: must still fire OrphanAssignment.
        let partial_sf = parse_colab_status_json(
            r#"{
                "updatedAt": "2026-12-02T08:29:30Z",
                "sessions": [{
                    "name": "train-acc1",
                    "gpu": "L4",
                    "colab_account": "acc1",
                    "remoteIndependent": true,
                    "runName": "exp1",
                    "step": 100,
                    "lastLogAt": "2026-12-02T08:29:00Z"
                }]
            }"#,
        )
        .expect("partial sf");
        let partial_results: Vec<SlotPollResult> = vec![
            (
                "acc1".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 100_000,
                        rate_per_hr_x100: 180,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc1", "L4")],
                )),
            ),
            (
                "acc2".to_string(),
                2,
                Ok((
                    ColabUsage {
                        balance_x100: 200_000,
                        rate_per_hr_x100: 196,
                        active_assignments: 1,
                    },
                    vec![mk_unnamed_cli_session("m-s-acc2-orphan", "T4")],
                )),
            ),
        ];
        let (st_partial_opt, _, _) = merge_isolated_slot_results_with(
            partial_results,
            Some(partial_sf),
            Some(&prev_old),
            now,
            |_| false,
        );
        let st_partial = st_partial_opt.expect("state");
        let alert = st_partial
            .idle_alert
            .as_ref()
            .expect("orphan alert for acc2");
        assert_eq!(alert.gpu, "T4");
        assert!(matches!(
            alert.reason,
            ColabIdleReason::OrphanAssignment { elapsed_secs: 180 }
        ));

        // 4. Real DeadPid (non-remoteIndependent) and LogStalled (>5m) still trigger.
        let dead_sf = parse_colab_status_json(
            r#"{
                "sessions": [{
                    "name": "local-job",
                    "gpu": "L4",
                    "colab_account": "acc1",
                    "localPid": 55555,
                    "lastLogAt": "2026-12-02T08:29:30Z"
                }]
            }"#,
        )
        .unwrap();
        let dead_results: Vec<SlotPollResult> = vec![(
            "acc1".to_string(),
            2,
            Ok((
                ColabUsage {
                    balance_x100: 100_000,
                    rate_per_hr_x100: 180,
                    active_assignments: 1,
                },
                vec![mk_unnamed_cli_session("m-s-dead", "L4")],
            )),
        )];
        let (st_dead, _, _) =
            merge_isolated_slot_results_with(dead_results, Some(dead_sf), None, now, |_| false);
        assert!(matches!(
            st_dead.unwrap().idle_alert.map(|a| a.reason),
            Some(ColabIdleReason::DeadPid { pid: 55555, .. })
        ));

        let stalled_sf = parse_colab_status_json(
            r#"{
                "sessions": [{
                    "name": "stalled-remote",
                    "gpu": "A100",
                    "colabAccount": "acc1",
                    "remoteIndependent": true,
                    "localPid": 66666,
                    "lastLogAt": "2026-12-02T08:20:00Z"
                }]
            }"#,
        )
        .unwrap();
        let stalled_results: Vec<SlotPollResult> = vec![(
            "acc1".to_string(),
            2,
            Ok((
                ColabUsage {
                    balance_x100: 100_000,
                    rate_per_hr_x100: 196,
                    active_assignments: 1,
                },
                vec![mk_unnamed_cli_session("m-s-stalled", "A100")],
            )),
        )];
        let (st_stalled, _, _) = merge_isolated_slot_results_with(
            stalled_results,
            Some(stalled_sf),
            None,
            now,
            |_| false,
        );
        assert!(matches!(
            st_stalled.unwrap().idle_alert.map(|a| a.reason),
            Some(ColabIdleReason::LogStalled {
                stalled_secs: 600,
                ..
            })
        ));
    }
}
