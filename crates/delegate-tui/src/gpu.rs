//! Lightweight local/remote GPU telemetry worker (`nvidia-smi` via SSH + `gpu-status.json`).
//!
//! Strictly adheres to:
//! - P7: silently hidden when no GPU hosts / status file are configured or reachable.
//! - P13: sparse background polling (5 min idle / 30 s active remote task, 5 s hard timeout),
//!   never blocking the UI render thread.

use crate::model::{current_utc_epoch, parse_iso_utc_epoch};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const GPU_IDLE_POLL_SECS: u64 = 300;
pub const GPU_ACTIVE_POLL_SECS: u64 = 30;
pub const GPU_CMD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuDevice {
    pub host: String,
    pub name: String,
    pub short_name: String,
    pub util_pct: Option<u32>,
    pub mem_used_mib: Option<u64>,
    pub mem_total_mib: Option<u64>,
    pub power_w: Option<u32>,
}

impl GpuDevice {
    /// Compact metrics string like `5090 · 42% · 12/32G · 180W`.
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        let model = if !self.short_name.trim().is_empty() {
            self.short_name.trim().to_string()
        } else {
            shorten_gpu_name(&self.name)
        };
        parts.push(model);
        if let Some(u) = self.util_pct {
            parts.push(format!("{u}%"));
        }
        if let (Some(used), Some(total)) = (self.mem_used_mib, self.mem_total_mib) {
            if total > 0 {
                parts.push(format!(
                    "{}/{}G",
                    mib_to_gib_rounded(used),
                    mib_to_gib_rounded(total)
                ));
            }
        }
        if let Some(p) = self.power_w {
            parts.push(format!("{p}W"));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuState {
    pub devices: Vec<GpuDevice>,
    pub updated_at_epoch: Option<i64>,
    pub stale: bool,
    pub last_error: Option<String>,
}

impl GpuState {
    /// Primary GPU device for top-bar capsule (highest utilization, else first).
    pub fn primary_device(&self) -> Option<&GpuDevice> {
        self.devices
            .iter()
            .max_by_key(|d| (d.util_pct.unwrap_or(0), d.mem_used_mib.unwrap_or(0)))
    }

    /// True if any GPU reports active compute load (>= 15% utilization).
    pub fn is_busy(&self) -> bool {
        self.devices
            .iter()
            .any(|d| d.util_pct.is_some_and(|u| u >= 15))
    }
}

pub enum GpuCmd {
    Refresh {
        manual: bool,
        snapshot_hosts: Vec<String>,
    },
    Shutdown,
}

pub enum GpuEvent {
    Refreshed {
        state: Option<GpuState>,
        manual: bool,
        error: Option<String>,
    },
}

pub fn mib_to_gib_rounded(mib: u64) -> u64 {
    mib.saturating_add(512) / 1024
}

/// Condense verbose `nvidia-smi` product names into compact dashboard identifiers:
/// - `NVIDIA GeForce RTX 5090` -> `5090`
/// - `NVIDIA GeForce RTX 4090 D` -> `4090D`
/// - `NVIDIA GeForce RTX 3090 Ti` -> `3090Ti`
/// - `NVIDIA RTX A6000` -> `A6000`
/// - `NVIDIA A100-SXM4-80GB` -> `A100`
/// - `NVIDIA H100 80GB HBM3` -> `H100`
/// - `Tesla T4` -> `T4`
pub fn shorten_gpu_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "GPU".to_string();
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let lower = tokens[idx].to_ascii_lowercase();
        if matches!(lower.as_str(), "nvidia" | "geforce" | "tesla" | "quadro") {
            idx += 1;
        } else {
            break;
        }
    }
    let rest = &tokens[idx..];
    if rest.is_empty() {
        return "GPU".to_string();
    }

    let first_lower = rest[0].to_ascii_lowercase();
    // Consumer / workstation RTX / GTX patterns: `RTX 5090`, `RTX 4090 Ti`, `RTX 5090 D`, `RTX A6000`
    if matches!(first_lower.as_str(), "rtx" | "gtx") && rest.len() >= 2 {
        let model = rest[1].split('-').next().unwrap_or(rest[1]);
        let starts_num_or_a_num = model.bytes().next().is_some_and(|b| b.is_ascii_digit())
            || (model.len() >= 2
                && matches!(model.as_bytes()[0], b'A' | b'a')
                && model.as_bytes()[1].is_ascii_digit());
        if starts_num_or_a_num {
            let mut out = model.to_string();
            if let Some(next) = rest.get(2) {
                let nl = next.to_ascii_lowercase();
                if matches!(nl.as_str(), "ti" | "super" | "d") {
                    out.push_str(match nl.as_str() {
                        "ti" => "Ti",
                        "super" => "S",
                        "d" => "D",
                        _ => next,
                    });
                }
            }
            return out;
        }
    }

