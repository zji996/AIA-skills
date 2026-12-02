//! Native implementation of `delegate gate`, 100% compatible with
//! `skills/iteration-speed/scripts/gate.py`, plus Linux/Unix child CPU usage (`wait4`)
//! and `.delegate.json` -> `.iteration-speed.json` budget precedence.

use super::{
    is_printable, iteration_speed_state_dir, next_flag_value, resolve_repo_root,
    sanitize_repo_basename,
};
use crate::common::{self, Res};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone)]
pub(crate) struct GateOpts {
    pub name: String,
    pub budget: Option<String>,
    pub repo: Option<String>,
    pub json: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CpuUsage {
    pub user_ms: f64,
    pub sys_ms: f64,
    pub total_ms: f64,
}

pub(crate) type SlowEntries = Vec<(f64, String)>;

#[derive(Debug, Clone)]
pub(crate) struct GateOutcome {
    pub name: String,
    pub elapsed: f64,
    pub budget: Option<f64>,
    pub command_exit: i32,
    pub exit: i32,
    pub baseline_median: Option<f64>,
    pub over_budget: bool,
    pub regression: bool,
    pub cpu: Option<CpuUsage>,
    pub slowest_binaries: SlowEntries,
    pub slowest_tests: SlowEntries,
    pub messages: Vec<String>,
}

fn parse_gate_args(args: &[String]) -> Res<GateOpts> {
    let Some(sep) = args.iter().position(|a| a == "--") else {
        return Err("gate requires -- COMMAND".into());
    };
    let flags = &args[..sep];
    let command = args[sep + 1..].to_vec();
    if command.is_empty() {
        return Err("gate requires a command".into());
    }

    let mut name = "default".to_string();
    let mut budget: Option<String> = None;
    let mut repo: Option<String> = None;
    let mut json_mode = false;

    let mut i = 0;
    while i < flags.len() {
        let arg = flags[i].as_str();
        if let Some(v) = arg.strip_prefix("--name=") {
            name = v.to_string();
        } else if arg == "--name" {
            name = next_flag_value(flags, &mut i, "--name")?.to_string();
        } else if let Some(v) = arg.strip_prefix("--budget=") {
            budget = Some(v.to_string());
        } else if arg == "--budget" {
            budget = Some(next_flag_value(flags, &mut i, "--budget")?.to_string());
        } else if let Some(v) = arg.strip_prefix("--repo=") {
            repo = Some(v.to_string());
        } else if arg == "--repo" {
            repo = Some(next_flag_value(flags, &mut i, "--repo")?.to_string());
        } else if arg == "--json" {
            json_mode = true;
        } else {
            return Err(format!("unrecognized gate argument: {arg}"));
        }
        i += 1;
    }

    if name.is_empty() || !is_printable(&name) {
        return Err("name must be nonempty and contain no control characters".into());
    }

    Ok(GateOpts {
        name,
        budget,
        repo,
        json: json_mode,
        command,
    })
}

fn parse_unsigned_number(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let mut parts = s.split('.');
    let whole = parts.next()?;
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(frac) = parts.next() {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if parts.next().is_some() {
        return None;
    }
    let v = s.parse::<f64>().ok()?;
    v.is_finite().then_some(v)
}

/// Parse a duration string matching `gate.py::duration`: bare number (seconds) or
/// concatenated `<num>(ms|s|m|h|d)` components (e.g. `1m30s`, `500ms`, `0.000001s`).
pub(crate) fn parse_gate_duration(value: &str) -> Res<f64> {
    let seconds = if let Some(num) = parse_unsigned_number(value) {
        num
    } else {
        let bytes = value.as_bytes();
        let mut i = 0;
        let mut total = 0.0;
        let mut parts = 0usize;
        while i < bytes.len() {
            let num_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == num_start {
                return Err("invalid budget; use seconds or units ms/s/m/h/d (e.g. 10m)".into());
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                let frac_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == frac_start {
                    return Err(
                        "invalid budget; use seconds or units ms/s/m/h/d (e.g. 10m)".into(),
                    );
                }
            }
            let num = value[num_start..i]
                .parse::<f64>()
                .map_err(|_| "invalid budget; use seconds or units ms/s/m/h/d (e.g. 10m)")?;
            let (factor, advance) = if value[i..].starts_with("ms") {
                (0.001, 2)
            } else if value[i..].starts_with('s') {
                (1.0, 1)
            } else if value[i..].starts_with('m') {
                (60.0, 1)
            } else if value[i..].starts_with('h') {
                (3600.0, 1)
            } else if value[i..].starts_with('d') {
                (86400.0, 1)
            } else {
                return Err("invalid budget; use seconds or units ms/s/m/h/d (e.g. 10m)".into());
            };
            total += num * factor;
            i += advance;
            parts += 1;
        }
        if parts == 0 {
            return Err("invalid budget; use seconds or units ms/s/m/h/d (e.g. 10m)".into());
        }
        total
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("budget must be finite and greater than zero".into());
    }
    Ok(seconds)
}

fn budget_from_json_file(path: &Path, label: &str, name: &str) -> Res<Option<f64>> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{label}: {e}"))?;
    let settings: Value = serde_json::from_str(&text).map_err(|e| format!("{label}: {e}"))?;
    let Some(obj) = settings.as_object() else {
        return Err(format!("{label} must contain a gates object"));
    };
    let Some(gates_val) = obj.get("gates") else {
        return Ok(None);
    };
    if gates_val.is_null() {
        return Ok(None);
    }
    let Some(gates) = gates_val.as_object() else {
        return Err(format!("{label} must contain a gates object"));
    };
    let Some(val) = gates.get(name) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(s) = val.as_str() else {
        return Err("budget must be a duration string, e.g. 10m or 1m30s".into());
    };
    Ok(Some(parse_gate_duration(s)?))
}

/// Budget precedence: CLI `--budget` > `<root>/.delegate.json` `gates.<name>`
/// > `<root>/.iteration-speed.json` `gates.<name>`.
pub(crate) fn load_budget(root: &Path, name: &str, explicit: Option<&str>) -> Res<Option<f64>> {
    if let Some(raw) = explicit {
        return Ok(Some(parse_gate_duration(raw)?));
    }
    if let Some(secs) = budget_from_json_file(&root.join(".delegate.json"), ".delegate.json", name)?
    {
        return Ok(Some(secs));
    }
    budget_from_json_file(
        &root.join(".iteration-speed.json"),
        ".iteration-speed.json",
        name,
    )
}

fn strip_ansi(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                i = j + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pair ordered Cargo launches/results even when they use different streams.
#[derive(Default)]
pub(crate) struct CargoSummary {
    launches: Vec<Option<String>>,
    results: Vec<f64>,
    tests: Vec<(f64, String)>,
}

impl CargoSummary {
    pub(crate) fn feed(&mut self, raw_line: &str) {
        let stripped = strip_ansi(raw_line);
        let line = stripped.trim();

        // `Running .+ \((.+)\)`
        if let Some(after_running) = line.strip_prefix("Running ") {
            if let Some(without_close) = after_running.strip_suffix(')') {
                if let Some(pos) = without_close.rfind(" (") {
                    let prefix = &without_close[..pos];
                    let inside = &without_close[pos + 2..];
                    if !prefix.is_empty() && !inside.is_empty() {
                        let label = inside.rsplit(['/', '\\']).next().unwrap_or(inside);
                        self.launches.push(Some(label.to_string()));
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("Doc-tests") {
            if rest.chars().next().is_some_and(char::is_whitespace) {
                self.launches.push(None);
            }
        }

        // `^test result: .*; finished in ({NUMBER})s\s*$`
        if let Some(after_tr) = line.strip_prefix("test result: ") {
            if let Some(pos) = after_tr.rfind("; finished in ") {
                let tail = &after_tr[pos + "; finished in ".len()..];
                if let Some(num_str) = tail.strip_suffix('s') {
                    if let Some(secs) = parse_unsigned_number(num_str) {
                        self.results.push(secs);
                    }
                }
            }
        }

        // `test (.+?) \.\.\. (?:ok|FAILED|ignored) <({NUMBER})s>`
        if let Some(after_test) = line.strip_prefix("test ") {
            if let Some(without_end) = after_test.strip_suffix("s>") {
                if let Some(pos) = without_end.rfind(" <") {
                    let left = &without_end[..pos];
                    let num_str = &without_end[pos + 2..];
                    if let Some(secs) = parse_unsigned_number(num_str) {
                        let test_name = left
                            .strip_suffix(" ... ok")
                            .or_else(|| left.strip_suffix(" ... FAILED"))
                            .or_else(|| left.strip_suffix(" ... ignored"));
                        if let Some(name) = test_name.filter(|n| !n.is_empty()) {
                            self.tests.push((secs, name.to_string()));
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn slowest(&self) -> (SlowEntries, SlowEntries) {
        let mut binaries = Vec::new();
        if self.launches.len() == self.results.len() {
            for (launch, &secs) in self.launches.iter().zip(&self.results) {
                if let Some(name) = launch {
                    binaries.push((secs, name.clone()));
                }
            }
        }
        binaries.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        binaries.truncate(5);

        let mut tests = self.tests.clone();
        tests.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        tests.truncate(5);
        (binaries, tests)
    }
}

#[derive(Default)]
pub(crate) struct OutputLines {
    pending: Vec<u8>,
    discarding: bool,
}

impl OutputLines {
    const MAX_LINE: usize = 65536;

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn feed(&mut self, chunk: &[u8], is_final: bool, summary: &mut CargoSummary) {
        let mut combined = std::mem::take(&mut self.pending);
        combined.extend_from_slice(chunk);

        let mut start = 0;
        while let Some(rel) = combined[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let line = &combined[start..end];
            if !self.discarding && line.len() <= Self::MAX_LINE {
                summary.feed(&String::from_utf8_lossy(line));
            }
            self.discarding = false;
            start = end + 1;
        }

        let rem = &combined[start..];
        if rem.len() > Self::MAX_LINE {
            self.pending.clear();
            self.discarding = true;
        } else {
            self.pending = rem.to_vec();
        }

        if is_final && !self.discarding {
            if !self.pending.is_empty() {
                summary.feed(&String::from_utf8_lossy(&self.pending));
            }
            self.pending.clear();
        }
    }
}

fn wait4_child(child: &mut Child) -> (i32, Option<CpuUsage>) {
    let pid = child.id() as libc::pid_t;
    let mut raw_status: libc::c_int = 0;
    let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        let rc = unsafe { libc::wait4(pid, &mut raw_status, 0, &mut rusage) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // Fallback to std wait if wait4 is unavailable.
            let status = match child.wait() {
                Ok(st) => st
                    .code()
                    .unwrap_or_else(|| st.signal().map(|s| 128 + s).unwrap_or(1)),
                Err(_) => 1,
            };
            return (status, None);
        }
        let status = if libc::WIFEXITED(raw_status) {
            libc::WEXITSTATUS(raw_status)
        } else if libc::WIFSIGNALED(raw_status) {
            128 + libc::WTERMSIG(raw_status)
        } else {
            1
        };
        let user_ms = (rusage.ru_utime.tv_sec as f64) * 1000.0
            + (rusage.ru_utime.tv_usec as f64) / 1000.0;
        let sys_ms = (rusage.ru_stime.tv_sec as f64) * 1000.0
            + (rusage.ru_stime.tv_usec as f64) / 1000.0;
        return (
            status,
            Some(CpuUsage {
                user_ms,
                sys_ms,
                total_ms: user_ms + sys_ms,
            }),
        );
    }
}

fn run_gate_command(
    command: &[String],
    summary: &mut CargoSummary,
    redirect_stdout_to_stderr: bool,
) -> (i32, Option<CpuUsage>) {
    let mut child = match Command::new(&command[0])
        .args(&command[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            eprintln!("gate: {err}");
            let code = if err.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            return (code, None);
        }
    };

    let mut out_stream = child.stdout.take().map(|s| (s, OutputLines::default()));
    let mut err_stream = child.stderr.take().map(|s| (s, OutputLines::default()));
    let mut buf = [0u8; 65536];

    while out_stream.is_some() || err_stream.is_some() {
        let mut fds = [
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut slots: [u8; 2] = [0, 0];
        let mut nfds = 0usize;
        if let Some((ref s, _)) = out_stream {
            fds[nfds].fd = s.as_raw_fd();
            slots[nfds] = 1;
            nfds += 1;
        }
        if let Some((ref s, _)) = err_stream {
            fds[nfds].fd = s.as_raw_fd();
            slots[nfds] = 2;
            nfds += 1;
        }

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        for idx in 0..nfds {
            let revents = fds[idx].revents;
            if revents == 0 {
                continue;
            }
            let fd = fds[idx].fd;
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let chunk = &buf[..n as usize];
                if slots[idx] == 1 {
                    if redirect_stdout_to_stderr {
                        let mut err_out = io::stderr().lock();
                        let _ = err_out.write_all(chunk);
                        let _ = err_out.flush();
                    } else {
                        let mut std_out = io::stdout().lock();
                        let _ = std_out.write_all(chunk);
                        let _ = std_out.flush();
                    }
                    if let Some((_, ref mut parser)) = out_stream {
                        parser.feed(chunk, false, summary);
                    }
                } else {
                    let mut err_out = io::stderr().lock();
                    let _ = err_out.write_all(chunk);
                    let _ = err_out.flush();
                    if let Some((_, ref mut parser)) = err_stream {
                        parser.feed(chunk, false, summary);
                    }
                }
            } else if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                if slots[idx] == 1 {
                    if let Some((_, ref mut parser)) = out_stream {
                        parser.feed(&[], true, summary);
                    }
                    out_stream = None;
                } else {
                    if let Some((_, ref mut parser)) = err_stream {
                        parser.feed(&[], true, summary);
                    }
                    err_stream = None;
                }
            }
        }
    }

    wait4_child(&mut child)
}

/// Format a tab-delimited row with RFC 4180 quoting (matching Python `csv.writer` with `\t`).
pub(crate) fn format_tsv_row(fields: &[&str]) -> String {
    let mut out = String::new();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        if field.contains(['\t', '"', '\r', '\n']) {
            out.push('"');
            for ch in field.chars() {
                if ch == '"' {
                    out.push('"');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(field);
        }
    }
    out.push('\n');
    out
}

/// Parse one tab-delimited CSV row (matching Python `csv.reader` with `\t`).
pub(crate) fn parse_tsv_row(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0;
    loop {
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut field = Vec::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        field.push(b'"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    field.push(bytes[i]);
                    i += 1;
                }
            }
            fields.push(String::from_utf8_lossy(&field).into_owned());
            while i < bytes.len() && bytes[i] != b'\t' {
                i += 1;
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\t' {
                i += 1;
            }
            fields.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
        }
        if i < bytes.len() && bytes[i] == b'\t' {
            i += 1;
        } else {
            break;
        }
    }
    fields
}

/// Median of the last 5 successful runs of `name` in `<repo>.tsv`
/// (matching Python `statistics.median`: averages middle two on even length).
pub(crate) fn recent_median(log: &Path, name: &str) -> Option<f64> {
    let text = fs::read_to_string(log).ok()?;
    let mut successful: VecDeque<f64> = VecDeque::with_capacity(6);
    for line in text.lines() {
        let row = parse_tsv_row(line);
        if row.len() < 5 || row[2] != "0" || row[3] != "gate" || row[4] != name {
            continue;
        }
        let Ok(seconds) = row[1].parse::<f64>() else {
            continue;
        };
        if seconds.is_finite() && seconds >= 0.0 {
            if successful.len() == 5 {
                successful.pop_front();
            }
            successful.push_back(seconds);
        }
    }
    if successful.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = successful.into_iter().collect();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

pub(crate) fn conclusion(
    elapsed: f64,
    budget: Option<f64>,
    status: i32,
    baseline: Option<f64>,
) -> (i32, Vec<String>, bool, bool) {
    let mut messages = Vec::new();
    let mut regression = false;
    let mut over_budget = false;
    if let Some(base) = baseline {
        if elapsed > base * 1.3 {
            regression = true;
            messages.push(format!(
                "Gate regression: {elapsed:.3}s exceeds recent successful median {base:.3}s by more than 30%; inspect the slowest steps/tests."
            ));
        }
    }
    if status == 0 {
        if let Some(b) = budget {
            if elapsed > b {
                over_budget = true;
                messages.push(format!(
                    "Gate over budget: {elapsed:.3}s, budget {b:.3}s, exceeded by {:.1}%; next: inspect the slowest steps/tests, then follow SKILL.md decision points.",
                    (elapsed / b - 1.0) * 100.0
                ));
                return (3, messages, over_budget, regression);
            }
        }
    }
    (status, messages, over_budget, regression)
}

pub(crate) fn run_gate_with(
    opts: &GateOpts,
    state_dir: &Path,
    root: &Path,
) -> Res<GateOutcome> {
    let budget = load_budget(root, &opts.name, opts.budget.as_deref())?;
    let log = state_dir.join(format!("{}.tsv", sanitize_repo_basename(root)));
    let baseline = recent_median(&log, &opts.name);

    let mut summary = CargoSummary::default();
    let started = Instant::now();
    let (status, cpu) = run_gate_command(&opts.command, &mut summary, opts.json);
    let elapsed = started.elapsed().as_secs_f64();

    let (binaries, tests) = summary.slowest();
    // Persist only numeric output summaries: test/binary labels may contain secrets.
    let binary_secs: Vec<f64> = binaries.iter().map(|(s, _)| *s).collect();
    let test_secs: Vec<f64> = tests.iter().map(|(s, _)| *s).collect();
    let numeric_summary = json!({
        "binary_seconds": binary_secs,
        "test_seconds": test_secs,
    })
    .to_string();

    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let ts = common::iso();
    let elapsed_str = format!("{elapsed:.6}");
    let status_str = status.to_string();
    let row = format_tsv_row(&[
        &ts,
        &elapsed_str,
        &status_str,
        "gate",
        &opts.name,
        &numeric_summary,
    ]);
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut f| f.write_all(row.as_bytes()))
        .map_err(|e| format!("failed to write {}: {e}", log.display()))?;

    let (code, messages, over_budget, regression) = conclusion(elapsed, budget, status, baseline);

    Ok(GateOutcome {
        name: opts.name.clone(),
        elapsed,
        budget,
        command_exit: status,
        exit: code,
        baseline_median: baseline,
        over_budget,
        regression,
        cpu,
        slowest_binaries: binaries,
        slowest_tests: tests,
        messages,
    })
}

pub fn gate_command(args: &[String]) -> Res<i32> {
    let opts = parse_gate_args(args)?;
    let root = resolve_repo_root(opts.repo.as_deref())?;
    let state_dir = iteration_speed_state_dir();
    let outcome = run_gate_with(&opts, &state_dir, &root)?;

    if opts.json {
        let bins: Vec<Value> = outcome
            .slowest_binaries
            .iter()
            .map(|(s, n)| json!({ "name": n, "seconds": s }))
            .collect();
        let tests: Vec<Value> = outcome
            .slowest_tests
            .iter()
            .map(|(s, n)| json!({ "name": n, "seconds": s }))
            .collect();
        let payload = json!({
            "name": outcome.name,
            "elapsed": (outcome.elapsed * 1000.0).round() / 1000.0,
            "budget": outcome.budget,
            "commandExit": outcome.command_exit,
            "exit": outcome.exit,
            "baselineMedian": outcome.baseline_median,
            "overBudget": outcome.over_budget,
            "regression": outcome.regression,
            "cpuMs": outcome.cpu.map(|c| (c.total_ms * 10.0).round() / 10.0),
            "userCpuMs": outcome.cpu.map(|c| (c.user_ms * 10.0).round() / 10.0),
            "sysCpuMs": outcome.cpu.map(|c| (c.sys_ms * 10.0).round() / 10.0),
            "slowestBinaries": bins,
            "slowestTests": tests,
            "messages": outcome.messages,
        });
        println!("{payload}");
    } else {
        match outcome.cpu {
            Some(c) => eprintln!(
                "Gate {}: {:.3}s, command exit {} (cpu {:.0}ms)",
                outcome.name, outcome.elapsed, outcome.command_exit, c.total_ms
            ),
            None => eprintln!(
                "Gate {}: {:.3}s, command exit {}",
                outcome.name, outcome.elapsed, outcome.command_exit
            ),
        }
        for (label, entries) in [
            ("Slowest test binaries", &outcome.slowest_binaries),
            ("Slowest tests", &outcome.slowest_tests),
        ] {
            if !entries.is_empty() {
                let joined = entries
                    .iter()
                    .map(|(s, n)| format!("{n} {s:.3}s"))
                    .collect::<Vec<_>>()
                    .join("; ");
                eprintln!("{label}: {joined}");
            }
        }
        for msg in &outcome.messages {
            eprintln!("{msg}");
        }
    }

    Ok(outcome.exit)
}