    // Datacenter / accelerator tokens: `A100-SXM4-80GB` -> `A100`, `H100 80GB` -> `H100`, `L40S` -> `L40S`
    let head = rest[0].split('-').next().unwrap_or(rest[0]);
    let head_is_sku = head.len() <= 8
        && head.bytes().any(|b| b.is_ascii_digit())
        && head.bytes().all(|b| b.is_ascii_alphanumeric());
    if head_is_sku {
        return head.to_string();
    }

    let joined = rest.join(" ");
    if joined.chars().count() > 14 {
        joined.chars().take(14).collect()
    } else {
        joined
    }
}

/// Format ultra-compact top-bar GPU capsule (`GPU 5090 42%` or `GPU 5090 42% · 12/32G`).
pub fn format_gpu_capsule_candidates(state: &GpuState) -> Vec<String> {
    let Some(dev) = state.primary_device() else {
        return Vec::new();
    };
    let model = if !dev.short_name.trim().is_empty() {
        dev.short_name.trim()
    } else {
        "GPU"
    };
    let extra = if state.devices.len() > 1 {
        format!(" +{}", state.devices.len() - 1)
    } else {
        String::new()
    };
    let stale_suffix = if state.stale { "(旧)" } else { "" };

    let mut out = Vec::new();
    let mem_part = match (dev.mem_used_mib, dev.mem_total_mib) {
        (Some(u), Some(t)) if t > 0 => {
            Some(format!("{}/{}G", mib_to_gib_rounded(u), mib_to_gib_rounded(t)))
        }
        _ => None,
    };

    if let (Some(u), Some(ref mem)) = (dev.util_pct, &mem_part) {
        out.push(format!("GPU {model} {u}% · {mem}{extra}{stale_suffix}"));
    }
    if let Some(u) = dev.util_pct {
        out.push(format!("GPU {model} {u}%{extra}{stale_suffix}"));
    } else if let Some(ref mem) = mem_part {
        out.push(format!("GPU {model} {mem}{extra}{stale_suffix}"));
    } else {
        out.push(format!("GPU {model}{extra}{stale_suffix}"));
    }
    out
}

pub fn gpu_status_path(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(raw) = env::var_os("DELEGATE_GPU_STATUS_FILE") {
        let p = PathBuf::from(raw);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    home.map(|h| h.join(".cache").join("delegate").join("gpu-status.json"))
}

/// Read-only load of `~/.cache/delegate/gpu-status.json` (or `DELEGATE_GPU_STATUS_FILE`)
/// without spawning SSH. Used by non-interactive `--dump-html`.
pub fn load_gpu_state_from_file(home: Option<&Path>) -> Option<GpuState> {
    let path = gpu_status_path(home)?;
    let raw = fs::read_to_string(path).ok()?;
    parse_gpu_status_json(&raw)
}

fn parse_optional_u32(field: &str) -> Option<u32> {
    let t = field.trim();
    if t.is_empty() || t.starts_with('[') || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let clean = t.trim_end_matches(['%', 'W', 'w']).trim();
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u32)
}

fn parse_optional_u64(field: &str) -> Option<u64> {
    let t = field.trim();
    if t.is_empty() || t.starts_with('[') || t.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let clean = t
        .trim_end_matches("MiB")
        .trim_end_matches("MB")
        .trim();
    clean
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
}

/// Parse `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,power.draw --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(host: &str, raw: &str) -> Vec<GpuDevice> {
    let mut devices = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 4 {
            continue;
        }
        let name = cols[0];
        if name.is_empty() || name.eq_ignore_ascii_case("name") {
            continue;
        }
        let util_pct = parse_optional_u32(cols[1]);
        let mem_used_mib = parse_optional_u64(cols[2]);
        let mem_total_mib = parse_optional_u64(cols[3]);
        let power_w = cols.get(4).and_then(|c| parse_optional_u32(c));
        // Guard against stray error messages containing commas.
        if util_pct.is_none() && mem_used_mib.is_none() && mem_total_mib.is_none() {
            continue;
        }
        devices.push(GpuDevice {
            host: host.trim().to_string(),
            name: name.to_string(),
            short_name: shorten_gpu_name(name),
            util_pct,
            mem_used_mib,
            mem_total_mib,
            power_w,
        });
    }
    devices
}

fn json_u32(v: &Value, keys: &[&str]) -> Option<u32> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(u) = val.as_u64() {
                return u32::try_from(u).ok();
            }
            if let Some(f) = val.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                return Some(f.round() as u32);
            }
            if let Some(s) = val.as_str() {
                if let Some(parsed) = parse_optional_u32(s) {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

fn json_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if let Some(u) = val.as_u64() {
                return Some(u);
            }
            if let Some(f) = val.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                return Some(f.round() as u64);
            }
            if let Some(s) = val.as_str() {
                if let Some(parsed) = parse_optional_u64(s) {
                    return Some(parsed);
                }
            }
        }
    }
    None
}

/// Parse `~/.cache/delegate/gpu-status.json`.
pub fn parse_gpu_status_json(raw: &str) -> Option<GpuState> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let default_host = root
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let updated_at_epoch = root
        .get("updatedAt")
        .or_else(|| root.get("updated_at"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(parse_iso_utc_epoch))
        });
    let stale = root.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let last_error = root
        .get("lastError")
        .or_else(|| root.get("last_error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let arr = root
        .get("gpus")
        .or_else(|| root.get("devices"))
        .and_then(Value::as_array)?;

    let mut devices = Vec::new();
    for item in arr {
        let name = item
            .get("name")
            .or_else(|| item.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let short_override = item
            .get("shortName")
            .or_else(|| item.get("short_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if name.is_empty() && short_override.is_none() {
            continue;
        }
        let host = item
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| default_host.clone());
        let short_name = short_override
            .map(ToString::to_string)
            .unwrap_or_else(|| shorten_gpu_name(name));
        let util_pct = json_u32(item, &["utilPct", "util_pct", "utilization", "util"]);
        let mem_used_mib = json_u64(
            item,
            &["memUsedMiB", "mem_used_mib", "memoryUsedMiB", "memUsedMb", "memory_used"],
        );
        let mem_total_mib = json_u64(
            item,
            &["memTotalMiB", "mem_total_mib", "memoryTotalMiB", "memTotalMb", "memory_total"],
        );
        let power_w = json_u32(item, &["powerW", "power_w", "powerDraw", "power_draw"]);

        devices.push(GpuDevice {
            host,
            name: if name.is_empty() {
                short_name.clone()
            } else {
                name.to_string()
            },
            short_name,
            util_pct,
            mem_used_mib,
            mem_total_mib,
            power_w,
        });
    }

    if devices.is_empty() {
        return None;
    }

    Some(GpuState {
        devices,
        updated_at_epoch,
        stale,
        last_error,
    })
}

/// Parse configured remote hosts from `~/.config/delegate/config.json`.
pub fn parse_config_remote_hosts(raw: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_unique = |s: &str| {
        let t = s.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    };
    for section_key in ["remote", "remoteExec", "remote_exec"] {
        if let Some(sec) = root.get(section_key).and_then(Value::as_object) {
            if let Some(h) = sec.get("host").and_then(Value::as_str) {
                push_unique(h);
            }
            if let Some(arr) = sec.get("hosts").and_then(Value::as_array) {
                for item in arr {
                    if let Some(h) = item.as_str() {
                        push_unique(h);
                    }
                }
            }
        }
    }
    out
}

/// Resolve SSH hosts to probe.
///
/// Precedence:
/// 1. `DELEGATE_GPU_HOSTS` env var (empty string explicitly disables SSH probing).
/// 2. `~/.config/delegate/config.json` (`remote.host` / `remoteExec.host`) merged with
///    `snapshot_hosts` (`run.remote_exec.host`).
pub fn resolve_gpu_hosts(home: Option<&Path>, snapshot_hosts: &[String]) -> Vec<String> {
    if let Ok(raw) = env::var("DELEGATE_GPU_HOSTS") {
        let mut out = Vec::new();
        for tok in raw.split([',', ';', ' ', '\t', '\n']) {
            let t = tok.trim();
            if !t.is_empty() && !out.iter().any(|x| x == t) {
                out.push(t.to_string());
            }
        }
        return out;
    }

    let mut hosts = Vec::new();
    if let Some(h) = home {
        let cfg_path = h.join(".config").join("delegate").join("config.json");
        if let Ok(raw) = fs::read_to_string(cfg_path) {
            hosts.extend(parse_config_remote_hosts(&raw));
        }
    }
    for sh in snapshot_hosts {
        let t = sh.trim();
        if !t.is_empty() && !hosts.iter().any(|x| x == t) {
            hosts.push(t.to_string());
        }
    }
    hosts
}

fn resolve_ssh_bin() -> Option<PathBuf> {
    if let Some(raw) = env::var_os("DELEGATE_GPU_SSH_BIN") {
        if raw.is_empty() {
            return None;
        }
        return Some(PathBuf::from(raw));
    }
    Some(PathBuf::from("ssh"))
}

/// Execute a command with stdin disconnected (`/dev/null`) and a hard timeout (process-group kill).
fn run_command_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the child into its own
        // process group so timeouts can kill both ssh and any spawned descendants cleanly.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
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
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(format!("超时 (>{}s)", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_child_tree(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(e.to_string());
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    if status.success() {
        return Ok(stdout);
    }
    let msg = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("exit {}", status.code().unwrap_or(-1)));
    Err(msg)
}

/// Validate an SSH destination host string before passing it to `ssh`.
/// Rejects empty strings, leading `-` (option injection), and any whitespace or control chars.
pub fn is_valid_ssh_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Probe a single host via SSH + `nvidia-smi` with short ConnectTimeout and hard 5s timeout.
pub fn probe_host_nvidia_smi(host: &str, timeout: Duration) -> Result<Vec<GpuDevice>, String> {
    if !is_valid_ssh_host(host) {
        return Err("无效 SSH 主机名".to_string());
    }
    let Some(ssh_bin) = resolve_ssh_bin() else {
        return Err("ssh disabled".to_string());
    };
    let args = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=3",
        "--",
        host,
        "nvidia-smi",
        "--query-gpu=name,utilization.gpu,memory.used,memory.total,power.draw",
        "--format=csv,noheader,nounits",
    ];
    let stdout = run_command_with_timeout(&ssh_bin, &args, timeout)?;
    let devs = parse_nvidia_smi_csv(host, &stdout);
    if devs.is_empty() {
        Err("无可用 GPU 输出".to_string())
    } else {
        Ok(devs)
    }
}

/// Merge local `gpu-status.json` devices, live SSH-probed devices, and previous cached state.
pub fn merge_gpu_state(
    file_state: Option<GpuState>,
    ssh_devices: Vec<GpuDevice>,
    ssh_error: Option<String>,
    prev: Option<&GpuState>,
    now_epoch: i64,
) -> Option<GpuState> {
    let mut merged_devices: Vec<GpuDevice> = Vec::new();
    let mut covered_hosts: HashSet<String> = HashSet::new();

    for d in ssh_devices {
        if !d.host.is_empty() {
            covered_hosts.insert(d.host.clone());
        }
        merged_devices.push(d);
    }

    if let Some(ref fs) = file_state {
        for d in &fs.devices {
            if !d.host.is_empty() && covered_hosts.contains(&d.host) {
                continue;
            }
            merged_devices.push(d.clone());
        }
    }

    if !merged_devices.is_empty() {
        let all_from_file = covered_hosts.is_empty() && file_state.is_some();
        let updated_at_epoch = if all_from_file {
            file_state
                .as_ref()
                .and_then(|f| f.updated_at_epoch)
                .or(Some(now_epoch))
        } else {
            Some(now_epoch)
        };
        let stale = if all_from_file {
            file_state.as_ref().is_some_and(|f| f.stale)
        } else {
            false
        };
        return Some(GpuState {
            devices: merged_devices,
            updated_at_epoch,
            stale,
            last_error: ssh_error,
        });
    }

    // Silent graceful degradation: retain previous cache marked stale when probing transiently fails.
    if let Some(p) = prev {
        if !p.devices.is_empty() {
            let mut next = p.clone();
            next.stale = true;
            next.last_error = ssh_error;
            return Some(next);
        }
    }

    None
}

fn poll_gpu_once(
    home: Option<&Path>,
    status_path: Option<&Path>,
    snapshot_hosts: &[String],
    prev: Option<&GpuState>,
) -> (Option<GpuState>, Option<String>) {
    let file_state = status_path
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| parse_gpu_status_json(&raw));

    let hosts = resolve_gpu_hosts(home, snapshot_hosts);
    let mut ssh_devices = Vec::new();
    let mut last_err: Option<String> = None;

    for host in &hosts {
        match probe_host_nvidia_smi(host, GPU_CMD_TIMEOUT) {
            Ok(devs) => ssh_devices.extend(devs),
            Err(e) => {
                if last_err.is_none() {
                    last_err = Some(format!("{host}: {e}"));
                }
            }
        }
    }

    let now_epoch = current_utc_epoch();
    let merged = merge_gpu_state(file_state, ssh_devices, last_err.clone(), prev, now_epoch);
    (merged, last_err)
}

/// Spawn background worker thread for sparse GPU sampling (never blocks UI render thread).
pub fn spawn_gpu_worker(
    home: Option<PathBuf>,
) -> (
    mpsc::Sender<GpuCmd>,
    mpsc::Receiver<GpuEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<GpuCmd>();
    let (tx_ev, rx_ev) = mpsc::channel::<GpuEvent>();
    let handle = thread::spawn(move || {
        let status_path = gpu_status_path(home.as_deref());
        let mut cached: Option<GpuState> = None;

        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                GpuCmd::Refresh {
                    manual,
                    snapshot_hosts,
                } => {
                    let (state, error) = poll_gpu_once(
                        home.as_deref(),
                        status_path.as_deref(),
                        &snapshot_hosts,
                        cached.as_ref(),
                    );
                    cached = state.clone();
                    if tx_ev
                        .send(GpuEvent::Refreshed {
                            state,
                            manual,
                            error,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                GpuCmd::Shutdown => break,
            }
        }
    });
    (tx_cmd, rx_ev, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_gpu_names_covers_consumer_and_datacenter_models() {
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 5090"), "5090");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 5090 D"), "5090D");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 4090"), "4090");
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 3090 Ti"), "3090Ti");
        assert_eq!(shorten_gpu_name("NVIDIA RTX A6000"), "A6000");
        assert_eq!(shorten_gpu_name("NVIDIA A100-SXM4-80GB"), "A100");
        assert_eq!(shorten_gpu_name("NVIDIA H100 80GB HBM3"), "H100");
        assert_eq!(shorten_gpu_name("NVIDIA L40S"), "L40S");
        assert_eq!(shorten_gpu_name("Tesla T4"), "T4");
        assert_eq!(shorten_gpu_name(""), "GPU");
    }

    #[test]
    fn parses_real_nvidia_smi_csv_and_formats_summary() {
        let sample = "\
NVIDIA GeForce RTX 5090, 42, 12288, 32607, 180.45\n\
NVIDIA A100-SXM4-80GB, [N/A], 1024, 81920, [Not Supported]\n";
        let devs = parse_nvidia_smi_csv("gpu-1", sample);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].host, "gpu-1");
        assert_eq!(devs[0].short_name, "5090");
        assert_eq!(devs[0].util_pct, Some(42));
        assert_eq!(devs[0].mem_used_mib, Some(12288));
        assert_eq!(devs[0].mem_total_mib, Some(32607));
        assert_eq!(devs[0].power_w, Some(180));
        assert_eq!(devs[0].summary_line(), "5090 · 42% · 12/32G · 180W");

        assert_eq!(devs[1].short_name, "A100");
        assert_eq!(devs[1].util_pct, None);
        assert_eq!(devs[1].power_w, None);
        assert_eq!(devs[1].summary_line(), "A100 · 1/80G");
    }

    #[test]
    fn parses_gpu_status_json_and_returns_none_when_empty() {
        let json = r#"{
            "updatedAt": "2026-11-30T09:00:00Z",
            "host": "gpu-1",
            "gpus": [
                {
                    "name": "NVIDIA GeForce RTX 5090",
                    "utilPct": 42,
                    "memUsedMiB": 12288,
                    "memTotalMiB": 32607,
                    "powerW": 180.2
                }
            ]
        }"#;
        let st = parse_gpu_status_json(json).expect("valid gpu-status.json");
        assert_eq!(st.devices.len(), 1);
        assert_eq!(st.devices[0].host, "gpu-1");
        assert_eq!(st.devices[0].summary_line(), "5090 · 42% · 12/32G · 180W");
        assert!(st.updated_at_epoch.is_some());
        assert!(!st.stale);

        // Empty devices array -> None (P7 silent hide)
        assert!(parse_gpu_status_json(r#"{"gpus":[]}"#).is_none());
        assert!(parse_gpu_status_json("not json").is_none());
    }

    #[test]
    fn parses_config_remote_and_remote_exec_hosts() {
        let cfg = r#"{
            "remote": { "host": "gpu-1", "root": "demo-rl/delegate" },
            "remoteExec": { "hosts": ["gpu-1", "gpu-box-2"] }
        }"#;
        assert_eq!(
            parse_config_remote_hosts(cfg),
            vec!["gpu-1".to_string(), "gpu-box-2".to_string()]
        );
    }

    #[test]
    fn ssh_host_validation_rejects_option_injection_and_whitespace() {
        assert!(is_valid_ssh_host("gpu-1"));
        assert!(is_valid_ssh_host("dev@gpu-box-1.internal"));
        assert!(!is_valid_ssh_host(""));
        assert!(!is_valid_ssh_host("-oProxyCommand=id"));
        assert!(!is_valid_ssh_host("-Jjump"));
        assert!(!is_valid_ssh_host("gpu-1 -v"));
        assert!(!is_valid_ssh_host("gpu-1\nid"));
        assert!(!is_valid_ssh_host("gpu-1\0"));

        let err = probe_host_nvidia_smi("-oProxyCommand=id", Duration::from_secs(1))
            .expect_err("leading dash host must be rejected before spawning ssh");
        assert!(err.contains("无效"), "unexpected error: {err}");
    }

    #[test]
    fn merge_gpu_state_prefers_live_ssh_and_degrades_gracefully_to_stale_cache() {
        let cached = GpuState {
            devices: vec![GpuDevice {
                host: "gpu-1".into(),
                name: "NVIDIA GeForce RTX 5090".into(),
                short_name: "5090".into(),
                util_pct: Some(42),
                mem_used_mib: Some(12288),
                mem_total_mib: Some(32607),
                power_w: Some(180),
            }],
            updated_at_epoch: Some(1_700_000_000),
            stale: false,
            last_error: None,
        };
        // Transient SSH failure retains previous cache marked stale
        let degraded = merge_gpu_state(
            None,
            Vec::new(),
            Some("gpu-1: 超时 (>5s)".into()),
            Some(&cached),
            1_700_000_060,
        )
        .expect("stale cache preserved");
        assert!(degraded.stale);
        assert_eq!(degraded.devices.len(), 1);
        assert_eq!(degraded.last_error.as_deref(), Some("gpu-1: 超时 (>5s)"));

        // No cache + no file + SSH failure => None (P7 silent hidden)
        assert!(merge_gpu_state(None, Vec::new(), Some("unreachable".into()), None, 100).is_none());
    }

    #[test]
    fn format_gpu_capsule_candidates_orders_detailed_then_compact() {
        let st = GpuState {
            devices: vec![GpuDevice {
                host: "gpu-1".into(),
                name: "NVIDIA GeForce RTX 5090".into(),
                short_name: "5090".into(),
                util_pct: Some(42),
                mem_used_mib: Some(12288),
                mem_total_mib: Some(32607),
                power_w: Some(180),
            }],
            updated_at_epoch: Some(1_700_000_000),
            stale: false,
            last_error: None,
        };
        assert_eq!(
            format_gpu_capsule_candidates(&st),
            vec!["GPU 5090 42% · 12/32G".to_string(), "GPU 5090 42%".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_command_with_timeout_handles_success_and_hard_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "delegate-tui-gpu-cmd-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let ok_script = dir.join("fake-ssh-ok.sh");
        fs::write(
            &ok_script,
            "#!/bin/sh\necho 'NVIDIA GeForce RTX 5090, 42, 12288, 32607, 180.4'\n",
        )
        .unwrap();
        fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o755)).unwrap();

        let out = run_command_with_timeout(&ok_script, &["--", "gpu-1"], Duration::from_secs(2))
            .expect("fake ssh should succeed");
        let devs = parse_nvidia_smi_csv("gpu-1", &out);
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].summary_line(), "5090 · 42% · 12/32G · 180W");

        let slow_script = dir.join("fake-ssh-slow.sh");
        fs::write(&slow_script, "#!/bin/sh\nsleep 10\n").unwrap();
        fs::set_permissions(&slow_script, fs::Permissions::from_mode(0o755)).unwrap();

        let err = run_command_with_timeout(&slow_script, &[], Duration::from_millis(120))
            .expect_err("slow ssh should time out quickly");
        assert!(err.contains("超时"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
